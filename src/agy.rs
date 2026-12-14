//! Antigravity: the `agy --print` command line and its `stream-json` output.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::claude::shorten;
use crate::event::{Event, Tokens};
use crate::run::{Parser, TurnResults};
use crate::spec::RunSpec;

/// Arguments for a headless run; the prompt goes to stdin as one `stream-json` message.
pub(crate) fn args(spec: &RunSpec) -> Vec<String> {
    let fixed = [
        "--print=",
        "--input-format=stream-json",
        "--output-format=stream-json",
        "--dangerously-skip-permissions",
    ];
    let mut args: Vec<String> = fixed.map(String::from).to_vec();
    let optional =
        [("--model", &spec.model), ("--effort", &spec.effort), ("--conversation", &spec.resume)];
    // `--flag=value` keeps a value that starts with a dash from being read as a flag.
    args.extend(
        optional
            .into_iter()
            .filter_map(|(flag, value)| value.as_ref().map(|value| format!("{flag}={value}"))),
    );
    args
}

/// agy has no system-prompt flag either, so the system text goes in front of the prompt.
pub(crate) fn stdin_text(spec: &RunSpec) -> String {
    let content = spec.prompt_with_system();
    let message =
        serde_json::json!({"event": "user", "message": {"role": "user", "content": content}});
    let line = message.to_string();
    debug_assert!(!line.contains('\n'), "agy reads one message per line");
    line + "\n"
}

#[derive(Default)]
pub(crate) struct Agy {
    session_seen: bool,
    /// Text streams in deltas; a step's message is complete when the step is done.
    text_by_step: HashMap<u64, String>,
    announced: HashSet<u64>,
    running: Tokens,
    turns: TurnResults,
}

impl Parser for Agy {
    fn feed(&mut self, line: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        let body = match line["event"].as_str() {
            Some(kind @ ("init" | "step_update" | "result")) => &line[kind],
            _ => return events,
        };
        let id = line["conversation_id"].as_str().or(body["conversation_id"].as_str());
        if let Some(id) = id.filter(|id| !id.is_empty() && !self.session_seen) {
            self.session_seen = true;
            events.push(Event::Session { id: id.into() });
        }
        match line["event"].as_str() {
            Some("step_update") => self.step(body, &mut events),
            Some("result") => self.result(body),
            _ => {}
        }
        events
    }

    fn turns(&self) -> &TurnResults {
        &self.turns
    }
}

impl Agy {
    fn step(&mut self, step: &Value, events: &mut Vec<Event>) {
        let Some(index) = step["step_index"].as_u64() else {
            return;
        };
        let done = step["state"] == "DONE";
        match step["step_type"].as_str() {
            Some("agent_response") => {
                let text = self.text_by_step.entry(index).or_default();
                text.push_str(step["text_delta"].as_str().unwrap_or_default());
                if done {
                    let text = self.text_by_step.remove(&index).unwrap_or_default();
                    let text = text.trim_end();
                    if !text.is_empty() {
                        events.push(Event::Text { text: text.into() });
                    }
                }
            }
            Some("tool") if self.announced.insert(index) => {
                let info = &step["tool_info"];
                let name = step["tool_name"].as_str().or(info["name"].as_str());
                let summary = summarize(&info["parameters"]);
                events.push(Event::Tool { name: name.unwrap_or("tool").into(), summary });
            }
            _ => {}
        }
        if done && step["usage"].is_object() {
            self.add_usage(&step["usage"], events);
        }
    }

    /// Each model call reports its own usage once, when its step is done.
    fn add_usage(&mut self, usage: &Value, events: &mut Vec<Event>) {
        let count = |key: &str| usage[key].as_u64().unwrap_or_default();
        // Input excludes cache reads, and output includes thinking: the four stay disjoint.
        let call = Tokens {
            input: count("input_tokens"),
            output: count("output_tokens"),
            cache_read: count("cache_read_tokens"),
            cache_write: 0,
        };
        if call == Tokens::default() {
            return;
        }
        self.running = self.running.revise_message(Tokens::default(), call);
        events.push(Event::Usage { tokens: self.running, cost_usd: None });
    }

    /// The result's usage covers the whole conversation, so this run's comes from its steps.
    fn result(&mut self, result: &Value) {
        if result["status"] == "SUCCESS" {
            let report = result["response"].as_str().unwrap_or_default().trim_end();
            self.turns.success(report.into());
            return;
        }
        let error = result["error"].as_str().filter(|error| !error.is_empty());
        let status = result["status"].as_str().unwrap_or("no status");
        self.turns.verdict =
            Some(Err(error.map_or_else(|| format!("agy ended {status}"), Into::into)));
    }
}

