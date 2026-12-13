//! One HTTP bus for a root process or a standalone queue.
use std::convert::Infallible;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use pneuma::{Event, Lineage, Run, Status};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::client::RUN_KEY_HEADER;
use crate::ledger::{Change, Job, Ledger, Message, now};
use crate::{random_id, unstarted};

#[derive(Clone)]
pub struct Bus {
    pub url: String,
    ledger: Arc<Mutex<Ledger>>,
}

type Output = mpsc::Sender<String>;
type Reply = Result<Response, (StatusCode, String)>;

fn bad(message: String) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message)
}

pub fn start(listen: &str, path: Option<&Path>) -> Result<Bus, String> {
    let listener = TcpListener::bind(listen).map_err(|e| format!("listen on {listen}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let token = random_id()?;
    let url = format!("http://{address}/#{token}");
    let ledger = Ledger::open(path).map_err(|e| format!("open state: {e}"))?;
    let bus = Bus { url, ledger: Arc::new(Mutex::new(ledger)) };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let _guard = runtime.enter();
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    bus.resume()?;
    drop(_guard);
    let handle = bus.clone();
    std::thread::spawn(move || {
        runtime.block_on(async move {
            if let Err(e) = axum::serve(listener, routes(bus, &token)).await {
                fatal(e.to_string());
            }
        })
    });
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

fn stream(rx: mpsc::Receiver<String>) -> Response {
    let body = Body::from_stream(ReceiverStream::new(rx).map(Ok::<_, Infallible>));
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

async fn events(State(bus): State<Bus>) -> Response {
    let (tx, rx) = mpsc::channel(128);
    bus.lock().streams.push(tx);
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
    match bus
        .until(target.timeout, |ledger| {
            ledger.key(&target.id)?;
            let Some(messages) = ledger.inboxes.get(&target.id) else {
                return Ok(None);
            };
            let result = json!(messages);
            ledger.commit(Change::Consume { id: target.id.clone() })?;
            Ok(Some(result))
        })
        .await
    {
        Err((StatusCode::REQUEST_TIMEOUT, _)) => Ok(Json(json!([])).into_response()),
        other => other,
    }
}

#[derive(Deserialize)]
struct Wait {
    ids: Vec<String>,
    timeout: Option<f64>,
}

async fn wait(State(bus): State<Bus>, Json(request): Json<Wait>) -> Reply {
    bus.until(request.timeout, |ledger| {
        let mut records = Vec::new();
        for id in &request.ids {
            if let Some(record) = ledger.record(ledger.key(id)?) {
                records.push(record);
            }
        }
        Ok((records.len() == request.ids.len()).then_some(Value::Array(records)))
    })
    .await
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
    bus.schedule(&mut ledger, Some((key, tx.clone()))).map_err(bad)?;
    let mut changes = ledger.changed.subscribe();
    drop(ledger);
    tokio::spawn(async move {
        loop {
            let result = bus.lock().record(key);
            if let Some(record) = result {
                // The client may have gone away since the engine stopped.
                let _ = tx.send(format!("{record}\n")).await;
                break;
            }
            tokio::select! {
                changed = changes.changed() => changed.expect("bus owns the sender"),
                _ = tx.closed() => {
                    if let Err((_, e)) = cancel(State(bus), Json(CancelTarget { id, run: Some(key) })).await {
                        fatal(e);
                    }
                    break;
                }
            }
        }
    });
    Ok(([(RUN_KEY_HEADER, key.to_string())], stream(rx)).into_response())
}

impl Bus {
    fn lock(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn shutdown(&self) -> Result<(), String> {
        let mut changes = {
            let mut ledger = self.lock();
            ledger.stopping = true;
            for cancel in ledger.runs.iter().filter_map(|r| r.cancel.as_ref()) {
                cancel.cancel();
            }
            ledger.changed.subscribe()
        };
        let runtime =
            tokio::runtime::Builder::new_current_thread().build().map_err(|e| e.to_string())?;
        runtime.block_on(async {
            while self.lock().runs.iter().any(|r| r.cancel.is_some()) {
                changes.changed().await.expect("bus still owns the sender");
            }
        });
        Ok(())
    }

    async fn until(
        &self,
        seconds: Option<f64>,
        mut check: impl FnMut(&mut Ledger) -> Result<Option<Value>, String>,
    ) -> Reply {
        let mut changes = self.lock().changed.subscribe();
        let waiting = async {
            loop {
                if let Some(result) = check(&mut self.lock()).map_err(bad)? {
                    debug_assert!(result.is_array(), "wait and inbox return lists");
                    return Ok(Json(result).into_response());
                }
                changes.changed().await.expect("bus owns the sender");
            }
        };
        let Some(seconds) = seconds else {
            return waiting.await;
        };
        let duration = Duration::try_from_secs_f64(seconds).map_err(|e| bad(e.to_string()))?;
        debug_assert!(seconds.is_finite() && seconds >= 0.);
        tokio::time::timeout(duration, waiting)
            .await
            .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "wait timed out".into()))?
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

    fn schedule(&self, ledger: &mut Ledger, output: Option<(usize, Output)>) -> Result<(), String> {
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
            let job = &run.job;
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
            match pneuma::start(spec) {
                Ok(engine) => {
                    ledger.runs[key].cancel = Some(engine.canceller());
                    let tx = output
                        .as_ref()
                        .filter(|(target, _)| *target == key)
                        .map(|(_, tx)| tx.clone());
                    let bus = self.clone();
                    tokio::task::spawn_blocking(move || bus.drive(key, id, engine, tx));
                }
                Err(err) => {
                    let done = unstarted(Status::Failed, Some(err.to_string()), Instant::now());
                    ledger.commit(Change::Finished { id, done, ts: now() })?;
                }
            }
        }
        Ok(())
    }

    fn drive(&self, key: usize, id: String, mut run: Run, output: Option<Output>) {
        if let Some(tx) = output {
            for event in run.by_ref() {
                if matches!(event, Event::Done(_)) {
                    break;
                }
                let line = serde_json::to_string(&event).expect("events serialize") + "\n";
                if tx.blocking_send(line).is_err() {
                    run.cancel();
                    break;
                }
            }
        }
        let mut done = run.wait();
        let mut ledger = self.lock();
        assert_eq!(ledger.key(&id), Ok(key));
        assert!(ledger.runs[key].started);
        assert!(ledger.runs[key].cancel.is_some());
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
        let bus = Bus { url: "http://127.0.0.1:0/#test".into(), ledger: ledger.clone() };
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
}
