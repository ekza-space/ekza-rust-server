//! One permanent home per Registry account. The invite is a bearer capability
//! for visits only. Neither an account ID nor an edit key travels in a packet.
use super::{
    emit_room_error, friends, leave_space_channels, now_millis,
    planets::{valid_art, valid_layout, Placement, Stroke},
    props, space_room_name, ClientRecord, ClientsState, PresenceRoom, RoomErrorCode, Sid, SocketIo,
};
use crate::pulse::activity::Event;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::extract::{AckSender, SocketRef, State, TryData};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, &'static str>;

pub(super) fn parse_invite(raw: &str) -> Option<u128> {
    if raw.len() != 32 || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u128::from_str_radix(raw, 16).ok().filter(|id| *id != 0)
}

fn new_invite() -> String {
    loop {
        let id = rand::random::<u128>();
        if id != 0 {
            return format!("{id:032x}");
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Mine {},
    Open {
        invite: String,
    },
    Furnish {
        invite: String,
        revision: u64,
        layout: Vec<Placement>,
    },
    Paint {
        invite: String,
        revision: u64,
        strokes: Vec<Stroke>,
    },
}

impl Request {
    fn target(&self) -> Result<Option<u128>> {
        let invite = match self {
            Self::Mine {} => return Ok(None),
            Self::Open { invite } | Self::Furnish { invite, .. } | Self::Paint { invite, .. } => {
                invite
            }
        };
        parse_invite(invite).map(Some).ok_or("invalid_home")
    }
}

#[derive(Clone)]
pub(super) struct Homes {
    db: Arc<Mutex<Connection>>,
    // Order friend admission against eviction without blocking movement or
    // unrelated room changes while waiting for the local permission store.
    pub(super) visits: Arc<tokio::sync::Mutex<()>>,
}

impl Homes {
    pub(super) fn open(root: &str) -> rusqlite::Result<Self> {
        let db = Connection::open(Path::new(root).join("homes.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS homes(
                owner TEXT PRIMARY KEY NOT NULL,
                invite TEXT NOT NULL UNIQUE,
                revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0 AND revision < 9007199254740992),
                layout TEXT NOT NULL DEFAULT '[]',
                strokes TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE IF NOT EXISTS home_channels(
                owner TEXT PRIMARY KEY NOT NULL REFERENCES homes(owner),
                channel TEXT NOT NULL UNIQUE
             );"
        )?;
        friends::schema(&db)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            visits: Default::default(),
        })
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = db.lock().map_err(|_| "storage")?;
            job(&mut connection)
        })
        .await
        .map_err(|_| "storage")?
    }

    pub(super) async fn guest_channel(&self, invite: u128) -> Result<Option<u128>> {
        self.run(move |db| {
            let owner: Option<String> = db
                .query_row(
                    "SELECT owner FROM homes WHERE invite=?1",
                    [format!("{invite:032x}")],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| "storage")?;
            let Some(owner) = owner else { return Ok(None) };
            let channel = channel_for(db, &owner).map_err(|_| "storage")?;
            Ok(channel.as_deref().and_then(parse_invite))
        })
        .await
    }
}

// Existing homes keep their guest links. Allocate the shared roster key
// lazily on the first guest or friend resolution, including pre-upgrade homes.
pub(super) fn channel_for(db: &Connection, owner: &str) -> rusqlite::Result<Option<String>> {
    db.execute(
        "INSERT INTO home_channels(owner,channel)
         SELECT owner,?2 FROM homes WHERE owner=?1
         ON CONFLICT(owner) DO NOTHING",
        params![owner, new_invite()],
    )?;
    db.query_row(
        "SELECT channel FROM home_channels WHERE owner=?1",
        [owner],
        |r| r.get(0),
    )
    .optional()
}