/// One line saying what a tool call does: its most telling argument, else all of them.
fn summarize(parameters: &Value) -> String {
    const TELLING: [&str; 6] = ["CommandLine", "Path", "AbsolutePath", "Query", "Url", "Prompt"];
    match TELLING.iter().find_map(|key| parameters[*key].as_str()) {
        Some(text) => shorten(text),
        None if parameters.is_null() => String::new(),
        None => shorten(&parameters.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::spec::{Engine, PREAMBLE};

    fn step(index: u64, kind: &str, state: &str, extra: Value) -> Value {
        let mut body = json!({"conversation_id": "c1", "step_index": index,
            "step_type": kind, "state": state});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"event": "step_update", "step_update": body})
    }

    #[test]
    fn builds_print_args_and_sends_the_prompt_as_one_json_message() {
        let mut spec = RunSpec::new(Engine::Agy, "do it");
        let fresh = args(&spec);
        assert_eq!(fresh.len(), 4);
        assert!(fresh.contains(&"--dangerously-skip-permissions".to_string()));
        let sent: Value = serde_json::from_str(stdin_text(&spec).trim_end()).unwrap();
        assert_eq!(sent["event"], "user");
        assert_eq!(sent["message"]["content"], format!("{PREAMBLE}\n\ndo it"));

        spec.model = Some("gemini-4-neon".into());
        spec.effort = Some("high".into());
        spec.resume = Some("conv-1".into());
        let resumed = args(&spec);
        assert_eq!(
            resumed[4..],
            ["--model=gemini-4-neon", "--effort=high", "--conversation=conv-1"]
        );
        assert!(stdin_text(&spec).contains(r#""content":"do it""#));
    }

    #[test]
    fn reads_session_text_tools_and_usage_per_step() {
        let mut parser = Agy::default();
        let init = json!({"event": "init", "conversation_id": "c1", "init": {"model": "m"}});
        assert_eq!(parser.feed(&init), [Event::Session { id: "c1".into() }]);
        assert!(parser.feed(&step(0, "user_input", "DONE", json!({}))).is_empty());

        let usage = json!({"input_tokens": 9685, "output_tokens": 106, "cache_read_tokens": 0});
        let first = parser.feed(&step(1, "agent_response", "DONE", json!({"usage": usage})));
        let tokens = Tokens { input: 9685, output: 106, ..Tokens::default() };
        assert_eq!(first, [Event::Usage { tokens, cost_usd: None }]);

        let tool = json!({"tool_name": "run_command",
            "tool_info": {"name": "run_command", "parameters": {"CommandLine": "echo hi"}}});
        let started = parser.feed(&step(2, "tool", "ACTIVE", tool.clone()));
        assert_eq!(
            started,
            [Event::Tool { name: "run_command".into(), summary: "echo hi".into() }]
        );
        assert!(parser.feed(&step(2, "tool", "DONE", tool)).is_empty());

        assert!(
            parser
                .feed(&step(3, "agent_response", "ACTIVE", json!({"text_delta": "do"})))
                .is_empty()
        );
        let usage = json!({"input_tokens": 2127, "output_tokens": 10, "cache_read_tokens": 7776});
        let end = parser.feed(&step(
            3,
            "agent_response",
            "DONE",
            json!({"text_delta": "ne\n", "usage": usage}),
        ));
        let tokens = Tokens { input: 11812, output: 116, cache_read: 7776, cache_write: 0 };
        assert_eq!(
            end,
            [Event::Text { text: "done".into() }, Event::Usage { tokens, cost_usd: None }]
        );
        assert!(parser.verdict().is_none());

        // A resumed conversation's result counts its earlier runs: it must not change the total.
        let result = json!({"event": "result", "result": {"conversation_id": "c1",
            "status": "SUCCESS", "response": "done\n", "usage": {"input_tokens": 99999}}});
        assert!(parser.feed(&result).is_empty());
        assert_eq!(parser.verdict(), Some(&Ok(())));
        assert_eq!(parser.running, tokens);
    }

    #[test]
    fn an_error_result_fails_the_run_with_its_message() {
        let mut parser = Agy::default();
        let failed = json!({"event": "result", "result": {"conversation_id": "",
            "status": "ERROR", "error": "conversation \"x\" not found"}});
        assert!(parser.feed(&failed).is_empty());
        assert_eq!(parser.verdict(), Some(&Err("conversation \"x\" not found".to_string())));
        let bare = json!({"event": "result", "result": {"status": "CANCELLED"}});
        parser.feed(&bare);
        assert_eq!(parser.verdict(), Some(&Err("agy ended CANCELLED".to_string())));
    }

    #[test]
    fn tool_summaries_fall_back_to_json() {
        assert_eq!(summarize(&json!({"Path": "/a/b"})), "/a/b");
        assert_eq!(summarize(&json!({"Lines": [1]})), r#"{"Lines":[1]}"#);
        assert_eq!(summarize(&Value::Null), "");
    }
}
