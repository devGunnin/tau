//! The library against fake CLIs: no model is called.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant};

use common::{fake_spec, is_alive, recorded, recorded_pid, send_signal, wait_until};
use tau::{Engine, Error, Event, PREAMBLE, RunSpec, Status, Tokens};

const CLAUDE_SESSION: &str = "11111111-1111-4111-8111-111111111111";
const CODEX_THREAD: &str = "22222222-2222-4222-8222-222222222222";
const AGY_CONVERSATION: &str = "33333333-3333-4333-8333-333333333333";

#[test]
fn claude_run_streams_events_and_captures_tokens_and_cost() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-ok", "ok alpha");
    let events: Vec<Event> = tau::start(spec.clone()).unwrap().collect();

    let total = Tokens { input: 4, output: 80, cache_read: 200, cache_write: 20 };
    assert_eq!(events[0], Event::Session { id: CLAUDE_SESSION.into() });
    assert_eq!(events[1], Event::Text { text: "Checking.".into() });
    assert_eq!(events[2], Event::Tool { name: "Bash".into(), summary: "echo hi".into() });
    assert!(events.contains(&Event::Text { text: "reply: ok alpha".into() }));
    assert!(events.contains(&Event::Usage { tokens: total, cost_usd: Some(0.0125) }));
    let Some(Event::Done(done)) = events.last() else { panic!("no done event: {events:?}") };
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, "reply: ok alpha");
    assert_eq!(done.tokens, total);
    assert_eq!(done.cost_usd, Some(0.0125));
    assert_eq!(done.session.as_deref(), Some(CLAUDE_SESSION));
    assert_eq!((done.error.as_ref(), done.warning.as_ref()), (None, None));

    assert_eq!(recorded(&spec, "prompt.txt"), "ok alpha");
    let args = recorded(&spec, "args.txt");
    assert!(args.contains("--dangerously-skip-permissions\n"), "{args}");
    assert!(args.ends_with(&format!("--append-system-prompt={PREAMBLE}\n")), "{args}");
}

#[test]
fn claude_resume_passes_the_session_and_adds_no_text_of_its_own() {
    let mut spec = fake_spec(Engine::ClaudeCode, "claude-resume", "ok again");
    spec.resume = Some("0a0a0a0a-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into());
    spec.model = Some("opus".into());
    spec.effort = Some("high".into());
    let done = tau::run(spec.clone()).unwrap();

    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.session, spec.resume);
    let args = recorded(&spec, "args.txt");
    let expected = "--model=opus\n--effort=high\n--resume=0a0a0a0a-aaaa-4aaa-8aaa-aaaaaaaaaaaa\n";
    assert!(args.ends_with(expected), "{args}");
    assert!(!args.contains("--append-system-prompt"), "{args}");
}

#[test]
fn codex_run_streams_events_and_captures_tokens() {
    let mut spec = fake_spec(Engine::Codex, "codex-ok", "ok beta");
    spec.extra_system = Some("Be terse.".into());
    let events: Vec<Event> = tau::start(spec.clone()).unwrap().collect();

    let total = Tokens { input: 3657, output: 45, cache_read: 26368, cache_write: 0 };
    let tool =
        Event::Tool { name: "command_execution".into(), summary: "/bin/sh -lc 'echo hi'".into() };
    assert_eq!(events[0], Event::Session { id: CODEX_THREAD.into() });
    assert_eq!(events[1], Event::Text { text: "Running it.".into() });
    assert_eq!(events[2], tool);
    assert_eq!(events[4], Event::Usage { tokens: total, cost_usd: None });
    let Some(Event::Done(done)) = events.last() else { panic!("no done event: {events:?}") };
    assert_eq!(events.len(), 6, "{events:?}");
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, "reply: ok beta");
    assert_eq!((done.tokens, done.cost_usd), (total, None));
    assert_eq!(done.session.as_deref(), Some(CODEX_THREAD));

    assert_eq!(recorded(&spec, "prompt.txt"), format!("{PREAMBLE}\n\nBe terse.\n\nok beta"));
    let args = recorded(&spec, "args.txt");
    let fixed = "exec\n--json\n--dangerously-bypass-approvals-and-sandbox\n\
                 --skip-git-repo-check\n-c\nmodel_provider=\"openai\"\n-c\nagents.enabled=false\n\
                 -c\nfeatures.multi_agent=false\n-c\nfeatures.multi_agent_v2=false\n-\n";
    assert_eq!(args, fixed);
}

