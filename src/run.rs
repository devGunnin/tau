//! One run: the CLI process, the threads that watch it, and the event stream.

use std::env;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::panic;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agy::{self, Agy};
use crate::claude::{self, Claude};
use crate::codex;
use crate::event::{Done, Event, Status, Tokens};
use crate::login::{self, Denied};
use crate::process::{self, Launch, Program};
use crate::spec::{Engine, Error, RunSpec};

/// How long a stopped CLI gets to exit on SIGTERM before the group is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for the output pipes to close once the CLI has exited.
const DRAIN: Duration = Duration::from_secs(2);
/// How long a CLI may outlive its turn's result before Tau stops it and what it left running.
const RESULT_GRACE: Duration = Duration::from_secs(2);
/// How much stderr and unparsed stdout is kept to explain a failure.
const DIAGNOSTICS_BYTES: usize = 4096;

pub(crate) type Verdict = Result<(), String>;

/// One CLI process can complete multiple turns before it exits.
#[derive(Default)]
pub(crate) struct TurnResults {
    reports: Vec<String>,
    pub verdict: Option<Verdict>,
}

impl TurnResults {
    pub fn report(&mut self, report: String) {
        if !report.trim().is_empty() {
            self.reports.push(report);
        }
    }

    pub fn success(&mut self, report: String) {
        self.report(report);
        self.verdict = Some(Ok(()));
    }

    fn final_text(&self, fallback: &str) -> String {
        if self.reports.is_empty() { fallback.into() } else { self.reports.join("\n\n") }
    }
}

/// Turns one engine's JSON output lines into Tau events.
pub(crate) trait Parser: Send {
    fn feed(&mut self, line: &Value) -> Vec<Event>;
    fn turns(&self) -> &TurnResults;
    fn verdict(&self) -> Option<&Verdict> {
        self.turns().verdict.as_ref()
    }
    /// Usage the engine did not print because the run was cut short, where it is on record.
    fn late_usage(&self, _session: Option<&str>) -> Result<Option<Tokens>, String> {
        Ok(None)
    }
}

/// Why Tau ended the CLI instead of waiting for it to exit by itself.
#[derive(Clone, Copy)]
enum Ending {
    /// The turn's result was in, but the CLI kept running, e.g. waiting on a background shell.
    Finished,
    Stopped(Status),
}

enum Msg {
    Stdout(String),
    Diagnostic(String),
    StreamClosed,
    Exited,
    /// The exit could not be watched, so the process group may no longer be ours.
    WatchFailed(String),
    Cancel,
}

/// A started run. Iterate it for events; the last one is always [`Event::Done`].
pub struct Run {
    events: Receiver<Event>,
    control: Sender<Msg>,
    driver: JoinHandle<()>,
    done: Option<Done>,
}

/// Stops a run from any thread.
#[derive(Clone)]
pub struct Canceller(Sender<Msg>);

impl Canceller {
    /// Stops the run's whole process tree; the run then ends `cancelled`.
    pub fn cancel(&self) {
        // A send only fails once the run has ended, when there is nothing left to cancel.
        let _ = self.0.send(Msg::Cancel);
    }
}

impl Run {
    pub fn canceller(&self) -> Canceller {
        Canceller(self.control.clone())
    }

    pub fn cancel(&self) {
        self.canceller().cancel();
    }

    /// Blocks until the run ends and returns its result, also after the events were read.
    pub fn wait(mut self) -> Done {
        while self.next().is_some() {}
        if let Some(done) = self.done.take() {
            return done;
        }
        // Every run ends with Done unless its driver thread panicked: surface that panic.
        match self.driver.join() {
            Err(panic) => panic::resume_unwind(panic),
            Ok(()) => unreachable!("the run ended without a Done event"),
        }
    }
}

impl Iterator for Run {
    type Item = Event;

    fn next(&mut self) -> Option<Event> {
        let event = self.events.recv().ok()?;
        if let Event::Done(done) = &event {
            self.done = Some(done.clone());
        }
        Some(event)
    }
}

