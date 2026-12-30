//! heavy: a first-in-first-out queue for heavy jobs on a small machine.
//!
//! ```text
//! heavy --need-gb 3 [--idle] [--label build] [--no-wait] [--stall-min 20] [--port 8080] -- npm run build
//! heavy --list              show the queue (running, queued, suspect, last 5 finished)
//! heavy --cancel <id>       drop a queued job, or kill a running one (whole process tree)
//! heavy --retry <id>        queue a suspect or finished job again, at the front
//! heavy --log <id>          print a job's log
//! heavy --runner            the runner (started for you; put it in your login items to resume after a reboot)
//! ```
//!
//! How it works:
//! * Adding a job writes it to `queue.json` in the queue folder (`$HEAVY_HOME`, else `%LOCALAPPDATA%\heavy` on Windows,
//!   `$XDG_STATE_HOME/heavy` or `~/.local/state/heavy` elsewhere), atomically and under a lock. If no runner is alive one
//!   is started, detached. Nothing is lost when the adding terminal closes, the laptop sleeps or reboots.
//! * By default the adder then waits, streams the job's log and exits with the job's exit code. `--no-wait` returns.
//! * One runner takes jobs in order, one at a time. It waits until free RAM >= the job's `--need-gb`, then starts it at
//!   below-normal priority (lowest with `--idle`) in the adder's folder with the adder's environment.
//! * Backfill: when the head of the queue does not fit in free RAM, the first later job that does fit runs instead (a
//!   0 GB job always fits). Still one job at a time; the head keeps its place.
//! * Stall guard: a job whose log has not grown AND whose processes used no CPU or disk for `--stall-min` minutes
//!   (default 20, 0 = off) is killed with its whole tree and goes to the BACK of the queue. A laptop sleep never counts.
//! * Cut-off recovery: a running job whose process vanished (reboot, runner killed) goes back to the FRONT; so does a
//!   job that failed right after the laptop slept. At most 3 reruns. On Windows, if the System log shows a crash
//!   (Kernel-Power 41 / unexpected shutdown 6008) after the job started, the job is marked `suspect` and is NOT rerun on
//!   its own: rerunning the job that was running when the machine froze tends to freeze it again. `--retry` reruns it.
//! * Before a rerun, leftovers of the earlier attempt are killed and the TCP ports it listened on are freed.
//! * Notifications: set `HEAVY_NOTIFY` to a shell command; it runs on every start/finish with `HEAVY_EVENT`,
//!   `HEAVY_JOB`, `HEAVY_LABEL` and `HEAVY_MESSAGE` in its environment (e.g. `curl -d "$HEAVY_MESSAGE" ntfy.sh/topic`).

use clap::Parser;
use lowram_agents::{keep_awake, no_window, now};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Like std's, but a reader that stops early (`heavy --list | head`) ends the output, not the program.
macro_rules! println {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

const KEEP_FINISHED: usize = 50;
const MAX_RERUNS: u32 = 3;
const SLEEP_GAP: f64 = 60.0; // a tick gap longer than this means the machine slept
/// How often a running job's bookkeeping runs (3 s; `HEAVY_TICK_MS` shortens it, for tests). An idle runner looks
/// for new work every third of it (1 s), and a job ending is noticed within 0.25 s.
fn tick_len() -> Duration {
    let ms = std::env::var("HEAVY_TICK_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000u64);
    Duration::from_millis(ms.max(50))
}
/// The runner leaves after this long with nothing queued or running (`HEAVY_IDLE_EXIT_SEC`, default 30 min).
fn idle_exit() -> f64 {
    std::env::var("HEAVY_IDLE_EXIT_SEC")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30.0 * 60.0)
}

// ---- the queue file ------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Status {
    Queued,
    Running,
    Done,
    Failed,
    Suspect,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Job {
    id: u64,
    cmd: Vec<String>,
    cwd: String,
    need_gb: f64,
    #[serde(default)]
    idle: bool,
    #[serde(default)]
    label: Option<String>,
    added: f64,
    status: Status,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    started: Option<f64>,
    #[serde(default)]
    ended: Option<f64>,
    #[serde(default)]
    exit: Option<i64>,
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    stalls: u32,
    #[serde(default)]
    ports: Vec<u16>,
    /// (pid, start time, name) of every process the job started, so a rerun can clean up exactly those.
    #[serde(default)]
    procs: Vec<(u32, u64, String)>,
    #[serde(default = "default_stall")]
    stall_min: f64,
    #[serde(default)]
    cancelled: bool,
}

fn default_stall() -> f64 {
    20.0
}

#[derive(Serialize, Deserialize, Debug)]
struct State {
    #[serde(default)]
    jobs: Vec<Job>,
    #[serde(default = "one")]
    next_id: u64,
}

fn one() -> u64 {
    1
}

impl Default for State {
    fn default() -> Self {
        State {
            jobs: vec![],
            next_id: 1,
        }
    }
}

impl State {
    fn find(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }
    fn take(&mut self, id: u64) -> Option<Job> {
        let i = self.jobs.iter().position(|j| j.id == id)?;
        Some(self.jobs.remove(i))
    }
}

fn home() -> PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        if let Some(h) = std::env::var_os("HEAVY_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(h);
        }
        if cfg!(windows)
            && let Some(d) = std::env::var_os("LOCALAPPDATA")
        {
            return PathBuf::from(d).join("heavy");
        }
        if let Some(d) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(d).join("heavy");
        }
        let user = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap_or_else(|| ".".into());
        PathBuf::from(user)
            .join(".local")
            .join("state")
            .join("heavy")
    })
    .clone()
}

fn log_path(id: u64) -> PathBuf {
    home().join(format!("{id}.log"))
}

fn env_path(id: u64) -> PathBuf {
    home().join(format!("{id}.env.json"))
}

/// Try to take an exclusive lock, `tries` times, 50 ms apart.
fn try_lock(f: &File, tries: u32) -> bool {
    for i in 0..tries {
        if f.try_lock().is_ok() {
            return true;
        }
        if i + 1 < tries {
            sleep(Duration::from_millis(50));
        }
    }
    false
}

