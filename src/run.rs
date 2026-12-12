//! One run: the CLI process, the threads that watch it, and the event stream.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::panic;
use std::process::{Child, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::claude::{self, Claude};
use crate::codex;
use crate::event::{Done, Event, Status, Tokens};
use crate::process;
use crate::spec::{Engine, Error, RunSpec};

/// How long a stopped CLI gets to exit on SIGTERM before the group is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for the output pipes to close once the CLI has exited.
const DRAIN: Duration = Duration::from_secs(2);
/// How much stderr and unparsed stdout is kept to explain a failure.
const DIAGNOSTICS_BYTES: usize = 4096;

/// How the engine itself says the run ended: the final text, or an error.
pub(crate) type Verdict = Result<String, String>;

/// Turns one engine's JSON output lines into Pneuma events.
pub(crate) trait Parser: Send {
    fn feed(&mut self, line: &Value) -> Vec<Event>;
    fn verdict(&self) -> Option<&Verdict>;
    /// Usage the engine did not print because the run was cut short, where it is on record.
    fn late_usage(&self, _session: Option<&str>) -> Result<Option<Tokens>, String> {
        Ok(None)
    }
}

enum Msg {
    Stdout(String),
    Diagnostic(String),
    StreamClosed,
    Exited,
    Cancel,
}

/// A started run. Iterate it for events; the last one is always [`Event::Done`].
pub struct Run {
    events: Receiver<Event>,
    control: Sender<Msg>,
    driver: JoinHandle<()>,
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

    /// Blocks until the run ends, discarding the events before `Done`.
    pub fn wait(mut self) -> Done {
        let done = self.by_ref().find_map(|event| match event {
            Event::Done(done) => Some(done),
            _ => None,
        });
        if let Some(done) = done {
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
        self.events.recv().ok()
    }
}

/// Starts the CLI and returns at once. Dropping the `Run` does not stop the CLI.
pub fn start(spec: RunSpec) -> Result<Run, Error> {
    spec.validate()?;
    let (args, stdin_text, parser, warning): (_, _, Box<dyn Parser>, _) = match spec.engine {
        Engine::ClaudeCode => {
            (claude::args(&spec), spec.prompt.clone(), Box::new(Claude::default()), None)
        }
        Engine::Codex => {
            let (parser, warning) = codex::parser(&spec);
            (codex::args(&spec), codex::stdin_text(&spec), Box::new(parser), warning)
        }
    };
    let program = spec.program.clone().unwrap_or_else(|| spec.engine.program().into());
    let mut child = process::spawn(program.as_os_str(), &args, spec.cwd.as_deref())
        .map_err(|source| Error::Spawn { program, source })?;

    let (control, inbox) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    watch(&mut child, stdin_text, &control);
    let driver = Driver {
        pgid: child.id(),
        child,
        parser,
        inbox,
        events: event_tx,
        engine: spec.engine,
        started: Instant::now(),
        time_limit: spec.time_limit,
        open_streams: 2,
        session: None,
        last_text: String::new(),
        tokens: Tokens::default(),
        cost_usd: None,
        diagnostics: String::new(),
        warning,
    };
    let driver = thread::spawn(move || driver.run());
    Ok(Run { events, control, driver })
}

/// Runs to the end and returns the result, for callers that need no live events.
pub fn run(spec: RunSpec) -> Result<Done, Error> {
    Ok(start(spec)?.wait())
}

/// Spawns the threads that feed the prompt in and report output and exit to the driver.
fn watch(child: &mut Child, stdin_text: String, control: &Sender<Msg>) {
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let pid = child.id();

    let tx = control.clone();
    thread::spawn(move || {
        if let Err(err) = stdin.write_all(stdin_text.as_bytes()) {
            report(&tx, Msg::Diagnostic(format!("pneuma: could not send the prompt: {err}")));
        }
    });
    let tx = control.clone();
    thread::spawn(move || pump(stdout, &tx, Msg::Stdout));
    let tx = control.clone();
    thread::spawn(move || pump(stderr, &tx, Msg::Diagnostic));
    let tx = control.clone();
    thread::spawn(move || {
        if let Err(err) = process::wait_for_exit(pid) {
            report(&tx, Msg::Diagnostic(format!("pneuma: could not watch the process: {err}")));
        }
        report(&tx, Msg::Exited);
    });
}

fn report(tx: &Sender<Msg>, msg: Msg) {
    // The driver stops listening once the run has ended; late output is dropped by design.
    let _ = tx.send(msg);
}

/// Forwards a stream line by line until it closes; invalid UTF-8 is replaced, not fatal.
fn pump(stream: impl Read, tx: &Sender<Msg>, wrap: fn(String) -> Msg) {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => report(tx, wrap(String::from_utf8_lossy(&line).trim_end().to_string())),
            Err(err) => {
                report(tx, Msg::Diagnostic(format!("pneuma: could not read output: {err}")));
                break;
            }
        }
    }
    report(tx, Msg::StreamClosed);
}

