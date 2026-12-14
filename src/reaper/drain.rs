use std::fs::File;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

use super::{SIGKILL, reap_one, send};

const CHILDREN: &str = "/proc/thread-self/children";
const DRAIN_LIMIT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(5);

pub(super) fn descendants() -> io::Result<()> {
    drain_until(Instant::now() + DRAIN_LIMIT, sweep)
}

pub fn check_available() -> io::Result<()> {
    // An ancestor namespace's procfs would give us PIDs that mean something else to kill().
    let status = std::fs::read_to_string("/proc/self/status")?;
    let own = std::process::id().to_string();
    let ids = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    if ids.map(str::trim) != Some(own.as_str()) {
        return Err(io::Error::other("tree cleanup needs /proc in the current PID namespace"));
    }
    File::open(CHILDREN)?;
    // Probing our own PID must yield ECHILD. Reject a filtered syscall before starting any CLI.
    match verify_child(std::process::id() as i32) {
        Err(err) if err.raw_os_error() == Some(libc::ECHILD) => Ok(()),
        Err(err) => Err(io::Error::other(format!("tree cleanup needs waitid: {err}"))),
        Ok(()) => Err(io::Error::other("waitid reported the supervisor as its own child")),
    }
}

fn verify_child(pid: i32) -> io::Result<()> {
    assert!(pid > 0);
    let flags = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG | libc::__WALL;
    // SAFETY: waitid checks kernel parentage without releasing the PID, even for a zombie.
    let mut info = unsafe { std::mem::zeroed() };
    loop {
        if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

enum Sweep {
    Empty,
    Reaped,
    Pending(Option<i32>),
}

fn drain_until(
    deadline: Instant,
    mut sweep: impl FnMut(Instant) -> io::Result<Sweep>,
) -> io::Result<()> {
    loop {
        let remaining = sweep(deadline)?;
        if matches!(remaining, Sweep::Empty) {
            return Ok(());
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            let pid = match remaining {
                Sweep::Pending(Some(pid)) => format!(" (child {pid})"),
                _ => String::new(),
            };
            return Err(io::Error::other(format!("timed out reaping descendants{pid}")));
        }
        if matches!(remaining, Sweep::Pending(_)) {
            thread::sleep(RETRY.min(budget));
        }
    }
}

/// Kill a generation before reaping any PID in it. Reparenting can reveal more children.
fn sweep(deadline: Instant) -> io::Result<Sweep> {
    let listed = children()?;
    let mut refused = 0;
    for &pid in &listed {
        if Instant::now() >= deadline {
            return Ok(Sweep::Pending(Some(pid)));
        }
        verify_child(pid)
            .map_err(|err| io::Error::other(format!("could not verify child {pid}: {err}")))?;
        match send(pid, SIGKILL) {
            Ok(()) => {}
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => refused += 1,
            Err(err) => return Err(err),
        }
    }
    // Limit work per pass so concurrent exits cannot starve the deadline.
    for reaped in 0..=listed.len() {
        if reaped > 0 && Instant::now() >= deadline {
            return Ok(Sweep::Reaped);
        }
        match reap_one() {
            Ok(Some(_)) => continue,
            Err(err) if err.raw_os_error() == Some(libc::ECHILD) => return Ok(Sweep::Empty),
            Err(err) => return Err(err),
            Ok(None) if reaped > 0 => return Ok(Sweep::Reaped),
            Ok(None) if refused > 0 && refused == listed.len() => {
                return Err(io::Error::other(format!(
                    "permission denied killing child {}",
                    listed[0]
                )));
            }
            Ok(None) => return Ok(Sweep::Pending(listed.first().copied())),
        }
    }
    Ok(Sweep::Reaped)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreapable_child_exhausts_the_drain_budget() {
        let start = Instant::now();
        let mut attempts = 0;
        let err = drain_until(start + RETRY, |_| {
            attempts += 1;
            Ok(Sweep::Pending(Some(42)))
        })
        .unwrap_err();
        assert!(attempts >= 1 && start.elapsed() >= RETRY);
        assert!(err.to_string().contains("timed out reaping descendants (child 42)"));
    }

    #[test]
    fn child_verification_rejects_an_unowned_pid() {
        let err = verify_child(std::process::id() as i32).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ECHILD));
    }
}
