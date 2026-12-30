//! Hook-level tests of the `review-gate` binary. Everything is written under target/tmp.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_review-gate");
const NOTE: &str =
    "reviewed the whole diff, ran the script by hand and ran the unit tests, all green";

fn pass_cmd() -> String {
    format!("review-gate pass \"{NOTE}\"")
}

/// A fake project, transcript and state folder.
struct Session {
    tmp: PathBuf,
    proj: PathBuf,
    state: PathBuf,
    transcript: PathBuf,
    lines: Vec<String>,
    env: Vec<(&'static str, String)>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }
}

impl Session {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, Ordering::SeqCst);
        let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("review-gate-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        let transcript = tmp.join("t.jsonl");
        std::fs::write(&transcript, "").unwrap();
        Session {
            state: tmp.join("state"),
            proj,
            transcript,
            tmp,
            lines: Vec::new(),
            env: Vec::new(),
        }
    }

    fn use_tool(&mut self, name: &str, input: Value, result: &str, error: bool) {
        let id = format!("t{}", self.lines.len());
        let tool = json!({"type": "tool_use", "id": id, "name": name, "input": input});
        let done =
            json!({"type": "tool_result", "tool_use_id": id, "is_error": error, "content": result});
        self.lines
            .push(json!({"type": "assistant", "message": {"content": [tool]}}).to_string());
        self.lines
            .push(json!({"type": "user", "message": {"content": [done]}}).to_string());
        std::fs::write(&self.transcript, self.lines.join("\n")).unwrap();
    }

    fn edit_at(&mut self, path: &Path) {
        self.use_tool("Edit", json!({"file_path": path}), "ok", false);
    }

    fn edit(&mut self) {
        self.edit_at(&self.proj.join("x.py"));
    }

    fn bash(&mut self, cmd: &str, result: &str, error: bool) {
        self.use_tool("Bash", json!({"command": cmd}), result, error);
    }

    fn passed(&mut self, cmd: &str) {
        self.bash(cmd, "REVIEW PASS RECORDED. ok", false);
    }

