//! Run trees through the `tau` binary and the fake CLIs: no model is called.

mod common;

use std::env;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use common::{fake_dir, scratch};
use serde_json::{Value, json};

/// Runs a claude-code root named `boss` to its own exit and returns its done line.
fn run_root(dir: &Path, prompt: &str, envs: &[(&str, &str)]) -> Value {
    let path = format!("{}:/usr/bin:/bin", fake_dir().display());
    let mut command = common::isolated_cli(env!("CARGO_BIN_EXE_tau"));
    command.args([
        "run",
        "--engine",
        "claude-code",
        "--model",
        "m",
        "--effort",
        "high",
        "--time-limit",
        "10",
        prompt,
    ]);
    command.env("PATH", path).env("TAU_NAME", "boss").env("CODEX_HOME", dir.join("codex-home"));
    command.envs(envs.iter().copied()).current_dir(dir).stdin(Stdio::null());
    // A file, not a pipe: a detached run holding a pipe open would hide an early root exit.
    command.stdout(File::create(dir.join("root.jsonl")).unwrap());
    let mut root = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let status = loop {
        if let Some(status) = root.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            root.kill().unwrap();
            root.wait().unwrap();
            panic!("the root did not exit within 12s");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let done = json_lines(&dir.join("root.jsonl")).pop().expect("the root printed nothing");
    assert_eq!(done["type"], "done", "{done}");
    assert_eq!(done["status"], "ok", "{done}");
    assert_eq!(status.code(), Some(0));
    done
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

fn json_lines(path: &Path) -> Vec<Value> {
    let parse = |line| serde_json::from_str(line).unwrap_or_else(|err| panic!("{line}: {err}"));
    read(path).lines().map(parse).collect()
}

fn only_line(path: &Path) -> Value {
    let mut lines = json_lines(path);
    assert_eq!(lines.len(), 1, "{}: {lines:?}", path.display());
    lines.remove(0)
}

fn env_value(path: &Path, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    read(path).lines().find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
}

fn assert_lineage(dir: &Path, child: &str) {
    let root = dir.join("env.txt");
    assert_eq!(env_value(&root, "TAU_RUN").as_deref(), Some("boss"));
    assert_eq!(env_value(&root, "TAU_DEPTH").as_deref(), Some("0"));
    assert_eq!(env_value(&root, "TAU_PARENT"), None);
    let inner = dir.join("child/env.txt");
    assert_ne!(child, "boss");
    assert_eq!(env_value(&inner, "TAU_RUN").as_deref(), Some(child));
    assert_eq!(env_value(&inner, "TAU_DEPTH").as_deref(), Some("1"));
    assert_eq!(env_value(&inner, "TAU_PARENT").as_deref(), Some("boss"));
}

fn assert_messages(dir: &Path, child: &str) {
    assert_eq!(read(&dir.join("empty-inbox.txt")), "");
    assert_eq!(read(&dir.join("empty-hook.txt")), "");
    let hook = only_line(&dir.join("hook.json"));
    let output = &hook["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], "PostToolUse", "{hook}");
    let context = output["additionalContext"].as_str().expect("no additionalContext");
    assert!(context.contains("ping") && context.contains(child), "{context}");

    let got = only_line(&dir.join("child/got.txt"));
    assert_eq!((&got["from"], &got["to"]), (&json!("boss"), &json!(child)), "{got}");
    assert_eq!(got["text"], "pong");

    let auto = only_line(&dir.join("done-inbox.txt"));
    assert_eq!((&auto["from"], &auto["to"]), (&json!(child), &json!("boss")), "{auto}");
    let text = auto["text"].as_str().expect("no text");
    assert!(text.contains("ok") && text.contains("reply: tree-child"), "{text}");
}

fn assert_claude_bus_args(dir: &Path) {
    let args = read(&dir.join("args.txt"));
    assert!(args.contains("--disallowedTools\nTask,Agent,Workflow\n"), "{args}");
    let settings = args.lines().find_map(|arg| arg.strip_prefix("--settings="));
    let settings: Value = serde_json::from_str(settings.expect("no --settings=")).unwrap();
    let hooks = &settings["hooks"]["PostToolUse"];
    assert!(hooks.to_string().contains(r#""command":"tau inbox --hook""#), "{settings}");
}

#[test]
fn absolute_launch_without_tau_on_path_supports_helpers_hooks_and_totals() {
    let dir = scratch("tree-exchange");
    let done = run_root(&dir, "tree-root", &[]);
    let child = read(&dir.join("child.id")).trim().to_string();
    assert_lineage(&dir, &child);
    assert_messages(&dir, &child);
    assert_claude_bus_args(&dir);

    let peers = json_lines(&dir.join("peers.txt"));
    let peer = peers.iter().find(|peer| peer["id"] == child.as_str()).expect("child not listed");
    assert_eq!(peer["parent"], "boss", "{peer}");
    assert_eq!(peer["status"], "running", "{peer}");
    assert_eq!(peer["task"], "child task", "{peer}");
    assert_eq!((&peer["engine"], &peer["effort"]), (&json!("codex"), &json!("high")), "{peer}");

    let waited = only_line(&dir.join("waited.txt"));
    assert_eq!((&waited["type"], &waited["status"]), (&json!("done"), &json!("ok")), "{waited}");
    assert_eq!((&waited["id"], &waited["parent"]), (&json!(child), &json!("boss")), "{waited}");
    assert_eq!(waited["final_text"], "reply: tree-child");
    assert_eq!(waited["total_tokens"], 30070);
    assert_eq!(waited["children"], json!([]));

    // Claude's 4 + 80 + 200 + 20, plus the child's 30070; codex reports no cost.
    assert_eq!(done["id"], "boss");
    assert_eq!(done["children"], json!([child]));
    assert_eq!(done["total_tokens"], 30374);
    assert_eq!(done["total_cost_usd"], 0.0125);
}

/// `tau` is a wrapper beside the real binary and Codex's login shell resets `PATH`.
#[test]
fn a_login_shell_that_resets_path_reaches_the_tau_wrapper_through_tau_path() {
    let dir = scratch("tree-login-shell");
    let (bin, home) = (dir.join("bin"), dir.join("home"));
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_tau"), bin.join("tau.bin")).unwrap();
    let wrapper = r#"#!/bin/sh
echo "$*" >> "$0.log"
exec "$0.bin" "$@"
"#;
    fs::write(bin.join("tau"), wrapper).unwrap();
    fs::set_permissions(bin.join("tau"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(home.join(".bash_profile"), "PATH=/nonexistent\n").unwrap();

    let path = format!("{}:/usr/bin:/bin", fake_dir().display());
    let status = common::isolated_cli(bin.join("tau").to_str().unwrap())
        .args(["run", "--engine", "codex", "--model", "m", "--effort", "high"])
        .args(["--time-limit", "10", "login-shell"])
        .env("PATH", &path)
        .env("HOME", &home)
        .env("CODEX_HOME", dir.join("codex-home"))
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(File::create(dir.join("root.jsonl")).unwrap())
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
    let done = json_lines(&dir.join("root.jsonl")).pop().expect("the root printed nothing");
    assert_eq!((&done["type"], &done["status"]), (&json!("done"), &json!("ok")), "{done}");

    // The launch PATH, Tau's directory first, survives in TAU_PATH and the prompt points at it.
    let launched = format!("{}:{path}", bin.display());
    assert_eq!(env_value(&dir.join("env.txt"), "TAU_PATH"), Some(launched));
    assert!(read(&dir.join("prompt.txt")).contains(r#"tau commands (PATH="$TAU_PATH")"#));

    // The login shell lost `tau`; with TAU_PATH the helper runs and returns its report.
    assert_eq!(read(&dir.join("bare.code")).trim(), "127", "{}", read(&dir.join("bare.err")));
    assert_eq!(read(&dir.join("restored.code")).trim(), "0", "{}", read(&dir.join("restored.err")));
    let child = json_lines(&dir.join("child.jsonl")).pop().expect("the helper printed nothing");
    assert_eq!(child["status"], "ok", "{child}");
    assert_eq!(child["final_text"], "reply: ok");
    assert_eq!(done["children"], json!([child["id"]]));

    // Both the root and the helper request went through the wrapper, not around it.
    let calls = read(&bin.join("tau.log"));
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].ends_with("login-shell"), "{calls:?}");
    assert_eq!(calls[1], "run --engine codex --model m --effort high --cwd child ok");
}

#[test]
fn the_root_outlives_its_engine_until_a_queued_follow_up_finishes() {
    let dir = scratch("tree-after");
    let done = run_root(&dir, "after-root", &[]);
    assert!(dir.join("second/followup.done").exists(), "the root left before the follow-up");

    let spawned = read(&dir.join("children.txt"));
    let mut expected: Vec<&str> = spawned.lines().collect();
    let children = done["children"].as_array().expect("no children");
    let mut children: Vec<&str> = children.iter().filter_map(Value::as_str).collect();
    expected.sort_unstable();
    children.sort_unstable();
    assert_eq!(expected.len(), 2, "{spawned}");
    assert_eq!(children, expected);
    assert_eq!(done["total_tokens"], 304 + 2 * 30070);
}

#[test]
fn a_max_depth_in_the_environment_refuses_a_deeper_run() {
    let dir = scratch("tree-depth");
    let done = run_root(&dir, "depth-root", &[("TAU_MAX_DEPTH", "0")]);
    assert_eq!(read(&dir.join("refused.code")).trim(), "2");
    assert_eq!(read(&dir.join("refused.out")), "");
    let error = read(&dir.join("refused.err"));
    assert!(error.to_lowercase().contains("depth"), "{error}");
    assert_eq!(done["children"], json!([]));
}

#[test]
fn stopping_the_root_during_drain_stops_its_detached_helper() {
    let dir = scratch("tree-stop");
    let bin = Path::new(env!("CARGO_BIN_EXE_tau")).parent().unwrap();
    let path = format!("{}:{}:{}", fake_dir().display(), bin.display(), env::var("PATH").unwrap());
    let mut root = common::isolated_cli(env!("CARGO_BIN_EXE_tau"))
        .args(["run", "--engine", "claude-code", "--model", "m", "--effort", "high", "stop-root"])
        .env("PATH", path)
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = common::recorded_pid(&dir.join("child"), "grandchild.pid");
    common::send_signal(root.id(), "-TERM");
    common::wait_until(|| root.try_wait().unwrap().is_some());
    let out = root.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    common::wait_until(|| !common::is_alive(pid));
}
