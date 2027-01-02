use super::{Server, common, scratch, values, wait_until};
use serde_json::Value;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;

#[test]
fn tree_cleanup_drains_login_and_engine_before_wait_returns() {
    let dir = scratch("bus-cleanup");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    fs::write(dir.join("login"), "helper").unwrap();
    bus.run(&dir, "worker", &[], "linger");
    let result = values(&bus.call(&dir, &["wait", "worker"]));
    assert_eq!(result[0]["status"], "ok", "{result:?}");
    assert_eq!(result[0]["final_text"], "reply: linger");
    for name in ["login-supervisor.pid", "status.pid", "helper.pid", "grandchild.pid"] {
        let pid = common::recorded_pid(&dir, name);
        assert!(!common::is_alive(pid), "{name} still running ({pid})");
    }
}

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

/// The supervisor, CLI and children of a fake `detach-*` run.
fn detached(dir: &Path) -> [u32; 5] {
    ["supervisor.pid", "self.pid", "group.pid", "session.pid", "leaf.pid"]
        .map(|name| common::recorded_pid(dir, name))
}

fn assert_gone(pids: &[u32]) {
    for &pid in pids {
        assert!(pid > 1, "invalid fixture PID {pid}");
        assert!(!common::is_alive(pid), "fixture PID {pid} survived completion");
    }
}

fn session(pid: u32) -> u32 {
    assert!(pid > 1, "invalid fixture PID {pid}");
    let sid = unsafe { libc::getsid(pid.try_into().unwrap()) };
    assert!(sid > 0, "getsid({pid}): {}", std::io::Error::last_os_error());
    sid as u32
}

#[test]
fn tree_cleanup_gives_each_cli_its_own_session() {
    let dir = scratch("bus-private-session");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    fs::write(dir.join("login"), "gated").unwrap();
    bus.run(&dir, "worker", &[], "detach-hang");
    let login = common::recorded_pid(&dir, "status.pid");
    let login_supervisor = common::recorded_pid(&dir, "login-supervisor.pid");
    let server_sid = session(bus.process.id());
    let login_sid = session(login);
    fs::write(dir.join("continue-login"), "").unwrap();
    let started = detached(&dir);
    let engine = started[1];
    let engine_sid = session(engine);
    bus.call(&dir, &["cancel", "worker"]);
    let result = values(&bus.call(&dir, &["wait", "worker", "--timeout", "5"]));
    assert_eq!(result[0]["status"], "cancelled", "{result:?}");
    assert_gone(&[login, login_supervisor]);
    assert_gone(&started);

    assert_eq!([login_sid, engine_sid], [login, engine], "login and engine session leaders");
    assert_ne!(login_sid, server_sid, "login CLI shares the server session");
    assert_ne!(engine_sid, server_sid, "engine CLI shares the server session");
}

#[test]
fn tree_cleanup_reaps_the_engine_supervisor_at_the_time_limit() {
    let dir = scratch("bus-cleanup-time-limit");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &["--time-limit", "1.5"], "detach-hang");
    let started = detached(&dir);
    let result = values(&bus.call(&dir, &["wait", "worker", "--timeout", "5"]));
    assert_eq!(result[0]["status"], "timed_out", "{result:?}");
    assert_eq!(result[0]["error"], "time limit of 1.5s reached");
    assert_gone(&started);
}

#[test]
fn tree_cleanup_reaps_login_when_cancelled_or_timed_out() {
    for (stop, status) in [("cancel", "cancelled"), ("timeout", "timed_out")] {
        let dir = scratch(&format!("bus-cleanup-login-{stop}"));
        let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
        fs::write(dir.join("login"), "slow").unwrap();
        let extra = if stop == "timeout" { &["--time-limit", "1.5"][..] } else { &[] };
        bus.run(&dir, "worker", extra, "should not run");
        let started = ["login-supervisor.pid", "status.pid", "helper.pid"]
            .map(|name| common::recorded_pid(&dir, name));
        if stop == "cancel" {
            bus.call(&dir, &["cancel", "worker"]);
        }
        let result = values(&bus.call(&dir, &["wait", "worker", "--timeout", "5"]));
        assert_eq!(result[0]["status"], status, "{result:?}");
        if stop == "timeout" {
            assert_eq!(result[0]["error"], "time limit of 1.5s reached");
        } else {
            assert!(result[0]["error"].is_null(), "{result:?}");
        }
        assert!(!dir.join("args.txt").exists(), "engine started during {stop}");
        assert_gone(&started);
    }
}

