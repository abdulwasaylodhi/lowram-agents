//! review-gate: Claude Code hooks that make the agent review its own changes before finishing or committing.
//!
//! Detection reads the session's own transcript (JSONL, `transcript_path` in the hook input). `USAGE` below is the
//! user-facing description of what counts.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};

const USAGE: &str = r#"review-gate: make Claude Code review its own changes before finishing or committing.

Usage:
  review-gate stop              Stop hook: blocks finishing while files changed after the last review pass
  review-gate commit            PreToolUse hook (Bash|PowerShell): blocks `git commit` unless a review pass came
                                after the last change and the last commit
  review-gate pass "<note>"     record a review pass (run on its own, after the review)
  review-gate checklist         print the review checklist
  review-gate init [--global]   print the settings.json hooks snippet to paste (nothing is written)

How detection works:
  The hooks read the session's own transcript.
  A change is an Edit / Write / MultiEdit / NotebookEdit of a file inside the project, or a subagent that can edit
  files. Edits made by shell commands (sed, redirects, formatters) are NOT seen.
  A background subagent counts when it reports back, not while it is still working.
  A pass is a successful `review-gate pass` call whose output contains "REVIEW PASS RECORDED". A note that is too
  short is refused and does not count.

Project:
  The root is the git top-level of the hook's `cwd` (the nearest folder holding `.git`), or the `cwd` itself.
  REVIEW_GATE_ROOT overrides it; the hooks then only act while `cwd` is inside it.
  A `.review-gate` file marks a root too and wins over `.git`; REVIEW_GATE_CEILING names the topmost folder to look
  for one in.
  A `.review-gate-off` file in the root, or in a nested folder, turns the hooks off there.
  With REVIEW_GATE_ONLY_WITH_MARKER=1 the hooks act only in roots holding a `.review-gate` file (opt-in).

Never counted as changes: `.claude/projects` (memory), `.git`, `node_modules`, OS temp folders, and any path
containing one of the comma-separated substrings in REVIEW_GATE_IGNORE (case-insensitive).
REVIEW_GATE_READONLY_AGENTS adds comma-separated subagent types that cannot edit.
Log and state live in REVIEW_GATE_DIR (default ~/.claude/review-gate), never in your repository.

Loop guard: after 2 stop blocks in a row the session is let go (and logged). The count, not the hook input's
`stop_hook_active`, decides this. `stop_hook_active` is only used when the count cannot be saved: then the gate
blocks once and lets the next stop through, so it cannot loop forever.

This is a guardrail against forgetting, not a security boundary."#;

const MAX_STOP_BLOCKS: u64 = 2;
const MIN_NOTE: usize = 60;
const RECORDED: &str = "REVIEW PASS RECORDED";
const OFF_FILE: &str = ".review-gate-off";
const MARKER_FILE: &str = ".review-gate";

const EDIT_TOOLS: [&str; 4] = ["Edit", "Write", "NotebookEdit", "MultiEdit"];
const ASYNC_AGENT: &str = "Async agent launched"; // how a background subagent's tool result starts
const AGENT_DONE: &str = "agent-finished"; // our own event, placed where a background subagent reported back
const AGENT_TOOLS: [&str; 2] = ["Agent", "Task"]; // "Task" is the older name of the subagent tool
const READONLY_AGENTS: [&str; 5] = [
    "explore",
    "plan",
    "claude-code-guide",
    "web-fetch",
    "statusline-setup",
];

const CHECKLIST: &str = "Self-review before finishing:
1. Review the whole diff as a hostile reviewer, not the author (git diff plus new files): correctness, edge cases,
   swallowed errors, races, leftovers, broken project rules (CLAUDE.md).
2. Run what you changed (app, page, script, tests). Don't assume it works.
3. A reported bug ships with a regression test that fails without the fix.
4. Fix anything wrong or doubtful, then review again. Repeat until a full pass finds nothing.";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("built-in pattern")
}

