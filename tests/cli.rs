//! The `pneuma` binary against fake CLIs found on `PATH`: no model is called.

mod common;

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{fake_dir, is_alive, recorded_pid, scratch, send_signal, wait_until};
use pneuma::{Event, Status, Tokens};

/// `pneuma run` in a scratch directory, with the fake CLIs first on `PATH`.
fn pneuma(test: &str, args: &[&str]) -> Command {
    let path = format!("{}:{}", fake_dir().display(), env::var("PATH").unwrap());
    let mut command = Command::new(env!("CARGO_BIN_EXE_pneuma"));
    command.arg("run").args(args).env("PATH", path).current_dir(scratch(test));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

fn events(output: &Output) -> Vec<Event> {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn done(output: &Output) -> pneuma::Done {
    match events(output).pop() {
        Some(Event::Done(done)) => done,
        other => panic!("the last line is not done: {other:?}"),
    }
}

#[test]
fn prints_the_contract_json_lines_for_claude() {
    let args = ["--engine", "claude-code", "--model", "opus", "ok gamma"];
    let output = pneuma("cli-claude", &args).output().unwrap();
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], r#"{"type":"session","id":"11111111-1111-4111-8111-111111111111"}"#);
    assert_eq!(lines[1], r#"{"type":"text","text":"Checking."}"#);
    assert_eq!(lines[2], r#"{"type":"tool","name":"Bash","summary":"echo hi"}"#);
    let usage = r#"{"type":"usage","input":4,"output":80,"cache_read":200,"cache_write":20,"cost_usd":0.0125}"#;
    assert_eq!(lines[lines.len() - 2], usage);
    let last: serde_json::Value = serde_json::from_str(lines[lines.len() - 1]).unwrap();
    assert_eq!(last["type"], "done");
    assert_eq!(last["status"], "ok");
    assert_eq!(last["final_text"], "reply: ok gamma");
    assert_eq!(last["tokens"]["cache_read"], 200);
    assert_eq!(last["cost_usd"], 0.0125);
    assert_eq!(last["session"], "11111111-1111-4111-8111-111111111111");
    assert!(last["seconds"].as_f64().unwrap() > 0.0);
}

#[test]
fn codex_cost_is_null_and_a_resumed_session_reports_only_its_own_tokens() {
    let test = "cli-codex-resume";
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{test}-home"));
    let day = home.join("sessions/2026/12/13");
    fs::create_dir_all(&day).unwrap();
    let earlier = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30025,"cached_input_tokens":26368,"cache_write_input_tokens":0,"output_tokens":45}}}}"#;
    fs::write(day.join("rollout-2026-12-13T00-34-17-thread-7.jsonl"), earlier).unwrap();

    let args = ["--engine=codex", "--resume", "thread-7", "--cwd", ".", "ok delta"];
    let output = pneuma(test, &args).env("CODEX_HOME", &home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.status, Status::Ok);
    assert_eq!(result.session.as_deref(), Some("thread-7"));
    assert_eq!(result.tokens, Tokens { input: 3688, output: 5, cache_read: 11392, cache_write: 0 });
    assert_eq!((result.cost_usd, result.warning), (None, None));
    assert!(String::from_utf8(output.stdout).unwrap().contains(r#""cost_usd":null"#));

    let unknown_home = home.join("nowhere");
    let output = pneuma(test, &args).env("CODEX_HOME", &unknown_home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.tokens.output, 50);
    assert!(result.warning.unwrap().contains("token counts include the session's earlier runs"));
}

#[test]
fn sigterm_stops_the_tree_and_still_prints_done() {
    let test = "cli-sigterm";
    let mut child = pneuma(test, &["--engine", "claude-code", "tree"]).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains(r#""type":"session""#));
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let grandchild = recorded_pid(&dir, "grandchild.pid");
    assert!(is_alive(grandchild));

    send_signal(child.id(), "-TERM");
    let rest: Vec<String> = lines.map(Result::unwrap).collect();
    let last: Event = serde_json::from_str(rest.last().unwrap()).unwrap();
    let Event::Done(done) = last else { panic!("the last line is not done: {rest:?}") };
    assert_eq!(done.status, Status::Cancelled);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    wait_until(|| !is_alive(grandchild));
}

#[test]
fn sigint_cancels_too_and_the_time_limit_exits_124() {
    let mut child = pneuma("cli-sigint", &["--engine", "codex", "hang"]).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains(r#""type":"session""#));
    send_signal(child.id(), "-INT");
    let last = lines.map(Result::unwrap).last().unwrap();
    assert!(last.contains(r#""status":"cancelled""#), "{last}");
    assert_eq!(child.wait().unwrap().code(), Some(130));

    let args = ["--engine", "codex", "--time-limit", "0.3", "hang"];
    let output = pneuma("cli-limit", &args).output().unwrap();
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(done(&output).status, Status::TimedOut);
}

#[test]
fn a_codex_run_cut_short_takes_its_tokens_from_the_session_record() {
    let test = "cli-codex-cut-short";
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{test}-home"));
    let day = home.join("sessions/2026/12/13");
    fs::create_dir_all(&day).unwrap();
    let record = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900,"cached_input_tokens":400,"output_tokens":70}}}}"#;
    let rollout = "rollout-2026-12-13T00-00-00-22222222-2222-4222-8222-222222222222.jsonl";
    fs::write(day.join(rollout), record).unwrap();

    let args = ["--engine", "codex", "--time-limit", "0.3", "hang"];
    let output = pneuma(test, &args).env("CODEX_HOME", &home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.status, Status::TimedOut);
    assert_eq!(result.tokens, Tokens { input: 500, output: 70, cache_read: 400, cache_write: 0 });
    assert_eq!(result.warning, None);

    let output = pneuma(test, &args).env("CODEX_HOME", home.join("nowhere")).output().unwrap();
    let result = done(&output);
    assert_eq!(result.tokens, Tokens::default());
    assert!(result.warning.unwrap().ends_with("this unfinished run's tokens are unknown"));
}

#[test]
fn reads_the_prompt_from_stdin_when_it_is_a_dash() {
    let mut command = pneuma("cli-stdin", &["--engine", "claude-code", "-"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"ok from-stdin").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(done(&output).final_text, "reply: ok from-stdin");
}

#[test]
fn a_failed_run_exits_1_and_a_missing_cli_still_prints_done() {
    let output = pneuma("cli-fail", &["--engine", "codex", "fail"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(done(&output).error.as_deref(), Some("usage limit reached"));

    let mut command = pneuma("cli-missing", &["--engine", "codex", "ok"]);
    let output = command.env("PATH", "/nonexistent").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result = done(&output);
    assert_eq!(result.status, Status::Failed);
    assert!(result.error.unwrap().starts_with("could not start codex: "));
}

#[test]
fn usage_errors_exit_2_and_print_no_json() {
    let cases: [&[&str]; 4] = [
        &["ok"],
        &["--engine", "codex", "--bogus", "1", "ok"],
        &["--engine", "codex", "--model", "-x", "ok"],
        &["--engine", "codex", "--cwd", "/no/such/dir", "ok"],
    ];
    for args in cases {
        let output = pneuma("cli-usage", args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8(output.stderr).unwrap().starts_with("pneuma: "), "{args:?}");
    }
}

#[test]
fn api_keys_are_not_passed_to_the_cli() {
    let test = "cli-env";
    let fakes = scratch("cli-env-bin");
    let script = "#!/bin/sh\nenv > env.txt\ncat > /dev/null\n";
    fs::write(fakes.join("claude"), script).unwrap();
    let mut command = pneuma(test, &["--engine", "claude-code", "ok"]);
    let path = format!("{}:{}", fakes.display(), env::var("PATH").unwrap());
    command.env("PATH", path).env("ANTHROPIC_API_KEY", "sk-test").env("OPENAI_API_KEY", "sk-test");
    let chmod = Command::new("chmod").arg("+x").arg(fakes.join("claude")).status().unwrap();
    assert!(chmod.success());
    let output = command.env("PNEUMA_TEST_MARKER", "kept").output().unwrap();
    assert_eq!(output.status.code(), Some(1));

    let seen =
        fs::read_to_string(Path::new(env!("CARGO_TARGET_TMPDIR")).join(test).join("env.txt"))
            .unwrap();
    assert!(seen.contains("PNEUMA_TEST_MARKER=kept"));
    assert!(!seen.contains("API_KEY"), "{seen}");
}