#[test]
fn tree_cleanup_reports_raw_login_exit_codes_without_login_data() {
    let dir = scratch("bus-cleanup-login-exit");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    let errors = [125, 127].map(|code| {
        let id = format!("exit-{code}");
        let work = dir.join(&id);
        fs::create_dir(&work).unwrap();
        fs::write(work.join("login"), &id).unwrap();
        bus.run(&dir, &id, &["--cwd", &id], "should not run");
        let reply = bus.call(&dir, &["wait", &id, "--timeout", "5"]);
        let result = values(&reply);
        assert_eq!(result[0]["status"], "failed", "{result:?}");
        assert!(!work.join("args.txt").exists(), "engine ran after login exited {code}");
        let ledger = fs::read_to_string(dir.join("ledger")).unwrap();
        for private in ["someone@example.com", "diagnostics that are not part of the report"] {
            assert!(!reply.contains(private), "login output leaked in wait: {reply}");
            assert!(!ledger.contains(private), "login output leaked in the ledger: {ledger}");
        }
        let started =
            ["login-supervisor.pid", "status.pid"].map(|name| common::recorded_pid(&work, name));
        assert_gone(&started);
        result[0]["error"].as_str().unwrap().to_owned()
    });
    for (code, error) in [125, 127].into_iter().zip(&errors) {
        assert!(error.starts_with("refused to run: `claude auth status`"), "{errors:?}");
        assert!(error.contains(&format!("exit status: {code}")), "{errors:?}");
    }
}

struct ResumeSupervisor(OwnedFd);

impl ResumeSupervisor {
    fn signal(&self, signal: libc::c_int) -> std::io::Result<()> {
        assert!(matches!(signal, libc::SIGSTOP | libc::SIGCONT));
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        assert!(matches!(rc, 0 | -1));
        if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    }

    fn exited(&self) -> bool {
        let mut watch = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut watch, 1, 0) };
        assert!(matches!(rc, 0 | 1), "pidfd poll: {}", std::io::Error::last_os_error());
        assert_eq!(watch.revents & (libc::POLLERR | libc::POLLNVAL), 0);
        watch.revents & libc::POLLIN != 0
    }
}

impl Drop for ResumeSupervisor {
    fn drop(&mut self) {
        if let Err(err) = self.signal(libc::SIGCONT) {
            assert_eq!(err.raw_os_error(), Some(libc::ESRCH), "could not resume supervisor: {err}");
        }
    }
}

fn stop_supervisor(dir: &Path, bus: &Server, pid: u32) -> Option<ResumeSupervisor> {
    assert!(pid > 1 && pid != bus.process.id(), "invalid supervisor PID {pid}");
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if pidfd == -1 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOSYS) {
            eprintln!("skipping the paused-supervisor check: this kernel lacks pidfd_open");
            return None;
        }
        panic!("pidfd_open({pid}): {err}");
    }
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd.try_into().unwrap()) };
    let proc = Path::new("/proc").join(pid.to_string());
    let status = fs::read_to_string(proc.join("status")).unwrap();
    let parent = bus.process.id().to_string();
    assert!(status.lines().any(|line| line.split_whitespace().eq(["PPid:", &parent])));
    assert_eq!(fs::read_link(proc.join("cwd")).unwrap(), dir.canonicalize().unwrap());

    // Retain the pidfd so a failed bounded wait can resume this process during unwinding.
    let resume = ResumeSupervisor(pidfd);
    resume.signal(libc::SIGSTOP).unwrap();
    wait_until(|| {
        let status = fs::read_to_string(proc.join("status")).unwrap();
        status.lines().any(|line| line.split_whitespace().take(2).eq(["State:", "T"]))
    });
    Some(resume)
}

