//! One HTTP bus for a root process or a standalone queue.
use std::convert::Infallible;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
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

use crate::ledger::{Change, Entry, Job, Ledger, Message, now};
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
    bus.ledger.lock().unwrap().streams.push(tx);
    stream(rx)
}

async fn peers(State(bus): State<Bus>) -> Json<Vec<Value>> {
    Json(bus.ledger.lock().unwrap().runs.values().map(Entry::peer).collect())
}

async fn send(State(bus): State<Bus>, Json(message): Json<Message>) -> Reply {
    let mut ledger = bus.ledger.lock().unwrap();
    ledger.commit(Change::Send { message }).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct Target {
    id: String,
    timeout: Option<f64>,
}

async fn cancel(State(bus): State<Bus>, Json(target): Json<Target>) -> Reply {
    let mut ledger = bus.ledger.lock().unwrap();
    ledger.get(&target.id).map_err(bad)?;
    ledger.commit(Change::Cancel { id: target.id }).map_err(bad)?;
    bus.schedule(&mut ledger, None).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn inbox(State(bus): State<Bus>, Json(target): Json<Target>) -> Reply {
    match bus
        .until(target.timeout, |ledger| {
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
            if let Some(record) = ledger.get(id)?.record() {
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
    let mut ledger = bus.ledger.lock().unwrap();
    ledger.register(job).map_err(bad)?;
    if detach {
        bus.schedule(&mut ledger, None).map_err(bad)?;
        return Ok(Json(id).into_response());
    }
    let (tx, rx) = mpsc::channel(64);
    bus.schedule(&mut ledger, Some((&id, tx.clone()))).map_err(bad)?;
    let mut changes = ledger.changed.subscribe();
    drop(ledger);
    tokio::spawn(async move {
        loop {
            let result = bus.ledger.lock().unwrap().runs[&id].record();
            if let Some(record) = result {
                // The client may have gone away since the engine stopped.
                let _ = tx.send(format!("{record}\n")).await;
                break;
            }
            tokio::select! {
                changed = changes.changed() => changed.expect("bus owns the sender"),
                _ = tx.closed() => {
                    if let Err((_,e)) = cancel(State(bus),Json(Target{id, timeout:None})).await { fatal(e); }
                    break;
                }
            }
        }
    });
    Ok(stream(rx))
}

impl Bus {
    pub fn shutdown(&self) -> Result<(), String> {
        let mut changes = {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.stopping = true;
            for cancel in ledger.runs.values().filter_map(|r| r.cancel.as_ref()) {
                cancel.cancel();
            }
            ledger.changed.subscribe()
        };
        let runtime =
            tokio::runtime::Builder::new_current_thread().build().map_err(|e| e.to_string())?;
        runtime.block_on(async {
            while self.ledger.lock().unwrap().runs.values().any(|r| r.cancel.is_some()) {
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
        let mut changes = self.ledger.lock().unwrap().changed.subscribe();
        let waiting = async {
            loop {
                if let Some(result) = check(&mut self.ledger.lock().unwrap()).map_err(bad)? {
                    return Ok(Json(result).into_response());
                }
                changes.changed().await.expect("bus owns the sender");
            }
        };
        let Some(seconds) = seconds else {
            return waiting.await;
        };
        let duration = Duration::try_from_secs_f64(seconds).map_err(|e| bad(e.to_string()))?;
        tokio::time::timeout(duration, waiting)
            .await
            .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "wait timed out".into()))?
    }

    fn resume(&self) -> Result<(), String> {
        let mut ledger = self.ledger.lock().unwrap();
        let lost: Vec<_> = ledger
            .runs
            .values()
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

    fn schedule(&self, ledger: &mut Ledger, output: Option<(&str, Output)>) -> Result<(), String> {
        if ledger.stopping {
            return Ok(());
        }
        while let Some(id) = ledger.ready.pop() {
            let run = &ledger.runs[&id];
            if run.started || run.done.is_some() {
                continue;
            }
            let dependencies = || run.job.after.iter().map(|key| &ledger.runs[key].done);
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
            debug_assert_eq!(job.id, id);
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
                    ledger.runs.get_mut(&id).unwrap().cancel = Some(engine.canceller());
                    let tx =
                        output.as_ref().filter(|(key, _)| *key == id).map(|(_, tx)| tx.clone());
                    let bus = self.clone();
                    tokio::task::spawn_blocking(move || bus.drive(id, engine, tx));
                }
                Err(err) => {
                    let done = unstarted(Status::Failed, Some(err.to_string()), Instant::now());
                    ledger.commit(Change::Finished { id, done, ts: now() })?;
                }
            }
        }
        Ok(())
    }

    fn drive(&self, id: String, mut run: Run, output: Option<Output>) {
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
        let mut ledger = self.ledger.lock().unwrap();
        assert!(ledger.runs[&id].started);
        assert!(ledger.runs[&id].cancel.is_some());
        if done.status == Status::TimedOut {
            if let Err(e) = ledger.commit(Change::Cancel { id: id.clone() }) {
                fatal(e);
            }
        } else if ledger.runs[&id].cancelled {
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
