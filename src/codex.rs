//! Codex: the `codex exec` command line and its `--json` output.

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::claude::shorten;
use crate::event::{Event, Tokens};
use crate::run::{Parser, Verdict};
use crate::spec::RunSpec;

/// Arguments for a headless run; `-` makes Codex read the prompt from stdin.
pub(crate) fn args(spec: &RunSpec) -> Vec<String> {
    let mut args = vec!["exec".to_string()];
    if spec.resume.is_some() {
        args.push("resume".into());
    }
    // The built-in provider is named so that a configured one cannot bill the run elsewhere.
    let fixed = [
        "--json",
        "--dangerously-bypass-approvals-and-sandbox",
        "--skip-git-repo-check",
        "-c",
        "model_provider=\"openai\"",
        "-c",
        "features.multi_agent=false",
        "-c",
        "features.multi_agent_v2=false",
    ];
    args.extend(fixed.map(String::from));
    if let Some(model) = &spec.model {
        args.extend(["-m".into(), model.clone()]);
    }
    if let Some(effort) = &spec.effort {
        debug_assert!(!effort.contains('"'), "an unvalidated effort would break out of its quotes");
        args.extend(["-c".into(), format!("model_reasoning_effort=\"{effort}\"")]);
    }
    args.extend(spec.resume.clone());
    args.push("-".into());
    args
}

/// Codex has no system-prompt flag, so the system text goes in front of the prompt.
pub(crate) fn stdin_text(spec: &RunSpec) -> String {
    match spec.system_text() {
        Some(system) => format!("{system}\n\n{}", spec.prompt),
        None => spec.prompt.clone(),
    }
}

/// A parser for this run, and a warning when a resumed session's earlier usage is unknown.
pub(crate) fn parser(spec: &RunSpec) -> (Codex, Option<String>) {
    let Some(session) = spec.resume.as_deref() else {
        return (Codex::default(), None);
    };
    match session_total(session) {
        Ok(baseline) => (Codex { baseline, ..Codex::default() }, None),
        Err(problem) => {
            let warning = format!("{problem}: token counts include the session's earlier runs");
            (Codex::default(), Some(warning))
        }
    }
}

/// A session's lifetime usage, from the rollout file Codex keeps under its home.
fn session_total(session: &str) -> Result<Tokens, String> {
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")));
    let sessions = home.unwrap_or_default().join("sessions");
    let problem = match recorded_total(&sessions, session) {
        Ok(Some(total)) => return Ok(total),
        Ok(None) => "was not found".to_string(),
        Err(err) => format!("could not be read ({err})"),
    };
    Err(format!("the record of codex session {session} under {} {problem}", sessions.display()))
}

fn recorded_total(sessions: &Path, session: &str) -> io::Result<Option<Tokens>> {
    const DATE_DIRS: u8 = 3;
    let Some(rollout) = find_rollout(sessions, &format!("-{session}.jsonl"), DATE_DIRS)? else {
        return Ok(None);
    };
    let mut total = Tokens::default();
    for line in BufReader::new(File::open(rollout)?).lines() {
        let line = line?;
        if !line.contains("\"token_count\"") {
            continue;
        }
        let record: Value = serde_json::from_str(&line)?;
        let usage = &record["payload"]["info"]["total_token_usage"];
        if usage.is_object() {
            total = tokens_of(usage);
        }
    }
    Ok(Some(total))
}