#[test]
fn tree_cleanup_cancels_even_with_a_stopped_supervisor() {
    let dir = scratch("bus-cleanup-stopped-cancel");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &[], "detach-hang");
    let started = detached(&dir);
    let _resume = stop_supervisor(&dir, &bus, started[0]);
    bus.call(&dir, &["cancel", "worker"]);
    let result = values(&bus.call(&dir, &["wait", "worker", "--timeout", "5"]));
    assert_eq!(result[0]["status"], "cancelled", "{result:?}");
    assert!(result[0]["error"].is_null(), "{result:?}");
    assert_gone(&started);
}

#[test]
fn tree_cleanup_survives_server_death_with_a_stopped_supervisor() {
    let dir = scratch("bus-cleanup-stopped-crash");
    let mut bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &[], "detach-hang");
    let started = detached(&dir);
    let resume = stop_supervisor(&dir, &bus, started[0]);
    bus.process.kill().unwrap();
    wait_until(|| bus.process.try_wait().unwrap().is_some());
    if let Some(resume) = resume {
        wait_until(|| resume.exited());
    } else {
        wait_until(|| !common::is_alive(started[4]));
    }
    assert_gone(&started[1..]);
}

#[test]
fn tree_cleanup_ends_every_engine_run_and_spares_a_concurrent_one() {
    let dir = scratch("bus-cleanup-outcomes");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    for engine in ["claude-code", "codex"] {
        let bystander = format!("{engine}-bystander");
        bus.run_on(&dir, &bystander, engine, "detach-hang");
        let kept = detached(&dir.join(&bystander));
        let outcomes = [("ok", "ok"), ("linger", "ok"), ("fail", "failed"), ("hang", "cancelled")];
        for (outcome, status) in outcomes {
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

#[test]
fn a_codex_session_without_tool_calls_is_asked_once_to_carry_on() {
    let dir = scratch("bus-stop-hook-carry-on");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    for (mode, expected) in [
        ("one-reply", "original\n\nupdated"),
        ("repeat-reply", "original"),
        ("used-tool", "original"),
    ] {
        bus.run_on(&dir, mode, "codex", mode);
        let result = values(&bus.call(&dir, &["wait", mode]));
        assert_eq!(result[0]["status"], "ok", "{result:?}");
        assert!(result[0]["warning"].is_null(), "{result:?}");
        assert_eq!(result[0]["final_text"], expected, "{mode}");
        let [first, second] = ["first-stop.json", "second-stop.json"]
            .map(|name| fs::read_to_string(dir.join(mode).join(name)).unwrap());
        assert_eq!(second, "", "{mode}");
        if mode == "used-tool" {
            assert_eq!(first, "");
            continue;
        }
        let first: Value = serde_json::from_str(&first).expect("the first stop is blocked");
        assert_eq!(first["decision"], "block", "{first}");
        assert!(first["reason"].as_str().unwrap().contains("without using any tool"), "{first}");
    }
}

const ASKED: &str = "agent was asked";
const NOT_ASKED: &str = "agent was not asked";

#[test]
fn stop_hook_asks_once_about_processes_left_running_and_done_reports_them() {
    let dir = scratch("bus-stop-hook");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    for engine in ["claude-code", "codex"] {
        for mode in ["leave-job", "ask-once", "kill-job", "write-full"] {
            let id = format!("{engine}-{mode}");
            bus.run_on(&dir, &id, engine, mode);
            let result = values(&bus.call(&dir, &["wait", &id]));
            assert_eq!(result[0]["status"], "ok", "{result:?}");
            let work = dir.join(&id);
            let args = fs::read_to_string(work.join("args.txt")).unwrap();
            assert!(args.contains("tau __stop-hook"), "{id} has no stop hook: {args}");
            let [job, helper, sibling] = ["job.pid", "helper.pid", "sibling.pid"]
                .map(|name| common::recorded_pid(&work, name));
            // The job and a sibling hook's shell and child: everything outside the CLI's
            // session but the hook itself.
            let listed = |text: &str, pids: &[u32]| {
                for pid in pids {
                    assert!(text.contains(&format!("{pid} sleep 30")), "{id}: {text}");
                }
                assert!(text.contains(" sh -c sleep 30 & echo"), "{id}: {text}");
                assert!(
                    !text.contains(&format!("{helper} ")),
                    "{id} lists the CLI's helper: {text}"
                );
                assert!(!text.contains("__stop-hook"), "{id} lists the hook: {text}");
            };

            let first = fs::read_to_string(work.join("first-stop.json")).unwrap();
            if mode == "write-full" {
                assert_eq!(first, "", "{id}");
            } else {
                let first: Value = serde_json::from_str(&first).expect("the first stop is blocked");
                assert_eq!(first["decision"], "block", "{first}");
                let reason = first["reason"].as_str().unwrap();
                let start =
                    "3 processes this run started are still running outside the CLI's session: ";
                assert!(reason.starts_with(start), "{reason}");
                assert!(
                    reason.contains("If you need their results, wait for them now"),
                    "{reason}"
                );
                listed(reason, &[job, sibling]);
            }
            assert_eq!(
                fs::read_to_string(work.join("second-stop.json")).unwrap(),
                "",
                "asked twice"
            );

            let warning = result[0]["warning"].as_str().unwrap_or_else(|| panic!("{result:?}"));
            // The CLI stopped the job itself, so cleanup did not.
            let (count, stopped) = match mode {
                "kill-job" => (2, vec![sibling]),
                _ => (3, vec![job, sibling]),
            };
            // An answer that could not be written did not ask.
            let asked = if mode == "write-full" { NOT_ASKED } else { ASKED };
            let start = format!(
                "after the CLI exited, cleanup stopped {count} processes this run started, still \
                 running outside the CLI's session ({asked}): "
            );
            assert!(warning.starts_with(&start), "{id}: {warning}");
            listed(warning, &stopped);
            if mode == "kill-job" {
                assert!(!warning.contains(&format!("{job} ")), "{id}: {warning}");
            }
            assert_gone(&[job, helper, sibling]);
        }
    }
}

#[test]
fn stop_hook_and_done_stay_silent_about_the_clis_own_helpers() {
    let dir = scratch("bus-stop-hook-quiet");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    for engine in ["claude-code", "codex"] {
        bus.run_on(&dir, engine, engine, "quiet-stop");
        let result = values(&bus.call(&dir, &["wait", engine]));
        assert_eq!(result[0]["status"], "ok", "{result:?}");
        assert!(result[0]["warning"].is_null(), "{result:?}");
        let work = dir.join(engine);
        for stop in ["first-stop.json", "second-stop.json"] {
            assert_eq!(fs::read_to_string(work.join(stop)).unwrap(), "", "{engine} {stop}");
        }
        assert_gone(&[common::recorded_pid(&work, "helper.pid")]);
    }
}

#[test]
fn stop_hook_never_asks_a_cancelled_run_to_wait() {
    let dir = scratch("bus-stop-hook-cancel");
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &[], "stop-on-term");
    let job = common::recorded_pid(&dir, "job.pid");
    bus.call(&dir, &["cancel", "worker"]);
    let result = values(&bus.call(&dir, &["wait", "worker", "--timeout", "5"]));
    assert_eq!(result[0]["status"], "cancelled", "{result:?}");
    let asked = fs::read_to_string(dir.join("term-stop.json")).expect("the hook ran on TERM");
    assert_eq!(asked, "", "a cancelled run was asked to wait");
    let warning = result[0]["warning"].as_str().unwrap_or_default();
    let expected = format!(
        "after the run was stopped, cleanup stopped 1 process this run started, still running \
         outside the CLI's session ({NOT_ASKED}): {job} sleep 30"
    );
    assert_eq!(warning, expected, "{result:?}");
    assert_gone(&[job]);
}

/// Wait for the probe's jobs to have exec'd.
fn probe_jobs(dir: &Path, count: usize, argv: impl Fn(&[u8]) -> bool) -> Vec<u32> {
    let mut pids = Vec::new();
    wait_until(|| {
        pids = fs::read_to_string(dir.join("jobs.pid"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.parse().ok())
            .collect();
        pids.len() == count
            && pids
                .iter()
                .all(|pid| fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| argv(&raw)))
    });
    pids
}

#[test]
fn stop_hook_and_cleanup_list_jobs_with_non_utf8_comm() {
    let dir = scratch("bus-stop-hook-non-utf8");
    fs::create_dir(dir.join("jobs")).unwrap();
    // Even a valid UTF-8 filename can produce invalid comm bytes at the 15-byte limit.
    for name in [b"job\xff".as_slice(), "abcdefghijklmn😀".as_bytes()] {
        symlink("/bin/sleep", dir.join("jobs").join(std::ffi::OsStr::from_bytes(name))).unwrap();
    }
    fs::write(
        dir.join("start-jobs"),
        r#"for job in ./jobs/*; do
    setsid "$job" 30 </dev/null >/dev/null 2>&1 &
    echo $!
done"#,
    )
    .unwrap();
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &["--time-limit", "10"], "probe-stop");
    let pids = probe_jobs(&dir, 2, |raw| raw.starts_with(b"./jobs/"));
    let entries: Vec<_> = pids
        .iter()
        .map(|pid| {
            let stat = fs::read(format!("/proc/{pid}/stat")).unwrap();
            assert!(std::str::from_utf8(&stat).is_err(), "comm must contain invalid UTF-8");
            let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
            let program = raw.split(|&byte| byte == 0).next().unwrap();
            format!("{pid} {} 30", String::from_utf8_lossy(program))
        })
        .collect();
    fs::write(dir.join("continue-stop"), "").unwrap();
    let result = values(&bus.call(&dir, &["wait", "worker"]));
    assert_eq!(result[0]["status"], "ok", "{result:?}");
    let hook: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("first-stop.json")).unwrap()).unwrap();
    assert_eq!(hook["decision"], "block", "{hook}");
    let reason = hook["reason"].as_str().unwrap();
    let warning = result[0]["warning"].as_str().unwrap();
    assert!(warning.contains(&format!("({ASKED}):")), "{warning}");
    assert!(
        warning.contains(
            "stopped 2 processes this run started, still running outside the CLI's session"
        ),
        "{warning}"
    );
    for entry in entries {
        assert!(reason.contains(&entry), "{reason}");
        assert!(warning.contains(&entry), "{warning}");
    }
    assert_eq!(fs::read_to_string(dir.join("second-stop.json")).unwrap(), "");
    assert_gone(&pids);
}