/// Returns at once; the run checks the CLI's login, then starts it. A CLI that is refused
/// or cannot be started ends the run `failed`. Dropping the `Run` does not stop the CLI.
pub fn start(spec: RunSpec) -> Result<Run, Error> {
    start_with(spec, None)
}

/// Starts a supervised Linux run using the given absolute path to the Tau executable.
#[doc(hidden)]
pub fn start_reaping(spec: RunSpec, supervisor: &Path) -> Result<Run, Error> {
    if !cfg!(target_os = "linux") {
        return Err(Error::Refused("tree cleanup requires a Linux child subreaper".into()));
    }
    if !supervisor.is_absolute() {
        return Err(Error::Invalid("the supervisor path must be absolute".into()));
    }
    start_with(spec, Some(supervisor.to_owned()))
}

fn start_with(mut spec: RunSpec, supervisor: Option<PathBuf>) -> Result<Run, Error> {
    spec.validate()?;
    if let Some(cwd) = spec.cwd.as_mut().filter(|cwd| cwd.is_relative()) {
        let base = env::current_dir().map_err(|err| {
            Error::Invalid(format!("could not resolve cwd {}: {err}", cwd.display()))
        })?;
        *cwd = base.join(cwd.as_path());
        assert!(cwd.is_absolute(), "resolved working directory must be absolute");
    }
    if process::children_are_auto_reaped() {
        let reason = "this process ignores SIGCHLD, so a CLI's process group could not be held";
        return Err(Error::Refused(reason.into()));
    }
    let (control, inbox) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    let watchers = control.clone();
    let path = spec.program.take().unwrap_or_else(|| spec.engine.program().into());
    let program = Program { path, supervisor, deferred_reap: Default::default() };
    let driver = thread::Builder::new()
        .spawn(move || {
            launch(spec, &program, watchers, inbox, event_tx);
            program.reap_deferred();
        })
        .map_err(|err| Error::Refused(format!("could not start run driver: {err}")))?;
    Ok(Run { events, control, driver, done: None })
}

/// One whole run on its own thread. Whatever happens, the last event is `Done`.
fn launch(
    mut spec: RunSpec,
    program: &Program,
    control: Sender<Msg>,
    inbox: Receiver<Msg>,
    events: Sender<Event>,
) {
    let started = Instant::now();
    let not_started = |err: io::Error| format!("could not start {}: {err}", program.path.display());
    let deadline = spec.time_limit.and_then(|limit| started.checked_add(limit));
    let stopped = || {
        // Nothing but a cancel can be in the inbox before the CLI and its watchers exist.
        if matches!(inbox.try_recv(), Ok(Msg::Cancel)) {
            return Some(Status::Cancelled);
        }
        deadline.filter(|&at| Instant::now() >= at).map(|_| Status::TimedOut)
    };
    let checked = login::require_subscription(spec.engine, program, spec.cwd.as_deref(), &stopped);
    let (status, error) = match checked {
        Ok(()) => match start_cli(&mut spec, program, &control) {
            Ok(cli) => return Driver::drive(cli, spec, started, inbox, events),
            Err(err) => (Status::Failed, Some(not_started(err))),
        },
        Err(Denied::Refused(reason)) => (Status::Failed, Some(format!("refused to run: {reason}"))),
        Err(Denied::NotStarted(err)) => (Status::Failed, Some(not_started(err))),
        Err(Denied::Stopped(status, detail)) => {
            (status, stopped_error(status, spec.time_limit, detail))
        }
    };
    let done = Done {
        status,
        final_text: String::new(),
        tokens: Tokens::default(),
        cost_usd: None,
        seconds: started.elapsed().as_secs_f64(),
        session: None,
        error,
        warning: None,
    };
    // A caller that dropped the Run has detached and wants no result.
    let _ = events.send(Event::Done(done));
}

fn stopped_error(
    status: Status,
    limit: Option<Duration>,
    detail: Option<String>,
) -> Option<String> {
    assert!(matches!(status, Status::Cancelled | Status::TimedOut));
    if status == Status::Cancelled {
        return detail;
    }
    let limit = limit.expect("only a time limit times a run out");
    let reason = format!("time limit of {}s reached", limit.as_secs_f64());
    Some(match detail {
        Some(error) => format!("{reason}; {error}"),
        None => reason,
    })
}

