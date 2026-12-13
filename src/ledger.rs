//! The journal and the live registry share the same state transitions.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pneuma::{Canceller, Done, RunSpec, Status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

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
    Register { job: Box<Job> },
    Started { id: String },
    Finished { id: String, done: Done, ts: f64 },
    Cancel { id: String },
    Send { message: Message },
    Consume { id: String },
}

pub struct Entry {
    pub job: Job,
    pub started: bool,
    pub cancelled: bool,
    pub cancel: Option<Canceller>,
    pub done: Option<Done>,
    children: Vec<String>,
    dependents: Vec<String>,
    open: usize,
    total_tokens: u64,
    total_cost: Option<f64>,
}

impl Entry {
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

    pub fn record(&self) -> Option<Value> {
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
        record["children"] = json!(self.children);
        record["total_tokens"] = json!(self.total_tokens);
        record["total_cost_usd"] = json!(self.total_cost);
        Some(record)
    }
}

pub struct Ledger {
    pub runs: HashMap<String, Entry>,
    pub inboxes: HashMap<String, Vec<Message>>,
    pub ready: Vec<String>,
    pub changed: watch::Sender<()>,
    pub stopping: bool,
    pub streams: Vec<mpsc::Sender<String>>,
    journal: Option<File>,
}

impl Ledger {
    pub fn open(path: Option<&Path>) -> io::Result<Self> {
        let mut ledger = Self {
            runs: HashMap::new(),
            inboxes: HashMap::new(),
            ready: Vec::new(),
            changed: watch::channel(()).0,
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
            let mut reader = BufReader::new(&file);
            let mut line = String::new();
            while reader.read_line(&mut line)? != 0 {
                if !line.ends_with('\n') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "incomplete journal entry",
                    ));
                }
                ledger
                    .replay(serde_json::from_str(&line)?)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                line.clear();
            }
            ledger.journal = Some(file);
        }
        Ok(ledger)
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
            Change::Cancel { id } => {
                self.get(id)?;
            }
            _ => {}
        }
        self.apply(change);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<&Entry, String> {
        self.runs.get(id).ok_or_else(|| format!("unknown run {id}"))
    }

    pub fn register(&mut self, job: Job) -> Result<(), String> {
        if self.stopping {
            return Err("server stopping".into());
        }
        job.validate()?;
        self.check_links(&job)?;
        self.commit(Change::Register { job: Box::new(job) })
    }

    fn check_links(&self, job: &Job) -> Result<(), String> {
        if self.runs.contains_key(&job.id) {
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
            if let Some(file) = &mut self.journal {
                file.write_all(line.as_bytes()).map_err(|e| format!("writing state: {e}"))?;
            }
            self.streams.retain(|tx| tx.try_send(line.clone()).is_ok());
        }
        self.apply(change);
        self.changed.send_replace(());
        Ok(())
    }

    fn entry(&mut self, id: &str) -> &mut Entry {
        self.runs.get_mut(id).expect("registered before use")
    }

    fn apply(&mut self, change: Change) {
        match change {
            Change::Register { job } => {
                self.insert(*job);
            }
            Change::Started { id } => {
                let run = self.entry(&id);
                assert!(!run.started && run.done.is_none());
                run.started = true;
                let spec = &mut run.job.spec;
                spec.prompt = spec.prompt.lines().next().unwrap_or_default().into();
                spec.extra_system = None;
            }
            Change::Finished { id, done, ts } => self.finish(id, done, ts),
            Change::Cancel { id } => {
                let mut stack = vec![id];
                while let Some(key) = stack.pop() {
                    let run = self.entry(&key);
                    if run.open == 0 {
                        continue;
                    }
                    run.cancelled = true;
                    if let Some(done) = run.done.as_mut() {
                        done.status = Status::Cancelled;
                    }
                    stack.extend_from_slice(&run.children);
                    if let Some(cancel) = &run.cancel {
                        cancel.cancel();
                    } else if !run.started {
                        self.ready.push(key);
                    }
                }
            }
            Change::Send { message } => self.deliver(message),
            Change::Consume { id } => {
                self.inboxes.remove(&id);
            }
        }
    }

    fn deliver(&mut self, message: Message) {
        self.inboxes.entry(message.to.clone()).or_default().push(message);
    }

    fn finish(&mut self, id: String, done: Done, ts: f64) {
        assert!(self.runs[&id].done.is_none());
        let mut ancestor = Some(id.clone());
        while let Some(key) = ancestor {
            let run = self.entry(&key);
            assert!(run.open > 0);
            run.open -= 1;
            run.total_tokens += done.tokens.total();
            if let Some(cost) = done.cost_usd {
                *run.total_cost.get_or_insert(0.) += cost;
            }
            ancestor = run.job.parent.clone();
        }
        if let Some(to) = self.runs[&id].job.parent.clone() {
            let summary = done.error.as_ref().unwrap_or(&done.final_text);
            let status = json!(done.status);
            let text = format!("{id} finished ({}): {summary}", status.as_str().unwrap());
            self.deliver(Message { from: id.clone(), to, ts, text });
        }
        let run = self.entry(&id);
        run.cancel = None;
        assert!(run.done.replace(done).is_none());
        let dependents = std::mem::take(&mut run.dependents);
        self.ready.extend(dependents);
    }

    fn insert(&mut self, job: Job) {
        let id = job.id.clone();
        if let Some(parent) = &job.parent {
            self.entry(parent).children.push(id.clone());
        }
        let mut ancestor = job.parent.clone();
        while let Some(key) = ancestor {
            let run = self.entry(&key);
            run.open += 1;
            ancestor = run.job.parent.clone();
        }
        for dep in &job.after {
            let dependency = self.entry(dep);
            if dependency.done.is_none() {
                dependency.dependents.push(id.clone());
            }
        }
        let entry = Entry {
            job,
            started: false,
            cancelled: false,
            cancel: None,
            done: None,
            children: vec![],
            dependents: vec![],
            open: 1,
            total_tokens: 0,
            total_cost: None,
        };
        assert!(self.runs.insert(id.clone(), entry).is_none());
        self.ready.push(id);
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
            assert!(ledger.runs["root"].record().is_none());
            let mut done = crate::unstarted(Status::Failed, None, Instant::now());
            done.tokens.output = count;
            done.cost_usd = cost;
            ledger.commit(Change::Finished { id: id.into(), done, ts: now() }).unwrap();
        }
        let record = ledger.runs["root"].record().unwrap();
        assert_eq!(record["tokens"]["output"], 2);
        assert_eq!(record["children"], json!(["child"]));
        assert_eq!(record["total_tokens"], 10);
        assert_eq!(record["total_cost_usd"], 0.75);
        assert_eq!(ledger.runs["child"].record().unwrap()["total_tokens"], 8);
        assert_eq!(ledger.inboxes["child"][0].from, "leaf");
    }
}
