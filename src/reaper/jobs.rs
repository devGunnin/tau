//! Processes that a run's tool calls started and left running.
//!
//! Tau makes each CLI the leader of a private session. The CLI's own helpers, such as MCP
//! and language servers, stay in that session. Claude Code and Codex start every shell
//! command in a new session, and `setsid` or a daemon moves a process out as well. So a
//! live process under the run's supervisor but outside the CLI's session came from a tool.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

/// Daemons that commands such as `git` start for the user rather than for the task. They
/// outlive every command by design, so they would be listed at the end of almost every run.
const USER_DAEMONS: [&str; 5] = ["gpg-agent", "ssh-agent", "keyboxd", "dirmngr", "scdaemon"];
/// Names that wrap the command worth showing.
const WRAPPERS: [&str; 11] =
    ["sh", "bash", "zsh", "dash", "fish", "ksh", "env", "nohup", "setsid", "timeout", "stdbuf"];
const COMMAND_CHARS: usize = 120;
pub const LISTED: usize = 6;

/// One session that a tool started, named by its first process that is not a wrapper.
#[derive(Debug, PartialEq)]
pub struct Job {
    pub pid: i32,
    /// Start time in clock ticks, which tells a job from a later process with its PID.
    pub start: u64,
    pub command: String,
}

struct Stat {
    name: String,
    ppid: i32,
    session: i32,
    start: u64,
    live: bool,
}

/// Processes to leave out besides the CLI's session.
#[derive(Clone, Copy, Default)]
pub struct Ignore {
    /// The caller's own session, as Claude Code starts each hook in a new one.
    pub session: Option<i32>,
    /// Hooks that run beside this one are children of the CLI started at about the same time.
    pub cli_children_since: Option<(i32, u64)>,
}

/// Live jobs below `root`, outside `cli_session`, in tree order.
pub fn left_running(root: i32, cli_session: i32, ignore: Ignore) -> Vec<Job> {
    let table = processes();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, stat) in &table {
        children.entry(stat.ppid).or_default().push(pid);
    }
    let mut sessions: Vec<(i32, Job, bool)> = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        let mut below = children.remove(&pid).unwrap_or_default();
        below.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(below);
        let Some(stat) = table.get(&pid).filter(|_| pid != root) else { continue };
        let skipped = !stat.live
            || stat.session == cli_session
            || Some(stat.session) == ignore.session
            || ignore
                .cli_children_since
                .is_some_and(|(cli, since)| stat.ppid == cli && stat.start >= since);
        let Some(command) = command_line(pid).filter(|command| !skipped && !daemon(stat, command))
        else {
            continue;
        };
        let wrapper = WRAPPERS.contains(&stat.name.as_str());
        match sessions.iter_mut().find(|(session, ..)| *session == stat.session) {
            Some((_, job, named_by_wrapper)) if *named_by_wrapper && !wrapper => {
                *job = Job { pid, start: stat.start, command };
                *named_by_wrapper = false;
            }
            Some(_) => {}
            None => sessions.push((stat.session, Job { pid, start: stat.start, command }, wrapper)),
        }
    }
    sessions.into_iter().map(|(_, job, _)| job).collect()
}

fn daemon(stat: &Stat, command: &str) -> bool {
    USER_DAEMONS.contains(&stat.name.as_str())
        || (stat.name == "ssh" && command.contains("[mux]"))
        || command.starts_with("git gc --auto")
        || command.starts_with("git maintenance run --auto")
}

/// A short list for a message, such as `12 ./bench --full; 40 sleep 600`.
pub fn describe(jobs: &[Job]) -> String {
    let mut listed: Vec<String> =
        jobs.iter().take(LISTED).map(|job| format!("{} {}", job.pid, job.command)).collect();
    if jobs.len() > LISTED {
        listed.push(format!("and {} more", jobs.len() - LISTED));
    }
    listed.join("; ")
}

/// Saves jobs as lines of PID, start time and command.
pub fn save(jobs: &[Job], path: &Path) -> io::Result<()> {
    let lines: String =
        jobs.iter().map(|job| format!("{} {} {}\n", job.pid, job.start, job.command)).collect();
    fs::write(path, lines)
}

/// Jobs saved by `save`. A missing or unreadable file has none.
pub fn load(path: &Path) -> Vec<Job> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let parse = |line: &str| {
        let mut words = line.splitn(3, ' ');
        let pid = words.next()?.parse().ok()?;
        let start = words.next()?.parse().ok()?;
        Some(Job { pid, start, command: words.next()?.to_owned() })
    };
    text.lines().filter_map(parse).collect()
}

pub fn parent(pid: i32) -> Option<i32> {
    stat(pid).map(|stat| stat.ppid)
}

pub fn start_time(pid: i32) -> Option<u64> {
    stat(pid).map(|stat| stat.start)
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
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in parentheses and may itself contain them.
    let (open, close) = (text.find('(')?, text.rfind(')')?);
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some(Stat {
        name: text.get(open + 1..close)?.to_owned(),
        live: !matches!(*fields.first()?, "Z" | "X" | "x"),
        ppid: fields.get(1)?.parse().ok()?,
        session: fields.get(3)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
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
