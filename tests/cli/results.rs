use std::fs;
use std::io::{BufRead, BufReader};
use std::process::Command;

use tau::{Event, Status, Tokens};

use super::{done, events, scratch, scratch_path, send_signal, tau};

fn replay(test: &str, engine: &str, records: &[&str]) -> Command {
    let cmd = tau(test, &["--engine", engine, "--model", "m", "replay"]);
    fs::write(scratch_path(test).join("replay.jsonl"), records.join("\n")).unwrap();
    cmd
}

#[test]
fn claude_reports_and_live_usage_survive_later_results() {
    let first = r#"{"type":"result","result":"Delivered","usage":{"output_tokens":20},"total_cost_usd":0.25}"#;
    let message = r#"{"type":"assistant","message":{"id":"b","usage":{"output_tokens":3}}}"#;
    let update = r#"{"type":"assistant","message":{"id":"b","usage":{"output_tokens":5}}}"#;
    let nested =
        r#"{"type":"result","parent_tool_use_id":"tool","result":"Helper","total_cost_usd":4}"#;
    let second =
        r#"{"type":"result","result":"Checked","usage":{"output_tokens":6},"total_cost_usd":0.5}"#;
    let failed = r#"{"type":"result","is_error":true,"result":"Limit reached"}"#;
    let mut records = vec![first, message, message, update, nested, second];
    for fail in [false, true] {
        if fail {
            records.push(failed);
        }
        let output = replay("cli-claude-reports", "claude-code", &records).output().unwrap();
        let usage: Vec<_> = events(&output)
            .into_iter()
            .filter_map(|event| match event {
                Event::Usage { tokens, cost_usd } => Some((tokens.output, cost_usd.unwrap())),
                _ => None,
            })
            .collect();
        let result = done(&output);
        let mut expected = vec![(20, 0.25), (23, 0.25), (25, 0.25), (26, 0.5)];
        if fail {
            expected.push((26, 0.5));
        }
        assert_eq!(usage, expected);
        assert_eq!(output.status.success(), !fail);
        assert_eq!(result.error.as_deref(), fail.then_some("Limit reached"));
        assert_eq!(result.final_text, "Delivered\n\nChecked");
        assert_eq!((result.tokens.output, result.cost_usd), (26, Some(0.5)));
    }
}

#[test]
fn claude_exiting_after_only_a_task_notification_fails_with_usage() {
    let records = [
        r#"{"type":"system","subtype":"init"}"#,
        r#"{"type":"result","origin":{"kind":"task-notification"},"result":"Task stopped","usage":{"output_tokens":2},"total_cost_usd":0.01}"#,
    ];
    let output = replay("cli-claude-notification-only", "claude-code", &records).output().unwrap();
    let result = done(&output);

    assert!(!output.status.success());
    assert_eq!(result.status, Status::Failed);
    assert!(result.error.unwrap().contains("claude ended without a result"));
    assert_eq!(result.final_text, "Task stopped");
    assert_eq!((result.tokens.output, result.cost_usd), (2, Some(0.01)));
}

#[test]
fn claude_waiting_after_a_task_notification_honors_the_requested_time_limit() {
    let test = "cli-claude-notification-wait";
    let args = ["--engine", "claude-code", "--model", "m", "--time-limit", "4", "replay-wait"];
    let mut cmd = tau(test, &args);
    let record =
        r#"{"type":"result","origin":{"kind":"task-notification"},"usage":{"output_tokens":2}}"#;
    fs::write(scratch_path(test).join("replay.jsonl"), format!("{record}\n")).unwrap();
    let output = cmd.output().unwrap();
    let result = done(&output);

    assert_eq!(output.status.code(), Some(124));
    assert_eq!(result.status, Status::TimedOut);
    assert_eq!(result.tokens.output, 2);
}

#[test]
fn a_client_can_cancel_on_live_usage_between_claude_results() {
    let test = "cli-claude-live-guard";
    let args = ["--engine", "claude-code", "--model", "m", "--time-limit", "5", "replay-wait"];
    let mut cmd = tau(test, &args);
    let records = [
        r#"{"type":"result","result":"Delivered","usage":{"output_tokens":10},"total_cost_usd":0.25}"#,
        r#"{"type":"assistant","message":{"id":"next","usage":{"output_tokens":3}}}"#,
    ];
    fs::write(scratch_path(test).join("replay.jsonl"), records.join("\n") + "\n").unwrap();
    let mut child = cmd.spawn().unwrap();
    let stream = BufReader::new(child.stdout.take().unwrap());
    let mut result = None;
    for line in stream.lines() {
        match serde_json::from_str(&line.unwrap()).unwrap() {
            Event::Usage { tokens, .. } if tokens.output >= 13 => send_signal(child.id(), "-TERM"),
            Event::Done(done) => result = Some(done),
            _ => {}
        }
    }
    let done = result.unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(done.status, Status::Cancelled);
    assert_eq!(done.final_text, "Delivered");
    assert_eq!((done.tokens.output, done.cost_usd), (13, Some(0.25)));
}

