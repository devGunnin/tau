#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use pneuma::{Engine, RunSpec, Status, start_reaping};

#[test]
fn cleanup_failure_survives_login_stop_engine_stop_and_parser_failure() {
    let dir = common::scratch("supervisor-errors");
    let supervisor = common::fake_dir().join("supervisor");
    for (mode, expected) in [
        ("login-cancel", Status::Cancelled),
        ("engine-cancel", Status::Cancelled),
        ("login-timeout", Status::TimedOut),
        ("engine-timeout", Status::TimedOut),
        ("parser", Status::Failed),
    ] {
        let mut spec = RunSpec::new(Engine::ClaudeCode, "test");
        spec.cwd = Some(dir.clone());
        spec.program = Some(mode.into());
        let seconds = if expected == Status::TimedOut { 1 } else { 5 };
        spec.time_limit = Some(Duration::from_secs(seconds));
        let run = start_reaping(spec, &supervisor).unwrap();
        if expected == Status::Cancelled {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !dir.join("ready").exists() {
                assert!(Instant::now() < deadline, "{mode} supervisor did not start");
                thread::sleep(Duration::from_millis(5));
            }
            std::fs::remove_file(dir.join("ready")).unwrap();
            run.cancel();
        }
        let done = run.wait();
        assert_eq!(done.status, expected, "{mode}: {done:?}");
        let error = done.error.expect("the supervisor reported an error");
        assert!(error.contains("cleanup failed"), "{mode}: {error}");
        assert!(
            !error.contains("private login diagnostic") && !error.contains("loggedIn"),
            "{error}"
        );
        if expected == Status::TimedOut {
            assert!(error.contains("time limit of 1s reached"), "{error}");
        } else if mode == "parser" {
            assert!(error.contains("error_max_turns"), "{error}");
        }
    }
}

#[test]
fn a_cleanup_failure_after_a_successful_run_is_a_warning() {
    let dir = common::scratch("supervisor-cleanup-warning");
    let mut spec = RunSpec::new(Engine::ClaudeCode, "test");
    spec.cwd = Some(dir);
    spec.program = Some("cleanup-warning".into());
    let done = start_reaping(spec, &common::fake_dir().join("supervisor")).unwrap().wait();
    assert_eq!(done.status, Status::Ok, "{done:?}");
    assert_eq!(done.final_text, "done");
    assert_eq!(done.error, None);
    let warning = done.warning.expect("the cleanup failure stays visible");
    assert!(warning.contains("permission denied killing child 4242"), "{warning}");
}

#[test]
fn failed_exec_preserves_the_os_error() {
    let dir = common::scratch("supervisor-exec");
    let denied = dir.join("non-executable");
    std::fs::write(&denied, "unused").unwrap();
    for (program, errno) in [(denied, libc::EACCES), (dir.join("missing"), libc::ENOENT)] {
        let mut spec = RunSpec::new(Engine::Codex, "unused");
        spec.program = Some(program);
        let run = start_reaping(spec, Path::new(env!("CARGO_BIN_EXE_pneuma"))).unwrap();
        let done = run.wait();
        assert_eq!(done.status, Status::Failed);
        let error = done.error.expect("failed exec must explain the error");
        let cause = std::io::Error::from_raw_os_error(errno).to_string();
        assert!(error.contains(&cause), "{error}");
    }
}
