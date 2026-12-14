//! Private pipe inherited by the supervisor and closed across engine exec.

use std::io::{self, PipeReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};

use super::set_nonblocking;

pub(super) const ERROR_BYTES: usize = 4096; // Linux PIPE_BUF: the supervisor writes at most one atomic message.

/// Returns a cleanup warning when the supervisor confirmed the CLI's status but not its cleanup.
pub(super) fn check_supervisor(
    errors: &mut PipeReader,
    exit: ExitStatus,
) -> io::Result<Option<String>> {
    let mut buf = [0; ERROR_BYTES + 1];
    let report = read_supervisor_report(errors, &mut buf)?;
    match report {
        // An early stop can arrive before the supervisor installs its handlers.
        "" if matches!(exit.signal(), Some(libc::SIGUSR1 | libc::SIGTERM)) => Ok(None),
        "\0" if exit.code().is_some() => Ok(None),
        detail if exit.code().is_some() && detail.starts_with('\0') => {
            Ok(Some(format!("CLI supervisor: {}", &detail[1..])))
        }
        "" | "\0" => Err(io::Error::other(format!(
            "CLI supervisor ended with {exit} without confirming cleanup"
        ))),
        detail if exit.code() == Some(125) => {
            Err(io::Error::other(format!("CLI supervisor: {detail}")))
        }
        detail => Err(io::Error::other(format!(
            "CLI supervisor reported an error with unexpected {exit}: {detail}"
        ))),
    }
}

pub(super) fn read_supervisor_report<'a>(
    errors: &mut PipeReader,
    buf: &'a mut [u8; ERROR_BYTES + 1],
) -> io::Result<&'a str> {
    let size = loop {
        match errors.read(buf) {
            Ok(size) => break size,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            // Another concurrent fork may briefly hold a CLOEXEC writer, even after our wait.
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break 0,
            Err(err) => return Err(io::Error::other(format!("read CLI supervisor error: {err}"))),
        }
    };
    if size > ERROR_BYTES {
        return Err(io::Error::other("oversized CLI supervisor error"));
    }
    std::str::from_utf8(&buf[..size])
        .map_err(|_| io::Error::other("invalid UTF-8 in CLI supervisor error"))
}

/// Only the child clears CLOEXEC, and only for the write end named in its private arguments.
pub(super) fn wrapper(supervisor: &Path, program: &Path) -> io::Result<(Command, PipeReader)> {
    let (errors, writer) = io::pipe()?;
    set_nonblocking(errors.as_raw_fd())?;
    let writer = if writer.as_raw_fd() < 3 { writer.try_clone()? } else { writer };
    let fd = writer.as_raw_fd();
    assert!(fd >= 3);
    assert_ne!(errors.as_raw_fd(), fd);
    let mut command = Command::new(supervisor);
    command.arg("__reap").arg(fd.to_string()).arg(std::process::id().to_string()).arg(program);
    // SAFETY: the closure owns the writer until spawn completes. fcntl is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((command, errors))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn supervisor_reports_are_bounded_and_independent_of_engine_status() {
        let check = |code, message: &[u8]| {
            let (mut read, mut write) = io::pipe().unwrap();
            write.write_all(message).unwrap();
            drop(write);
            check_supervisor(&mut read, ExitStatus::from_raw(code << 8))
        };
        assert!(check(125, b"").unwrap_err().to_string().contains("without confirming cleanup"));
        assert_eq!(check(125, b"\0").unwrap(), None);
        assert_eq!(check(127, b"\0").unwrap(), None);
        let warning = check(0, b"\0cleanup failed").unwrap().unwrap();
        assert_eq!(warning, "CLI supervisor: cleanup failed");
        assert!(check(125, b"cleanup failed").unwrap_err().to_string().contains("cleanup failed"));
        assert!(check(0, b"cleanup failed").unwrap_err().to_string().contains("unexpected"));
        assert!(check(125, &[0xff]).unwrap_err().to_string().contains("UTF-8"));
        assert!(
            check(125, &[b'x'; ERROR_BYTES])
                .unwrap_err()
                .to_string()
                .ends_with(&"x".repeat(ERROR_BYTES))
        );
    }
}
