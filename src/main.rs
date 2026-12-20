//! Headless runs and the commands agents use to coordinate on their bus.
mod client;
mod ledger;
#[cfg(target_os = "linux")]
mod reaper;
mod server;

use std::env;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{self, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use client::{Client, RUN_KEY_HEADER};
use ledger::Job;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tau::{Done, Engine, Event, RunSpec, Status, Tokens};

const MODELS: &str = "\
claude-code   claude-opus-5-5, claude-sonnet-5-5, claude-haiku-5-5    low medium high xhigh max
codex         gpt-6.3-astra, gpt-6.2-sol, gpt-6.1-terra              low medium high xhigh
agy           gemini-4-neon, gemini-4-hydrogen, gemini-4-carbon      low medium high xhigh";

const USAGE: &str = "\
usage: tau run --engine claude-code|codex|agy --model M --effort L [--cwd D]
                  [--resume SESSION] [--time-limit SECS] [--extra-system TEXT]
                  [--detach [--after ID,ID]] PROMPT
       tau models | peers | send ID|parent TEXT | inbox [--wait [SECS]]
       tau wait ID... [--timeout SECS] | cancel ID
       tau serve [--listen HOST:PORT] [--state FILE] [--cleanup tree]

PROMPT - reads stdin. Foreground runs stream JSON lines. --detach prints the id.";

const EXIT_USAGE: u8 = 2;
const EXIT_CANCELLED: u8 = 130;

fn main() -> ExitCode {
    let previous = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    assert_ne!(previous, libc::SIG_ERR, "SIGCHLD can always be reset");
    let mut args = env::args_os().skip(1);
    let command = args.next();
    #[cfg(target_os = "linux")]
    if command.as_deref() == Some(std::ffi::OsStr::new("__reap")) {
        return reaper::run(args).unwrap_or_else(|err| {
            eprintln!("tau: supervising CLI: {err}");
            ExitCode::from(125)
        });
    }
    #[cfg(target_os = "linux")]
    if command.as_deref() == Some(std::ffi::OsStr::new("__stop-hook")) {
        return reaper::stop_hook();
    }
    let args = command.into_iter().chain(args).map(|arg| arg.into_string()).collect();
    let Ok(args): Result<Vec<_>, _> = args else {
        return usage_error("arguments must be valid UTF-8");
    };
    let result = match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("tau {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Some("models") => {
            println!("{MODELS}");
            Ok(ExitCode::SUCCESS)
        }
        Some("run") if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Some("run") => run_command(&args[1..]),
        Some("serve") => serve(&args[1..]),
        Some("inbox" | "send" | "peers" | "wait" | "cancel") => client::command(&args),
        _ => return usage_error("expected a command"),
    };
    result.unwrap_or_else(|err| {
        eprintln!("tau: {err}");
        ExitCode::FAILURE
    })
}

#[cfg(target_os = "linux")]
fn tree_cleanup_available() -> io::Result<()> {
    reaper::check_available()
}

#[cfg(not(target_os = "linux"))]
fn tree_cleanup_available() -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "it needs a Linux child subreaper"))
}

fn serve(args: &[String]) -> Result<ExitCode, String> {
    let mut listen = "127.0.0.1:0";
    let mut state = None;
    let mut cleanup = false;
    for pair in args.chunks(2) {
        match pair {
            [flag, value] if flag == "--listen" => listen = value,
            [flag, value] if flag == "--state" => state = Some(std::path::Path::new(value)),
            [flag, value] if flag == "--cleanup" && value == "tree" => cleanup = true,
            _ => {
                return Ok(usage_error(
                    "expected --listen HOST:PORT, --state FILE or --cleanup tree (Linux)",
                ));
            }
        }
    }
    if cleanup {
        tree_cleanup_available().map_err(|err| format!("tree cleanup unavailable: {err}"))?;
    }
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP]).map_err(|e| e.to_string())?;
    let bus = server::start(listen, state, cleanup)?;
    debug_assert!(bus.url.starts_with("http://") && bus.url.contains("/#"));
    println!("{}", bus.url);
    signals.forever().next().expect("the signal iterator stays open");
    bus.shutdown()?;
    Ok(ExitCode::SUCCESS)
}