/// A started CLI with its output parser and the threads that watch it.
struct Cli<'a> {
    launch: Launch<'a>,
    parser: Box<dyn Parser>,
    baseline_warning: Option<String>,
    run_over: PipeWriter,
}

fn start_cli<'a>(
    spec: &mut RunSpec,
    program: &'a Program,
    control: &Sender<Msg>,
) -> io::Result<Cli<'a>> {
    // Only a supervisor stops what the CLI leaves behind, so only then does the hook ask.
    let stop_hook = program.supervisor.is_some();
    let (args, stdin_text, parser, warning): (_, _, Box<dyn Parser>, _) = match spec.engine {
        Engine::ClaudeCode => (
            claude::args_with(spec, stop_hook),
            std::mem::take(&mut spec.prompt),
            Box::new(Claude::default()),
            None,
        ),
        Engine::Codex => {
            let (parser, warning) = codex::parser(spec);
            (codex::args_with(spec, stop_hook), codex::stdin_text(spec), Box::new(parser), warning)
        }
        Engine::Agy => (agy::args(spec), agy::stdin_text(spec), Box::new(Agy::default()), None),
    };
    let mut launch =
        process::spawn(program, &args, spec.cwd.as_deref(), spec.lineage.as_ref(), Stdio::piped())?;
    match watch(&mut launch.child, stdin_text, control) {
        Ok(run_over) => Ok(Cli { launch, parser, baseline_warning: warning, run_over }),
        Err(err) => {
            // The exit watcher starts last, so we still own the unreaped process group.
            if let Err(cleanup) = launch.force_stop_unreaped(process::SUPERVISOR_GRACE) {
                return Err(io::Error::other(format!("{err}; could not clean up CLI: {cleanup}")));
            }
            Err(err)
        }
    }
}

/// Runs to the end and returns the result, for callers that need no live events.
pub fn run(spec: RunSpec) -> Result<Done, Error> {
    Ok(start(spec)?.wait())
}

/// Spawns the threads that feed the prompt in and report output and exit to the driver.
/// Returns the pipe whose closing releases the other pipe workers.
fn watch(child: &mut Child, stdin_text: String, control: &Sender<Msg>) -> io::Result<PipeWriter> {
    let (run_over, hold) = io::pipe()?;
    let stdin_run_over = run_over.try_clone()?;
    let stderr_run_over = run_over.try_clone()?;
    let stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    process::set_nonblocking(stdin.as_raw_fd())?;
    let pid = child.id();

    let tx = control.clone();
    thread::Builder::new().spawn(move || {
        if let Err(err) = feed_prompt(stdin, stdin_text.as_bytes(), &stdin_run_over) {
            report(&tx, Msg::Diagnostic(format!("tau: could not send the prompt: {err}")));
        }
    })?;
    let tx = control.clone();
    thread::Builder::new().spawn(move || pump(stdout, &run_over, &tx, Msg::Stdout))?;
    let tx = control.clone();
    thread::Builder::new().spawn(move || pump(stderr, &stderr_run_over, &tx, Msg::Diagnostic))?;
    let tx = control.clone();
    thread::Builder::new().spawn(move || match process::wait_for_exit(pid) {
        Ok(()) => report(&tx, Msg::Exited),
        Err(err) => report(&tx, Msg::WatchFailed(format!("tau: lost the process: {err}"))),
    })?;
    Ok(hold)
}