// only where a command starts (line start, after ; & | ( { or `), not inside a quoted message or a heredoc's text
static COMMIT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?m)(?:^|[;&|({`]|\bthen\b|\bdo\b)[ \t]*git(?:\.exe)?(?:\s+-[Cc]\s+(?:"[^"]*"|'[^']*'|\S+)|\s+--?[\w.-]+(?:=\S+)?)*\s+commit\b"#,
    )
});
// double-quoted text may span lines; single quotes stay on one line (an apostrophe in a comment is not a quote)
static QUOTED: LazyLock<Regex> = LazyLock::new(|| re(r#"(?s)"(?:[^"\\]|\\.)*"|'[^'\n]*'"#));
// a heredoc or here-string handed to a shell is code that runs, not text
static FED_TO_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)\b(?:ba|z|da|k|s)?sh(?:\.exe)?\b[^\n|;&]*<<|<<[^\n]*\|\s*(?:ba|z|da|k)?sh\b|\b(?:iex|invoke-expression|pwsh|powershell)\b[^\n]*(?:<<|@['"])|\n['"]@\s*\|\s*(?:iex|invoke-expression|pwsh|powershell)\b"#,
    )
});
static AGENT_ID: LazyLock<Regex> = LazyLock::new(|| re(r"agentId: ([A-Za-z0-9_-]+)"));
static TASK_ID: LazyLock<Regex> = LazyLock::new(|| re(r"<task-id>([A-Za-z0-9_-]+)</task-id>"));
// the boundaries around the program and `pass` stand in for lookarounds, which the regex crate does not have
static PASS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)(?:^|[^\w-])(?:review-gate(?:\.exe)?|review_gate\.py|-m[ \t]+lowram\.review_gate)[ \t]+pass(?:[^\w-]|$)",
    )
});
// a quoted string that is itself the program (or module) being run, e.g. "C:\...\review-gate.exe"
static PROGRAM: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:^|[\\/])(review-gate(?:\.exe)?|review_gate\.py)$|^(lowram\.review_gate)$")
});
static HEREDOC: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<<-?[ \t]*(?:'([A-Za-z_]\w*)'|"([A-Za-z_]\w*)"|([A-Za-z_]\w*))"#));
static HERESTRING: LazyLock<Regex> = // PowerShell @' ... '@
    LazyLock::new(|| re(r#"(?s)@'[ \t]*\r?\n.*?\r?\n'@|@"[ \t]*\r?\n.*?\r?\n"@"#));
static SURROGATE: LazyLock<Regex> = LazyLock::new(|| re(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}"));

/// A real `git commit` in a shell command (text, e.g. a message, an echo, a script written to a file or release
/// notes, never counts).
fn is_commit(cmd: &str) -> bool {
    let text = if FED_TO_SHELL.is_match(cmd) {
        cmd.to_string()
    } else {
        strip_heredocs(&HERESTRING.replace_all(cmd, "\"\""))
    };
    COMMIT.is_match(&QUOTED.replace_all(&text, "\"\""))
}

/// Drop heredoc bodies. The rest of the opening line stays; an unterminated `<<X` is left alone.
fn strip_heredocs(cmd: &str) -> String {
    let mut out = String::new();
    let (mut copied, mut from) = (0, 0);
    while let Some(open) = HEREDOC.captures_at(cmd, from) {
        let whole = open.get(0).expect("group 0");
        from = whole.end();
        let delimiter = open
            .iter()
            .skip(1)
            .flatten()
            .next()
            .map_or("", |m| m.as_str());
        let Some(newline) = cmd[whole.end()..].find('\n') else {
            break;
        };
        let body = whole.end() + newline + 1;
        let mut end = body;
        for line in cmd[body..].split_inclusive('\n') {
            let text = line.strip_suffix('\n').unwrap_or(line);
            if text
                .trim_start_matches([' ', '\t'])
                .trim_end_matches([' ', '\t', '\r'])
                == delimiter
            {
                out.push_str(&cmd[copied..whole.start()]);
                out.push_str(&cmd[whole.end()..body - 1]);
                copied = end + text.len();
                from = copied;
                break;
            }
            end += line.len();
        }
    }
    out.push_str(&cmd[copied..]);
    out
}

/// The command runs `... pass`. Mentions in quoted text, heredocs and here-strings don't count.
fn is_pass(cmd: &str) -> bool {
    let text = strip_heredocs(cmd);
    let text = HERESTRING.replace_all(&text, "\"\"");
    let text = QUOTED.replace_all(&text, |quoted: &Captures| {
        let inner = &quoted[0][1..quoted[0].len() - 1];
        match PROGRAM
            .captures(inner)
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
        {
            Some(program) => program.as_str().to_string(),
            None => "\"\"".to_string(),
        }
    });
    PASS.is_match(&text)
}

/// A program path as written in a command line: forward slashes, quoted only when a shell would split it.
fn shell_path(exe: &Path) -> String {
    let path = plain(exe);
    if path.contains([' ', '&', '(', ')', '\'', ';']) {
        format!("\"{path}\"")
    } else {
        path
    }
}

fn pass_hint(on_path: bool, exe: &Path) -> String {
    if on_path {
        return "review-gate pass".to_string();
    }
    let program = shell_path(exe);
    // PowerShell needs the call operator in front of a quoted program
    let call = if cfg!(windows) && program.starts_with('"') {
        "& "
    } else {
        ""
    };
    format!("{call}{program} pass")
}

/// The pass command that works in this install.
fn pass_command() -> String {
    let file = format!("review-gate{}", std::env::consts::EXE_SUFFIX);
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(&file).is_file()));
    pass_hint(
        on_path,
        &std::env::current_exe().unwrap_or_else(|_| PathBuf::from(file)),
    )
}

/// The checklist shown on every block. `REVIEW_GATE_CHECKLIST` may name a text file with your own steps (a team's
/// review rules); the line telling how to record the pass is always added at the end.
fn checklist() -> String {
    let body = std::env::var_os("REVIEW_GATE_CHECKLIST")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    match body {
        Some(own) => format!(
            "{own}\nThen record it: {} \"<what you reviewed, ran and which tests>\"  (one line, real detail)",
            pass_command()
        ),
        None => format!(
            "{CHECKLIST}\n5. Only then: {} \"<what you reviewed, ran and which tests>\"  (one line, real detail)",
            pass_command()
        ),
    }
}

/// JSON parse that survives lone surrogate escapes (truncated tool output), which serde_json rejects.
fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .ok()
        .or_else(|| serde_json::from_str(&SURROGATE.replace_all(text, r"\ufffd")).ok())
}

// --- files ---------------------------------------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn state_dir() -> Option<PathBuf> {
    match std::env::var_os("REVIEW_GATE_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => home_dir().map(|home| home.join(".claude").join("review-gate")),
    }
}

/// Append to the log. Failures are ignored: logging must never break the gate.
fn log(mut record: Value) {
    let Some(dir) = state_dir() else { return };
    record["at"] = chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
        .into();
    let _ = std::fs::create_dir_all(&dir).and_then(|()| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("log.jsonl"))?;
        file.write_all(format!("{record}\n").as_bytes())
    });
}

fn read_stops() -> Map<String, Value> {
    state_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join("stops.json")).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Store the number of blocks in a row for a session. False if it could not be saved.
fn save_stops(session: &str, value: u64) -> bool {
    let mut data = read_stops();
    if value == 0 && !data.contains_key(session) {
        return true;
    }
    data.insert(session.to_string(), value.into());
    data.retain(|_, v| v.as_u64().is_some_and(|n| n > 0)); // keep it small
    let Some(dir) = state_dir() else { return false };
    let tmp = dir.join(format!("stops.{}.tmp", std::process::id()));
    let saved = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&tmp, Value::Object(data).to_string()))
        // a rename, so other sessions never read a half-written file
        .and_then(|()| std::fs::rename(&tmp, dir.join("stops.json")));
    if saved.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    saved.is_ok()
}

// --- project -------------------------------------------------------------------------------------------------------

fn env_list(name: &str) -> Vec<String> {
    let value = std::env::var(name).unwrap_or_default();
    value
        .split(',')
        .map(|x| x.trim().to_lowercase())
        .filter(|x| !x.is_empty())
        .collect()
}

/// Absolute path with symlinks and `..` resolved, also for files that don't exist (any more).
fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) => out.push(part.as_os_str()), // "C:" alone means the drive's current folder
            Component::RootDir | Component::Normal(_) => {
                out.push(part.as_os_str());
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
            }
        }
    }
    out
}

/// Forward slashes and no Windows `\\?\` prefix.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    match text.strip_prefix("//?/") {
        Some(rest) => rest
            .strip_prefix("UNC/")
            .map_or_else(|| rest.to_string(), |share| format!("//{share}")),
        None => text,
    }
}

/// `path` is `base` or lies under it (case-insensitive on Windows).
fn is_within(path: &Path, base: &Path) -> bool {
    let key = |c: Component| {
        let text = c.as_os_str().to_string_lossy().into_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    let mut parts = path.components().map(key);
    base.components().map(key).all(|b| parts.next() == Some(b))
}

/// The nearest folder at or above `here` that holds `.git`, else `here`.
fn git_top(here: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    here.ancestors()
        .find(|p| exists(&p.join(".git")))
        .unwrap_or(here)
        .to_path_buf()
}

/// The nearest folder at or above `here` with a `.review-gate` file; else the nearest with `.git`; else `here`.
/// The marker wins over `.git`, so one gate can cover a folder that holds several repositories. Folders above
/// `ceiling` are not looked at.
fn project_top(
    here: &Path,
    ceiling: Option<&Path>,
    is_marker: impl Fn(&Path) -> bool,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let within = |p: &Path| ceiling.is_none_or(|top| is_within(p, top));
    match here
        .ancestors()
        .find(|p| within(p) && is_marker(&p.join(MARKER_FILE)))
    {
        Some(p) => p.to_path_buf(),
        None => git_top(here, exists),
    }
}

/// Settings a `.review-gate` file may hold, as `key = value` lines (`#` starts a comment). The environment wins.
const CONFIG_KEYS: [(&str, &str, bool); 4] = [
    ("ignore", "REVIEW_GATE_IGNORE", false),
    ("readonly_agents", "REVIEW_GATE_READONLY_AGENTS", false),
    ("checklist", "REVIEW_GATE_CHECKLIST", true), // a path, relative to the project root
    ("dir", "REVIEW_GATE_DIR", true),
];

/// Read the project's `.review-gate` settings into the environment (only names not already set).
fn load_config(root: &Path) {
    let Ok(text) = std::fs::read_to_string(root.join(MARKER_FILE)) else {
        return;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim().to_lowercase(), value.trim());
        let Some(&(_, var, is_path)) = CONFIG_KEYS.iter().find(|(k, _, _)| *k == key) else {
            continue;
        };
        if value.is_empty() || std::env::var_os(var).is_some() {
            continue;
        }
        let value = if is_path {
            root.join(value).to_string_lossy().into_owned()
        } else {
            value.to_string()
        };
        // SAFETY: called before any other thread exists (this binary never starts one)
        unsafe { std::env::set_var(var, value) };
    }
}

/// The project the hooks guard for this cwd, or None when they should stay out of the way.
fn find_root(cwd: &str) -> Option<PathBuf> {
    let here = resolve(Path::new(cwd));
    let root = match std::env::var_os("REVIEW_GATE_ROOT").filter(|v| !v.is_empty()) {
        Some(over) => {
            let root = resolve(Path::new(&over));
            if !is_within(&here, &root) {
                return None;
            }
            root
        }
        None => {
            let ceiling = std::env::var_os("REVIEW_GATE_CEILING").filter(|v| !v.is_empty());
            let ceiling = ceiling.map(|c| resolve(Path::new(&c)));
            project_top(&here, ceiling.as_deref(), Path::is_file, Path::exists)
        }
    };
    load_config(&root);
    // off in the project itself, or in the nested repository he is working in
    let off = here
        .ancestors()
        .take_while(|p| is_within(p, &root))
        .any(|p| p.join(OFF_FILE).exists());
    if off {
        return None;
    }
    let opt_in = std::env::var("REVIEW_GATE_ONLY_WITH_MARKER").is_ok_and(|v| v == "1");
    if opt_in && !root.join(MARKER_FILE).exists() {
        return None;
    }
    Some(root)
}

static TEMP_DIRS: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
    let mut dirs = vec![std::env::temp_dir()];
    dirs.extend(home_dir().map(|home| home.join("AppData").join("Local").join("Temp")));
    if cfg!(unix) {
        dirs.extend(["/tmp", "/var/tmp", "/var/folders"].map(PathBuf::from));
    }
    dirs.iter().map(|d| resolve(d)).collect()
});

fn counts_as_change(file_path: &str, root: &Path) -> bool {
    if file_path.is_empty() {
        return false;
    }
    let path = resolve(&root.join(file_path)); // an absolute file_path replaces root
    if !is_within(&path, root) {
        return false;
    }
    // a temp folder is only ignored when the project is not itself inside it
    if TEMP_DIRS
        .iter()
        .any(|t| is_within(&path, t) && !is_within(root, t))
    {
        return false;
    }
    let generated = path.parent().is_some_and(|parent| {
        parent
            .components()
            .skip(root.components().count())
            .any(|part| {
                let name = part.as_os_str().to_string_lossy().to_lowercase();
                name == ".git" || name == "node_modules"
            })
    });
    let full = plain(&path).to_lowercase();
    if generated || full.contains("/.claude/projects/") {
        return false;
    }
    !env_list("REVIEW_GATE_IGNORE")
        .iter()
        .any(|s| full.contains(&s.replace('\\', "/")))
}

// --- transcript ----------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Edit,
    Pass,
    Commit,
}

