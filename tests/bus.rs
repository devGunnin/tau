//! Standalone server, including real HTTP clients and restart from the journal.
mod common;

use common::{fake_dir, scratch, wait_until};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pneuma");

struct Server {
    process: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

fn command(dir: &Path) -> Command {
    let mut cmd = common::isolated_cli(BIN);
    let path = format!(
        "{}:{}:{}",
        fake_dir().display(),
        Path::new(BIN).parent().unwrap().display(),
        env::var("PATH").unwrap()
    );
    cmd.current_dir(dir).env("PATH", path);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

fn output(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(6);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("bus command hung");
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

fn success(child: Child) -> String {
    let out = output(child);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

impl Server {
    fn start(dir: &Path) -> Self {
        Self::with_args(dir, &[])
    }

    fn with_args(dir: &Path, extra: &[&str]) -> Self {
        let process = command(dir)
            .args(["serve", "--listen", "127.0.0.1:0", "--state", "ledger"])
            .args(extra)
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut server = Self { process, url: String::new() };
        let stdout = server.process.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            tx.send(BufReader::new(stdout).lines().next().unwrap().unwrap()).unwrap()
        });
        server.url = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(server.url.starts_with("http://127.0.0.1:"));
        server
    }

    fn client(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = command(dir);
        cmd.env("PNEUMA_BUS", &self.url).args(args);
        cmd
    }
    fn call(&self, dir: &Path, args: &[&str]) -> String {
        success(self.client(dir, args).spawn().unwrap())
    }
    fn submit(&self, dir: &Path, id: &str, extra: &[&str], prompt: &str) -> Command {
        let mut cmd = self.client(
            dir,
            &["run", "--detach", "--engine", "claude-code", "--model", "m", "--effort", "high"],
        );
        cmd.env("PNEUMA_NAME", id).args(extra).arg(prompt);
        cmd
    }
    /// Starts `prompt` on `engine` in the subdirectory `id`, which it creates.
    #[cfg(target_os = "linux")]
    fn run_on(&self, dir: &Path, id: &str, engine: &str, prompt: &str) {
        fs::create_dir(dir.join(id)).unwrap();
        let args = ["run", "--detach", "--engine", engine, "--model", "m", "--effort", "high"];
        let child =
            self.client(dir, &args).env("PNEUMA_NAME", id).args(["--cwd", id, prompt]).spawn();
        assert_eq!(success(child.unwrap()).trim(), id);
    }
    fn run(&self, dir: &Path, id: &str, extra: &[&str], prompt: &str) {
        let child = self.submit(dir, id, extra, prompt).spawn().unwrap();
        assert_eq!(success(child).trim(), id);
    }
}

fn values(text: &str) -> Vec<Value> {
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn unknown_recipients_and_inbox_wait_fail_immediately() {
    let dir = scratch("bus-unknown");
    let bus = Server::start(&dir);
    for args in
        [&["send", "missing", "text"][..], &["send", "parent", "text"], &["inbox", "--wait"]]
    {
        let out = output(
            bus.client(&dir, args)
                .env("PNEUMA_RUN", "missing")
                .env("PNEUMA_PARENT", "missing")
                .spawn()
                .unwrap(),
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("unknown run missing"), "{out:?}");
    }
    assert_eq!(fs::read(dir.join("ledger")).unwrap(), b"");
}

#[test]
fn restart_drops_a_torn_tail_but_rejects_corruption_in_the_middle() {
    let dir = scratch("bus-torn");
    let bus = Server::start(&dir);
    bus.run(&dir, "saved", &[], "ok");
    let done = bus.call(&dir, &["wait", "saved"]);
    drop(bus);
    let path = dir.join("ledger");
    let complete = fs::read(&path).unwrap();
    fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\xff").unwrap();
    let bus = Server::start(&dir);
    assert_eq!(fs::read(&path).unwrap(), complete);
    assert_eq!(bus.call(&dir, &["wait", "saved"]), done);
    bus.run(&dir, "next", &[], "ok");
    bus.call(&dir, &["wait", "next"]);
    drop(bus);

    let mut corrupt = b"not json\n".to_vec();
    corrupt.extend(fs::read(&path).unwrap());
    fs::write(&path, &corrupt).unwrap();
    let out = output(command(&dir).args(["serve", "--state", "ledger"]).spawn().unwrap());
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("open state"), "{out:?}");
    assert_eq!(fs::read(&path).unwrap(), corrupt);
}

#[test]
fn a_name_can_reopen_with_unread_messages_after_its_live_run_finishes() {
    let dir = scratch("bus-reuse");
    fs::write(dir.join("login"), "gated").unwrap();
    let bus = Server::start(&dir);
    bus.run(&dir, "orchestrator", &[], "first");
    assert_eq!(values(&bus.call(&dir, &["peers"]))[0]["status"], "running");
    let duplicate = output(bus.submit(&dir, "orchestrator", &[], "duplicate").spawn().unwrap());
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("duplicate run id orchestrator"));
    fs::write(dir.join("continue-login"), "").unwrap();
    let first = bus.call(&dir, &["wait", "orchestrator"]);
    assert_eq!(values(&first)[0]["final_text"], "reply: first");

    success(
        bus.client(&dir, &["send", "orchestrator", "unread"])
            .env("PNEUMA_RUN", "sender")
            .spawn()
            .unwrap(),
    );
    bus.run(&dir, "orchestrator", &[], "second");
    let second = bus.call(&dir, &["wait", "orchestrator"]);
    assert_eq!(values(&second)[0]["final_text"], "reply: second");
    assert_eq!(values(&second)[0]["total_tokens"], values(&first)[0]["total_tokens"]);
    drop(bus);

    let bus = Server::start(&dir);
    assert_eq!(bus.call(&dir, &["wait", "orchestrator"]), second);
    let peers = values(&bus.call(&dir, &["peers"]));
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0]["task"], "second");
    let inbox =
        success(bus.client(&dir, &["inbox"]).env("PNEUMA_RUN", "orchestrator").spawn().unwrap());
    assert_eq!(values(&inbox)[0]["text"], "unread");
}

