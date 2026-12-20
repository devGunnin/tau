//! `tau __stop-hook`: Claude Code and Codex run it when the agent is about to end its turn.
//!
//! Ending the turn ends the CLI, and the supervisor then kills whatever the agent's tool
//! calls left running. If something is still running, the hook asks the agent once per
//! run to wait for it or to confirm that it does not matter. It never stops a process.

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use super::jobs::{self, Job};

/// Set by the supervisor for its CLI: the run's private directory for the hook's state.
pub const STATE: &str = "TAU_STOP_STATE";
/// Created by the hook that asks, or by the supervisor when the run is stopped first.
pub const ONCE: &str = "once";

pub fn run() -> ExitCode {
    // The event itself is not needed. Read it so that the CLI never waits on a full pipe.
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    if let Some(reason) = env::var_os(STATE).and_then(check) {
        let block = serde_json::json!({ "decision": "block", "reason": reason });
        // Without this output the turn just ends, as it would without the hook.
        let _ = writeln!(io::stdout().lock(), "{block}");
    }
    ExitCode::SUCCESS
}

/// The reason to keep the turn going, if this is the first time the run left jobs behind.
fn check(state: OsString) -> Option<String> {
    let state = PathBuf::from(state);
    if !state.is_absolute() {
        return None;
    }
    let chain = ancestors();
    let at =
        chain.iter().position(|&pid| jobs::first_argument(pid).as_deref() == Some("__reap"))?;
    let (supervisor, cli) = (chain[at], *chain.get(at.checked_sub(1)?)?);
    // SAFETY: getsid only reads process state.
    let cli_session = unsafe { libc::getsid(cli) };
    if cli_session <= 0 {
        return None;
    }
    // This hook, sibling hooks and MCP servers are CLI children that talk to it on stdin.
    let helper = |pid| chain.contains(&pid) || jobs::talks_to_cli(pid);
    let jobs = jobs::left_running(supervisor, cli_session, cli, helper);
    // The supervisor reports only what the last stop saw and cleanup then stopped.
    let _ = jobs::save(&jobs, &state);
    if jobs.is_empty() {
        return None;
    }
    // Only the hook that creates the file asks. A stopped run has created it already.
    jobs::create_new(&state.join(ONCE)).ok().map(|_| reason(&jobs))
}

/// This process and its ancestors, nearest first.
fn ancestors() -> Vec<i32> {
    let mut chain = vec![std::process::id() as i32];
    while let Some(parent) = jobs::parent(*chain.last().unwrap()).filter(|&pid| pid > 1) {
        chain.push(parent);
    }
    chain
}

fn reason(jobs: &[Job]) -> String {
    let pids: Vec<String> = jobs.iter().take(jobs::LISTED).map(|job| job.pid.to_string()).collect();
    let count = match jobs.len() {
        1 => "A process".to_string(),
        n => format!("{n} processes"),
    };
    format!(
        "{count} that your commands started {verb} still running: {list}. When you end your \
         turn, Tau stops {them}, and nothing wakes you when {they} {finish}. If you need the \
         results, wait for {them} now in the foreground, for example with `for p in {pids}; do \
         while kill -0 $p 2>/dev/null; do sleep 30; done; done`, repeated within your command \
         time limit, then check the output. If {they} {matter}, end your turn again: Tau asks \
         only once per run.",
        verb = if jobs.len() == 1 { "is" } else { "are" },
        list = jobs::describe(jobs),
        them = if jobs.len() == 1 { "it" } else { "them" },
        they = if jobs.len() == 1 { "it" } else { "they" },
        finish = if jobs.len() == 1 { "finishes" } else { "finish" },
        matter = if jobs.len() == 1 { "does not matter" } else { "do not matter" },
        pids = pids.join(" "),
    )
}