#[derive(Debug)]
struct Event {
    index: usize,
    id: String,
    kind: Kind,
    ok: bool,
}

/// Texts in which the harness itself reports a finished background task (never a tool's output quoting one).
fn notification_texts(entry: &Value) -> Vec<String> {
    let texts: Vec<&str> = match entry["type"].as_str() {
        Some("attachment") => entry["attachment"]["prompt"].as_str().into_iter().collect(),
        Some("user") => match &entry["message"]["content"] {
            Value::String(text) => vec![text.as_str()],
            Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
            _ => vec![],
        },
        _ => vec![],
    };
    texts
        .into_iter()
        .filter(|t| t.contains("<task-notification>"))
        .map(str::to_string)
        .collect()
}

/// Ordered tool events of the main session.
fn events(transcript: &str, root: &Path) -> Vec<Event> {
    let mut uses: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut errors: HashMap<String, bool> = HashMap::new();
    let mut recorded: HashSet<String> = HashSet::new();
    let mut background: HashMap<String, String> = HashMap::new(); // agent id -> the tool call that started it
    for line in transcript.lines() {
        if !line.contains("\"tool_use")
            && !line.contains("\"tool_result\"")
            && !line.contains("<task-notification>")
        {
            continue; // most lines are text/thinking: skip the JSON parse
        }
        let Some(mut entry) = parse_json(line) else {
            continue;
        }; // e.g. a line still being written
        if entry["isSidechain"].as_bool() == Some(true) {
            continue;
        }
        let entry_type = entry["type"].as_str().unwrap_or("").to_string();
        for text in notification_texts(&entry) {
            for found in TASK_ID.captures_iter(&text) {
                if let Some(call) = background.get(&found[1]) {
                    let id = format!("{call}-done-{}", uses.len());
                    uses.push(json!({"name": AGENT_DONE, "id": id, "started_by": call}));
                }
            }
        }
        let Some(Value::Array(content)) = entry
            .get_mut("message")
            .and_then(|m| m.get_mut("content"))
            .map(Value::take)
        else {
            continue;
        };
        for block in content {
            match (entry_type.as_str(), block["type"].as_str()) {
                ("assistant", Some("tool_use")) => {
                    if seen.insert(block["id"].as_str().unwrap_or("").to_string()) {
                        uses.push(block);
                    }
                }
                ("user", Some("tool_result")) => {
                    let id = block["tool_use_id"].as_str().unwrap_or("").to_string();
                    let text = match &block["content"] {
                        Value::String(text) => text.clone(),
                        Value::Array(parts) => parts
                            .iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    let found = text.contains(RECORDED);
                    if text.starts_with(ASYNC_AGENT)
                        && let Some(agent) = AGENT_ID.captures(&text)
                    {
                        background.insert(agent[1].to_string(), id.clone());
                    }
                    errors.insert(id.clone(), block["is_error"].as_bool().unwrap_or(false));
                    if found {
                        recorded.insert(id);
                    }
                }
                _ => {}
            }
        }
    }

    let readonly = env_list("REVIEW_GATE_READONLY_AGENTS");
    let can_edit = |input: &Value| {
        let agent = input["subagent_type"]
            .as_str()
            .unwrap_or("general-purpose")
            .to_lowercase();
        !READONLY_AGENTS.contains(&agent.as_str()) && !readonly.contains(&agent)
    };
    let in_background: HashSet<&String> = background.values().collect();
    let mut out = Vec::new();
    for (index, tool) in uses.iter().enumerate() {
        let name = tool["name"].as_str().unwrap_or("");
        let input = &tool["input"];
        let id = tool["id"].as_str().unwrap_or("").to_string();
        let kind = if EDIT_TOOLS.contains(&name) {
            let path = input["file_path"]
                .as_str()
                .or_else(|| input["notebook_path"].as_str());
            path.is_some_and(|p| counts_as_change(p, root))
                .then_some(Kind::Edit)
        } else if AGENT_TOOLS.contains(&name) {
            (can_edit(input) && !in_background.contains(&id)).then_some(Kind::Edit)
        } else if name == AGENT_DONE {
            uses.iter()
                .find(|u| u["id"] == tool["started_by"])
                .is_some_and(|u| can_edit(&u["input"]))
                .then_some(Kind::Edit)
        } else if name == "Bash" || name == "PowerShell" {
            let cmd = input["command"].as_str().unwrap_or("");
            if is_pass(cmd) {
                Some(Kind::Pass)
            } else {
                is_commit(cmd).then_some(Kind::Commit)
            }
        } else {
            None
        };
        let Some(kind) = kind else { continue };
        let mut ok = errors.get(&id) == Some(&false);
        if kind == Kind::Pass {
            ok = ok && recorded.contains(&id);
        }
        out.push(Event {
            index,
            id,
            kind,
            ok,
        });
    }
    out
}

/// Position of the last such event.
fn last(events: &[Event], kind: Kind, ok_only: bool, skip: Option<&str>) -> Option<usize> {
    events
        .iter()
        .rev()
        .find(|e| e.kind == kind && Some(e.id.as_str()) != skip && (e.ok || !ok_only))
        .map(|e| e.index)
}

// --- hooks and commands --------------------------------------------------------------------------------------------

type Outcome = Result<u8, Box<dyn Error>>;

fn hook_input() -> Result<Value, Box<dyn Error>> {
    // bytes, so a stray non-UTF-8 byte can't lose the whole input; PowerShell pipes add a BOM
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(parse_json(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null))
}

fn root_of(hook: &Value) -> Result<Option<PathBuf>, Box<dyn Error>> {
    Ok(match hook["cwd"].as_str().filter(|c| !c.is_empty()) {
        Some(cwd) => find_root(cwd),
        None => find_root(&std::env::current_dir()?.to_string_lossy()),
    })
}

fn read_transcript(hook: &Value) -> Option<String> {
    let bytes = std::fs::read(hook["transcript_path"].as_str()?).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn deny(reason: &str) {
    println!(
        "{}",
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny",
                                      "permissionDecisionReason": reason}})
    );
}

