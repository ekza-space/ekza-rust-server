//! Optional loopback guide for Portal Hall. Only accepted, explicitly addressed
//! chat reaches /reply. The optional HTTP endpoints never relay the roster.
use super::{space_room_name, ChatBroadcast, ClientsState, PresenceRoom, MAX_CHAT_LEN};
use crate::{
    limits::TokenBucket,
    pulse::compute::{self, Event},
};
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use socketioxide::{extract::SocketRef, SocketIo};
use std::{
    io::Read,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tower_http::cors::CorsLayer;

const HALL: PresenceRoom = PresenceRoom::Space(1);

pub(super) struct Bridge {
    url: reqwest::Url,
    key: String,
    client: reqwest::Client,
    slots: Semaphore,
    browser: Semaphore,
    workers: Semaphore,
    telemetry: Mutex<TokenBucket>,
}

#[derive(Deserialize)]
struct Answer {
    message: String,
    action: Option<String>,
    engine: Option<String>,
}

impl Bridge {
    pub(super) fn from_env() -> Option<Self> {
        let port = std::env::var("EKZA_HALL_GUIDE_PORT").ok()?.parse().ok()?;
        let key = match std::env::var_os("EKZA_HALL_GUIDE_KEY_FILE") {
            Some(path) => read_key(path)?,
            None => std::env::var("EKZA_HALL_GUIDE_KEY").ok()?,
        };
        Self::new(port, key)
    }

    pub(super) fn new(port: u16, key: String) -> Option<Self> {
        if port == 0
            || key.is_empty()
            || key.len() > 256
            || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(22))
            .build()
            .ok()?;
        Some(Self {
            url: format!("http://127.0.0.1:{port}/reply").parse().ok()?,
            key,
            client,
            slots: Semaphore::new(8),
            browser: Semaphore::new(16),
            workers: Semaphore::new(4),
            telemetry: Mutex::new(TokenBucket::new(2, 0.5)),
        })
    }

    fn prompt(request: &Value) -> Option<(&str, &str)> {
        let ticket = request.get("ticket")?.as_str()?;
        let lang = request.get("lang")?.as_str()?;
        if !is_token(ticket) || !matches!(lang, "en" | "ru" | "zh") {
            return None;
        }
        Some((ticket, lang))
    }

    async fn ask(&self, request: &Value, chat: &ChatBroadcast) -> Option<Answer> {
        let (ticket, lang) = Self::prompt(request)?;
        // Never enqueue a backlog of player messages during slow inference.
        let _slot = self.slots.try_acquire().ok()?;
        let res = self.client.post(self.url.clone())
            .bearer_auth(&self.key)
            .json(&json!({
                "ticket": ticket, "lang": lang, "messageId": chat.message_id, "message": chat.message
            }))
            .send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        let bytes = bounded_reply(res, 4096).await?;
        let mut answer: Answer = serde_json::from_slice(&bytes).ok()?;
        answer.message = answer.message.trim().to_owned();
        if answer.message.is_empty() || answer.message.chars().count() > MAX_CHAT_LEN {
            return None;
        }
        answer.action = answer
            .action
            .filter(|a| (1..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_graphic()));
        Some(answer)
    }

    async fn relay(&self, path: &str, owner: &str, body: Value) -> Result<Response, StatusCode> {
        let data = self.relay_value(path, owner, body).await?;
        Ok(([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response())
    }

    pub(super) async fn relay_value(
        &self,
        path: &str,
        owner: &str,
        body: Value,
    ) -> Result<Value, StatusCode> {
        // Long polls cannot occupy the slots needed for chat or history.
        let (slots, timeout, limit) = if path == "/guide/worker" {
            (&self.workers, 18, 32 * 1024)
        } else {
            (&self.browser, 4, 64 * 1024)
        };
        let _slot = slots
            .try_acquire()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        let url = self.url.join(path).map_err(|_| StatusCode::BAD_GATEWAY)?;
        let response = self
            .client
            .post(url)
            .timeout(Duration::from_secs(timeout))
            .bearer_auth(&self.key)
            .json(&json!({"owner":owner, "body":body}))
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        match response.status() {
            StatusCode::OK => (),
            status @ (StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::TOO_MANY_REQUESTS) => return Err(status),
            _ => return Err(StatusCode::BAD_GATEWAY),
        }
        let bytes = bounded_reply(response, limit)
            .await
            .ok_or(StatusCode::BAD_GATEWAY)?;
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
        if !data.is_object() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(data)
    }
}

async fn bounded_reply(mut res: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if bytes.len() + chunk.len() > limit {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

fn read_key(path: std::ffi::OsString) -> Option<String> {
    let mut value = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(259)
        .read_to_string(&mut value)
        .ok()?;
    (value.len() < 259).then(|| value.trim_end_matches(['\r', '\n']).to_owned())
}

fn is_token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

const SPACE: &str = "https://space.ekza.io";
const COOKIE: &str = "__Host-ekza_guide=";

pub(super) fn routes(
    guide: Option<Arc<Bridge>>,
    registry: super::ekza::Registry,
    dir: &std::path::Path,
) -> std::io::Result<Router> {
    let Some(guide) = guide else {
        return Ok(Router::new());
    };
    let devices = super::compute_devices::Devices::open(dir, registry, guide.clone())?;
    let worker_key = std::env::var_os("EKZA_HALL_WORKER_KEY_FILE").and_then(read_key);
    let proxy_cors = std::env::var("EKZA_HALL_GUIDE_PROXY_CORS").as_deref() == Ok("1");
    Ok(build_routes(guide, worker_key, proxy_cors)
        .layer(Extension(devices.clone()))
        .merge(devices.routes()))
}

fn build_routes(guide: Arc<Bridge>, worker_key: Option<String>, proxy_cors: bool) -> Router {
    let mut api = Router::new()
        .route("/api/characters/guide/ticket", post(browser))
        .route("/api/characters/guide/history", post(browser))
        .route("/api/characters/guide/forget", post(browser));
    // Some reverse proxies already answer preflight and append headers.
    // Browser origins are checked inside the handler in either configuration.
    if !proxy_cors {
        api = api.layer(
            CorsLayer::new()
                .allow_origin([HeaderValue::from_static(SPACE)])
                .allow_methods([Method::POST])
                .allow_headers([header::CONTENT_TYPE])
                .allow_credentials(true),
        );
    }
    if let Some(key) = worker_key.filter(|key| is_token(key) && key != &guide.key) {
        api = api.route(
            "/api/characters/guide/worker",
            post(worker).layer(Extension(key)),
        );
    }
    api.with_state(guide)
}

pub(super) async fn payload(req: Request, limit: usize) -> Result<Value, StatusCode> {
    let mime = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next());
    if !mime.is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json")) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let bytes = to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    value
        .is_object()
        .then_some(value)
        .ok_or(StatusCode::BAD_REQUEST)
}

fn session(headers: &HeaderMap) -> Result<String, StatusCode> {
    let mut found = None;
    for header in headers.get_all(header::COOKIE) {
        let cookies = header.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        for cookie in cookies.split(';') {
            if let Some(token) = cookie.trim().strip_prefix(COOKIE) {
                if found.is_some() || !is_token(token) {
                    return Err(StatusCode::FORBIDDEN);
                }
                found = Some(token.to_owned());
            }
        }
    }
    Ok(found.unwrap_or_else(|| {
        format!(
            "{:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        )
    }))
}

async fn browser(State(guide): State<Arc<Bridge>>, req: Request) -> Result<Response, StatusCode> {
    if !req
        .headers()
        .get_all(header::ORIGIN)
        .iter()
        .map(|v| v.as_bytes())
        .eq([SPACE.as_bytes()])
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let token = session(req.headers())?;
    let owner = format!("{:x}", Sha256::digest(token.as_bytes()));
    let path = req.uri().path().to_owned();
    let body = payload(req, 1024).await?;
    let len = body.as_object().unwrap().len();
    // The browser never supplies the owner or a target URL.
    let upstream = match path.as_str() {
        "/api/characters/guide/ticket"
            if len == 1
                && body["visit"].as_str().is_some_and(|v| {
                    v.len() == 36
                        && v.bytes().enumerate().all(|(i, b)| match i {
                            8 | 13 | 18 | 23 => b == b'-',
                            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
                        })
                }) =>
        {
            "/guide/ticket"
        }
        "/api/characters/guide/history"
            if len == 0
                || (len == 1
                    && body["before"]
                        .as_u64()
                        .is_some_and(|n| (1..=9_007_199_254_740_991).contains(&n))) =>
        {
            "/guide/history"
        }
        "/api/characters/guide/forget" if len == 0 => "/guide/forget",
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let mut response = guide.relay(upstream, &owner, body).await?;
    let cookie =
        format!("{COOKIE}{token}; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000");
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cookie.parse().unwrap());
    Ok(response)
}

async fn worker(
    State(guide): State<Arc<Bridge>>,
    Extension(key): Extension<String>,
    devices: Option<Extension<super::compute_devices::Devices>>,
    req: Request,
) -> Result<Response, StatusCode> {
    let headers = req.headers();
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let supplied = auth
        .next()
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        .unwrap_or_default();
    if headers.contains_key(header::ORIGIN)
        || headers.contains_key(header::COOKIE)
        || auth.next().is_some()
        || !bool::from(key.as_bytes().ct_eq(supplied))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(Extension(devices)) = &devices {
        devices.require_legacy().await?;
    }
    let body = payload(req, 16 * 1024).await?;
    if body["action"] == "gpuLoad" {
        // This is a separate, optional heartbeat. Never consume a long-poll
        // slot or pass samples to the chat service.
        let percent = body["gpuPercent"]
            .as_u64()
            .filter(|&p| p <= 100 && body.as_object().is_some_and(|obj| obj.len() == 2))
            .ok_or(StatusCode::BAD_REQUEST)?;
        if !guide.telemetry.lock().is_ok_and(|mut q| q.try_take()) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        compute::record(Event::Gpu(percent as u8));
        return Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"ok":true})),
        )
            .into_response());
    }
    let result = guide.relay("/guide/worker", "worker", body).await?;
    // A long poll may span the instant when the reviewed device takes over.
    if let Some(Extension(devices)) = devices {
        devices.require_legacy().await?;
    }
    Ok(result)
}

