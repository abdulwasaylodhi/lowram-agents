//! nightshift - work through a queue of Claude Code prompts until a stop time, then leave a morning report.
//!
//! ```text
//! nightshift --until 07:00 --queue queue.json [--cwd DIR] [--out DIR] [--model sonnet]
//!            [--permission-mode auto] [--claude claude] [--extra-arg ARG ...]
//!            [--task-timeout-min 120] [--retry-min 20] [--allow-api-key] [--no-preamble] [--dry-run]
//! ```
//!
//! The queue is a JSON list, run top to bottom, one headless `claude -p` session per item:
//!
//! ```json
//! [
//!   {"name": "fix-tests", "prompt": "Make the failing tests pass."},
//!   {"name": "docs", "prompt": "Update the docs.", "cwd": "website",
//!    "wait_for_file": {"path": "build.log", "contains": "BUILD OK", "count_of": "PASS", "min_count": 3}}
//! ]
//! ```
//!
//! `cwd` is relative to `--cwd`. `wait_for_file` holds a task back until the file (relative to the task's folder)
//! exists, contains `contains`, and has `count_of` at least `min_count` times; all but `path` are optional.
//!
//! Usage limits and errors are retried every `--retry-min` minutes until the stop time. A task that times out is
//! dropped and the next one starts. `ANTHROPIC_API_KEY` is removed from Claude's environment so that the run uses
//! your Claude subscription and not the paid API (`--allow-api-key` keeps it).
//!
//! Results go to `<out>/NN-<name>.md`, `<out>/morning-report.md` (rewritten after every task) and
//! `<out>/nightshift.log`. The default `<out>` is `<cwd>/nightshift/<date>[-<queue file name>]`. Exit code: 0 if
//! every task ended "ok", 1 if any did not, 2 for bad arguments or a bad queue.
//!
//! The computer is kept awake on Windows and macOS. On Linux it is not: turn off automatic suspend, or start
//! nightshift under your desktop's inhibitor (for example `systemd-inhibit nightshift ...`).

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDateTime, NaiveTime, TimeDelta};
use clap::{CommandFactory, Parser, error::ErrorKind};
use lowram_agents::{keep_awake, no_window};
use regex::Regex;
use serde_json::Value;

/// A task started just before the stop time still gets this long to finish.
const MIN_TASK: Duration = Duration::from_secs(300);
const WAIT_POLL: Duration = Duration::from_secs(120);

const PREAMBLE: &str = "\
You are running UNATTENDED overnight and your result will be read in the morning. Nobody can answer
questions. If something is blocked (a decision, a login, a payment, a password, a manual test), do everything you can
around it and list the exact yes/no decisions at the end. Never pay for anything, never delete user data, never send
emails or messages, never post publicly. Stop when the task below is done; do not start unrelated work.

End your reply with a short plain-English report: what you did, what changed (commits, files, links), what is left,
and any decisions needed.

TASK:
";

/// Run a queue of Claude Code prompts until a stop time.
#[derive(Parser)]
#[command(name = "nightshift", version)]
struct Cli {
    /// Stop time, HH:MM (tomorrow if already past)
    #[arg(long)]
    until: String,
    /// JSON list of tasks
    #[arg(long)]
    queue: PathBuf,
    /// Project folder
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    /// Results folder [default: <cwd>/nightshift/<date>[-<queue>]]
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long, default_value = "sonnet")]
    model: String,
    #[arg(long, default_value = "auto")]
    permission_mode: String,
    /// Claude executable
    #[arg(long, default_value = "claude")]
    claude: String,
    /// Extra argument for claude (repeatable)
    #[arg(long, allow_hyphen_values = true)]
    extra_arg: Vec<String>,
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..))]
    task_timeout_min: u64,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..))]
    retry_min: u64,
    /// Keep ANTHROPIC_API_KEY (may cost money)
    #[arg(long)]
    allow_api_key: bool,
    /// Send prompts without the unattended-run rules
    #[arg(long)]
    no_preamble: bool,
    /// Show the plan and exit
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    Ok,
    Limit,
    Error,
    Timeout,
    Skipped,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Status::Ok => "ok",
            Status::Limit => "limit",
            Status::Error => "error",
            Status::Timeout => "timeout",
            Status::Skipped => "skipped",
        })
    }
}

#[derive(Debug)]
struct Task {
    name: String,
    prompt: String,
    cwd: Option<String>,
    wait: Option<Wait>,
}

#[derive(Debug)]
struct Wait {
    path: String,
    contains: String,
    /// (string to count, how many times it must appear)
    count: Option<(String, i64)>,
}