#[test]
fn detached_root_uses_a_new_session_and_keeps_its_result_in_a_private_log() {
    let dir = scratch("detached-root");
    fs::write(dir.join("login"), "gated").unwrap();
    let mut launcher = command(&dir)
        .args([
            "run",
            "--engine",
            "claude-code",
            "--model",
            "m",
            "--effort",
            "high",
            "--extra-system",
            "--detach",
            "--detach",
            "-",
        ])
        .env("TMPDIR", &dir)
        .env("PNEUMA_NAME", "detached-root")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    launcher.stdin.take().unwrap().write_all(b"count this").unwrap();
    let out = output(launcher);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"detached-root\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    let log = Path::new(stderr.trim().strip_prefix("pneuma: detached log ").unwrap());
    assert_eq!(fs::metadata(log).unwrap().permissions().mode() & 0o777, 0o600);
    let status_pid = common::recorded_pid(&dir, "status.pid");
    let session = unsafe { libc::getsid(status_pid.try_into().unwrap()) };
    assert!(session > 0);
    assert_ne!(session, unsafe { libc::getsid(0) });
    fs::write(dir.join("continue-login"), "").unwrap();
    let mut log_text = String::new();
    wait_until(|| {
        log_text = fs::read_to_string(log).unwrap();
        log_text.ends_with('\n') && log_text.contains("\"type\":\"done\"")
    });
    let done = values(&log_text).pop().unwrap();
    assert_eq!(done["id"], "detached-root");
    assert_eq!(done["status"], "ok");
    assert_eq!(done["final_text"], "10");
}

#[test]
fn auth_stream_inbox_wakeup_consume_once_and_replay() {
    let dir = scratch("bus-message");
    let bus = Server::start(&dir);
    let (url, token) = bus.url.split_once("/#").unwrap();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .into();
    let auth = agent.get(format!("{url}/peers")).call().unwrap_err();
    assert!(matches!(auth, ureq::Error::StatusCode(401)));
    let events = agent
        .get(format!("{url}/events"))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .unwrap();
    bus.run(&dir, "one", &[], "ok");
    let mut stream = BufReader::new(events.into_body().into_reader()).lines();
    let first = values(&stream.next().unwrap().unwrap());
    assert_eq!(first[0]["type"], "register");
    assert_eq!(first[0]["job"]["id"], "one");
    let done = bus.call(&dir, &["wait", "one"]);
    assert_eq!(values(&done)[0]["status"], "ok");
    let inbox =
        |s: &Server, args: &[&str]| s.client(&dir, args).env("PNEUMA_RUN", "one").spawn().unwrap();
    let mut listening = inbox(&bus, &["inbox", "--wait"]);
    thread::sleep(Duration::from_millis(60));
    assert!(listening.try_wait().unwrap().is_none());
    success(inbox(&bus, &["send", "one", "hello"]));
    let lines = values(&success(listening));
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["text"], "hello");
    assert!(lines[0]["ts"].is_number());
    let start = Instant::now();
    assert_eq!(success(inbox(&bus, &["inbox", "--wait", "0.05"])), "");
    assert!(start.elapsed() >= Duration::from_millis(45));
    success(inbox(&bus, &["send", "one", "unread"]));
    drop(bus);
    let bus = Server::start(&dir);
    assert_eq!(bus.call(&dir, &["wait", "one"]), done);
    let replay = values(&success(inbox(&bus, &["inbox"])));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0]["text"], "unread");
    assert_eq!(success(inbox(&bus, &["inbox"])), "");
}

