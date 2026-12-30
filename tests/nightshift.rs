//! The `nightshift` binary end to end, with a small script standing in for claude.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

/// An empty folder for one test.
fn project(name: &str, queue: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("nightshift")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("chores.json"), queue).unwrap();
    dir
}

/// Saves what it was given in its working folder, and answers whether it saw the API key. Written once, before any
/// test starts a process (writing a script while another thread forks can make it "busy" on Unix).
fn fake_claude() -> &'static Path {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nightshift-fake");
        fs::create_dir_all(&dir).unwrap();
        let (name, body) = if cfg!(windows) {
            let body = concat!(
                "@echo off\r\n",
                "findstr \"^\" > stdin.txt\r\n",
                "echo %* > args.txt\r\n",
                "if defined ANTHROPIC_API_KEY (echo {\"result\":\"key\",\"is_error\":false}) ",
                "else (echo {\"result\":\"nokey\",\"is_error\":false})\r\n",
            );
            ("claude.cmd", body)
        } else {
            let body = concat!(
                "#!/bin/sh\n",
                "cat > stdin.txt\n",
                "echo \"$*\" > args.txt\n",
                "if [ -n \"${ANTHROPIC_API_KEY+x}\" ]; then k=key; else k=nokey; fi\n",
                "echo \"{\\\"result\\\":\\\"$k\\\",\\\"is_error\\\":false}\"\n",
            );
            ("claude", body)
        };
        let script = dir.join(name);
        fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    })
}

/// A stop time safely in the future whenever the test runs.
fn later() -> String {
    (chrono::Local::now() + chrono::TimeDelta::hours(2))
        .format("%H:%M")
        .to_string()
}

fn nightshift(dir: &Path, extra: &[&str]) -> Output {
    let claude = fake_claude();
    Command::new(env!("CARGO_BIN_EXE_nightshift"))
        .current_dir(dir)
        .args(["--until", &later(), "--queue", "chores.json", "--claude"])
        .arg(claude)
        .args(extra)
        .env("ANTHROPIC_API_KEY", "sk-test")
        .output()
        .unwrap()
}

/// The one results folder under the default location.
fn results(dir: &Path) -> PathBuf {
    let found: Vec<_> = fs::read_dir(dir.join("nightshift"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(found.len(), 1);
    assert!(found[0].to_string_lossy().ends_with("-chores"), "{found:?}");
    found[0].clone()
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn runs_the_queue_without_the_api_key() {
    let queue = r#"[{"name": "a", "prompt": "do the first thing"},
                    {"name": "b", "prompt": "second", "cwd": "sub dir"}]"#;
    let dir = project("run", queue);
    fs::create_dir(dir.join("sub dir")).unwrap();
    let done = nightshift(&dir, &["--extra-arg", "--verbose", "--extra-arg=two words"]);
    assert_eq!(done.status.code(), Some(0), "{done:?}");

    let out = results(&dir);
    assert!(read(out.join("01-a.md")).contains("status: ok\n\nnokey"));
    assert!(read(out.join("02-b.md")).contains("status: ok"));
    assert!(read(out.join("morning-report.md")).contains("2 of 2 tasks"));
    assert!(read(out.join("nightshift.log")).contains("done"));
    assert!(read(dir.join("stdin.txt")).contains("UNATTENDED"));
    assert!(read(dir.join("sub dir").join("stdin.txt")).contains("second"));
    let args = read(dir.join("args.txt"));
    assert!(
        args.contains("-p --model sonnet --output-format json --permission-mode auto --verbose"),
        "{args}"
    );
    assert!(args.contains("two words"), "{args}");
    let temporary = fs::read_dir(&out).unwrap().filter(|e| {
        e.as_ref()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")
    });
    assert_eq!(temporary.count(), 0);
}

#[test]
fn keeps_the_api_key_when_allowed_and_can_drop_the_preamble() {
    let dir = project("key", r#"[{"name": "a", "prompt": "just this"}]"#);
    let done = nightshift(&dir, &["--allow-api-key", "--no-preamble", "--out", "here"]);
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    assert!(read(dir.join("here").join("01-a.md")).contains("status: ok\n\nkey"));
    assert_eq!(read(dir.join("stdin.txt")).trim(), "just this");
}

#[test]
fn dry_run_never_calls_claude() {
    let dir = project(
        "dry",
        r#"[{"name": "alpha", "prompt": "p", "wait_for_file": {"path": "go"}}]"#,
    );
    let done = nightshift(&dir, &["--extra-arg", "--verbose", "--dry-run"]);
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    let printed = String::from_utf8_lossy(&done.stdout);
    assert!(
        printed.contains("alpha") && printed.contains("waits for go"),
        "{printed}"
    );
    assert!(
        printed.contains("--permission-mode auto --verbose"),
        "{printed}"
    );
    assert!(!dir.join("stdin.txt").exists());
    assert!(!dir.join("nightshift").exists());
}

#[test]
fn bad_input_exits_2_before_anything_runs() {
    let dir = project("bad", r#"[{"name": "a", "prompt": "p", "promt": "typo"}]"#);
    let done = nightshift(&dir, &[]);
    assert_eq!(done.status.code(), Some(2), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stderr).contains("unknown key(s): promt"));

    fs::write(dir.join("chores.json"), r#"[{"name": "a", "prompt": "p"}]"#).unwrap();
    for extra in [&["--retry-min", "0"][..], &["--cwd", "missing"]] {
        assert_eq!(nightshift(&dir, extra).status.code(), Some(2), "{extra:?}");
    }
    let missing = Command::new(env!("CARGO_BIN_EXE_nightshift"))
        .current_dir(&dir)
        .args([
            "--until",
            &later(),
            "--queue",
            "chores.json",
            "--claude",
            "no-such-claude",
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    assert!(!dir.join("stdin.txt").exists());
    assert!(!dir.join("nightshift").exists());
}