/// Next time the clock reads HH:MM: later today, or tomorrow if that has already passed.
fn parse_until(s: &str, now: NaiveDateTime) -> Result<NaiveDateTime, String> {
    let bad = || format!("stop time must be HH:MM (24-hour), got {s:?}");
    let digits =
        |t: &str, min: usize| (min..=2).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit());
    let (h, m) = s
        .trim()
        .split_once(':')
        .filter(|(h, m)| digits(h, 1) && digits(m, 2))
        .ok_or_else(bad)?;
    let time = NaiveTime::from_hms_opt(
        h.parse().map_err(|_| bad())?,
        m.parse().map_err(|_| bad())?,
        0,
    );
    let stop = now.date().and_time(time.ok_or_else(bad)?);
    Ok(if stop > now {
        stop
    } else {
        stop + TimeDelta::days(1)
    })
}

/// The result object in claude's stdout, skipping any warnings printed around it.
fn result_json(stdout: &str) -> Option<Value> {
    stdout.match_indices('{').find_map(|(i, _)| {
        let value = serde_json::Deserializer::from_str(&stdout[i..])
            .into_iter::<Value>()
            .next()?
            .ok()?;
        (value.get("result").is_some() || value.get("is_error").is_some()).then_some(value)
    })
}

/// The last `n` characters of `s`.
fn tail(s: &str, n: usize) -> &str {
    s.char_indices()
        .rev()
        .nth(n - 1)
        .map_or(s, |(i, _)| &s[i..])
}

/// Turn one finished claude run into (ok | limit | error, text).
fn classify(stdout: &str, stderr: &str, code: Option<i32>) -> (Status, String) {
    let text = match result_json(stdout) {
        Some(out) => {
            let field = |key: &str| {
                out.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            let text = field("result");
            if !out
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return (Status::Ok, text);
            }
            [text, field("subtype")]
                .into_iter()
                .find(|t| !t.is_empty())
                .unwrap_or_else(|| tail(stderr.trim(), 600).to_string())
        }
        None => {
            let raw = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            if raw.is_empty() {
                let code = code.map_or("unknown".into(), |c| c.to_string());
                format!("claude exited with code {code} and no output")
            } else {
                tail(raw, 600).to_string()
            }
        }
    };
    let limit =
        Regex::new(r"(?i)limit|\brate\b|overloaded|quota|\b429\b|\b529\b").expect("valid pattern");
    (
        if limit.is_match(&text) {
            Status::Limit
        } else {
            Status::Error
        },
        text,
    )
}

/// The arguments for claude; the prompt goes to stdin, so it is not among them.
fn claude_args(cli: &Cli) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--model",
        &cli.model,
        "--output-format",
        "json",
        "--permission-mode",
        &cli.permission_mode,
    ]
    .map(String::from)
    .to_vec();
    args.extend(cli.extra_arg.iter().cloned());
    args
}

/// Full path of an executable, searching PATH (and PATHEXT on Windows) the way a shell does. Rust's own lookup only
/// finds `.exe`, and claude is often `claude.cmd`.
fn find_program(name: &str, path_var: &OsStr, path_ext: &str) -> Option<PathBuf> {
    let has_dir = Path::new(name)
        .parent()
        .is_some_and(|d| !d.as_os_str().is_empty());
    let dirs: Vec<PathBuf> = if has_dir {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(path_var)
            .filter(|d| !d.as_os_str().is_empty())
            .collect()
    };
    let mut names = Vec::new();
    if !cfg!(windows) || Path::new(name).extension().is_some() {
        names.push(name.to_string());
    }
    if cfg!(windows) {
        names.extend(
            path_ext
                .split(';')
                .filter(|e| !e.is_empty())
                .map(|e| format!("{name}{}", e.to_lowercase())),
        );
    }
    let runnable = |p: &PathBuf| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            p.is_file()
        }
    };
    let found = dirs
        .iter()
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(runnable)?;
    std::path::absolute(found).ok() // tasks run in other folders
}

/// Process id of the claude run in progress (0 = none), for the Ctrl+C handler.
static RUNNING: AtomicU32 = AtomicU32::new(0);

