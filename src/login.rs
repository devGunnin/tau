//! The check that a CLI is on its subscription login before Tau starts a run on it.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::event::Status;
use crate::process;
use crate::spec::Engine;

/// The CLIs answer from local state in well under a second.
const CHECK_LIMIT: Duration = Duration::from_secs(30);
/// How often the check looks for the status command's exit and for a stop.
const TICK: Duration = Duration::from_millis(5);
/// A real report is a few hundred bytes; what a command prints beyond this is dropped.
const REPORT_BYTES: usize = 1 << 20;

/// Why no run was started.
#[derive(Debug)]
pub(crate) enum Denied {
    /// The CLI is not, or not provably, on its subscription login.
    Refused(String),
    /// The CLI could not be started at all, most often because it is not installed.
    NotStarted(io::Error),
    /// The run was cancelled or reached its time limit during the check.
    Stopped(Status, Option<String>),
}

struct Report {
    stdout: String,
    stderr: String,
    exit: ExitStatus,
}

/// Why following the status command ended without its report.
enum Halt {
    Stopped(Status),
    TimedOut,
    Io(io::Error),
}

impl From<io::Error> for Halt {
    fn from(err: io::Error) -> Halt {
        Halt::Io(err)
    }
}

/// Refuses the run unless the CLI reports its subscription login: an API key, a helper or
/// a cloud provider in the CLI's own configuration would bill the run elsewhere.
pub(crate) fn require_subscription(
    engine: Engine,
    program: &process::Program,
    cwd: Option<&Path>,
    stopped: &dyn Fn() -> Option<Status>,
) -> Result<(), Denied> {
    let args = match engine {
        Engine::ClaudeCode => ["auth", "status"],
        Engine::Codex => ["login", "status"],
        Engine::Agy => ["login", "--status"],
    };
    let asked = format!("`{} {}`", engine.program(), args.join(" "));
    let refused = |problem: String| {
        let rule = "Tau runs a CLI on its subscription login only";
        Denied::Refused(format!("{asked} {problem}: {rule}"))
    };
    let report = match status_report(program, args, cwd, stopped)? {
        Ok(report) => report,
        Err(problem) => return Err(refused(problem)),
    };
    let problem = match engine {
        _ if !report.exit.success() => Some(format!("failed ({})", report.exit)),
        Engine::ClaudeCode => claude_problem(&report.stdout),
        Engine::Codex => codex_problem(&report.stdout, &report.stderr),
        Engine::Agy => agy_problem(&report.stdout),
    };
    problem.map_or(Ok(()), |problem| Err(refused(problem)))
}

/// Names only the method and provider: the report also holds the account's details.
fn claude_problem(stdout: &str) -> Option<String> {
    let status: Value = serde_json::from_str(stdout).unwrap_or(Value::Null);
    if status["loggedIn"].as_bool() != Some(true) {
        return Some("reports no login".into());
    }
    let method = status["authMethod"].as_str().unwrap_or("unknown");
    let provider = status["apiProvider"].as_str().unwrap_or("unknown");
    let on_subscription = matches!(method, "claude.ai" | "oauth_token") && provider == "firstParty";
    (!on_subscription).then(|| format!("reports login {method} on provider {provider}"))
}

/// Says nothing of the report itself: for an API-key login it shows part of the key.
fn codex_problem(stdout: &str, stderr: &str) -> Option<String> {
    let on_subscription =
        [stdout, stderr].iter().any(|text| text.contains("Logged in using ChatGPT"));
    (!on_subscription).then(|| "does not report a ChatGPT login".to_string())
}

/// Says nothing of the report itself: it names the account.
fn agy_problem(stdout: &str) -> Option<String> {
    let on_subscription = stdout.lines().any(|line| {
        line.starts_with("Signed in as ") && line.trim_end().ends_with(" (Google OAuth).")
    });
    (!on_subscription).then(|| "does not report a Google OAuth login".to_string())
}

/// Runs the CLI's own status command. The inner error says why it gave no usable report.
fn status_report(
    program: &process::Program,
    args: [&str; 2],
    cwd: Option<&Path>,
    stopped: &dyn Fn() -> Option<Status>,
) -> Result<Result<Report, String>, Denied> {
    let mut launch =
        process::spawn(program, &args, cwd, None, Stdio::null()).map_err(Denied::NotStarted)?;
    let halt = match follow(&mut launch.child, stopped) {
        Ok(report) => {
            launch.wait().map_err(Denied::NotStarted)?;
            return Ok(Ok(report));
        }
        Err(halt) => halt,
    };
    let cleanup = launch
        .force_stop(process::SUPERVISOR_GRACE)
        .err()
        .map(|err| format!("stopping login check: {err}"));
    let problem = match halt {
        Halt::Stopped(status) => return Err(Denied::Stopped(status, cleanup)),
        Halt::TimedOut => format!("gave no answer in {CHECK_LIMIT:?}"),
        Halt::Io(err) => format!("could not be followed: {err}"),
    };
    Ok(Err(match cleanup {
        Some(detail) => format!("{problem}; {detail}"),
        None => problem,
    }))
}

