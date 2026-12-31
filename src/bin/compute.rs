//! Isolated, loopback-only Compute pilot. This binary is never started by Room.
#[path = "compute/guide.rs"]
mod guide;
#[path = "compute/store.rs"]
mod store;
#[path = "compute/worker.rs"]
mod worker;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::{json, Value};
use server::compute::scheduler::{self, Id, Ms, Phase, Scheduler, Status};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, sync::Arc, time::Duration};
use store::{Live, Store};
use subtle::ConstantTimeEq;
use tokio::sync::{watch, Mutex};
use tokio_postgres::{NoTls, Transaction};

const PROFILE: &str = "guide.gemma4.v1";
fn new_id() -> Id {
    scheduler::uuid(&mut rand::rngs::OsRng)
}
pub enum Fault {
    Invalid,
    Auth,
    Forbidden,
    Missing,
    Conflict,
    Expired,
    Limited,
    Unavailable,
}
type Result<T> = std::result::Result<T, Fault>;
impl From<scheduler::Error> for Fault {
    fn from(e: scheduler::Error) -> Self {
        use scheduler::Error::*;
        match e {
            Invalid => Self::Invalid,
            Missing => Self::Missing,
            Expired => Self::Expired,
            Conflict => Self::Conflict,
            Limited => Self::Limited,
        }
    }
}
impl From<tokio_postgres::Error> for Fault {
    fn from(e: tokio_postgres::Error) -> Self {
        match e.code().map(|c| c.code()) {
            Some("23505") => Self::Conflict,
            Some("22007" | "22008") => Self::Invalid,
            _ => Self::Unavailable,
        }
    }
}
impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Invalid => (400, "invalid"),
            Self::Auth => (401, "unauthenticated"),
            Self::Forbidden => (403, "forbidden"),
            Self::Missing => (404, "not_found"),
            Self::Conflict => (409, "conflict"),
            Self::Expired => (410, "expired"),
            Self::Limited => (429, "limited"),
            Self::Unavailable => (503, "unavailable"),
        };
        (
            StatusCode::from_u16(status).unwrap(),
            Json(json!({"code":code,"request_id":new_id()})),
        )
            .into_response()
    }
}
fn check(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Fault::Invalid)
    }
}
fn fields(body: &Value, allowed: &[&str]) -> Result<()> {
    check(
        body.as_object()
            .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str()))),
    )
}
fn int(v: &Value, min: i32, max: i32) -> Result<i32> {
    v.as_i64()
        .and_then(|i| i32::try_from(i).ok())
        .filter(|i| (min..=max).contains(i))
        .ok_or(Fault::Invalid)
}
fn positive(v: &Value) -> Result<i32> {
    int(v, 1, i32::MAX)
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
fn uuid(v: &Value) -> Result<&str> {
    let s = v.as_str().ok_or(Fault::Invalid)?;
    check(
        s.len() == 36
            && s.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            }),
    )?;
    Ok(s)
}
fn fingerprint(key: &[u8], body: &Value) -> Vec<u8> {
    // Fixed-length domain and digest. Only the server can correlate fingerprints.
    Sha256::new()
        .chain_update(b"ekza-compute-v1")
        .chain_update(key)
        .chain_update(Sha256::digest(body.to_string()))
        .finalize()
        .to_vec()
}

struct App {
    store: Mutex<Store>,
    key: String,
    changes: watch::Sender<u64>,
}
struct Request {
    path: String,
    get: bool,
    body: Value,
    key: String,
    turn: Option<String>,
}
enum Reply {
    Done(Value),
    Empty,
    Wait,
}
impl App {
    async fn apply(&self, r: Option<&Request>, first: bool) -> Result<Reply> {
        let mut db = self.store.lock().await;
        if r.is_none() && db.live.pool.jobs.is_empty() && db.live.pool.sessions.is_empty() {
            return Ok(Reply::Empty);
        }
        let Store {
            client,
            epoch,
            live,
        } = &mut *db;
        let tx = client.transaction().await?;
        let now = store::clock(&tx, *epoch).await?;
        let mut next = live.clone();
        next.advance(&tx, now).await?;
        store::save(&tx, &live.pool, &next.pool).await?;
        let before = next.pool.clone();
        let reply = if let Some(r) = r {
            let parts: Vec<_> = r.path.split('/').collect();
            let digest = fingerprint(self.key.as_bytes(), &r.body);
            if matches!(parts[0], "jobs" | "turns") {
                if !bool::from(self.key.as_bytes().ct_eq(r.key.as_bytes())) {
                    return Err(Fault::Auth);
                }
                guide::handle(&tx, &mut next, *epoch, &parts, r, &digest).await?
            } else {
                if r.get || bool::from(self.key.as_bytes().ct_eq(r.key.as_bytes())) {
                    return Err(Fault::Auth);
                }
                worker::handle(&tx, &mut next, &parts, r, &digest, first).await?
            }
        } else {
            Reply::Empty
        };
        next.pool.dispatch(&mut rand::rngs::OsRng);
        store::save(&tx, &before, &next.pool).await?;
        next.prune();
        let notify = live.pool.jobs != next.pool.jobs || live.pool.attempts != next.pool.attempts;
        // Never publish speculative state. An ambiguous commit fences this process.
        if tx.commit().await.is_err() {
            std::process::exit(1);
        }
        *live = next;
        if notify {
            self.changes.send_modify(|v| *v = v.wrapping_add(1))
        }
        Ok(reply)
    }
}

