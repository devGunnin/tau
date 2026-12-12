//! A separate test binary because changing directory affects the whole process.

mod common;

use std::env;
use std::fs;
use std::time::Duration;

use common::{fake_spec, recorded_pid, scratch};
use pneuma::{Engine, Status};

#[test]
fn relative_cwd_survives_a_host_chdir_during_login() {
    let mut spec = fake_spec(Engine::ClaudeCode, "relative-cwd", "ok from relative cwd");
    let work = spec.cwd.take().unwrap();
    let elsewhere = scratch("relative-cwd-elsewhere");
    fs::write(work.join("login"), "gated").unwrap();
    env::set_current_dir(work.parent().unwrap()).unwrap();
    spec.cwd = Some(work.file_name().unwrap().into());
    spec.time_limit = Some(Duration::from_secs(3));

    let run = pneuma::start(spec).unwrap();
    recorded_pid(&work, "status.pid");
    env::set_current_dir(&elsewhere).unwrap();
    fs::write(work.join("continue-login"), "").unwrap();
    let done = run.wait();

    assert_eq!(done.status, Status::Ok, "{:?}", done.error);
    assert_eq!(fs::read_to_string(work.join("prompt.txt")).unwrap(), "ok from relative cwd");
    assert!(!elsewhere.join("prompt.txt").exists());
}
