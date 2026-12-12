//! Alone in its own test binary, so that no other test's threads or files are counted.
#![cfg(target_os = "linux")]

mod common;

use std::fs;

use common::{fake_spec, is_alive, recorded_pid, send_signal, wait_until};
use pneuma::{Engine, Status};

fn entries(dir: &str) -> usize {
    fs::read_dir(dir).unwrap().count()
}

#[test]
fn a_finished_run_frees_its_threads_and_pipes_while_a_background_process_lives() {
    let before = (entries("/proc/self/task"), entries("/proc/self/fd"));
    let mut background = Vec::new();
    for round in 0..3 {
        let spec = fake_spec(Engine::ClaudeCode, &format!("threads-{round}"), "linger");
        let dir = spec.cwd.clone().unwrap();
        let done = pneuma::run(spec).unwrap();
        assert_eq!(done.status, Status::Ok, "{:?}", done.error);
        background.push(recorded_pid(&dir, "grandchild.pid"));
    }
    wait_until(|| (entries("/proc/self/task"), entries("/proc/self/fd")) == before);
    for pid in background {
        assert!(is_alive(pid), "the background process holding the pipes is gone");
        send_signal(pid, "-KILL");
    }
}