fn feed_prompt(mut stdin: ChildStdin, mut prompt: &[u8], run_over: &PipeReader) -> io::Result<()> {
    while !prompt.is_empty() {
        if !process::wait_ready(stdin.as_raw_fd(), run_over.as_raw_fd(), libc::POLLOUT)? {
            break;
        }
        match stdin.write(prompt) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                assert!(written <= prompt.len(), "cannot write more bytes than requested");
                prompt = &prompt[written..];
            }
            Err(err)
                if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn report(tx: &Sender<Msg>, msg: Msg) {
    // The driver stops listening once the run has ended; late output is dropped by design.
    let _ = tx.send(msg);
}

/// Forwards a stream line by line until it closes or the run is over, whichever is first:
/// a process the agent left running may keep the stream open long after the run.
fn pump(
    mut stream: impl Read + AsRawFd,
    run_over: &PipeReader,
    tx: &Sender<Msg>,
    wrap: fn(String) -> Msg,
) {
    let line_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_string();
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match process::wait_ready(stream.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN) {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => break report(tx, Msg::Diagnostic(format!("tau: poll failed: {err}"))),
        }
        let read = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break report(tx, Msg::Diagnostic(format!("tau: read failed: {err}"))),
        };
        for part in chunk[..read].split_inclusive(|&byte| byte == b'\n') {
            pending.extend_from_slice(part);
            if part.ends_with(b"\n") {
                report(tx, wrap(line_of(&pending)));
                pending.clear();
            }
        }
    }
    if !pending.is_empty() {
        report(tx, wrap(line_of(&pending)));
    }
    report(tx, Msg::StreamClosed);
}

fn receive_until(inbox: &Receiver<Msg>, until: Instant) -> Result<Msg, RecvTimeoutError> {
    let remaining = until.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(RecvTimeoutError::Timeout);
    }
    inbox.recv_timeout(remaining)
}

struct Driver {
    /// Set when the group id can no longer be trusted to be the CLI's: never signal then.
    group_lost: bool,
    parser: Box<dyn Parser>,
    inbox: Receiver<Msg>,
    events: Sender<Event>,
    engine: Engine,
    started: Instant,
    time_limit: Option<Duration>,
    open_streams: u8,
    session: Option<String>,
    last_text: String,
    tokens: Tokens,
    cost_usd: Option<f64>,
    diagnostics: String,
    baseline_warning: Option<String>,
    cleanup_warning: Option<String>,
    /// Closes when the driver ends, which releases the pipe workers.
    run_over: PipeWriter,
}

impl Driver {
    fn drive(
        cli: Cli,
        spec: RunSpec,
        started: Instant,
        inbox: Receiver<Msg>,
        events: Sender<Event>,
    ) {
        let driver = Driver {
            group_lost: false,
            parser: cli.parser,
            inbox,
            events,
            engine: spec.engine,
            started,
            time_limit: spec.time_limit,
            open_streams: 2,
            session: None,
            last_text: String::new(),
            tokens: Tokens::default(),
            cost_usd: None,
            diagnostics: String::new(),
            baseline_warning: cli.baseline_warning,
            cleanup_warning: None,
            run_over: cli.run_over,
        };
        driver.run(cli.launch);
    }

    fn run(mut self, launch: Launch<'_>) {
        let (ending, exit) = self.pump_until_exit(launch);
        self.drain_output();
        let late = self.parser.late_usage(self.session.as_deref());
        if let Ok(Some(tokens)) = &late {
            self.publish(Event::Usage { tokens: *tokens, cost_usd: None });
        }
        let mut done = self.finish(ending, exit);
        if let Err(problem) = late {
            // Aeon recognizes cumulative Codex counts by the suffix of the baseline warning.
            done.warning = Some(match done.warning {
                Some(baseline) if done.tokens != Tokens::default() => {
                    format!("{problem}. {baseline}")
                }
                _ => problem,
            });
        }
        if let Some(cleanup) = self.cleanup_warning.take() {
            // Prepended, as the baseline warning's suffix must stay last.
            done.warning = Some(match done.warning {
                Some(other) => format!("{cleanup}. {other}"),
                None => cleanup,
            });
        }
        drop(self.run_over);
        let _ = self.events.send(Event::Done(done));
    }