/// A process from outside the run, such as a window the user opened.
struct Outsider(std::process::Child);

impl Drop for Outsider {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn cleanup_lists_and_stops_an_app_the_run_opened_but_not_the_same_app_from_outside() {
    let dir = scratch("bus-stop-hook-outsider");
    // A launcher that starts the app in a new session and exits, as desktop launchers do.
    fs::write(
        dir.join("start-jobs"),
        r#"tr '\0' '\n' < /proc/$$/environ | grep -E '^(TAU_|PATH=)' > run.env
sh -c 'setsid sleep 30 </dev/null >/dev/null 2>&1 & echo $!'"#,
    )
    .unwrap();
    let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
    bus.run(&dir, "worker", &["--time-limit", "10"], "probe-stop");
    let app = probe_jobs(&dir, 1, |raw| raw == b"sleep\x0030\0")[0];
    // The same program, directory, cgroup and run variables, but not a descendant of the run.
    let env = fs::read_to_string(dir.join("run.env")).unwrap();
    assert!(env.contains("TAU_RUN=worker\n") && env.contains("TAU_STOP_STATE="), "{env}");
    let mut outsider = Outsider(
        std::process::Command::new("setsid")
            .args(["sleep", "30"])
            .current_dir(&dir)
            .envs(env.lines().filter_map(|line| line.split_once('=')))
            .spawn()
            .unwrap(),
    );
    let outside = outsider.0.id();
    wait_until(|| {
        fs::read(format!("/proc/{outside}/cmdline")).is_ok_and(|raw| raw == b"sleep\x0030\0")
    });
    let cgroup = |pid| fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    assert_eq!(cgroup(app), cgroup(outside));