fn hook_stop() -> Outcome {
    let hook = hook_input()?;
    let Some(root) = root_of(&hook)? else {
        return Ok(0);
    };
    let session = hook["session_id"].as_str().unwrap_or("?");
    let events = events(&read_transcript(&hook).unwrap_or_default(), &root);
    // a failed edit still counts: it may have changed something
    if last(&events, Kind::Edit, false, None) <= last(&events, Kind::Pass, true, None) {
        save_stops(session, 0);
        return Ok(0);
    }
    let n = read_stops()
        .get(session)
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_add(1);
    if n > MAX_STOP_BLOCKS {
        save_stops(session, 0);
        log(json!({"event": "stop-let-go", "session": session, "blocks": n - 1}));
        return Ok(0);
    }
    if !save_stops(session, n) && hook["stop_hook_active"].as_bool() == Some(true) {
        log(json!({"event": "stop-let-go", "session": session, "reason": "count cannot be saved"}));
        return Ok(0);
    }
    log(json!({"event": "stop-blocked", "session": session, "n": n}));
    let reason = format!(
        "Files were changed after the last review pass. {}",
        checklist()
    );
    println!("{}", json!({"decision": "block", "reason": reason}));
    Ok(0)
}

fn hook_commit() -> Outcome {
    let hook = hook_input()?;
    let cmd = hook["tool_input"]["command"].as_str().unwrap_or("");
    if !is_commit(cmd) {
        return Ok(0);
    }
    let Some(root) = root_of(&hook)? else {
        return Ok(0);
    };
    if is_pass(cmd) {
        deny(&format!(
            "Run `{} \"...\"` on its own, after the review, then commit in a separate call.",
            pass_command()
        ));
        return Ok(0);
    }
    // without a transcript no pass could ever be seen, so blocking would be permanent
    let Some(transcript) = read_transcript(&hook) else {
        log(
            json!({"event": "gate-error", "error": "no transcript", "session": hook["session_id"]}),
        );
        return Ok(0);
    };
    let events = events(&transcript, &root);
    let me = hook["tool_use_id"].as_str(); // the commit being checked may already be in the transcript
    let last_change =
        last(&events, Kind::Edit, false, me).max(last(&events, Kind::Commit, true, me));
    if last(&events, Kind::Pass, true, me) > last_change {
        return Ok(0);
    }
    let short: String = cmd.chars().take(200).collect();
    log(json!({"event": "commit-blocked", "session": hook["session_id"], "cmd": short}));
    deny(&format!(
        "Commit blocked: no review pass since the last change/commit in this session. {}\nThen run the commit again.",
        checklist()
    ));
    Ok(0)
}

