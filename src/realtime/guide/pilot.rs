//! Private Room <-> Guide delivery. The browser never supplies a recipient or turn ID.
use super::*;
use socketioxide::extract::{State as SocketState, TryData};
use std::collections::HashMap;
use tokio::{sync::Mutex, time::Instant};

#[derive(Default)]
pub(super) struct Pending(Mutex<HashMap<String, Turn>>);
struct Turn {
    question: String,
    socket: String,
    expires: Instant,
    published: Option<[u8; 32]>,
    ack: bool,
}

impl Pending {
    async fn submit(&self, bridge: &Bridge, request: &Value, chat: &ChatBroadcast) -> Option<()> {
        let ticket = request.get("ticket")?.as_str()?;
        let lang = request.get("lang")?.as_str()?;
        if !is_token(ticket) || !matches!(lang, "en" | "ru" | "zh") {
            return None;
        }
        let _slot = bridge.slots.try_acquire().ok()?;
        let reply_id = format!("{:032x}", rand::random::<u128>());
        {
            let mut turns = self.0.lock().await;
            let now = Instant::now();
            turns.retain(|_, t| t.expires > now);
            if turns.len() >= 256 {
                return None;
            }
            turns.insert(
                reply_id.clone(),
                Turn {
                    question: chat.message_id.clone(),
                    socket: chat.id.clone(),
                    expires: now + Duration::from_secs(25),
                    published: None,
                    ack: false,
                },
            );
        }
        let mut url = bridge.url.clone();
        url.set_path("/v1/guide/turns");
        let body = json!({"ticket":ticket,"lang":lang,"turn_id":chat.message_id,"reply_id":reply_id,"message":chat.message});
        for _ in 0..2 {
            match bridge
                .client
                .post(url.clone())
                .bearer_auth(&bridge.key)
                .timeout(Duration::from_millis(1200))
                .json(&body)
                .send()
                .await
            {
                Ok(response) if response.status() == StatusCode::ACCEPTED => return Some(()),
                Ok(response) if response.status().is_client_error() => break,
                _ => {}
            }
        }
        self.0.lock().await.remove(&reply_id);
        None
    }
}

pub(super) async fn submit(bridge: &Bridge, request: &Value, chat: &ChatBroadcast) -> bool {
    if let Some(pending) = &bridge.pilot {
        return pending.submit(bridge, request, chat).await.is_some();
    }
    false
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    turn_id: String,
    reply_id: String,
    message: String,
    action: Option<String>,
}

async fn deliver(
    State((bridge, io)): State<(Arc<Bridge>, SocketIo)>,
    headers: HeaderMap,
    Json(data): Json<Delivery>,
) -> StatusCode {
    let valid = headers.get(header::AUTHORIZATION).is_some_and(|h| {
        bool::from(
            h.as_bytes()
                .ct_eq(format!("Bearer {}", bridge.key).as_bytes()),
        )
    });
    if !valid || headers.contains_key(header::COOKIE) || headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN;
    }
    if data.message.trim().is_empty()
        || data.message.chars().count() > MAX_CHAT_LEN
        || data.action.as_ref().is_some_and(|a| {
            !(1..=64).contains(&a.len()) || !a.bytes().all(|c| c.is_ascii_graphic())
        })
    {
        return StatusCode::BAD_REQUEST;
    }
    let mut turns = bridge.pilot.as_ref().unwrap().0.lock().await;
    let Some(t) = turns.get_mut(&data.reply_id) else {
        return StatusCode::GONE;
    };
    if t.expires <= Instant::now() || t.question != data.turn_id {
        return StatusCode::GONE;
    }
    let mut payload = json!({"roomId":"1","id":"ekza:kitten","nickname":"Orbit Kitten",
        "messageId":data.reply_id,"message":data.message,"replyTo":data.turn_id,"guideReceipt":true});
    if let Some(action) = data.action {
        payload["action"] = Value::String(action)
    }
    let digest: [u8; 32] = Sha256::digest(payload.to_string()).into();
    if let Some(prior) = t.published {
        return if prior == digest {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CONFLICT
        };
    }
    if io
        .within(space_room_name(HALL))
        .emit("chat message", &payload)
        .await
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    t.published = Some(digest);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::realtime) struct Ack {
    reply_id: String,
}

pub(in crate::realtime) async fn received(
    s: SocketRef,
    SocketState(state): SocketState<ClientsState>,
    TryData(body): TryData<Ack>,
) {
    let Ok(data) = body else { return };
    let Some(bridge) = state.guide.as_ref() else {
        return;
    };
    let Some(pending) = &bridge.pilot else { return };
    let reply = data.reply_id;
    if reply.len() != 32 {
        return;
    }
    let question = {
        let mut turns = pending.0.lock().await;
        let Some(t) = turns.get_mut(&reply) else {
            return;
        };
        if t.socket != s.id.to_string()
            || t.published.is_none()
            || t.ack
            || Instant::now() >= t.expires
        {
            return;
        }
        t.ack = true;
        t.question.clone()
    };
    let mut url = bridge.url.clone();
    url.set_path("/v1/guide/acks");
    for _ in 0..2 {
        let result = bridge
            .client
            .post(url.clone())
            .bearer_auth(&bridge.key)
            .timeout(Duration::from_secs(1))
            .json(&json!({"turn_id":question,"reply_id":reply}))
            .send()
            .await;
        if result.is_ok_and(|r| r.status() == StatusCode::NO_CONTENT) {
            return;
        }
    }
    if let Some(t) = pending.0.lock().await.get_mut(&reply) {
        t.ack = false
    }
}

pub(in crate::realtime) async fn listen(
    bridge: Option<Arc<Bridge>>,
    io: SocketIo,
    host: &str,
) -> std::io::Result<()> {
    if std::env::var("EKZA_GUIDE_COMPUTE").as_deref() != Ok("1") {
        return Ok(());
    }
    let invalid = || {
        std::io::Error::other(
            "Compute pilot requires loopback Room, Guide and a private callback port",
        )
    };
    let bridge = bridge
        .filter(|b| b.pilot.is_some() && host == "127.0.0.1")
        .ok_or_else(invalid)?;
    let port = std::env::var("EKZA_GUIDE_CALLBACK_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .ok_or_else(invalid)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let app = Router::new()
        .route("/internal/guide/replies", post(deliver))
        .layer(axum::extract::DefaultBodyLimit::max(4096))
        .with_state((bridge, io));
    tokio::spawn(async move {
        if axum::serve(listener, app).await.is_err() {
            tracing::error!("Guide callback stopped")
        }
    });
    Ok(())
}