fn random_id() -> Result<String, String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("random id: {e}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

enum Stage {
    Preparing,
    Running(Client, String, Option<usize>),
    Over,
}

fn run_command(args: &[String]) -> Result<ExitCode, String> {
    let started = Instant::now();
    let signals = Signals::new([SIGINT, SIGTERM, SIGHUP]).map_err(|e| e.to_string())?;
    let opts = match parse_run(args) {
        Ok(opts) => opts,
        Err(err) => return Ok(usage_error(&err)),
    };
    let (detach, stdin_prompt) = (opts.detach, opts.stdin_prompt);
    let stage = Arc::new(Mutex::new(Stage::Preparing));
    let watched = stage.clone();
    let watcher = thread::Builder::new().spawn(move || stop_on_signal(signals, &watched, started));
    if let Err(err) = watcher {
        let reason = format!("start signal watcher: {err}");
        if detach.is_some() {
            return Err(reason);
        }
        return Ok(finish(&unstarted(Status::Failed, Some(reason), started)));
    }
    let job = match opts.job() {
        Ok(job) => job,
        Err(err) => return Ok(usage_error(&err)),
    };
    let mut current = stage.lock().unwrap();
    let address = match (env::var("TAU_BUS"), detach) {
        (Ok(url), _) => url,
        (Err(env::VarError::NotPresent), Some(index)) => {
            return detach_root(args, &job, index, stdin_prompt);
        }
        (Err(env::VarError::NotPresent), None) => match server::start("127.0.0.1:0", None, false) {
            Ok(server) => server.url,
            Err(err) => return Ok(finish(&unstarted(Status::Failed, Some(err), started))),
        },
        (Err(e), _) => return Err(e.to_string()),
    };
    let client = Client::new(&address)?;
    let response = client.request("run", Some(&job))?;
    drop(job.spec);
    if job.detach {
        println!("{}", job.id);
        return Ok(ExitCode::SUCCESS);
    }
    let key = response
        .headers()
        .get(RUN_KEY_HEADER)
        .map(|value| {
            value.to_str().ok().and_then(|value| value.parse().ok()).ok_or("invalid bus run key")
        })
        .transpose()?;
    *current = Stage::Running(client.clone(), job.id.clone(), key);
    drop(current);
    let result = report(response.into_body(), &client, &job.id, key);
    *stage.lock().unwrap() = Stage::Over;
    result
}

fn detach_root(
    args: &[String],
    job: &Job,
    detach: usize,
    stdin_prompt: bool,
) -> Result<ExitCode, String> {
    assert!(job.detach);
    assert_eq!(args.get(detach).map(String::as_str), Some("--detach"));
    if !job.after.is_empty() {
        return Err("--after needs a bus with existing dependencies".into());
    }
    let log = env::current_dir()
        .map_err(|e| e.to_string())?
        .join(env::temp_dir())
        .join(format!("tau-{}.log", random_id()?));
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log)
        .map_err(|e| format!("open detached log {}: {e}", log.display()))?;
    let mut command = Command::new(env::current_exe().map_err(|e| e.to_string())?);
    command
        .arg("run")
        .args(&args[..detach])
        .args(&args[detach + 1..])
        .env("TAU_NAME", &job.id)
        .stdin(if stdin_prompt { Stdio::piped() } else { Stdio::null() })
        .stdout(output.try_clone().map_err(|e| e.to_string())?)
        .stderr(output);
    // setsid is async-signal-safe and runs before the new binary starts.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    eprintln!("tau: detached log {}", log.display());
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(job.spec.prompt.as_bytes()).map_err(|e| e.to_string())?;
    }
    println!("{}", job.id);
    Ok(ExitCode::SUCCESS)
}

fn stop_on_signal(mut signals: Signals, stage: &Mutex<Stage>, started: Instant) {
    for _ in signals.forever() {
        match &*stage.lock().unwrap() {
            Stage::Running(client, id, run) => {
                if let Err(e) = client.cancel(id, *run) {
                    eprintln!("tau: {e}");
                }
            }
            Stage::Over => {}
            Stage::Preparing => {
                finish(&unstarted(Status::Cancelled, None, started));
                process::exit(i32::from(EXIT_CANCELLED));
            }
        }
    }
}

fn report(
    body: ureq::Body,
    client: &Client,
    id: &str,
    run: Option<usize>,
) -> Result<ExitCode, String> {
    let mut stdout = io::stdout().lock();
    let mut reader_gone = false;
    for line in BufReader::new(body.into_reader()).lines() {
        let line = line.map_err(|e| format!("run stream: {e}"))?;
        let event: Event = serde_json::from_str(&line).map_err(|e| format!("run event: {e}"))?;
        if !reader_gone && writeln!(stdout, "{line}").is_err() {
            reader_gone = true;
            client.cancel(id, run)?;
        }
        if let Event::Done(done) = event {
            return Ok(if reader_gone { ExitCode::FAILURE } else { exit_code(done.status) });
        }
    }
    Err("run ended without a result".into())
}

