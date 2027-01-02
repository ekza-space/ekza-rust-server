//! Reciprocal friendships. Registry authenticates both the account and its
//! stable public tag. A handle is a label, never a relationship key.
use super::{ekza, homes, ClientRecord, ClientsState};
use crate::pulse::activity::Event;
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::{
    extract::{AckSender, SocketRef, State, TryData},
    SocketIo,
};
use std::collections::HashSet;

mod games;
pub(super) use games::Games;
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
    Play,
    JoinGame,
    DeclineGame,
    CancelGame,
    LeaveGame,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    op: Op,
    account_id: String,
    tag: Option<String>,
    online: Option<bool>,
    visits: Option<bool>,
    game: Option<games::Game>,
    arena: Option<String>,
    invitation: Option<String>,
}

fn valid_tag(tag: &str) -> bool {
    tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_digit())
}

impl Request {
    fn validate(&self) -> Result<()> {
        let flags = (self.online, self.visits);
        let tag = self.tag.as_deref();
        let valid = match self.op {
            Op::Settings => tag.is_none() && self.online.is_some() && self.visits.is_some(),
            Op::List | Op::LeaveGame | Op::JoinGame | Op::DeclineGame | Op::CancelGame => {
                tag.is_none() && flags == (None, None)
            }
            _ => tag.is_some_and(valid_tag) && flags == (None, None),
        };
        let payload = match (
            self.op,
            self.game,
            self.arena.as_deref(),
            self.invitation.as_deref(),
        ) {
            (Op::Play, Some(game), code, None) => game.valid(code),
            (Op::JoinGame | Op::DeclineGame | Op::CancelGame, None, None, Some(id)) => {
                games::valid_id(id)
            }
            (Op::Play | Op::JoinGame | Op::DeclineGame | Op::CancelGame, _, _, _) => false,
            (_, None, None, None) => true,
            _ => false,
        };
        (valid && payload).then_some(()).ok_or("invalid_request")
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
    if request.op == Op::JoinGame {
        games::verify_host(
            state,
            &me.tag,
            request.invitation.as_deref().ok_or("invalid_request")?,
        )
        .await?;
    }
    let invitations = state.invitations.clone();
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
        let mut outcome = store::apply(db, &me, &request, target.as_ref(), &online)?;
        if request.op != Op::Visit {
            // The home store serializes this operation with friendship changes.
            // Recheck the live sockets after the transaction, before disclosing a code.
            let clients = roster.blocking_read();
            // Committed removals and privacy changes must still evict visitors
            // and revoke invitations if this session ended during the write.
            if matches!(
                request.op,
                Op::Play | Op::JoinGame | Op::DeclineGame | Op::CancelGame | Op::LeaveGame
            ) && clients.get(&socket).and_then(|c| c.ekza.token.as_ref()) != Some(&token)
            {
                return Err("login_required");
            }
            invitations.lock().map_err(|_| "unavailable")?.apply(
                &socket,
                &me.tag,
                &request,
                &mut outcome,
                &clients,
                std::time::Instant::now(),
            )?;
        }
        match request.op {
            Op::Play => Event::Invited.record(),
            Op::JoinGame => Event::Accepted.record(),
            _ => {}
        }
        Ok(outcome)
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
            if let Some((socket, sender, invitation)) = result.declined {
                let clients = state.inner.read().await;
                if clients
                    .get(&socket)
                    .and_then(account)
                    .is_some_and(|a| a["tag"] == sender)
                {
                    if let Some(peer) = socket.parse().ok().and_then(|id| io.get_socket(id)) {
                        let _ = peer.emit("game declined", &invitation);
                    }
                }
            }
            invalidate(&state, &io, &s.id.to_string(), result.notify).await;
        }
        Err(code) => {
            let _ = ack.send(&json!({"error":code}));
        }
    }
}

pub(super) async fn end_games(state: &ClientsState, io: &SocketIo, socket: &str) {
    let mut notify = HashSet::new();
    if let Ok(mut invitations) = state.invitations.lock() {
        invitations.leave(socket, &mut notify);
    }
    invalidate(state, io, socket, notify).await;
}

async fn invalidate(state: &ClientsState, io: &SocketIo, except: &str, notify: HashSet<String>) {
    if notify.is_empty() {
        return;
    }
    let clients = state.inner.read().await;
    for peer in io.sockets() {
        let id = peer.id.to_string();
        if id != except
            && clients
                .get(&id)
                .and_then(account)
                .and_then(|a| a["tag"].as_str())
                .is_some_and(|tag| notify.contains(tag))
        {
            // Invalidate only. Each recipient must authenticate its own read.
            let _ = peer.emit("friends changed", &true);
        }
    }
}
