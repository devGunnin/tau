//! Processes that a run's tool calls started and left running.
//!
//! Tau makes each CLI the leader of a private session. The CLI's own helpers, such as MCP
//! and language servers, stay in that session. Claude Code and Codex start every shell
//! command in a new session, and `setsid` or a daemon moves a process out as well. So a
//! live process under the run's supervisor but outside the CLI's session came from a tool,
//! unless it belongs to a CLI child that talks to the CLI over its standard input, as
//! hooks and MCP servers do. Commands get no such pipe.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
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

/// Where the stop hook records the jobs it saw, for the supervisor's report.
const SEEN: &str = "seen";
/// Far more than `save` writes for the jobs one run can start.
const SEEN_BYTES: u64 = 1 << 20;

/// Live jobs below `root`, outside `cli_session`, in tree order. Leaves out each child of
/// `cli` for which `helper` holds, with everything below it.
pub fn left_running(
    root: i32,
    cli_session: i32,
    cli: i32,
    helper: impl Fn(i32) -> bool,
) -> Vec<Job> {
    let table = processes();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, stat) in &table {
        children.entry(stat.ppid).or_default().push(pid);
    }
    let mut sessions: Vec<(i32, Job, bool)> = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        let stat = table.get(&pid).filter(|_| pid != root);
        if stat.is_some_and(|stat| stat.ppid == cli && helper(pid)) {
            continue;
        }
        let mut below = children.remove(&pid).unwrap_or_default();
        below.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(below);
        let Some(stat) = stat else { continue };
        let skipped = !stat.live || stat.session == cli_session;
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

/// Whether `pid` reads its standard input from a pipe or socket, as hooks and MCP servers
/// do. Unknown counts as yes, so that only a process known to be a command is listed.
pub fn talks_to_cli(pid: i32) -> bool {
    let Ok(input) = fs::read_link(format!("/proc/{pid}/fd/0")) else { return true };
    let input = input.to_string_lossy();
    input.starts_with("pipe:") || input.starts_with("socket:")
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

/// Replaces the jobs that the last stop saw in `dir` by these, as lines of PID, start
/// time and command.
pub fn save(jobs: &[Job], dir: &Path) -> io::Result<()> {
    let lines: String =
        jobs.iter().map(|job| format!("{} {} {}\n", job.pid, job.start, job.command)).collect();
    let partial = dir.join(format!("{SEEN}.{}", std::process::id()));
    let _ = fs::remove_file(&partial);
    let written = create_new(&partial).and_then(|mut file| file.write_all(lines.as_bytes()));
    // Concurrent stops each replace the whole list.
    let saved = written.and_then(|()| fs::rename(&partial, dir.join(SEEN)));
    if saved.is_err() {
        let _ = fs::remove_file(&partial);
    }
    saved
}

/// Jobs saved by `save` in `dir`, or None if no stop saved any. Reads only a regular file.
pub fn load(dir: &Path) -> Option<Vec<Job>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(SEEN))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    Read::by_ref(&mut file).take(SEEN_BYTES).read_to_string(&mut text).ok()?;
    let parse = |line: &str| {
        let mut words = line.splitn(3, ' ');
        let pid = words.next()?.parse().ok()?;
        let start = words.next()?.parse().ok()?;
        Some(Job { pid, start, command: words.next()?.to_owned() })
    };
    Some(text.lines().filter_map(parse).collect())
}

/// Whether `job` is still the same live process.
pub fn running(job: &Job) -> bool {
    stat(job.pid).is_some_and(|stat| stat.live && stat.start == job.start)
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
