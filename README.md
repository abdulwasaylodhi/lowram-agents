# lowram-agents

**Run AI coding agents and heavy jobs on a small laptop without freezing it.**

Three small Rust tools, built for an 8 GB Windows laptop that runs Claude Code in four terminals at once, plus Blender, Unreal and Android builds. They work on Windows, macOS and Linux, have no runtime dependencies, and idle at about 1 MB of RAM.

| Tool | What it fixes |
| --- | --- |
| [`heavy`](#heavy-a-ram-aware-job-queue) | Two agents start a build at the same moment and the machine swaps to death. `heavy` queues heavy jobs, runs one at a time, starts each only when enough RAM is free, and survives sleep and reboots. |
| [`nightshift`](#nightshift-let-claude-work-while-you-sleep) | You have a list of tasks and a night of unused usage limits. `nightshift` runs a queue of headless Claude Code sessions until a stop time and leaves a morning report. |
| [`review-gate`](#review-gate-no-unreviewed-change-leaves-the-session) | Agents say "done" or commit without reviewing their own diff. `review-gate` is a Claude Code hook that blocks finishing and `git commit` until a real review pass is recorded. |

```text
$ heavy --need-gb 3 -- npm run build          # waits for RAM, streams the log, exits with the build's code
$ heavy --list
RUNNING
  #41   render          6 GB     2m old  blender -b scene.blend -a  (pid 18244)
QUEUED (2)
  #42   build           3 GB     1m old  npm run build
  #43   -               0 GB     0s old  cargo test
runner: alive
```

## Install

Download a binary from [Releases](https://github.com/abdulwasaylodhi/lowram-agents/releases) and put it on your PATH, or build from source:

```sh
cargo install --git https://github.com/abdulwasaylodhi/lowram-agents
```

You get three commands: `heavy`, `nightshift` and `review-gate`.

---

## heavy: a RAM-aware job queue

```sh
heavy --need-gb 3 -- npm run build
heavy --need-gb 6 --idle --label render -- blender -b scene.blend -a
heavy --no-wait --need-gb 2 -- python train.py     # queue it and return
heavy --list | --cancel <id> | --retry <id> | --log <id>
```

Each job goes into one first-in-first-out queue that a single background runner works through:

- **One at a time, only when it fits.** A job starts when free RAM is at least its `--need-gb`, at below-normal CPU priority (lowest with `--idle`). It runs in your current folder with your shell's environment.
- **Small jobs don't wait behind big ones.** If the job at the front needs more RAM than is free, the first later job that fits runs instead. The big job keeps its place.
- **Survives everything.** The queue lives on disk and the runner is detached, so closing the terminal, a sleep or a reboot loses nothing. A job cut off by a reboot goes back to the front.
- **Hung jobs don't block the queue.** A job whose log hasn't grown *and* whose processes used no CPU or disk for 20 minutes (`--stall-min`, 0 = off) is killed with its whole process tree and moved to the back. A quiet download or a long compile is never killed.
- **Crash-aware (Windows).** If Windows logged a crash while a job ran, that job is marked `suspect` and is not rerun on its own, because rerunning the render that froze the machine tends to freeze it again. `heavy --retry <id>` reruns it.
- **Clean reruns.** Before a rerun, leftover processes from the last attempt are killed and the ports they listened on are freed, so the rerun doesn't die on "address already in use".
- **Keeps the machine awake** while a job runs (Windows and macOS). Only idle sleep is blocked; the lid and power button still work.
- **Windows quirks handled.** Bare names like `npm` resolve to `npm.cmd`, and no console windows pop up.

By default the command waits, streams the job's log and exits with the job's exit code, so it drops into scripts and agent workflows unchanged. Tell your agents to use it in your `CLAUDE.md` or `AGENTS.md`:

```md
Start every heavy job (builds, renders, model runs) through `heavy --need-gb <N> -- <command>`, never directly.
```

**Notifications.** Set `HEAVY_NOTIFY` to a shell command. It runs on every start, finish and stall, with `HEAVY_EVENT`, `HEAVY_JOB`, `HEAVY_LABEL` and `HEAVY_MESSAGE` set:

```sh
export HEAVY_NOTIFY='curl -s -d "$HEAVY_MESSAGE" ntfy.sh/my-topic'
```

**Resume after a reboot.** Any `heavy` command restarts the runner, including `heavy --list`. To have the runner resume on its own at login, see [examples/startup.md](examples/startup.md).

**Where things live.** The queue is in `$HEAVY_HOME`, else `%LOCALAPPDATA%\heavy` on Windows and `~/.local/state/heavy` elsewhere. Each job's log is `<id>.log`. The adder's environment is saved beside the job so the job gets your PATH and keys. That file is private to your user and deleted as soon as the job finishes.

---

## nightshift: let Claude work while you sleep

```sh
nightshift --until 07:00 --queue tonight.json
```

```json
[
  { "name": "fix-flaky-tests", "prompt": "Find and fix the flaky tests in tests/api. Commit each fix." },
  { "name": "docs", "prompt": "Update docs/ to match the current CLI flags.", "cwd": "site" }
]
```

Each task runs as a headless `claude -p` session, one after another, until the stop time:

- **Usage limits don't end the night.** A task that hits a usage limit or fails is retried every 20 minutes (`--retry-min`) until it succeeds or the stop time arrives. A task that runs too long (`--task-timeout-min`, default 120) is stopped, with its whole process tree, and the queue moves on.
- **A morning report.** `nightshift/<date>/morning-report.md` sums up every task, plus one file per task and a log. The report is rewritten after every task, so even a crash leaves one.
- **Built for unattended work.** A short preamble (`--no-preamble` to drop it) tells Claude that nobody can answer questions, to do everything around a blocker, list the exact yes/no decisions for you at the end, and never pay, delete user data, send messages or post publicly.
- **Uses your subscription.** `ANTHROPIC_API_KEY` is removed from the session's environment so runs use your Claude login, not the paid API (`--allow-api-key` keeps it). Other routes to paid billing, such as `ANTHROPIC_AUTH_TOKEN`, an `apiKeyHelper` setting, or Bedrock/Vertex variables, are not touched.
- **Waits for inputs.** `"wait_for_file": {"path": "out/data.json", "contains": "done"}` holds a task until another task or job has produced its input.
- **Keeps the machine awake** (Windows, macOS; on Linux run it under `systemd-inhibit`).

Options: `--model sonnet`, `--permission-mode auto`, `--extra-arg <arg>` (repeatable), `--cwd`, `--out`, `--dry-run` (print the plan, run nothing). Exit code is 0 when every task ended `ok`, 1 when any didn't, and 2 for a bad queue file. Ctrl+C stops the current session's whole process tree. To run it without a terminal, use `Start-Process -WindowStyle Hidden nightshift ...` on Windows or `nohup nightshift ... &` elsewhere.

---

## review-gate: no unreviewed change leaves the session

A [Claude Code hook](https://docs.claude.com/en/docs/claude-code/hooks) that reads the session transcript and:

- **blocks finishing** (Stop hook) while files were edited after the last review pass;
- **blocks `git commit`** (PreToolUse hook) unless a review pass came after the last edit and the last commit.

Each block hands Claude a checklist: review the whole diff as a hostile reviewer, run what changed, ship a reported bug with a regression test, fix and repeat until a full pass finds nothing. Then Claude records the pass:

```sh
review-gate pass "reviewed the diff in src/ and tests/, ran the CLI against a real queue, cargo test: 15 passed"
```

A note under 60 characters is refused. Print the settings to add with:

```sh
review-gate init            # for this project (.claude/settings.local.json)
review-gate init --global   # for every project (~/.claude/settings.json)
```

Details:

- It acts inside the project root, meaning the nearest folder with `.git` above the hook's working directory (`REVIEW_GATE_ROOT` overrides). Edits outside the root, to Claude's memory, to temp folders, `.git/` and `node_modules/` don't count. Add more with `REVIEW_GATE_IGNORE` (comma-separated).
- Read-only subagents (Explore, Plan, …) don't count as edits; add yours with `REVIEW_GATE_READONLY_AGENTS`.
- A file `.review-gate-off` in a project turns it off there. With `REVIEW_GATE_ONLY_WITH_MARKER=1` it acts only in projects that contain `.review-gate`.
- It never traps a session. After 4 stop blocks in a row it lets go, and a crash in the gate always allows.
- It's a guardrail against forgetting, not a security boundary. Edits made through the shell (`sed`, formatters) aren't seen. Its log (`~/.claude/review-gate/`) stores pass notes and the first 200 characters of blocked commit commands.

---

## Why

These came out of running a small studio from one 8 GB laptop with four Claude Code sessions working in parallel. Every rule in them comes from something that broke: two renders started together and froze the machine, a hung deploy held up every other job for an hour, an auto-rerun replayed the render that had just crashed the PC. Each one is in the tests, named after what went wrong.

## License

MIT