#[test]
fn dependencies_messages_and_wait_follow_engine_completion() {
    let dir = scratch("bus-queue");
    fs::write(dir.join("login"), "gated").unwrap();
    let bus = Server::start(&dir);
    bus.run(&dir, "first", &[], "ok");
    bus.run(&dir, "second", &["--after", "first"], "fail");
    bus.run(&dir, "third", &["--after", "first,second"], "should not run");
    let peers = values(&bus.call(&dir, &["peers"]));
    assert_eq!(peers.len(), 3);
    assert_eq!(peers.iter().filter(|p| p["status"] == "pending").count(), 2);
    let expired =
        output(bus.client(&dir, &["wait", "third", "--timeout", "0.03"]).spawn().unwrap());
    assert!(!expired.status.success());
    assert!(String::from_utf8(expired.stderr).unwrap().contains("timed out"));
    let mut waiting = bus.client(&dir, &["wait", "first", "second", "third"]).spawn().unwrap();
    wait_until(|| dir.join("status.pid").exists());
    assert!(waiting.try_wait().unwrap().is_none());
    success(
        bus.client(&dir, &["send", "second", "queued"]).env("PNEUMA_RUN", "first").spawn().unwrap(),
    );
    fs::write(dir.join("continue-login"), "").unwrap();
    let results = values(&success(waiting));
    assert_eq!(results[0]["status"], "ok");
    assert_eq!(results[1]["status"], "failed");
    assert_eq!(results[2]["status"], "blocked");
    let unread = success(bus.client(&dir, &["inbox"]).env("PNEUMA_RUN", "second").spawn().unwrap());
    assert_eq!(values(&unread)[0]["text"], "queued");
    let changes = values(&fs::read_to_string(dir.join("ledger")).unwrap());
    let position = |id: &str, kind: &str| {
        changes.iter().position(|v| v["id"] == id && v["type"] == kind).unwrap()
    };
    assert!(position("first", "finished") < position("second", "started"));
    // Replay the crash boundary immediately after finishing the prerequisite.
    drop(bus);
    let prefix = changes[..=position("first", "finished")]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    fs::write(dir.join("ledger"), prefix).unwrap();
    let bus = Server::start(&dir);
    let replay = values(&bus.call(&dir, &["wait", "second", "third"]));
    assert_eq!(replay[0]["status"], "failed");
    assert_eq!(replay[1]["status"], "blocked");
}

#[test]
fn cancel_stops_running_and_pending_descendants() {
    let dir = scratch("bus-cancel");
    let bus = Server::start(&dir);
    bus.run(&dir, "root", &[], "tree");
    let child = bus.submit(&dir, "child", &[], "hang").env("PNEUMA_RUN", "root").spawn().unwrap();
    assert_eq!(success(child), "child\n");
    let queued = bus
        .submit(&dir, "later", &["--after", "child"], "ok")
        .env("PNEUMA_RUN", "child")
        .spawn()
        .unwrap();
    assert_eq!(success(queued), "later\n");
    let pid = common::recorded_pid(&dir, "grandchild.pid");
    bus.call(&dir, &["cancel", "root"]);
    let lines = values(&bus.call(&dir, &["wait", "root", "child", "later"]));
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|v| v["status"] == "cancelled"), "{lines:?}");
    wait_until(|| !common::is_alive(pid));
    let inbox = success(bus.client(&dir, &["inbox"]).env("PNEUMA_RUN", "child").spawn().unwrap());
    assert_eq!(values(&inbox)[0]["from"], "later");
}

#[test]
fn shutdown_flushes_the_result_to_a_foreground_reader() {
    let dir = scratch("bus-foreground-stop");
    let mut bus = Server::start(&dir);
    let mut run = bus
        .client(
            &dir,
            &["run", "--engine", "claude-code", "--model", "m", "--effort", "high", "hang"],
        )
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(run.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains("session"));
    common::send_signal(bus.process.id(), "-TERM");
    wait_until(|| bus.process.try_wait().unwrap().is_some());
    let events: Vec<Value> =
        lines.map(|line| serde_json::from_str(&line.unwrap()).unwrap()).collect();
    let result = events.last().unwrap();
    assert_eq!(result["type"], "done");
    assert_eq!(result["status"], "cancelled");
    assert_eq!(run.wait().unwrap().code(), Some(130));
    let log = values(&fs::read_to_string(dir.join("ledger")).unwrap());
    assert_eq!(log.last().unwrap()["done"]["tokens"], result["tokens"]);
}

