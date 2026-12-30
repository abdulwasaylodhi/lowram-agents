//! End-to-end tests for `heavy`: real jobs, a real detached runner, one throwaway queue folder per test.

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_heavy");

struct Queue {
    home: PathBuf,
}

impl Queue {
    fn new(name: &str) -> Queue {
        let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("heavy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Queue { home }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("HEAVY_HOME", &self.home)
            .env("HEAVY_IDLE_EXIT_SEC", "3")
            .env("HEAVY_TICK_MS", "200");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn jobs(&self) -> Vec<Value> {
        let text =
            std::fs::read_to_string(self.home.join("queue.json")).unwrap_or_else(|_| "{}".into());
        serde_json::from_str::<Value>(&text).unwrap()["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn job(&self, id: u64) -> Value {
        self.jobs()
            .into_iter()
            .find(|j| j["id"] == id)
            .unwrap_or(Value::Null)
    }

    fn wait_for(&self, what: &str, secs: u64, ok: impl Fn(&Queue) -> bool) {
        let t = Instant::now();
        while !ok(self) {
            assert!(
                t.elapsed() < Duration::from_secs(secs),
                "timed out waiting for {what}; queue: {:#?}",
                self.jobs()
            );
            sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // stop this test's runner, then remove its folder
        if let Ok(pid) = std::fs::read_to_string(self.home.join("runner.pid")) {
            let pid = pid.trim().to_string();
            if cfg!(windows) {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid, "/T", "/F"])
                    .output();
            } else {
                let _ = Command::new("kill").args(["-9", &pid]).output();
            }
        }
        sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// A shell command line, run through cmd on Windows and sh elsewhere.
fn sh(line: &str) -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd".into(), "/C".into(), line.into()]
    } else {
        vec!["sh".into(), "-c".into(), line.into()]
    }
}

/// A process that sleeps `secs` seconds without printing or using CPU.
fn quiet_sleep(secs: u32) -> Vec<String> {
    if cfg!(windows) {
        vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!("Start-Sleep {secs}"),
        ]
    } else {
        vec!["sleep".into(), secs.to_string()]
    }
}

fn add(q: &Queue, flags: &[&str], cmd: &[String]) -> Output {
    let mut args: Vec<&str> = flags.to_vec();
    args.push("--");
    args.extend(cmd.iter().map(|s| s.as_str()));
    q.run(&args)
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

#[test]
fn the_adder_streams_the_log_and_exits_with_the_jobs_code() {
    let q = Queue::new("exit");
    let o = add(
        &q,
        &["--need-gb", "0"],
        &sh("echo hello from the job && exit 3"),
    );
    assert!(
        text(&o).contains("hello from the job"),
        "log streamed: {}",
        text(&o)
    );
    assert_eq!(
        o.status.code(),
        Some(3),
        "exit code passed through: {}",
        text(&o)
    );
    let j = q.job(1);
    assert_eq!(j["status"], "failed");
    assert_eq!(j["exit"], 3);
    let ok = add(&q, &["--need-gb", "0"], &sh("exit 0"));
    assert_eq!(ok.status.code(), Some(0));
    assert_eq!(q.job(2)["status"], "done");
}

#[test]
fn the_job_gets_the_adders_environment_and_the_secret_file_is_deleted() {
    let q = Queue::new("env");
    let line = if cfg!(windows) {
        "echo value=%HEAVY_TEST_VAR%"
    } else {
        "echo value=$HEAVY_TEST_VAR"
    };
    let o = q
        .cmd()
        .env("HEAVY_TEST_VAR", "from-the-adder")
        .args(["--need-gb", "0", "--"])
        .args(sh(line))
        .output()
        .unwrap();
    assert!(text(&o).contains("value=from-the-adder"), "{}", text(&o));
    assert!(
        !q.home.join("1.env.json").exists(),
        "saved environment removed once the job finished"
    );
}

#[test]
fn jobs_run_one_at_a_time_in_order() {
    let q = Queue::new("order");
    for _ in 0..3 {
        let o = add(&q, &["--need-gb", "0", "--no-wait"], &quiet_sleep(1));
        assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    }
    q.wait_for("all three done", 90, |q| {
        q.jobs().iter().all(|j| j["status"] == "done")
    });
    let jobs = q.jobs();
    for w in jobs.windows(2) {
        let (a_end, b_start) = (
            w[0]["ended"].as_f64().unwrap(),
            w[1]["started"].as_f64().unwrap(),
        );
        assert!(
            b_start >= a_end,
            "job {} started before job {} ended",
            w[1]["id"],
            w[0]["id"]
        );
    }
}

#[test]
fn a_big_job_waiting_for_ram_no_longer_blocks_small_ones() {
    let q = Queue::new("backfill");
    add(
        &q,
        &["--need-gb", "100000", "--no-wait", "--label", "huge"],
        &sh("exit 0"),
    );
    let small = add(&q, &["--need-gb", "0"], &sh("echo small ran"));
    assert_eq!(small.status.code(), Some(0), "{}", text(&small));
    assert_eq!(
        q.job(1)["status"],
        "queued",
        "the big job keeps waiting for RAM"
    );
    let list = text(&q.run(&["--list"]));
    assert!(
        list.contains("QUEUED (1)") && list.contains("huge"),
        "{list}"
    );
    assert_eq!(q.run(&["--cancel", "1"]).status.code(), Some(0));
    assert_eq!(q.job(1)["status"], "failed");
    assert_eq!(q.job(1)["exit"], -9);
}

#[test]
fn a_hung_job_is_killed_and_requeued_at_the_back() {
    let q = Queue::new("stall");
    // 0.05 min = 3 s with no log output and no CPU/disk use
    add(
        &q,
        &["--need-gb", "0", "--no-wait", "--stall-min", "0.05"],
        &quiet_sleep(120),
    );
    q.wait_for("the hung job to start", 30, |q| {
        q.job(1)["status"] == "running"
    });
    add(&q, &["--need-gb", "0", "--no-wait"], &sh("echo next"));
    q.wait_for("the next job to finish", 60, |q| {
        q.job(2)["status"] == "done"
    });
    let j = q.job(1);
    assert!(
        j["stalls"].as_u64().unwrap_or(0) >= 1,
        "the hung job was counted as stalled: {j:#}"
    );
    let pos: Vec<u64> = q.jobs().iter().map(|j| j["id"].as_u64().unwrap()).collect();
    assert!(
        j["status"] == "failed" || pos == vec![2, 1] || j["status"] == "running",
        "requeued behind the next job: {pos:?}"
    );
    q.run(&["--cancel", "1"]);
}

#[test]
fn a_quiet_job_that_keeps_computing_is_not_killed() {
    let q = Queue::new("busy");
    let spin = if cfg!(windows) {
        vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "$t = Get-Date; while (((Get-Date) - $t).TotalSeconds -lt 8) { $null = 1 + 1 }".into(),
        ]
    } else {
        sh("end=$(( $(date +%s) + 8 )); while [ $(date +%s) -lt $end ]; do :; done")
    };
    let o = add(&q, &["--need-gb", "0", "--stall-min", "0.05"], &spin);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let j = q.job(1);
    assert_eq!(j["status"], "done");
    assert_eq!(
        j["stalls"].as_u64().unwrap_or(0),
        0,
        "busy but silent is not stalled"
    );
}

#[test]
fn a_program_that_does_not_exist_fails_the_job_not_the_queue() {
    let q = Queue::new("missing");
    let o = add(
        &q,
        &["--need-gb", "0"],
        &["no-such-program-xyz".to_string()],
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).contains("could not start"), "{}", text(&o));
    let next = add(&q, &["--need-gb", "0"], &sh("exit 0"));
    assert_eq!(
        next.status.code(),
        Some(0),
        "the runner survived: {}",
        text(&next)
    );
}

