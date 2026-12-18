//! The few process calls std lacks: signalling a whole group, waiting without reaping,
//! and waiting for a pipe without committing to a blocking read.

use std::cell::Cell;
use std::env;
use std::io::{self, PipeReader};
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::Lineage;

mod report;
use report::{ERROR_BYTES, check_supervisor, read_supervisor_report, wrapper};

/// Withheld from the CLIs: each would move a run off the subscription login.
const NON_SUBSCRIPTION_VARS: [&str; 11] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "AGY_ADC_AUTH",
];

pub(crate) struct Program {
    pub path: PathBuf,
    pub supervisor: Option<PathBuf>,
    pub deferred_reap: Cell<Option<Child>>,
}

impl Program {
    pub fn reap_deferred(&self) {
        if let Some(mut child) = self.deferred_reap.take() {
            if let Err(err) = child.wait() {
                eprintln!("tau: could not reap unresponsive supervisor: {err}");
            }
        }
    }
}

/// Allows the supervisor's five-second descendant drain to finish before escalating.
pub(crate) const SUPERVISOR_GRACE: Duration = Duration::from_secs(6);

pub(crate) struct Launch<'a> {
    pub child: Child,
    errors: Option<PipeReader>,
    deferred_reap: &'a Cell<Option<Child>>,
}

impl Launch<'_> {
    pub fn supervised(&self) -> bool {
        self.errors.is_some()
    }

    pub fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        signal_run(self.child.id(), signal, self.supervised())
    }

    pub fn force_stop(mut self, patience: Duration) -> io::Result<ExitStatus> {
        // The login follower may already have reaped this child while draining its pipes.
        if self.child.try_wait()?.is_some() {
            return self.wait();
        }
        self.force_stop_unreaped(patience)
    }

    /// Caller still owns the unreaped child and its process group.
    pub fn force_stop_unreaped(mut self, patience: Duration) -> io::Result<ExitStatus> {
        self.signal(libc::SIGKILL)?;
        if self.supervised() {
            let deadline = Instant::now() + patience;
            while self.child.try_wait()?.is_none() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return self.kill_unresponsive();
                }
                thread::sleep(left.min(Duration::from_millis(5)));
            }
        }
        self.wait()
    }

    pub fn kill_unresponsive(mut self) -> io::Result<ExitStatus> {
        assert!(self.supervised(), "only a supervisor owes a cleanup acknowledgement");
        assert!(self.child.id() > 1);
        if self.child.try_wait()?.is_some() {
            return self.wait();
        }
        let mut reason =
            String::from("CLI supervisor did not exit after forced stop; cleanup incomplete");
        if let Err(err) = self.child.kill() {
            reason.push_str(&format!("; could not kill supervisor: {err}"));
        }
        let errors = self.errors.as_mut().expect("supervised launch");
        match read_supervisor_report(errors, &mut [0; ERROR_BYTES + 1]) {
            Ok("" | "\0") => {}
            Ok(detail) => reason.push_str(&format!("; CLI supervisor reported: {detail}")),
            Err(err) => reason.push_str(&format!("; {err}")),
        }
        // The driver reaps this child after publishing Done and closing the event stream.
        assert!(self.deferred_reap.replace(Some(self.child)).is_none());
        Err(io::Error::other(reason))
    }

    pub fn wait(self) -> io::Result<ExitStatus> {
        let (exit, cleanup_warning) = self.wait_with_cleanup_warning()?;
        if let Some(warning) = cleanup_warning {
            eprintln!("tau: warning: {warning}");
        }
        Ok(exit)
    }

    /// A failed descendant cleanup is a warning: the CLI's own exit status still stands.
    pub fn wait_with_cleanup_warning(mut self) -> io::Result<(ExitStatus, Option<String>)> {
        let exit =
            self.child.wait().map_err(|err| io::Error::other(format!("wait for CLI: {err}")))?;
        let warning = match &mut self.errors {
            Some(errors) => check_supervisor(errors, exit)?,
            None => None,
        };
        Ok((exit, warning))
    }
}