/// Create the queue folder, private to this user: job logs, commands and saved environments live there. On Unix it
/// is made 0700 (and tightened if it already exists); on Windows the per-user app data folder is already private.
fn ensure_home() -> std::io::Result<PathBuf> {
    let dir = home();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let meta = fs::metadata(&dir)?;
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Hold the queue lock, hand the state to `f`, then save it again (atomic replace). Old finished jobs are pruned.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> std::io::Result<R> {
    let dir = ensure_home()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("queue.lock"))?;
    if !try_lock(&lock, 600) {
        return Err(std::io::Error::other("queue lock busy for 30 s"));
    }
    let qfile = dir.join("queue.json");
    let before = fs::read(&qfile).ok();
    let mut s: State = match &before {
        None => State::default(),
        Some(b) => serde_json::from_slice(b).unwrap_or_else(|_| {
            // never overwrite a queue we can't read: keep it beside the fresh one for a human to look at
            let keep = dir.join(format!("queue.json.unreadable-{}", now() as u64));
            let _ = fs::write(&keep, b);
            State::default()
        }),
    };
    let out = f(&mut s);
    let finished: Vec<u64> = s
        .jobs
        .iter()
        .filter(|j| matches!(j.status, Status::Done | Status::Failed))
        .map(|j| j.id)
        .collect();
    if finished.len() > KEEP_FINISHED {
        let drop: HashSet<u64> = finished[..finished.len() - KEEP_FINISHED]
            .iter()
            .copied()
            .collect();
        s.jobs.retain(|j| !drop.contains(&j.id));
    }
    let bytes = serde_json::to_vec_pretty(&s)?;
    if before.as_deref() == Some(&bytes[..]) {
        return Ok(out); // unchanged (the idle runner checks every second): no disk write
    }
    let tmp = dir.join(format!("queue.json.{}.tmp", std::process::id()));
    fs::write(&tmp, &bytes)?;
    // a reader (antivirus, an editor) holding queue.json open makes the replace fail for a moment on Windows
    let mut tries = 0;
    loop {
        match fs::rename(&tmp, &qfile) {
            Ok(()) => break,
            Err(e) if tries < 40 => {
                tries += 1;
                let _ = e;
                sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    drop(lock); // releases the lock
    Ok(out)
}

fn state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    match with_state(f) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[heavy] queue file error: {e}");
            std::process::exit(1);
        }
    }
}

// ---- the runner lock ------------------------------------------------------------------------

static RUNLOCK: OnceLock<File> = OnceLock::new();

fn open_runner_lock() -> Option<File> {
    ensure_home().ok()?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home().join("runner.lock"))
        .ok()
}

/// Exactly one runner: it holds runner.lock for its whole life. The OS drops the lock when the process dies, so a
/// crash never leaves it stuck (a pid file alone let a second runner through when the pid check raced).
fn hold_runner_lock() -> bool {
    if RUNLOCK.get().is_some() {
        return true;
    }
    let Some(f) = open_runner_lock() else {
        return false;
    };
    if try_lock(&f, 20) {
        let _ = RUNLOCK.set(f);
        true
    } else {
        false
    }
}

fn runner_alive() -> bool {
    if RUNLOCK.get().is_some() {
        return true;
    }
    let Some(f) = open_runner_lock() else {
        return false;
    };
    if f.try_lock().is_ok() {
        let _ = f.unlock();
        false
    } else {
        true
    }
}

fn start_runner() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut c = Command::new(exe);
    c.arg("--runner")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use lowram_agents::winflags::*;
        use std::os::windows::process::CommandExt;
        c.creation_flags(DETACHED | NEW_GROUP | NO_WINDOW);
        // Windows children inherit every inheritable handle, Stdio::null or not. Without this the long-lived runner
        // kept the adder's stdout pipe open, so `heavy --no-wait ... | tee` (or any caller reading heavy's output)
        // hung until the runner exited. The adder still writes to these handles; only inheritance is switched off.
        unsafe {
            use windows_sys::Win32::Foundation::{
                HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            };
            use windows_sys::Win32::System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            };
            for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let h = GetStdHandle(which);
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // a new session: closing the terminal (SIGHUP) does not take the runner down
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    if let Err(e) = c.spawn() {
        eprintln!("[heavy] could not start the runner: {e}");
    }
}

// ---- processes ------------------------------------------------------------------------------

fn free_gb() -> f64 {
    let mut s = System::new();
    s.refresh_memory();
    s.available_memory() as f64 / (1u64 << 30) as f64
}

fn procs() -> System {
    let mut s = System::new();
    s.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cpu().with_disk_usage(),
    );
    s
}

/// Is `pid` running? With `born_by` (when we know our process existed by then, i.e. its start time), a process that
/// was created later is a reused pid, not ours (pids are reused after a reboot).
fn pid_alive(sys: &System, pid: u32, born_by: Option<f64>) -> bool {
    match sys.process(Pid::from_u32(pid)) {
        None => false,
        Some(p) => match born_by {
            Some(t) if p.start_time() > 0 => (p.start_time() as f64) <= t + 5.0,
            _ => true,
        },
    }
}

/// The pid and every descendant, root first.
fn tree(sys: &System, pid: u32) -> Vec<u32> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for (p, proc_) in sys.processes() {
        if let Some(parent) = proc_.parent() {
            kids.entry(parent.as_u32()).or_default().push(p.as_u32());
        }
    }
    let mut out = vec![];
    if sys.process(Pid::from_u32(pid)).is_none() {
        return out;
    }
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        if out.contains(&p) {
            continue; // pid reuse can make a cycle
        }
        out.push(p);
        stack.extend(kids.get(&p).cloned().unwrap_or_default());
    }
    out
}

fn job_tree(sys: &System, pid: u32) -> Vec<(u32, u64, String)> {
    tree(sys, pid)
        .into_iter()
        .filter_map(|p| {
            sys.process(Pid::from_u32(p))
                .map(|q| (p, q.start_time(), q.name().to_string_lossy().into_owned()))
        })
        .collect()
}

fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        // taskkill /T also reaches children whose parent link sysinfo can't see
        let _ = no_window(Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let sys = procs();
        for p in tree(&sys, pid).into_iter().rev() {
            if let Some(q) = sys.process(Pid::from_u32(p)) {
                q.kill();
            }
        }
    }
}