fn authorized_home(db: &Connection, actor: &str, channel: u128) -> Result<Option<String>> {
    let home: Option<(String, String)> = db
        .query_row(
            "SELECT h.owner,h.invite FROM homes h JOIN home_channels c ON c.owner=h.owner
         WHERE c.channel=?1",
            [format!("{channel:032x}")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| "storage")?;
    let Some((owner, invite)) = home else {
        return Ok(None);
    };
    Ok(friends::may_visit(db, actor, &owner)
        .map_err(|_| "storage")?
        .then_some(invite))
}

pub(super) async fn verify_visitor(
    state: &ClientsState,
    socket: &str,
    code: &str,
) -> std::result::Result<(u128, (String, String)), RoomErrorCode> {
    let channel = parse_invite(code).ok_or(RoomErrorCode::InvalidRoom)?;
    if state.guest_rooms.is_some() || state.homes.is_none() {
        return Err(RoomErrorCode::InvalidRoom);
    }
    let actor = state
        .inner
        .read()
        .await
        .get(socket)
        .and_then(identity)
        .map(|(id, token)| (id.to_owned(), token.to_owned()))
        .ok_or(RoomErrorCode::InvalidRoom)?;
    let session = state
        .registry
        .session(&actor.1)
        .await
        .map_err(|_| RoomErrorCode::InvalidRoom)?;
    if session["account"]["id"].as_str() != Some(actor.0.as_str()) {
        return Err(RoomErrorCode::InvalidRoom);
    }
    Ok((channel, actor))
}

// Caller serializes final admission with eviction after a relationship change.
pub(super) async fn admit_visitor(
    state: &ClientsState,
    socket: &str,
    channel: u128,
    actor: (String, String),
) -> std::result::Result<(), RoomErrorCode> {
    let homes = state.homes.as_ref().ok_or(RoomErrorCode::InvalidRoom)?;
    let visitor = actor.0.clone();
    let allowed = homes
        .run(move |db| Ok(authorized_home(db, &visitor, channel)?.is_some()))
        .await
        .map_err(|_| RoomErrorCode::StorageFailed)?;
    if !allowed
        || state.inner.read().await.get(socket).and_then(identity)
            != Some((actor.0.as_str(), actor.1.as_str()))
    {
        return Err(RoomErrorCode::InvalidRoom);
    }
    Ok(())
}

// Revoke live aliases on unfriend, disabled visits or lost account identity.
// Guest-link admission remains independent. If the permission store is
// temporarily unavailable a new successful claim is required.
pub(super) async fn refresh_visits(state: &ClientsState, io: &SocketIo) {
    let Some(homes) = &state.homes else { return };
    let _visits = homes.visits.lock().await;
    let active: Vec<_> = state
        .inner
        .read()
        .await
        .iter()
        .filter_map(|(id, client)| {
            let PresenceRoom::Home(channel) = client.room_id? else {
                return None;
            };
            if client.home_invite.is_some() {
                return None;
            }
            Some((
                id.clone(),
                channel,
                identity(client).map(|(account, _)| account.to_owned()),
            ))
        })
        .collect();
    if active.is_empty() {
        return;
    }
    let visits = active.clone();
    let allowed = homes
        .run(move |db| {
            let mut allowed = std::collections::HashSet::new();
            for (socket, channel, visitor) in visits {
                if let Some(actor) = visitor {
                    if authorized_home(db, &actor, channel)?.is_some() {
                        allowed.insert(socket);
                    }
                }
            }
            Ok(allowed)
        })
        .await
        .unwrap_or_default();
    if allowed.len() == active.len() {
        return;
    }
    let _transition = state.presence_transition.write().await;
    for (socket, channel, _) in active {
        // During the permission check this socket may have left or rejoined
        // the same roster via an independent guest link.
        if allowed.contains(&socket)
            || !state.inner.read().await.get(&socket).is_some_and(|c| {
                c.room_id == Some(PresenceRoom::Home(channel)) && c.home_invite.is_none()
            })
        {
            continue;
        }
        let Some(room) = state.take_current_room(&socket).await else {
            continue;
        };
        if let Some(s) = socket
            .parse::<Sid>()
            .ok()
            .and_then(|sid| io.get_socket(sid))
        {
            leave_space_channels(&s, room);
            emit_room_error(
                &s,
                format!("1/visit/{channel:032x}"),
                RoomErrorCode::InvalidRoom,
                None,
            );
        }
        let _ = io
            .within(space_room_name(room))
            .emit("delete", &socket)
            .await;
    }
}

pub(super) fn ensure_home(db: &Connection, owner: &str) -> Result<bool> {
    db.execute(
        "INSERT INTO homes(owner, invite) VALUES (?1, ?2) ON CONFLICT(owner) DO NOTHING",
        params![owner, new_invite()],
    )
    .map(|rows| rows == 1)
    .map_err(|_| "storage")
}

fn mine(db: &Connection, owner: &str) -> Result<Value> {
    if ensure_home(db, owner)? {
        Event::Created { by_friend: false }.record();
    }
    let invite: String = db
        .query_row("SELECT invite FROM homes WHERE owner=?1", [owner], |row| {
            row.get(0)
        })
        .map_err(|_| "storage")?;
    parse_invite(&invite).ok_or("storage")?;
    Ok(json!({"invite":invite}))
}

// One revision covers both furniture and the mural. A stale tab must reopen
// before writing, even if the other tab edited a different part of the home.
fn apply(
    db: &mut Connection,
    actor: Option<&str>,
    request: Request,
) -> Result<(Value, Option<u128>)> {
    let Some(target) = request.target()? else {
        return Ok((mine(db, actor.ok_or("login_required")?)?, None));
    };
    let invite = format!("{target:032x}");
    let editing = !matches!(request, Request::Open { .. });
    let mode = if editing {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db.transaction_with_behavior(mode).map_err(|_| "storage")?;
    let (owner, mut revision, layout_json, strokes_json): (String, u64, String, String) = tx
        .query_row(
            "SELECT owner, revision, layout, strokes FROM homes WHERE invite=?1",
            [&invite],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| "storage")?
        .ok_or("invalid_home")?;
    let mine = actor == Some(owner.as_str());
    if editing && !mine {
        return Err("not_owner");
    }
    let mut layout: Vec<Placement> = serde_json::from_str(&layout_json).map_err(|_| "storage")?;
    let mut strokes: Vec<Stroke> = serde_json::from_str(&strokes_json).map_err(|_| "storage")?;
    if !valid_layout(&layout) || !valid_art(&strokes) {
        return Err("storage");
    }
    match request {
        Request::Furnish {
            revision: base,
            layout: next,
            ..
        } => {
            if base != revision {
                return Err("conflict");
            }
            if !valid_layout(&next) {
                return Err("invalid_layout");
            }
            layout = next;
        }
        Request::Paint {
            revision: base,
            strokes: next,
            ..
        } => {
            if base != revision {
                return Err("conflict");
            }
            if !valid_art(&next) {
                return Err("invalid_art");
            }
            strokes = next;
        }
        Request::Open { .. } => (),
        Request::Mine {} => unreachable!(),
    }
    if editing {
        let rows = tx
            .execute(
                "UPDATE homes SET revision=revision+1, layout=?1, strokes=?2
             WHERE owner=?3 AND invite=?4 AND revision=?5",
                params![
                    serde_json::to_string(&layout).map_err(|_| "storage")?,
                    serde_json::to_string(&strokes).map_err(|_| "storage")?,
                    owner,
                    invite,
                    revision
                ],
            )
            .map_err(|_| "storage")?;
        if rows != 1 {
            return Err("conflict");
        }
        revision += 1;
    }
    tx.commit().map_err(|_| "storage")?;
    if editing {
        Event::Saved {
            first: revision == 1,
        }
        .record();
    }
    Ok((
        json!({
            "now":now_millis(),
            "room":{"id":1,"until":0,"mine":mine,"revision":revision},
            "layout":layout,"strokes":strokes
        }),
        editing.then_some(target),
    ))
}

fn identity(client: &ClientRecord) -> Option<(&str, &str)> {
    Some((
        client.ekza.session.as_ref()?["account"]["id"].as_str()?,
        client.ekza.token.as_deref()?,
    ))
}

async fn execute(
    state: &ClientsState,
    socket: &str,
    input: Option<Request>,
) -> Result<(Value, Option<u128>)> {
    let (actor, membership, guest_invite, claim) = {
        let mut clients = state.inner.write().await;
        let client = clients.get_mut(socket).ok_or("wrong_room")?;
        if !client.home_limits.try_take() {
            return Err("rate_limited");
        }
        (
            identity(client).map(|(id, token)| (id.to_owned(), token.to_owned())),
            client.room_id,
            client.home_invite,
            client.latest_claim_id,
        )
    };
    let request = input.ok_or("invalid_request")?;
    let target = request.target()?;
    let mut visit = None;
    if let Some(address) = target {
        let Some(PresenceRoom::Home(channel)) = membership else {
            return Err("wrong_room");
        };
        if guest_invite.unwrap_or(channel) != address {
            return Err("wrong_room");
        }
        if guest_invite.is_none() {
            if !matches!(request, Request::Open { .. }) {
                return Err("not_owner");
            }
            visit = Some(channel);
        }
    }
    let homes = state.homes.as_ref().ok_or("storage")?;
    if visit.is_some() || !matches!(request, Request::Open { .. }) {
        let (account, token) = actor.as_ref().ok_or(if target.is_none() {
            "login_required"
        } else {
            "not_owner"
        })?;
        // Never trust a cached login for creation or edits. Registry may have
        // revoked the token since the last background session refresh.
        let session = state
            .registry
            .session(token)
            .await
            .map_err(|err| match err.0 {
                401 | 403 => "login_required",
                429 => "rate_limited",
                _ => "storage",
            })?;
        if session["account"]["id"].as_str() != Some(account.as_str()) {
            return Err("login_required");
        }
        if let Request::Furnish { layout, .. } = &request {
            if !valid_layout(layout) {
                return Err("invalid_layout");
            }
            if !props::allow(
                state,
                socket,
                layout.iter().map(|p| p.prop.as_str()).collect(),
            )
            .await
            {
                return Err("license_required");
            }
        }
    }
    // A logout, account change or new claim can race Registry and SQLite.
    // Check once more on the worker, releasing the roster before doing I/O.
    let clients = state.inner.clone();
    let socket = socket.to_owned();
    homes
        .run(move |db| {
            let current = clients.blocking_read();
            let client = current.get(&socket).ok_or("wrong_room")?;
            if target.is_some()
                && (client.room_id != membership
                    || client.home_invite != guest_invite
                    || client.latest_claim_id != claim)
            {
                return Err("wrong_room");
            }
            if identity(client)
                != actor
                    .as_ref()
                    .map(|(id, token)| (id.as_str(), token.as_str()))
            {
                return Err("login_required");
            }
            drop(current);
            let actor = actor.as_ref().map(|(id, _)| id.as_str());
            if let Some(channel) = visit {
                let invite = authorized_home(db, actor.ok_or("login_required")?, channel)?
                    .ok_or("invalid_home")?;
                // Never give editing rights through a friend alias.
                return apply(db, None, Request::Open { invite });
            }
            let (response, changed) = apply(db, actor, request)?;
            let changed = changed.and_then(|_| match membership {
                Some(PresenceRoom::Home(channel)) => Some(channel),
                _ => None,
            });
            Ok((response, changed))
        })
        .await
}

pub(super) async fn handle(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(input): TryData<Request>,
) {
    let input = input.ok();
    let editing = matches!(input, Some(Request::Furnish { .. } | Request::Paint { .. }));
    match execute(&state, &s.id.to_string(), input).await {
        Ok((response, changed)) => {
            let _ = ack.send(&response);
            if let Some(channel) = changed {
                let _transition = state.presence_transition.read().await;
                let sender = s.id.to_string();
                let clients = state.inner.read().await;
                for (id, client) in clients.iter() {
                    if id == &sender || client.room_id != Some(PresenceRoom::Home(channel)) {
                        continue;
                    }
                    if let Some(socket) = id.parse::<Sid>().ok().and_then(|sid| io.get_socket(sid))
                    {
                        let address = client.home_invite.unwrap_or(channel);
                        let _ = socket.emit("home changed", &format!("{address:032x}"));
                    }
                }
            }
        }
        Err(error) => {
            if editing {
                match error {
                    "conflict" => Event::Conflict.record(),
                    "storage" => Event::SaveFailure.record(),
                    _ => {}
                }
            }
            let _ = ack.send(&json!({"error":error}));
        }
    }
}