/// The CLI with the environment every Tau invocation of it gets.
fn command(program: &Program, cwd: Option<&Path>) -> io::Result<(Command, Option<PipeReader>)> {
    let (mut command, errors) = if let Some(supervisor) = &program.supervisor {
        let (command, errors) = wrapper(supervisor, &program.path)?;
        (command, Some(errors))
    } else {
        (Command::new(&program.path), None)
    };
    for var in NON_SUBSCRIPTION_VARS {
        command.env_remove(var);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        let on_death = if errors.is_some() { libc::SIGCONT } else { libc::SIGKILL };
        // The launching thread lives until waitid. Only async-signal-safe calls after fork.
        unsafe {
            command.pre_exec(move || {
                if on_death == libc::SIGCONT {
                    let mut mask = std::mem::zeroed();
                    if libc::sigemptyset(&mut mask) == -1
                        || libc::sigaddset(&mut mask, libc::SIGCONT) == -1
                        || libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) == -1
                        || libc::signal(libc::SIGUSR1, libc::SIG_DFL) == libc::SIG_ERR
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, on_death) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    Ok((command, errors))
}

/// Starts the CLI as the leader of a new process group, with stdout and stderr piped.
pub(crate) fn spawn<'a>(
    program: &'a Program,
    args: &[impl AsRef<std::ffi::OsStr>],
    cwd: Option<&Path>,
    lineage: Option<&Lineage>,
    stdin: Stdio,
) -> io::Result<Launch<'a>> {
    let (mut command, errors) = command(program, cwd)?;
    if let Some(run) = lineage {
        let executable = env::current_exe()?;
        let bin = executable.parent().expect("an executable path has a directory");
        let path = env::var_os("PATH");
        let paths =
            std::iter::once(bin.to_path_buf()).chain(path.iter().flat_map(env::split_paths));
        let path = env::join_paths(paths).map_err(io::Error::other)?;
        // A login shell may reset PATH, so the same value is also kept in TAU_PATH.
        command.env("PATH", &path).env("TAU_PATH", &path);
        command.env_remove("TAU_NAME").env_remove("TAU_PARENT").env_remove("TAU_MAX_DEPTH");
        command
            .env("TAU_BUS", &run.bus)
            .env("TAU_RUN", &run.id)
            .env("TAU_DEPTH", run.depth.to_string());
        if let Some(parent) = &run.parent {
            command.env("TAU_PARENT", parent);
        }
        if let Some(limit) = run.max_depth {
            command.env("TAU_MAX_DEPTH", limit.to_string());
        }
    }
    let child = command
        .args(args)
        .process_group(0)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(Launch { child, errors, deferred_reap: &program.deferred_reap })
}

/// The supervisor forwards TERM and handles a forced stop without dying before its children.
fn signal_run(pgid: u32, signal: libc::c_int, cleanup: bool) -> io::Result<()> {
    // Group 0 is our own and -1 is every process we may signal: never either.
    assert!(pgid > 1, "refusing to signal process group {pgid}");
    let pgid = libc::pid_t::try_from(pgid).expect("a pid fits pid_t");
    let pid = if cleanup { pgid } else { -pgid };
    if cleanup && signal == libc::SIGKILL {
        send(pid, libc::SIGUSR1)?;
        return send(pid, libc::SIGCONT);
    }
    send(pid, signal)
}

fn send(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    assert!(pid.unsigned_abs() > 1);
    // SAFETY: kill takes plain integers and touches no memory of ours.
    let rc = unsafe { libc::kill(pid, signal) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(err)
}

/// Blocks until the process has exited, leaving it unreaped so its pid and group id
/// cannot be reused before the caller is done signalling the group.
pub(crate) fn wait_for_exit(pid: u32) -> io::Result<()> {
    assert!(pid > 1, "not a child pid: {pid}");
    loop {
        // SAFETY: siginfo_t is plain data that waitid fills in; zeroes are a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: `info` is a live, writable siginfo_t for the whole call.
        let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Whether the kernel reaps this process's children by itself (SIGCHLD ignored). An exited
/// child then pins neither its pid nor its group id, so signalling the group is unsafe.
pub(crate) fn children_are_auto_reaped() -> bool {
    // SAFETY: sigaction is plain data; with a null new action the call only reads into it.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: `action` is a live, writable sigaction for the whole call.
    let rc = unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) };
    assert_eq!(rc, 0, "reading the SIGCHLD disposition cannot fail");
    action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0
}

/// Waits at most `patience` and says which of the streams have data or have closed.
/// A stream given as `None` is never ready.
/// Returns `Interrupted` if the budget ends without a successful poll.
pub(crate) fn readable_within(
    streams: [Option<RawFd>; 2],
    patience: Duration,
) -> io::Result<[bool; 2]> {
    assert!(streams.iter().flatten().all(|&fd| fd >= 0), "open descriptors only");
    // poll skips a negative descriptor, which is how a stream that has ended is left out.
    let watch =
        |fd: Option<RawFd>| libc::pollfd { fd: fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 };
    let mut fds = streams.map(watch);
    poll_within(patience, |millis| {
        // SAFETY: `fds` is a live array of exactly the two entries the call is told about.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) };
        if rc >= 0 { Ok(fds.map(|fd| fd.revents != 0)) } else { Err(io::Error::last_os_error()) }
    })
}

fn poll_within(
    patience: Duration,
    mut poll: impl FnMut(libc::c_int) -> io::Result<[bool; 2]>,
) -> io::Result<[bool; 2]> {
    let start = Instant::now();
    let mut remaining = patience;
    loop {
        let millis = libc::c_int::try_from(remaining.as_millis()).unwrap_or(libc::c_int::MAX);
        let err = match poll(millis) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => err,
            result => return result,
        };
        remaining = patience.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(err);
        }
    }
}