/// Looks for `sessions/YYYY/MM/DD/rollout-<time>-<session>.jsonl`.
fn find_rollout(dir: &Path, suffix: &str, depth: u8) -> io::Result<Option<PathBuf>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if depth == 0 {
                continue;
            }
            if let Some(found) = find_rollout(&entry.path(), suffix, depth - 1)? {
                return Ok(Some(found));
            }
        } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(suffix) {
            // Regular files only: opening a pipe or a link by that name could block or stray.
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Codex counts cached tokens inside `input_tokens`; Pneuma's fields are disjoint.
fn tokens_of(usage: &Value) -> Tokens {
    let count = |key: &str| usage[key].as_u64().unwrap_or(0);
    let cache_read = count("cached_input_tokens");
    let cache_write = count("cache_write_input_tokens");
    Tokens {
        input: count("input_tokens").saturating_sub(cache_read + cache_write),
        output: count("output_tokens"),
        cache_read,
        cache_write,
    }
}

#[derive(Default)]
pub(crate) struct Codex {
    /// Codex reports a session's lifetime usage; this is the part from before this run.
    baseline: Tokens,
    announced: HashSet<String>,
    usage_reported: bool,
    last_text: String,
    verdict: Option<Verdict>,
    /// The last `error` line: fatal only if no turn completes after it.
    error: Option<Verdict>,
}

impl Parser for Codex {
    fn feed(&mut self, line: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        let kind = line["type"].as_str().unwrap_or_default();
        match kind {
            "thread.started" => {
                let id = line["thread_id"].as_str().filter(|id| !id.is_empty());
                events.extend(id.map(|id| Event::Session { id: id.into() }));
            }
            "item.started" | "item.completed" => {
                self.item(&line["item"], kind == "item.completed", &mut events);
            }
            "turn.completed" => {
                let tokens = tokens_of(&line["usage"]).saturating_sub(&self.baseline);
                events.push(Event::Usage { tokens, cost_usd: None });
                self.usage_reported = true;
                self.verdict = Some(Ok(self.last_text.clone()));
            }
            "turn.failed" => self.verdict = Some(Err(message_of(&line["error"]))),
            "error" => self.error = Some(Err(message_of(line))),
            _ => {}
        }
        events
    }

    fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref().or(self.error.as_ref())
    }

    /// Codex prints usage only when a turn completes; its session record has the rest.
    fn late_usage(&self, session: Option<&str>) -> Result<Option<Tokens>, String> {
        let Some(session) = session.filter(|_| !self.usage_reported) else {
            return Ok(None);
        };
        let total = session_total(session)
            .map_err(|problem| format!("{problem}: this unfinished run's tokens are unknown"))?;
        Ok(Some(total.saturating_sub(&self.baseline)))
    }
}

impl Codex {
    fn item(&mut self, item: &Value, completed: bool, events: &mut Vec<Event>) {
        let kind = item["type"].as_str().unwrap_or_default();
        match kind {
            "agent_message" if completed => {
                self.last_text = item["text"].as_str().unwrap_or_default().into();
                events.push(Event::Text { text: self.last_text.clone() });
            }
            "agent_message" | "reasoning" | "todo_list" | "error" | "" => {}
            _ => {
                // Announced once: some items report a start and an end, some only an end.
                let id = item["id"].as_str().unwrap_or_default();
                if self.announced.insert(id.into()) {
                    events.push(Event::Tool { name: kind.into(), summary: summarize(item) });
                }
            }
        }
    }
}

fn message_of(error: &Value) -> String {
    error["message"].as_str().map_or_else(|| error.to_string(), str::to_owned)
}