/// Ctrl+C must not leave claude working on its own: it runs apart from our terminal, so it never sees the key.
fn stop_claude_on_interrupt() {
    #[cfg(windows)]
    {
        unsafe extern "system" fn handler(_event: u32) -> i32 {
            let pid = RUNNING.load(Ordering::SeqCst);
            if pid != 0 {
                kill_tree(pid);
            }
            std::process::exit(130);
        }
        // declared here: the console API is not among the enabled windows-sys features
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(
                handler: unsafe extern "system" fn(u32) -> i32,
                add: i32,
            ) -> i32;
        }
        unsafe {
            SetConsoleCtrlHandler(handler, 1);
        }
    }
    #[cfg(unix)]
    {
        extern "C" fn handler(_: libc::c_int) {
            // only async-signal-safe calls here
            let pid = RUNNING.load(Ordering::SeqCst);
            unsafe {
                if pid != 0 {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
                libc::_exit(130);
            }
        }
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            unsafe {
                let handler = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
                if libc::signal(signal, handler) == libc::SIG_IGN {
                    libc::signal(signal, libc::SIG_IGN); // started with nohup: stay that way
                }
            }
        }
    }
}

/// Stop a process and everything it started (on Windows claude.cmd is only a wrapper around the real process).
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let _ = no_window(Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        use sysinfo::{Pid, ProcessesToUpdate, System};
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::All, true);
        // collect the whole tree first: once a parent dies its children are re-parented and no longer findable
        let mut tree = vec![Pid::from_u32(pid)];
        let mut i = 0;
        while i < tree.len() {
            let parent = tree[i];
            tree.extend(
                sys.processes()
                    .iter()
                    .filter(|(_, p)| p.parent() == Some(parent))
                    .map(|(id, _)| *id),
            );
            i += 1;
        }
        for id in tree {
            if let Some(p) = sys.process(id) {
                p.kill();
            }
        }
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL); // and whatever is left in its process group
        }
    }
}

/// A nameless temporary file in `dir`: it disappears when the last handle closes, however this process ends.
fn scratch_file(dir: &Path) -> io::Result<File> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let path = dir.join(format!(".nightshift-{}-{n}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    // create_new: never open (or follow) a file that is already there; 0600: claude's output can hold secrets
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
    }
    let file = options.open(&path)?;
    #[cfg(unix)]
    fs::remove_file(&path)?;
    Ok(file)
}

fn read_back(mut file: File) -> io::Result<String> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn wait_until(
    child: &mut Child,
    deadline: Instant,
) -> io::Result<Option<std::process::ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One claude run. Input and output go through temporary files, not pipes: a background process left behind by
/// claude would hold a pipe open and stall the whole night.
fn run_claude(
    mut cmd: Command,
    prompt: &str,
    timeout: Duration,
    scratch: &Path,
) -> io::Result<(Status, String)> {
    let mut input = scratch_file(scratch)?;
    let output = scratch_file(scratch)?;
    let errors = scratch_file(scratch)?;
    input.write_all(prompt.as_bytes())?;
    input.rewind()?;
    cmd.stdin(input)
        .stdout(output.try_clone()?)
        .stderr(errors.try_clone()?);
    no_window(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    RUNNING.store(child.id(), Ordering::SeqCst);
    let waited = wait_until(&mut child, Instant::now() + timeout);
    if !matches!(waited, Ok(Some(_))) {
        kill_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
    RUNNING.store(0, Ordering::SeqCst);
    Ok(match waited? {
        Some(status) => classify(&read_back(output)?, &read_back(errors)?, status.code()),
        None => (
            Status::Timeout,
            format!("ran over {} min and was stopped", timeout.as_secs() / 60),
        ),
    })
}

/// Read and check the whole queue up front, so a typo is reported now and not at 3 a.m.
fn load_queue(path: &Path, cwd: &Path) -> Result<Vec<Task>, String> {
    let unreadable = |e: &dyn fmt::Display| format!("cannot read queue {}: {e}", path.display());
    let raw = fs::read_to_string(path).map_err(|e| unreadable(&e))?;
    let queue: Value =
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| unreadable(&e))?;
    match queue.as_array() {
        Some(items) if !items.is_empty() => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                parse_task(item, cwd).map_err(|why| format!("queue item {}: {why}", i + 1))
            })
            .collect(),
        _ => Err(format!(
            "queue {} must be a non-empty JSON list",
            path.display()
        )),
    }
}

