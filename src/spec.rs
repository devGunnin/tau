use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// The only text Pneuma itself adds to a prompt, and only when a session starts.
pub const PREAMBLE: &str = "You are running unattended: nobody can answer questions during this run. \
Decide for yourself, do the work, and end with a short report of what you did and what is left open.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    ClaudeCode,
    Codex,
}

impl Engine {
    pub fn parse(name: &str) -> Option<Engine> {
        match name {
            "claude-code" | "claude" => Some(Engine::ClaudeCode),
            "codex" => Some(Engine::Codex),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Engine::ClaudeCode => "claude-code",
            Engine::Codex => "codex",
        }
    }

    /// The CLI binary looked up on `PATH` unless `RunSpec::program` names another.
    pub fn program(self) -> &'static str {
        match self {
            Engine::ClaudeCode => "claude",
            Engine::Codex => "codex",
        }
    }
}

/// One run of one CLI. Only `engine` and `prompt` are required.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub engine: Engine,
    pub prompt: String,
    /// Passed to the CLI as is; `None` takes the CLI's own default.
    pub model: Option<String>,
    /// Reasoning effort, passed to the CLI as is.
    pub effort: Option<String>,
    /// Where the agent works. The run is not sandboxed: this is the caller's lever.
    pub cwd: Option<PathBuf>,
    /// A `Done::session` to continue. Claude Code finds it only from the same `cwd`.
    pub resume: Option<String>,
    /// The process tree is stopped and the run ends `timed_out` after this long.
    pub time_limit: Option<Duration>,
    /// Caller text added to the system prompt (Claude Code) or put before the prompt (Codex).
    pub extra_system: Option<String>,
    /// The CLI binary to run instead of the one on `PATH`.
    pub program: Option<PathBuf>,
}

impl RunSpec {
    pub fn new(engine: Engine, prompt: impl Into<String>) -> RunSpec {
        RunSpec {
            engine,
            prompt: prompt.into(),
            model: None,
            effort: None,
            cwd: None,
            resume: None,
            time_limit: None,
            extra_system: None,
            program: None,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.prompt.trim().is_empty() {
            return Err(Error::Invalid("the prompt is empty".into()));
        }
        check_flag_value("model", self.model.as_deref())?;
        check_flag_value("resume", self.resume.as_deref())?;
        check_flag_value("effort", self.effort.as_deref())?;
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if self.effort.as_deref().is_some_and(|e| !e.chars().all(is_word)) {
            return Err(Error::Invalid("effort must be a single word".into()));
        }
        if self.time_limit.is_some_and(|limit| limit.is_zero()) {
            return Err(Error::Invalid("the time limit must be above zero".into()));
        }
        if let Some(cwd) = self.cwd.as_deref().filter(|cwd| !cwd.is_dir()) {
            let message = format!("cwd {} is not a directory", cwd.display());
            return Err(Error::Invalid(message));
        }
        Ok(())
    }

    /// Text sent beside the prompt: Pneuma's preamble on a new session, then the caller's.
    pub(crate) fn system_text(&self) -> Option<String> {
        let preamble = self.resume.is_none().then_some(PREAMBLE);
        let parts: Vec<&str> = preamble
            .into_iter()
            .chain(self.extra_system.as_deref())
            .filter(|part| !part.trim().is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }
}

/// A value that becomes a CLI argument must not read as a flag or carry control characters.
fn check_flag_value(name: &str, value: Option<&str>) -> Result<(), Error> {
    let Some(value) = value else { return Ok(()) };
    let reason = if value.is_empty() {
        "is empty"
    } else if value.starts_with('-') {
        "starts with '-'"
    } else if value.chars().any(char::is_control) {
        "has a control character"
    } else {
        return Ok(());
    };
    Err(Error::Invalid(format!("{name} {reason}")))
}

#[derive(Debug)]
pub enum Error {
    /// The `RunSpec` cannot be run as given.
    Invalid(String),
    /// The CLI could not be started, most often because it is not installed.
    Spawn { program: PathBuf, source: io::Error },
    /// Pneuma will not run here: the CLI is not on its subscription login, or this process
    /// ignores SIGCHLD and so could not keep hold of the CLI's process group.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid(message) => write!(f, "invalid run: {message}"),
            Error::Refused(reason) => write!(f, "refused to run: {reason}"),
            Error::Spawn { program, source } => {
                write!(f, "could not start {}: {source}", program.display())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Invalid(_) | Error::Refused(_) => None,
            Error::Spawn { source, .. } => Some(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid(spec: &RunSpec) -> String {
        match spec.validate() {
            Err(Error::Invalid(message)) => message,
            other => panic!("expected an invalid spec, got {other:?}"),
        }
    }

    #[test]
    fn rejects_values_that_would_read_as_flags() {
        let mut spec = RunSpec::new(Engine::Codex, "hi");
        assert!(spec.validate().is_ok());
        spec.model = Some("--dangerous".into());
        assert_eq!(invalid(&spec), "model starts with '-'");
        spec.model = Some("gpt".into());
        spec.effort = Some("high\" x=\"1".into());
        assert_eq!(invalid(&spec), "effort must be a single word");
        spec.effort = None;
        spec.resume = Some(String::new());
        assert_eq!(invalid(&spec), "resume is empty");
    }

    #[test]
    fn rejects_empty_prompt_zero_limit_and_missing_cwd() {
        assert_eq!(invalid(&RunSpec::new(Engine::Codex, "  \n")), "the prompt is empty");
        let mut spec = RunSpec::new(Engine::Codex, "hi");
        spec.time_limit = Some(Duration::ZERO);
        assert_eq!(invalid(&spec), "the time limit must be above zero");
        spec.time_limit = None;
        spec.cwd = Some("/no/such/pneuma/dir".into());
        assert_eq!(invalid(&spec), "cwd /no/such/pneuma/dir is not a directory");
    }

    #[test]
    fn preamble_is_sent_once_per_session_and_stays_small() {
        let mut spec = RunSpec::new(Engine::ClaudeCode, "hi");
        assert_eq!(spec.system_text().as_deref(), Some(PREAMBLE));
        spec.extra_system = Some("Be terse.".into());
        assert_eq!(spec.system_text(), Some(format!("{PREAMBLE}\n\nBe terse.")));
        spec.resume = Some("abc".into());
        assert_eq!(spec.system_text().as_deref(), Some("Be terse."));
        spec.extra_system = None;
        assert_eq!(spec.system_text(), None);
        // The shared contract allows ~150 tokens; a word is at most ~2 tokens of plain English.
        assert!(PREAMBLE.split_whitespace().count() <= 50);
    }
}