#[test]
fn agy_run_streams_events_and_counts_only_this_runs_steps() {
    let spec = fake_spec(Engine::Agy, "agy-ok", "ok gamma");
    let events: Vec<Event> = tau::start(spec.clone()).unwrap().collect();

    let total = Tokens { input: 11812, output: 116, cache_read: 7776, cache_write: 0 };
    assert_eq!(events[0], Event::Session { id: AGY_CONVERSATION.into() });
    assert_eq!(events[1], Event::Text { text: "Running it.".into() });
    assert_eq!(events[3], Event::Tool { name: "run_command".into(), summary: "echo hi".into() });
    assert_eq!(events[4], Event::Text { text: "done".into() });
    let Some(Event::Done(done)) = events.last() else { panic!("no done event: {events:?}") };
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, "done");
    assert_eq!((done.tokens, done.cost_usd), (total, None));
    assert_eq!(done.session.as_deref(), Some(AGY_CONVERSATION));

    let sent: serde_json::Value = serde_json::from_str(&recorded(&spec, "prompt.txt")).unwrap();
    assert_eq!(sent["message"]["content"], format!("{PREAMBLE}\n\nok gamma"));
    let args = recorded(&spec, "args.txt");
    assert!(args.starts_with("--print=\n--input-format=stream-json\n"), "{args}");

    let mut resumed = fake_spec(Engine::Agy, "agy-resume", "again");
    resumed.resume = Some("0b0b0b0b-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into());
    resumed.model = Some("gemini-4-neon".into());
    resumed.effort = Some("high".into());
    let done = tau::run(resumed.clone()).unwrap();
    assert_eq!((done.status, done.tokens), (Status::Ok, total));
    assert_eq!(done.session, resumed.resume);
    let args = recorded(&resumed, "args.txt");
    let expected = "--model=gemini-4-neon\n--effort=high\n--conversation=0b0b0b0b-bbbb-4bbb-8bbb-bbbbbbbbbbbb\n";
    assert!(args.ends_with(expected), "{args}");
    assert!(!recorded(&resumed, "prompt.txt").contains(PREAMBLE));
}

#[test]
fn a_run_ends_soon_after_its_result_and_stops_what_the_agent_left_running() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-background", "background job");
    let started = Instant::now();
    let done = tau::run(spec.clone()).unwrap();
    // The background sleep would hold the CLI for 30s, and the time limit is 15s.
    assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
    assert_eq!((done.status, done.error), (Status::Ok, None));
    assert_eq!(done.final_text, "reply: background job");
    let leftover = recorded_pid(spec.cwd.as_ref().unwrap(), "grandchild.pid");
    wait_until(|| !is_alive(leftover));
}

#[test]
fn a_resumed_claude_run_waits_for_the_prompt_result_after_task_notifications() {
    let mut spec = fake_spec(Engine::ClaudeCode, "claude-resumed", "resumed work");
    spec.resume = Some(CLAUDE_SESSION.into());
    let done = tau::run(spec.clone()).unwrap();

    assert_eq!((done.status, done.error), (Status::Ok, None));
    assert_eq!(done.final_text, "reply: resumed work");
    let total = Tokens { input: 4, output: 80, cache_read: 200, cache_write: 20 };
    assert_eq!((done.tokens, done.cost_usd), (total, Some(0.0125)));
    let leftover = recorded_pid(spec.cwd.as_ref().unwrap(), "grandchild.pid");
    wait_until(|| !is_alive(leftover));
}

#[test]
fn codex_can_reconnect_and_finish_after_a_stream_error() {
    let spec = fake_spec(Engine::Codex, "codex-reconnect", "reconnect");
    let done = tau::run(spec).unwrap();

    assert_eq!((done.status, done.error), (Status::Ok, None));
    assert_eq!(done.final_text, "reply: reconnect");
    assert_eq!(done.tokens.output, 45);
}