fn parse_task(item: &Value, cwd: &Path) -> Result<Task, String> {
    fn text(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
    }
    fn unknown(object: &serde_json::Map<String, Value>, known: &[&str]) -> Option<String> {
        let extra: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|k| !known.contains(k))
            .collect();
        (!extra.is_empty()).then(|| extra.join(", "))
    }

    let object = item.as_object().ok_or("must be an object")?;
    if let Some(keys) = unknown(object, &["name", "prompt", "cwd", "wait_for_file"]) {
        return Err(format!("unknown key(s): {keys}"));
    }
    let required =
        |key: &str| text(object.get(key)).ok_or(format!("\"{key}\" must be a non-empty string"));
    let name = required("name")?;
    let prompt = required("prompt")?;
    let task_cwd = match object.get("cwd") {
        None => None,
        Some(value) => Some(
            text(Some(value))
                .filter(|dir| cwd.join(dir).is_dir())
                .ok_or(format!(
                    "\"cwd\" is not a folder under {}: {value}",
                    cwd.display()
                ))?,
        ),
    };
    let wait = match object.get("wait_for_file") {
        None => None,
        Some(value) => {
            let wait = value.as_object();
            let (wait, path) = wait
                .and_then(|w| Some((w, text(w.get("path"))?)))
                .ok_or("\"wait_for_file\" must be an object with a \"path\"")?;
            if let Some(keys) = unknown(wait, &["path", "contains", "min_count", "count_of"]) {
                return Err(format!("unknown \"wait_for_file\" key(s): {keys}"));
            }
            let contains = match wait.get("contains") {
                None => String::new(),
                Some(v) => v
                    .as_str()
                    .ok_or("\"contains\" must be a string")?
                    .to_string(),
            };
            let count = if wait.contains_key("min_count") || wait.contains_key("count_of") {
                let min = wait.get("min_count").and_then(Value::as_i64);
                let both = text(wait.get("count_of")).zip(min);
                Some(both.ok_or(
                    "\"min_count\" (a whole number) and \"count_of\" (a string) go together",
                )?)
            } else {
                None
            };
            Some(Wait {
                path,
                contains,
                count,
            })
        }
    };
    Ok(Task {
        name,
        prompt,
        cwd: task_cwd,
        wait,
    })
}

fn file_ready(wait: &Wait, cwd: &Path) -> bool {
    // an error means the file is not there yet, or is being written
    let Ok(bytes) = fs::read(cwd.join(&wait.path)) else {
        return false;
    };
    let content = String::from_utf8_lossy(&bytes);
    content.contains(&wait.contains)
        && wait
            .count
            .as_ref()
            .is_none_or(|(of, min)| content.matches(of.as_str()).count() as i64 >= *min)
}

fn safe_name(name: &str) -> String {
    let cleaned = Regex::new(r"[^\w.-]+")
        .expect("valid pattern")
        .replace_all(name, "-");
    let short: String = cleaned.trim_matches(['-', '.']).chars().take(60).collect();
    if short.is_empty() {
        "task".into()
    } else {
        short
    }
}

/// Time, so that tests can run a whole night in an instant.
trait Clock {
    fn now(&self) -> NaiveDateTime;
    fn sleep(&self, duration: Duration);
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> NaiveDateTime {
        Local::now().naive_local()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

struct Night<'a> {
    stop: NaiveDateTime,
    out: &'a Path,
    cwd: &'a Path,
    retry: Duration,
    task_timeout: Duration,
    preamble: bool,
    clock: &'a dyn Clock,
}

impl Night<'_> {
    /// Time until the stop time, or `None` once it has been reached.
    fn left(&self) -> Option<Duration> {
        (self.stop - self.clock.now())
            .to_std()
            .ok()
            .filter(|left| !left.is_zero())
    }

