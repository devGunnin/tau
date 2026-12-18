use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The instruction added to a new session, before any bus help or caller text.
pub const PREAMBLE: &str = "Work unattended and finish with a short report.";

const BUS_HELP: &str = "Optional tau commands (PATH=\"$TAU_PATH\")\n\
models | run [--detach [--after ID,ID]] --engine E --model M --effort L 'task'\n\
peers | wait ID | cancel ID | send ID|parent 'text' | inbox [--wait]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    ClaudeCode,
    Codex,
    Agy,
}

impl Engine {
    pub fn parse(name: &str) -> Option<Engine> {
        match name {
            "claude-code" | "claude" => Some(Engine::ClaudeCode),
            "codex" => Some(Engine::Codex),
            "agy" => Some(Engine::Agy),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Engine::ClaudeCode => "claude-code",
            Engine::Codex => "codex",
            Engine::Agy => "agy",
        }
    }

    /// The CLI binary looked up on `PATH` unless `RunSpec::program` names another.
    pub fn program(self) -> &'static str {
        match self {
            Engine::ClaudeCode => "claude",
            Engine::Codex => "codex",
            Engine::Agy => "agy",
        }
    }
}

/// Environment of a CLI launched on a Tau bus.
#[derive(Debug, Clone)]
pub struct Lineage {
    pub bus: String,
    pub id: String,
    pub parent: Option<String>,
    pub depth: u64,
    pub max_depth: Option<u64>,
}

/// One run of one CLI. Only `engine` and `prompt` are required.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSpec {
    pub engine: Engine,
    pub prompt: String,
    /// Passed to the CLI as is; `None` takes the CLI's own default.
    pub model: Option<String>,
    /// Reasoning effort, passed to the CLI as is.
    pub effort: Option<String>,
    /// Where the agent works. `start` resolves relative paths before spawning the run.
    pub cwd: Option<PathBuf>,
    /// A `Done::session` to continue. Claude Code finds it only from the same `cwd`.
    pub resume: Option<String>,
    /// The process tree is stopped and the run ends `timed_out` after this long.
    pub time_limit: Option<Duration>,
    /// Caller text added to the system prompt (Claude Code) or put before the prompt (others).
    pub extra_system: Option<String>,
    /// The CLI binary to run instead of the one on `PATH`.
    #[serde(skip)]
    pub program: Option<PathBuf>,
    #[serde(skip)]
    pub lineage: Option<Lineage>,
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
            lineage: None,
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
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

    /// Text sent beside the prompt: Tau's preamble on a new session, then the caller's.
    pub(crate) fn system_text(&self) -> Option<String> {
        let extra = self.extra_system.as_deref().filter(|text| !text.trim().is_empty());
        if self.resume.is_some() {
            return extra.map(str::to_owned);
        }
        let mut text = PREAMBLE.to_owned();
        if self.lineage.is_some() {
            text.push('\n');
            text.push_str(BUS_HELP);
        }
        if let Some(extra) = extra {
            text.push_str("\n\n");
            text.push_str(extra);
        }
        Some(text)
    }

    /// For CLIs without a system-prompt flag: the system text goes in front of the prompt.
    pub(crate) fn prompt_with_system(&self) -> String {
        match self.system_text() {
            Some(system) => format!("{system}\n\n{}", self.prompt),
            None => self.prompt.clone(),
        }
    }
}

/// A value that becomes a CLI argument must not read as a flag or carry control characters.
fn check_flag_value(name: &str, value: Option<&str>) -> Result<(), Error> {
    let Some(value) = value else { return Ok(()) };
    let reason = if value.trim().is_empty() {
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
    /// Tau cannot run in this process: it ignores SIGCHLD, so a CLI's process group
    /// could not be held.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid(message) => write!(f, "invalid run: {message}"),
            Error::Refused(reason) => write!(f, "refused to run: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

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
        spec.cwd = Some("/no/such/tau/dir".into());
        assert_eq!(invalid(&spec), "cwd /no/such/tau/dir is not a directory");
    }

    #[test]
    fn preamble_is_sent_once_per_session_and_stays_small() {
        let mut spec = RunSpec::new(Engine::ClaudeCode, "hi");
        assert_eq!(spec.system_text().as_deref(), Some(PREAMBLE));
        spec.extra_system = Some("Be terse.".into());
        assert_eq!(spec.system_text(), Some(format!("{PREAMBLE}\n\nBe terse.")));
        spec.lineage = Some(Lineage {
            bus: "http://localhost/#test".into(),
            id: "run".into(),
            parent: None,
            depth: 0,
            max_depth: None,
        });
        assert_eq!(spec.system_text(), Some(format!("{PREAMBLE}\n{BUS_HELP}\n\nBe terse.")));
        assert!(PREAMBLE.len() + BUS_HELP.len() < 240);
        spec.resume = Some("abc".into());
        assert_eq!(spec.system_text().as_deref(), Some("Be terse."));
        spec.extra_system = None;
        assert_eq!(spec.system_text(), None);
    }
}