#[test]
fn engine_errors_end_the_run_failed_with_the_reason() {
    let claude = tau::run(fake_spec(Engine::ClaudeCode, "claude-fail", "fail")).unwrap();
    assert_eq!(claude.status, Status::Failed);
    assert_eq!(claude.error.as_deref(), Some("Not logged in · Please run /login"));
    assert_eq!(claude.session.as_deref(), Some(CLAUDE_SESSION));

    let codex = tau::run(fake_spec(Engine::Codex, "codex-fail", "fail")).unwrap();
    assert_eq!(codex.status, Status::Failed);
    assert_eq!(codex.error.as_deref(), Some("usage limit reached"));

    let agy = tau::run(fake_spec(Engine::Agy, "agy-fail", "fail")).unwrap();
    assert_eq!(agy.status, Status::Failed);
    assert_eq!(agy.error.as_deref(), Some("quota exhausted"));
    assert_eq!(agy.session.as_deref(), Some(AGY_CONVERSATION));
}

#[test]
fn a_crash_or_a_silent_exit_is_failed_and_quotes_stderr() {
    let crash = tau::run(fake_spec(Engine::ClaudeCode, "claude-crash", "crash")).unwrap();
    assert_eq!(crash.status, Status::Failed);
    let error = crash.error.unwrap();
    assert_eq!(error, "claude ended without a result (exit status: 3): boom: something broke");

    let silent = tau::run(fake_spec(Engine::ClaudeCode, "claude-silent", "silent")).unwrap();
    assert_eq!(silent.status, Status::Failed);
    assert_eq!(silent.error.as_deref(), Some("claude ended without a result (exit status: 0)"));
    assert_eq!(silent.tokens, Tokens::default());
}

#[test]
fn unknown_and_non_json_output_is_skipped() {
    let done = tau::run(fake_spec(Engine::ClaudeCode, "claude-noise", "noise x")).unwrap();
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, "reply: noise x");
    assert_eq!(done.error, None);
}

#[test]
fn a_prompt_larger_than_a_pipe_buffer_arrives_whole() {
    let prompt = format!("count {}", "x".repeat(300_000));
    let done = tau::run(fake_spec(Engine::ClaudeCode, "claude-big", &prompt)).unwrap();
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, prompt.len().to_string());
}

#[test]
fn a_finished_run_releases_stdin_held_by_a_background_process() {
    let prompt = "x".repeat(300_000);
    let mut spec = fake_spec(Engine::ClaudeCode, "claude-linger-stdin", &prompt);
    let dir = spec.cwd.as_ref().unwrap().clone();
    let program = dir.join("claude");
    fs::write(
        &program,
        r#"#!/bin/sh
if [ "$1 $2" = "auth status" ]; then
  echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
  exit 0
fi
exec 3<&0
(
  for attempt in $(seq 250); do
    if [ -f read-prompt ]; then
      wc -c <&3 > bytes.tmp && mv bytes.tmp bytes
      exit
    fi
    sleep 0.02
  done
) </dev/null >/dev/null 2>&1 &
echo '{"type":"result","subtype":"success","is_error":false,"result":"finished"}'
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    spec.program = Some(program);

    let done = tau::run(spec).unwrap();
    assert_eq!((done.status, done.final_text.as_str()), (Status::Ok, "finished"));
    fs::write(dir.join("read-prompt"), "").unwrap();
    let bytes = dir.join("bytes");
    wait_until(|| bytes.exists());
    let bytes = fs::read_to_string(bytes).unwrap().trim().parse::<usize>().unwrap();
    assert!(bytes < prompt.len(), "the writer kept sending the prompt after Done: {bytes}");
}

#[test]
fn the_time_limit_stops_the_run() {
    for (engine, test) in [(Engine::ClaudeCode, "claude-limit"), (Engine::Codex, "codex-limit")] {
        let mut spec = fake_spec(engine, test, "hang");
        spec.time_limit = Some(Duration::from_millis(300));
        let started = Instant::now();
        let done = tau::run(spec).unwrap();

        assert_eq!(done.status, Status::TimedOut);
        assert_eq!(done.error.as_deref(), Some("time limit of 0.3s reached"));
        assert_eq!(done.final_text, "working on it");
        assert!(done.session.is_some());
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }
}

#[test]
fn steady_output_does_not_put_off_the_time_limit() {
    let mut spec = fake_spec(Engine::ClaudeCode, "claude-flood", "flood");
    spec.time_limit = Some(Duration::from_millis(20));
    let done = tau::run(spec).unwrap();
    assert_eq!(done.status, Status::TimedOut);
    assert_ne!(done.final_text, "flooded");
    assert!(done.seconds < 3.0, "{}", done.seconds);
}

#[test]
fn wait_returns_the_result_after_the_events_were_read() {
    let mut run = tau::start(fake_spec(Engine::ClaudeCode, "claude-wait", "ok eta")).unwrap();
    let events: Vec<Event> = run.by_ref().collect();
    let Some(Event::Done(last)) = events.last() else { panic!("no done event: {events:?}") };
    let done = run.wait();
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, last.final_text);
}