struct Driver {
    child: Child,
    /// The CLI leads its own process group, so its pid is the group id.
    pgid: u32,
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
    warning: Option<String>,
}

impl Driver {
    fn run(mut self) {
        let stopped = self.pump_until_exit();
        if stopped.is_some() {
            // The leader is gone but not reaped, so the group id is still ours: sweep
            // whatever it left behind. A run that ended by itself is never swept.
            self.signal(libc::SIGKILL);
        }
        let exit = self.child.wait();
        self.drain_output();
        match self.parser.late_usage(self.session.as_deref()) {
            Ok(Some(tokens)) => self.publish(Event::Usage { tokens, cost_usd: None }),
            Ok(None) => {}
            Err(problem) => self.warning = Some(problem),
        }
        let done = self.finish(stopped, exit);
        self.emit(Event::Done(done));
    }

    /// Handles output until the CLI exits. Returns why Pneuma stopped it, if it did.
    fn pump_until_exit(&mut self) -> Option<Status> {
        let mut stopped = None;
        // When to act without being told to: the time limit, then the end of the grace.
        // A limit too far off to represent is no limit at all.
        let mut wake = self.time_limit.and_then(|limit| self.started.checked_add(limit));
        loop {
            let msg = match wake {
                Some(at) => self.inbox.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(Msg::Exited) => return stopped,
                Ok(Msg::Cancel) if stopped.is_none() => {
                    stopped = Some(Status::Cancelled);
                    wake = Some(self.terminate());
                }
                Err(RecvTimeoutError::Timeout) if stopped.is_none() => {
                    stopped = Some(Status::TimedOut);
                    wake = Some(self.terminate());
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.signal(libc::SIGKILL);
                    wake = None;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    unreachable!("the exit watcher reports before it hangs up")
                }
                Ok(other) => self.absorb(other),
            }
        }
    }

    /// Asks the process tree to stop and returns when to kill it if it has not.
    fn terminate(&mut self) -> Instant {
        self.signal(libc::SIGTERM);
        Instant::now() + STOP_GRACE
    }

    fn signal(&mut self, signal: libc::c_int) {
        if let Err(err) = process::signal_group(self.pgid, signal) {
            self.note(&format!("pneuma: could not signal the process group: {err}"));
        }
    }

    /// Takes what is still in the pipes. A process the agent left running may hold them
    /// open for good, so this gives up after `DRAIN` instead of waiting for it.
    fn drain_output(&mut self) {
        let until = Instant::now() + DRAIN;
        while self.open_streams > 0 {
            match self.inbox.recv_timeout(until.saturating_duration_since(Instant::now())) {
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
            Msg::Cancel | Msg::Exited => {}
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

    fn finish(&self, stopped: Option<Status>, exit: io::Result<ExitStatus>) -> Done {
        let verdict = self.parser.verdict();
        let (status, error) = match (stopped, &exit, verdict) {
            (Some(Status::TimedOut), ..) => {
                let limit = self.time_limit.expect("only a time limit times a run out");
                (Status::TimedOut, Some(format!("time limit of {}s reached", limit.as_secs_f64())))
            }
            (Some(status), ..) => (status, None),
            (None, Ok(exit), Some(Ok(_))) if exit.success() => (Status::Ok, None),
            (None, ..) => (Status::Failed, Some(self.failure(&exit, verdict))),
        };
        let final_text = match verdict {
            Some(Ok(text)) if !text.is_empty() => text.clone(),
            _ => self.last_text.clone(),
        };
        Done {
            status,
            final_text,
            tokens: self.tokens,
            cost_usd: self.cost_usd,
            seconds: self.started.elapsed().as_secs_f64(),
            session: self.session.clone(),
            error,
            warning: self.warning.clone(),
        }
    }

    fn failure(&self, exit: &io::Result<ExitStatus>, verdict: Option<&Verdict>) -> String {
        if let Some(Err(message)) = verdict {
            return message.clone();
        }
        let engine = self.engine.program();
        let what = match (exit, verdict) {
            (Err(err), _) => format!("could not wait for {engine}: {err}"),
            (Ok(exit), None) => format!("{engine} ended without a result ({exit})"),
            (Ok(exit), Some(_)) => format!("{engine} reported success but ended with {exit}"),
        };
        match self.diagnostics.trim() {
            "" => what,
            tail => format!("{what}: {tail}"),
        }
    }
}