pub(crate) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    assert!(fd >= 0, "open descriptor only");
    // SAFETY: both fcntl commands take an open descriptor and integer arguments only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Waits until `stream` is ready or closed (`true`), or the run is over (`false`).
/// When both are ready, the end of the run wins.
pub(crate) fn wait_ready(
    stream: RawFd,
    run_over: RawFd,
    interest: libc::c_short,
) -> io::Result<bool> {
    assert!(stream >= 0 && run_over >= 0 && stream != run_over, "two distinct open descriptors");
    assert!(matches!(interest, libc::POLLIN | libc::POLLOUT), "watch for one kind of readiness");
    let mut fds = [
        libc::pollfd { fd: stream, events: interest, revents: 0 },
        libc::pollfd { fd: run_over, events: libc::POLLIN, revents: 0 },
    ];
    loop {
        // SAFETY: `fds` is a live array of exactly the two entries the call is told about.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc > 0 {
            assert!(rc <= 2, "poll can report at most one event per descriptor");
            if fds.iter().any(|fd| fd.revents & libc::POLLNVAL != 0) {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            return Ok(fds[1].revents == 0);
        }
        assert_eq!(rc, -1, "an indefinite poll cannot time out");
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn stopping_a_cached_exit_preserves_its_status_and_never_signals_its_group() {
        let mut child = Command::new("sh")
            .args(["-c", "exec 3<&0; cat <&3 & exit 42"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(42));

        let deferred_reap = Cell::default();
        let launch = Launch { child, errors: None, deferred_reap: &deferred_reap };
        assert_eq!(launch.force_stop(Duration::ZERO).unwrap().code(), Some(42));
        input.write_all(b"still alive").unwrap();
        drop(input);
        let mut reply = String::new();
        output.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "still alive");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unresponsive_supervisor_is_killed_and_reaped_after_the_force_deadline() {
        let mut child = Command::new("sh")
            .args(["-c", "trap '' USR1 TERM; printf r; exec sleep 4"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        child.stdout.as_mut().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(ready, *b"r");
        let proc_entry = PathBuf::from(format!("/proc/{}", child.id()));
        let (read, mut write) = io::pipe().unwrap();
        set_nonblocking(read.as_raw_fd()).unwrap();
        write.write_all(b"unfinished drain").unwrap();
        let deferred_reap = Cell::default();
        let launch = Launch { child, errors: Some(read), deferred_reap: &deferred_reap };
        let deadline = Instant::now() + Duration::from_secs(2);
        let err = launch.force_stop(Duration::from_millis(10)).unwrap_err();
        assert!(err.to_string().contains("cleanup incomplete"), "{err}");
        assert!(err.to_string().contains("unfinished drain"), "{err}");
        let mut child =
            deferred_reap.take().expect("unresponsive supervisor held for later reaping");
        assert!(Instant::now() < deadline, "waited for the unresponsive supervisor");
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(!proc_entry.try_exists().unwrap(), "supervisor was not reaped");
    }

    #[test]
    fn a_normal_host_reaps_its_own_children() {
        assert!(!children_are_auto_reaped());
    }

    #[test]
    fn repeated_interrupts_do_not_restart_the_poll_budget() {
        let mut calls = 0;
        let result = poll_within(Duration::from_millis(5), |millis| {
            assert!((0..=5).contains(&millis));
            calls += 1;
            if calls > 1 {
                assert!(millis < 5, "a retry must use only the remaining budget");
            }
            if calls == 4 {
                return Ok([false; 2]);
            }
            std::thread::sleep(Duration::from_millis(2));
            Err(io::ErrorKind::Interrupted.into())
        });
        assert!(calls < 4, "kept polling after spending the budget: {result:?}");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn waiting_for_a_stream_ends_on_data_on_close_and_when_the_run_is_over() {
        let (stream, mut feed) = io::pipe().unwrap();
        let (run_over, run) = io::pipe().unwrap();
        feed.write_all(b"x").unwrap();
        assert!(wait_ready(stream.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());
        (&stream).read_exact(&mut [0]).unwrap();
        drop(run);
        // A concurrent test's fork may hold `run` until its exec, so wait for the hangup first.
        assert!(!wait_ready(stream.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());
        feed.write_all(b"x").unwrap();
        assert!(!wait_ready(stream.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());

        let (closed, feed) = io::pipe().unwrap();
        let (run_over, _run) = io::pipe().unwrap();
        drop(feed);
        assert!(wait_ready(closed.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());
    }
}
