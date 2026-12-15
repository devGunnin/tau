//! The `tau` binary against fake CLIs found on `PATH`: no model is called.

mod common;
#[path = "cli/results.rs"]
mod results;

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{fake_dir, is_alive, recorded_pid, scratch, scratch_path, send_signal, wait_until};
use tau::{Event, Status, Tokens};

/// `tau run` in a scratch directory, with the fake CLIs first on `PATH`.
fn tau(test: &str, args: &[&str]) -> Command {
    let path = format!("{}:{}", fake_dir().display(), env::var("PATH").unwrap());
    let mut command = common::isolated_cli(env!("CARGO_BIN_EXE_tau"));
    command
        .args(["run", "--effort", "high"])
        .args(args)
        .env("PATH", path)
        .current_dir(scratch(test));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

fn events(output: &Output) -> Vec<Event> {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn done(output: &Output) -> tau::Done {
    match events(output).pop() {
        Some(Event::Done(done)) => done,
        other => panic!("the last line is not done: {other:?}"),
    }
}

#[test]
fn prints_the_contract_json_lines_for_claude() {
    let args = ["--engine", "claude-code", "--model", "opus", "ok gamma"];
    let output = tau("cli-claude", &args).output().unwrap();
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

    let args = ["--engine=codex", "--model=m", "--resume", "thread-7", "--cwd", ".", "ok delta"];
    let output = tau(test, &args).env("CODEX_HOME", &home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.status, Status::Ok);
    assert_eq!(result.session.as_deref(), Some("thread-7"));
    assert_eq!(result.tokens, Tokens { input: 3688, output: 5, cache_read: 11392, cache_write: 0 });
    assert_eq!((result.cost_usd, result.warning), (None, None));
    assert!(String::from_utf8(output.stdout).unwrap().contains(r#""cost_usd":null"#));

    let unknown_home = home.join("nowhere");
    let output = tau(test, &args).env("CODEX_HOME", &unknown_home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.tokens.output, 50);
    assert!(result.warning.unwrap().ends_with("token counts include the session's earlier runs"));
    assert!(!events(&output).iter().any(|event| matches!(event, Event::Usage { .. })));
}

#[test]
fn sigterm_stops_the_tree_and_still_prints_done() {
    let test = "cli-sigterm";
    let mut child =
        tau(test, &["--engine", "claude-code", "--model", "m", "tree"]).spawn().unwrap();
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
    let mut child =
        tau("cli-sigint", &["--engine", "codex", "--model", "m", "hang"]).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains(r#""type":"session""#));
    send_signal(child.id(), "-INT");
    let last = lines.map(Result::unwrap).last().unwrap();
    assert!(last.contains(r#""status":"cancelled""#), "{last}");
    assert_eq!(child.wait().unwrap().code(), Some(130));

    let args = ["--engine", "codex", "--model", "m", "--time-limit", "0.3", "hang"];
    let output = tau("cli-limit", &args).output().unwrap();
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(done(&output).status, Status::TimedOut);
}

#[test]
fn a_late_wake_after_an_earlier_time_limit_still_times_out() {
    let test = "cli-late-wake";
    let args = ["--engine", "claude-code", "--model", "m", "--time-limit", "1", "background"];
    let mut child = tau(test, &args).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let priced = lines
        .by_ref()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .find(|event: &Event| matches!(event, Event::Usage { cost_usd: Some(_), .. }));
    assert!(priced.is_some(), "the result's usage never arrived");
    // Tau sleeps through both the time limit and the end of its grace after the result.
    send_signal(child.id(), "-STOP");
    std::thread::sleep(Duration::from_millis(2300));
    send_signal(child.id(), "-CONT");
    let last = lines.map(Result::unwrap).last().unwrap();
    let Event::Done(done) = serde_json::from_str(&last).unwrap() else { panic!("{last}") };
    assert_eq!(done.status, Status::TimedOut, "{done:?}");
    assert_eq!(child.wait().unwrap().code(), Some(124));
    let grandchild = recorded_pid(&scratch_path(test), "grandchild.pid");
    wait_until(|| !is_alive(grandchild));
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

    let args = ["--engine", "codex", "--model", "m", "--time-limit", "0.3", "hang"];
    let output = tau(test, &args).env("CODEX_HOME", &home).output().unwrap();
    let result = done(&output);
    assert_eq!(result.status, Status::TimedOut);
    assert_eq!(result.tokens, Tokens { input: 500, output: 70, cache_read: 400, cache_write: 0 });
    assert_eq!(result.warning, None);

    let output = tau(test, &args).env("CODEX_HOME", home.join("nowhere")).output().unwrap();
    let result = done(&output);
    assert_eq!(result.tokens, Tokens::default());
    assert!(result.warning.unwrap().ends_with("this unfinished run's tokens are unknown"));
}

#[test]
fn reads_the_prompt_from_stdin_when_it_is_a_dash() {
    let mut command = tau("cli-stdin", &["--engine", "claude-code", "--model", "m", "-"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"ok from-stdin").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(done(&output).final_text, "reply: ok from-stdin");
}

#[test]
fn a_failed_run_exits_1_and_a_missing_cli_still_prints_done() {
    let output = tau("cli-fail", &["--engine", "codex", "--model", "m", "fail"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(done(&output).error.as_deref(), Some("usage limit reached"));

    let mut command = tau("cli-missing", &["--engine", "codex", "--model", "m", "ok"]);
    let output = command.env("PATH", "/nonexistent").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result = done(&output);
    assert_eq!(result.status, Status::Failed);
    assert!(result.error.unwrap().starts_with("could not start codex: "));
}

#[test]
fn usage_errors_exit_2_and_print_no_json() {
    let cases: [&[&str]; 5] = [
        &["ok"],
        &["--engine", "codex", "ok"],
        &["--engine", "codex", "--model", "m", "--bogus", "1", "ok"],
        &["--engine", "codex", "--model", "-x", "ok"],
        &["--engine", "codex", "--model", "m", "--cwd", "/no/such/dir", "ok"],
    ];
    for args in cases {
        let output = tau("cli-usage", args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8(output.stderr).unwrap().starts_with("tau: "), "{args:?}");
    }
}

#[test]
fn api_keys_are_not_passed_to_the_cli() {
    let test = "cli-env";
    let fakes = scratch("cli-env-bin");
    // Records which names are set, for the login check and for the run: never values.
    let script = r#"#!/bin/sh
for name in ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN OPENAI_API_KEY TAU_TEST_MARKER; do
  eval "[ -n \"\${$name+set}\" ]" && echo "$1 $name" >> seen.txt
done
[ "$1" = auth ] && echo '{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}' && exit 0
cat > /dev/null
"#;
    fs::write(fakes.join("claude"), script).unwrap();
    let chmod = Command::new("chmod").arg("+x").arg(fakes.join("claude")).status().unwrap();
    assert!(chmod.success());
    let mut command = tau(test, &["--engine", "claude-code", "--model", "m", "ok"]);
    let path = format!("{}:{}", fakes.display(), env::var("PATH").unwrap());
    command
        .env("PATH", path)
        .env("ANTHROPIC_API_KEY", "sk-test")
        .env("ANTHROPIC_AUTH_TOKEN", "sk-auth-test")
        .env("CLAUDE_CODE_OAUTH_TOKEN", "sk-oat-test")
        .env("OPENAI_API_KEY", "sk-test");
    let output = command.env("TAU_TEST_MARKER", "kept").output().unwrap();
    assert_eq!(output.status.code(), Some(1));

    let seen = fs::read_to_string(scratch_path(test).join("seen.txt")).unwrap();
    let names: Vec<&str> = seen.lines().collect();
    assert_eq!(
        names,
        [
            "auth CLAUDE_CODE_OAUTH_TOKEN",
            "auth TAU_TEST_MARKER",
            "-p CLAUDE_CODE_OAUTH_TOKEN",
            "-p TAU_TEST_MARKER",
        ]
    );
}

#[test]
fn a_cli_that_is_not_on_its_subscription_login_is_refused_and_never_run() {
    for (engine, login) in
        [("claude-code", "api"), ("codex", "api"), ("claude-code", "failing"), ("codex", "failing")]
    {
        let test = format!("cli-login-{login}-{engine}");
        let mut command = tau(&test, &["--engine", engine, "--model", "m", "ok"]);
        fs::write(scratch_path(&test).join("login"), login).unwrap();
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{test}");
        let result = done(&output);
        assert_eq!(result.status, Status::Failed);
        let error = result.error.unwrap();
        assert!(error.starts_with("refused to run: "), "{error}");
        assert!(error.ends_with("Tau runs a CLI on its subscription login only"), "{error}");
        assert!(!error.contains("sk-fake"), "{error}");
        assert!(!scratch_path(&test).join("args.txt").exists(), "{test}: the CLI was run");
    }
}

#[test]
fn a_stop_signal_during_the_login_check_stops_it_and_prints_done() {
    let test = "cli-slow-login";
    let mut command = tau(test, &["--engine", "claude-code", "--model", "m", "ok"]);
    fs::write(scratch_path(test).join("login"), "slow").unwrap();
    let started = Instant::now();
    let child = command.spawn().unwrap();
    let status_command = recorded_pid(&scratch_path(test), "status.pid");
    send_signal(child.id(), "-TERM");
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert_eq!(done(&output).status, Status::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    wait_until(|| !is_alive(status_command));
    assert!(!scratch_path(test).join("args.txt").exists(), "the CLI was run");
}

#[cfg(target_os = "linux")]
#[test]
fn a_stop_signal_while_the_prompt_is_read_still_prints_done() {
    const SIGTERM_BIT: u64 = 1 << (libc::SIGTERM - 1);
    let mut command = tau("cli-early-stop", &["--engine", "claude-code", "--model", "m", "-"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    // Held open to the end: the prompt never arrives, so only the signal can end the wait.
    let stdin = child.stdin.take().unwrap();
    let status_file = format!("/proc/{}/status", child.id());
    wait_until(|| {
        let status = fs::read_to_string(&status_file).unwrap();
        let caught = status.lines().find_map(|line| line.strip_prefix("SigCgt:")).unwrap();
        u64::from_str_radix(caught.trim(), 16).unwrap() & SIGTERM_BIT != 0
    });
    send_signal(child.id(), "-TERM");
    let output = child.wait_with_output().unwrap();
    drop(stdin);
    assert_eq!(output.status.code(), Some(130));
    assert_eq!(events(&output).len(), 1);
    assert_eq!(done(&output).status, Status::Cancelled);
    assert!(!scratch_path("cli-early-stop").join("args.txt").exists(), "the CLI was run");
}

#[test]
fn a_parent_that_ignores_sigchld_does_not_break_the_run() {
    let mut command = tau("cli-sigchld", &["--engine", "claude-code", "--model", "m", "ok"]);
    let ignore_sigchld = || {
        let previous = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        if previous == libc::SIG_ERR { Err(io::Error::last_os_error()) } else { Ok(()) }
    };
    let output = unsafe { command.pre_exec(ignore_sigchld) }.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    let result = done(&output);
    assert_eq!((result.status, result.error), (Status::Ok, None));
}