/// CPU seconds + disk MB of a job and all its children. A job that prints nothing but is still downloading or
/// computing keeps moving this number, so the stall guard leaves it alone.
fn tree_activity(sys: &System, pid: u32) -> Option<f64> {
    let t = tree(sys, pid);
    if t.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for p in t {
        if let Some(q) = sys.process(Pid::from_u32(p)) {
            total += q.accumulated_cpu_time() as f64 / 1000.0;
            let d = q.disk_usage();
            total += (d.total_read_bytes + d.total_written_bytes) as f64 / 1e6;
        }
    }
    Some((total * 10.0).round() / 10.0)
}

/// {port: pid} of listening TCP sockets, from the OS's own tool (no extra dependency, works on all three).
fn listening() -> BTreeMap<u16, u32> {
    let mut out = BTreeMap::new();
    #[cfg(windows)]
    let r = no_window(Command::new("netstat").args(["-ano"]))
        .stdin(Stdio::null())
        .output();
    #[cfg(target_os = "linux")]
    let r = Command::new("ss")
        .args(["-ltnpH"])
        .stdin(Stdio::null())
        .output();
    #[cfg(all(unix, not(target_os = "linux")))]
    let r = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"])
        .stdin(Stdio::null())
        .output();
    let Ok(r) = r else { return out };
    let text = String::from_utf8_lossy(&r.stdout);
    let port_of = |addr: &str| addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
    #[cfg(windows)]
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 5
            && f[0] == "TCP"
            && f[3] == "LISTENING"
            && let (Some(port), Ok(pid)) = (port_of(f[1]), f[4].parse::<u32>())
        {
            out.insert(port, pid);
        }
    }
    #[cfg(target_os = "linux")]
    for line in text.lines() {
        // LISTEN 0 511 0.0.0.0:8080 0.0.0.0:* users:(("node",pid=1234,fd=20))
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 4 {
            let pid = line
                .split("pid=")
                .nth(1)
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next());
            if let (Some(port), Some(Ok(pid))) = (port_of(f[3]), pid.map(|p| p.parse::<u32>())) {
                out.insert(port, pid);
            }
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut pid = 0u32;
        for line in text.lines() {
            if let Some(p) = line.strip_prefix('p') {
                pid = p.parse().unwrap_or(0);
            } else if let Some(port) = line.strip_prefix('n').and_then(port_of) {
                out.insert(port, pid);
            }
        }
    }
    let _ = port_of;
    out
}

/// Before a rerun: kill what is still alive of the earlier attempt (same pid AND start time, so a reused pid is never
/// hit), then free every port it listened on. Returns what was done, for the log.
fn clear_leftovers(job: &Job) -> Vec<String> {
    let mut did = vec![];
    let sys = procs();
    for (pid, born, name) in &job.procs {
        if let Some(p) = sys.process(Pid::from_u32(*pid))
            && p.start_time().abs_diff(*born) <= 1
        {
            kill_tree(*pid);
            did.push(format!("killed leftover {name} pid {pid}"));
        }
    }
    if !job.ports.is_empty() {
        let held = listening();
        let me = std::process::id();
        for port in &job.ports {
            if let Some(&pid) = held.get(port)
                && pid > 4
                && pid != me
            {
                let name = sys
                    .process(Pid::from_u32(pid))
                    .map(|p| p.name().to_string_lossy().into_owned())
                    .unwrap_or_else(|| "?".into());
                kill_tree(pid);
                did.push(format!("freed port {port} (killed {name} pid {pid})"));
            }
        }
    }
    if !did.is_empty() {
        sleep(Duration::from_secs(1)); // let the OS release the sockets
    }
    did
}

/// Windows' CreateProcess only adds `.exe`, never PATHEXT, so a bare `npm` (npm.cmd) fails with "not found". A bare
/// program name with no `.exe` on the job's PATH is resolved through PATH + PATHEXT the way a shell does. Anything that
/// already works (a path, an extension, a name with an .exe on PATH) is left alone. No-op off Windows.
fn resolve(cmd: &[String], env: &HashMap<String, String>) -> Vec<String> {
    if !cfg!(windows) || cmd.is_empty() {
        return cmd.to_vec();
    }
    let prog = &cmd[0];
    let p = Path::new(prog);
    if p.parent().is_some_and(|d| !d.as_os_str().is_empty()) || p.extension().is_some() {
        return cmd.to_vec();
    }
    let get = |k: &str| {
        env.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.clone())
    };
    let path = get("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = path
        .split(';')
        .map(|d| d.trim().trim_matches('"'))
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect();
    if dirs.iter().any(|d| d.join(format!("{prog}.exe")).is_file()) {
        return cmd.to_vec();
    }
    let exts = get("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    for d in &dirs {
        for e in exts.split(';').filter(|e| !e.is_empty()) {
            let f = d.join(format!("{prog}{}", e.to_lowercase()));
            if f.is_file() {
                let mut out = vec![f.to_string_lossy().into_owned()];
                out.extend(cmd[1..].iter().cloned());
                return out;
            }
        }
    }
    cmd.to_vec()
}

/// Time (epoch) of the latest crash Windows logged after `t`: Kernel-Power 41 (rebooted without a clean shutdown) or
/// EventLog 6008 (previous shutdown was unexpected). None when there was none, the log can't be read, or not Windows.
fn crashed_since(t: Option<f64>) -> Option<f64> {
    let t = t?;
    if !cfg!(windows) {
        return None;
    }
    let r = no_window(Command::new("wevtutil").args([
        "qe",
        "System",
        "/q:*[System[(EventID=41 or EventID=6008)]]",
        "/rd:true",
        "/c:5",
        "/f:xml",
    ]))
    .stdin(Stdio::null())
    .output()
    .ok()?;
    let text = String::from_utf8_lossy(&r.stdout);
    text.split("SystemTime='")
        .skip(1)
        .filter_map(|s| s.split('\'').next())
        .filter_map(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis() as f64 / 1000.0)
        .filter(|&x| x >= t)
        .reduce(f64::max)
}

// ---- notifications --------------------------------------------------------------------------

fn rlog(msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home().join("runner.log"))
    {
        let _ = writeln!(
            f,
            "{} {msg}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
    }
}