#[test]
fn retry_puts_a_finished_job_back_at_the_front() {
    let q = Queue::new("retry");
    add(&q, &["--need-gb", "0"], &sh("exit 5"));
    assert_eq!(q.job(1)["status"], "failed");
    assert_eq!(q.run(&["--retry", "1"]).status.code(), Some(0));
    q.wait_for("the retried job to finish again", 30, |q| {
        q.job(1)["status"] == "failed" && q.job(1)["attempts"] == 1
    });
    assert_eq!(
        q.run(&["--retry", "99"]).status.code(),
        Some(1),
        "unknown id refused"
    );
}

#[test]
fn no_wait_returns_while_the_runner_keeps_working() {
    // the detached runner once inherited the adder's stdout pipe, so a caller reading heavy's output hung until the
    // runner exited (found when this suite hung on the backfill test)
    let q = Queue::new("nowait");
    let t = Instant::now();
    let o = add(&q, &["--need-gb", "0", "--no-wait"], &quiet_sleep(30));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "--no-wait took {:?}",
        t.elapsed()
    );
    q.wait_for("the job to be running", 30, |q| {
        q.job(1)["status"] == "running"
    });
    q.run(&["--cancel", "1"]);
}

#[test]
fn nothing_to_run_is_a_usage_error() {
    let q = Queue::new("usage");
    let o = q.run(&["--need-gb", "1"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o).contains("put the command after --"));
}