#[test]
fn a_cli_off_its_subscription_login_is_refused_and_never_run() {
    for (engine, login) in [
        (Engine::ClaudeCode, "api"),
        (Engine::Codex, "api"),
        (Engine::Agy, "api"),
        (Engine::ClaudeCode, "failing"),
        (Engine::Codex, "failing"),
    ] {
        let test = format!("{}-login-{login}", engine.name());
        let spec = fake_spec(engine, &test, "ok");
        let dir = spec.cwd.clone().unwrap();
        fs::write(dir.join("login"), login).unwrap();
        let done = tau::run(spec).unwrap();
        assert_eq!(done.status, Status::Failed, "{test}");
        let error = done.error.unwrap();
        assert!(error.starts_with("refused to run: "), "{error}");
        assert!(error.ends_with("subscription login only"), "{error}");
        assert!(!dir.join("args.txt").exists(), "{test}: the CLI was run");
    }
}

#[test]
fn the_login_check_can_be_cancelled_and_obeys_the_time_limit() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-slow-login-cancel", "ok");
    let dir = spec.cwd.clone().unwrap();
    fs::write(dir.join("login"), "slow").unwrap();
    let run = tau::start(spec).unwrap();
    let status_command = recorded_pid(&dir, "status.pid");
    run.cancel();
    let done = run.wait();
    assert_eq!((done.status, done.error), (Status::Cancelled, None));
    wait_until(|| !is_alive(status_command));

    let mut spec = fake_spec(Engine::ClaudeCode, "claude-slow-login-limit", "ok");
    let dir = spec.cwd.clone().unwrap();
    fs::write(dir.join("login"), "slow").unwrap();
    spec.time_limit = Some(Duration::from_millis(200));
    let done = tau::run(spec).unwrap();
    assert_eq!(done.status, Status::TimedOut);
    assert_eq!(done.error.as_deref(), Some("time limit of 0.2s reached"));
    assert!(done.seconds < 3.0, "{}", done.seconds);
    assert!(!dir.join("args.txt").exists(), "the CLI was run");
}

#[test]
fn a_process_left_by_the_login_check_does_not_hold_the_run_up() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-login-helper", "ok theta");
    let dir = spec.cwd.clone().unwrap();
    fs::write(dir.join("login"), "helper").unwrap();
    let done = tau::run(spec).unwrap();
    assert_eq!(done.status, Status::Ok, "{:?}", done.error);
    assert!(done.seconds < 3.0, "{}", done.seconds);
    let helper = recorded_pid(&dir, "helper.pid");
    assert!(is_alive(helper), "the helper that held the status pipes is gone");
    send_signal(helper, "-KILL");
}

#[test]
fn cancel_stops_the_whole_process_tree() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-tree", "tree");
    let run = tau::start(spec.clone()).unwrap();
    let cli = recorded_pid(spec.cwd.as_ref().unwrap(), "self.pid");
    let grandchild = recorded_pid(spec.cwd.as_ref().unwrap(), "grandchild.pid");
    assert!(is_alive(cli) && is_alive(grandchild));

    let started = Instant::now();
    run.cancel();
    let done = run.wait();

    assert_eq!(done.status, Status::Cancelled);
    assert_eq!(done.error, None);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    wait_until(|| !is_alive(cli) && !is_alive(grandchild));
}

