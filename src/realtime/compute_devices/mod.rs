//! Installation credentials terminate here. Only the reviewed installation may
//! use the existing single Guide slot. No account data goes to Guide or workers.
mod store;

use super::{
    ekza::Registry,
    guide::{self, Bridge},
};
use crate::{
    limits::TokenBucket,
    pulse::compute::{self, Event},
};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode as Status},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use store::Store;
use tokio::sync::Semaphore;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// Local administrator only. No public API can approve a machine for real chat.
pub async fn review(dir: &str) -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(2).collect();
    if args.len() != 3 || !matches!(args[0].as_str(), "approve" | "disable") {
        return Err("Usage: server compute-review approve|disable DEVICE_ID MODEL_DIGEST".into());
    }
    let store = Store::open(Path::new(dir))?;
    let result = store
        .review(&args[1], &args[2], args[0] == "approve", now())
        .await
        .map_err(|status| format!("Review rejected ({status})"))?;
    println!(
        "{}",
        json!({"state":result["device"]["state"],"approved":result["device"]["approved"]})
    );
    Ok(())
}

#[derive(Clone)]
pub(super) struct Devices(Arc<Inner>);
struct Inner {
    store: Store,
    registry: Registry,
    guide: Arc<Bridge>,
    enroll: Mutex<TokenBucket>,
    agents: Mutex<TokenBucket>,
    owners: Mutex<TokenBucket>,
    claims: Mutex<TokenBucket>,
    work: Mutex<TokenBucket>,
    telemetry: Mutex<TokenBucket>,
    registry_limit: Semaphore,
    inflight: Mutex<Option<Job>>,
}

struct Job {
    id: String,
    grant: (String, i64),
    deadline: u64,
}

impl Devices {
    pub(super) fn open(
        dir: &Path,
        registry: Registry,
        guide: Arc<Bridge>,
    ) -> std::io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            store: Store::open(dir)?,
            registry,
            guide,
            enroll: Mutex::new(TokenBucket::new(32, 1.0)),
            agents: Mutex::new(TokenBucket::new(256, 128.0)),
            owners: Mutex::new(TokenBucket::new(128, 64.0)),
            claims: Mutex::new(TokenBucket::new(30, 2.0)),
            work: Mutex::new(TokenBucket::new(80, 40.0)),
            telemetry: Mutex::new(TokenBucket::new(2, 0.5)),
            registry_limit: Semaphore::new(32),
            inflight: Mutex::new(None),
        })))
    }
    pub(super) async fn require_legacy(&self) -> Result<(), Status> {
        if self.0.store.legacy().await {
            Ok(())
        } else {
            Err(Status::FORBIDDEN)
        }
    }
    pub(super) fn routes(self) -> Router {
        Router::new()
            .route("/api/v1/compute/device", post(device))
            .route("/api/v1/compute/worker", post(worker))
            .route("/api/v1/compute/owner", post(owner))
            .with_state(self)
    }
}

