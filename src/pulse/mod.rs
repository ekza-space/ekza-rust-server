//! Optional, anonymous usage counters. No shared account, room or socket state.
pub(crate) mod activity;
pub(crate) mod compute;
mod counts;
mod journey;
mod store;

use axum::{
    extract::{DefaultBodyLimit, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::{
    io,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    thread,
};
use subtle::ConstantTimeEq;
use tokio::sync::oneshot;

const WORLDS: &[&str] = &[
    "hall",
    "site",
    "agora",
    "garden",
    "life",
    "compute",
    "chess",
    "museum",
    "club",
    "piano",
    "academy",
    "radar",
    "duel",
    "forest",
    "nightshift",
    "omoba",
    "games",
    "computronium",
    "planets",
    "planet",
    "home",
    "world",
    "sandbox",
    "build",
    "trail",
    "room",
    "cube",
    "cosmos",
    "demo",
    "circuit",
    "lanterns",
    "vault",
    "starfall",
    "courier",
    "bloom",
    "tide",
    "dash",
    "frost",
    "experience",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Visit {
    id: String,
    seq: u32,
    world: String,
    device: String,
    lang: String,
    active: bool,
    elapsed: u64,
    journey: Option<String>,
    day: Option<journey::Day>,
    launch: Option<bool>,
    boot: Option<u64>,
    failed: Option<bool>,
}

impl Visit {
    fn valid(&self) -> bool {
        self.id.len() == 32
            && self.id.bytes().all(|c| c.is_ascii_hexdigit())
            && self.journey.as_deref().is_none_or(journey::valid)
            && self.boot.is_none_or(|ms| ms <= 300_000)
            && (self.launch == Some(true)
                || (self.boot.is_none() && self.failed.is_none() && self.journey.is_none()))
            && self.seq > 0
            && self.elapsed <= 86_400_000
            && WORLDS.contains(&self.world.as_str())
            && matches!(self.lang.as_str(), "en" | "ru" | "zh")
            && matches!(self.device.as_str(), "mobile" | "desktop" | "xr")
    }
}

// Single process-wide writer. Rooms never wait on persistence or on a report.
// Disabled analytics and a saturated queue must not interfere with gameplay.
static TELEMETRY: std::sync::OnceLock<mpsc::SyncSender<Message>> = std::sync::OnceLock::new();
pub(crate) enum Metric {
    Activity(activity::Event),
    Compute(compute::Event),
}
pub(crate) fn record(event: Metric) {
    if let Some(tx) = TELEMETRY.get() {
        let _ = tx.try_send(Message::Metric(event));
    }
}

enum Message {
    Metric(Metric),
    Landing(journey::Landing, oneshot::Sender<bool>),
    Visit(Visit, oneshot::Sender<bool>),
    Report(u64, oneshot::Sender<serde_json::Value>),
    Shutdown,
}

struct Api {
    data: PathBuf,
    key: String,
    tx: mpsc::SyncSender<Message>,
    budget: Mutex<(std::time::Instant, u32)>,
}

pub struct Worker(mpsc::SyncSender<Message>, thread::JoinHandle<()>);

impl Worker {
    pub fn shutdown(self) {
        let _ = self.0.send(Message::Shutdown);
        let _ = self.1.join();
    }
}

pub fn routes(data: &str) -> io::Result<(Router, Option<Worker>)> {
    let Some(file) = std::env::var_os("EKZA_PULSE_KEY_FILE") else {
        return Ok((Router::new(), None));
    };
    let key = std::fs::read_to_string(file)?.trim().to_owned();
    if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::other("expected a 32-byte hex pulse key"));
    }
    let (api, worker) = start(PathBuf::from(data).join("pulse"), key)?;
    let _ = TELEMETRY.set(worker.0.clone());
    Ok((api, Some(worker)))
}

fn start(root: PathBuf, key: String) -> io::Result<(Router, Worker)> {
    let (tx, rx) = mpsc::sync_channel(1024);
    let (ready, wait) = mpsc::channel();
    let data = root.parent().unwrap_or(&root).to_owned();
    let worker = thread::Builder::new()
        .name("pulse".to_owned())
        .spawn(move || store::run(root, rx, ready))?;
    wait.recv().map_err(io::Error::other)??;
    let api = Arc::new(Api {
        data,
        key,
        tx: tx.clone(),
        budget: Mutex::new((std::time::Instant::now(), 0)),
    });
    let r = Router::new()
        .route("/api/v1/pulse/landing", post(landing))
        .route("/api/v1/pulse/visit", post(visit))
        .route("/api/v1/pulse/report", get(report))
        .layer(DefaultBodyLimit::max(512))
        .with_state(api);
    Ok((r, Worker(tx, worker)))
}

async fn visit(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    Json(v): Json<Visit>,
) -> StatusCode {
    if headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) != Some("https://space.ekza.io") {
        return StatusCode::FORBIDDEN;
    }
    if !v.valid() {
        return StatusCode::BAD_REQUEST;
    }
    ingest(api, |reply| Message::Visit(v, reply)).await
}

async fn landing(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    Json(event): Json<journey::Landing>,
) -> StatusCode {
    if !matches!(
        headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()),
        Some("https://ekza.io" | "https://www.ekza.io")
    ) {
        return StatusCode::FORBIDDEN;
    }
    if !journey::valid(&event.id) {
        return StatusCode::BAD_REQUEST;
    }
    ingest(api, |reply| Message::Landing(event, reply)).await
}

async fn ingest(
    api: Arc<Api>,
    message: impl FnOnce(oneshot::Sender<bool>) -> Message,
) -> StatusCode {
    {
        let Ok(mut budget) = api.budget.lock() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        if budget.0.elapsed().as_secs() >= 1 {
            *budget = (std::time::Instant::now(), 0);
        }
        budget.1 += 1;
        if budget.1 > 2000 {
            return StatusCode::TOO_MANY_REQUESTS;
        }
    }
    let (reply, rx) = oneshot::channel();
    if api.tx.try_send(message(reply)).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match rx.await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::TOO_MANY_REQUESTS,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    hours: u64,
}

async fn report(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    Query(range): Query<Range>,
) -> Response {
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !bool::from(key.as_bytes().ct_eq(api.key.as_bytes())) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !matches!(range.hours, 24 | 168 | 720) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (reply, rx) = oneshot::channel();
    if api
        .tx
        .try_send(Message::Report(range.hours, reply))
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match rx.await {
        Ok(mut body) => {
            let dir = api.data.clone();
            if let Ok(Some(value)) =
                tokio::task::spawn_blocking(move || activity::inventory(&dir)).await
            {
                body["inventory"] = value;
            }
            if let Ok(Ok(rows)) = tokio::task::spawn_blocking(move || {
                crate::realtime::education::report(&api.data, range.hours)
            })
            .await
            {
                body["education"] = serde_json::json!(rows);
            }
            ([(header::CACHE_CONTROL, "private, no-store")], Json(body)).into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests;
