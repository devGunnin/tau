# Tau

A thin runner for the Claude Code, Codex and agy (Antigravity) CLIs. It starts the CLI headless, streams what
the agent does as JSON lines, and reports tokens, cost and the session to resume. It stays
out of the agent's way: no rules, no reminders, no extra tools, no permission prompts.

Models are used only through the CLIs' own subscription login, and Tau never reads or
writes credentials. Before each run it asks the CLI how it is logged in (`claude auth
status`, `codex login status`, `agy login --status`) and refuses to run unless the answer is a successful report
of the subscription login. It
also withholds the variables that would switch a CLI to an API key or a cloud provider
(`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK`,
`CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `OPENAI_API_KEY`, `CODEX_API_KEY`,
`GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `AGY_ADC_AUTH`) and
pins Codex to its built-in OpenAI provider. agy counts only when it reports a Google OAuth
sign-in.

Tools such as [Aeon](https://github.com/devGunnin/aeon) depend on
[Tau](https://github.com/devGunnin/tau)'s command line and output.
Breaking changes to either need their agreement first.

## Install

On Linux x86_64 (glibc) or macOS arm64, this installer is pinned to Aeon v0.1.9 and
Tau v0.1.4. The script checks both SHA-256 sums before replacing either binary in
`~/.local/bin`. It needs `curl` and either `sha256sum` or `shasum`.

```sh
script=$(curl -fsSL https://raw.githubusercontent.com/devGunnin/aeon/v0.1.9/install.sh) &&
  sh -c "$script" &&
  export PATH="$HOME/.local/bin:$PATH"
```

Add the `export` line to your shell profile to keep it across sessions.
To build Tau alone from source on Unix, use Rust 1.87+ and
`cargo install --locked --path .`.

## Quickstart

Run `tau models` to see model names and effort levels. For a live run,
install and sign in to Claude Code, Codex or agy on `PATH`. In a trusted checkout,
try this with a Claude subscription that includes the selected model.

```sh
tau models
tau run --engine claude-code --model claude-sonnet-5-5 --effort medium 'Summarize this repository'
```

The command streams JSON lines and ends with a `done` event.

## Model suggestions

Only `tau models` discovers models. It reads Claude Code’s most recently updated
`~/.claude/cache/model-catalog/*-cc.json` and Codex’s `~/.codex/models_cache.json`
when available. These suggestions can lag behind a release or account switch until
the CLI refreshes its catalog. Tau respects `CLAUDE_CONFIG_DIR` and `CODEX_HOME`.

For Antigravity it calls `agy models`, which can contact the service. Tau waits
up to 3.5 seconds and caches successful lists for 15 minutes under
`~/.cache/tau`. Each engine falls back independently to built-in examples.

To add suggestions, put one engine and model per line in `~/.config/tau/models`.
Tau respects `XDG_CONFIG_HOME` and `XDG_CACHE_HOME`.

```
codex my-custom-model
agy my-gemini-model
```

Effort suggestions apply to the engine and can vary by model. You can always
pass any model ID directly to `tau run`.

## CLI

```
tau run --engine claude-code|codex|agy --model M --effort X [--cwd D]
        [--detach [--after ID,ID]]
        [--resume SESSION] [--time-limit SECS] [--extra-system TEXT] PROMPT
```

| Flag | Meaning |
| --- | --- |
| `--engine` | `claude-code`, `codex` or `agy`. Required. |
| `--model` | Passed to the CLI as given. Required. For agy, name the model without its effort suffix (`gemini-4-neon`, not `gemini-4-neon-high`): agy rejects both together. |
| `--effort` | Required. Run `tau models` for example models and effort levels, available offline. |
| `--cwd` | Where the agent works. Default: the current directory. |
| `--resume` | The `session` of an earlier `done` line, to continue that conversation. |
| `--time-limit` | Seconds (decimals allowed) after which the run is stopped, login check included. Default: none. |
| `--extra-system` | Your text for the system prompt. |
| `PROMPT` | One argument. `-` reads the prompt from stdin, for prompts too long for an argument. |

Flags also take `--flag=value`. After `--`, a prompt may start with dashes.

### Helpers and messages

From an engine's shell, pick a helper and give it a task. Tau puts its binary directory
first on `PATH` and saves that value in `TAU_PATH`. If a login shell resets `PATH`,
prefix the command with `PATH="$TAU_PATH"`, as in `PATH="$TAU_PATH" tau peers`.

```sh
id=$(tau run --detach --engine codex --model gpt-6.2-sol --effort high "Check the parser")
tau send "$id" "Focus on empty input"
tau run --detach --after "$id" --engine claude-code --model sonnet --effort medium "Review the changes"
tau wait "$id"
```

Use `tau peers` to find runs and `tau send parent "update"` to reply. `tau inbox`
consumes unread JSON lines. `inbox --wait [SECS]` and `wait ID... [--timeout SECS]` wait
indefinitely unless given seconds. An expired inbox wait prints nothing. An expired run
wait exits nonzero and leaves the runs alone. Parents receive completion messages.
Claude Code and Codex also check the inbox after tool calls. agy can check it between steps.

`--detach` prints the id immediately. `--after` takes comma-separated ids. Work stays
`pending` until all those engines succeed, or becomes `blocked` if any fails.
`tau cancel ID` stops the run and its descendants. Foreground runs and `wait` report
the final `done` record once the subtree finishes, including queued work.
A detached root without a bus starts in its own session and prints its output log path to stderr.
The log is named `tau-<32 hex digits>.log` in the system temporary directory.

### Shared bus

A root starts an in-process server for its tree. Engines inherit `TAU_BUS`,
`TAU_RUN`, `TAU_PATH`, `TAU_DEPTH` (root 0) and, for helpers, `TAU_PARENT`. Set
`TAU_NAME` to name the next run or `TAU_MAX_DEPTH` to opt into a depth limit.
A name can be reused after its engine finishes. Unread messages carry over. `peers` and
`wait` use the latest run with that name when the request starts. Reuse during a wait
leaves that wait attached to the original run.

To share a bus across shells or inspect detached roots, start `tau serve [--state FILE]`
and export its printed URL as `TAU_BUS` in the clients. The default address is
`127.0.0.1:0`. With `--listen HOST:PORT` use a trusted network or tunnel. **Anyone with
the URL can run unsandboxed jobs on the server host**, using its login and the requested
absolute working directory. Keep the URL and state file private. HTTP is unencrypted.
The optional JSONL journal stores prompts, results and messages. Restart with the same
file to restore unread messages, runs and pending work. Interrupted engines count as
failed, so their dependents block. Use the new URL after a restart.

The server launches the engines. Restart `tau serve` on the updated binary to pick up
changes to engine arguments.

HTTP clients send the URL fragment as `Authorization: Bearer TOKEN`. `GET /events`
streams changes as JSON lines. `GET /peers` lists runs. JSON POSTs to `/run`, `/send`,
`/inbox`, `/wait` and `/cancel` back the corresponding commands.
For foreground runs, `POST /run` returns the numeric run key in the `tau-run-key`
response header. Detached runs return the run ID without this header.

### Output

Foreground runs print one JSON object per line on stdout, ending with `done`.

```json
{"type":"session","id":"f2664d8f-111b-4561-9fb0-be11d8ff0a3a"}
{"type":"tool","name":"Bash","summary":"echo hi"}
{"type":"text","text":"done"}
{"type":"usage","input":4,"output":80,"cache_read":39759,"cache_write":16069,"cost_usd":0.00365179}
{"type":"done","id":"review","parent":null,"engine":"claude-code","model":"sonnet","effort":"high","children":[],"total_tokens":55912,"total_cost_usd":0.00365179,"status":"ok","final_text":"done","tokens":{"input":4,"output":80,"cache_read":39759,"cache_write":16069},"cost_usd":0.00365179,"seconds":4.57,"session":"f2664d8f-111b-4561-9fb0-be11d8ff0a3a"}
```

| Line | Fields |
| --- | --- |
| `session` | `id`: pass it to `--resume`. |
| `text` | `text`: one complete message from the agent. |
| `tool` | `name`, `summary`: the agent started a tool call. Claude Code names its tool (`Bash`); Codex names the kind of step (`command_execution`, `file_change`, ...); agy names its tool (`run_command`). |
| `usage` | `input`, `output`, `cache_read`, `cache_write`, `cost_usd`: running totals of this run so far. |
| `done` | `status`, `final_text`, `tokens`, `cost_usd`, `seconds`, `session`, and `error` or `warning` when there is one. |

`status` and the exit code:

| `status` | Exit code | Meaning |
| --- | --- | --- |
| `ok` | 0 | The CLI finished its turn and exited cleanly, or Tau ended it after a successful result. |
| `failed` | 1 | The CLI reported an error, crashed, could not be started, or is not on its subscription login. `error` says why. |
| `timed_out` | 124 | `--time-limit` passed and Tau stopped the run. |
| `cancelled` | 130 | Tau received SIGINT, SIGTERM or SIGHUP and stopped the run. |

When one engine process completes several turns, `final_text` keeps their nonempty reports
in order, separated by a blank line. A later failure sets the run status and error while
keeping the reports already delivered. If no turn supplied a report, `final_text` holds the
last streamed message.

A bad run command line exits 2 with a message on stderr and prints no JSON.

`timed_out` and `cancelled` say that Tau stopped the process. `final_text`, `tokens` and
`session` still hold what the run produced up to then, so a stopped run can be resumed.

### Tokens and cost

- `tokens` holds `input`, `output`, `cache_read` and `cache_write`. The four are disjoint:
  `input` excludes cached tokens, and their sum is the run's total.
- Claude Code can include earlier turns of a resumed session in its model totals and price.
- The CLI includes `id`, `parent`, `engine`, `model`, `effort` and direct `children` ids.
  `total_tokens` sums all four counts across this run and descendants. `total_cost_usd`
  sums reported costs only and is null when none are known.
- `cost_usd` is the figure Claude Code reports (its list-price equivalent, not a charge on a
  subscription). It is `null` for Codex and agy, which report none, and for a Claude Code run that
  was stopped before its result.
- Claude Code streams changes in usage per assistant message ID, including between results.
  Each result reconciles the counters against all-model totals where available, then against
  that turn’s usage. Between results, the last reported cost accompanies the live token estimate.
- Codex prints a session's lifetime usage, and only when a turn completes. Tau reads the
  session's record under `$CODEX_HOME/sessions` (default `~/.codex`) to subtract earlier
  runs and recover counts when the CLI omits usage or stops early. If the record is
  missing or incomplete, `warning` says which numbers are affected. Without a resume
  baseline, session totals appear only in `done` with the R7 warning. They are omitted
  from `usage` so a client that loses `done` cannot mistake them for this run's tokens.
- agy reports usage per model call; Tau sums those. Its turn result reports the whole
  conversation, earlier runs included, so it is not used. Thinking counts as `output`.

### Stopping

SIGINT, SIGTERM or SIGHUP to a foreground run, or its optional time limit, stops the
run tree. Each engine has its own process group so cancelling a helper spares its
siblings. Tau sends each affected group SIGTERM, then SIGKILL after 3 seconds.
During the login check, the status command's process group gets SIGKILL immediately.
`done` is still printed, also when the signal comes before the CLI was started: while the
prompt is read or the login is checked. Closing stdout during a run cancels it when
Tau next writes.

After a turn's result, the CLI gets 2 seconds to exit. A new Codex turn clears that
deadline until the turn finishes. Claude Code can process notifications for previously
stopped tasks before it runs a resumed prompt. These notifications contribute usage
and reports, while the prompt's result starts the exit grace period. If the CLI outlives
the deadline, for example while waiting on a background command, Tau stops its tree
the way it stops a cancelled run. `done` reports the agent's result.

By default a background process can outlive a clean exit, and changing groups or
sessions can escape cancellation. On Linux, use `tau serve --cleanup tree` to
run each login check and engine in a private session under its own child subreaper.
When the CLI exits, the supervisor kills and reaps its remaining descendants, including
those in new sessions. Bus helpers have separate supervisors and keep their usual
lifetimes. The server needs a local PID namespace view of `/proc` with
`/proc/thread-self/children`.

Under that supervisor the CLI also gets a stop hook. When the agent ends its turn while
processes outside the CLI's own session are still running, the hook asks once: it lists
them by PID and command, and says that if the agent needs their results, it should wait
for them, and otherwise end its turn. Only the supervisor's descendants are listed or
stopped. Another process is left alone even if it runs the same program with the same
environment. An app that a command opens, for example a benchmark starting a file
manager, belongs to the run even when its window is on the user's desktop, and so does
anything the user then starts from that app. Tau does not guess which of the run's
processes the agent's commands started. Claude Code and Codex run commands in new
sessions, but a hook or MCP server can leave that session too, and then the agent spends
one short turn on it. Processes in the CLI's session, the hook itself, session daemons
such as `gpg-agent`, `ssh-agent` and SSH control masters, and git's automatic
maintenance are left out. The hook never asks a cancelled, timed-out or grace-stopped
run to wait, and keeps its state in a private directory for the run. When the CLI has
exited, cleanup stops every process still running outside the CLI's session and
`done.warning` names them, for example `after the CLI exited, cleanup stopped 1 process
this run started, still running outside the CLI's session (agent was asked): 4242 sleep
30`. Long lists end with a count of omitted processes. It says `after the run was
stopped` for a cancel, time limit or forced stop, `tried to stop` if cleanup failed, and
`agent was not asked` unless the hook's question reached the CLI. agy has no hooks, so
its runs only get the warning. Codex kills a command's process group when the command
returns, so there only jobs started in a new session reach the hook.

Some Codex models at times end a task with "I couldn't do this" before using any tool.
When a Codex session ends its turn and has never called a tool, the same hook asks once
per run to carry the task out, to report the exact error if something blocks it, or to
send the reply again if it was already complete. This costs an extra turn even for a
complete answer. Once the turn completes, `final_text` keeps both replies in order,
counting an exact repeat once. A run cut short before that reports its latest text.

If Linux denies a signal or a child cannot be reaped within five seconds, the run
reports the cleanup error in `done.error`, including on cancellation and timeout.
Such a child can survive. If the supervisor itself fails to answer a forced stop
within six seconds, the server kills that supervisor and reports incomplete cleanup.
If the server dies, the supervisor wakes and drains the run. Killing the supervisor
itself with SIGKILL can leave descendants behind.

## What Tau adds to a run

The CLIs are started like this, with the prompt on stdin:

```
claude -p --output-format stream-json --verbose --dangerously-skip-permissions
       --disallowedTools Task,Agent,Workflow --settings=HOOKS --model=M --effort=X
       [--resume=S] [--append-system-prompt=TEXT]
codex exec [resume] --json --dangerously-bypass-approvals-and-sandbox --skip-git-repo-check
       -c model_provider="openai" -c agents.enabled=false
       -c features.multi_agent=false -c features.multi_agent_v2=false
       -m M -c model_reasoning_effort="X" [SESSION] -
agy --print= --input-format=stream-json --output-format=stream-json
    --dangerously-skip-permissions --model=M --effort=X [--conversation=S]
```

agy takes the prompt as one `stream-json` message on stdin.

Permissions and the sandbox are bypassed. Tau does not sandbox: choose `--cwd`, the
user and the machine with that in mind.

Tau disables Codex's native subagent tools and Claude Code's Task, Agent and Workflow
tools so both engines can use explicit Tau helpers. Claude Code skills configured with
`context: fork` can still run outside Tau's tree. These forks have no separate Tau child
record, and their usage is included in the parent run's totals as reported by Claude Code.
agy 1.5.30 has no verified way to turn off its subagent tools, so they stay available.
A new session gets a short instruction to work unattended and report back. On a bus,
it also gets a list of optional helper and messaging commands.
`--extra-system` follows it in the system prompt for Claude Code or before the task for
Codex and agy. A resumed session skips the preamble.

The CLIs' own configuration (CLAUDE.md, AGENTS.md, hooks, MCP servers, plugins) applies
as it would in a terminal. Tau does not touch it. On a bus, Tau adds its inbox hook, and
Codex then skips its hook trust review, so enabled Codex hooks run as Claude Code's do.
With `--cleanup tree` Tau adds its stop hook the same way.

## Library

The Rust library runs individual engines. The command line adds the shared bus and tree accounting.

```rust
use tau::{Engine, Event, RunSpec};
use std::time::Duration;

let mut spec = RunSpec::new(Engine::Codex, "Fix the failing test.");
spec.cwd = Some("/work/repo".into());
spec.time_limit = Some(Duration::from_secs(3600));

let run = tau::start(spec)?;
let cancel = run.canceller(); // Clone + Send: cancel from any thread
for event in run {
    match event {
        Event::Text { text } => println!("{text}"),
        Event::Done(done) => println!("{:?} {:?}", done.status, done.session),
        _ => {}
    }
}
```

| Item | What it is |
| --- | --- |
| `RunSpec` | `engine`, `prompt`, and optional `model`, `effort`, `cwd`, `resume`, `time_limit`, `extra_system`, `program` (a CLI binary other than the one on `PATH`). |
| `start(spec) -> Result<Run, Error>` | Returns at once. The run checks the CLI's login, then starts it; a CLI that is refused or missing ends the run `failed`. |
| `run(spec) -> Result<Done, Error>` | Starts it and waits for the result. |
| `Run` | An iterator of `Event`, ending with `Event::Done`. `canceller()`, `cancel()`, `wait() -> Done` (also after the events were read). Dropping it does not stop the CLI. |
| `Event` | `Session`, `Text`, `Tool`, `Usage`, `Done`: the JSON lines above, via serde. |
| `Done` | `status`, `final_text`, `tokens`, `cost_usd`, `seconds`, `session`, `error`, `warning`. |
| `Error` | `Invalid` (the spec cannot be run) or `Refused` (the host process ignores SIGCHLD or the driver thread could not start). Nothing was started. |
| `PREAMBLE` | The instruction added to a new session. Bus help follows only with `lineage` set. |

## Limits

- Unix only.
- A library host must let Tau reap the children it starts. Ignoring SIGCHLD or
  independently waiting for those children can release their PIDs early. The
  `tau` binary resets SIGCHLD for itself.
- Claude Code finds a session to resume only from the directory it was started in.
- In default mode, abruptly killing the host can leave engine descendants running.
- A background process the agent leaves holding the CLI's output open delays `done` by up
  to 2 seconds after a clean exit.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests run against the fake CLIs in `tests/fake` and call no model. Ignored smoke tests
run a real prompt and a resume on each CLI, using your login:

```sh
cargo test --test library -- --ignored smoke
```