/// Collects the command's output until it exits, without ever blocking on its pipes: a
/// process it left behind may hold them open, and a full pipe would block the command.
fn follow(child: &mut Child, stopped: &dyn Fn() -> Option<Status>) -> Result<Report, Halt> {
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let mut streams =
        [Some(File::from(OwnedFd::from(stdout))), Some(File::from(OwnedFd::from(stderr)))];
    let mut texts = [Vec::new(), Vec::new()];
    let deadline = Instant::now() + CHECK_LIMIT;
    let exit = loop {
        if let Some(status) = stopped() {
            return Err(Halt::Stopped(status));
        }
        if Instant::now() >= deadline {
            return Err(Halt::TimedOut);
        }
        // The exit is looked at before the pipes, so all that was written before it is read.
        let exited = child.try_wait()?;
        let patience = if exited.is_some() { Duration::ZERO } else { TICK };
        let descriptors = [0, 1].map(|index| streams[index].as_ref().map(AsRawFd::as_raw_fd));
        let ready = match process::readable_within(descriptors, patience) {
            Ok(ready) => ready,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        for index in 0..2 {
            if ready[index] {
                read_some(&mut streams[index], &mut texts[index])?;
            }
        }
        if let (Some(exit), [false, false]) = (exited, ready) {
            break exit;
        }
    };
    let [stdout, stderr] = texts.map(|text| String::from_utf8_lossy(&text).into_owned());
    Ok(Report { stdout, stderr, exit })
}

/// Reads once from a stream that is ready; a stream at its end is closed and forgotten.
fn read_some(stream: &mut Option<File>, text: &mut Vec<u8>) -> io::Result<()> {
    let Some(file) = stream else {
        return Ok(());
    };
    let mut chunk = [0u8; 8192];
    match file.read(&mut chunk) {
        Ok(0) => *stream = None,
        Ok(read) => {
            let room = REPORT_BYTES.saturating_sub(text.len());
            text.extend_from_slice(&chunk[..read.min(room)]);
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
        Err(err) => return Err(err),
    }
    assert!(text.len() <= REPORT_BYTES, "the kept report is bounded");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_must_be_logged_in_on_claude_ai_or_a_setup_token_and_first_party() {
        let ok = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#;
        assert_eq!(claude_problem(ok), None);
        let token = r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#;
        assert_eq!(claude_problem(token), None);
        let token_cloud = r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"bedrock"}"#;
        assert!(claude_problem(token_cloud).is_some());
        let token_out =
            r#"{"loggedIn":false,"authMethod":"oauth_token","apiProvider":"firstParty"}"#;
        assert_eq!(claude_problem(token_out).as_deref(), Some("reports no login"));
        let out = r#"{"loggedIn":false,"authMethod":"claude.ai","apiProvider":"firstParty"}"#;
        assert_eq!(claude_problem(out).as_deref(), Some("reports no login"));
        let key = r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","email":"a@b.c"}"#;
        let problem = claude_problem(key).unwrap();
        assert_eq!(problem, "reports login api_key on provider firstParty");
        let helper =
            r#"{"loggedIn":true,"authMethod":"api_key_helper","apiProvider":"firstParty"}"#;
        assert_eq!(
            claude_problem(helper).as_deref(),
            Some("reports login api_key_helper on provider firstParty")
        );
        let cloud = r#"{"loggedIn":true,"authMethod":"third_party","apiProvider":"bedrock"}"#;
        assert!(claude_problem(cloud).unwrap().ends_with("third_party on provider bedrock"));
        assert_eq!(claude_problem("not json").as_deref(), Some("reports no login"));
    }

    #[test]
    fn codex_must_be_on_chatgpt_and_the_key_is_never_quoted() {
        assert_eq!(codex_problem("", "Logged in using ChatGPT\n"), None);
        assert_eq!(codex_problem("Logged in using ChatGPT\n", "warning: x\n"), None);
        let problem = codex_problem("", "Logged in using an API key - sk-proj-***abc").unwrap();
        assert!(!problem.contains("sk-"), "{problem}");
        assert!(codex_problem("Not logged in", "").is_some());
    }

    #[test]
    fn agy_must_be_on_google_oauth_and_the_account_is_never_quoted() {
        assert_eq!(agy_problem("Signed in as a@b.c (Google OAuth).\n"), None);
        let problem = agy_problem("Signed in as a@b.c (API key).\n").unwrap();
        assert!(!problem.contains("a@b.c"), "{problem}");
        assert!(agy_problem("Not signed in.\n").is_some());
        assert!(agy_problem("note: Signed in as a@b.c (Google OAuth).").is_some());
    }
}