#[derive(Debug)]
struct Options {
    spec: RunSpec,
    detach: Option<usize>,
    stdin_prompt: bool,
    after: Vec<String>,
}

fn number(key: &str) -> Result<Option<u64>, String> {
    env::var(key).ok().map(|s| s.parse().map_err(|_| format!("invalid {key}: {s}"))).transpose()
}

impl Options {
    fn job(mut self) -> Result<Job, String> {
        if self.stdin_prompt {
            self.spec.prompt = read_stdin()?;
        }
        let parent = env::var("TAU_RUN").ok();
        let depth = if parent.is_some() {
            number("TAU_DEPTH")?.unwrap_or(0).checked_add(1).ok_or("depth overflow")?
        } else {
            0
        };
        let id = match env::var("TAU_NAME") {
            Ok(name) => name,
            Err(_) => random_id()?,
        };
        let cwd = self.spec.cwd.take().unwrap_or_default();
        self.spec.cwd = Some(env::current_dir().map_err(|e| e.to_string())?.join(cwd));
        let job = Job {
            id,
            parent,
            depth,
            max_depth: number("TAU_MAX_DEPTH")?,
            after: self.after,
            detach: self.detach.is_some(),
            spec: self.spec,
        };
        job.validate()?;
        Ok(job)
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("tau: {message}\n\n{USAGE}\n{MODELS}");
    ExitCode::from(EXIT_USAGE)
}

/// Reads the arguments after `run`. Flags take their value as `--flag V` or `--flag=V`.
fn parse_run(args: &[String]) -> Result<Options, String> {
    let mut detach = None;
    let mut after = vec![];
    let mut engine = None;
    let mut prompt = None;
    let mut spec = RunSpec::new(Engine::ClaudeCode, "");
    let mut flags_ended = false;
    let mut rest = args.iter().enumerate();
    while let Some((index, arg)) = rest.next() {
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
        if arg == "--detach" {
            if detach.replace(index).is_some() {
                return Err("duplicate --detach".into());
            }
            continue;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, value.to_string()),
            None => {
                let (_, value) = rest.next().ok_or_else(|| format!("{arg} needs a value"))?;
                (arg.as_str(), value.clone())
            }
        };
        match flag {
            "--engine" => {
                let unknown = || format!("unknown engine {value:?}: use claude-code, codex or agy");
                engine = Some(Engine::parse(&value).ok_or_else(unknown)?);
            }
            "--after" => after.extend(value.split(',').map(String::from)),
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
    spec.model.as_ref().ok_or("--model is required")?;
    spec.effort.as_ref().ok_or("--effort is required")?;
    let prompt = prompt.ok_or("PROMPT is required")?;
    let stdin_prompt = prompt == "-";
    spec.prompt = prompt;
    Ok(Options { spec, detach, stdin_prompt, after })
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

/// The result of a command that ended without a CLI run of its own to report.
fn unstarted(status: Status, error: Option<String>, started: Instant) -> Done {
    assert_ne!(status, Status::Ok, "a run that never started cannot have succeeded");
    Done {
        status,
        final_text: String::new(),
        tokens: Tokens::default(),
        cost_usd: None,
        seconds: started.elapsed().as_secs_f64(),
        session: None,
        error,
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
        Status::Failed | Status::Blocked => 1,
        Status::TimedOut => 124,
        Status::Cancelled => EXIT_CANCELLED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunSpec, String> {
        parse_run(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).map(|o| o.spec)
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
        let spec =
            parse(&["--engine", "claude-code", "--model=m", "--effort=high", "--", "--not-a-flag"])
                .unwrap();
        assert_eq!(spec.engine, Engine::ClaudeCode);
        assert_eq!(spec.prompt, "--not-a-flag");
    }

    #[test]
    fn rejects_bad_command_lines_with_a_reason() {
        assert_eq!(parse(&["hi"]).unwrap_err(), "--engine is required");
        assert_eq!(parse(&["--engine", "codex", "hi"]).unwrap_err(), "--model is required");
        assert_eq!(
            parse(&["--engine", "codex", "--model=m", "hi"]).unwrap_err(),
            "--effort is required"
        );
        assert_eq!(
            parse(&["--engine", "codex", "--model=m", "--effort=low"]).unwrap_err(),
            "PROMPT is required"
        );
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