/// Run the user's HEAVY_NOTIFY command (from the job's saved environment, else the runner's). Never fails the job.
fn notify(job: &Job, event: &str, message: &str) {
    let env = load_env(job.id);
    let cmd = env
        .as_ref()
        .and_then(|e| e.get("HEAVY_NOTIFY").cloned())
        .or_else(|| std::env::var("HEAVY_NOTIFY").ok())
        .filter(|c| !c.trim().is_empty());
    let Some(cmd) = cmd else { return };
    let mut c = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", &cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &cmd]);
        c
    };
    no_window(&mut c)
        .env("HEAVY_EVENT", event)
        .env("HEAVY_JOB", job.id.to_string())
        .env("HEAVY_LABEL", job.label.clone().unwrap_or_default())
        .env("HEAVY_MESSAGE", message)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match c.spawn() {
        Ok(mut ch) => {
            // wait at most 30 s; a hung notifier must not hold the queue
            for _ in 0..300 {
                if let Ok(Some(_)) = ch.try_wait() {
                    return;
                }
                sleep(Duration::from_millis(100));
            }
            let _ = ch.kill();
            rlog(&format!("job {}: notify command timed out", job.id));
        }
        Err(e) => rlog(&format!("job {}: notify command failed: {e}", job.id)),
    }
}

fn short(cmd: &[String], n: usize) -> String {
    let t = cmd.join(" ");
    if t.chars().count() <= n {
        t
    } else {
        t.chars().take(n - 1).collect::<String>() + "…"
    }
}

fn label(job: &Job) -> String {
    match &job.label {
        Some(l) => format!("#{} ({l})", job.id),
        None => format!("#{}", job.id),
    }
}

// ---- running a job --------------------------------------------------------------------------

/// The adder's environment (PATH, keys set in its shell), saved beside the job. It can hold secrets, so the file is
/// private to the user (0600 on Unix; the per-user app data folder on Windows) and deleted once the job is finished.
fn save_env(id: u64) -> std::io::Result<()> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let p = env_path(id);
    let mut o = OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(&p)?.write_all(&serde_json::to_vec(&env)?)
}

fn load_env(id: u64) -> Option<HashMap<String, String>> {
    fs::read(env_path(id))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// A job process we watch: our own child, or (after a runner restart) just its pid.
enum Watched {
    Child(Child),
    Pid(u32, Option<f64>),
}

impl Watched {
    fn pid(&self) -> u32 {
        match self {
            Watched::Child(c) => c.id(),
            Watched::Pid(p, _) => *p,
        }
    }
    /// None while running, else the exit code (-1 when it is unknown: an adopted process that is gone).
    fn code(&mut self) -> Option<i64> {
        match self {
            Watched::Child(c) => match c.try_wait() {
                Ok(Some(s)) => Some(s.code().map(i64::from).unwrap_or(-1)),
                Ok(None) => None,
                Err(_) => Some(-1),
            },
            Watched::Pid(p, born) => {
                let mut s = System::new();
                s.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(*p)]), true);
                if pid_alive(&s, *p, *born) {
                    None
                } else {
                    Some(-1)
                }
            }
        }
    }
}

fn run_job(job: Job, wake: &mut Wake) {
    let id = job.id;
    let mut log = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(id))
    {
        Ok(f) => f,
        Err(e) => return fail_start(id, &format!("cannot open log: {e}")),
    };
    if job.attempts > 0 || !job.ports.is_empty() {
        if job.attempts > 0 {
            let _ = writeln!(log, "\n[heavy] rerun, attempt {}", job.attempts + 1);
        }
        for line in clear_leftovers(&job) {
            let _ = writeln!(log, "[heavy] {line}");
            rlog(&format!("job {id}: {line}"));
        }
    }
    let mut env = load_env(id).unwrap_or_else(|| std::env::vars().collect());
    // the stall guard watches the log grow, so Python jobs write it unbuffered
    env.entry("PYTHONUNBUFFERED".into())
        .or_insert_with(|| "1".into());
    let cmd = resolve(&job.cmd, &env);
    let (Ok(out), Ok(err)) = (log.try_clone(), log.try_clone()) else {
        return fail_start(id, "cannot share the log handle");
    };
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..])
        .current_dir(&job.cwd)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(windows)]
    {
        use lowram_agents::winflags::*;
        use std::os::windows::process::CommandExt;
        c.creation_flags(if job.idle { IDLE } else { BELOW_NORMAL } | NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let nice = if job.idle { 19 } else { 10 };
        unsafe {
            c.pre_exec(move || {
                libc::nice(nice);
                Ok(())
            });
        }
    }
    let child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            drop(log);
            return fail_start(id, &format!("{} ({e})", cmd[0]));
        }
    };
    drop(log);
    let pid = child.id();
    let more = state(|s| {
        if let Some(j) = s.find(id) {
            j.status = Status::Running;
            j.pid = Some(pid);
            j.started = Some(now());
        }
        s.jobs.iter().filter(|j| j.status == Status::Queued).count()
    });
    rlog(&format!("job {id} started pid {pid}"));
    notify(
        &job,
        "start",
        &format!(
            "heavy job {} started: {} ({more} more queued)",
            label(&job),
            short(&job.cmd, 50)
        ),
    );
    if wake.pending && job.added < wake.time {
        wake.pending = false; // the first job after a sleep/reboot: nothing else to do, kept for future hooks
    }
    watch(job, Watched::Child(child), wake);
}

fn fail_start(id: u64, why: &str) {
    rlog(&format!("job {id} could not start: {why}"));
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(id))
        .and_then(|mut f| writeln!(f, "[heavy] could not start: {why}"));
    state(|s| {
        if let Some(j) = s.find(id) {
            j.status = Status::Failed;
            j.exit = Some(-1);
            j.ended = Some(now());
            j.pid = None;
        }
    });
    let _ = fs::remove_file(env_path(id));
}

/// One tick of the stall guard: (new last_size, new moved, stalled?). `limit_s` 0 = guard off.
fn stalled_for(size: u64, last_size: u64, moved: f64, now: f64, limit_s: f64) -> (u64, f64, bool) {
    if size != last_size {
        return (size, now, false);
    }
    (last_size, moved, limit_s > 0.0 && now - moved > limit_s)
}

struct Wake {
    pending: bool,
    time: f64,
}