    /// Handles output until the CLI exits. Returns why Tau ended it, if it did.
    fn pump_until_exit(&mut self, launch: Launch<'_>) -> (Option<Ending>, io::Result<ExitStatus>) {
        let (mut forced, mut ending) = (false, None);
        // A limit too far off to represent is no limit at all.
        let limit = self.time_limit.and_then(|limit| self.started.checked_add(limit));
        // `settle` ends a CLI that outlives its result; `wake` escalates a stop under way.
        let (mut settle, mut wake) = (None, None);
        loop {
            let next = if ending.is_none() { limit.into_iter().chain(settle).min() } else { wake };
            // The clock is checked before the queue: steady output must not put off a limit.
            let msg = match next {
                Some(at) => receive_until(&self.inbox, at),
                None => self.inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(Msg::Exited) => break,
                Ok(Msg::WatchFailed(problem)) if launch.supervised() => {
                    // force_stop checks ownership with try_wait before signalling the supervisor.
                    let error = match launch.force_stop(process::SUPERVISOR_GRACE) {
                        Ok(_) => problem,
                        Err(err) => format!("{problem}; could not stop supervisor: {err}"),
                    };
                    return (ending, Err(io::Error::other(error)));
                }
                Ok(Msg::WatchFailed(problem)) => {
                    self.group_lost = true;
                    self.note(&problem);
                    break;
                }
                Ok(Msg::Cancel) if ending.is_none() => {
                    ending = Some(Ending::Stopped(Status::Cancelled));
                    wake = Some(self.terminate(&launch));
                }
                Err(RecvTimeoutError::Timeout) if ending.is_none() => {
                    // The selected deadline decides, not a late wake: the limit wins a tie.
                    let settled = next != limit;
                    assert!(next.is_some(), "only a deadline can time out");
                    let timed_out = Ending::Stopped(Status::TimedOut);
                    ending = Some(if settled { Ending::Finished } else { timed_out });
                    wake = Some(self.terminate(&launch));
                }
                Err(RecvTimeoutError::Timeout) if forced => {
                    return (ending, launch.kill_unresponsive());
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.signal(&launch, libc::SIGKILL);
                    forced = true;
                    wake = launch.supervised().then(|| Instant::now() + process::SUPERVISOR_GRACE);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    unreachable!("the exit watcher reports before it hangs up")
                }
                Ok(other) => {
                    self.absorb(other);
                    settle = self.settle_after_result(settle);
                }
            }
        }
        let exit = self.reap(launch, ending.is_some());
        (ending, exit)
    }

    /// When to end a CLI that keeps running after its turn's result, starting at the result.
    fn settle_after_result(&self, settle: Option<Instant>) -> Option<Instant> {
        // A Codex turn that starts after a result clears the verdict again.
        self.parser.turns().verdict.as_ref()?;
        let settle = settle.unwrap_or_else(|| Instant::now() + RESULT_GRACE);
        assert!(settle <= Instant::now() + RESULT_GRACE, "a later line cannot defer the end");
        Some(settle)
    }

    /// Collects the exit, first killing what an ended CLI left in its group.
    fn reap(&mut self, launch: Launch<'_>, ended: bool) -> io::Result<ExitStatus> {
        if ended && !launch.supervised() {
            self.signal(&launch, libc::SIGKILL);
        }
        launch.wait_with_cleanup_warning().map(|(exit, warning)| {
            self.cleanup_warning = warning;
            exit
        })
    }

    /// Asks the process tree to stop and returns when to kill it if it has not.
    fn terminate(&mut self, launch: &Launch<'_>) -> Instant {
        self.signal(launch, libc::SIGTERM);
        Instant::now() + STOP_GRACE
    }

    fn signal(&mut self, launch: &Launch<'_>, signal: libc::c_int) {
        if self.group_lost {
            return self.note("tau: the process group was not signalled: it may not be ours");
        }
        if let Err(err) = launch.signal(signal) {
            self.note(&format!("tau: could not signal the process group: {err}"));
        }
    }

    /// Takes what is still in the pipes. A process the agent left running may hold them
    /// open for good, so this gives up after `DRAIN` instead of waiting for it.
    fn drain_output(&mut self) {
        let until = Instant::now() + DRAIN;
        while self.open_streams > 0 {
            match receive_until(&self.inbox, until) {
                Ok(msg) => self.absorb(msg),
                Err(_) => break,
            }
        }
    }

    fn absorb(&mut self, msg: Msg) {
        match msg {
            Msg::Stdout(line) => self.stdout_line(&line),
            Msg::Diagnostic(line) => self.note(&line),
            Msg::StreamClosed => {
                assert!(self.open_streams > 0, "more streams closed than were opened");
                self.open_streams -= 1;
            }
            // A repeated cancel, or one that lost the race with the exit: nothing to do.
            Msg::Cancel | Msg::Exited | Msg::WatchFailed(_) => {}
        }
    }