    fn say(&self, message: &str) {
        let line = format!(
            "{} {message}\n",
            self.clock.now().format("%Y-%m-%d %H:%M:%S")
        );
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.out.join("nightshift.log"));
        let _ = log.and_then(|mut log| log.write_all(line.as_bytes()));
    }

    /// A file that cannot be written (open in another program, disk full) must not end the night.
    fn write(&self, name: &str, content: &str) {
        if let Err(e) = fs::write(self.out.join(name), content) {
            self.say(&format!("could not write {name}: {e}"));
        }
    }

    /// Run every task until the stop time and return (name, status, text) for each.
    fn run(
        &self,
        queue: &[Task],
        runner: &mut dyn FnMut(&str, Duration, &Path) -> (Status, String),
    ) -> io::Result<Vec<(String, Status, String)>> {
        fs::create_dir_all(self.out)?;
        let started = self.clock.now();
        let mut results: Vec<(String, Status, String)> = Vec::new();
        self.say(&format!(
            "start; {} tasks; stop at {}",
            queue.len(),
            self.stop.format("%Y-%m-%d %H:%M")
        ));
        for (n, task) in queue.iter().enumerate() {
            let (status, text) = self.run_task(task, runner);
            self.write(
                &format!("{:02}-{}.md", n + 1, safe_name(&task.name)),
                &format!("# {}\n\nstatus: {status}\n\n{text}\n", task.name),
            );
            results.push((task.name.clone(), status, text));

            let mut report = format!(
                "# Morning report - night of {}\n\nUpdated {}; {} of {} tasks finished or skipped.\n",
                started.format("%Y-%m-%d"),
                self.clock.now().format("%H:%M"),
                results.len(),
                queue.len()
            );
            for (name, status, text) in &results {
                report += &format!("\n\n## {name} ({status})\n\n{text}\n");
            }
            self.write("morning-report.md", &report);
        }
        self.say("done");
        Ok(results)
    }

    fn run_task(
        &self,
        task: &Task,
        runner: &mut dyn FnMut(&str, Duration, &Path) -> (Status, String),
    ) -> (Status, String) {
        let name = &task.name;
        let cwd = task
            .cwd
            .as_ref()
            .map_or_else(|| self.cwd.to_path_buf(), |dir| self.cwd.join(dir));
        let prompt = format!(
            "{}{}",
            if self.preamble { PREAMBLE } else { "" },
            task.prompt
        );
        let mut result = (
            Status::Skipped,
            "stop time reached before this task started".to_string(),
        );

        if let Some(wait) = &task.wait {
            while let Some(left) = self.left() {
                if file_ready(wait, &cwd) {
                    break;
                }
                self.say(&format!("[{name}] waiting for {}", wait.path));
                self.clock.sleep(WAIT_POLL.min(left));
            }
            if self.left().is_none() {
                result.1 = format!("stop time reached while waiting for {}", wait.path);
            }
        }

        while let Some(left) = self.left() {
            let timeout = self.task_timeout.min(left.max(MIN_TASK));
            self.say(&format!("[{name}] running"));
            result = runner(&prompt, timeout, &cwd);
            self.say(&format!("[{name}] -> {}", result.0));
            if matches!(result.0, Status::Ok | Status::Timeout) {
                break;
            }
            let Some(left) = self.left() else { break };
            let pause = self.retry.min(left);
            let start: String = result.1.chars().take(200).collect();
            let minutes = pause.as_secs_f64() / 60.0;
            self.say(&format!(
                "[{name}] {}: {start:?}; retry in {minutes:.0} min",
                result.0
            ));
            self.clock.sleep(pause);
        }
        result
    }
}

