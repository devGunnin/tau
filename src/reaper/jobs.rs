//! Processes still running under a run's supervisor outside the CLI's own session.
//!
//! Tau makes each CLI the leader of a private session. Claude Code and Codex start every
//! shell command in a new session, and `setsid` or a daemon moves a process out as well.
//! Only descendants of the supervisor count, so the run started every one of them. Tau does
//! not guess whether a command, a hook or an MCP server did: it lists them, and the agent
//! decides.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Daemons that commands such as `git` start for the user rather than for the task. They
/// outlive every command by design, so they would be listed at the end of almost every run.
const USER_DAEMONS: [&str; 5] = ["gpg-agent", "ssh-agent", "keyboxd", "dirmngr", "scdaemon"];
const COMMAND_CHARS: usize = 120;
pub const LISTED: usize = 10;

/// One live process.
#[derive(Debug, PartialEq)]
pub struct Process {
    pub pid: i32,
    pub command: String,
}

struct Stat {
    name: String,
    ppid: i32,
    session: i32,
    live: bool,
}

/// Live processes below `root` and outside `cli_session`, in tree order. Leaves out each
/// process in `excluded`, with everything below it.
pub fn outside_session(root: i32, cli_session: i32, excluded: &[i32]) -> Vec<Process> {
    let table = processes();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, stat) in &table {
        children.entry(stat.ppid).or_default().push(pid);
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if pid != root && excluded.contains(&pid) {
            continue;
        }
        let mut below = children.remove(&pid).unwrap_or_default();
        below.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(below);
        let Some(stat) = table.get(&pid).filter(|_| pid != root) else { continue };
        if !stat.live || stat.session == cli_session {
            continue;
        }
        let command = command_line(pid).unwrap_or_else(|| format!("[{}]", stat.name));
        if !daemon(stat, &command) {
            found.push(Process { pid, command });
        }
    }
    found
}

fn daemon(stat: &Stat, command: &str) -> bool {
    USER_DAEMONS.contains(&stat.name.as_str())
        || (stat.name == "ssh" && command.contains("[mux]"))
        || command.starts_with("git gc --auto")
        || command.starts_with("git maintenance run --auto")
}

/// A short list for a message, such as `12 ./bench --full; 40 sleep 600`.
/// Omit whole entries to fit the byte budget, reserving space for the count of omissions.
pub fn describe(processes: &[Process], max_bytes: usize) -> String {
    let mut listed = String::new();
    let mut count = 0;
    for process in processes.iter().take(LISTED) {
        let separator = if count == 0 { "" } else { "; " };
        let entry = format!("{separator}{} {}", process.pid, process.command);
        let remaining = processes.len() - count - 1;
        let tail_bytes = if remaining == 0 { 0 } else { format!("; and {remaining} more").len() };
        if listed.len() + entry.len() + tail_bytes > max_bytes {
            break;
        }
        listed.push_str(&entry);
        count += 1;
    }
    if count < processes.len() {
        if count > 0 {
            listed.push_str("; ");
        }
        listed.push_str(&format!("and {} more", processes.len() - count));
    }
    listed
}

/// Creates a file in the run's private directory. Never follows a link or opens what is
/// already there, so it cannot block on a FIFO.
pub fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Whether `path` is a regular file, without following a link.
pub fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

pub fn parent(pid: i32) -> Option<i32> {
    stat(pid).map(|stat| stat.ppid)
}

/// The first argument after the program, to recognise the supervisor.
pub fn first_argument(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let arg = raw.split(|&byte| byte == 0).nth(1)?;
    Some(String::from_utf8_lossy(arg).into_owned())
}

fn processes() -> HashMap<i32, Stat> {
    let Ok(entries) = fs::read_dir("/proc") else { return HashMap::new() };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| Some((pid, stat(pid)?)))
        .collect()
}

fn stat(pid: i32) -> Option<Stat> {
    let raw = fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The name can contain parentheses and non-UTF-8 bytes, including a character cut
    // short by the kernel's 15-byte comm limit. Only the fields after it must be ASCII.
    let open = raw.iter().position(|&byte| byte == b'(')?;
    let close = raw.iter().rposition(|&byte| byte == b')')?;
    let fields: Vec<&str> =
        std::str::from_utf8(raw.get(close + 1..)?).ok()?.split_ascii_whitespace().collect();
    Some(Stat {
        name: String::from_utf8_lossy(raw.get(open + 1..close)?).into_owned(),
        live: !matches!(*fields.first()?, "Z" | "X" | "x"),
        ppid: fields.get(1)?.parse().ok()?,
        session: fields.get(3)?.parse().ok()?,
    })
}

fn command_line(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let words: Vec<_> = raw.split(|&byte| byte == 0).filter(|word| !word.is_empty()).collect();
    let line = words.iter().map(|word| String::from_utf8_lossy(word)).collect::<Vec<_>>().join(" ");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    Some(match line.char_indices().nth(COMMAND_CHARS) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    })
}