#[test]
fn cancel_from_another_thread_kills_a_cli_that_ignores_sigterm() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-stubborn", "stubborn");
    let mut run = tau::start(spec).unwrap();
    assert!(matches!(run.next(), Some(Event::Session { .. })));
    let canceller = run.canceller();
    let started = Instant::now();
    thread::spawn(move || canceller.cancel());
    let done = run.wait();

    assert_eq!(done.status, Status::Cancelled);
    let elapsed = started.elapsed();
    assert!(elapsed > Duration::from_secs(2) && elapsed < Duration::from_secs(6), "{elapsed:?}");
}

#[test]
fn a_clean_exit_leaves_the_agents_background_processes_running() {
    let spec = fake_spec(Engine::ClaudeCode, "claude-linger", "linger");
    let started = Instant::now();
    let done = tau::run(spec.clone()).unwrap();
    let grandchild = recorded_pid(spec.cwd.as_ref().unwrap(), "grandchild.pid");

    // The background process holds the output pipes open; the run must not wait for it.
    assert_eq!(done.status, Status::Ok);
    assert_eq!(done.final_text, "reply: linger");
    assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
    assert!(is_alive(grandchild), "a clean exit must not reap the agent's processes");
    send_signal(grandchild, "-KILL");
}

#[test]
fn many_runs_in_parallel_stay_separate() {
    const RUNS: usize = 48;
    let started = Instant::now();
    let runs: Vec<_> = (0..RUNS)
        .map(|i| {
            let engine = if i % 2 == 0 { Engine::ClaudeCode } else { Engine::Codex };
            tau::start(fake_spec(engine, &format!("parallel-{i}"), &format!("ok run-{i}"))).unwrap()
        })
        .collect();
    for (i, run) in runs.into_iter().enumerate() {
        let done = run.wait();
        assert_eq!(done.status, Status::Ok, "run {i}: {:?}", done.error);
        assert_eq!(done.final_text, format!("reply: ok run-{i}"));
    }
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

#[test]
fn a_missing_cli_fails_the_run_and_a_bad_spec_is_an_error() {
    let mut spec = RunSpec::new(Engine::Codex, "hi");
    spec.program = Some("/no/such/tau-cli".into());
    let done = tau::run(spec).unwrap();
    assert_eq!(done.status, Status::Failed);
    assert!(done.error.unwrap().starts_with("could not start /no/such/tau-cli: "));

    let Err(err) = tau::run(RunSpec::new(Engine::Codex, " ")) else { panic!("expected an error") };
    assert!(matches!(err, Error::Invalid(_)));
    assert_eq!(err.to_string(), "invalid run: the prompt is empty");
}

/// Real model calls: run by hand with `cargo test -- --ignored smoke`.
fn smoke(engine: Engine) {
    let mut spec = RunSpec::new(engine, "Run `echo tau` in the shell, then reply with exactly: ok");
    spec.cwd = Some(common::scratch(&format!("smoke-{}", engine.name())));
    spec.time_limit = Some(Duration::from_secs(300));
    let first = tau::run(spec.clone()).unwrap();
    assert_eq!(first.status, Status::Ok, "{:?}", first.error);
    assert!(first.final_text.to_lowercase().contains("ok"), "{}", first.final_text);
    assert!(first.tokens.total() > 0);

    spec.prompt = "What did the command print? Reply with that one word.".into();
    spec.resume = first.session;
    let second = tau::run(spec).unwrap();
    assert_eq!(second.status, Status::Ok, "{:?}", second.error);
    assert!(second.final_text.contains("tau"), "{}", second.final_text);
    assert_eq!(second.warning, None);
}

#[test]
#[ignore = "calls the real Claude Code CLI"]
fn smoke_claude_code() {
    smoke(Engine::ClaudeCode);
}

#[test]
#[ignore = "calls the real Codex CLI"]
fn smoke_codex() {
    smoke(Engine::Codex);
}

#[test]
#[ignore = "calls the real agy CLI"]
fn smoke_agy() {
    smoke(Engine::Agy);
}
