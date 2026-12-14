//! The journal and the live registry share the same state transitions.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use pneuma::{Canceller, Done, RunSpec, Status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, futures::OwnedNotified, mpsc, watch};

#[derive(Serialize, Deserialize, Debug)]
pub struct Job {
    pub id: String,
    pub parent: Option<String>,
    #[serde(default)]
    pub depth: u64,
    pub max_depth: Option<u64>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub detach: bool,
    #[serde(flatten)]
    pub spec: RunSpec,
}

impl Job {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() || self.id.contains(['\n', '\r', '\0']) {
            return Err("expected a single-line run id".into());
        }
        if self.spec.model.is_none() || self.spec.effort.is_none() {
            return Err("model and effort are required".into());
        }
        if !self.detach && !self.after.is_empty() {
            return Err("--after requires --detach".into());
        }
        if self.max_depth.is_some_and(|max| self.depth > max) {
            return Err(format!("depth {} exceeds PNEUMA_MAX_DEPTH", self.depth));
        }
        self.spec.validate().map_err(|e| e.to_string())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    pub from: String,
    pub to: String,
    pub text: String,
    #[serde(default = "now")]
    pub ts: f64,
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock before epoch").as_secs_f64()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Change {
    Register {
        job: Box<Job>,
    },
    Started {
        id: String,
    },
    Finished {
        id: String,
        done: Done,
        ts: f64,
    },
    Cancel {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<usize>,
    },
    Send {
        message: Message,
    },
    Consume {
        id: String,
    },
}

pub struct Entry {
    pub job: Job,
    pub started: bool,
    pub cancelled: bool,
    pub cancel: Option<Canceller>,
    pub done: Option<Done>,
    parent: Option<usize>,
    children: Vec<usize>,
    pub dependencies: Vec<usize>,
    remaining: usize,
    dependents: Vec<usize>,
    open: usize,
    closed: Option<Arc<Notify>>,
    total_tokens: u64,
    total_cost: Option<f64>,
}

impl Entry {
    fn release_inputs(&mut self) {
        debug_assert!(self.started || self.done.is_some());
        let spec = &mut self.job.spec;
        if let Some((first, _)) = spec.prompt.split_once('\n') {
            spec.prompt = first.strip_suffix('\r').unwrap_or(first).to_owned();
        }
        spec.extra_system = None;
        debug_assert!(!spec.prompt.contains('\n'));
    }

    pub fn on_close(&mut self) -> Option<OwnedNotified> {
        if self.open == 0 {
            debug_assert!(self.done.is_some());
            debug_assert!(self.closed.is_none());
            return None;
        }
        Some(self.closed.get_or_insert_default().clone().notified_owned())
    }

    pub fn peer(&self) -> Value {
        let spec = &self.job.spec;
        let status = match &self.done {
            Some(done) => json!(done.status),
            None if self.started => json!("running"),
            None => json!("pending"),
        };
        json!({"id":self.job.id, "parent":self.job.parent, "engine":spec.engine,
               "model":spec.model, "effort":spec.effort, "status":status,
               "task":spec.prompt.lines().next(), "after":self.job.after})
    }

    fn record(&self, runs: &[Entry]) -> Option<Value> {
        debug_assert!(self.done.is_none() || self.cancel.is_none());
        if self.open != 0 {
            return None;
        }
        let done = self.done.as_ref().expect("a closed tree has a result");
        let mut record = json!(done);
        record["id"] = json!(self.job.id);
        record["parent"] = json!(self.job.parent);
        record["engine"] = json!(self.job.spec.engine);
        record["model"] = json!(self.job.spec.model);
        record["effort"] = json!(self.job.spec.effort);
        record["type"] = json!("done");
        let children: Vec<_> = self.children.iter().map(|&key| &runs[key].job.id).collect();
        record["children"] = json!(children);
        record["total_tokens"] = json!(self.total_tokens);
        record["total_cost_usd"] = json!(self.total_cost);
        Some(record)
    }
}

