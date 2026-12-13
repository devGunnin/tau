# pneuma

A thin runner for the Claude Code and Codex CLIs. It starts the CLI headless, streams what
the agent does as JSON lines, and reports tokens, cost and the session to resume. It stays
out of the agent's way: no rules, no reminders, no extra tools, no permission prompts.

Models are used only through the CLIs' own subscription login, and Pneuma never reads or
writes credentials. Before each run it asks the CLI how it is logged in (`claude auth
status`, `codex login status`) and refuses to run unless the answer is a successful report
of the subscription login. It
also withholds the variables that would switch a CLI to an API key or a cloud provider
(`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK`,
`CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `OPENAI_API_KEY`, `CODEX_API_KEY`) and
pins Codex to its built-in OpenAI provider.

This command line and its output are what other tools build on (Agora among them): a
breaking change to either needs their agreement first.

## Install

Needs a Unix system, Rust 1.87 or newer, and `claude` and/or `codex` on `PATH`, logged in.

```sh
cargo install --path .
```

## CLI

```
pneuma run --engine claude-code|codex --model M [--effort X] [--cwd D]
           [--resume SESSION] [--time-limit SECS] [--extra-system TEXT] PROMPT
```

| Flag | Meaning |
| --- | --- |
| `--engine` | `claude-code` or `codex`. Required. |
| `--model` | Passed to the CLI as given. Required. |
| `--effort` | Passed to the CLI as given. Left out, the CLI's own default applies. |
| `--cwd` | Where the agent works. Default: the current directory. |
| `--resume` | The `session` of an earlier `done` line, to continue that conversation. |
| `--time-limit` | Seconds (decimals allowed) after which the run is stopped, login check included. Default: none. |
| `--extra-system` | Your text for the system prompt. |
| `PROMPT` | One argument. `-` reads the prompt from stdin, for prompts too long for an argument. |

Flags also take `--flag=value`. After `--`, a prompt may start with dashes.

### Output

One JSON object per line on stdout. The last line is always `done`.

```json
{"type":"session","id":"f2664d8f-111b-4561-9fb0-be11d8ff0a3a"}
{"type":"tool","name":"Bash","summary":"echo hi"}
{"type":"text","text":"done"}
{"type":"usage","input":4,"output":80,"cache_read":39759,"cache_write":16069,"cost_usd":0.00365179}
{"type":"done","status":"ok","final_text":"done","tokens":{"input":4,"output":80,"cache_read":39759,"cache_write":16069},"cost_usd":0.00365179,"seconds":4.57,"session":"f2664d8f-111b-4561-9fb0-be11d8ff0a3a"}
```

| Line | Fields |
| --- | --- |
| `session` | `id`: pass it to `--resume`. |
| `text` | `text`: one complete message from the agent. |
| `tool` | `name`, `summary`: the agent started a tool call. Claude Code names its tool (`Bash`); Codex names the kind of step (`command_execution`, `file_change`, ...). |
| `usage` | `input`, `output`, `cache_read`, `cache_write`, `cost_usd`: running totals of this run so far. |
| `done` | `status`, `final_text`, `tokens`, `cost_usd`, `seconds`, `session`, and `error` or `warning` when there is one. |

`status` and the exit code:

| `status` | Exit code | Meaning |
| --- | --- | --- |
| `ok` | 0 | The CLI finished its turn and exited cleanly. |
| `failed` | 1 | The CLI reported an error, crashed, could not be started, or is not on its subscription login. `error` says why. |
| `timed_out` | 124 | `--time-limit` passed and Pneuma stopped the run. |
| `cancelled` | 130 | Pneuma received SIGINT, SIGTERM or SIGHUP and stopped the run. |

A bad command line exits 2 with a message on stderr and prints no JSON.

`timed_out` and `cancelled` say that Pneuma stopped the process. `final_text`, `tokens` and
`session` still hold what the run produced up to then, so a stopped run can be resumed.

### Tokens and cost

- `tokens` holds `input`, `output`, `cache_read` and `cache_write`. The four are disjoint:
  `input` excludes cached tokens, and their sum is the run's total.
- Counts cover this run only, also for a resumed session.
- `cost_usd` is the figure Claude Code reports (its list-price equivalent, not a charge on a
  subscription). It is `null` for Codex, which reports none, and for a Claude Code run that
  was stopped before its result.
- Claude Code: totals come from the final result and include subagents. Until then, and for
  a stopped run, they are the sum of the messages seen, which undercounts output a little.
- Codex prints a session's lifetime usage, and only when a turn completes. Pneuma reads the
  session's record under `$CODEX_HOME/sessions` (default `~/.codex`) to subtract earlier
  runs and to count a run that was stopped. When that record is missing, `warning` says
  which numbers are affected.

### Stopping

SIGINT, SIGTERM or SIGHUP to `pneuma`, or the time limit, stops the whole process tree: the
agent CLI runs in its own process group, which gets SIGTERM, then SIGKILL after 3 seconds.
During the login check, the status command's process group gets SIGKILL immediately.
`done` is still printed, also when the signal comes before the CLI was started: while the
prompt is read or the login is checked. A process that moved itself to another group or
session escapes.

When the CLI exits by itself, Pneuma signals nothing: what the agent left running in the
background keeps running. If stdout is closed while a run is going, the run is cancelled.

## What Pneuma adds to a run

The CLIs are started like this, with the prompt on stdin:

```
claude -p --output-format stream-json --verbose --dangerously-skip-permissions
       [--model=M] [--effort=X] [--resume=S] [--append-system-prompt=TEXT]
codex exec [resume] --json --dangerously-bypass-approvals-and-sandbox --skip-git-repo-check
       -c model_provider="openai" [-m M] [-c model_reasoning_effort="X"] [SESSION] -
```

Permissions and the sandbox are bypassed. Pneuma does not sandbox: choose `--cwd`, the
user and the machine with that in mind.

The only text of its own that Pneuma sends is this, once, when a session starts:

> You are running unattended: nobody can answer questions during this run. Decide for
> yourself, do the work, and end with a short report of what you did and what is left open.

That is 32 words. Measured once per engine as the difference in input tokens of a one-turn
run with and without it: 37 tokens on Codex, 57 on Claude Code. A resumed session gets no
text from Pneuma. `--extra-system` text follows the preamble: in the system prompt for
Claude Code, in front of the prompt for Codex, which has no flag for it.

The CLIs' own configuration (CLAUDE.md, AGENTS.md, hooks, MCP servers, plugins) applies
as it would in a terminal. Pneuma does not touch it.

## Library

The same thing from Rust. Each run is one CLI process and a few threads; start as many as
you need.

```rust
use pneuma::{Engine, Event, RunSpec};
use std::time::Duration;

let mut spec = RunSpec::new(Engine::Codex, "Fix the failing test.");
spec.cwd = Some("/work/repo".into());
spec.time_limit = Some(Duration::from_secs(3600));

let run = pneuma::start(spec)?;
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
| `Error` | `Invalid` (the spec cannot be run) or `Refused` (the host process ignores SIGCHLD). Nothing was started. |
| `PREAMBLE` | The text quoted above. |

## Limits

- Unix only.
- A Claude Code login by long-lived token (`claude setup-token`) is refused: only the
  `claude.ai` login counts as the subscription.
- A program using the library must not ignore SIGCHLD: Pneuma has to wait for the CLI to
  keep hold of its process group. The `pneuma` binary resets it for itself.
- Claude Code finds a session to resume only from the directory it was started in.
- If `pneuma` itself is killed with SIGKILL, the CLI it started keeps running.
- A background process the agent leaves holding the CLI's output open delays `done` by up
  to 2 seconds after a clean exit.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests run against the fake CLIs in `tests/fake` and call no model. Two ignored smoke tests
run a real prompt and a resume on each CLI, using your login:

```sh
cargo test --test library -- --ignored smoke
```
