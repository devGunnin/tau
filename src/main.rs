//! `pneuma run`: one run of one CLI, reported as JSON lines on stdout.

use std::env;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use pneuma::{Done, Engine, Error, Event, RunSpec, Status, Tokens};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

const USAGE: &str = "\
usage: pneuma run --engine claude-code|codex [--model M] [--effort X] [--cwd D]
                  [--resume SESSION] [--time-limit SECS] [--extra-system TEXT] PROMPT

Runs the Claude Code or Codex CLI headless and prints JSON lines: session, text,
tool and usage events, then one done line. PROMPT `-` reads the prompt from stdin.
SIGINT or SIGTERM stops the whole process tree and still prints done (cancelled).
Exit code: 0 ok, 1 failed, 2 usage error, 124 timed out, 130 cancelled.";

const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => {}
        Some("--version" | "-V") => {
            println!("pneuma {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => return usage_error("expected `pneuma run`"),
    }
    if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match parse_run(&args[1..]) {
        Ok(spec) => execute(spec),
        Err(message) => usage_error(&message),
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("pneuma: {message}\n\n{USAGE}");
    ExitCode::from(EXIT_USAGE)
}

/// Reads the arguments after `run`. Flags take their value as `--flag V` or `--flag=V`.
fn parse_run(args: &[String]) -> Result<RunSpec, String> {
    let mut engine = None;
    let mut prompt = None;
    let mut spec = RunSpec::new(Engine::ClaudeCode, "");
    let mut flags_ended = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if flags_ended || !arg.starts_with("--") {
            if prompt.replace(arg.clone()).is_some() {
                return Err("more than one PROMPT; quote it as a single argument".into());
            }
            continue;
        }
        if arg == "--" {
            flags_ended = true;
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let missing = || format!("{flag} needs a value");
        let value = inline.or_else(|| rest.next().cloned()).ok_or_else(missing)?;
        match flag {
            "--engine" => {
                let unknown = || format!("unknown engine {value:?}: use claude-code or codex");
                engine = Some(Engine::parse(&value).ok_or_else(unknown)?);
            }
            "--model" => spec.model = Some(value),
            "--effort" => spec.effort = Some(value),
            "--cwd" => spec.cwd = Some(PathBuf::from(value)),
            "--resume" => spec.resume = Some(value),
            "--extra-system" => spec.extra_system = Some(value),
            "--time-limit" => spec.time_limit = Some(parse_seconds(&value)?),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    spec.engine = engine.ok_or("--engine is required")?;
    spec.prompt = match prompt.ok_or("PROMPT is required")? {
        dash if dash == "-" => read_stdin()?,
        text => text,
    };
    Ok(spec)
}

fn parse_seconds(value: &str) -> Result<Duration, String> {
    let bad = || format!("--time-limit {value:?} is not a positive number of seconds");
    let seconds: f64 = value.parse().map_err(|_| bad())?;
    Duration::try_from_secs_f64(seconds).ok().filter(|limit| !limit.is_zero()).ok_or_else(bad)
}

fn read_stdin() -> Result<String, String> {
    let mut prompt = String::new();
    io::stdin()
        .read_to_string(&mut prompt)
        .map_err(|err| format!("could not read the prompt from stdin: {err}"))?;
    Ok(prompt)
}

/// Runs the spec, printing each event as a JSON line; the last line is always `done`.
fn execute(spec: RunSpec) -> ExitCode {
    let started = Instant::now();
    // Registered before the CLI starts so no stop signal can slip past unhandled.
    let mut signals = match Signals::new([SIGINT, SIGTERM, SIGHUP]) {
        Ok(signals) => signals,
        Err(err) => return usage_error(&format!("could not install signal handlers: {err}")),
    };
    let run = match pneuma::start(spec) {
        Ok(run) => run,
        Err(Error::Invalid(message)) => return usage_error(&message),
        Err(err) => return finish(&failed(err.to_string(), started)),
    };
    let canceller = run.canceller();
    let on_signal = canceller.clone();
    thread::spawn(move || signals.forever().for_each(|_| on_signal.cancel()));

    let mut stdout = io::stdout().lock();
    let mut reader_gone = false;
    let mut status = None;
    for event in run {
        if let Event::Done(done) = &event {
            status = Some(done.status);
        }
        let line = serde_json::to_string(&event).expect("events serialise to JSON");
        if !reader_gone && writeln!(stdout, "{line}").is_err() {
            // Nobody is reading any more: stop the agent rather than let it run unseen.
            reader_gone = true;
            canceller.cancel();
        }
    }
    drop(stdout);
    match status {
        Some(_) if reader_gone => ExitCode::FAILURE,
        Some(status) => exit_code(status),
        None => finish(&failed("pneuma: the run ended without a result".into(), started)),
    }
}

fn failed(error: String, started: Instant) -> Done {
    Done {
        status: Status::Failed,
        final_text: String::new(),
        tokens: Tokens::default(),
        cost_usd: None,
        seconds: started.elapsed().as_secs_f64(),
        session: None,
        error: Some(error),
        warning: None,
    }
}

/// Prints a `done` line for a run that never produced its own.
fn finish(done: &Done) -> ExitCode {
    let line = serde_json::to_string(&Event::Done(done.clone())).expect("events serialise");
    // A closed stdout leaves nobody to tell; the exit code still reports the failure.
    let _ = writeln!(io::stdout(), "{line}");
    exit_code(done.status)
}

fn exit_code(status: Status) -> ExitCode {
    ExitCode::from(match status {
        Status::Ok => 0,
        Status::Failed => 1,
        Status::TimedOut => 124,
        Status::Cancelled => 130,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunSpec, String> {
        parse_run(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_every_flag_in_both_forms() {
        let spec = parse(&[
            "--engine",
            "codex",
            "--model=gpt-x",
            "--effort",
            "high",
            "--cwd",
            "/tmp",
            "--resume=abc",
            "--time-limit",
            "1.5",
            "--extra-system",
            "Be terse.",
            "do it",
        ])
        .unwrap();
        assert_eq!(spec.engine, Engine::Codex);
        assert_eq!(spec.prompt, "do it");
        assert_eq!(spec.model.as_deref(), Some("gpt-x"));
        assert_eq!(spec.effort.as_deref(), Some("high"));
        assert_eq!(spec.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(spec.resume.as_deref(), Some("abc"));
        assert_eq!(spec.time_limit, Some(Duration::from_millis(1500)));
        assert_eq!(spec.extra_system.as_deref(), Some("Be terse."));
    }

    #[test]
    fn a_prompt_after_two_dashes_may_look_like_a_flag() {
        let spec = parse(&["--engine", "claude-code", "--", "--not-a-flag"]).unwrap();
        assert_eq!(spec.engine, Engine::ClaudeCode);
        assert_eq!(spec.prompt, "--not-a-flag");
    }

    #[test]
    fn rejects_bad_command_lines_with_a_reason() {
        assert_eq!(parse(&["hi"]).unwrap_err(), "--engine is required");
        assert_eq!(parse(&["--engine", "codex"]).unwrap_err(), "PROMPT is required");
        assert_eq!(parse(&["--engine", "codex", "--model"]).unwrap_err(), "--model needs a value");
        assert_eq!(
            parse(&["--engine", "codex", "--nope", "x"]).unwrap_err(),
            "unknown flag --nope"
        );
        assert!(parse(&["--engine", "gpt", "hi"]).unwrap_err().starts_with("unknown engine"));
        assert!(parse(&["--engine", "codex", "a", "b"]).unwrap_err().starts_with("more than one"));
        for limit in ["0", "-1", "soon", "inf"] {
            let err = parse(&["--engine", "codex", "--time-limit", limit, "hi"]).unwrap_err();
            assert!(err.contains("not a positive number"), "{limit}: {err}");
        }
    }
}