    fs::write(dir.join("continue-stop"), "").unwrap();
    let result = values(&bus.call(&dir, &["wait", "worker"]));
    assert_eq!(result[0]["status"], "ok", "{result:?}");
    let hook: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("first-stop.json")).unwrap()).unwrap();
    let reason = hook["reason"].as_str().unwrap();
    let listed = format!(
        "1 process this run started is still running outside the CLI's session: {app} sleep 30. "
    );
    assert!(reason.starts_with(&listed), "{reason}");
    let warning = format!(
        "after the CLI exited, cleanup stopped 1 process this run started, still running outside \
         the CLI's session ({ASKED}): {app} sleep 30"
    );
    assert_eq!(result[0]["warning"], warning, "{result:?}");
    assert_gone(&[app]);
    assert!(
        outsider.0.try_wait().unwrap().is_none(),
        "cleanup stopped a process from outside the run"
    );
}

#[test]
fn long_unicode_job_lists_keep_the_cleanup_facts_and_omitted_count() {
    let command = "😀".repeat(120);
    for (mode, asked) in [("probe-stop", ASKED), ("probe-stop-full", NOT_ASKED)] {
        let dir = scratch(&format!("bus-stop-hook-long-{mode}"));
        fs::write(
            dir.join("start-jobs"),
            format!(
                r#"for i in 1 2 3 4 5 6 7 8 9 10; do
    setsid bash -c 'exec -a "$1" /bin/sleep 30' bash '{command}' </dev/null >/dev/null 2>&1 &
    echo $!
done"#
            ),
        )
        .unwrap();
        let bus = Server::with_args(&dir, &["--cleanup", "tree"]);
        bus.run(&dir, "worker", &["--time-limit", "10"], mode);
        let pids = probe_jobs(&dir, 10, |raw| raw.starts_with(command.as_bytes()));
        fs::write(dir.join("continue-stop"), "").unwrap();
        let result = values(&bus.call(&dir, &["wait", "worker"]));
        assert_eq!(result[0]["status"], "ok", "{result:?}");
        let warning = result[0]["warning"].as_str().unwrap();
        let prefix = format!(
            "after the CLI exited, cleanup stopped 10 processes this run started, still running \
             outside the CLI's session ({asked}): "
        );
        let list = warning.strip_prefix(&prefix).unwrap_or_else(|| panic!("{warning}"));
        assert!(warning.len() <= 4095, "{warning}");
        let (entries, tail) = list.rsplit_once("; and ").expect("the list has an omission count");
        let mut expected = pids.clone();
        expected.sort_unstable();
        let mut shown = 0;
        for (entry, pid) in entries.split("; ").zip(expected) {
            assert_eq!(entry, format!("{pid} {command}..."));
            shown += 1;
        }
        assert!((1..10).contains(&shown), "{warning}");
        assert_eq!(tail, format!("{} more", 10 - shown));
        assert_eq!(fs::read_to_string(dir.join("second-stop.json")).unwrap(), "");
        assert_gone(&pids);
    }
}
