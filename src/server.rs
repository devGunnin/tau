//! One HTTP bus for a root process or a standalone queue.
use std::convert::Infallible;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use pneuma::{Done, Event, Lineage, RunSpec, Status};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::client::RUN_KEY_HEADER;
use crate::ledger::{Change, Job, Ledger, Message, now};
use crate::{random_id, unstarted};

#[derive(Clone)]
pub struct Bus {
    cleanup: bool,
    url: String,
    ledger: Arc<Mutex<Ledger>>,
}

pub struct Server {
    pub url: String,
    bus: Bus,
    stop: Arc<Notify>,
    drained: std::sync::mpsc::Receiver<()>,
}

impl Server {
    pub fn shutdown(self) -> Result<(), String> {
        self.bus.shutdown()?;
        self.bus.lock().streams.clear();
        self.stop.notify_one();
        // Agora allows six seconds including the engine's three-second stop and two-second drain.
        match self.drained.recv_timeout(Duration::from_millis(500)) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                eprintln!("pneuma: closing outstanding HTTP requests at shutdown");
                Ok(())
            }
            Err(err) => Err(format!("bus stopped while draining responses: {err}")),
        }
    }
}

struct Output {
    tx: mpsc::Sender<String>,
    tail: oneshot::Sender<(String, Vec<Event>)>,
}

type Reply = Result<Response, (StatusCode, String)>;

fn bad(message: String) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message)
}

