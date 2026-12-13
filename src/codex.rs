//! Codex: the `codex exec` command line and its `--json` output.

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::claude::{SUMMARY_CHARS, shorten};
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
    const DATE_DIRS: u8 = 3;
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")));
    let sessions = home.unwrap_or_default().join("sessions");
    let problem = |detail: &str| {
        format!("the record of codex session {session} under {} {detail}", sessions.display())
    };
    let unreadable = |err: io::Error| problem(&format!("could not be read ({err})"));
    let rollout = find_rollout(&sessions, &format!("-{session}.jsonl"), DATE_DIRS)
        .map_err(unreadable)?
        .ok_or_else(|| problem("was not found"))?;
    recorded_total(&rollout).map_err(unreadable)?.ok_or_else(|| problem("has no token counts"))
}

fn recorded_total(rollout: &Path) -> io::Result<Option<Tokens>> {
    const TAIL: u64 = 64 * 1024;
    let file = File::open(rollout)?;
    let length = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    if length > TAIL {
        // Snapshots are cumulative. Start on a line boundary near EOF and fall back
        // to the whole file when a long tool response buried the last snapshot.
        let offset = length - TAIL - 1;
        let position = reader.seek(SeekFrom::Start(offset))?;
        debug_assert_eq!(position, offset);
        reader.skip_until(b'\n')?;
        match read_snapshot(&mut reader) {
            Ok(Some(tokens)) => return Ok(Some(tokens)),
            Ok(None) => reader.rewind()?,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => reader.rewind()?,
            Err(error) => return Err(error),
        }
        debug_assert_eq!(reader.stream_position()?, 0);
    }
    read_snapshot(&mut reader)
}

fn read_snapshot(reader: &mut impl BufRead) -> io::Result<Option<Tokens>> {
    let mut total = None;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        debug_assert_eq!(read, line.len());
        if !line.contains("\"token_count\"") {
            continue;
        }
        let record: Value = match serde_json::from_str(&line) {
            Ok(record) => record,
            // Cancellation can interrupt the final write, leaving earlier records usable.
            Err(err) if err.is_eof() && !line.ends_with('\n') && total.is_some() => break,
            Err(err) => return Err(err.into()),
        };
        let payload = &record["payload"];
        if record["type"] != "event_msg" || payload["type"] != "token_count" {
            continue;
        }
        let usage = &payload["info"]["total_token_usage"];
        if let Some(usage) = tokens_of(usage) {
            total = Some(usage);
        }
    }
    Ok(total)
}