    fn run(&self, args: &[&str], stdin: &[u8]) -> Output {
        let home = self.tmp.join("home");
        let mut command = Command::new(BIN);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("REVIEW_GATE_") {
                command.env_remove(name);
            }
        }
        command
            .args(args)
            .current_dir(&self.proj)
            .env("REVIEW_GATE_DIR", &self.state)
            // a .review-gate file somewhere above this checkout must not become the test project's root
            .env("REVIEW_GATE_CEILING", &self.tmp)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .envs(self.env.iter().map(|(k, v)| (*k, v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        // commands that don't read stdin may be gone already
        let _ = child.stdin.take().unwrap().write_all(stdin);
        child.wait_with_output().unwrap()
    }

    fn input(&self, cmd: &str, cwd: &Path) -> Value {
        json!({"cwd": cwd, "session_id": "gate-test", "transcript_path": self.transcript,
               "tool_use_id": "now", "tool_input": {"command": cmd}})
    }

    /// Run a hook; the block/deny reason, or None when it allows.
    fn send(&self, mode: &str, bytes: &[u8]) -> Option<String> {
        let out = self.run(&[mode], bytes);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("review-gate error"),
            "{out:?}"
        );
        if out.stdout.is_empty() {
            return None;
        }
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let reason = if mode == "stop" {
            assert_eq!(json["decision"], "block");
            &json["reason"]
        } else {
            let specific = &json["hookSpecificOutput"];
            assert_eq!(specific["hookEventName"], "PreToolUse");
            assert_eq!(specific["permissionDecision"], "deny");
            &specific["permissionDecisionReason"]
        };
        Some(
            reason
                .as_str()
                .filter(|r| !r.is_empty())
                .expect("a reason")
                .to_string(),
        )
    }

    fn stop_blocks(&self) -> bool {
        self.stop_in(&self.proj)
    }

    fn stop_in(&self, cwd: &Path) -> bool {
        self.send("stop", self.input("", cwd).to_string().as_bytes())
            .is_some()
    }

    fn commit_blocks(&self, cmd: &str) -> bool {
        self.send("commit", self.input(cmd, &self.proj).to_string().as_bytes())
            .is_some()
    }
}

#[test]
fn edit_blocks_stop_and_commit() {
    let mut s = Session::new();
    s.edit();
    assert!(s.stop_blocks());
    assert!(s.commit_blocks("cd x; git -C sub commit -m x"));
    assert!(!s.commit_blocks("echo 'then git commit later'"));
    assert!(s.commit_blocks("git commit -m \"fix && git commit\""));
}

#[test]
fn every_edit_tool_counts() {
    for tool in ["Write", "MultiEdit", "NotebookEdit"] {
        let mut s = Session::new();
        let key = if tool == "NotebookEdit" {
            "notebook_path"
        } else {
            "file_path"
        };
        let input = json!({key: s.proj.join("a")});
        s.use_tool(tool, input, "ok", false);
        assert!(s.stop_blocks(), "{tool}");
    }
}

#[test]
fn failed_pass_does_not_count() {
    let mut s = Session::new();
    s.edit();
    s.use_tool(
        "PowerShell",
        json!({"command": "review-gate pass \"too short\""}),
        "Not recorded: ...",
        true,
    );
    assert!(s.stop_blocks());
    s.bash(&pass_cmd(), "command not found", false);
    assert!(s.stop_blocks());
}

#[test]
fn pass_opens_stop_and_commit() {
    let mut s = Session::new();
    s.edit();
    s.passed(&pass_cmd());
    assert!(!s.stop_blocks());
    assert!(!s.commit_blocks("git add -A && git commit -m x"));
    s.edit();
    assert!(s.stop_blocks());
}

#[test]
fn pass_and_commit_in_one_call_denied() {
    let mut s = Session::new();
    s.edit();
    s.passed(&pass_cmd());
    assert!(s.commit_blocks(&format!("{}; git commit -m x", pass_cmd())));
}

#[test]
fn commit_message_mentioning_pass_is_not_a_pass() {
    let mut s = Session::new();
    s.passed(&pass_cmd());
    for cmd in [
        "git commit -m \"document how review-gate pass works\"",
        "git commit -m \"$(cat <<'EOF'\nAdd docs\n\nreview-gate pass is needed first\nEOF\n)\"",
        "git commit -m @'\nAdd docs\nreview-gate pass is needed first\n'@",
    ] {
        assert!(!s.commit_blocks(cmd), "{cmd}");
    }
}

#[test]
fn second_commit_needs_a_new_pass() {
    let mut s = Session::new();
    s.edit();
    s.passed(&pass_cmd());
    s.bash("git commit -m y", "1 file changed", false);
    assert!(!s.stop_blocks());
    assert!(s.commit_blocks("git commit -m z"));
}

#[test]
fn failed_commit_does_not_need_a_new_pass() {
    let mut s = Session::new();
    s.passed(&pass_cmd());
    s.bash("git commit -m y", "hook failed", true);
    assert!(!s.commit_blocks("git commit -m y"));
}

#[test]
fn pass_spellings() {
    for cmd in [
        format!("review-gate pass \"{NOTE}\""),
        format!("\"C:\\Program Files\\x\\review-gate.exe\" pass \"{NOTE}\""),
        format!("review-gate.exe pass \"{NOTE}\""),
        format!("python tools/review_gate.py pass \"{NOTE}\""),
        format!("python \"C:/my tools/review_gate.py\" pass \"{NOTE}\""),
        format!("python -m lowram.review_gate pass \"{NOTE}\""),
        format!(
            "& \"C:/Program Files/Python/python.exe\" -m \"lowram.review_gate\" pass \"{NOTE}\""
        ),
        format!("cd sub && '/usr/bin/python3' -m lowram.review_gate pass '{NOTE}'"),
    ] {
        let mut s = Session::new();
        s.edit();
        s.passed(&cmd);
        assert!(!s.stop_blocks(), "{cmd}");
    }
}

#[test]
fn memory_edit_ignored() {
    let mut s = Session::new();
    let home = s.tmp.join("fakehome");
    std::fs::create_dir_all(home.join(".git")).unwrap();
    s.edit_at(&home.join(".claude").join("projects").join("m").join("x.md"));
    assert!(!s.stop_in(&home));
    s.edit_at(&home.join("code.py"));
    assert!(s.stop_in(&home));
}

#[test]
fn generated_paths_ignored() {
    for rel in [".git/config", "node_modules/a/i.js"] {
        let mut s = Session::new();
        s.edit_at(&s.proj.join(rel));
        assert!(!s.stop_blocks(), "{rel}");
    }
}

#[test]
fn user_ignore_list() {
    let mut s = Session::new();
    s.env
        .push(("REVIEW_GATE_IGNORE", "Scratch\\, .generated.".to_string()));
    s.edit_at(&s.proj.join("scratch").join("a.py"));
    s.edit_at(&s.proj.join("a.generated.ts"));
    assert!(!s.stop_blocks());
    s.edit_at(&s.proj.join("a.ts"));
    assert!(s.stop_blocks());
}

#[test]
fn temp_folder_inside_the_project_is_ignored() {
    let mut s = Session::new();
    let temp = s.proj.join("scratch");
    std::fs::create_dir_all(&temp).unwrap();
    for name in ["TMP", "TEMP", "TMPDIR"] {
        s.env.push((name, temp.to_string_lossy().into_owned()));
    }
    s.edit_at(&temp.join("a.py"));
    assert!(!s.stop_blocks());
    // a folder merely called tmp is normal project code
    s.edit_at(&s.proj.join("src").join("tmp").join("a.py"));
    assert!(s.stop_blocks());
}

#[test]
fn project_inside_a_temp_folder_still_counts() {
    let mut s = Session::new();
    for name in ["TMP", "TEMP", "TMPDIR"] {
        s.env.push((name, s.tmp.to_string_lossy().into_owned()));
    }
    s.edit();
    assert!(s.stop_blocks());
}

#[test]
fn agents() {
    let mut s = Session::new();
    s.use_tool(
        "Agent",
        json!({"subagent_type": "Explore", "prompt": "find"}),
        "ok",
        false,
    );
    assert!(!s.stop_blocks());
    s.env
        .push(("REVIEW_GATE_READONLY_AGENTS", "My-Reviewer".to_string()));
    s.use_tool(
        "Task",
        json!({"subagent_type": "my-reviewer", "prompt": "review"}),
        "ok",
        false,
    );
    assert!(!s.stop_blocks());
    s.use_tool("Agent", json!({"prompt": "fix it"}), "ok", false);
    assert!(s.stop_blocks());
}

#[test]
fn older_task_tool_counts() {
    let mut s = Session::new();
    s.use_tool("Task", json!({"prompt": "fix it"}), "ok", false);
    assert!(s.stop_blocks());
}

#[test]
fn outside_the_project_does_nothing() {
    let mut s = Session::new();
    s.edit_at(&s.tmp.join("elsewhere").join("x.py"));
    s.edit_at(&s.proj.join("..").join("sneaky.py"));
    s.edit_at(&s.tmp.join("proj-two").join("x.py"));
    assert!(!s.stop_blocks());
}

#[test]
fn relative_and_differently_cased_paths() {
    let mut s = Session::new();
    s.edit_at(Path::new("sub/x.py"));
    assert!(s.stop_blocks());
    if cfg!(windows) {
        let mut s = Session::new();
        s.edit_at(
            Path::new(&s.proj.to_string_lossy().to_uppercase())
                .join("x.py")
                .as_path(),
        );
        assert!(s.stop_blocks());
    }
}

#[test]
fn root_walks_up_to_git() {
    let mut s = Session::new();
    let sub = s.proj.join("a").join("b");
    std::fs::create_dir_all(&sub).unwrap();
    s.edit_at(&s.proj.join("top.py"));
    assert!(s.stop_in(&sub));
}

#[test]
fn root_override() {
    let mut s = Session::new();
    s.env
        .push(("REVIEW_GATE_ROOT", s.tmp.to_string_lossy().into_owned()));
    s.edit_at(&s.tmp.join("outside-proj.py"));
    assert!(s.stop_blocks());
    s.env[0].1 = s.tmp.join("other").to_string_lossy().into_owned();
    assert!(!s.stop_blocks());
    assert!(!s.commit_blocks("git commit -m x"));
}

#[test]
fn off_file() {
    let mut s = Session::new();
    std::fs::write(s.proj.join(".review-gate-off"), "").unwrap();
    s.edit();
    assert!(!s.stop_blocks());
    assert!(!s.commit_blocks("git commit -m x"));
}

#[test]
fn only_with_marker() {
    let mut s = Session::new();
    s.env
        .push(("REVIEW_GATE_ONLY_WITH_MARKER", "1".to_string()));
    s.edit();
    assert!(!s.stop_blocks());
    assert!(!s.commit_blocks("git commit -m x"));
    std::fs::write(s.proj.join(".review-gate"), "").unwrap();
    assert!(s.stop_blocks());
    assert!(s.commit_blocks("git commit -m x"));
}

#[test]
fn loop_guard_lets_go_after_two_blocks() {
    let mut s = Session::new();
    s.edit();
    let got: Vec<bool> = (0..6)
        .map(|i| {
            let mut input = s.input("", &s.proj);
            input["stop_hook_active"] = json!(i > 0);
            s.send("stop", input.to_string().as_bytes()).is_some()
        })
        .collect();
    assert_eq!(got, [true, true, false, true, true, false]);
}

#[test]
fn unwritable_state_cannot_loop_forever() {
    let mut s = Session::new();
    std::fs::write(&s.state, "a file where the folder should be").unwrap();
    s.edit();
    assert!(s.stop_blocks());
    let mut input = s.input("", &s.proj);
    input["stop_hook_active"] = json!(true);
    assert!(s.send("stop", input.to_string().as_bytes()).is_none());
}

#[test]
fn bom_and_non_ascii_path() {
    let mut s = Session::new();
    s.edit_at(&s.proj.join("ünïcode-ملف.py"));
    let bytes = [
        b"\xef\xbb\xbf".as_slice(),
        s.input("", &s.proj).to_string().as_bytes(),
    ]
    .concat();
    assert!(s.send("stop", &bytes).is_some());
}

#[test]
fn missing_transcript_never_bricks() {
    let s = Session::new();
    std::fs::remove_file(&s.transcript).unwrap();
    assert!(!s.stop_blocks());
    assert!(!s.commit_blocks("git commit -m x"));
}

#[test]
fn broken_input_never_bricks() {
    let s = Session::new();
    for mode in ["stop", "commit"] {
        assert!(s.send(mode, b"{\"cwd\": 5, \"tool_input\": []  ").is_none());
        assert!(
            s.send(
                mode,
                json!({"cwd": 5, "tool_input": "git commit"})
                    .to_string()
                    .as_bytes()
            )
            .is_none()
        );
        assert!(s.send(mode, b"[1]").is_none());
        assert!(s.send(mode, b"").is_none());
    }
}

#[test]
fn pass_command() {
    let s = Session::new();
    let short = s.run(&["pass", "fine"], b"");
    assert_eq!(short.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&short.stdout).contains("REVIEW PASS RECORDED"));
    let ok = s.run(&["pass", NOTE], b"");
    assert_eq!(ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("REVIEW PASS RECORDED"));
    let log = std::fs::read_to_string(s.state.join("log.jsonl")).unwrap();
    assert!(log.contains("\"event\":\"pass\""), "{log}");
}