fn watch(job: Job, mut w: Watched, wake: &mut Wake) {
    let id = job.id;
    let pid = w.pid();
    let limit_s = job.stall_min.max(0.0) * 60.0;
    let logp = log_path(id);
    let (mut last, mut slept) = (now(), false);
    let (mut last_size, mut moved, mut busy): (u64, f64, Option<f64>) = (u64::MAX, now(), None);
    let mut seen: Vec<(u32, u64, String)> = vec![];
    let mut seen_ports: Vec<u16> = vec![];
    let mut tick: u64 = 0;
    keep_awake(true, Some(pid));
    let code: Option<i64> = loop {
        if let Some(c) = w.code() {
            break Some(c);
        }
        if tick % 5 == 0 {
            // every 15 s (and right after the start): record processes + ports, sample activity
            let sys = procs();
            let new: Vec<_> = job_tree(&sys, pid)
                .into_iter()
                .filter(|p| !seen.iter().any(|s| s.0 == p.0))
                .collect();
            let mut ports = seen_ports.clone();
            if !new.is_empty() || tick == 0 || tick % 20 == 0 {
                seen.extend(new);
                let mine: HashSet<u32> = seen.iter().map(|p| p.0).collect();
                ports.extend(
                    listening()
                        .into_iter()
                        .filter(|(_, p)| mine.contains(p))
                        .map(|(port, _)| port),
                );
                ports.sort_unstable();
                ports.dedup();
                let (procs_now, ports_now) = (seen.clone(), ports.clone());
                state(|s| {
                    if let Some(j) = s.find(id) {
                        let skip = procs_now.len().saturating_sub(50);
                        j.procs = procs_now[skip..].to_vec();
                        let mut all: Vec<u16> =
                            j.ports.iter().chain(ports_now.iter()).copied().collect();
                        all.sort_unstable();
                        all.dedup();
                        j.ports = all;
                    }
                });
                seen_ports = ports;
            }
            if limit_s > 0.0 {
                // a quiet log is fine while the job still works (CPU or disk moving)
                if let Some(act) = tree_activity(&sys, pid) {
                    if busy.is_some_and(|b| b != act) {
                        moved = now();
                    }
                    busy = Some(act);
                }
            }
        }
        if limit_s > 0.0 {
            let size = fs::metadata(&logp).map(|m| m.len()).unwrap_or(last_size);
            let (ls, mv, stalled) = stalled_for(size, last_size, moved, now(), limit_s);
            last_size = ls;
            moved = mv;
            if stalled {
                rlog(&format!(
                    "job {id}: quiet for {:.0} min; killing it and requeueing at the back",
                    limit_s / 60.0
                ));
                kill_tree(pid);
                // reap it, so a killed child doesn't linger as a zombie on Unix
                for _ in 0..50 {
                    if w.code().is_some() {
                        break;
                    }
                    sleep(Duration::from_millis(100));
                }
                break None;
            }
        }
        tick += 1;
        // bookkeeping runs once a tick, but notice the job ending within a quarter second
        let slice = Duration::from_millis(250).min(tick_len());
        let mut waited = Duration::ZERO;
        while waited < tick_len() {
            sleep(slice);
            waited += slice;
            if w.code().is_some() {
                break;
            }
        }
        let t = now();
        if t - last > SLEEP_GAP {
            slept = true;
            wake.pending = true;
            wake.time = t;
            moved = t; // a sleep is not a stall
        }
        last = t;
    };
    keep_awake(false, None);
    match code {
        None => requeue_stalled(id, limit_s),
        Some(c) => finish(id, c, slept),
    }
}

/// Record the end of a job, or put it back at the front after a cut-off by sleep.
fn finish(id: u64, code: i64, slept: bool) {
    let done = state(|s| {
        let j = s.find(id)?;
        j.pid = None;
        j.ended = Some(now());
        j.exit = Some(code);
        if j.cancelled {
            j.status = Status::Failed;
        } else if code != 0 && slept && j.attempts < MAX_RERUNS {
            j.attempts += 1;
            j.status = Status::Queued;
            j.started = None;
            j.ended = None;
            j.exit = None;
            let j = s.take(id)?;
            s.jobs.insert(0, j);
            return None;
        } else {
            j.status = if code == 0 {
                Status::Done
            } else {
                Status::Failed
            };
        }
        Some(j.clone())
    });
    match done {
        None => rlog(&format!(
            "job {id} cut off by sleep (exit {code}); requeued at the front"
        )),
        Some(j) => {
            let mins =
                (j.ended.unwrap_or(0.0) - j.started.unwrap_or(j.ended.unwrap_or(0.0))) / 60.0;
            rlog(&format!("job {id} finished exit {code}"));
            notify(
                &j,
                if code == 0 { "done" } else { "failed" },
                &format!(
                    "heavy job {} finished in {mins:.0} min, exit {code}",
                    label(&j)
                ),
            );
            let _ = fs::remove_file(env_path(id));
        }
    }
}

/// A stalled job goes to the BACK of the queue (others go first); failed after MAX_RERUNS stalls.
fn requeue_stalled(id: u64, limit_s: f64) {
    let res = state(|s| {
        let j = s.find(id)?;
        j.pid = None;
        j.stalls += 1;
        let mins = limit_s / 60.0;
        let note = if j.cancelled || j.stalls > MAX_RERUNS {
            j.status = Status::Failed;
            j.ended = Some(now());
            j.exit = Some(-2);
            format!(
                "heavy job {} stalled {} times (quiet {mins:.0} min each), marked failed",
                label(j),
                j.stalls
            )
        } else {
            j.status = Status::Queued;
            j.started = None;
            j.ended = None;
            j.exit = None;
            let note = format!(
                "heavy job {} stalled (quiet {mins:.0} min), killed and requeued at the back",
                label(j)
            );
            let j = s.take(id)?;
            s.jobs.push(j);
            note
        };
        Some((s.jobs.iter().find(|j| j.id == id)?.clone(), note))
    });
    if let Some((j, note)) = res {
        rlog(&format!("job {id}: {note}"));
        notify(&j, "stalled", &note);
        if j.status == Status::Failed {
            let _ = fs::remove_file(env_path(id));
        }
    }
}