pub(super) async fn reply(
    state: &ClientsState,
    io: &SocketIo,
    socket: &SocketRef,
    request: Value,
    chat: &ChatBroadcast,
) {
    // Socket.IO already runs this handler in its own task. Release the
    // presence lock for the entire HTTP round trip, then target current members.
    let started = Instant::now();
    let answer = match &state.guide {
        Some(bridge) => bridge.ask(&request, chat).await,
        None => None,
    };
    let _read = state.presence_transition.read().await;
    if let Some(answer) = answer {
        let mut reply = json!({
            "roomId": "1", "id": "ekza:kitten", "nickname": "Orbit Kitten",
            "messageId": format!("{:032x}", rand::random::<u128>()),
            "message": answer.message, "replyTo": chat.message_id
        });
        if let Some(action) = answer.action {
            reply["action"] = Value::String(action);
        }
        if io
            .within(space_room_name(HALL))
            .emit("chat message", &reply)
            .await
            .is_ok()
        {
            compute::record(Event::Guide {
                kepos: answer.engine.as_deref() == Some("kepos"),
                elapsed: started.elapsed(),
            });
            return;
        }
    }
    if Bridge::prompt(&request).is_some() {
        compute::record(Event::GuideUnavailable);
    }
    if matches!(state.get_with_room(&chat.id).await, Some((_, Some(HALL)))) {
        let _ = socket.emit(
            "guide unavailable",
            &json!({"roomId": "1", "replyTo": chat.message_id}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::Redirect;
    use tokio::net::TcpListener;

    use axum::{
        body::Body,
        http::{request::Builder, Uri},
    };
    use tower::ServiceExt;

    fn api_request(action: &str) -> Builder {
        Request::post(format!("/api/characters/guide/{action}"))
            .header(header::CONTENT_TYPE, "application/json")
    }

    async fn send(api: &Router, req: Builder, data: Value, status: u16) -> Response {
        let response = api
            .clone()
            .oneshot(req.body(Body::from(data.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        response
    }

    async fn fixture() -> (Arc<Bridge>, Router, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guide = Arc::new(
            Bridge::new(listener.local_addr().unwrap().port(), "internal".into()).unwrap(),
        );
        let stub = Router::new().route(
            "/guide/{path}",
            post(
                |uri: Uri, headers: HeaderMap, Json(data): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer internal");
                    assert!(
                        !headers.contains_key(header::COOKIE)
                            && !headers.contains_key(header::ORIGIN)
                    );
                    if let Some(code) = data["body"]["error"].as_u64() {
                        return (StatusCode::from_u16(code as u16).unwrap(), "private error")
                            .into_response();
                    }
                    if data["body"]["huge"] == true {
                        return Json(json!({"result":"x".repeat(32*1024)})).into_response();
                    }
                    Json(json!({"path":uri.path(), "data": data})).into_response()
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        let api = Router::new()
            .layer(CorsLayer::permissive())
            .merge(build_routes(guide.clone(), Some("a".repeat(64)), false));
        (guide, api, server)
    }

    async fn content(response: Response) -> Value {
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn proxy_cors_keeps_origin_validation_without_duplicate_headers() {
        let (guide, _, server) = fixture().await;
        let api = build_routes(guide, None, true);
        let req = |origin: &'static str| api_request("history").header(header::ORIGIN, origin);
        let response = send(&api, req(SPACE), json!({}), 200).await;
        assert!(!response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        assert!(!response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
        assert!(response.headers().contains_key(header::SET_COOKIE));
        send(&api, req("https://example.net"), json!({}), 403).await;
        server.abort();
    }

    #[tokio::test]
    async fn browser_uses_fixed_origin_and_a_private_persistent_cookie() {
        let (_guide, api, server) = fixture().await;
        let req = |action| api_request(action).header(header::ORIGIN, SPACE);
        let preflight = req("ticket")
            .method(Method::OPTIONS)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST");
        let options = send(&api, preflight, json!({}), 200).await;
        assert_eq!(
            options.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            SPACE
        );
        assert_eq!(
            options.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
            "true"
        );
        let visit = json!({"visit":"01234567-89ab-cdef-0123-456789abcdef"});
        let first = send(&api, req("ticket"), visit.clone(), 200).await;
        assert_eq!(first.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], SPACE);
        assert_eq!(
            first.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
            "true"
        );
        let cookie = first.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        let (cookie, flags) = cookie.split_once("; ").unwrap();
        assert_eq!(
            flags,
            "Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000"
        );
        let token = cookie.strip_prefix(COOKIE).unwrap();
        assert!(is_token(token));
        let owner = format!("{:x}", Sha256::digest(token.as_bytes()));
        assert_eq!(
            content(first).await,
            json!({"path":"/guide/ticket", "data":{"owner":owner,"body":visit}})
        );
        for (action, body) in [("history", json!({"before":12})), ("forget", json!({}))] {
            let r = send(
                &api,
                req(action).header(header::COOKIE, cookie),
                body.clone(),
                200,
            )
            .await;
            assert_eq!(
                content(r).await,
                json!({"path": format!("/guide/{action}"), "data":{"owner":owner,"body":body}})
            );
        }
        let other = send(&api, req("history"), json!({}), 200).await;
        assert_ne!(content(other).await["data"]["owner"], owner);
        server.abort();
    }

    #[tokio::test]
    async fn browser_rejects_foreign_origins_identity_injection_and_malformed_requests() {
        let (guide, api, server) = fixture().await;
        let req = |action| api_request(action).header(header::ORIGIN, SPACE);
        send(
            &routes(
                None,
                super::super::ekza::Registry::new(String::new()),
                std::path::Path::new("."),
            )
            .unwrap(),
            req("ticket"),
            json!({}),
            404,
        )
        .await;
        send(&api, api_request("history"), json!({}), 403).await;
        let foreign = send(
            &api,
            api_request("history").header(header::ORIGIN, "https://ekza.io"),
            json!({}),
            403,
        )
        .await;
        assert!(!foreign
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        send(
            &api,
            req("history").header(header::ORIGIN, SPACE),
            json!({}),
            403,
        )
        .await;
        send(
            &api,
            req("history").header(header::COOKIE, format!("{COOKIE}bad")),
            json!({}),
            403,
        )
        .await;
        send(&api, req("ticket"), json!({"visit":"123"}), 400).await;
        send(&api, req("forget"), json!({"owner":"someone"}), 400).await;
        send(
            &api,
            req("history"),
            json!({"before":9007199254740992_u64}),
            400,
        )
        .await;
        send(&api, req("history"), json!({"before":0}), 400).await;
        send(&api, req("history"), json!({"x":"x".repeat(1024)}), 413).await;
        let no_json = Request::post("/api/characters/guide/history").header(header::ORIGIN, SPACE);
        send(&api, no_json, json!({}), 415).await;
        let _busy = guide.browser.try_acquire_many(16).unwrap();
        send(&api, req("history"), json!({}), 429).await;
        server.abort();
    }

    #[tokio::test]
    async fn worker_uses_a_separate_bearer_and_bounded_slots_without_cors_or_cookies() {
        let (guide, api, server) = fixture().await;
        let req = || {
            api_request("worker")
                .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
        };
        send(
            &build_routes(guide.clone(), None, false),
            req(),
            json!({}),
            404,
        )
        .await;
        send(
            &api,
            api_request("worker").header(header::AUTHORIZATION, "Bearer internal"),
            json!({}),
            403,
        )
        .await;
        let browser = send(&api, req().header(header::ORIGIN, SPACE), json!({}), 403).await;
        assert!(!browser
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        send(&api, req().header(header::COOKIE, "x=y"), json!({}), 403).await;
        send(&api, req(), json!({"x":"x".repeat(16384)}), 413).await;
        send(&api, req(), json!({"huge":true}), 502).await;
        for (upstream, expected) in [(400, 400), (403, 403), (429, 429), (500, 502)] {
            let r = send(&api, req(), json!({"error":upstream}), expected).await;
            assert!(to_bytes(r.into_body(), 100).await.unwrap().is_empty());
        }
        let r = send(&api, req(), json!({"action":"poll"}), 200).await;
        assert!(!r.headers().contains_key(header::SET_COOKIE));
        assert_eq!(
            content(r).await,
            json!({"path":"/guide/worker","data":{"owner":"worker","body":{"action":"poll"}}})
        );
        let _busy = guide.workers.try_acquire_many(4).unwrap();
        send(&api, req(), json!({}), 429).await;
        send(
            &api,
            api_request("history").header(header::ORIGIN, SPACE),
            json!({}),
            200,
        )
        .await;
        server.abort();
    }

    #[tokio::test]
    async fn telemetry_requires_the_worker_key_and_an_anonymous_integer_even_while_polling() {
        let (guide, api, server) = fixture().await;
        let req = || {
            api_request("worker")
                .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
        };
        let sample = |n: u32| json!({"action":"gpuLoad","gpuPercent":n});
        send(&api, api_request("worker"), sample(50), 403).await;
        send(&api, req().header(header::ORIGIN, SPACE), sample(50), 403).await;
        send(&api, req().header(header::COOKIE, "x=y"), sample(50), 403).await;
        let _polls = guide.workers.try_acquire_many(4).unwrap();
        for bad in [
            sample(101),
            json!({"action":"gpuLoad"}),
            json!({"action":"gpuLoad","gpuPercent":0.5}),
            json!({"action":"gpuLoad","gpuPercent":"1"}),
            json!({"action":"gpuLoad","gpuPercent":42,"id":"extra"}),
        ] {
            send(&api, req(), bad, 400).await;
        }
        for p in [0, 100] {
            let r = send(&api, req(), sample(p), 200).await;
            assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(content(r).await, json!({"ok":true}));
        }
        send(&api, req(), sample(50), 429).await;
        server.abort();
    }

    #[test]
    fn file_keys_accept_line_endings_and_reject_oversized_input() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, format!("{}\r\n", "b".repeat(64))).unwrap();
        assert_eq!(read_key(path.into()), Some("b".repeat(64)));
        std::fs::write(path, "b".repeat(300)).unwrap();
        assert_eq!(read_key(path.into()), None);
    }

    fn chat() -> ChatBroadcast {
        ChatBroadcast {
            id: "private-socket".into(),
            room_id: "1".into(),
            message_id: "source".into(),
            nickname: "visitor".into(),
            wallet: Some("private-wallet".into()),
            message: "Котик, привет!".into(),
        }
    }

    fn request() -> Value {
        json!({"ticket": "abcd".repeat(16), "lang":"ru", "url":"https://ignored.invalid"})
    }

    #[tokio::test]
    async fn local_guide_receives_only_the_accepted_text_and_private_ticket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge = Bridge::new(listener.local_addr().unwrap().port(), "test".into()).unwrap();
        let app = Router::new().route("/reply", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer test");
            assert_eq!(body, json!({
                "ticket": "abcd".repeat(16), "lang":"ru", "messageId":"source", "message":"Котик, привет!"
            }));
            Json(json!({"message":" Привет! ", "action":"map", "engine":"kepos"}))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let answer = bridge.ask(&request(), &chat()).await.unwrap();
        assert_eq!(answer.message, "Привет!");
        assert_eq!(answer.action.as_deref(), Some("map"));
        assert_eq!(answer.engine.as_deref(), Some("kepos"));
        server.abort();
    }

    #[tokio::test]
    async fn no_redirects_or_oversized_replies_and_no_waiting_for_a_free_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut bridge = Bridge::new(listener.local_addr().unwrap().port(), "test".into()).unwrap();
        let app = Router::new()
            .route("/reply", post(|| async { Redirect::temporary("/valid") }))
            .route("/valid", post(|| async { Json(json!({"message":"ok"})) }))
            .route(
                "/oversize",
                post(|| async { Json(json!({"message":"ok", "extra":"x".repeat(4096)})) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(bridge.ask(&request(), &chat()).await.is_none());
        bridge.url.set_path("/oversize");
        assert!(bridge.ask(&request(), &chat()).await.is_none());
        bridge.url.set_path("/valid");
        for bad in [
            json!({"ticket":"abcd", "lang":"ru"}),
            json!({"ticket":"A".repeat(64), "lang":"ru"}),
            json!({"ticket":"a".repeat(64), "lang":"invalid"}),
        ] {
            assert!(bridge.ask(&bad, &chat()).await.is_none());
        }
        let busy = bridge.slots.try_acquire_many(8).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(1), bridge.ask(&request(), &chat()))
            .await
            .unwrap();
        assert!(answer.is_none());
        drop(busy);
        let answer = bridge.ask(&request(), &chat()).await.unwrap();
        assert_eq!(answer.message, "ok");
        assert!(answer.action.is_none());
        server.abort();
    }
}
