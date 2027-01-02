//! One permanent home per Registry account. The invite is a bearer capability
//! for visits only. Neither an account ID nor an edit key travels in a packet.
use super::{
    now_millis,
    planets::{valid_art, valid_layout, Placement, Stroke},
    props, space_room_name, ClientRecord, ClientsState, PresenceRoom,
};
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
pub(super) struct Homes(Arc<Mutex<Connection>>);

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
             );"
        )?;
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = db.lock().map_err(|_| "storage")?;
            job(&mut connection)
        })
        .await
        .map_err(|_| "storage")?
    }

    pub(super) async fn exists(&self, id: u128) -> Result<bool> {
        self.run(move |db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM homes WHERE invite=?1)",
                [format!("{id:032x}")],
                |row| row.get(0),
            )
            .map_err(|_| "storage")
        })
        .await
    }
}

fn mine(db: &Connection, owner: &str) -> Result<Value> {
    db.execute(
        "INSERT INTO homes(owner, invite) VALUES (?1, ?2) ON CONFLICT(owner) DO NOTHING",
        params![owner, new_invite()],
    )
    .map_err(|_| "storage")?;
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
    let (actor, membership, claim) = {
        let mut clients = state.inner.write().await;
        let client = clients.get_mut(socket).ok_or("wrong_room")?;
        if !client.home_limits.try_take() {
            return Err("rate_limited");
        }
        (
            identity(client).map(|(id, token)| (id.to_owned(), token.to_owned())),
            client.room_id,
            client.latest_claim_id,
        )
    };
    let request = input.ok_or("invalid_request")?;
    let target = request.target()?.map(PresenceRoom::Home);
    if target.is_some() && membership != target {
        return Err("wrong_room");
    }
    let homes = state.homes.as_ref().ok_or("storage")?;
    if !matches!(request, Request::Open { .. }) {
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
            if target.is_some() && (client.room_id != target || client.latest_claim_id != claim) {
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
            apply(db, actor.as_ref().map(|(id, _)| id.as_str()), request)
        })
        .await
}

pub(super) async fn handle(
    s: SocketRef,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(input): TryData<Request>,
) {
    match execute(&state, &s.id.to_string(), input.ok()).await {
        Ok((response, changed)) => {
            let _ = ack.send(&response);
            if let Some(id) = changed {
                let _ = s
                    .to(space_room_name(PresenceRoom::Home(id)))
                    .emit("home changed", &format!("{id:032x}"))
                    .await;
            }
        }
        Err(error) => {
            let _ = ack.send(&json!({"error":error}));
        }
    }
}