/// The command as one would type it, for --dry-run.
fn show_command(program: &str, args: &[String]) -> String {
    let quote = |a: &str| {
        if a.is_empty() || a.contains([' ', '\t', '"']) {
            format!("\"{}\"", a.replace('"', "\\\""))
        } else {
            a.to_string()
        }
    };
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn exit_code(results: &[(String, Status, String)]) -> u8 {
    u8::from(results.iter().any(|(_, status, _)| *status != Status::Ok))
}

/// Report a bad argument or queue and exit with code 2, like clap's own errors.
fn usage_error(message: impl fmt::Display) -> ! {
    Cli::command()
        .error(ErrorKind::ValueValidation, message)
        .exit()
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cwd = match std::path::absolute(&cli.cwd) {
        Ok(cwd) if cwd.is_dir() => cwd,
        _ => usage_error(format!("--cwd is not a folder: {}", cli.cwd.display())),
    };
    let started = SystemClock.now();
    let stop = parse_until(&cli.until, started).unwrap_or_else(|e| usage_error(e));
    let queue = load_queue(&cli.queue, &cwd).unwrap_or_else(|e| usage_error(e));

    let stem = cli.queue.file_stem().unwrap_or_default().to_string_lossy();
    let tag = if stem == "queue" {
        String::new()
    } else {
        format!("-{stem}")
    };
    let default_out = || {
        cwd.join("nightshift")
            .join(format!("{}{tag}", started.format("%Y-%m-%d")))
    };
    let out = match &cli.out {
        Some(out) => {
            std::path::absolute(out).unwrap_or_else(|e| usage_error(format!("bad --out: {e}")))
        }
        None => default_out(),
    };

    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let path_ext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let found = find_program(&cli.claude, &path_var, &path_ext);
    let args = claude_args(&cli);
    let mut stdout = io::stdout(); // writeln! and not println!, which panics if the reader goes away

    if cli.dry_run {
        let program = found
            .as_ref()
            .map_or(cli.claude.clone(), |p| p.display().to_string());
        let _ = writeln!(stdout, "stop at: {}", stop.format("%Y-%m-%d %H:%M"));
        let _ = writeln!(stdout, "results: {}", out.display());
        let _ = writeln!(stdout, "command: {}", show_command(&program, &args));
        for (n, task) in queue.iter().enumerate() {
            let dir = task
                .cwd
                .as_ref()
                .map_or_else(|| cwd.clone(), |d| cwd.join(d));
            let waits = task
                .wait
                .as_ref()
                .map_or(String::new(), |w| format!(", waits for {}", w.path));
            let _ = writeln!(
                stdout,
                "{:2}. {} (in {}{waits})",
                n + 1,
                task.name,
                dir.display()
            );
        }
        if found.is_none() {
            eprintln!("warning: {:?} was not found on PATH", cli.claude);
        }
        return ExitCode::SUCCESS;
    }
    let Some(claude) = found else {
        usage_error(format!(
            "cannot find {:?}; install Claude Code or pass --claude PATH",
            cli.claude
        ));
    };

    if let Err(e) = fs::create_dir_all(&out) {
        eprintln!("nightshift: cannot create {}: {e}", out.display());
        return ExitCode::FAILURE;
    }
    stop_claude_on_interrupt();
    keep_awake(true, Some(std::process::id()));
    let _ = writeln!(
        stdout,
        "nightshift: {} tasks until {}; results in {}",
        queue.len(),
        stop.format("%H:%M"),
        out.display()
    );

    let mut runner = |prompt: &str, timeout: Duration, task_cwd: &Path| {
        let mut cmd = Command::new(&claude);
        cmd.args(&args).current_dir(task_cwd);
        if !cli.allow_api_key {
            cmd.env_remove("ANTHROPIC_API_KEY");
        }
        // one broken run must not end the night
        run_claude(cmd, prompt, timeout, &out)
            .unwrap_or_else(|e| (Status::Error, format!("could not run claude: {e}")))
    };
    let night = Night {
        stop,
        out: &out,
        cwd: &cwd,
        retry: Duration::from_secs(cli.retry_min.saturating_mul(60)),
        task_timeout: Duration::from_secs(cli.task_timeout_min.saturating_mul(60)),
        preamble: !cli.no_preamble,
        clock: &SystemClock,
    };
    match night.run(&queue, &mut runner) {
        Ok(results) => ExitCode::from(exit_code(&results)),
        Err(e) => {
            eprintln!("nightshift: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    fn at(day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2030, 1, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    fn start() -> NaiveDateTime {
        at(1, 23, 0)
    }

    /// An empty folder under target/ (never the system temp folder).
    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("tmp-nightshift-unit")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct FakeClock<'a> {
        time: Cell<NaiveDateTime>,
        sleeps: RefCell<Vec<u64>>,
        on_sleep: &'a dyn Fn(),
    }

    impl FakeClock<'_> {
        fn new() -> Self {
            FakeClock {
                time: Cell::new(start()),
                sleeps: RefCell::default(),
                on_sleep: &|| {},
            }
        }
    }

    impl Clock for FakeClock<'_> {
        fn now(&self) -> NaiveDateTime {
            self.time.get()
        }
        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration.as_secs());
            self.time.set(self.time.get() + duration);
            (self.on_sleep)();
        }
    }

    fn night<'a>(dir: &'a Path, out: &'a Path, clock: &'a dyn Clock, minutes: i64) -> Night<'a> {
        Night {
            stop: start() + TimeDelta::minutes(minutes),
            out,
            cwd: dir,
            retry: Duration::from_secs(20 * 60),
            task_timeout: Duration::from_secs(120 * 60),
            preamble: true,
            clock,
        }
    }

    fn tasks(names: &[&str]) -> Vec<Task> {
        let task = |n: &&str| Task {
            name: n.to_string(),
            prompt: format!("do {n}"),
            cwd: None,
            wait: None,
        };
        names.iter().map(task).collect()
    }

    type Call = (String, Duration, PathBuf);

    /// Run a queue, playing back `replies`; returns the results and what the runner was asked.
    fn play(
        night: &Night,
        queue: &[Task],
        replies: &[(Status, &str)],
    ) -> (Vec<(String, Status, String)>, Vec<Call>) {
        let mut replies: VecDeque<_> = replies.iter().collect();
        let mut calls = Vec::new();
        let results = night
            .run(queue, &mut |prompt, timeout, cwd| {
                calls.push((prompt.to_string(), timeout, cwd.to_path_buf()));
                let (status, text) = replies.pop_front().expect("unexpected claude run");
                (*status, text.to_string())
            })
            .unwrap();
        (results, calls)
    }

    #[test]
    fn until_is_later_today_or_tomorrow() {
        assert_eq!(parse_until("23:30", start()), Ok(at(1, 23, 30)));
        assert_eq!(parse_until("7:00", start()), Ok(at(2, 7, 0)));
        assert_eq!(parse_until("23:00", start()), Ok(at(2, 23, 0)));
        for bad in ["7", "25:00", "07:60", "seven", "+7:00", "07:5", "007:00"] {
            assert!(parse_until(bad, start()).is_err(), "{bad}");
        }
    }

    #[test]
    fn classifies_runs() {
        let noisy = "warning {x}\n{\"result\": \" done \", \"is_error\": false}\ntrailing";
        assert_eq!(classify(noisy, "", Some(0)), (Status::Ok, "done".into()));
        let limit = r#"{"result": "You hit your usage limit", "is_error": true}"#;
        assert_eq!(classify(limit, "", Some(1)).0, Status::Limit);
        let turns = r#"{"is_error": true, "subtype": "error_max_turns"}"#;
        assert_eq!(
            classify(turns, "", Some(1)),
            (Status::Error, "error_max_turns".into())
        );
        assert_eq!(
            classify("garbage", "API 529 overloaded", Some(1)).0,
            Status::Limit
        );
        assert_eq!(
            classify("", "not logged in", Some(1)),
            (Status::Error, "not logged in".into())
        );
        assert_eq!(classify("", "failed to generate", Some(1)).0, Status::Error);
        assert!(classify("", "", Some(3)).1.contains("code 3"));
        assert_eq!(
            classify("", &"é".repeat(700), Some(1)).1.chars().count(),
            600
        );
    }

    #[test]
    fn limit_is_retried_and_report_written() {
        let dir = scratch("retry");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let replies = [(Status::Limit, "usage limit"), (Status::Ok, "all done")];
        let (results, calls) = play(
            &night(&dir, &out, &clock, 480),
            &tasks(&["fix bug/1"]),
            &replies,
        );
        assert_eq!(
            results,
            [("fix bug/1".to_string(), Status::Ok, "all done".to_string())]
        );
        assert_eq!(*clock.sleeps.borrow(), [20 * 60]);
        assert!(calls[0].0.starts_with(PREAMBLE));
        assert!(
            fs::read_to_string(out.join("01-fix-bug-1.md"))
                .unwrap()
                .contains("status: ok")
        );
        assert!(
            fs::read_to_string(out.join("morning-report.md"))
                .unwrap()
                .contains("all done")
        );
        assert!(
            fs::read_to_string(out.join("nightshift.log"))
                .unwrap()
                .contains("retry in 20 min")
        );
        assert_eq!(exit_code(&results), 0);
    }

    #[test]
    fn never_retries_past_stop_and_skips_later_tasks() {
        let dir = scratch("stop");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let replies = [(Status::Error, "boom"), (Status::Error, "boom")];
        let (results, calls) = play(
            &night(&dir, &out, &clock, 30),
            &tasks(&["a", "b"]),
            &replies,
        );
        assert_eq!(
            [results[0].1, results[1].1],
            [Status::Error, Status::Skipped]
        );
        assert_eq!(*clock.sleeps.borrow(), [20 * 60, 10 * 60]); // the last wait ends at the stop time
        assert_eq!(calls.len(), 2);
        assert!(
            fs::read_to_string(out.join("morning-report.md"))
                .unwrap()
                .contains("b (skipped)")
        );
        assert_eq!(exit_code(&results), 1);
    }

    #[test]
    fn timeout_moves_on() {
        let dir = scratch("timeout");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let mut night = night(&dir, &out, &clock, 480);
        night.preamble = false;
        let replies = [(Status::Timeout, "too long"), (Status::Ok, "fine")];
        let (results, calls) = play(&night, &tasks(&["a", "b"]), &replies);
        assert_eq!([results[0].1, results[1].1], [Status::Timeout, Status::Ok]);
        assert!(clock.sleeps.borrow().is_empty());
        assert_eq!(calls[1].0, "do b");
        assert_eq!(calls[0].1, Duration::from_secs(120 * 60));
    }

    #[test]
    fn a_task_started_near_the_stop_time_gets_the_minimum() {
        let dir = scratch("minimum");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let (_, calls) = play(
            &night(&dir, &out, &clock, 1),
            &tasks(&["a"]),
            &[(Status::Ok, "")],
        );
        assert_eq!(calls[0].1, MIN_TASK);
    }

    #[test]
    fn report_exists_even_if_a_later_task_crashes_the_run() {
        let dir = scratch("crash");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let night = night(&dir, &out, &clock, 480);
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            night.run(&tasks(&["a", "b"]), &mut |prompt, _, _| {
                assert!(!prompt.ends_with("do b"), "crash");
                (Status::Ok, "first".into())
            })
        }));
        assert!(crashed.is_err());
        assert!(
            fs::read_to_string(out.join("morning-report.md"))
                .unwrap()
                .contains("first")
        );
    }

    #[test]
    fn waits_for_the_file() {
        let dir = scratch("wait");
        fs::create_dir(dir.join("sub")).unwrap();
        let log = dir.join("sub").join("build.log");
        fs::write(&log, "PASS").unwrap();
        let write = || fs::write(&log, "PASS PASS BUILD OK").unwrap();
        let clock = FakeClock {
            on_sleep: &write,
            ..FakeClock::new()
        };
        let queue = r#"[{"name": "a", "prompt": "p", "cwd": "sub", "wait_for_file":
            {"path": "build.log", "contains": "BUILD OK", "count_of": "PASS", "min_count": 2}}]"#;
        fs::write(dir.join("queue.json"), format!("\u{feff}{queue}")).unwrap();
        let queue = load_queue(&dir.join("queue.json"), &dir).unwrap();
        let out = dir.join("out");
        let (results, calls) = play(&night(&dir, &out, &clock, 60), &queue, &[(Status::Ok, "x")]);
        assert_eq!(results[0].1, Status::Ok);
        assert_eq!(*clock.sleeps.borrow(), [WAIT_POLL.as_secs()]);
        assert_eq!(calls[0].2, dir.join("sub"));
    }

    #[test]
    fn a_file_that_never_appears_skips_the_task() {
        let dir = scratch("never");
        let (out, clock) = (dir.join("out"), FakeClock::new());
        let mut queue = tasks(&["a"]);
        queue[0].wait = Some(Wait {
            path: "nope".into(),
            contains: String::new(),
            count: None,
        });
        let (results, calls) = play(&night(&dir, &out, &clock, 6), &queue, &[]);
        assert_eq!(results[0].1, Status::Skipped);
        assert!(results[0].2.contains("nope"));
        assert!(calls.is_empty());
        assert_eq!(clock.sleeps.borrow().iter().sum::<u64>(), 360);
    }

    #[test]
    fn rejects_bad_queues() {
        let dir = scratch("bad-queue");
        let cases = [
            ("{}", "non-empty JSON list"),
            ("[]", "non-empty JSON list"),
            ("[", "cannot read queue"),
            ("[1]", "must be an object"),
            (r#"[{"name": "a"}]"#, "prompt"),
            (r#"[{"name": " ", "prompt": "p"}]"#, "name"),
            (
                r#"[{"name": "a", "prompt": "p", "wait_for": {}}]"#,
                "unknown key",
            ),
            (r#"[{"name": "a", "prompt": "p", "cwd": "missing"}]"#, "cwd"),
            (
                r#"[{"name": "a", "prompt": "p", "wait_for_file": {}}]"#,
                "path",
            ),
            (
                r#"[{"name": "a", "prompt": "p", "wait_for_file": {"path": "f", "contain": "x"}}]"#,
                "unknown",
            ),
            (
                r#"[{"name": "a", "prompt": "p", "wait_for_file": {"path": "f", "contains": 1}}]"#,
                "contains",
            ),
            (
                r#"[{"name": "a", "prompt": "p", "wait_for_file": {"path": "f", "min_count": 2}}]"#,
                "go together",
            ),
        ];
        let path = dir.join("queue.json");
        for (queue, message) in cases {
            fs::write(&path, queue).unwrap();
            let error = load_queue(&path, &dir).unwrap_err();
            assert!(error.contains(message), "{queue}: {error}");
        }
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(safe_name("fix: bug/1?"), "fix-bug-1");
        assert_eq!(safe_name("../.."), "task");
        assert_eq!(safe_name(&"x".repeat(90)).len(), 60);
    }

    /// The shell starts a second process, as claude.cmd starts node. Both must be gone after a timeout.
    #[test]
    fn timeout_stops_the_whole_process_tree() {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let dir = scratch("tree");
        // an unusual number marks our grandchild in the process list
        let (shell, flag, script, marker) = if cfg!(windows) {
            ("cmd", "/C", "ping -n 30 -w 4327 127.0.0.1", "4327")
        } else {
            ("sh", "-c", "sleep 30.4327; true", "30.4327")
        };
        let mut cmd = Command::new(shell);
        cmd.args([flag, script]);
        let began = Instant::now();
        let (status, _) = run_claude(cmd, "", Duration::from_secs(2), &dir).unwrap();
        assert_eq!(status, Status::Timeout);
        assert!(began.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(500));
        let mut sys = System::new();
        let what = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
        let left = sys
            .processes()
            .values()
            .filter(|p| p.cmd().iter().any(|a| a.to_string_lossy() == marker));
        assert_eq!(left.count(), 0);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "temporary files left behind"
        );
    }

    #[test]
    fn a_run_that_cannot_start_is_an_error() {
        let dir = scratch("no-start");
        let cmd = Command::new(dir.join("no-such-program"));
        assert!(run_claude(cmd, "", Duration::from_secs(1), &dir).is_err());
    }
}