#[test]
fn hinted_pass_command_is_accepted() {
    let mut s = Session::new();
    s.env.push(("PATH", String::new())); // not installed: the hint must use the full path
    s.edit();
    let reason = s
        .send("stop", s.input("", &s.proj).to_string().as_bytes())
        .unwrap();
    let hint = reason
        .split("Only then: ")
        .nth(1)
        .unwrap()
        .split(" \"<")
        .next()
        .unwrap();
    assert!(hint.ends_with(" pass") && hint.contains('/'), "{hint}");
    let cmd = format!("{hint} \"{NOTE}\"");
    s.passed(&cmd);
    assert!(!s.stop_blocks(), "{cmd}");
}

#[test]
fn checklist_and_unknown_command() {
    let s = Session::new();
    let checklist = s.run(&["checklist"], b"");
    assert_eq!(checklist.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checklist.stdout).contains("regression test"));
    assert_eq!(s.run(&["nonsense"], b"").status.code(), Some(2));
    assert_eq!(s.run(&["init", "--nope"], b"").status.code(), Some(2));
    assert_eq!(s.run(&["--help"], b"").status.code(), Some(0));
}

#[test]
fn init_prints_hooks_json() {
    for args in [&["init"][..], &["init", "--global"]] {
        let s = Session::new();
        let out = s.run(args, b"");
        assert_eq!(out.status.code(), Some(0));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let stop = json["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        let commit = &json["hooks"]["PreToolUse"][0];
        assert!(
            stop.contains("review-gate") && stop.ends_with(" stop") && !stop.contains('\\'),
            "{stop}"
        );
        assert_eq!(commit["matcher"], "Bash|PowerShell");
        assert!(
            commit["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with(" commit")
        );
        assert!(!s.proj.join(".claude").exists());
    }
}

#[test]
fn a_custom_checklist_file_replaces_the_default_steps() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("gate-checklist-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("checklist.txt");
    std::fs::write(
        &file,
        "1. Click through it at phone width.\n2. Check the Arabic layout.\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .arg("checklist")
        .env("REVIEW_GATE_CHECKLIST", &file)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("phone width") && text.contains("Arabic layout"),
        "{text}"
    );
    assert!(
        text.contains(" pass \""),
        "the pass line is still added: {text}"
    );
    assert!(
        !text.contains("hostile reviewer"),
        "default steps replaced: {text}"
    );
    let missing = Command::new(BIN)
        .arg("checklist")
        .env("REVIEW_GATE_CHECKLIST", dir.join("nope.txt"))
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&missing.stdout).contains("hostile reviewer"),
        "a missing file falls back to the default"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_review_gate_file_covers_a_folder_of_repos_and_holds_its_settings() {
    // a workspace folder with nested repositories: the marker above them is the root, not the nearest .git
    let mut s = Session::new();
    let outer = s.tmp.clone();
    std::fs::write(
        outer.join(".review-gate"),
        "# workspace settings\nignore = generated\nchecklist = list.txt\n",
    )
    .unwrap();
    std::fs::write(outer.join("list.txt"), "1. Check it at phone width.").unwrap();
    s.edit_at(&outer.join("generated").join("graph.json"));
    assert!(
        !s.stop_blocks(),
        "an ignored folder from the settings file does not count"
    );
    s.edit_at(&outer.join("tools").join("x.rs"));
    let reason = s
        .send("stop", s.input("", &s.proj).to_string().as_bytes())
        .expect("an edit beside the nested repo, inside the marked folder, counts");
    assert!(
        reason.contains("phone width"),
        "the settings file's checklist is used: {reason}"
    );
}

#[test]
fn a_background_agent_counts_when_it_reports_back_not_while_it_works() {
    // the hook blocked four times in a row while two agents were still working and there was nothing to review yet
    let started = "Async agent launched successfully. (internal)\nagentId: abc123 (internal ID)";
    let note = "<task-notification>\n<task-id>abc123</task-id>\n<status>completed</status>\n</task-notification>";
    let mut s = Session::new();
    s.use_tool("Agent", json!({"prompt": "build it"}), started, false);
    assert!(!s.stop_blocks(), "still working: nothing to review");
    // a tool that merely prints such a text is not the agent reporting back
    s.bash("grep x log", note, false);
    assert!(!s.stop_blocks(), "quoted notification ignored");
    s.lines.push(
        json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": note}})
            .to_string(),
    );
    std::fs::write(&s.transcript, s.lines.join("\n")).unwrap();
    assert!(s.stop_blocks(), "it reported back: its work needs a review");
    assert!(s.commit_blocks("git commit -m x"));
    s.passed(&pass_cmd());
    assert!(!s.stop_blocks());
    // resumed and finished again, reported as a plain user message this time
    s.lines
        .push(json!({"type": "user", "message": {"content": note}}).to_string());
    std::fs::write(&s.transcript, s.lines.join("\n")).unwrap();
    assert!(
        s.stop_blocks(),
        "a second round of work needs a second review"
    );
}

#[test]
fn a_read_only_background_agent_never_counts() {
    let mut s = Session::new();
    s.use_tool(
        "Agent",
        json!({"subagent_type": "Explore", "prompt": "find"}),
        "Async agent launched successfully.\nagentId: ro1 (internal ID)",
        false,
    );
    let note = "<task-notification>\n<task-id>ro1</task-id>\n</task-notification>";
    s.lines
        .push(json!({"type": "attachment", "attachment": {"prompt": note}}).to_string());
    std::fs::write(&s.transcript, s.lines.join("\n")).unwrap();
    assert!(!s.stop_blocks());
}

#[test]
fn an_off_file_in_a_nested_repo_works_under_a_marked_workspace() {
    let mut s = Session::new();
    std::fs::write(s.tmp.join(".review-gate"), "").unwrap();
    s.edit();
    assert!(s.stop_blocks());
    std::fs::write(s.proj.join(".review-gate-off"), "").unwrap();
    assert!(!s.stop_blocks(), "off in the repo he works in");
    assert!(s.stop_in(&s.tmp), "still on for the rest of the workspace");
}
