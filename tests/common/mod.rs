//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use pneuma::{Engine, RunSpec};

pub fn fake_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake")
}

pub fn scratch_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// A fresh, empty working directory for one test.
pub fn scratch(name: &str) -> PathBuf {
    let dir = scratch_path(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A spec that runs the fake CLI of `engine` in its own scratch directory.
pub fn fake_spec(engine: Engine, test: &str, prompt: &str) -> RunSpec {
    let mut spec = RunSpec::new(engine, prompt);
    spec.program = Some(fake_dir().join(engine.program()));
    spec.cwd = Some(scratch(test));
    // A backstop: a test whose stop logic breaks fails in seconds instead of hanging.
    spec.time_limit = Some(Duration::from_secs(15));
    spec
}

pub fn recorded(spec: &RunSpec, file: &str) -> String {
    let path = spec.cwd.as_ref().unwrap().join(file);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The pid a fake CLI writes to `file` in `dir`, once it has written it.
pub fn recorded_pid(dir: &Path, file: &str) -> u32 {
    let mut pid = None;
    wait_until(|| {
        pid = fs::read_to_string(dir.join(file)).ok().and_then(|text| text.trim().parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

pub fn is_alive(pid: u32) -> bool {
    let status = Command::new("kill").args(["-0", &pid.to_string()]).output().unwrap().status;
    status.success()
}

pub fn send_signal(pid: u32, signal: &str) {
    let status = Command::new("kill").args([signal, &pid.to_string()]).status().unwrap();
    assert!(status.success(), "kill {signal} {pid} failed");
}

/// Polls until `condition` holds; panics after five seconds.
pub fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "condition not met within 5s");
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn isolated_cli(binary: &str) -> Command {
    let mut command = Command::new(binary);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PNEUMA_") {
            command.env_remove(key);
        }
    }
    command
}