    fn stdout_line(&mut self, line: &str) {
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) if value.is_object() => value,
            _ => return self.note(line),
        };
        for event in self.parser.feed(&value) {
            self.publish(event);
        }
    }

    /// Records what the result will need from an event, then hands it to the caller.
    fn publish(&mut self, event: Event) {
        match &event {
            Event::Session { id } => self.session = Some(id.clone()),
            Event::Text { text } => self.last_text.clone_from(text),
            Event::Usage { tokens, cost_usd } => {
                self.tokens = *tokens;
                self.cost_usd = *cost_usd;
                // Only done carries the R7 warning. If it is lost, Aeon treats the last
                // usage as per-run, so never stream session-wide counters on their own.
                if self.baseline_warning.is_some() {
                    debug_assert_eq!(self.engine, Engine::Codex);
                    debug_assert!(cost_usd.is_none());
                    return;
                }
            }
            Event::Tool { .. } | Event::Done(_) => {}
        }
        self.emit(event);
    }

    /// Keeps the tail of what the CLI said outside its JSON stream.
    fn note(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.diagnostics.push_str(line);
        self.diagnostics.push('\n');
        let excess = self.diagnostics.len().saturating_sub(DIAGNOSTICS_BYTES);
        let cut = (excess..=self.diagnostics.len())
            .find(|&at| self.diagnostics.is_char_boundary(at))
            .expect("a string's length is a char boundary");
        self.diagnostics.drain(..cut);
        assert!(self.diagnostics.len() <= DIAGNOSTICS_BYTES, "the diagnostics tail is bounded");
    }

    fn emit(&self, event: Event) {
        // A caller that dropped the Run has detached: the CLI still runs to its end.
        let _ = self.events.send(event);
    }

    fn finish(&self, ending: Option<Ending>, exit: io::Result<ExitStatus>) -> Done {
        let verdict = self.parser.verdict();
        let (status, error) = match (ending, &exit, verdict) {
            (Some(Ending::Stopped(status)), ..) => {
                let detail = exit.as_ref().err().map(ToString::to_string);
                (status, stopped_error(status, self.time_limit, detail))
            }
            (None, Ok(exit), Some(Ok(_))) if exit.success() => (Status::Ok, None),
            // Tau ended the CLI after its result, so the exit status says nothing about the turn.
            (Some(Ending::Finished), Ok(_), Some(Ok(_))) => (Status::Ok, None),
            _ => (Status::Failed, Some(self.failure(&exit, verdict))),
        };
        let final_text = self.parser.turns().final_text(&self.last_text);
        Done {
            status,
            final_text,
            tokens: self.tokens,
            cost_usd: self.cost_usd,
            seconds: self.started.elapsed().as_secs_f64(),
            session: self.session.clone(),
            error,
            warning: self.baseline_warning.clone(),
        }
    }

    fn failure(&self, exit: &io::Result<ExitStatus>, verdict: Option<&Verdict>) -> String {
        let exit = match exit {
            Ok(exit) => exit,
            Err(err) => {
                return match verdict {
                    Some(Err(message)) => format!("{message}; {err}"),
                    _ => err.to_string(),
                };
            }
        };
        if let Some(Err(message)) = verdict {
            return message.clone();
        }
        let engine = self.engine.program();
        let what = match verdict {
            None => format!("{engine} ended without a result ({exit})"),
            Some(_) => format!("{engine} reported success but ended with {exit}"),
        };
        match self.diagnostics.trim() {
            "" => what,
            tail => format!("{what}: {tail}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_message_cannot_extend_a_deadline() {
        let (tx, inbox) = mpsc::channel();
        tx.send(Msg::Stdout("late output".into())).unwrap();
        let deadline = Instant::now();
        assert!(matches!(receive_until(&inbox, deadline), Err(RecvTimeoutError::Timeout)));
        assert!(matches!(inbox.try_recv(), Ok(Msg::Stdout(line)) if line == "late output"));
    }
}
