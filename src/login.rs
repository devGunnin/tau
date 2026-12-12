//! The check that a CLI is on its subscription login before Pneuma starts a run on it.

use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::process;
use crate::spec::{Engine, Error};

/// The CLIs answer from local state in well under a second.
const CHECK_LIMIT: Duration = Duration::from_secs(30);

/// Refuses the run unless the CLI reports its subscription login: an API key, a helper or
/// a cloud provider in the CLI's own configuration would bill the run elsewhere.
pub(crate) fn require_subscription(
    engine: Engine,
    program: &Path,
    cwd: Option<&Path>,
) -> Result<(), Error> {
    let (args, problem): (_, fn(&str) -> Option<String>) = match engine {
        Engine::ClaudeCode => (["auth", "status"], claude_problem),
        Engine::Codex => (["login", "status"], codex_problem),
    };
    let report = status_report(program, args, cwd)?;
    match problem(&report) {
        None => Ok(()),
        Some(problem) => Err(Error::Refused(format!(
            "{problem}: Pneuma runs a CLI on its subscription login only"
        ))),
    }
}

/// Names only the method and provider: the report also holds the account's details.
fn claude_problem(report: &str) -> Option<String> {
    let status: Value = serde_json::from_str(report).unwrap_or(Value::Null);
    let method = status["authMethod"].as_str().unwrap_or("unknown");
    let provider = status["apiProvider"].as_str().unwrap_or("unknown");
    let on_subscription = method == "claude.ai" && provider == "firstParty";
    (!on_subscription)
        .then(|| format!("`claude auth status` reports login {method} on provider {provider}"))
}

/// Says nothing of the report itself: for an API-key login it shows part of the key.
fn codex_problem(report: &str) -> Option<String> {
    let on_subscription = report.contains("Logged in using ChatGPT");
    (!on_subscription).then(|| "`codex login status` does not report a ChatGPT login".to_string())
}

/// What the CLI's own status command prints, on stdout and stderr together.
fn status_report(program: &Path, args: [&str; 2], cwd: Option<&Path>) -> Result<String, Error> {
    let spawn_error = |source| Error::Spawn { program: program.into(), source };
    let mut child = process::command(program.as_os_str(), cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    let deadline = Instant::now() + CHECK_LIMIT;
    while child.try_wait().map_err(spawn_error)?.is_none() {
        if Instant::now() >= deadline {
            child.kill().and_then(|()| child.wait()).map_err(spawn_error)?;
            let asked = format!("`{} {}`", program.display(), args.join(" "));
            return Err(Error::Refused(format!("{asked} gave no answer in {CHECK_LIMIT:?}")));
        }
        thread::sleep(Duration::from_millis(2));
    }
    let mut report = Vec::new();
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    stdout.chain(stderr).read_to_end(&mut report).map_err(spawn_error)?;
    Ok(String::from_utf8_lossy(&report).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_must_be_on_claude_ai_and_first_party() {
        let ok = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#;
        assert_eq!(claude_problem(ok), None);
        let key = r#"{"authMethod":"api_key","apiProvider":"firstParty","email":"a@b.c"}"#;
        let problem = claude_problem(key).unwrap();
        assert_eq!(problem, "`claude auth status` reports login api_key on provider firstParty");
        let cloud = r#"{"authMethod":"third_party","apiProvider":"bedrock"}"#;
        assert!(claude_problem(cloud).unwrap().ends_with("third_party on provider bedrock"));
        assert!(claude_problem("not json").unwrap().contains("login unknown"));
    }

    #[test]
    fn codex_must_be_on_chatgpt_and_the_key_is_never_quoted() {
        assert_eq!(codex_problem("Logged in using ChatGPT\n"), None);
        let problem = codex_problem("Logged in using an API key - sk-proj-***abc").unwrap();
        assert!(!problem.contains("sk-"), "{problem}");
        assert!(codex_problem("Not logged in").is_some());
    }
}
