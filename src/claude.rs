//! Claude Code: the `claude -p` command line and its `stream-json` output.

use std::collections::HashMap;

use serde_json::Value;

use crate::event::{Event, Tokens};
use crate::run::{Parser, TurnResults};
use crate::spec::RunSpec;

pub(crate) const SUMMARY_CHARS: usize = 200;
/// Asks once per supervised run to wait for processes the agent's commands left running.
pub(crate) const STOP_HOOK: &str = "tau __stop-hook";

/// Arguments for a headless run; the prompt itself goes to stdin.
#[cfg(test)]
pub(crate) fn args(spec: &RunSpec) -> Vec<String> {
    args_with(spec, false)
}

/// As `args`, with the stop hook of a supervised run when `stop_hook` is set.
pub(crate) fn args_with(spec: &RunSpec, stop_hook: bool) -> Vec<String> {
    let mut args: Vec<String> =
        ["-p", "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions"]
            .map(String::from)
            .to_vec();
    args.extend(["--disallowedTools".into(), "Task,Agent,Workflow".into()]);
    let mut hooks = serde_json::Map::new();
    if spec.lineage.is_some() {
        let hook = serde_json::json!({"type":"command","command":"tau inbox --hook"});
        hooks.insert("PostToolUse".into(), serde_json::json!([{"hooks":[hook]}]));
    }
    if stop_hook {
        let hook = serde_json::json!({"type":"command","command":STOP_HOOK});
        hooks.insert("Stop".into(), serde_json::json!([{"hooks":[hook]}]));
    }
    if !hooks.is_empty() {
        args.push(format!("--settings={}", serde_json::json!({"hooks": hooks})));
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
    /// Kept across results so a repeated message block contributes only its change.
    by_message: HashMap<String, Tokens>,
    checkpoint: Tokens,
    running: Tokens,
    cost_usd: Option<f64>,
    turns: TurnResults,
}

impl Parser for Claude {
    fn feed(&mut self, line: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        let id = line["session_id"].as_str().filter(|id| !id.is_empty());
        let top_level = line["parent_tool_use_id"].is_null();
        if let Some(id) = id.filter(|_| top_level && !self.session_seen) {
            self.session_seen = true;
            events.push(Event::Session { id: id.into() });
        }
        match line["type"].as_str() {
            Some("assistant") => self.assistant(&line["message"], &mut events),
            Some("result") if top_level => self.result(line, &mut events),
            _ => {}
        }
        events
    }

    fn turns(&self) -> &TurnResults {
        &self.turns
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
        let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        // Each block can update just part of the same message's usage.
        let previous = self.by_message.get(id).copied().unwrap_or_default();
        let usage = tokens_of(&message["usage"], previous);
        if usage == previous {
            return;
        }
        self.by_message.insert(id.into(), usage);
        self.running = self.running.revise_message(previous, usage);
        events.push(Event::Usage { tokens: self.running, cost_usd: self.cost_usd });
    }

    fn result(&mut self, line: &Value, events: &mut Vec<Event>) {
        debug_assert_eq!(line["type"], "result");
        debug_assert!(line["parent_tool_use_id"].is_null(), "only main turns reconcile usage");
        let notification = line["origin"]["kind"] == "task-notification";
        let failed = line["is_error"].as_bool() == Some(true);
        let text = line["result"].as_str().unwrap_or_default();
        if notification {
            if !failed {
                self.turns.report(text.into());
            }
        } else if failed {
            let subtype = line["subtype"].as_str().unwrap_or("error");
            self.turns.verdict =
                Some(Err(if text.is_empty() { subtype.into() } else { text.into() }));
        } else {
            self.turns.success(text.into());
        }
        self.running = run_total(line, self.checkpoint, self.running);
        self.checkpoint = self.running;
        self.cost_usd = line["total_cost_usd"].as_f64().or(self.cost_usd);
        events.push(Event::Usage { tokens: self.running, cost_usd: self.cost_usd });
    }
}

fn tokens_of(usage: &Value, previous: Tokens) -> Tokens {
    Tokens {
        input: usage["input_tokens"].as_u64().unwrap_or(previous.input),
        output: usage["output_tokens"].as_u64().unwrap_or(previous.output),
        cache_read: usage["cache_read_input_tokens"].as_u64().unwrap_or(previous.cache_read),
        cache_write: usage["cache_creation_input_tokens"].as_u64().unwrap_or(previous.cache_write),
    }
}

/// modelUsage spans turns, usage covers this turn, and missing counters keep their live estimate.
fn run_total(result: &Value, checkpoint: Tokens, live: Tokens) -> Tokens {
    let counter = |model_key: &str, turn_key: &str, before: u64, estimate: u64| {
        result["modelUsage"]
            .as_object()
            .and_then(|models| {
                models
                    .values()
                    .filter_map(|model| model[model_key].as_u64())
                    .reduce(u64::saturating_add)
            })
            .or_else(|| result["usage"][turn_key].as_u64().map(|turn| before.saturating_add(turn)))
            .unwrap_or(estimate)
    };
    Tokens {
        input: counter("inputTokens", "input_tokens", checkpoint.input, live.input),
        output: counter("outputTokens", "output_tokens", checkpoint.output, live.output),
        cache_read: counter(
            "cacheReadInputTokens",
            "cache_read_input_tokens",
            checkpoint.cache_read,
            live.cache_read,
        ),
        cache_write: counter(
            "cacheCreationInputTokens",
            "cache_creation_input_tokens",
            checkpoint.cache_write,
            live.cache_write,
        ),
    }
}

/// One line saying what a tool call does: its most telling argument, else all of them.
fn summarize(input: &Value) -> String {
    const TELLING: [&str; 7] =
        ["command", "file_path", "pattern", "url", "query", "description", "prompt"];
    match TELLING.iter().find_map(|key| input[*key].as_str()) {
        Some(text) => shorten(text),
        None => shorten(&input.to_string()),
    }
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
        assert_eq!(fresh[5..7], ["--disallowedTools", "Task,Agent,Workflow"]);
        assert_eq!(fresh[7], format!("--append-system-prompt={PREAMBLE}"));
        assert!(!fresh.contains(&"secret prompt".to_string()));

        spec.model = Some("opus".into());
        spec.effort = Some("high".into());
        spec.resume = Some("sess-1".into());
        let resumed = args(&spec);
        assert_eq!(resumed[..7], fresh[..7]);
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
        assert_eq!(parser.verdict(), Some(&Ok(())));

        let failed = json!({"type": "result", "subtype": "error_max_turns", "is_error": true});
        parser.feed(&failed);
        assert_eq!(parser.verdict(), Some(&Err("error_max_turns".to_string())));
    }

    #[test]
    fn notification_results_preserve_usage_without_changing_the_prompt_verdict() {
        let mut parser = Claude::default();
        let init = json!({"type": "system", "subtype": "init"});
        let notification = json!({
            "type": "result", "origin": {"kind": "task-notification"},
            "usage": {"output_tokens": 2},
        });
        parser.feed(&init);
        assert_eq!(
            parser.feed(&notification),
            [Event::Usage { tokens: usage(0, 2, 0, 0), cost_usd: None }]
        );
        assert!(parser.verdict().is_none());

        parser.feed(&init);
        parser.feed(&json!({"type": "result", "result": "done", "num_turns": 0}));
        assert_eq!(parser.verdict(), Some(&Ok(())));
        parser.feed(&init);
        assert_eq!(parser.verdict(), Some(&Ok(())));
        parser.feed(&json!({
            "type": "result", "is_error": true, "origin": {"kind": "task-notification"},
        }));
        assert_eq!(parser.verdict(), Some(&Ok(())));

        let failed = Err("prompt failed".into());
        parser.feed(&json!({"type": "result", "is_error": true, "result": "prompt failed"}));
        assert_eq!(
            parser.feed(&notification),
            [Event::Usage { tokens: usage(0, 4, 0, 0), cost_usd: None }]
        );
        assert_eq!(parser.verdict(), Some(&failed));
    }

    #[test]
    fn missing_token_counts_preserve_the_running_total() {
        let mut parser = Claude::default();
        let message = json!({"type": "assistant", "message": {
            "id": "m1", "usage": {"input_tokens": 4, "output_tokens": 5},
        }});
        let tokens = usage(4, 5, 0, 0);
        assert_eq!(parser.feed(&message), [Event::Usage { tokens, cost_usd: None }]);

        let repeat = json!({"type": "assistant", "message": {"id": "m1", "usage": {}}});
        assert!(parser.feed(&repeat).is_empty());

        let result = json!({"type": "result", "subtype": "error_max_turns", "is_error": true});
        assert_eq!(parser.feed(&result), [Event::Usage { tokens, cost_usd: None }]);
        assert_eq!(parser.verdict(), Some(&Err("error_max_turns".to_string())));

        let priced =
            json!({"type":"result","modelUsage":{"main":{"costUSD":0.1}},"total_cost_usd":0.1});
        assert_eq!(parser.feed(&priced), [Event::Usage { tokens, cost_usd: Some(0.1) }]);
        let zero = json!({"type":"result","modelUsage":{"main":{"inputTokens":0}}});
        assert_eq!(run_total(&zero, Tokens::default(), tokens), usage(0, 5, 0, 0));
    }

    #[test]
    fn partial_updates_preserve_known_counts_and_price() {
        let mut parser = Claude::default();
        let first = json!({"type":"assistant","message":{"id":"m","usage":{
            "input_tokens":4,"output_tokens":5,"cache_read_input_tokens":12}}});
        parser.feed(&first);
        let update = json!({"type":"assistant","message":{"id":"m","usage":{"output_tokens":7}}});
        assert_eq!(
            parser.feed(&update),
            [Event::Usage { tokens: usage(4, 7, 12, 0), cost_usd: None }]
        );

        let result = json!({"type":"result","modelUsage":{"main":{"outputTokens":9}},
            "usage":{"input_tokens":6},"total_cost_usd":0.25});
        let expected = Event::Usage { tokens: usage(6, 9, 12, 0), cost_usd: Some(0.25) };
        assert_eq!(parser.feed(&result), std::slice::from_ref(&expected));
        assert_eq!(parser.feed(&json!({"type":"result","is_error":true})), [expected]);
    }

    #[test]
    fn message_revisions_apply_only_the_change_since_an_authoritative_result() {
        let mut parser = Claude::default();
        let message = json!({"type":"assistant","message":{"id":"m","usage":{
            "input_tokens":10,"output_tokens":15}}});
        parser.feed(&message);
        parser.feed(
            &json!({"type":"result","modelUsage":{"main":{"inputTokens":3,"outputTokens":30}},
            "total_cost_usd":0.25}),
        );
        assert!(parser.feed(&message).is_empty());
        let revision = json!({"type":"assistant","message":{"id":"m","usage":{
            "input_tokens":11,"output_tokens":12}}});
        assert_eq!(
            parser.feed(&revision),
            [Event::Usage { tokens: usage(4, 27, 0, 0), cost_usd: Some(0.25) }]
        );
        let end = json!({"type":"result","modelUsage":{"main":{"outputTokens":21}},
            "usage":{"input_tokens":2}});
        assert_eq!(
            parser.feed(&end),
            [Event::Usage { tokens: usage(5, 21, 0, 0), cost_usd: Some(0.25) }]
        );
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