/// Runner start: sort out jobs still marked running. One whose process is alive is adopted; one whose process is gone
/// is `suspect` when Windows logged a crash after it started (never rerun on its own), else back at the front.
fn recover(
    s: &mut State,
    sys: &System,
    crashed: impl Fn(Option<f64>) -> Option<f64>,
) -> (Option<Job>, Vec<Job>) {
    let (mut adopt, mut suspects) = (None, vec![]);
    let running: Vec<u64> = s
        .jobs
        .iter()
        .filter(|j| j.status == Status::Running)
        .map(|j| j.id)
        .collect();
    for id in running {
        let j = s.find(id).expect("listed above").clone();
        if adopt.is_none() && j.pid.is_some_and(|p| pid_alive(sys, p, j.started)) {
            adopt = Some(j); // the job outlived an earlier runner: keep watching it
            continue;
        }
        let mut j = s.take(id).expect("listed above");
        j.pid = None;
        if let Some(crash) = crashed(j.started) {
            j.status = Status::Suspect;
            j.ended = Some(crash);
            j.exit = None;
            rlog(&format!(
                "job {id} was running when the machine crashed; suspect, not rerun"
            ));
            suspects.push(j.clone());
            s.jobs.push(j);
            continue;
        }
        j.status = Status::Queued;
        j.started = None;
        j.attempts += 1;
        if j.attempts > MAX_RERUNS {
            j.status = Status::Failed;
            j.exit = Some(-1);
            j.ended = Some(now());
            s.jobs.push(j);
        } else {
            s.jobs.insert(0, j);
        }
        rlog(&format!("job {id} was cut off; recovered"));
    }
    (adopt, suspects)
}

/// The next job to start: the head of the queue when its RAM is free, else (backfill) the first later job that fits.
fn pick_job(jobs: &[Job], free: f64) -> Option<Job> {
    jobs.iter()
        .find(|j| j.status == Status::Queued && free >= j.need_gb)
        .cloned()
}

fn exe_stamp() -> Option<std::time::SystemTime> {
    std::env::current_exe()
        .ok()
        .and_then(|e| fs::metadata(e).ok())
        .and_then(|m| m.modified().ok())
}

fn runner() {
    let _ = ensure_home();
    if !hold_runner_lock() {
        return; // another runner is alive
    }
    let started_code = exe_stamp();
    let sys = procs();
    let (adopt, suspects) = state(|s| {
        let _ = fs::write(home().join("runner.pid"), std::process::id().to_string());
        recover(s, &sys, crashed_since)
    });
    drop(sys);
    rlog("runner started");
    let mut wake = Wake {
        pending: false,
        time: now(),
    };
    for j in &suspects {
        notify(
            j,
            "suspect",
            &format!(
                "heavy job {} was running when the machine crashed; not rerun on its own (heavy --retry {})",
                label(j),
                j.id
            ),
        );
    }
    if let Some(j) = adopt {
        let pid = j.pid.unwrap_or(0);
        let born = j.started;
        watch(j, Watched::Pid(pid, born), &mut wake);
    }
    let (mut last, mut idle_since) = (now(), now());
    loop {
        let t = now();
        if t - last > SLEEP_GAP {
            wake.pending = true;
            wake.time = t;
        }
        last = t;
        if exe_stamp() != started_code {
            rlog(
                "runner leaves: its binary changed on disk (the next heavy command starts the new one)",
            );
            return;
        }
        let (job, busy) = state(|s| {
            let busy = s
                .jobs
                .iter()
                .any(|j| matches!(j.status, Status::Queued | Status::Running));
            (pick_job(&s.jobs, free_gb()), busy)
        });
        match job {
            Some(job) => {
                run_job(job, &mut wake);
                last = now();
                idle_since = now();
            }
            None => {
                if busy {
                    idle_since = now();
                } else if now() - idle_since > idle_exit() {
                    rlog("runner leaves: nothing queued");
                    return;
                }
                sleep(tick_len() / 3); // an idle runner only reads a small file: picking up new work fast is worth it
            }
        }
    }
}

// ---- adder / list / cancel / retry ----------------------------------------------------------

fn age(t: f64) -> String {
    let d = (now() - t).max(0.0);
    if d >= 3600.0 {
        format!("{:.1}h", d / 3600.0)
    } else if d >= 60.0 {
        format!("{:.0}m", d / 60.0)
    } else {
        format!("{d:.0}s")
    }
}

fn row(j: &Job) -> String {
    format!(
        "  #{:<4} {:<12} {:>4} GB  {:>5} old  {}",
        j.id,
        short(&[j.label.clone().unwrap_or_else(|| "-".into())], 12),
        j.need_gb,
        age(j.added),
        short(&j.cmd, 60)
    )
}

fn show() {
    let jobs = state(|s| s.jobs.clone());
    let of = |st: Status| jobs.iter().filter(move |j| j.status == st);
    let run: Vec<_> = of(Status::Running).collect();
    println!(
        "{}",
        if run.is_empty() {
            "nothing running"
        } else {
            "RUNNING"
        }
    );
    for j in &run {
        println!("{}  (pid {})", row(j), j.pid.unwrap_or(0));
    }
    let que: Vec<_> = of(Status::Queued).collect();
    println!("QUEUED ({})", que.len());
    for j in &que {
        println!("{}", row(j));
    }
    let sus: Vec<_> = of(Status::Suspect).collect();
    if !sus.is_empty() {
        println!(
            "SUSPECT ({}): running when the machine crashed, not rerun on their own; heavy --retry <id>",
            sus.len()
        );
        for j in &sus {
            println!("{}", row(j));
        }
    }
    let mut fin: Vec<_> = jobs
        .iter()
        .filter(|j| matches!(j.status, Status::Done | Status::Failed))
        .collect();
    fin.sort_by(|a, b| a.ended.unwrap_or(0.0).total_cmp(&b.ended.unwrap_or(0.0)));
    println!("RECENT");
    for j in fin.iter().rev().take(5).rev() {
        let st = if j.status == Status::Done {
            "done"
        } else if j.cancelled {
            "cancelled"
        } else {
            "failed"
        };
        println!(
            "{}  -> {st}, exit {}",
            row(j),
            j.exit.map(|e| e.to_string()).unwrap_or_else(|| "-".into())
        );
    }
    let alive = runner_alive();
    println!(
        "runner: {}",
        if alive {
            "alive"
        } else {
            "not running (starts with the next job)"
        }
    );
    println!("queue folder: {}", home().display());
    // e.g. after a reboot: looking at the queue is enough to get it moving again, including a job that was running
    // when the machine went down (the new runner puts it back at the front)
    if !alive && (!que.is_empty() || !run.is_empty()) {
        start_runner();
        println!(
            "(started a runner for the {} unfinished job(s))",
            que.len() + run.len()
        );
    }
}

