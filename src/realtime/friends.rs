//! Reciprocal friendships. Registry authenticates both the account and its
//! stable public tag. A handle is a label, never a relationship key.
use super::{ekza, homes, ClientRecord, ClientsState};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::{
    extract::{AckSender, SocketRef, State, TryData},
    SocketIo,
};
use std::collections::HashSet;

mod store;
pub(super) use store::{may_visit, schema};
#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Op {
    List,
    Request,
    Accept,
    Decline,
    Cancel,
    Remove,
    Visit,
    Settings,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    op: Op,
    account_id: String,
    tag: Option<String>,
    online: Option<bool>,
    visits: Option<bool>,
}

fn valid_tag(tag: &str) -> bool {
    tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_digit())
}

impl Request {
    fn validate(&self) -> Result<()> {
        let flags = (self.online, self.visits);
        match (self.op, self.tag.as_deref(), flags) {
            (Op::List, None, (None, None)) | (Op::Settings, None, (Some(_), Some(_))) => Ok(()),
            (Op::List | Op::Settings, _, _) => Err("invalid_request"),
            (_, Some(tag), (None, None)) if valid_tag(tag) => Ok(()),
            _ => Err("invalid_request"),
        }
    }
}

struct Player {
    owner: Option<String>,
    tag: String,
    handle: String,
    name: String,
}

impl Player {
    fn read(value: &Value, owner: Option<&str>) -> Option<Self> {
        let tag = value["tag"].as_str().filter(|t| valid_tag(t))?;
        let handle = value["handle"]
            .as_str()
            .filter(|h| !h.is_empty() && h.len() <= 32)?;
        let name = value["displayName"]
            .as_str()
            .filter(|n| !n.is_empty() && n.chars().count() <= 32)?;
        Some(Self {
            tag: tag.to_owned(),
            handle: handle.to_owned(),
            name: name.to_owned(),
            owner: owner.map(str::to_owned),
        })
    }
}

fn account(client: &ClientRecord) -> Option<&Value> {
    client.ekza.token.as_ref()?;
    Some(&client.ekza.session.as_ref()?["account"])
}

fn registry_error(error: ekza::Failure) -> &'static str {
    match error.0 {
        401 | 403 => "login_required",
        429 => "rate_limited",
        _ => "unavailable",
    }
}

async fn listed_target(
    state: &ClientsState,
    owner: &str,
    token: &str,
    tag: &str,
) -> Result<Option<Player>> {
    let reply = state
        .registry
        .request(
            "/v1/account/space/players",
            Some(json!({"accountId":owner, "query":format!("#{tag}")})),
            Some(token),
        )
        .await
        .map_err(registry_error)?;
    let items = reply["items"].as_array().ok_or("unavailable")?;
    // The public directory has no account IDs. Only the authenticated holder
    // of this exact tag can bind the pending request to an account later.
    Ok(items
        .iter()
        .find(|item| item["tag"] == tag)
        .and_then(|item| Player::read(item, None)))
}

async fn execute(
    state: &ClientsState,
    socket: String,
    request: Option<Request>,
) -> Result<store::Outcome> {
    let (token, cached) = {
        let mut clients = state.inner.write().await;
        let client = clients.get_mut(&socket).ok_or("login_required")?;
        if !client.friend_limits.try_take() {
            return Err("rate_limited");
        }
        let token = client.ekza.token.clone().ok_or("login_required")?;
        let cached = account(client).ok_or("login_required")?.clone();
        (token, cached)
    };
    let request = request.ok_or("invalid_request")?;
    request.validate()?;
    if cached["id"] != request.account_id {
        return Err("login_required");
    }
    let fresh;
    let profile = if request.op == Op::List {
        &cached
    } else {
        fresh = state
            .registry
            .session(&token)
            .await
            .map_err(registry_error)?;
        let profile = &fresh["account"];
        if profile["id"] != request.account_id || profile["tag"] != cached["tag"] {
            return Err("login_required");
        }
        profile
    };
    let me = Player::read(profile, Some(&request.account_id)).ok_or("unavailable")?;
    let tag = request.tag.as_deref().unwrap_or_default();
    if tag == me.tag {
        return Err("self");
    }
    let listed = if request.op == Op::Request {
        listed_target(state, &request.account_id, &token, tag).await?
    } else {
        None
    };
    let roster = state.inner.clone();
    let db = state.homes.as_ref().ok_or("storage")?;
    db.run(move |db| {
        // Registry I/O may have raced a logout or a room change. A player
        // outside the directory is reachable only from their live room card.
        let clients = roster.blocking_read();
        let viewer = clients.get(&socket).ok_or("login_required")?;
        if viewer.ekza.token.as_ref() != Some(&token)
            || account(viewer).is_none_or(|a| a["id"] != request.account_id || a["tag"] != me.tag)
        {
            return Err("login_required");
        }
        let target = if request.op == Op::Request && listed.is_none() {
            let room = viewer.room_id.ok_or("not_found")?;
            let peer = clients
                .values()
                .filter(|c| c.room_id == Some(room))
                .filter_map(account)
                .find(|a| a["tag"].as_str() == request.tag.as_deref())
                .and_then(|a| Player::read(a, Some(a["id"].as_str()?)))
                .ok_or("not_found")?;
            Some(peer)
        } else {
            listed
        };
        let online: HashSet<_> = clients
            .values()
            .filter_map(account)
            .filter_map(|a| a["id"].as_str().map(str::to_owned))
            .collect();
        drop(clients);
        store::apply(db, &me, &request, target.as_ref(), &online)
    })
    .await
}

pub(super) async fn handle(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(request): TryData<Request>,
) {
    match execute(&state, s.id.to_string(), request.ok()).await {
        Ok(result) => {
            if result.revoke {
                homes::refresh_visits(&state, &io).await;
            }
            let _ = ack.send(&result.response);
            if result.notify.is_empty() {
                return;
            }
            let clients = state.inner.read().await;
            for peer in io.sockets() {
                if peer.id == s.id {
                    continue;
                }
                if clients
                    .get(&peer.id.to_string())
                    .and_then(account)
                    .and_then(|a| a["tag"].as_str())
                    .is_some_and(|tag| result.notify.contains(tag))
                {
                    // Invalidate only. Each recipient must authenticate its own read.
                    let _ = peer.emit("friends changed", &true);
                }
            }
        }
        Err(code) => {
            let _ = ack.send(&json!({"error":code}));
        }
    }
}
