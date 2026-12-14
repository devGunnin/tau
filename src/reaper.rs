//! One single-threaded Linux subreaper per CLI. Only this run's orphans can
//! become our children, including descendants that change process group or session.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitCode, ExitStatus};
use std::thread;
use std::time::Duration;

use libc::{SIGCHLD, SIGKILL, SIGTERM, SIGUSR1};
use signal_hook::iterator::Signals;

const CHILDREN: &str = "/proc/thread-self/children";

pub fn run(args: &[String]) -> io::Result<ExitCode> {
    let (program, args) = args.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    let mut signals = supervisor_signals()?;
    // SAFETY: the flag applies to this process only, before it starts any children.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    check_procfs()?;
    let child = cli(program, args).spawn()?;
    let leader = i32::try_from(child.id()).expect("pid fits pid_t");
    assert!(leader > 1);
    let status = monitor(leader, &mut signals);
    drain()?;
    let exit = status?;
    let code = exit.code().unwrap_or_else(|| 128 + exit.signal().expect("terminal status"));
    Ok(ExitCode::from(code as u8))
}

/// The CLI leads its own group so TERM spares us. It dies with us if we are killed outright.
fn cli(program: &str, args: &[String]) -> Command {
    let supervisor = std::process::id();
    let mut command = Command::new(program);
    command.args(args).process_group(0);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, SIGKILL) != 0 {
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

pub fn check_procfs() -> io::Result<()> {
    // An ancestor namespace's procfs would give us PIDs that mean something else to kill().
    let status = std::fs::read_to_string("/proc/self/status")?;
    let own = std::process::id().to_string();
    let ids = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    if ids.map(str::trim) != Some(own.as_str()) {
        return Err(io::Error::other("tree cleanup needs /proc in the current PID namespace"));
    }
    std::fs::File::open(CHILDREN)?;
    Ok(())
}

fn supervisor_signals() -> io::Result<Signals> {
    let watched = [SIGCHLD, SIGTERM, SIGUSR1];
    let signals = Signals::new(watched)?;
    // A service can inherit blocked signals. Install handlers before unblocking them.
    // SAFETY: the supervisor has a single thread and the signal set is initialized here.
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
        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(signals)
}

fn monitor(leader: i32, signals: &mut Signals) -> io::Result<ExitStatus> {
    assert!(leader > 1);
    for signal in signals.forever() {
        // USR1 is the driver's forced stop or death. Keep the supervisor out of the CLI group.
        if signal == SIGUSR1 {
            return Ok(ExitStatus::from_raw(SIGKILL));
        }
        if signal == SIGTERM {
            send(-leader, SIGTERM)?;
        }
        while let Some((pid, status)) = wait(libc::WNOHANG)? {
            if pid == leader {
                return Ok(status);
            }
        }
    }
    Err(io::Error::other("lost supervisor signals"))
}

fn wait(options: i32) -> io::Result<Option<(i32, ExitStatus)>> {
    let mut status = 0;
    loop {
        // SAFETY: this process owns all its children and provides a writable status.
        let pid = unsafe { libc::waitpid(-1, &mut status, options | libc::__WALL) };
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
    // SAFETY: targets are unreaped direct children or the CLI's still pinned group.
    if unsafe { libc::kill(target, signal) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(err) }
}

/// Kills and reaps every remaining descendant. Each pass kills the children listed in procfs,
/// since killing a parent hands us its children; ECHILD means the tree is empty.
fn drain() -> io::Result<()> {
    let mut refused = Vec::new();
    loop {
        // No concurrent waiter: even a child that exits during this pass pins its PID.
        let listed = children()?;
        let mut signalled = false;
        for &pid in &listed {
            if refused.contains(&pid) {
                continue;
            }
            match send(pid, SIGKILL) {
                Ok(()) => signalled = true,
                Err(err) if err.raw_os_error() == Some(libc::EPERM) => refused.push(pid),
                Err(err) => return Err(err),
            }
        }
        // Only a signalled child is sure to exit, so only then may we block for one.
        if !reap(signalled)? {
            return Ok(());
        }
        if signalled {
            continue;
        }
        if !listed.is_empty() {
            return Err(io::Error::other(format!("could not kill descendants {refused:?}")));
        }
        // procfs may miss a child that is being reparented: look again shortly.
        thread::sleep(Duration::from_millis(10));
    }
}

fn children() -> io::Result<Vec<i32>> {
    let text = std::fs::read_to_string(CHILDREN)?;
    let pids = text.split_whitespace().map(|pid| pid.parse::<i32>().map_err(io::Error::other));
    let pids = pids.collect::<io::Result<Vec<_>>>()?;
    if pids.iter().any(|&pid| pid <= 1) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid child PID"));
    }
    Ok(pids)
}

/// Reaps every exited child, first waiting for one if `block`. Returns whether any remain.
fn reap(block: bool) -> io::Result<bool> {
    let mut flags = if block { 0 } else { libc::WNOHANG };
    loop {
        match wait(flags) {
            Ok(Some(_)) => flags = libc::WNOHANG,
            Ok(None) => return Ok(true),
            Err(err) if err.raw_os_error() == Some(libc::ECHILD) => return Ok(false),
            Err(err) => return Err(err),
        }
    }
}