fn retry(id: u64) -> ExitCode {
    let ok = state(|s| {
        let Some(j) = s.find(id) else { return false };
        if matches!(j.status, Status::Queued | Status::Running) {
            return false;
        }
        let mut j = s.take(id).expect("found above");
        j.status = Status::Queued;
        j.pid = None;
        j.started = None;
        j.ended = None;
        j.exit = None;
        j.cancelled = false;
        j.attempts = j.attempts.max(1);
        s.jobs.insert(0, j);
        true
    });
    if !ok {
        println!("no finished or suspect job #{id}");
        return ExitCode::from(1);
    }
    if !env_path(id).exists() {
        let _ = save_env(id); // the old environment was deleted when it finished: use this shell's
    }
    if !runner_alive() {
        start_runner();
    }
    println!(
        "[heavy] job #{id} queued again at the front; log {}",
        log_path(id).display()
    );
    ExitCode::SUCCESS
}

fn cancel(id: u64) -> ExitCode {
    let kill = state(|s| {
        let j = s.find(id)?;
        match j.status {
            Status::Queued | Status::Suspect => {
                j.cancelled = true;
                j.status = Status::Failed;
                j.exit = Some(-9);
                j.ended = Some(now());
                Some(None)
            }
            Status::Running => {
                j.cancelled = true;
                Some(j.pid)
            }
            _ => None,
        }
    });
    match kill {
        None => {
            println!("no queued, running or suspect job #{id}");
            ExitCode::from(1)
        }
        Some(pid) => {
            match pid {
                Some(p) => kill_tree(p),
                None => {
                    let _ = fs::remove_file(env_path(id));
                }
            }
            println!("cancelled #{id}");
            ExitCode::SUCCESS
        }
    }
}

fn print_log(id: u64) -> ExitCode {
    match fs::read(log_path(id)) {
        Ok(b) => {
            let _ = std::io::stdout().write_all(&b);
            ExitCode::SUCCESS
        }
        Err(_) => {
            println!("no log for job #{id}");
            ExitCode::from(1)
        }
    }
}

fn add(a: &Args) -> ExitCode {
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let (id, ahead) = state(|s| {
        let id = s.next_id;
        s.next_id += 1;
        let mut ports = a.port.clone();
        ports.sort_unstable();
        ports.dedup();
        s.jobs.push(Job {
            id,
            cmd: a.cmd.clone(),
            cwd: cwd.clone(),
            need_gb: a.need_gb,
            idle: a.idle,
            label: a.label.clone(),
            added: now(),
            status: Status::Queued,
            pid: None,
            started: None,
            ended: None,
            exit: None,
            attempts: 0,
            stalls: 0,
            ports,
            procs: vec![],
            stall_min: a.stall_min,
            cancelled: false,
        });
        // the env file is written under the queue lock, so the runner never sees the job without it
        if let Err(e) = save_env(id) {
            eprintln!("[heavy] could not save the environment ({e}); the job gets the runner's");
        }
        (
            id,
            s.jobs
                .iter()
                .filter(|j| matches!(j.status, Status::Queued | Status::Running))
                .count()
                - 1,
        )
    });
    if !runner_alive() {
        start_runner();
    }
    println!(
        "[heavy] job #{id} queued ({ahead} ahead); log {}",
        log_path(id).display()
    );
    if a.no_wait {
        return ExitCode::SUCCESS;
    }
    let logp = log_path(id);
    let mut pos = 0u64;
    let mut out = std::io::stdout();
    loop {
        let (status, exit) = state(|s| {
            s.jobs
                .iter()
                .find(|j| j.id == id)
                .map(|j| (j.status, j.exit))
                .unwrap_or((Status::Failed, Some(1)))
        });
        if let Ok(mut f) = File::open(&logp)
            && f.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = vec![];
            if let Ok(n) = f.read_to_end(&mut buf) {
                pos += n as u64;
                let _ = out.write_all(&buf);
                let _ = out.flush();
            }
        }
        if matches!(status, Status::Done | Status::Failed) {
            let code = exit.unwrap_or(1);
            return ExitCode::from(if code == 0 {
                0
            } else {
                u8::try_from(code).ok().filter(|&c| c != 0).unwrap_or(1)
            });
        }
        if status == Status::Suspect {
            println!(
                "[heavy] job #{id} is suspect (the machine crashed while it ran); heavy --retry {id}"
            );
            return ExitCode::from(1);
        }
        if !runner_alive() {
            start_runner();
        }
        sleep(Duration::from_secs(1));
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "heavy",
    version,
    about = "A RAM-aware first-in-first-out queue for heavy jobs on a small machine.",
    after_help = "Examples:\n  heavy --need-gb 3 -- npm run build\n  heavy --need-gb 6 --idle --label render -- blender -b scene.blend -a\n  heavy --list"
)]
struct Args {
    /// Free RAM (GB) the job needs before it starts
    #[arg(long, default_value_t = 2.0)]
    need_gb: f64,
    /// Run at the lowest priority (pure background work)
    #[arg(long)]
    idle: bool,
    /// A short name shown in --list and notifications
    #[arg(long)]
    label: Option<String>,
    /// Queue the job and return at once instead of waiting and streaming its log
    #[arg(long)]
    no_wait: bool,
    /// Kill and requeue the job after this many minutes with no log output and no CPU/disk activity (0 = off)
    #[arg(long, default_value_t = 20.0)]
    stall_min: f64,
    /// A TCP port the job listens on, freed before a rerun (repeatable; ports are also detected while it runs)
    #[arg(long)]
    port: Vec<u16>,
    /// Show the queue
    #[arg(long)]
    list: bool,
    /// Drop a queued job, or kill a running one
    #[arg(long, value_name = "ID")]
    cancel: Option<u64>,
    /// Queue a suspect or finished job again, at the front
    #[arg(long, value_name = "ID")]
    retry: Option<u64>,
    /// Print a job's log
    #[arg(long, value_name = "ID")]
    log: Option<u64>,
    /// Run the queue runner in the foreground (normally started for you)
    #[arg(long)]
    runner: bool,
    /// The command to run, after --
    #[arg(last = true)]
    cmd: Vec<String>,
}