#[test]
fn stopping_the_server_stops_engines_and_preserves_pending_jobs_for_replay() {
    let dir = scratch("bus-stop");
    let mut bus = Server::start(&dir);
    bus.run(&dir, "running", &[], "tree");
    bus.run(&dir, "next", &["--after", "running"], "ok");
    let pid = common::recorded_pid(&dir, "grandchild.pid");
    common::send_signal(bus.process.id(), "-TERM");
    wait_until(|| bus.process.try_wait().unwrap().is_some());
    wait_until(|| !common::is_alive(pid));
    let log = values(&fs::read_to_string(dir.join("ledger")).unwrap());
    assert!(!log.iter().any(|v| v["id"] == "next" && v["type"] == "finished"));
    drop(bus);
    let restarted = Server::start(&dir);
    let results = values(&restarted.call(&dir, &["wait", "running", "next"]));
    assert_eq!(results[0]["status"], "cancelled");
    assert_eq!(results[1]["status"], "blocked");
}

#[cfg(target_os = "linux")]
#[test]
fn tree_cleanup_drains_login_and_engine_before_wait_returns() {
    let dir = scratch("bus-cleanup");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    fs::write(dir.join("login"), "helper").unwrap();
    bus.run(&dir, "worker", &[], "linger");
    let result = values(&bus.call(&dir, &["wait", "worker"]));
    assert_eq!(result[0]["status"], "ok", "{result:?}");
    assert_eq!(result[0]["final_text"], "reply: linger");
    for name in ["helper.pid", "grandchild.pid"] {
        let pid = common::recorded_pid(&dir, name);
        assert!(!common::is_alive(pid), "{name} still running ({pid})");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn tree_cleanup_survives_forced_stop_and_server_death() {
    for stop in ["cancel", "crash"] {
        let dir = scratch(&format!("bus-cleanup-{stop}"));
        let mut bus = Server::with_args(&dir, &["--cleanup", "tree"]);
        bus.run(&dir, "worker", &[], "escape");
        let leader = common::recorded_pid(&dir, "self.pid");
        let child = common::recorded_pid(&dir, "grandchild.pid");
        let leaf = common::recorded_pid(&dir, "leaf.pid");
        assert!(common::is_alive(leader) && common::is_alive(child) && common::is_alive(leaf));
        if stop == "cancel" {
            bus.call(&dir, &["cancel", "worker"]);
            let result = values(&bus.call(&dir, &["wait", "worker"]));
            assert_eq!(result[0]["status"], "cancelled", "{result:?}");
        } else {
            bus.process.kill().unwrap();
            bus.process.wait().unwrap();
            wait_until(|| !common::is_alive(leaf));
        }
        for pid in [leader, child, leaf] {
            assert!(!common::is_alive(pid), "{stop} left {pid} running");
        }
    }
}

/// What the fake CLIs' `detach-*` modes leave behind, once all of it is running.
#[cfg(target_os = "linux")]
fn detached(dir: &Path) -> Vec<u32> {
    ["group.pid", "session.pid", "leaf.pid"]
        .iter()
        .map(|name| common::recorded_pid(dir, name))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn tree_cleanup_ends_every_engine_run_and_spares_a_concurrent_one() {
    let dir = scratch("bus-cleanup-outcomes");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    for engine in ["claude-code", "codex"] {
        let bystander = format!("{engine}-bystander");
        bus.run_on(&dir, &bystander, engine, "detach-hang");
        let kept = detached(&dir.join(&bystander));
        for (outcome, status) in [("ok", "ok"), ("fail", "failed"), ("hang", "cancelled")] {
            let id = format!("{engine}-{outcome}");
            bus.run_on(&dir, &id, engine, &format!("detach-{outcome}"));
            let started = detached(&dir.join(&id));
            if outcome == "hang" {
                bus.call(&dir, &["cancel", &id]);
            }
            let result = values(&bus.call(&dir, &["wait", &id]));
            assert_eq!(result[0]["status"], status, "{result:?}");
            for pid in started {
                assert!(!common::is_alive(pid), "{id} left {pid} running");
            }
            for &pid in &kept {
                assert!(common::is_alive(pid), "{id} took {bystander}'s {pid} with it");
            }
        }
        bus.call(&dir, &["cancel", &bystander]);
        let result = values(&bus.call(&dir, &["wait", &bystander]));
        assert_eq!(result[0]["status"], "cancelled", "{result:?}");
        for pid in kept {
            assert!(!common::is_alive(pid), "{bystander} left {pid} running");
        }
    }
}