pub struct Ledger {
    // Registration order gives each run a key that stays stable across replay.
    pub runs: Vec<Entry>,
    latest: HashMap<String, usize>,
    pub inboxes: HashMap<String, Vec<Message>>,
    pub ready: Vec<usize>,
    pub stops: watch::Sender<()>,
    pub readers: HashMap<String, Arc<Notify>>,
    pub stopping: bool,
    pub streams: Vec<mpsc::Sender<Bytes>>,
    journal: Option<Journal>,
}

struct Journal {
    file: File,
    offset: u64,
}

impl Drop for Journal {
    fn drop(&mut self) {
        // A child between fork and exec can keep the flock alive after we close the file.
        if unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) } != 0 {
            eprintln!("pneuma: warning: unlocking journal: {}", io::Error::last_os_error());
        }
    }
}

impl Journal {
    fn append(
        &mut self,
        line: &[u8],
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        assert!(line.ends_with(b"\n"));
        debug_assert!(!line[..line.len() - 1].contains(&b'\n'));
        let len = self.file.metadata()?.len();
        if len < self.offset {
            return Err(io::Error::other("journal was shortened"));
        }
        if len > self.offset {
            self.file.set_len(self.offset)?;
        }
        if let Err(error) = write(&mut self.file, line) {
            if let Err(rollback) = self.file.set_len(self.offset) {
                return Err(io::Error::other(format!("{error}; truncating state: {rollback}")));
            }
            return Err(error);
        }
        self.offset += line.len() as u64;
        Ok(())
    }
}

impl Ledger {
    pub fn open(path: Option<&Path>) -> io::Result<Self> {
        let mut ledger = Self {
            runs: Vec::new(),
            latest: HashMap::new(),
            inboxes: HashMap::new(),
            ready: Vec::new(),
            stops: watch::channel(()).0,
            readers: HashMap::new(),
            stopping: false,
            streams: Vec::new(),
            journal: None,
        };
        if let Some(path) = path {
            let file =
                OpenOptions::new().create(true).read(true).append(true).mode(0o600).open(path)?;
            // Two independent registries must never append to the same journal.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut journal = Journal { file, offset: 0 };
            journal.offset = ledger.read_journal(&journal.file, path)?;
            ledger.journal = Some(journal);
        }
        Ok(ledger)
    }

    fn read_journal(&mut self, file: &File, path: &Path) -> io::Result<u64> {
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut offset = 0;
        while reader.read_until(b'\n', &mut line)? != 0 {
            if !line.ends_with(b"\n") {
                file.set_len(offset)?;
                eprintln!(
                    "pneuma: warning: dropped incomplete journal entry in {}",
                    path.display()
                );
                break;
            }
            self.replay(serde_json::from_slice(&line)?)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            offset += line.len() as u64;
            line.clear();
        }
        Ok(offset)
    }

    fn replay(&mut self, change: Change) -> Result<(), String> {
        match &change {
            Change::Register { job } => self.check_links(job)?,
            Change::Started { id } if self.get(id)?.started || self.get(id)?.done.is_some() => {
                return Err(format!("invalid start for {id}"));
            }
            Change::Finished { id, .. } if self.get(id)?.done.is_some() => {
                return Err(format!("duplicate result for {id}"));
            }
            Change::Cancel { id, run } => {
                self.cancel_key(id, *run)?;
            }
            _ => {}
        }
        self.apply(change);
        Ok(())
    }

    pub fn key(&self, id: &str) -> Result<usize, String> {
        self.latest.get(id).copied().ok_or_else(|| format!("unknown run {id}"))
    }

    pub fn get(&self, id: &str) -> Result<&Entry, String> {
        Ok(&self.runs[self.key(id)?])
    }

