//! `tau __stop-hook`: Claude Code and Codex run it when the agent is about to end its turn.
//!
//! Ending the turn ends the CLI, and the supervisor then kills every process the CLI left
//! behind. If processes outside the CLI's session are still running, the hook lists them
//! once per run, and the agent decides whether any are its own and worth waiting for. It
//! never stops a process.

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::jobs::{self, Process};

/// Set by the supervisor for its CLI: the run's private directory for the hook's state.
pub const STATE: &str = "TAU_STOP_STATE";
/// Created by the hook that may ask, or by the supervisor when the run is stopped first.
pub const ONCE: &str = "once";
/// Created by that hook once its question has been written to the CLI.
pub const ASKED: &str = "asked";

pub fn run() -> ExitCode {
    // The event itself is not needed. Read it so that the CLI never waits on a full pipe.
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    let Some(state) = env::var_os(STATE).and_then(state_dir) else { return ExitCode::SUCCESS };
    if let Some(reason) = check(&state) {
        let block = serde_json::json!({ "decision": "block", "reason": reason });
        // Without this output the turn just ends, as it would without the hook.
        let mut out = io::stdout().lock();
        if writeln!(out, "{block}").and_then(|()| out.flush()).is_ok() {
            let _ = jobs::create_new(&state.join(ASKED));
        }
    }
    ExitCode::SUCCESS
}

fn state_dir(state: OsString) -> Option<PathBuf> {
    Some(PathBuf::from(state)).filter(|state| state.is_absolute())
}

/// The reason to keep the turn going, if this is the run's first stop with processes left.
fn check(state: &Path) -> Option<String> {
    let chain = ancestors();
    let at =
        chain.iter().position(|&pid| jobs::first_argument(pid).as_deref() == Some("__reap"))?;
    let (supervisor, cli) = (chain[at], *chain.get(at.checked_sub(1)?)?);
    // SAFETY: getsid only reads process state.
    let cli_session = unsafe { libc::getsid(cli) };
    if cli_session <= 0 {
        return None;
    }
    // This hook, by way of the CLI child that leads to it.
    let own = at.checked_sub(2).map(|at| chain[at]);
    let running = jobs::outside_session(supervisor, cli_session, own.as_slice());
    if running.is_empty() {
        return None;
    }
    // Only the hook that creates the file asks. A stopped run has created it already.
    jobs::create_new(&state.join(ONCE)).ok().map(|_| reason(&running))
}

/// This process and its ancestors, nearest first.
fn ancestors() -> Vec<i32> {
    let mut chain = vec![std::process::id() as i32];
    while let Some(parent) = jobs::parent(*chain.last().unwrap()).filter(|&pid| pid > 1) {
        chain.push(parent);
    }
    chain
}

fn reason(running: &[Process]) -> String {
    let pids: Vec<String> =
        running.iter().take(jobs::LISTED).map(|process| process.pid.to_string()).collect();
    let one = running.len() == 1;
    let what = if one { "1 process".to_string() } else { format!("{} processes", running.len()) };
    format!(
        "{what} outside the CLI's session {verb} still running: {list}. When your turn ends, \
         Tau stops {all}, and nothing wakes you when {they} {finish}. If {any} yours and \
         you need {its} results, wait for {them} now in the foreground, for example with `for p \
         in {pids}; do while kill -0 $p 2>/dev/null; do sleep 30; done; done`, repeated within \
         your command time limit, then check the output. Otherwise end your turn: Tau asks only \
         once per run.",
        verb = if one { "is" } else { "are" },
        list = jobs::describe(running, usize::MAX),
        all = if one { "it" } else { "all of them" },
        they = if one { "it" } else { "they" },
        finish = if one { "finishes" } else { "finish" },
        any = if one { "it is" } else { "any are" },
        its = if one { "its" } else { "their" },
        them = if one { "it" } else { "them" },
        pids = pids.join(" "),
    )
}