#[cfg(unix)]
#[test]
fn the_queue_folder_is_private_to_the_user() {
    // job logs, commands and saved environments must not be readable by other users on a shared machine
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("private");
    std::fs::set_permissions(&q.home, std::fs::Permissions::from_mode(0o755)).unwrap();
    add(&q, &["--need-gb", "0"], &sh("exit 0"));
    let mode = std::fs::metadata(&q.home).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "queue folder mode {mode:o}");
}

#[test]
fn an_unreadable_queue_file_is_kept_not_overwritten() {
    let q = Queue::new("corrupt");
    std::fs::write(q.home.join("queue.json"), b"{ not json").unwrap();
    q.run(&["--list"]);
    let kept: Vec<_> = std::fs::read_dir(&q.home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("queue.json.unreadable-")
        })
        .collect();
    assert_eq!(kept.len(), 1, "the broken queue was kept aside");
    assert_eq!(std::fs::read(kept[0].path()).unwrap(), b"{ not json");
}

#[test]
fn a_cancelled_job_is_listed_as_cancelled() {
    let q = Queue::new("cancelled");
    add(&q, &["--need-gb", "100000", "--no-wait"], &sh("exit 0"));
    q.run(&["--cancel", "1"]);
    let list = text(&q.run(&["--list"]));
    assert!(list.contains("-> cancelled"), "{list}");
}

#[test]
fn looking_at_the_queue_after_a_reboot_resumes_the_job_that_was_running() {
    let q = Queue::new("reboot");
    let cmd = serde_json::to_value(sh("echo resumed")).unwrap();
    let cwd = q.home.to_string_lossy().into_owned();
    // started just now: an old start time would (rightly) be marked suspect by a real crash in the Windows log
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let state = serde_json::json!({"next_id": 2, "jobs": [{
        "id": 1, "cmd": cmd, "cwd": cwd, "need_gb": 0.0, "added": 1.0, "status": "running",
        "pid": 4_000_000u32, "started": now, "attempts": 0
    }]});
    std::fs::write(
        q.home.join("queue.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let list = text(&q.run(&["--list"]));
    assert!(list.contains("started a runner"), "{list}");
    q.wait_for("the cut-off job to be rerun", 30, |q| {
        q.job(1)["status"] == "done"
    });
    assert_eq!(q.job(1)["attempts"], 1);
}

#[test]
fn a_short_job_finishes_without_long_waits() {
    // a 2 s job took 13 s end to end when the runner polled every 5 s and the watcher every 3 s
    let q = Queue::new("fast");
    let t = Instant::now();
    let o = q
        .cmd()
        .env_remove("HEAVY_TICK_MS") // the real default timing
        .args(["--need-gb", "0", "--"])
        .args(sh("exit 0"))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(
        t.elapsed() < Duration::from_secs(6),
        "took {:?}",
        t.elapsed()
    );
}

#[test]
fn a_reader_that_stops_early_does_not_crash_the_list() {
    // `heavy --list | head` panicked with "failed printing to stdout"
    let q = Queue::new("pipe");
    let mut child = q
        .cmd()
        .arg("--list")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take()); // the reader is gone before anything is printed
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
}