fn budget(limit: &Mutex<TokenBucket>) -> Result<(), Status> {
    if limit.lock().is_ok_and(|mut b| b.try_take()) {
        Ok(())
    } else {
        Err(Status::TOO_MANY_REQUESTS)
    }
}
fn credential(headers: &HeaderMap, browser: bool) -> Result<String, Status> {
    let mut origin = headers.get_all(header::ORIGIN).iter();
    let first = origin.next();
    if browser {
        if !matches!(
            first.and_then(|v| v.to_str().ok()),
            Some("https://space.ekza.io" | "https://compute.ekza.io")
        ) || origin.next().is_some()
        {
            return Err(Status::FORBIDDEN);
        }
    } else if first.is_some() || headers.contains_key(header::COOKIE) {
        return Err(Status::FORBIDDEN);
    }
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let token = auth
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(Status::UNAUTHORIZED)?;
    if auth.next().is_some()
        || !(32..=256).contains(&token.len())
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Status::UNAUTHORIZED);
    }
    Ok(token.to_owned())
}
fn reply(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "private, no-store")], Json(value)).into_response()
}
async fn device(State(Devices(api)): State<Devices>, req: Request) -> Result<Response, Status> {
    let key = credential(req.headers(), false)?;
    budget(&api.agents)?;
    let body = guide::payload(req, 512).await?;
    if body["action"] == "pair" {
        budget(&api.enroll)?;
    }
    Ok(reply(api.store.device(&key, body, now()).await?))
}
async fn owner(State(Devices(api)): State<Devices>, req: Request) -> Result<Response, Status> {
    let token = credential(req.headers(), true)?;
    budget(&api.owners)?;
    let body = guide::payload(req, 512).await?;
    let permit = api
        .registry_limit
        .try_acquire()
        .map_err(|_| Status::TOO_MANY_REQUESTS)?;
    let session = api.registry.session(&token).await.map_err(|e| match e.0 {
        401 | 403 => Status::UNAUTHORIZED,
        _ => Status::SERVICE_UNAVAILABLE,
    })?;
    drop(permit);
    let account = session["account"]["id"]
        .as_str()
        .ok_or(Status::UNAUTHORIZED)?;
    if matches!(body["action"].as_str(), Some("preview" | "claim")) {
        budget(&api.claims)?;
    }
    let username = session["account"]["username"].as_str();
    Ok(reply(
        api.store.account(account, username, body, now()).await?,
    ))
}

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields, rename_all = "camelCase")]
enum Call {
    Poll {},
    GpuLoad {
        #[serde(rename = "gpuPercent")]
        percent: u8,
    },
    Result {
        id: String,
        result: Option<Completion>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    model: String,
    done: bool,
    response: String,
    prompt_eval_count: u32,
    eval_count: u32,
}
impl Completion {
    fn valid(&self) -> bool {
        self.model == "gemma4:26b-a4b-it-q4_K_M"
            && self.done
            && !self.response.is_empty()
            && self.response.len() <= 8192
            && self.prompt_eval_count <= 4096
            && (1..=192).contains(&self.eval_count)
    }
}

async fn worker(State(Devices(api)): State<Devices>, req: Request) -> Result<Response, Status> {
    let key = credential(req.headers(), false)?;
    budget(&api.work)?;
    let body = guide::payload(req, 16 * 1024).await?;
    let call: Call = serde_json::from_value(body.clone()).map_err(|_| Status::BAD_REQUEST)?;
    let grant = api.store.authorize(&key, now()).await?;
    match call {
        Call::GpuLoad { percent } => {
            if percent > 100 {
                return Err(Status::BAD_REQUEST);
            }
            budget(&api.telemetry)?;
            api.store
                .sample(&grant.0, Some(percent), false, now())
                .await?;
            compute::record(Event::Gpu(percent));
            Ok(reply(json!({"ok":true})))
        }
        Call::Poll {} => {
            let value = api
                .guide
                .relay_value("/guide/worker", "worker", body)
                .await?;
            // Pause, revoke or reassignment during a long poll voids it.
            if api.store.authorize(&key, now()).await? != grant {
                return Err(Status::FORBIDDEN);
            }
            if let Some(id) = value["job"]["id"].as_str() {
                if value["job"]["model"] != "gemma4:26b-a4b-it-q4_K_M" {
                    return Err(Status::BAD_GATEWAY);
                }
                *api.inflight
                    .lock()
                    .map_err(|_| Status::SERVICE_UNAVAILABLE)? = Some(Job {
                    id: id.to_owned(),
                    grant,
                    deadline: now() + 17,
                });
            } else if !value["job"].is_null() {
                return Err(Status::BAD_GATEWAY);
            }
            Ok(reply(value))
        }
        Call::Result { id, result } => {
            if result.as_ref().is_some_and(|r| !r.valid()) {
                return Err(Status::BAD_REQUEST);
            }
            {
                let mut slot = api
                    .inflight
                    .lock()
                    .map_err(|_| Status::SERVICE_UNAVAILABLE)?;
                if !slot
                    .as_ref()
                    .is_some_and(|j| j.grant == grant && j.id == id && now() <= j.deadline)
                {
                    return Ok(reply(json!({"accepted":false})));
                }
                slot.take();
            }
            let value = api
                .guide
                .relay_value("/guide/worker", "worker", body)
                .await?;
            // Relay acknowledgments are operational counts, never financial receipts.
            if value["accepted"] == true && result.is_some() {
                api.store.sample(&grant.0, None, true, now()).await?;
            }
            Ok(reply(value))
        }
    }
}
