//! The few process calls std lacks: signalling a whole group, waiting without reaping,
//! and waiting for a pipe without committing to a blocking read.

use std::env;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::Lineage;

/// Withheld from the CLIs: each would move a run off the subscription login.
const NON_SUBSCRIPTION_VARS: [&str; 7] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
];

pub(crate) struct Program {
    pub path: PathBuf,
    pub cleanup: bool,
}

/// The CLI with the environment every Pneuma invocation of it gets.
pub(crate) fn command(program: &Program, cwd: Option<&Path>) -> Command {
    assert!(cfg!(target_os = "linux") || !program.cleanup, "only Linux has the supervisor");
    let mut command = if program.cleanup {
        let mut wrapper = Command::new("/proc/self/exe");
        wrapper.arg("__reap").arg(&program.path);
        wrapper
    } else {
        Command::new(&program.path)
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
        let on_death = if program.cleanup { libc::SIGUSR1 } else { libc::SIGKILL };
        // The launching thread lives until waitid. Only async-signal-safe calls after fork.
        unsafe {
            command.pre_exec(move || {
                if on_death == libc::SIGUSR1
                    && libc::signal(on_death, libc::SIG_DFL) == libc::SIG_ERR
                {
                    return Err(io::Error::last_os_error());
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
    command
}

/// Starts the CLI as the leader of a new process group, with all three streams piped.
pub(crate) fn spawn(
    program: &Program,
    args: &[String],
    cwd: Option<&Path>,
    lineage: Option<&Lineage>,
) -> io::Result<Child> {
    let mut command = command(program, cwd);
    if let Some(run) = lineage {
        let executable = env::current_exe()?;
        let bin = executable.parent().expect("an executable path has a directory");
        let path = env::var_os("PATH");
        let paths =
            std::iter::once(bin.to_path_buf()).chain(path.iter().flat_map(env::split_paths));
        command.env("PATH", env::join_paths(paths).map_err(io::Error::other)?);
        command
            .env_remove("PNEUMA_NAME")
            .env_remove("PNEUMA_PARENT")
            .env_remove("PNEUMA_MAX_DEPTH");
        command
            .env("PNEUMA_BUS", &run.bus)
            .env("PNEUMA_RUN", &run.id)
            .env("PNEUMA_DEPTH", run.depth.to_string());
        if let Some(parent) = &run.parent {
            command.env("PNEUMA_PARENT", parent);
        }
        if let Some(limit) = run.max_depth {
            command.env("PNEUMA_MAX_DEPTH", limit.to_string());
        }
    }
    command
        .args(args)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// The supervisor forwards TERM and handles a forced stop without dying before its children.
pub(crate) fn signal_run(pgid: u32, signal: libc::c_int, cleanup: bool) -> io::Result<()> {
    // Group 0 is our own and -1 is every process we may signal: never either.
    assert!(pgid > 1, "refusing to signal process group {pgid}");
    let pgid = libc::pid_t::try_from(pgid).expect("a pid fits pid_t");
    let pid = if cleanup { pgid } else { -pgid };
    let signal = if cleanup && signal == libc::SIGKILL { libc::SIGUSR1 } else { signal };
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
    use std::io::Write;
    use std::os::fd::AsRawFd;

    use super::*;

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
        drop(run);
        assert!(!wait_ready(stream.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());

        let (closed, feed) = io::pipe().unwrap();
        let (run_over, _run) = io::pipe().unwrap();
        drop(feed);
        assert!(wait_ready(closed.as_raw_fd(), run_over.as_raw_fd(), libc::POLLIN).unwrap());
    }
}