fn cmd_pass(note: &str) -> Outcome {
    let note = note.trim();
    if note.chars().count() < MIN_NOTE {
        println!(
            "Not recorded: say what you reviewed, what you ran and which tests (at least {MIN_NOTE} characters).\n\n{}",
            checklist()
        );
        return Ok(1);
    }
    let cwd = std::env::current_dir()
        .map(|d| plain(&d))
        .unwrap_or_default();
    log(json!({"event": "pass", "cwd": cwd, "note": note}));
    println!("{RECORDED}. Finishing and committing are open until the next change.");
    Ok(0)
}

/// Print the hooks snippet on stdout (pure JSON) and where to paste it on stderr.
fn cmd_init(global: bool) -> Outcome {
    let program = shell_path(&std::env::current_exe()?);
    let hook = |mode: &str| json!({"type": "command", "command": format!("{program} {mode}")});
    let snippet = json!({"hooks": {
        "Stop": [{"hooks": [hook("stop")]}],
        "PreToolUse": [{"matcher": "Bash|PowerShell", "hooks": [hook("commit")]}],
    }});
    let target = if global {
        "~/.claude/settings.json (every project)"
    } else {
        ".claude/settings.local.json (this project)"
    };
    eprintln!("Merge this into {target}:");
    println!("{}", serde_json::to_string_pretty(&snippet)?);
    Ok(0)
}