pub fn start(listen: &str, path: Option<&Path>, cleanup: bool) -> Result<Server, String> {
    let listener = TcpListener::bind(listen).map_err(|e| format!("listen on {listen}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let token = random_id()?;
    let url = format!("http://{address}/#{token}");
    let ledger = Ledger::open(path).map_err(|e| format!("open state: {e}"))?;
    let bus = Bus { cleanup, url, ledger: Arc::new(Mutex::new(ledger)) };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let _guard = runtime.enter();
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    bus.resume()?;
    drop(_guard);
    let stop = Arc::new(Notify::new());
    let shutdown = stop.clone().notified_owned();
    let (finished, drained) = std::sync::mpsc::channel();
    let handle = Server { url: bus.url.clone(), bus: bus.clone(), stop, drained };
    std::thread::Builder::new()
        .spawn(move || {
            runtime.block_on(async move {
                if let Err(e) = axum::serve(listener, routes(bus, &token))
                    .with_graceful_shutdown(shutdown)
                    .await
                {
                    fatal(e.to_string());
                }
                // A shutdown deadline may already have expired.
                let _ = finished.send(());
            })
        })
        .map_err(|e| format!("start bus thread: {e}"))?;
    Ok(handle)
}

fn routes(bus: Bus, token: &str) -> Router {
    let expected = format!("Bearer {token}");
    let auth = middleware::from_fn(move |req: Request, next: Next| {
        let valid = req.headers().get(header::AUTHORIZATION).is_some_and(|v| v == &expected);
        async move { if valid { next.run(req).await } else { StatusCode::UNAUTHORIZED.into_response() } }
    });
    Router::new()
        .route("/run", post(register))
        .route("/peers", get(peers))
        .route("/events", get(events))
        .route("/send", post(send))
        .route("/inbox", post(inbox))
        .route("/wait", post(wait))
        .route("/cancel", post(cancel))
        .layer(DefaultBodyLimit::disable())
        .layer(auth)
        .with_state(bus)
}

fn stream(rx: mpsc::Receiver<impl Into<Bytes> + Send + 'static>) -> Response {
    let body = Body::from_stream(ReceiverStream::new(rx).map(Ok::<_, Infallible>));
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

async fn events(State(bus): State<Bus>) -> Response {
    let (tx, rx) = mpsc::channel(128);
    let mut ledger = bus.lock();
    ledger.streams.retain(|tx| !tx.is_closed());
    if !ledger.stopping {
        ledger.streams.push(tx);
    }
    stream(rx)
}

async fn peers(State(bus): State<Bus>) -> Json<Vec<Value>> {
    Json(bus.lock().peers().collect())
}

async fn send(State(bus): State<Bus>, Json(message): Json<Message>) -> Reply {
    let mut ledger = bus.lock();
    ledger.key(&message.to).map_err(bad)?;
    ledger.commit(Change::Send { message }).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct Target {
    id: String,
    timeout: Option<f64>,
}

#[derive(Deserialize)]
struct CancelTarget {
    id: String,
    run: Option<usize>,
}

async fn cancel(State(bus): State<Bus>, Json(target): Json<CancelTarget>) -> Reply {
    let mut ledger = bus.lock();
    ledger.cancel(target.id, target.run).map_err(bad)?;
    bus.schedule(&mut ledger, None).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn inbox(State(bus): State<Bus>, Json(target): Json<Target>) -> Reply {
    let timeout = duration(target.timeout)?;
    let waiting = async {
        loop {
            let incoming = {
                let mut ledger = bus.lock();
                ledger.key(&target.id).map_err(bad)?;
                if let Some(messages) = ledger.inboxes.get(&target.id) {
                    debug_assert!(!messages.is_empty());
                    let result = Json(messages).into_response();
                    ledger.commit(Change::Consume { id: target.id.clone() }).map_err(bad)?;
                    return Ok(result);
                }
                if ledger.stopping || timeout == Some(Duration::ZERO) {
                    return Ok(Json(json!([])).into_response());
                }
                ledger.readers.entry(target.id.clone()).or_default().clone().notified_owned()
            };
            incoming.await;
        }
    };
    match timeout {
        None => waiting.await,
        Some(limit) => tokio::time::timeout(limit, waiting)
            .await
            .unwrap_or_else(|_| Ok(Json(json!([])).into_response())),
    }
}

fn duration(seconds: Option<f64>) -> Result<Option<Duration>, (StatusCode, String)> {
    seconds.map(Duration::try_from_secs_f64).transpose().map_err(|e| bad(e.to_string()))
}

#[derive(Deserialize)]
struct Wait {
    ids: Vec<String>,
    timeout: Option<f64>,
}

async fn wait(State(bus): State<Bus>, Json(request): Json<Wait>) -> Reply {
    let timeout = duration(request.timeout)?;
    let keys = {
        let ledger = bus.lock();
        request.ids.iter().map(|id| ledger.key(id)).collect::<Result<Vec<_>, _>>().map_err(bad)?
    };
    let waiting = async {
        for &key in &keys {
            bus.wait_for_tree(key).await;
        }
    };
    match timeout {
        None => waiting.await,
        Some(limit) => tokio::time::timeout(limit, waiting)
            .await
            .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "wait timed out".into()))?,
    }
    let ledger = bus.lock();
    let records: Vec<_> =
        keys.iter().map(|&key| ledger.record(key).expect("tree closed")).collect();
    debug_assert_eq!(records.len(), request.ids.len());
    drop(ledger);
    Ok(Json(records).into_response())
}

async fn register(State(bus): State<Bus>, Json(job): Json<Job>) -> Reply {
    let id = job.id.clone();
    let detach = job.detach;
    let mut ledger = bus.lock();
    let key = ledger.register(job).map_err(bad)?;
    debug_assert_eq!(ledger.runs[key].job.id, id);
    debug_assert_eq!(ledger.ready.last(), Some(&key));
    if detach {
        bus.schedule(&mut ledger, None).map_err(bad)?;
        return Ok(Json(id).into_response());
    }
    let (tx, rx) = mpsc::channel(64);
    let (tail, pending) = oneshot::channel();
    let output = Output { tx: tx.clone(), tail };
    bus.schedule(&mut ledger, Some((key, output))).map_err(bad)?;
    drop(ledger);
    tokio::spawn(async move {
        let deliver = async {
            if let Ok((first, rest)) = pending.await {
                tx.send(first).await?;
                for event in rest {
                    tx.send(event_line(&event)).await?;
                }
            }
            bus.wait_for_tree(key).await;
            let record = bus.lock().record(key).expect("tree closed");
            tx.send(format!("{record}\n")).await
        };
        tokio::select! {
            biased;
            result = deliver => if result.is_ok() { return; },
            _ = tx.closed() => {}
        }
        let target = CancelTarget { id, run: Some(key) };
        if let Err((_, e)) = cancel(State(bus), Json(target)).await {
            fatal(e);
        }
    });
    Ok(([(RUN_KEY_HEADER, key.to_string())], stream(rx)).into_response())
}

fn event_line(event: &Event) -> String {
    serde_json::to_string(event).expect("events serialize") + "\n"
}

impl Bus {
    fn lock(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn shutdown(&self) -> Result<(), String> {
        let mut active = Vec::new();
        let mut changes = {
            let mut ledger = self.lock();
            ledger.stopping = true;
            for (_, waiting) in ledger.readers.drain() {
                waiting.notify_waiters();
            }
            for (key, run) in ledger.runs.iter().enumerate() {
                if run.started && run.done.is_none() {
                    active.push(key);
                    if let Some(cancel) = &run.cancel {
                        cancel.cancel();
                    }
                }
            }
            ledger.stops.send_replace(());
            ledger.stops.subscribe()
        };
        let runtime =
            tokio::runtime::Builder::new_current_thread().build().map_err(|e| e.to_string())?;
        runtime.block_on(async {
            for key in active {
                while self.lock().runs[key].done.is_none() {
                    changes.changed().await.expect("bus still owns the sender");
                }
            }
        });
        Ok(())
    }

    async fn wait_for_tree(&self, key: usize) {
        let closed = self.lock().runs[key].on_close();
        if let Some(closed) = closed {
            closed.await;
        }
    }

    fn resume(&self) -> Result<(), String> {
        let mut ledger = self.lock();
        let lost: Vec<_> = ledger
            .runs
            .iter()
            .filter(|r| r.started && r.done.is_none())
            .map(|r| r.job.id.clone())
            .collect();
        for id in lost {
            let done = unstarted(
                Status::Failed,
                Some("server interrupted during run".into()),
                Instant::now(),
            );
            ledger.commit(Change::Finished { id, done, ts: now() })?;
        }
        self.schedule(&mut ledger, None)
    }

    fn schedule(
        &self,
        ledger: &mut Ledger,
        mut output: Option<(usize, Output)>,
    ) -> Result<(), String> {
        if ledger.stopping {
            return Ok(());
        }
        while let Some(key) = ledger.ready.pop() {
            let run = &ledger.runs[key];
            if run.started || run.done.is_some() {
                continue;
            }
            let id = run.job.id.clone();
            debug_assert_eq!(ledger.key(&id), Ok(key));
            let dependencies = || run.dependencies.iter().map(|&dep| &ledger.runs[dep].done);
            let failed = dependencies().flatten().any(|d| d.status != Status::Ok);
            if run.cancelled || failed {
                let done = if run.cancelled {
                    unstarted(Status::Cancelled, None, Instant::now())
                } else {
                    unstarted(Status::Blocked, Some("dependency failed".into()), Instant::now())
                };
                ledger.commit(Change::Finished { id, done, ts: now() })?;
                continue;
            }
            if dependencies().any(Option::is_none) {
                continue;
            }
            let tx = if output.as_ref().is_some_and(|(target, _)| *target == key) {
                output.take().map(|(_, tx)| tx)
            } else {
                None
            };
            self.start_worker(ledger, key, id, tx)?;
        }
        Ok(())
    }

    fn start_worker(
        &self,
        ledger: &mut Ledger,
        key: usize,
        id: String,
        tx: Option<Output>,
    ) -> Result<(), String> {
        let run = &ledger.runs[key];
        let job = &run.job;
        debug_assert_eq!(id, job.id);
        debug_assert!(!run.started && run.done.is_none());
        debug_assert!(!run.cancelled && run.cancel.is_none());
        let mut spec = job.spec.clone();
        spec.lineage = Some(Lineage {
            bus: self.url.clone(),
            id: id.clone(),
            parent: job.parent.clone(),
            depth: job.depth,
            max_depth: job.max_depth,
        });
        ledger.commit(Change::Started { id: id.clone() })?;
        let bus = self.clone();
        let runtime = tokio::runtime::Handle::current();
        let worker = std::thread::Builder::new().spawn(move || {
            let _guard = runtime.enter();
            bus.drive(key, spec, tx);
        });
        if let Err(err) = worker {
            let error = format!("start bus worker: {err}");
            let done = unstarted(Status::Failed, Some(error), Instant::now());
            ledger.commit(Change::Finished { id, done, ts: now() })?;
        }
        Ok(())
    }

    fn forward(
        &self,
        key: usize,
        output: Output,
        run: &mut pneuma::Run,
        deadline: Option<Instant>,
    ) {
        for event in run.by_ref() {
            if matches!(event, Event::Done(_)) {
                return;
            }
            let line = event_line(&event);
            let line = match output.tx.try_send(line) {
                Ok(()) => continue,
                Err(mpsc::error::TrySendError::Closed(_)) => return run.cancel(),
                Err(mpsc::error::TrySendError::Full(line)) => line,
            };
            if let Some(permit) = self.wait_for_space(key, &output.tx, deadline) {
                permit.send(line);
                continue;
            }
            if output.tx.is_closed() {
                return run.cancel();
            }
            // A stopped engine must be journalled even if the reader stalls. Hand its
            // remaining events to the response task, ahead of the tree result.
            let rest = run.by_ref().take_while(|event| !matches!(event, Event::Done(_))).collect();
            if output.tail.send((line, rest)).is_err() {
                debug_assert!(output.tx.is_closed());
            }
            return;
        }
    }

    fn wait_for_space<'a>(
        &self,
        key: usize,
        tx: &'a mpsc::Sender<String>,
        deadline: Option<Instant>,
    ) -> Option<mpsc::Permit<'a, String>> {
        let mut stops = self.lock().stops.subscribe();
        let cancelled = async {
            loop {
                {
                    let ledger = self.lock();
                    if ledger.stopping || ledger.runs[key].cancelled {
                        return;
                    }
                }
                stops.changed().await.expect("bus owns the sender");
            }
        };
        tokio::runtime::Handle::current().block_on(async {
            let stopped = async {
                if let Some(at) = deadline {
                    let _ = tokio::time::timeout_at(at.into(), cancelled).await;
                } else {
                    cancelled.await;
                }
            };
            tokio::select! {
                result = tx.reserve() => result.ok(),
                _ = stopped => None,
            }
        })
    }

    fn execute(&self, key: usize, spec: RunSpec, output: Option<Output>) -> Done {
        let deadline = spec.time_limit.and_then(|limit| Instant::now().checked_add(limit));
        let mut run = {
            let mut ledger = self.lock();
            let entry = &ledger.runs[key];
            assert!(entry.started && entry.done.is_none());
            assert!(entry.cancel.is_none());
            if ledger.stopping || entry.cancelled {
                return unstarted(Status::Cancelled, None, Instant::now());
            }
            let started = if self.cleanup {
                pneuma::start_reaping(spec, Path::new("/proc/self/exe"))
            } else {
                pneuma::start(spec)
            };
            match started {
                Ok(run) => {
                    ledger.runs[key].cancel = Some(run.canceller());
                    run
                }
                Err(err) => {
                    return unstarted(Status::Failed, Some(err.to_string()), Instant::now());
                }
            }
        };
        if let Some(output) = output {
            self.forward(key, output, &mut run, deadline);
        }
        run.wait()
    }

    fn drive(&self, key: usize, spec: RunSpec, output: Option<Output>) {
        let mut done = self.execute(key, spec, output);
        let mut ledger = self.lock();
        let id = ledger.runs[key].job.id.clone();
        assert_eq!(ledger.key(&id), Ok(key));
        assert!(ledger.runs[key].started);
        if done.status == Status::TimedOut {
            if let Err(e) = ledger.commit(Change::Cancel { id: id.clone(), run: None }) {
                fatal(e);
            }
        } else if ledger.runs[key].cancelled {
            done.status = Status::Cancelled;
        }
        if let Err(e) = ledger
            .commit(Change::Finished { id, done, ts: now() })
            .and_then(|_| self.schedule(&mut ledger, None))
        {
            fatal(e);
        }
    }
}

fn fatal(message: String) -> ! {
    eprintln!("pneuma: bus failed: {message}");
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_the_ledger_after_a_lock_holder_panics() {
        let ledger = Arc::new(Mutex::new(Ledger::open(None).unwrap()));
        let bus =
            Bus { cleanup: false, url: "http://127.0.0.1:0/#test".into(), ledger: ledger.clone() };
        let result = std::thread::spawn(move || {
            let _guard = ledger.lock().unwrap();
            panic!("test panic while holding ledger");
        })
        .join();
        assert!(result.is_err());
        assert!(bus.ledger.is_poisoned());
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert!(runtime.block_on(peers(State(bus.clone()))).0.is_empty());
        bus.shutdown().unwrap();
        assert!(bus.lock().stopping);
    }

    fn test_bus() -> Bus {
        Bus {
            cleanup: false,
            url: "http://127.0.0.1:0/#test".into(),
            ledger: Arc::new(Mutex::new(Ledger::open(None).unwrap())),
        }
    }

    fn add_run(bus: &Bus, id: &str) -> usize {
        let job = json!({"id":id,"engine":"codex","model":"m","effort":"low","prompt":"go"});
        bus.lock().register(serde_json::from_value(job).unwrap()).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_releases_a_writer_even_when_its_client_stops_reading() {
        let bus = test_bus();
        let key = add_run(&bus, "stalled");
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send("first".into()).unwrap();
        let writer = bus.clone();
        let task =
            tokio::task::spawn_blocking(move || writer.wait_for_space(key, &tx, None).is_some());
        tokio::time::timeout(Duration::from_secs(2), async {
            while bus.lock().stops.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            bus.lock().cancel("stalled".into(), None).unwrap();
            assert!(!task.await.unwrap());
        })
        .await
        .unwrap();
        assert_eq!(rx.try_recv().unwrap(), "first");
        assert!(rx.is_closed());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stalled_reader_can_drain_every_event_after_the_deadline() {
        let bus = test_bus();
        let key = add_run(&bus, "slow");
        let (tx, mut rx) = mpsc::channel(1);
        let (tail, pending) = oneshot::channel();
        let dir = std::env::temp_dir().join(random_id().unwrap());
        std::fs::create_dir(&dir).unwrap();
        let mut spec = RunSpec::new(pneuma::Engine::ClaudeCode, "ok");
        spec.program = Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/claude"));
        spec.cwd = Some(dir.clone());
        let worker = tokio::task::spawn_blocking(move || {
            let mut run = pneuma::start(spec).unwrap();
            bus.forward(key, Output { tx, tail }, &mut run, Some(Instant::now()));
            run.wait()
        });
        let done = tokio::time::timeout(Duration::from_secs(5), worker).await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(done.status, Status::Ok);
        let queued = rx.try_recv().unwrap();
        let (first, rest) = pending.await.unwrap();
        let event = |line: &str| serde_json::from_str::<Event>(line).unwrap();
        assert!(matches!(event(&queued), Event::Session { .. }));
        assert!(matches!(event(&first), Event::Text { .. }));
        assert!(matches!(
            rest.as_slice(),
            [
                Event::Tool { .. },
                Event::Usage { .. },
                Event::Text { .. },
                Event::Usage { .. },
                Event::Usage { .. }
            ]
        ));
        assert_eq!(
            rest.last(),
            Some(&Event::Usage { tokens: done.tokens, cost_usd: Some(0.0125) })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_pins_all_names_before_waiting_for_the_first_tree() {
        let bus = test_bus();
        let finish = |id: &str, text: &str| {
            let mut done = unstarted(Status::Failed, None, Instant::now());
            done.final_text = text.into();
            bus.lock().commit(Change::Finished { id: id.into(), done, ts: now() }).unwrap();
        };
        add_run(&bus, "running");
        add_run(&bus, "named");
        finish("named", "original");
        let request = Wait { ids: vec!["running".into(), "named".into()], timeout: Some(1.) };
        let waiting = wait(State(bus.clone()), Json(request));
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("returned while first run was still open"),
            _ = std::future::ready(()) => {}
        }
        add_run(&bus, "named");
        finish("named", "replacement");
        finish("running", "finished");
        let response = waiting.await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let records: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["final_text"], "finished");
        assert_eq!(records[1]["final_text"], "original");
    }
}
