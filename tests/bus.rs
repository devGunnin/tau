//! Standalone server, including real HTTP clients and restart from the journal.
mod common;

use common::{fake_dir, scratch, wait_until};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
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
        let process = command(dir)
            .args(["serve", "--listen", "127.0.0.1:0", "--state", "ledger"])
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
    fn run(&self, dir: &Path, id: &str, extra: &[&str], prompt: &str) {
        let child = self.submit(dir, id, extra, prompt).spawn().unwrap();
        assert_eq!(success(child).trim(), id);
    }
}

fn values(text: &str) -> Vec<Value> {
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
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
