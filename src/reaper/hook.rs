//! `tau __stop-hook`: Claude Code and Codex run it when the agent is about to end its turn.
//!
//! Ending the turn ends the CLI, and the supervisor then kills whatever the agent's tool
//! calls left running. If something is still running, the hook asks the agent once per
//! run to wait for it or to confirm that it does not matter. It never stops a process.

use std::env;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use super::jobs::{self, Ignore, Job};

/// Set by the supervisor for its CLI: the file that records that the agent was asked.
pub const MARKER: &str = "TAU_STOP_MARKER";
/// Hooks run beside this one start within this many seconds of it.
const SIBLING_SECS: u64 = 1;

pub fn run() -> ExitCode {
    // The event itself is not needed. Read it so that the CLI never waits on a full pipe.
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    if let Some(reason) = env::var_os(MARKER).and_then(check) {
        let block = serde_json::json!({ "decision": "block", "reason": reason });
        // Without this output the turn just ends, as it would without the hook.
        let _ = writeln!(io::stdout().lock(), "{block}");
    }
    ExitCode::SUCCESS
}

/// The reason to keep the turn going, if this is the first time the run left jobs behind.
fn check(marker: OsString) -> Option<String> {
    let (supervisor, cli) = supervisor()?;
    let own = std::process::id() as i32;
    let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let since = jobs::start_time(own)?.saturating_sub(SIBLING_SECS * ticks);
    // SAFETY: getsid only reads process state.
    let (own_session, cli_session) = unsafe { (libc::getsid(0), libc::getsid(cli)) };
    if own_session <= 0 || cli_session <= 0 {
        return None;
    }
    let ignore = Ignore { session: Some(own_session), cli_children_since: Some((cli, since)) };
    let jobs = jobs::left_running(supervisor, cli_session, ignore);
    let marker = PathBuf::from(marker);
    if jobs.is_empty() {
        // Whatever an earlier stop saw has ended. A truncated marker still counts as asked.
        if marker.exists() {
            let _ = jobs::save(&[], &marker);
        }
        return None;
    }
    // Only the hook that creates the marker asks. Any failure lets the turn end.
    match OpenOptions::new().write(true).create_new(true).open(&marker) {
        Ok(_) => Some(reason(&jobs)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            // The agent was asked and ends anyway. The supervisor reports what was running.
            let _ = jobs::save(&jobs, &marker);
            None
        }
        Err(_) => None,
    }
}

/// The nearest supervisor above this hook, and its CLI.
fn supervisor() -> Option<(i32, i32)> {
    let (mut below, mut pid) =
        (std::process::id() as i32, jobs::parent(std::process::id() as i32)?);
    while pid > 1 {
        if jobs::first_argument(pid).as_deref() == Some("__reap") {
            return Some((pid, below));
        }
        (below, pid) = (pid, jobs::parent(pid)?);
    }
    None
}

fn reason(jobs: &[Job]) -> String {
    let first = jobs[0].pid;
    let count = match jobs.len() {
        1 => "A process".to_string(),
        n => format!("{n} processes"),
    };
    format!(
        "{count} that your commands started {verb} still running: {list}. When you end your \
         turn, Tau stops {them}, and nothing wakes you when {they} {finish}. If you need the \
         results, wait now in the foreground, for example with `while kill -0 {first} \
         2>/dev/null; do sleep 30; done`, repeated within your command time limit. If {they} \
         do not matter, end your turn again: Tau asks only once per run.",
        verb = if jobs.len() == 1 { "is" } else { "are" },
        list = jobs::describe(jobs),
        them = if jobs.len() == 1 { "it" } else { "them" },
        they = if jobs.len() == 1 { "it" } else { "they" },
        finish = if jobs.len() == 1 { "finishes" } else { "finish" },
    )
}