async fn route(
    State(app): State<Arc<App>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    if headers.contains_key("origin") || headers.contains_key("cookie") {
        return Err(Fault::Forbidden);
    }
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|s| hex(s, 64))
        .ok_or(Fault::Auth)?
        .to_owned();
    let path = uri
        .path()
        .strip_prefix("/v1/")
        .ok_or(Fault::Missing)?
        .to_owned();
    check(path.len() <= 150 && (method == Method::POST || method == Method::GET))?;
    let get = method == Method::GET;
    let wait = if get && path.starts_with("jobs/") {
        match uri.query() {
            None => 0,
            Some(q) => q
                .strip_prefix("wait_ms=")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v <= 10000)
                .ok_or(Fault::Invalid)?,
        }
    } else {
        check(uri.query().is_none())?;
        if path.ends_with("/offers") {
            10000
        } else {
            0
        }
    };
    let turn = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = if get {
        check(body.is_empty())?;
        Value::Null
    } else {
        check(
            headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("application/json")),
        )?;
        serde_json::from_slice(&body).map_err(|_| Fault::Invalid)?
    };
    let req = Arc::new(Request {
        key,
        path,
        body,
        get,
        turn,
    });
    let mut changes = app.changes.subscribe();
    // Include a small response margin for the server-side ten-second poll.
    let until = tokio::time::Instant::now()
        + Duration::from_millis(if req.path.ends_with("/offers") {
            wait + 100
        } else {
            wait
        });
    let mut first = true;
    loop {
        changes.borrow_and_update();
        let (state, r) = (app.clone(), req.clone());
        // Client disconnects cannot interrupt the commit -> RAM hand-off.
        let result = tokio::spawn(async move { state.apply(Some(&r), first).await })
            .await
            .map_err(|_| Fault::Unavailable)??;
        first = false;
        let elapsed = tokio::time::Instant::now() >= until;
        match result {
            Reply::Done(v) => {
                let pending = matches!(v["state"].as_str(), Some("queued" | "offered" | "running"));
                if !pending || elapsed || !get {
                    let code = if req.path == "jobs" {
                        StatusCode::ACCEPTED
                    } else {
                        StatusCode::OK
                    };
                    return Ok((code, Json(v)).into_response());
                }
            }
            Reply::Wait if !elapsed => {}
            _ => return Ok(StatusCode::NO_CONTENT.into_response()),
        }
        let _ = tokio::time::timeout_at(until, changes.changed()).await;
    }
}

async fn serve() -> Result<()> {
    let setting = |k: &str| env::var(k).map_err(|_| Fault::Invalid);
    let port = |k: &str| setting(k)?.parse::<u16>().map_err(|_| Fault::Invalid);
    let key = std::fs::read_to_string(setting("EKZA_COMPUTE_APP_KEY_FILE")?)
        .map_err(|_| Fault::Invalid)?
        .trim()
        .to_owned();
    check(hex(&key, 64))?;
    let mut config = tokio_postgres::Config::new();
    config
        .host("127.0.0.1")
        .port(port("EKZA_COMPUTE_PG_PORT")?)
        .dbname("ekza_compute_pilot")
        .user(&setting("EKZA_COMPUTE_PG_USER")?)
        .password(setting("EKZA_COMPUTE_PG_PASSWORD")?);
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        if connection.await.is_err() {
            std::process::exit(1)
        }
    });
    let app = Arc::new(App {
        store: Mutex::new(Store::acquire(client).await?),
        key,
        changes: watch::channel(0).0,
    });
    let bind = tokio::net::TcpListener::bind(("127.0.0.1", port("EKZA_COMPUTE_PORT")?))
        .await
        .map_err(|_| Fault::Unavailable)?;
    let ticker = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if ticker.apply(None, false).await.is_err() {
                std::process::exit(1)
            }
        }
    });
    let router = Router::new()
        .fallback(route)
        .layer(DefaultBodyLimit::max(131072))
        .layer(axum::middleware::map_response(
            |mut response: Response| async move {
                response
                    .headers_mut()
                    .insert("cache-control", "no-store".parse().unwrap());
                response
            },
        ))
        .with_state(app);
    println!(
        "Compute ready on loopback port {}",
        bind.local_addr().unwrap().port()
    );
    axum::serve(bind, router)
        .await
        .map_err(|_| Fault::Unavailable)
}

#[tokio::main]
async fn main() {
    if let Err(fault) = serve().await {
        eprintln!(
            "Compute startup failed ({})",
            fault.into_response().status()
        );
        std::process::exit(1)
    }
}