#[test]
fn codex_preserves_completed_reports_and_streams_each_turns_snapshot() {
    let answer = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Delivered"}}"#;
    let progress = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Checking"}}"#;
    let first = r#"{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":2}}"#;
    let follow_up = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Fixed a follow-up issue"}}"#;
    let second = r#"{"type":"turn.completed","usage":{"input_tokens":35,"output_tokens":4}}"#;
    let records = [progress, answer, first, r#"{"type":"turn.started"}"#, follow_up, second];
    let output = replay("cli-codex-reports", "codex", &records).output().unwrap();
    let usage: Vec<_> = events(&output)
        .into_iter()
        .filter_map(|event| match event {
            Event::Usage { tokens, .. } => Some(tokens.total()),
            _ => None,
        })
        .collect();
    let result = done(&output);
    assert!(output.status.success());
    assert_eq!(usage, [22, 39]);
    assert_eq!(result.final_text, "Delivered\n\nFixed a follow-up issue");
    assert_eq!(result.tokens.total(), 39);
}

#[test]
fn a_codex_run_cut_short_after_the_stop_question_reports_its_latest_text() {
    let test = "cli-codex-cut-short";
    let first =
        r#"{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"I couldn't"}}"#;
    let question = r#"{"type":"item.completed","item":{"id":"b","type":"hook_prompt"}}"#;
    let command =
        r#"{"type":"item.completed","item":{"id":"c","type":"command_execution","command":"ls"}}"#;
    let later =
        r#"{"type":"item.completed","item":{"id":"d","type":"agent_message","text":"Fixed it"}}"#;
    let failed = r#"{"type":"turn.failed","error":{"message":"usage limit"}}"#;
    let completed = r#"{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":2}}"#;
    for (records, expected) in [
        (vec![first, question, command, later, failed], "Fixed it"),
        (vec![first, question, command, failed], "I couldn't"),
        (vec![first, question, command, later, completed], "I couldn't\n\nFixed it"),
    ] {
        let result = done(&replay(test, "codex", &records).output().unwrap());
        let ok = records.contains(&completed);
        assert_eq!(result.status, if ok { Status::Ok } else { Status::Failed });
        assert_eq!(result.final_text, expected);
    }

    for (limit, status) in [("2", Status::TimedOut), ("20", Status::Cancelled)] {
        let args = ["--engine", "codex", "--model", "m", "--time-limit", limit, "replay-wait"];
        let mut cmd = tau(test, &args);
        let records = [first, question, command, later].join("\n") + "\n";
        fs::write(scratch_path(test).join("replay.jsonl"), records).unwrap();
        let mut child = cmd.spawn().unwrap();
        let mut result = None;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            match serde_json::from_str(&line.unwrap()).unwrap() {
                Event::Text { text } if text == "Fixed it" && status == Status::Cancelled => {
                    send_signal(child.id(), "-TERM");
                }
                Event::Done(done) => result = Some(done),
                _ => {}
            }
        }
        child.wait().unwrap();
        let result = result.unwrap();
        assert_eq!(result.status, status);
        assert_eq!(result.final_text, "Fixed it");
    }
}

#[test]
fn an_earlier_codex_snapshot_cannot_hide_missing_usage_in_a_later_turn() {
    let test = "cli-codex-later-rollout";
    let home = scratch(&format!("{test}-home"));
    let day = home.join("sessions/2026/12/13");
    fs::create_dir_all(&day).unwrap();
    let record = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":25,"output_tokens":7}}}}"#;
    fs::write(day.join("rollout-22222222-2222-4222-8222-222222222222.jsonl"), record).unwrap();

    let mut records = vec![
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"Delivered"}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":2}}"#,
        r#"{"type":"turn.started"}"#,
    ];
    for completed in [false, true] {
        if completed {
            records.push(r#"{"type":"turn.completed","usage":{"output_tokens":8}}"#);
        }
        let output = replay(test, "codex", &records).env("CODEX_HOME", &home).output().unwrap();
        let result = done(&output);
        assert_eq!(output.status.success(), completed);
        assert_eq!(result.final_text, "Delivered");
        assert_eq!(
            result.tokens,
            Tokens {
                input: 75,
                output: if completed { 8 } else { 7 },
                cache_read: 25,
                cache_write: 0
            }
        );
        assert!(result.warning.is_none());
    }
}