fn main() -> ExitCode {
    let a = Args::parse();
    if a.runner {
        runner();
        return ExitCode::SUCCESS;
    }
    if a.list {
        show();
        return ExitCode::SUCCESS;
    }
    if let Some(id) = a.cancel {
        return cancel(id);
    }
    if let Some(id) = a.retry {
        return retry(id);
    }
    if let Some(id) = a.log {
        return print_log(id);
    }
    if a.cmd.is_empty() {
        eprintln!(
            "nothing to run: put the command after --, e.g. heavy --need-gb 3 -- npm run build (see heavy --help)"
        );
        return ExitCode::from(2);
    }
    add(&a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: u64, gb: f64, st: Status) -> Job {
        Job {
            id,
            cmd: vec!["x".into()],
            cwd: ".".into(),
            need_gb: gb,
            idle: false,
            label: None,
            added: 0.0,
            status: st,
            pid: None,
            started: None,
            ended: None,
            exit: None,
            attempts: 0,
            stalls: 0,
            ports: vec![],
            procs: vec![],
            stall_min: 20.0,
            cancelled: false,
        }
    }

    #[test]
    fn a_big_job_waiting_for_ram_no_longer_blocks_small_ones() {
        let jobs = vec![
            q(1, 3.0, Status::Queued),
            q(2, 0.0, Status::Queued),
            q(3, 2.0, Status::Queued),
        ];
        assert_eq!(
            pick_job(&jobs, 4.0).unwrap().id,
            1,
            "head that fits runs first"
        );
        assert_eq!(
            pick_job(&jobs, 0.5).unwrap().id,
            2,
            "head that doesn't fit: first later job that fits"
        );
        let two = vec![q(1, 3.0, Status::Queued), q(3, 2.0, Status::Queued)];
        assert_eq!(pick_job(&two, 2.5).unwrap().id, 3);
        assert!(
            pick_job(&two, 1.0).is_none(),
            "nothing fits: nothing starts"
        );
        let fin = vec![q(9, 0.0, Status::Done), q(1, 3.0, Status::Queued)];
        assert_eq!(
            pick_job(&fin, 4.0).unwrap().id,
            1,
            "finished jobs are skipped"
        );
        let sus = vec![q(8, 0.0, Status::Suspect), q(1, 0.0, Status::Queued)];
        assert_eq!(
            pick_job(&sus, 4.0).unwrap().id,
            1,
            "suspect jobs are never picked"
        );
    }

    #[test]
    fn stall_guard_ticks() {
        assert!(
            !stalled_for(10, 10, 0.0, 30.0, 60.0).2,
            "quiet less than the limit"
        );
        assert!(
            stalled_for(10, 10, 0.0, 61.0, 60.0).2,
            "quiet past the limit"
        );
        assert_eq!(
            stalled_for(11, 10, 0.0, 61.0, 60.0),
            (11, 61.0, false),
            "log grew: clock restarts"
        );
        assert!(
            !stalled_for(10, 10, 0.0, 10_000.0, 0.0).2,
            "guard off never stalls"
        );
    }

    #[test]
    fn job_running_during_a_crash_is_suspect_not_rerun() {
        let sys = System::new(); // no processes known: every recorded pid counts as gone
        let crash_at = 1_000.0;
        let mut a = q(1, 0.0, Status::Running);
        a.pid = Some(999_999);
        a.started = Some(crash_at - 600.0);
        let mut b = q(2, 0.0, Status::Running);
        b.pid = Some(999_998);
        b.started = Some(crash_at + 600.0);
        let mut s = State {
            jobs: vec![a, b, q(3, 0.0, Status::Queued)],
            next_id: 4,
        };
        let (adopt, suspects) = recover(&mut s, &sys, |t| {
            t.filter(|&t| t < crash_at).map(|_| crash_at)
        });
        assert!(adopt.is_none());
        assert_eq!(suspects.iter().map(|j| j.id).collect::<Vec<_>>(), vec![1]);
        let st: HashMap<u64, Status> = s.jobs.iter().map(|j| (j.id, j.status)).collect();
        assert_eq!(st[&1], Status::Suspect);
        assert_eq!(st[&2], Status::Queued);
        assert_eq!(
            s.jobs[0].id, 2,
            "job cut off without a crash goes back to the front"
        );
        assert_eq!(
            pick_job(&s.jobs, 100.0).unwrap().id,
            2,
            "the runner never picks the suspect job"
        );
    }

    #[test]
    fn a_job_rerun_too_often_fails() {
        let sys = System::new();
        let mut a = q(1, 0.0, Status::Running);
        a.pid = Some(999_999);
        a.attempts = MAX_RERUNS;
        let mut s = State {
            jobs: vec![a],
            next_id: 2,
        };
        recover(&mut s, &sys, |_| None);
        assert_eq!(s.jobs[0].status, Status::Failed);
    }

    #[test]
    fn a_rerun_can_find_the_ports_the_last_attempt_held() {
        // the rerun of a server job once died on "address in use": its ports must be found to be freed (IPv4 and IPv6)
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let v6 = std::net::TcpListener::bind("[::1]:0").ok();
        let held = listening();
        let me = std::process::id();
        assert_eq!(
            held.get(&v4.local_addr().unwrap().port()),
            Some(&me),
            "IPv4 listener found: {held:?}"
        );
        if let Some(v6) = v6 {
            assert_eq!(
                held.get(&v6.local_addr().unwrap().port()),
                Some(&me),
                "IPv6 listener found: {held:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn npm_jobs_stop_failing_with_not_found() {
        let d = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("heavy-resolve-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        for f in ["tool.cmd", "both.cmd", "both.exe", "noext"] {
            File::create(d.join(f)).unwrap();
        }
        let env: HashMap<String, String> = [
            ("Path".to_string(), d.to_string_lossy().into_owned()),
            ("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string()),
        ]
        .into();
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resolve(&v(&["tool", "x"]), &env),
            vec![
                d.join("tool.cmd").to_string_lossy().into_owned(),
                "x".into()
            ]
        );
        assert_eq!(
            resolve(&v(&["both"]), &env),
            v(&["both"]),
            "name with an .exe on PATH left alone"
        );
        assert_eq!(
            resolve(&v(&["noext"]), &env),
            v(&["noext"]),
            "extension-less script never picked"
        );
        assert_eq!(
            resolve(&v(&["npm.cmd", "run"]), &env),
            v(&["npm.cmd", "run"])
        );
        assert_eq!(
            resolve(&v(&[r"C:\x\npm", "run"]), &env),
            v(&[r"C:\x\npm", "run"])
        );
        assert_eq!(resolve(&v(&["nope"]), &env), v(&["nope"]));
        let _ = fs::remove_dir_all(&d);
    }
}
