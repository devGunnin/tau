//! The few process calls std lacks: signalling a whole group, waiting without reaping.

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// API-key variables are withheld so the CLIs use their own subscription login.
const API_KEY_VARS: [&str; 4] =
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "OPENAI_API_KEY", "CODEX_API_KEY"];

/// Starts the CLI as the leader of a new process group, with all three streams piped.
pub(crate) fn spawn(program: &OsStr, args: &[String], cwd: Option<&Path>) -> io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(args)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in API_KEY_VARS {
        command.env_remove(var);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.spawn()
}

/// Sends `signal` to every process in the group; a group that is already gone is fine.
pub(crate) fn signal_group(pgid: u32, signal: libc::c_int) -> io::Result<()> {
    // Group 0 is our own and -1 is every process we may signal: never either.
    assert!(pgid > 1, "refusing to signal process group {pgid}");
    let pgid = libc::pid_t::try_from(pgid).expect("a pid fits pid_t");
    // SAFETY: kill takes plain integers and touches no memory of ours.
    let rc = unsafe { libc::kill(-pgid, signal) };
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
