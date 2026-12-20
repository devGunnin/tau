//! One single-threaded Linux subreaper per CLI. Only this run's orphans can
//! become our children, including descendants that change process group or session.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitCode, ExitStatus};

use libc::{SIGCHLD, SIGCONT, SIGHUP, SIGINT, SIGKILL, SIGTERM, SIGUSR1};

mod drain;
mod hook;
mod jobs;
pub use drain::check_available;
pub use hook::run as stop_hook;

pub fn run(mut args: impl Iterator<Item = OsString>) -> io::Result<ExitCode> {
    let fd = positive_id(args.next()).filter(|&fd| fd > 2).ok_or(io::ErrorKind::InvalidInput)?;
    let mut report = error_pipe(fd)?;
    let result = (|| {
        let launcher = positive_id(args.next()).ok_or(io::ErrorKind::InvalidInput)?;
        let program = args.next().ok_or(io::ErrorKind::InvalidInput)?;
        supervise(launcher, &program, args)
    })();
    match result {
        Ok((status, warning)) => {
            // A leading NUL confirms the CLI's status. A warning about cleanup follows it.
            let mut message = vec![0];
            if let Some(warning) = warning {
                message.extend_from_slice(truncated(&warning, 4095).as_bytes());
            }
            report.write_all(&message)?;
            let code = status.code().unwrap_or_else(|| 128 + status.signal().expect("exit signal"));
            Ok(ExitCode::from(code as u8))
        }
        Err(err) => {
            report.write_all(truncated(&err.to_string(), 4096).as_bytes())?;
            Ok(ExitCode::from(125))
        }
    }
}

/// A single Linux PIPE_BUF write fits even if the parent is still waiting for us.
fn truncated(detail: &str, limit: usize) -> &str {
    let mut end = detail.len().min(limit);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    &detail[..end]
}

fn positive_id(arg: Option<OsString>) -> Option<i32> {
    arg?.to_str()?.parse::<i32>().ok().filter(|&n| n > 0)
}

fn error_pipe(fd: RawFd) -> io::Result<File> {
    assert!(fd > 2, "the report is separate from the CLI's standard streams");
    // SAFETY: the launcher passed ownership across exec. Do not pass it on to the CLI.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn supervise(
    launcher: i32,
    program: &OsStr,
    args: impl Iterator<Item = OsString>,
) -> io::Result<(ExitStatus, Option<String>)> {
    let signals = supervisor_signals()?;
    // The launcher's death may have preceded handler installation.
    if unsafe { libc::getppid() } != launcher {
        return Ok((ExitStatus::from_raw(SIGKILL), None));
    }
    // SAFETY: the flag applies to this process only, before it starts any children.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    check_available()?;
    let marker = Marker::new();
    let (leader, exec_error) =
        fork_cli(cli(program, signals).args(args).env(hook::MARKER, &marker.0))?;
    let status = monitor(launcher, leader, &signals, &marker.0);
    // Running when the agent ended its turn anyway. The CLI may have stopped them since.
    let mut left = jobs::load(&marker.0);
    let asked = !left.is_empty();
    // The CLI led its own session. What its tool calls started is in others.
    for job in jobs::left_running(std::process::id() as i32, leader, jobs::Ignore::default()) {
        if !left.iter().any(|seen| (seen.pid, seen.start) == (job.pid, job.start)) {
            left.push(job);
        }
    }
    let left = (!left.is_empty()).then(|| stopped(&left, asked));
    // A descendant that outlives cleanup must not change the outcome of the CLI's own work.
    let cleanup = drain::descendants().err().map(|err| format!("CLI supervisor: {err}"));
    drop(marker);
    let status = status?;
    if status.code() == Some(125) {
        check_exec(exec_error)?;
    }
    let warning = [left, cleanup].into_iter().flatten().collect::<Vec<_>>();
    Ok((status, (!warning.is_empty()).then(|| warning.join(". "))))
}

fn stopped(jobs: &[jobs::Job], asked: bool) -> String {
    let (what, verb, them) = match jobs.len() {
        1 => ("a process".to_string(), "was", "it"),
        n => (format!("{n} processes"), "were", "them"),
    };
    let asked = if asked { " after Tau asked the agent once to wait" } else { "" };
    format!(
        "the agent's turn ended{asked} while {what} that its commands started {verb} still \
         running, and the run's cleanup stopped {them}: {}",
        jobs::describe(jobs)
    )
}

/// Where the stop hook records that it asked, removed when the run is over.
struct Marker(std::path::PathBuf);

