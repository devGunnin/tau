//! Claude Code: the `claude -p` command line and its `stream-json` output.

use std::collections::HashMap;

use serde_json::Value;

use crate::event::{Event, Tokens};
use crate::run::{Parser, Verdict};
use crate::spec::RunSpec;

const SUMMARY_CHARS: usize = 200;

/// Arguments for a headless run; the prompt itself goes to stdin.
pub(crate) fn args(spec: &RunSpec) -> Vec<String> {
    let mut args: Vec<String> =
        ["-p", "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions"]
            .map(String::from)
            .to_vec();
    args.extend(["--disallowedTools".into(), "Task,Agent".into()]);
    if spec.lineage.is_some() {
        let hook = serde_json::json!({"type":"command","command":"pneuma inbox --hook"});
        let settings = serde_json::json!({"hooks":{"PostToolUse":[{"hooks":[hook]}]}});
        args.push(format!("--settings={settings}"));
    }
    let optional = [
        ("--model", spec.model.clone()),
        ("--effort", spec.effort.clone()),
        ("--resume", spec.resume.clone()),
        ("--append-system-prompt", spec.system_text()),
    ];
    // `--flag=value` keeps a value that starts with a dash from being read as a flag.
    args.extend(
        optional.into_iter().filter_map(|(flag, value)| Some(format!("{flag}={}", value?))),
    );
    args
}

#[derive(Default)]
pub(crate) struct Claude {
    session_seen: bool,
    /// Usage per assistant message id: the fallback total until the `result` line arrives.
    by_message: HashMap<String, Tokens>,
    running: Tokens,
    reported: Tokens,
    verdict: Option<Verdict>,
}

impl Parser for Claude {
    fn feed(&mut self, line: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        let id = line["session_id"].as_str().filter(|id| !id.is_empty());
        if let Some(id) = id.filter(|_| !self.session_seen) {
            self.session_seen = true;
            events.push(Event::Session { id: id.into() });
        }
        match line["type"].as_str() {
            Some("assistant") => self.assistant(&line["message"], &mut events),
            Some("result") => self.result(line, &mut events),
            _ => {}
        }
        events
    }

    fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }
}

impl Claude {
    fn assistant(&mut self, message: &Value, events: &mut Vec<Event>) {
        let blocks = message["content"].as_array().map(Vec::as_slice);
        for block in blocks.unwrap_or_default() {
            let kind = block["type"].as_str().unwrap_or_default();
            if let Some(text) = block["text"].as_str().filter(|_| kind == "text") {
                events.push(Event::Text { text: text.into() });
            } else if let Some(name) = block["name"].as_str().filter(|_| kind.ends_with("tool_use"))
            {
                let summary = summarize(&block["input"]);
                events.push(Event::Tool { name: name.into(), summary });
            }
        }
        let Some(id) = message["id"].as_str() else {
            return;
        };
        // A message repeats its usage with every block: swap its old share for the new one.
        let usage = tokens_of(&message["usage"]);
        let previous = self.by_message.insert(id.into(), usage).unwrap_or_default();
        self.running = self.running.saturating_sub(&previous).plus(&usage);
        let total = self.running;
        if total != self.reported {
            self.reported = total;
            events.push(Event::Usage { tokens: total, cost_usd: None });
        }
    }

    fn result(&mut self, line: &Value, events: &mut Vec<Event>) {
        let text = line["result"].as_str().unwrap_or_default();
        self.verdict = Some(if line["is_error"].as_bool() == Some(true) {
            let subtype = line["subtype"].as_str().unwrap_or("error");
            Err(if text.is_empty() { subtype.into() } else { text.into() })
        } else {
            Ok(text.into())
        });
        let tokens = run_total(line);
        let cost_usd = line["total_cost_usd"].as_f64();
        events.push(Event::Usage { tokens, cost_usd });
    }
}

fn tokens_of(usage: &Value) -> Tokens {
    let count = |key: &str| usage[key].as_u64().unwrap_or(0);
    Tokens {
        input: count("input_tokens"),
        output: count("output_tokens"),
        cache_read: count("cache_read_input_tokens"),
        cache_write: count("cache_creation_input_tokens"),
    }
}

/// `modelUsage` covers every model the run used, subagents included; `usage` only the main loop.
fn run_total(result: &Value) -> Tokens {
    let models = result["modelUsage"].as_object().filter(|m| !m.is_empty());
    let Some(models) = models else {
        return tokens_of(&result["usage"]);
    };
    let sum = |key: &str| models.values().map(|m| m[key].as_u64().unwrap_or(0)).sum();
    Tokens {
        input: sum("inputTokens"),
        output: sum("outputTokens"),
        cache_read: sum("cacheReadInputTokens"),
        cache_write: sum("cacheCreationInputTokens"),
    }
}

