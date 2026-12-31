//! Optional local guide for the full server's Portal Hall. Only accepted,
//! explicitly addressed chat crosses this boundary. Never relay the roster.
use super::{space_room_name, ChatBroadcast, ClientsState, PresenceRoom, MAX_CHAT_LEN};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::{extract::SocketRef, SocketIo};
use std::time::Duration;
use tokio::sync::Semaphore;

const HALL: PresenceRoom = PresenceRoom::Space(1);

pub(super) struct Bridge {
    url: String,
    key: String,
    client: reqwest::Client,
    slots: Semaphore,
}

#[derive(Deserialize)]
struct Answer {
    message: String,
    action: Option<String>,
}

impl Bridge {
    pub(super) fn from_env() -> Option<Self> {
        let port = std::env::var("EKZA_HALL_GUIDE_PORT").ok()?.parse().ok()?;
        let key = std::env::var("EKZA_HALL_GUIDE_KEY").ok()?;
        Self::new(port, key)
    }

    fn new(port: u16, key: String) -> Option<Self> {
        if port == 0 || key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(22))
            .build()
            .ok()?;
        Some(Self {
            url: format!("http://127.0.0.1:{port}/reply"),
            key,
            client,
            slots: Semaphore::new(8),
        })
    }

    async fn ask(&self, request: Value, chat: &ChatBroadcast) -> Option<Answer> {
        let ticket = request.get("ticket")?.as_str()?;
        let lang = request.get("lang")?.as_str()?;
        if ticket.len() != 64
            || !ticket
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !matches!(lang, "en" | "ru" | "zh")
        {
            return None;
        }
        // Never enqueue a backlog of player messages during slow inference.
        let _slot = self.slots.try_acquire().ok()?;
        let mut res = self.client.post(&self.url)
            .bearer_auth(&self.key)
            .json(&json!({
                "ticket": ticket, "lang": lang, "messageId": chat.message_id, "message": chat.message
            }))
            .send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.ok()? {
            if bytes.len() + chunk.len() > 4096 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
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
    let answer = match &state.guide {
        Some(bridge) => bridge.ask(request, chat).await,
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
            return;
        }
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
    use axum::{http::HeaderMap, response::Redirect, routing::post, Json, Router};
    use tokio::net::TcpListener;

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
            Json(json!({"message":" Привет! ", "action":"map"}))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let answer = bridge.ask(request(), &chat()).await.unwrap();
        assert_eq!(answer.message, "Привет!");
        assert_eq!(answer.action.as_deref(), Some("map"));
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
        assert!(bridge.ask(request(), &chat()).await.is_none());
        bridge.url = bridge.url.replace("/reply", "/oversize");
        assert!(bridge.ask(request(), &chat()).await.is_none());
        bridge.url = bridge.url.replace("/oversize", "/valid");
        for bad in [
            json!({"ticket":"abcd", "lang":"ru"}),
            json!({"ticket":"A".repeat(64), "lang":"ru"}),
            json!({"ticket":"a".repeat(64), "lang":"invalid"}),
        ] {
            assert!(bridge.ask(bad, &chat()).await.is_none());
        }
        let busy = bridge.slots.try_acquire_many(8).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(1), bridge.ask(request(), &chat()))
            .await
            .unwrap();
        assert!(answer.is_none());
        drop(busy);
        let answer = bridge.ask(request(), &chat()).await.unwrap();
        assert_eq!(answer.message, "ok");
        assert!(answer.action.is_none());
        server.abort();
    }
}