impl Marker {
    fn new() -> Marker {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .filter(|dir| dir.is_absolute() && dir.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let marker = Marker(dir.join(format!("tau-stop-{}", std::process::id())));
        // A file from an earlier supervisor with the same PID would silence the hook.
        let _ = std::fs::remove_file(&marker.0);
        marker
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Return as soon as the child exists so a slow exec cannot prevent handling a stop.
fn fork_cli(command: &mut Command) -> io::Result<(i32, PipeReader)> {
    let (reader, mut writer) = io::pipe()?;
    // SAFETY: __reap is single-threaded with its control signals blocked, including across fork.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            let err = command.exec();
            let errno = err.raw_os_error().unwrap_or(libc::EIO);
            let code = if writer.write_all(&errno.to_ne_bytes()).is_ok() { 125 } else { 126 };
            // Neither flush inherited stdio nor run the supervisor's destructors in this child.
            unsafe { libc::_exit(code) }
        }
        pid => {
            assert!(pid > 1);
            assert_ne!(pid as u32, std::process::id());
            Ok((pid, reader))
        }
    }
}

fn check_exec(mut reader: PipeReader) -> io::Result<()> {
    let mut errno = [0; size_of::<i32>()];
    match reader.read(&mut errno)? {
        0 => Ok(()), // The CLI itself exited 125 after a successful exec closed the writer.
        n if n == errno.len() => {
            let err = io::Error::from_raw_os_error(i32::from_ne_bytes(errno));
            Err(io::Error::other(format!("could not start CLI: {err}")))
        }
        _ => Err(io::Error::other("incomplete CLI exec error")),
    }
}

fn cli(program: &OsStr, signals: libc::sigset_t) -> Command {
    let supervisor = std::process::id();
    let mut command = Command::new(program);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            // A private session prevents another run from joining the CLI's TERM group.
            if libc::setsid() == -1 || libc::prctl(libc::PR_SET_PDEATHSIG, SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != supervisor {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    command
}

fn supervisor_signals() -> io::Result<libc::sigset_t> {
    let watched = [SIGCHLD, SIGTERM, SIGUSR1, SIGCONT, SIGHUP, SIGINT];
    // SAFETY: this supervisor has one thread. Block signals before resetting inherited ignores.
    unsafe {
        let mut mask = std::mem::zeroed();
        if libc::sigemptyset(&mut mask) != 0 {
            return Err(io::Error::last_os_error());
        }
        for signal in watched {
            if libc::sigaddset(&mut mask, signal) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        for signal in watched {
            if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(mask)
    }
}

fn monitor(
    launcher: i32,
    leader: i32,
    signals: &libc::sigset_t,
    marker: &std::path::Path,
) -> io::Result<ExitStatus> {
    assert!(leader > 1);
    assert_ne!(launcher, leader);
    let mut block = true;
    loop {
        if let Some((signal, sender)) = next_signal(signals, block)? {
            // PDEATHSIG carries the launcher's PID even if only its creating thread exited.
            let parent_died = signal == SIGCONT && sender == launcher;
            if parent_died
                || matches!(signal, SIGUSR1 | SIGHUP | SIGINT)
                || unsafe { libc::getppid() } != launcher
            {
                return Ok(ExitStatus::from_raw(SIGKILL));
            }
            if signal == SIGTERM {
                // A stopped run must end, so the stop hook may no longer ask to wait.
                let _ = std::fs::OpenOptions::new().append(true).create(true).open(marker);
                send(-leader, SIGTERM)?;
            }
        }
        match reap_one()? {
            Some((pid, status))
                if pid == leader && (status.code().is_some() || status.signal().is_some()) =>
            {
                return Ok(status);
            }
            Some(_) => block = false,
            None => block = true,
        }
    }
}

fn next_signal(mask: &libc::sigset_t, block: bool) -> io::Result<Option<(i32, i32)>> {
    let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let timeout = if block { std::ptr::null() } else { &zero };
    // SAFETY: mask contains blocked signals and the kernel initializes info on success.
    let mut info = unsafe { std::mem::zeroed() };
    loop {
        let signal = unsafe { libc::sigtimedwait(mask, &mut info, timeout) };
        if signal > 0 {
            return Ok(Some((signal, unsafe { info.si_pid() })));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::WouldBlock => return Ok(None),
            io::ErrorKind::Interrupted => continue,
            _ => return Err(err),
        }
    }
}

fn reap_one() -> io::Result<Option<(i32, ExitStatus)>> {
    let mut status = 0;
    loop {
        // SAFETY: this process owns all its children and provides a writable status.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL) };
        if pid >= 0 {
            return Ok((pid > 0).then(|| (pid, ExitStatus::from_raw(status))));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn send(target: i32, signal: i32) -> io::Result<()> {
    assert!(target.unsigned_abs() > 1);
    assert_ne!(target.unsigned_abs(), std::process::id());
    // SAFETY: targets are unreaped direct children or the CLI's still pinned, private group.
    if unsafe { libc::kill(target, signal) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(err) }
}
