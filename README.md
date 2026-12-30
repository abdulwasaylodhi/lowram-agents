# lowram-agents

![demo](docs/demo.gif)

lowram-agents is a set of three small Rust command-line tools that help run AI coding agents and heavy jobs on a low-memory computer: `heavy` (a job queue that waits for free RAM), `nightshift` (an unattended overnight runner for Claude Code) and `review-gate` (a Claude Code hook that asks for a self-review before the agent finishes or commits).

It was built for an 8 GB Windows laptop running four Claude Code sessions next to Blender, Unreal and Android builds. MIT licensed.

| Tool | Problem | What it does | Needs Claude Code |
| --- | --- | --- | --- |
| [`heavy`](#heavy-a-ram-aware-job-queue) | Two agents start a build at the same moment and the machine starts swapping or freezes. | Queues jobs from all terminals, runs one at a time, starts each only when enough RAM is free. | No |
| [`nightshift`](#nightshift-run-claude-code-overnight) | You have a list of tasks and want them done while you sleep. | Runs a queue of headless `claude -p` sessions until a stop time and writes a morning report. | Yes |
| [`review-gate`](#review-gate-self-review-before-finishing-or-committing) | The agent says "done" or commits without reviewing its own diff. | Blocks finishing and `git commit` until a review pass is recorded. | Yes |

## Install

Build from source with [Rust](https://rustup.rs) 1.89 or newer:

```sh
cargo install --git https://github.com/abdulwasaylodhi/lowram-agents
```

This installs three commands: `heavy`, `nightshift` and `review-gate`. Prebuilt binaries for Windows, macOS (Apple silicon and Intel) and Linux are on the [Releases page](https://github.com/abdulwasaylodhi/lowram-agents/releases): unpack one and put the three programs on your PATH.

Each tool is a single native binary (release builds on Windows are about 0.8 MB for `heavy`, 1.6 MB for `nightshift` and 1.3 MB for `review-gate`), with no Python or Node runtime to install. Measured on the author's Windows laptop: an idle `heavy` runner uses about 1.7 MB of private memory (8 MB working set), and one `review-gate` hook call takes about 10 ms. The Python scripts these tools replaced used 17.6 MB and 57 ms.

**Platforms.** Developed and used on Windows. The test suite runs on Windows, macOS and Linux for every change, but macOS and Linux have had little real-world use, so please [report problems](https://github.com/abdulwasaylodhi/lowram-agents/issues).

## When to use it, and when not to

Use it when:

- One machine is short of RAM and several terminals or agents start builds, renders or model runs on it.
- You want queued jobs to outlast a closed terminal, a sleep or a reboot.
- You use Claude Code and want tasks to run overnight, or want a self-review step enforced by a hook.

Do not use it when:

- **You need a distributed or multi-machine queue.** `heavy` is a queue for one user on one computer.
- **Your machine has RAM to spare and you want jobs in parallel.** `heavy` runs one job at a time.
- **You need a hard memory limit.** `--need-gb` is a condition for starting a job. It does not cap or reserve memory afterwards. Use containers or cgroups for that.
- **Jobs need keyboard input.** Jobs run with no stdin.
- **You need a security control.** `review-gate` is a reminder the agent cannot easily skip by accident, not a sandbox.
- **You do not use Claude Code.** Then only `heavy` is useful to you.
- **You run overnight work on Linux and expect the machine to stay awake by itself.** Keep-awake is built in for Windows and macOS only.

---

## heavy: a RAM-aware job queue

```sh
heavy --need-gb 3 -- npm run build
heavy --need-gb 6 --idle --label render -- blender -b scene.blend -a
heavy --no-wait --need-gb 2 -- python train.py     # queue it and return
heavy --list
```

```text
RUNNING
  #41   render          6 GB     2m old  blender -b scene.blend -a  (pid 18244)
QUEUED (2)
  #42   build           3 GB     1m old  npm run build
  #43   -               0 GB     0s old  cargo test
RECENT
  #40   tests           2 GB     9m old  cargo test  -> done, exit 0
runner: alive
queue folder: C:\Users\you\AppData\Local\heavy
```

By default the command waits, streams the job's log and exits with the job's exit code, so it fits into scripts and agent workflows. Stopping the waiting command (Ctrl+C, a tool timeout) does not cancel the job; use `heavy --cancel <id>`.

| Option | Meaning |
| --- | --- |
| `--need-gb <N>` | Free RAM required before the job starts (default 2) |
| `--idle` | Lowest CPU priority instead of below-normal |
| `--label <name>` | Short name shown in `--list` and notifications |
| `--no-wait` | Queue the job and return at once |
| `--stall-min <N>` | Minutes of no output and no CPU or disk use before a job counts as hung (default 20, 0 = off) |
| `--port <N>` | A port the job listens on, freed before a rerun (repeatable) |
| `--list` | Show running, queued, suspect and recently finished jobs |
| `--cancel <id>` | Drop a queued job or kill a running one |
| `--retry <id>` | Queue a finished or suspect job again, at the front |
| `--log <id>` | Print a job's log |

The command after `--` is run directly, not through a shell. For pipes or `&&`, wrap it: `heavy -- sh -c "a && b"`, or `heavy -- cmd /c "a && b"` on Windows.

### How the queue behaves

- **One job at a time, when it fits.** Jobs go into one first-in-first-out queue worked by a single background runner. A job starts when available RAM is at least its `--need-gb`. It runs in the folder and with the environment it was queued from.
- **Small jobs do not wait behind big ones.** If the job at the front needs more RAM than is free, the first later job that fits runs instead. The big job keeps its place.
- **The queue is on disk and the runner is detached.** Closing the terminal does not stop it. After a reboot the queue is still there, and the runner restarts when you add a job, or run `heavy --list` while jobs are queued. A job cut off by a reboot goes back to the front and starts again from the beginning (at most 3 reruns). To resume at login without typing anything, see [examples/startup.md](examples/startup.md).
- **Hung jobs do not block the queue.** A job whose log has not grown and whose processes used no CPU or disk for `--stall-min` minutes is killed with its process tree and moved to the back. After repeated stalls it is marked failed. A job that waits silently on a remote service counts as hung, so give it a longer limit or `--stall-min 0`.
- **Crash-aware on Windows.** If Windows logged an unexpected shutdown after a job started and the job was still marked running, it is marked `suspect` and not rerun on its own, because it may be what froze the machine. `heavy --retry <id>` reruns it.
- **Cleanup before a rerun.** Leftover processes from the last attempt are killed, and so is whatever now holds a port that attempt listened on, so the rerun does not fail with "address already in use".
- **Keeps the machine awake** while a job runs (Windows and macOS). Only idle sleep is blocked; the lid and power button still work.
- **Windows command names.** Bare names such as `npm` resolve to `npm.cmd`, and no console windows pop up.

### Notifications

Set `HEAVY_NOTIFY` to a shell command. It runs when a job starts, finishes, fails, stalls or is marked suspect, with `HEAVY_EVENT`, `HEAVY_JOB`, `HEAVY_LABEL` and `HEAVY_MESSAGE` set:

```sh
export HEAVY_NOTIFY='curl -s -d "$HEAVY_MESSAGE" ntfy.sh/my-topic'
```

On Windows the command runs through `cmd /C`. If quoting gets awkward, point it at a small script.

### Files

The queue lives in `$HEAVY_HOME`, else `%LOCALAPPDATA%\heavy` on Windows and `~/.local/state/heavy` elsewhere. Each job's log is `<id>.log`. The environment of the shell that queued the job is saved beside it so the job gets your PATH and keys. That file can hold secrets; it is kept private to your user and deleted when the job finishes or is cancelled (a suspect job keeps it until then).

---

## nightshift: run Claude Code overnight

Requires the [Claude Code](https://code.claude.com/docs/en/overview) CLI, logged in.

```sh
nightshift --until 07:00 --queue tonight.json
```

```json
[
  { "name": "fix-flaky-tests", "prompt": "Find and fix the flaky tests in tests/api. Commit each fix." },
  { "name": "docs", "prompt": "Update docs/ to match the current CLI flags.", "cwd": "site" }
]
```

Each task runs as a new headless `claude -p` session, top to bottom, until the stop time:

- **Retries.** A task that hits a usage limit or fails is started again every 20 minutes (`--retry-min`) until it succeeds or the stop time arrives. Later tasks wait behind it.
- **Timeouts.** A task that runs longer than `--task-timeout-min` (default 120) is stopped with its whole process tree and the next one starts.
- **Morning report.** Results are written to `nightshift/<date>/` (`nightshift/<date>-tonight/` for a queue file named `tonight.json`): `morning-report.md`, one file per task and a log. The report is rewritten after every task, so finished tasks are in it even if the run is cut short.
- **Unattended rules.** A short preamble tells Claude that nobody can answer questions, to do what it can around a blocker, to list the yes/no decisions for you at the end, and never to pay, delete user data, send messages or post publicly. These are instructions to the model, not enforced limits. `--no-preamble` drops it.
- **API key removed.** `ANTHROPIC_API_KEY` is removed from the session's environment so the run uses your Claude login (`--allow-api-key` keeps it). Other routes to paid billing, such as `ANTHROPIC_AUTH_TOKEN`, an `apiKeyHelper` setting or Bedrock/Vertex variables, are not touched.
- **Waits for inputs.** `"wait_for_file": {"path": "out/data.json", "contains": "done"}` holds a task until the file exists and contains the text.
- **Keeps the machine awake** (Windows and macOS; on Linux run it under `systemd-inhibit`).

Other options: `--model` (default `sonnet`), `--permission-mode` (default `auto`), `--extra-arg <arg>` (repeatable), `--claude <path>`, `--cwd`, `--out`, and `--dry-run` (print the plan and run nothing). The exit code is 0 when every task ended `ok`, 1 when any did not, and 2 for bad arguments or a bad queue file. Ctrl+C stops the current session's process tree.

To run it without a terminal window, on Windows:

```powershell
Start-Process -WindowStyle Hidden nightshift -ArgumentList '--until 07:00 --queue tonight.json'
```

Elsewhere, use `nohup nightshift --until 07:00 --queue tonight.json &`.

---

## review-gate: self-review before finishing or committing

A [Claude Code hook](https://code.claude.com/docs/en/hooks) that reads the session transcript and:

- **blocks finishing** (Stop hook) while files were edited after the last review pass;
- **blocks `git commit`** (PreToolUse hook) unless a review pass came after both the last edit and the last commit.

Set it up by printing the hooks snippet and merging it into your settings file (nothing is written for you):

```sh
review-gate init            # for this project (.claude/settings.local.json)
review-gate init --global   # for every project (~/.claude/settings.json)
```

Each block hands Claude a checklist: review the whole diff as a hostile reviewer, run what changed, ship a reported bug with a regression test, fix and repeat until a full pass finds nothing. Then Claude records the pass:

```sh
review-gate pass "reviewed the diff in src/ and tests/, ran the CLI against a real queue, cargo test passed"
```

To use your own review steps, set `REVIEW_GATE_CHECKLIST` to the path of a text file; the line saying how to record the pass is still added.

A note under 60 characters is refused. The gate cannot check that the review really happened or was any good.

Details:

- It acts inside the project root: the nearest folder at or above the hook's working directory that has a `.review-gate` file, else the nearest with `.git` (`REVIEW_GATE_ROOT` overrides). A `.review-gate` file therefore lets one gate cover a workspace folder that holds several repositories. Edits outside the root, to Claude's memory, to temp folders, `.git/` and `node_modules/` do not count. Add more with `REVIEW_GATE_IGNORE` (comma-separated).
- Subagents that can edit count as edits. Read-only types (Explore, Plan and a few others) do not; add yours with `REVIEW_GATE_READONLY_AGENTS`.
- The `.review-gate` file can also hold the settings, one `key = value` per line (environment variables win):

  ```ini
  # .review-gate
  ignore = generated, dist        # extra paths that never count as changes
  readonly_agents = my-researcher # extra subagent types that never edit
  checklist = docs/review.md      # your own review steps (relative to this folder)
  dir = .review-state             # where the log and loop counter live
  ```

- A `.review-gate-off` file in the project root turns it off there. With `REVIEW_GATE_ONLY_WITH_MARKER=1` it acts only in projects that contain a `.review-gate` file.
- A subagent running in the background counts when it reports back, not while it is still working.
- It is built not to trap a session: after 2 stop blocks in a row it lets go, and an error inside the gate allows the action.
- Edits made through the shell (`sed`, redirects, formatters) are not seen, and commits you make in your own terminal are not affected.
- Its log (`~/.claude/review-gate/`) stores pass notes, folder paths and the first 200 characters of blocked commit commands.

---

## Using it with AI agents

Add this to your project's `CLAUDE.md` or `AGENTS.md`:

```md
Start every heavy job (builds, test suites, renders, model runs) through
`heavy --need-gb <N> -- <command>`, never directly. N is the free RAM in GB the job needs.
If it may run longer than your command timeout, add `--no-wait`, then check it with
`heavy --list` and `heavy --log <id>`.
```

`heavy` is an ordinary command-line program, so any agent that can run shell commands can use it. An instruction file is a request, not enforcement: a job started without `heavy` is not queued.

## Compared with other tools

| | `heavy` | [task-spooler](https://viric.name/soft/ts/) (`ts`/`tsp`) | [pueue](https://github.com/Nukesor/pueue) | [GNU parallel](https://www.gnu.org/software/parallel/) |
| --- | --- | --- | --- | --- |
| Holds a job until enough RAM is free | Yes, set per job | No | No built-in RAM check | Yes, `--memfree`, for the jobs of one run |
| Queue you can add to from any terminal | Yes | Yes | Yes | Partly (`sem` limits how many run at once) |
| Queue kept across a reboot | Yes | No | Yes | No queue; `--joblog` with `--resume` can redo a batch |
| Native Windows | Yes | No | Yes | No |
| Several jobs at once | No | Yes | Yes | Yes |

If you want parallel slots, job groups, dependencies or pausing, pueue or task-spooler are more capable. If you have one batch of similar commands on Linux, `parallel --memfree` may be all you need. What `heavy` adds is the combination of a per-job RAM condition, backfill, a stall guard based on log growth and CPU/disk activity, suspect marking after a Windows crash, port cleanup before reruns and native Windows support.

- **`nohup`, `screen`, `tmux`** keep a process running after you close the terminal. They do not queue jobs or look at memory.
- **`cron` / Task Scheduler** start things at set times, whether or not the previous job has finished or RAM is free.
- **A shell loop around `claude -p`** is enough for a few short tasks. `nightshift` adds the stop time, retries after usage limits, per-task timeouts that kill the process tree, the report and the API key removal. It runs on your computer, which has to stay on.
- **A "review your work" line in `CLAUDE.md`** costs nothing but the model can skip it. `review-gate` is run by Claude Code itself at the moment of finishing or committing, at the price of extra turns when it blocks.

## FAQ

### How do I stop Claude Code agents from freezing my 8 GB laptop?

Make them start builds, renders and model runs through `heavy --need-gb <N> -- <command>` from the lowram-agents project, by saying so in `CLAUDE.md`. `heavy` queues those jobs from all sessions, runs one at a time and starts each only when N GB of RAM is free. It does not reduce the memory Claude Code itself uses, and it only controls jobs that are started through it.

### How do I run Claude Code overnight unattended?

Write your tasks in a JSON file and run `nightshift --until 07:00 --queue tonight.json`. It runs each task as a headless `claude -p` session, retries after usage limits and errors, stops tasks that exceed a time limit, and writes `morning-report.md`. The computer must stay on, and you should review the changes in the morning.

### How do I make Claude Code review its changes before committing?

Install `review-gate`, run `review-gate init`, and merge the printed hooks into your Claude Code settings. The hook then blocks `git commit` and finishing until Claude records a review pass with `review-gate pass "<what was reviewed and run>"`. It prevents forgetting; it cannot verify the quality of the review.

### Does heavy work on Windows?

Yes. `heavy` is a native Windows program that needs no WSL or Cygwin, resolves names such as `npm` to `npm.cmd`, and after an unexpected shutdown marks the job that was running as suspect instead of rerunning it. Windows is the platform it is developed on.

### Does nightshift use my API key or my subscription?

`nightshift` removes `ANTHROPIC_API_KEY` from the environment of each `claude` session, so it uses the login Claude Code already has, such as a Claude subscription. It keeps the key if you pass `--allow-api-key`. It does not touch `ANTHROPIC_AUTH_TOKEN`, an `apiKeyHelper` setting or Bedrock/Vertex variables, so check those if you must avoid paid usage.

### What happens to nightshift when I hit a Claude usage limit?

`nightshift` waits 20 minutes (`--retry-min`) and starts the same task again in a new session, and keeps doing so until it succeeds or the stop time arrives. Tasks after it wait. Because the new session does not resume the old one, write prompts that can safely continue from partly done work.

### Do queued heavy jobs survive closing the terminal or rebooting?

Closing the terminal or sleeping does not lose the `heavy` queue, because it is stored on disk and worked by a detached background runner. After a reboot, the queue continues when you add a job or run `heavy --list` with jobs queued, or on its own if you add the runner to your login items. A job that was cut off starts again from the beginning; `heavy` does not checkpoint work.

### Can I use lowram-agents with Codex, Cursor or other coding agents?

`heavy` works with any agent or person that can run a shell command. `nightshift` runs the Claude Code CLI, and `review-gate` depends on Claude Code hooks and transcripts, so those two are specific to Claude Code.

## Why

These came out of running a small studio from one 8 GB laptop with four Claude Code sessions working in parallel. The rules come from things that broke: two renders started together and froze the machine, a hung deploy held up every other job for an hour, an automatic rerun replayed the render that had just crashed the PC.

The repository has over 80 tests covering each tool end to end. Run them with `cargo test`.

## License

[MIT](LICENSE)