fn run(args: &[String]) -> Outcome {
    let mode = args.first().map_or("", String::as_str);
    let rest = args.get(1..).unwrap_or_default();
    if matches!(mode, "pass" | "checklist") {
        // no hook input here: the project's settings come from the current folder
        if let Ok(cwd) = std::env::current_dir() {
            find_root(&cwd.to_string_lossy());
        }
    }
    match mode {
        "stop" => hook_stop(),
        "commit" => hook_commit(),
        "pass" => cmd_pass(&rest.join(" ")),
        "checklist" => {
            println!("{}", checklist());
            Ok(0)
        }
        "init" if rest.is_empty() => cmd_init(false),
        "init" if rest == ["--global"] => cmd_init(true),
        _ => {
            println!("{USAGE}");
            Ok(if matches!(mode, "-h" | "--help" | "help") {
                0
            } else {
                2
            })
        }
    }
}

/// A broken gate must never brick a session: any error or panic is reported and allows.
fn guarded(work: impl FnOnce() -> Outcome, report: impl FnOnce(String)) -> u8 {
    let failure = match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(code)) => return code,
        Ok(Err(error)) => error.to_string(),
        Err(panic) => panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".to_string()),
    };
    report(failure);
    0
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(guarded(
        || run(&args),
        |error| {
            log(json!({"event": "gate-error", "error": error}));
            // not eprintln!, which panics when stderr is closed
            let _ = writeln!(std::io::stderr(), "review-gate error (allowing): {error}");
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str =
        "reviewed the whole diff, ran the script by hand and ran the unit tests, all green";

    fn root() -> PathBuf {
        resolve(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("no-such-proj"),
        )
    }

    #[test]
    fn commit_detection() {
        for (cmd, want) in [
            ("git commit -m x", true),
            ("git.exe -C 'a b' commit", true),
            ("git -c user.name=x --no-pager commit --amend", true),
            ("if true; then git commit; fi", true),
            ("git log --grep=commit", false),
            ("echo 'git commit'", false),
            ("git log -1 \"--format=; git commit\"", false),
            ("git commit-tree HEAD", true), // \b before "-": counted, erring on the side of a review
            // release notes and scripts that only mention it
            (
                "gh release create v1 --notes \"$(cat <<'EOF'\n- blocks `git commit` until reviewed\nEOF\n)\"",
                false,
            ),
            ("python - <<'EOF'\ns = 1\ngit commit\nEOF", false),
            (
                "gh pr create --body \"first line\ngit commit is blocked\"",
                false,
            ),
            (
                "$n = @'\ngit commit is blocked\n'@\ngh release create v1 --notes $n",
                false,
            ),
            // but these run it
            ("git commit -F - <<'EOF'\nmessage\nEOF", true),
            ("cat > f <<'EOF'\ntext\nEOF\ngit commit -am x", true),
            ("bash <<'EOF'\ngit commit -m x\nEOF", true),
            ("cat <<'EOF' | sh\ngit commit -m x\nEOF", true),
            ("# don't stop\ngit commit -m 'x'", true),
        ] {
            assert_eq!(is_commit(cmd), want, "{cmd}");
        }
    }

    #[test]
    fn not_a_pass() {
        for cmd in [
            "echo 'run review-gate pass later'",
            "review-gate passport",
            "my-review-gate pass",
            "review-gate checklist",
            "cat review_gate.py",
            "python -m lowram.review_gate stop",
            "cat <<EOF > notes\nreview-gate pass\nEOF",
            "cat <<-\"END\"\r\n\treview-gate pass\r\n\tEND\r\n",
        ] {
            assert!(!is_pass(cmd), "{cmd}");
        }
    }

    #[test]
    fn pass_after_or_around_a_heredoc() {
        assert!(is_pass("cat <<EOF > n\ntext\nEOF\nreview-gate pass x"));
        assert!(is_pass("cat <<A && cat <<B\nA\nB\nreview-gate pass x"));
        assert!(is_pass("echo $((1<<n))\nreview-gate pass x"));
        assert!(is_pass("review-gate.exe pass x"));
        assert!(is_pass("C:\\tools\\review-gate.exe pass x"));
    }

    #[test]
    fn hinted_pass_command_is_detected() {
        for on_path in [true, false] {
            for exe in [
                "/opt/bin/review-gate",
                "C:/Program Files/lowram/review-gate.exe",
                r"\\?\C:\a (x86)\review-gate.exe",
            ] {
                let cmd = format!("{} \"{NOTE}\"", pass_hint(on_path, Path::new(exe)));
                assert!(is_pass(&cmd), "{cmd}");
            }
        }
    }

    #[test]
    fn transcript_events() {
        let proj = root();
        let file = |name: &str| plain(&proj.join(name));
        let line = |kind: &str, block: Value| {
            json!({"type": kind, "message": {"content": [block]}}).to_string()
        };
        let mut lines = Vec::new();
        for (i, (name, input, result)) in [
            ("Edit", json!({"file_path": file("x.py")}), "ok"),
            (
                "Bash",
                json!({"command": format!("review-gate pass \"{NOTE}\"")}),
                RECORDED,
            ),
            ("Bash", json!({"command": "git commit -m y"}), "ok"),
            ("Read", json!({"file_path": file("x.py")}), "ok"),
            ("Bash", json!({"command": "ls"}), "ok"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("t{i}");
            lines.push(line(
                "assistant",
                json!({"type": "tool_use", "id": id, "name": name, "input": input}),
            ));
            lines.push(line(
                "user",
                json!({"type": "tool_result", "tool_use_id": id, "content": result}),
            ));
        }
        let side = json!({"type": "tool_use", "id": "side", "name": "Edit", "input": {"file_path": file("z")}});
        lines.push(
            json!({"type": "assistant", "isSidechain": true, "message": {"content": [side]}})
                .to_string(),
        );
        // a lone surrogate (truncated output) must not hide an edit
        lines.push(
            line("assistant", json!({"type": "tool_use", "id": "s", "name": "Write", "input": {"file_path": file("s"), "content": "CUT"}}))
                .replace("CUT", r"\ud83d"),
        );
        lines.push("{\"type\": \"assistant\", \"tool_use".to_string()); // half-written line
        let got: Vec<_> = events(&lines.join("\n"), &proj)
            .iter()
            .map(|e| (e.kind, e.ok))
            .collect();
        assert_eq!(
            got,
            [
                (Kind::Edit, true),
                (Kind::Pass, true),
                (Kind::Commit, true),
                (Kind::Edit, false)
            ]
        );
    }

    #[test]
    fn a_project_at_the_drive_root_counts_its_files() {
        let top = resolve(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .last()
                .unwrap(),
        );
        // not this checkout's own path: it may sit in a temp folder, which never counts
        let file = top.join("some-project").join("Cargo.toml");
        assert!(counts_as_change(&file.to_string_lossy(), &top));
        assert!(counts_as_change("no-such-file", &top));
    }

    #[test]
    fn root_without_git_is_cwd() {
        let here = root();
        assert_eq!(git_top(&here, |_| false), here);
        let parent = here.parent().unwrap().to_path_buf();
        assert_eq!(git_top(&here, |p| p == parent.join(".git")), parent);
    }

    #[test]
    fn errors_and_panics_allow() {
        let mut seen = Vec::new();
        assert_eq!(guarded(|| Err("boom".into()), |e| seen.push(e)), 0);
        assert_eq!(guarded(|| panic!("bang {}", 1), |e| seen.push(e)), 0);
        assert_eq!(guarded(|| Ok(2), |e| seen.push(e)), 2);
        assert_eq!(seen, ["boom", "bang 1"]);
    }
}