fn summarize(item: &Value) -> String {
    let changed_paths = || {
        let changes = item["changes"].as_array()?;
        let paths: Vec<&str> = changes.iter().filter_map(|c| c["path"].as_str()).collect();
        Some(paths.join(", "))
    };
    let text = ["command", "query", "tool"]
        .iter()
        .find_map(|key| item[*key].as_str())
        .map(str::to_owned)
        .or_else(changed_paths);
    shorten(&text.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::spec::{Engine, PREAMBLE};

    #[test]
    fn builds_bypass_args_for_new_and_resumed_sessions() {
        let mut spec = RunSpec::new(Engine::Codex, "do it");
        let bypass = "--dangerously-bypass-approvals-and-sandbox";
        let provider = "model_provider=\"openai\"";
        let fresh = [
            "exec",
            "--json",
            bypass,
            "--skip-git-repo-check",
            "-c",
            provider,
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.multi_agent_v2=false",
            "-",
        ];
        assert_eq!(args(&spec), fresh);
        assert_eq!(stdin_text(&spec), format!("{PREAMBLE}\n\ndo it"));

        spec.model = Some("gpt-x".into());
        spec.effort = Some("high".into());
        spec.resume = Some("thread-9".into());
        let resumed = args(&spec);
        assert_eq!(resumed[..2], ["exec", "resume"]);
        assert_eq!(
            resumed[11..],
            ["-m", "gpt-x", "-c", "model_reasoning_effort=\"high\"", "thread-9", "-"]
        );
        assert_eq!(stdin_text(&spec), "do it");
    }

    #[test]
    fn reads_session_text_tools_and_usage() {
        let mut parser = Codex::default();
        let started = parser.feed(&json!({"type": "thread.started", "thread_id": "t1"}));
        assert_eq!(started, [Event::Session { id: "t1".into() }]);

        let command = json!({"id": "item_1", "type": "command_execution", "command": "ls"});
        let tool = parser.feed(&json!({"type": "item.started", "item": command}));
        assert_eq!(tool, [Event::Tool { name: "command_execution".into(), summary: "ls".into() }]);
        assert!(parser.feed(&json!({"type": "item.completed", "item": command})).is_empty());

        let patch = json!({"id": "item_2", "type": "file_change",
            "changes": [{"path": "a.rs", "kind": "update"}, {"path": "b.rs", "kind": "add"}]});
        let change = parser.feed(&json!({"type": "item.completed", "item": patch}));
        let expected = Event::Tool { name: "file_change".into(), summary: "a.rs, b.rs".into() };
        assert_eq!(change, [expected]);

        let message = json!({"id": "item_3", "type": "agent_message", "text": "done"});
        parser.feed(&json!({"type": "item.completed", "item": message}));
        assert!(parser.verdict().is_none());
        let usage = json!({"input_tokens": 30025, "cached_input_tokens": 26368,
            "cache_write_input_tokens": 0, "output_tokens": 45});
        let end = parser.feed(&json!({"type": "turn.completed", "usage": usage}));
        let tokens = Tokens { input: 3657, output: 45, cache_read: 26368, cache_write: 0 };
        assert_eq!(end, [Event::Usage { tokens, cost_usd: None }]);
        assert_eq!(parser.verdict(), Some(&Ok("done".to_string())));
    }

    #[test]
    fn an_error_is_fatal_only_when_no_turn_completes() {
        let mut parser = Codex::default();
        parser.feed(&json!({"type": "error", "message": "reconnecting"}));
        assert_eq!(parser.verdict(), Some(&Err("reconnecting".to_string())));
        parser.feed(&json!({"type": "turn.completed", "usage": {}}));
        assert_eq!(parser.verdict(), Some(&Ok(String::new())));
        parser.feed(&json!({"type": "turn.failed", "error": {"message": "usage limit"}}));
        assert_eq!(parser.verdict(), Some(&Err("usage limit".to_string())));
    }

    #[test]
    fn resumed_usage_is_reported_without_the_earlier_runs() {
        let root = env::temp_dir().join(format!("pneuma-codex-baseline-{}", std::process::id()));
        let day = root.join("2026/12/13");
        fs::create_dir_all(&day).unwrap();
        let record = |input: u64, output: u64| {
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": input, "cached_input_tokens": 100,
                                      "output_tokens": output}}}})
        };
        let lines = [json!({"type": "session_meta"}), record(500, 5), record(1100, 45)];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(day.join("rollout-2026-12-13T00-00-00-abc.jsonl"), text).unwrap();

        assert_eq!(recorded_total(&root, "missing").unwrap(), None);
        let baseline = recorded_total(&root, "abc").unwrap().unwrap();
        assert_eq!(baseline, Tokens { input: 1000, output: 45, cache_read: 100, cache_write: 0 });

        let mut parser = Codex { baseline, ..Codex::default() };
        let usage = json!({"input_tokens": 1600, "cached_input_tokens": 400, "output_tokens": 50});
        let end = parser.feed(&json!({"type": "turn.completed", "usage": usage}));
        let tokens = Tokens { input: 200, output: 5, cache_read: 300, cache_write: 0 };
        assert_eq!(end, [Event::Usage { tokens, cost_usd: None }]);
        fs::remove_dir_all(&root).unwrap();
    }
}