/// Looks for `sessions/YYYY/MM/DD/rollout-<time>-<session>.jsonl`.
fn find_rollout(dir: &Path, suffix: &str, depth: u8) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    for entry in entries {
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
fn tokens_of(usage: &Value) -> Option<Tokens> {
    let counts =
        ["input_tokens", "output_tokens", "cached_input_tokens", "cache_write_input_tokens"]
            .map(|key| usage[key].as_u64());
    if counts.iter().all(Option::is_none) {
        return None;
    }
    let [input, output, cache_read, cache_write] = counts.map(Option::unwrap_or_default);
    let input = input.saturating_sub(cache_read).saturating_sub(cache_write);
    Some(Tokens { input, output, cache_read, cache_write })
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
                if let Some(total) = tokens_of(&line["usage"]) {
                    let tokens = total.saturating_sub(&self.baseline);
                    events.push(Event::Usage { tokens, cost_usd: None });
                    self.usage_reported = true;
                }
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

    /// Use the session record when Codex did not print its usage.
    fn late_usage(&self, session: Option<&str>) -> Result<Option<Tokens>, String> {
        if self.usage_reported {
            return Ok(None);
        }
        let completed = matches!(self.verdict, Some(Ok(_)));
        let Some(session) = session else {
            return if completed {
                Err("codex reported neither usage nor a session ID: this run's tokens are unknown"
                    .into())
            } else {
                Ok(None)
            };
        };
        let run = if completed { "completed" } else { "unfinished" };
        let total = session_total(session)
            .map_err(|problem| format!("{problem}: this {run} run's tokens are unknown"))?;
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
    if let Some(text) = ["command", "query", "tool"].iter().find_map(|key| item[*key].as_str()) {
        return shorten(text);
    }
    let Some(changes) = item["changes"].as_array() else {
        return String::new();
    };
    let mut paths = changes.iter().filter_map(|change| change["path"].as_str());
    let first = paths.next().unwrap_or_default();
    let mut chars = first.chars().chain(paths.flat_map(|path| ", ".chars().chain(path.chars())));
    let mut summary: String = chars.by_ref().take(SUMMARY_CHARS).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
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
    fn a_completed_turn_without_counters_leaves_usage_for_the_rollout() {
        let mut parser = Codex::default();
        let end = parser.feed(&json!({"type": "turn.completed", "usage": {}}));
        assert_eq!(parser.verdict(), Some(&Ok(String::new())));
        assert!(end.is_empty());
        assert!(!parser.usage_reported);
        assert!(parser.late_usage(None).unwrap_err().ends_with("this run's tokens are unknown"));
        let zero = parser.feed(&json!({"type": "turn.completed", "usage": {"input_tokens": 0}}));
        assert_eq!(zero, [Event::Usage { tokens: Tokens::default(), cost_usd: None }]);
        assert!(parser.usage_reported);
        assert_eq!(parser.late_usage(None).unwrap(), None);
    }

    #[test]
    fn tool_summaries_truncate_unicode_commands_and_paths() {
        let prefix = "é".repeat(SUMMARY_CHARS - 2);
        let command = format!("{prefix}abc");
        assert_eq!(summarize(&json!({"command": command})), format!("{prefix}ab…"));
        let changes = json!({"changes": [{"path": prefix}, {}, {"path": "/file"}]});
        assert_eq!(summarize(&changes), format!("{prefix}, …"));
        assert_eq!(summarize(&json!({"changes": [{"path": ""}, {"path": "a"}]})), ", a");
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
        let rollout = day.join("rollout-2026-12-13T00-00-00-abc.jsonl");
        fs::write(&rollout, &text).unwrap();

        assert_eq!(find_rollout(&root, "-missing.jsonl", 3).unwrap(), None);
        assert_eq!(find_rollout(&root, "-abc.jsonl", 3).unwrap(), Some(rollout.clone()));
        assert_eq!(
            find_rollout(&rollout, "-abc.jsonl", 3).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        let baseline = recorded_total(&rollout).unwrap().unwrap();
        assert_eq!(baseline, Tokens { input: 1000, output: 45, cache_read: 100, cache_write: 0 });

        let unrelated = json!({"type": "event_msg", "payload": {"type": "other", "text": "token_count", "info": {
            "total_token_usage": {"input_tokens": 4000, "output_tokens": 100},
        }}});
        fs::write(&rollout, format!("{text}{unrelated}\n")).unwrap();
        assert_eq!(recorded_total(&rollout).unwrap(), Some(baseline));

        let partial = r#"{"type":"event_msg","payload":{"type":"token_count""#;
        fs::write(&rollout, format!("{text}{partial}")).unwrap();
        assert_eq!(recorded_total(&rollout).unwrap(), Some(baseline));
        fs::write(&rollout, format!("{text}{partial}\n")).unwrap();
        assert!(recorded_total(&rollout).is_err());
        fs::write(&rollout, partial).unwrap();
        assert!(recorded_total(&rollout).is_err());
        fs::write(&rollout, "{}").unwrap();
        assert_eq!(recorded_total(&rollout).unwrap(), None);

        let long = json!({"text": "é".repeat(60_000)});
        for content in [format!("{long}\n{text}"), format!("{text}{long}\n{partial}")] {
            fs::write(&rollout, content).unwrap();
            assert_eq!(recorded_total(&rollout).unwrap(), Some(baseline));
        }

        let mut parser = Codex { baseline, ..Codex::default() };
        let usage = json!({"input_tokens": 1600, "cached_input_tokens": 400, "output_tokens": 50});
        let end = parser.feed(&json!({"type": "turn.completed", "usage": usage}));
        let tokens = Tokens { input: 200, output: 5, cache_read: 300, cache_write: 0 };
        assert_eq!(end, [Event::Usage { tokens, cost_usd: None }]);
        fs::remove_dir_all(&root).unwrap();
    }
}