    pub fn peers(&self) -> impl Iterator<Item = Value> + '_ {
        self.latest.values().map(|&key| self.runs[key].peer())
    }

    pub fn record(&self, key: usize) -> Option<Value> {
        self.runs[key].record(&self.runs)
    }

    pub fn cancel(&mut self, id: String, run: Option<usize>) -> Result<(), String> {
        let key = self.cancel_key(&id, run)?;
        let run = (self.key(&id) != Ok(key)).then_some(key);
        self.commit(Change::Cancel { id, run })
    }

    pub fn register(&mut self, job: Job) -> Result<usize, String> {
        if self.stopping {
            return Err("server stopping".into());
        }
        job.validate()?;
        self.check_links(&job)?;
        let key = self.runs.len();
        self.commit(Change::Register { job: Box::new(job) })?;
        debug_assert_eq!(self.runs.len(), key + 1);
        debug_assert_eq!(self.key(&self.runs[key].job.id), Ok(key));
        Ok(key)
    }

    fn check_links(&self, job: &Job) -> Result<(), String> {
        if self.latest.get(&job.id).is_some_and(|&key| self.runs[key].done.is_none()) {
            return Err(format!("duplicate run id {}", job.id));
        }
        if let Some(parent) = &job.parent {
            let entry = self.get(parent)?;
            if entry.cancelled || entry.done.is_some() {
                return Err(format!("parent {parent} is no longer running"));
            }
        }
        for dep in &job.after {
            self.get(dep)?;
        }
        Ok(())
    }

    pub fn commit(&mut self, change: Change) -> Result<(), String> {
        if self.journal.is_some() || !self.streams.is_empty() {
            let line = serde_json::to_string(&change).expect("a change serializes") + "\n";
            if let Some(journal) = &mut self.journal {
                journal
                    .append(line.as_bytes(), Write::write_all)
                    .map_err(|e| format!("writing state: {e}"))?;
            }
            let line = Bytes::from(line);
            // Close a full stream so its reader can reconnect and replay the journal.
            // Never block or panic on stderr between a durable append and applying it.
            self.streams.retain(|tx| tx.try_send(line.clone()).is_ok());
        }
        self.apply(change);
        Ok(())
    }

    fn cancel_key(&self, id: &str, run: Option<usize>) -> Result<usize, String> {
        match run {
            Some(key) if self.runs.get(key).is_some_and(|entry| entry.job.id == id) => Ok(key),
            Some(key) => Err(format!("unknown generation {key} of run {id}")),
            None => self.key(id),
        }
    }

    fn apply(&mut self, change: Change) {
        match change {
            Change::Register { job } => {
                self.insert(*job);
            }
            Change::Started { id } => {
                let key = self.key(&id).expect("registered before start");
                let run = &mut self.runs[key];
                assert!(!run.started && run.done.is_none());
                run.started = true;
                run.release_inputs();
            }
            Change::Finished { id, done, ts } => self.finish(id, done, ts),
            Change::Cancel { id, run } => {
                let mut stack = vec![self.cancel_key(&id, run).expect("registered before cancel")];
                while let Some(key) = stack.pop() {
                    let run = &mut self.runs[key];
                    if run.open == 0 {
                        continue;
                    }
                    run.cancelled = true;
                    if let Some(done) = run.done.as_mut() {
                        if done.status == Status::Ok {
                            self.ready.append(&mut run.dependents);
                        }
                        done.status = Status::Cancelled;
                    }
                    stack.extend_from_slice(&run.children);
                    if let Some(cancel) = &run.cancel {
                        cancel.cancel();
                    } else if !run.started {
                        self.ready.push(key);
                    }
                }
                self.stops.send_replace(());
            }
            Change::Send { message } => self.deliver(message),
            Change::Consume { id } => {
                self.inboxes.remove(&id);
            }
        }
    }

    fn deliver(&mut self, message: Message) {
        if let Some(readers) = self.readers.remove(&message.to) {
            readers.notify_waiters();
        }
        self.inboxes.entry(message.to.clone()).or_default().push(message);
    }

    fn finish(&mut self, id: String, done: Done, ts: f64) {
        let key = self.key(&id).expect("registered before finish");
        assert!(self.runs[key].done.is_none());
        let mut ancestor = Some(key);
        while let Some(key) = ancestor {
            let run = &mut self.runs[key];
            assert!(run.open > 0);
            run.open -= 1;
            if run.open == 0 {
                if run.done.is_some() {
                    run.dependents = Vec::new();
                }
                if let Some(closed) = run.closed.take() {
                    closed.notify_waiters();
                }
            }
            run.total_tokens += done.tokens.total();
            if let Some(cost) = done.cost_usd {
                *run.total_cost.get_or_insert(0.) += cost;
            }
            ancestor = run.parent;
        }
        if let Some(to) = self.runs[key].job.parent.clone() {
            let summary = done.error.as_ref().unwrap_or(&done.final_text);
            let status = json!(done.status);
            let text = format!("{id} finished ({}): {summary}", status.as_str().unwrap());
            self.deliver(Message { from: id.clone(), to, ts, text });
        }
        let run = &mut self.runs[key];
        run.cancel = None;
        let failed = done.status != Status::Ok;
        assert!(run.done.replace(done).is_none());
        if !run.started {
            run.release_inputs();
        }
        let dependents = std::mem::take(&mut run.dependents);
        for &dependent in &dependents {
            let next = &mut self.runs[dependent];
            assert!(next.remaining > 0);
            next.remaining -= 1;
            if (failed || next.remaining == 0) && next.done.is_none() {
                self.ready.push(dependent);
            }
        }
        // A successful engine can still be cancelled while its children are running.
        if !failed && self.runs[key].open > 0 {
            self.runs[key].dependents = dependents;
        }
        if self.stopping {
            self.stops.send_replace(());
        }
    }

    fn insert(&mut self, job: Job) {
        let key = self.runs.len();
        let parent = job.parent.as_ref().map(|id| self.latest[id]);
        if let Some(parent) = parent {
            self.runs[parent].children.push(key);
        }
        let mut ancestor = parent;
        while let Some(key) = ancestor {
            let run = &mut self.runs[key];
            run.open += 1;
            ancestor = run.parent;
        }
        let dependencies: Vec<_> = job.after.iter().map(|id| self.latest[id]).collect();
        let mut remaining = 0;
        for &dep in &dependencies {
            let dependency = &mut self.runs[dep];
            if dependency.open > 0 {
                dependency.dependents.push(key);
            }
            if dependency.done.is_none() {
                remaining += 1;
            }
        }
        if let Some(previous) = self.latest.insert(job.id.clone(), key) {
            assert!(self.runs[previous].done.is_some());
            self.runs[previous].job.spec.prompt = String::new();
        }
        let entry = Entry {
            job,
            parent,
            dependencies,
            remaining,
            started: false,
            cancelled: false,
            cancel: None,
            done: None,
            children: vec![],
            dependents: vec![],
            open: 1,
            closed: None,
            total_tokens: 0,
            total_cost: None,
        };
        self.runs.push(entry);
        self.ready.push(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pneuma::Engine;
    use std::time::Instant;

    fn job(id: &str, parent: Option<&str>, depth: u64) -> Job {
        let mut spec = RunSpec::new(Engine::Codex, "work");
        spec.model = Some("m".into());
        spec.effort = Some("high".into());
        Job {
            id: id.into(),
            parent: parent.map(String::from),
            depth,
            max_depth: None,
            after: vec![],
            detach: true,
            spec,
        }
    }

    fn journal_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pneuma-test-{}", crate::random_id().unwrap()))
    }

    #[test]
    fn a_partial_append_rolls_back_and_can_be_retried() {
        let path = journal_path();
        let mut ledger = Ledger::open(Some(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
        ledger.register(job("saved", None, 0)).unwrap();
        let journal = ledger.journal.as_mut().unwrap();
        let offset = journal.offset;
        let err = journal.append(b"line\n", |file, line| {
            file.write_all(&line[..3])?;
            assert_eq!(file.metadata()?.len(), offset + 3);
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        });
        assert_eq!(err.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(journal.file.metadata().unwrap().len(), offset);
        assert_eq!(journal.offset, offset);
        ledger.register(job("next", None, 0)).unwrap();
        assert!(ledger.key("next").is_ok());
        assert!(ledger.journal.unwrap().offset > offset);
    }

    #[test]
    fn dropping_the_ledger_releases_the_lock_even_with_an_inherited_fd() {
        let path = journal_path();
        let ledger = Ledger::open(Some(&path)).unwrap();
        // Like fork, try_clone keeps the same open file description alive.
        let inherited = ledger.journal.as_ref().unwrap().file.try_clone().unwrap();
        let error = Ledger::open(Some(&path)).err().expect("a second writer must be refused");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

        drop(ledger);
        let reopened = Ledger::open(Some(&path));
        std::fs::remove_file(path).unwrap();
        reopened.expect("the inherited descriptor must not prevent reopening");
        drop(inherited);
    }

    #[test]
    fn replay_preserves_old_generations_and_their_tree_links() {
        let path = journal_path();
        let mut ledger = Ledger::open(Some(&path)).unwrap();
        let old = ledger.register(job("root", None, 0)).unwrap();
        let mut child = job("leaf", Some("root"), 1);
        child.after.push("root".into());
        let leaf = ledger.register(child).unwrap();
        let finish = |ledger: &mut Ledger, id: &str, count| {
            let mut done = crate::unstarted(Status::Failed, None, Instant::now());
            done.tokens.output = count;
            ledger.commit(Change::Finished { id: id.into(), done, ts: now() }).unwrap();
        };
        finish(&mut ledger, "root", 2);
        let new = ledger.register(job("root", None, 0)).unwrap();
        ledger.cancel("root".into(), Some(old)).unwrap();
        finish(&mut ledger, "leaf", 3);
        finish(&mut ledger, "root", 7);
        drop(ledger);
        let ledger = Ledger::open(Some(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(ledger.key("root"), Ok(new));
        assert_eq!(ledger.runs[leaf].parent, Some(old));
        assert_eq!(ledger.runs[leaf].dependencies, [old]);
        assert!(ledger.runs[leaf].cancelled);
        assert!(!ledger.runs[new].cancelled);
        assert_eq!(ledger.record(old).unwrap()["total_tokens"], 5);
        assert_eq!(ledger.record(new).unwrap()["total_tokens"], 7);
        assert_eq!(ledger.record(old).unwrap()["children"], json!(["leaf"]));
        assert_eq!(ledger.record(new).unwrap()["children"], json!([]));
        assert_eq!(ledger.inboxes["root"][0].from, "leaf");
    }

    #[test]
    fn depth_is_opt_in_and_inclusive() {
        let mut run = job("deep", Some("parent"), 12);
        run.validate().unwrap();
        run.max_depth = Some(12);
        run.validate().unwrap();
        run.max_depth = Some(11);
        assert!(run.validate().unwrap_err().contains("PNEUMA_MAX_DEPTH"));
    }

    #[test]
    fn accounting_tracks_each_generation_once_even_if_the_parent_exits_first() {
        let mut ledger = Ledger::open(None).unwrap();
        for run in
            [job("root", None, 0), job("child", Some("root"), 1), job("leaf", Some("child"), 2)]
        {
            ledger.register(run).unwrap();
        }
        assert!(ledger.register(job("child", None, 0)).is_err());
        for (id, count, cost) in
            [("child", 3, None), ("root", 2, Some(0.25)), ("leaf", 5, Some(0.5))]
        {
            assert!(ledger.record(ledger.key("root").unwrap()).is_none());
            let mut done = crate::unstarted(Status::Failed, None, Instant::now());
            done.tokens.output = count;
            done.cost_usd = cost;
            ledger.commit(Change::Finished { id: id.into(), done, ts: now() }).unwrap();
        }
        let record = ledger.record(ledger.key("root").unwrap()).unwrap();
        assert_eq!(record["tokens"]["output"], 2);
        assert_eq!(record["children"], json!(["child"]));
        assert_eq!(record["total_tokens"], 10);
        assert_eq!(record["total_cost_usd"], 0.75);
        assert_eq!(ledger.record(ledger.key("child").unwrap()).unwrap()["total_tokens"], 8);
        assert_eq!(ledger.inboxes["child"][0].from, "leaf");
    }

    #[test]
    fn blocked_jobs_release_inputs_and_reused_names_release_old_previews() {
        let mut ledger = Ledger::open(None).unwrap();
        let mut blocked = job("queued", None, 0);
        blocked.spec.prompt = format!("task\n{}", "x".repeat(100_000));
        blocked.spec.extra_system = Some("y".repeat(100_000));
        let key = ledger.register(blocked).unwrap();
        let done = crate::unstarted(Status::Blocked, None, Instant::now());
        ledger.commit(Change::Finished { id: "queued".into(), done, ts: now() }).unwrap();
        assert_eq!(ledger.runs[key].peer()["task"], "task");
        assert!(ledger.runs[key].job.spec.extra_system.is_none());
        assert!(ledger.runs[key].job.spec.prompt.capacity() < 100_000);
        ledger.register(job("queued", None, 0)).unwrap();
        assert_eq!(ledger.runs[key].job.spec.prompt.capacity(), 0);
        assert_eq!(ledger.record(key).unwrap()["status"], "blocked");
    }

    #[test]
    fn a_follow_up_only_needs_rescheduling_on_failure_or_the_last_success() {
        let mut ledger = Ledger::open(None).unwrap();
        let mut follow_up = job("end", None, 0);
        for id in ["a", "b", "c"] {
            ledger.register(job(id, None, 0)).unwrap();
            follow_up.after.push(id.into());
        }
        let key = ledger.register(follow_up).unwrap();
        ledger.ready.clear();
        let finish = |ledger: &mut Ledger, id: &str, status| {
            let done = Done { status, ..crate::unstarted(Status::Failed, None, Instant::now()) };
            ledger.commit(Change::Finished { id: id.into(), done, ts: now() }).unwrap();
        };
        finish(&mut ledger, "a", Status::Ok);
        assert!(ledger.ready.is_empty());
        finish(&mut ledger, "b", Status::Failed);
        assert_eq!(ledger.ready.pop(), Some(key));
        finish(&mut ledger, "end", Status::Blocked);
        finish(&mut ledger, "c", Status::Ok);
        assert!(ledger.ready.is_empty());
    }

    #[test]
    fn cancelling_a_success_with_live_children_wakes_pending_dependents() {
        let mut ledger = Ledger::open(None).unwrap();
        ledger.register(job("root", None, 0)).unwrap();
        ledger.register(job("child", Some("root"), 1)).unwrap();
        ledger.register(job("slow", None, 0)).unwrap();
        let done =
            Done { status: Status::Ok, ..crate::unstarted(Status::Failed, None, Instant::now()) };
        ledger.commit(Change::Finished { id: "root".into(), done, ts: now() }).unwrap();
        let mut follow_up = job("next", None, 0);
        follow_up.after = vec!["root".into(), "slow".into()];
        let key = ledger.register(follow_up).unwrap();
        ledger.ready.clear();

        ledger.cancel("root".into(), None).unwrap();
        assert_eq!(ledger.get("root").unwrap().done.as_ref().unwrap().status, Status::Cancelled);
        assert!(ledger.ready.contains(&key), "the follow-up must block without waiting for slow");
    }

    #[test]
    fn subscribers_share_the_journal_line_and_slow_readers_are_disconnected() {
        let mut ledger = Ledger::open(None).unwrap();
        let (first, mut rx) = mpsc::channel(1);
        let (second, mut other) = mpsc::channel(1);
        ledger.streams.extend([first, second]);
        ledger.register(job("one", None, 0)).unwrap();
        let line = rx.try_recv().unwrap();
        ledger.register(job("two", None, 0)).unwrap();
        assert_eq!(ledger.streams.len(), 1);
        let copy = other.try_recv().unwrap();
        assert_eq!(line.as_ptr(), copy.as_ptr());
        assert!(other.is_closed());
        assert!(line.ends_with(b"\n"));
        let change: Value = serde_json::from_slice(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(change["job"]["id"], "two");
    }
}
