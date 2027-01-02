//! `tau __stop-hook`: Claude Code and Codex run it when the agent is about to end its turn.
//!
//! Ending the turn ends the CLI, and the supervisor then kills every process the CLI left
//! behind. If processes outside the CLI's session are still running, the hook lists them
//! once per run, and the agent decides whether any are worth waiting for. It never stops a
//! process.
//!
//! Some Codex models at times answer a task with "I couldn't do this" before trying. If a
//! Codex session ends its turn and has never called a tool, the hook asks once to carry on.

use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::Value;

use super::jobs::{self, Process};

/// Set by the supervisor for its CLI: the run's private directory for the hook's state.
pub const STATE: &str = "TAU_STOP_STATE";
/// Created by the hook that may ask, or by the supervisor when the run is stopped first.
pub const ONCE: &str = "once";
/// Created by that hook once its question has been written to the CLI.
pub const ASKED: &str = "asked";
/// Created by the hook that asks a session without tool calls to carry on.
const CARRY_ON: &str = "carry-on";
const CARRY_ON_REASON: &str = "You ended your turn without using any tool. If the task is not \
    done, carry it out now: your tools work in this session. If something blocks you, say \
    what, with the exact error of any command that failed. Only if your reply already completed \
    the task, send it again unchanged. Tau asks this only once.";

pub fn run() -> ExitCode {
    // Read all of the event so that the CLI never waits on a full pipe.
    let mut event = Vec::new();
    let _ = io::stdin().lock().read_to_end(&mut event);
    let Some(state) = env::var_os(STATE).and_then(state_dir) else { return ExitCode::SUCCESS };
    if let Some(reason) = check(&state) {
        if block(&reason) {
            let _ = jobs::create_new(&state.join(ASKED));
        }
    } else if carry_on(&state, &serde_json::from_slice(&event).unwrap_or_default()) {
        block(CARRY_ON_REASON);
    }
    ExitCode::SUCCESS
}

/// Whether the answer was written. Without it the turn just ends, as it would without the hook.
fn block(reason: &str) -> bool {
    let block = serde_json::json!({ "decision": "block", "reason": reason });
    let mut out = io::stdout().lock();
    writeln!(out, "{block}").and_then(|()| out.flush()).is_ok()
}

/// Whether to ask a Codex session that has not called a tool to carry on, once per run.
fn carry_on(state: &Path, event: &Value) -> bool {
    let Some(transcript) = event["transcript_path"].as_str() else { return false };
    // The supervisor of a stopped run has created `ONCE`, and that run must end.
    !jobs::is_file(&state.join(CARRY_ON))
        && File::open(transcript).is_ok_and(|file| codex_without_tools(BufReader::new(file)))
        && !jobs::is_file(&state.join(ONCE))
        && jobs::create_new(&state.join(CARRY_ON)).is_ok()
}

/// Whether this is a Codex session record without a tool call. Claude Code's has no
/// `response_item`. Anything unreadable counts as neither.
fn codex_without_tools(transcript: impl BufRead) -> bool {
    let mut codex = false;
    for line in transcript.split(b'\n') {
        let Ok(record) = line.and_then(|line| Ok(serde_json::from_slice::<Value>(&line)?)) else {
            return false;
        };
        if record["type"] == "response_item" {
            codex = true;
            // function_call, custom_tool_call, local_shell_call, web_search_call, ...
            if record["payload"]["type"].as_str().is_some_and(|kind| kind.ends_with("_call")) {
                return false;
            }
        }
    }
    codex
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
        "{what} this run started {verb} still running outside the CLI's session: {list}. Your \
         commands, hooks or MCP servers started {them}, directly or through another program: an \
         app that a test opened counts, even if its window is on the user's desktop. Nothing \
         started outside this run is listed. When your turn ends, Tau stops {all}, and nothing \
         wakes you when {they} {finish}. If you need {its} results, wait for {them} now in the \
         foreground, for example with `for p in {pids}; do while kill -0 $p 2>/dev/null; do \
         sleep 30; done; done`, repeated within your command time limit, then check the output. \
         Otherwise end your turn: Tau asks only once per run.",
        verb = if one { "is" } else { "are" },
        list = jobs::describe(running, usize::MAX),
        all = if one { "it" } else { "all of them" },
        they = if one { "it" } else { "they" },
        finish = if one { "finishes" } else { "finish" },
        its = if one { "its" } else { "their" },
        them = if one { "it" } else { "them" },
        pids = pids.join(" "),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    const REPLY: &str = r#"{"type":"response_item","payload":{"type":"message","text":"_call"}}"#;
    const CALL: &str = r#"{"type":"response_item","payload":{"type":"custom_tool_call"}}"#;

    #[test]
    fn only_a_codex_record_without_tool_calls_counts() {
        let claude = r#"{"type":"assistant","message":{"content":[{"type":"text"}]}}"#;
        for (record, expected) in [
            (REPLY.to_string(), true),
            (format!("{REPLY}\n{CALL}\n{REPLY}\n"), false),
            (claude.to_string(), false),
            (format!("{REPLY}\n{{\"type\":"), false),
            (String::new(), false),
        ] {
            assert_eq!(codex_without_tools(record.as_bytes()), expected, "{record}");
        }
    }

    #[test]
    fn asks_to_carry_on_once_and_never_in_a_stopped_run() {
        let state = env::temp_dir().join(format!("tau-carry-on-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let transcript = state.join("rollout.jsonl");
        fs::write(&transcript, format!("{REPLY}\n")).unwrap();
        let event = json!({ "transcript_path": transcript });
        jobs::create_new(&state.join(ONCE)).unwrap();
        assert!(!carry_on(&state, &event), "the run was stopped");
        fs::remove_file(state.join(ONCE)).unwrap();
        assert!(!carry_on(&state, &json!({ "transcript_path": null })));
        assert!(carry_on(&state, &event));
        assert!(!carry_on(&state, &event), "asked twice");
        fs::remove_dir_all(state).unwrap();
    }
}