/// One line saying what a tool call does: its most telling argument, else all of them.
fn summarize(input: &Value) -> String {
    const TELLING: [&str; 7] =
        ["command", "file_path", "pattern", "url", "query", "description", "prompt"];
    let text = TELLING
        .iter()
        .find_map(|key| input[*key].as_str())
        .map_or_else(|| input.to_string(), str::to_owned);
    shorten(&text)
}

pub(crate) fn shorten(text: &str) -> String {
    match text.char_indices().nth(SUMMARY_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::spec::{Engine, PREAMBLE};

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Tokens {
        Tokens { input, output, cache_read, cache_write }
    }

    #[test]
    fn builds_bypass_args_and_keeps_the_prompt_out_of_them() {
        let mut spec = RunSpec::new(Engine::ClaudeCode, "secret prompt");
        let fresh = args(&spec);
        assert!(fresh.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(fresh[5..7], ["--disallowedTools", "Task,Agent"]);
        assert_eq!(fresh[7], format!("--append-system-prompt={PREAMBLE}"));
        assert!(!fresh.contains(&"secret prompt".to_string()));

        spec.model = Some("opus".into());
        spec.effort = Some("high".into());
        spec.resume = Some("sess-1".into());
        let resumed = args(&spec);
        assert_eq!(resumed[7..], ["--model=opus", "--effort=high", "--resume=sess-1"]);
    }

    #[test]
    fn reads_session_text_tools_and_running_usage() {
        let mut parser = Claude::default();
        let hook = json!({"type": "system", "subtype": "hook_started", "session_id": "s1"});
        assert_eq!(parser.feed(&hook), [Event::Session { id: "s1".into() }]);
        let message = json!({"type": "assistant", "session_id": "s1", "message": {
            "id": "m1",
            "content": [
                {"type": "thinking", "thinking": "hm"},
                {"type": "text", "text": "Looking."},
                {"type": "tool_use", "name": "Bash", "input": {"command": "ls", "description": "d"}},
            ],
            "usage": {"input_tokens": 2, "output_tokens": 17, "cache_read_input_tokens": 100,
                      "cache_creation_input_tokens": 10},
        }});
        let events = parser.feed(&message);
        assert_eq!(
            events,
            [
                Event::Text { text: "Looking.".into() },
                Event::Tool { name: "Bash".into(), summary: "ls".into() },
                Event::Usage { tokens: usage(2, 17, 100, 10), cost_usd: None },
            ]
        );
        // The same message repeated (one line per content block) is not counted twice.
        assert!(parser.feed(&message).iter().all(|e| !matches!(e, Event::Usage { .. })));
        assert!(parser.verdict().is_none());
    }

    #[test]
    fn result_line_gives_the_verdict_and_authoritative_totals() {
        let mut parser = Claude::default();
        let result = json!({"type": "result", "subtype": "success", "is_error": false,
        "result": "done", "total_cost_usd": 0.25,
        "usage": {"input_tokens": 4, "output_tokens": 80},
        "modelUsage": {
            "main": {"inputTokens": 4, "outputTokens": 80, "cacheReadInputTokens": 7,
                     "cacheCreationInputTokens": 1},
            "helper": {"inputTokens": 10, "outputTokens": 5, "cacheReadInputTokens": 0,
                       "cacheCreationInputTokens": 0},
        }});
        let events = parser.feed(&result);
        assert_eq!(events, [Event::Usage { tokens: usage(14, 85, 7, 1), cost_usd: Some(0.25) }]);
        assert_eq!(parser.verdict(), Some(&Ok("done".to_string())));

        let failed = json!({"type": "result", "subtype": "error_max_turns", "is_error": true});
        parser.feed(&failed);
        assert_eq!(parser.verdict(), Some(&Err("error_max_turns".to_string())));
    }

    #[test]
    fn summaries_fall_back_to_json_and_are_cut_on_a_char_boundary() {
        assert_eq!(summarize(&json!({"todos": [1]})), r#"{"todos":[1]}"#);
        let long = "é".repeat(SUMMARY_CHARS + 5);
        let short = shorten(&long);
        assert_eq!(short.chars().count(), SUMMARY_CHARS + 1);
        assert!(short.ends_with('…'));
        assert_eq!(shorten("plain"), "plain");
    }
}
