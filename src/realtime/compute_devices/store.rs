//! Registry supplies the owner, the worker supplies a high-entropy bearer,
//! and only the local review tool can grant access to live conversations.
//! No Registry token, worker key, pairing code, or prompt is persisted.
use axum::http::StatusCode;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};

mod contributions;
#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, StatusCode>;
const PAIR_TTL: u64 = 600;
const DEVICE_TTL: u64 = 30 * 86400;
const MAX_PENDING: u32 = 4096;
const MAX_PAIRED: u32 = 8;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const DENIED: StatusCode = StatusCode::FORBIDDEN;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

fn storage(_: rusqlite::Error) -> StatusCode {
    UNAVAILABLE
}

#[derive(Clone)]
pub(super) struct Store(Arc<Mutex<Connection>>);

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
enum Worker {
    Pair { name: String, digest: String },
    Status {},
    Heartbeat {},
    Pause {},
    Resume {},
    Revoke {},
    Test { ms: u32 },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
enum Owner {
    List {},
    History {
        before: Option<String>,
    },
    Ranking {},
    SetRanking {
        listed: bool,
    },
    Preview {
        code: String,
    },
    Claim {
        code: String,
        id: String,
        #[serde(rename = "allowGuide")]
        allow_guide: bool,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Revoke {
        id: String,
    },
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn bearer(token: &str) -> Result<[u8; 32]> {
    if !hex(token, 64) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Sha256::digest(token.as_bytes()).into())
}

// A retry with the exact same bearer can recover its pending code, without
// extending the deadline. After expiry the next pairing gets a new random id.
fn code_for(token: &str, id: &str) -> String {
    let digest = Sha256::new()
        .chain_update(b"ekza-compute-pair-v1")
        .chain_update(token)
        .chain_update(id)
        .finalize();
    format!("{digest:X}")[..12].to_owned()
}

fn pairing_hash(code: &str) -> Result<[u8; 32]> {
    if code.len() != 12
        || !code
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    {
        return Err(BAD);
    }
    Ok(Sha256::digest(code.as_bytes()).into())
}

const FIELDS: &str = "SELECT id, name, digest, owner, expires, paused, revoked, approved,
                              test_ms, heartbeat, gpu_percent, sampled, replies, generation FROM devices";

struct Device {
    id: String,
    name: String,
    digest: String,
    owner: Option<String>,
    expires: u64,
    paused: u8,
    revoked: bool,
    approved: bool,
    test_ms: Option<u32>,
    heartbeat: Option<u64>,
    gpu: Option<u8>,
    sampled: Option<u64>,
    replies: u64,
    generation: i64,
}

impl Device {
    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            name: r.get(1)?,
            digest: r.get(2)?,
            owner: r.get(3)?,
            expires: r.get(4)?,
            paused: r.get(5)?,
            revoked: r.get(6)?,
            approved: r.get(7)?,
            test_ms: r.get(8)?,
            heartbeat: r.get(9)?,
            gpu: r.get(10)?,
            sampled: r.get(11)?,
            replies: r.get(12)?,
            generation: r.get(13)?,
        })
    }

    fn by_id(db: &Connection, id: &str) -> Result<Self> {
        if !hex(id, 32) {
            return Err(BAD);
        }
        db.query_row(&format!("{FIELDS} WHERE id=?1"), [id], Self::read)
            .optional()
            .map_err(storage)?
            .ok_or(DENIED)
    }

    fn by_key(db: &Connection, hash: &[u8]) -> Result<Self> {
        db.query_row(&format!("{FIELDS} WHERE token_hash=?1"), [hash], Self::read)
            .optional()
            .map_err(storage)?
            .ok_or(StatusCode::UNAUTHORIZED)
    }

    fn pending(db: &Connection, code: &str, now: u64) -> Result<Self> {
        let hash = pairing_hash(code)?;
        let d = db
            .query_row(
                &format!("{FIELDS} WHERE code_hash=?1 AND owner IS NULL"),
                [hash],
                Self::read,
            )
            .optional()
            .map_err(storage)?
            .ok_or(DENIED)?;
        d.current(now)?;
        Ok(d)
    }

    fn current(&self, now: u64) -> Result<()> {
        if self.revoked || self.expires <= now {
            Err(StatusCode::GONE)
        } else {
            Ok(())
        }
    }

    fn active(&self, now: u64) -> Result<()> {
        self.current(now)?;
        if self.owner.is_none() || self.test_ms.is_none() || self.paused != 0 || !self.approved {
            return Err(DENIED);
        }
        Ok(())
    }

    fn view(&self, now: u64) -> Value {
        let state = if self.current(now).is_err() {
            "revoked"
        } else if self.owner.is_none() {
            "pending"
        } else if self.paused != 0 {
            "paused"
        } else if self.approved {
            "active"
        } else if self.test_ms.is_some() {
            "review"
        } else {
            "paired"
        };
        let available = !matches!(state, "paused" | "revoked" | "pending");
        let fresh =
            |at: Option<u64>, ttl| available && at.is_some_and(|t| t <= now && now - t <= ttl);
        json!({
            "id":self.id, "name":self.name, "digest":self.digest, "state":state,
            "approved":self.approved, "testMs":self.test_ms, "expiresAt":self.expires,
            "online":fresh(self.heartbeat, 40), "lastSeen":self.heartbeat,
            "gpuPercent":self.gpu.filter(|_| fresh(self.sampled, 20)), "replies":self.replies,
        })
    }
}

fn response(db: &Connection, id: &str, now: u64) -> Result<Value> {
    Ok(json!({"device":Device::by_id(db, id)?.view(now)}))
}

impl Store {
    pub(super) fn open(dir: &Path) -> io::Result<Self> {
        Self::init(dir).map_err(io::Error::other)
    }

    fn init(dir: &Path) -> rusqlite::Result<Self> {
        let mut db = Connection::open(dir.join("compute-devices.sqlite"))?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Initialize exactly once. Never repair missing control state by
        // silently enabling the shared key on an existing store.
        match tx.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))? {
            0 => tx.execute_batch(
                "CREATE TABLE control (
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    retired INTEGER NOT NULL CHECK(retired IN (0,1))
                 );
                 INSERT INTO control VALUES(1,0);
                 CREATE TABLE devices (
                    id TEXT PRIMARY KEY NOT NULL,
                    token_hash BLOB UNIQUE NOT NULL, code_hash BLOB UNIQUE,
                    name TEXT NOT NULL, digest TEXT NOT NULL, owner TEXT,
                    expires INTEGER NOT NULL,
                    paused INTEGER NOT NULL DEFAULT 0 CHECK(paused BETWEEN 0 AND 2),
                    revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0,1)),
                    approved INTEGER NOT NULL DEFAULT 0 CHECK(approved IN (0,1)),
                    test_ms INTEGER CHECK(test_ms BETWEEN 1 AND 300000),
                    heartbeat INTEGER, gpu_percent INTEGER CHECK(gpu_percent BETWEEN 0 AND 100),
                    sampled INTEGER, replies INTEGER NOT NULL DEFAULT 0,
                    generation INTEGER NOT NULL DEFAULT 0,
                    CHECK(approved=0 OR (owner IS NOT NULL AND test_ms IS NOT NULL AND revoked=0)),
                    CHECK(code_hash IS NULL OR (owner IS NULL AND revoked=0))
                 );
                 CREATE INDEX owners ON devices(owner);
                 CREATE INDEX expiry ON devices(expires);
                 CREATE UNIQUE INDEX one_guide ON devices(approved) WHERE approved=1;
                 PRAGMA user_version=1;",
            )?,
            1 => {
                tx.query_row("SELECT retired FROM control WHERE singleton=1", [], |r| {
                    r.get::<_, bool>(0)
                })?;
            }
            _ => return Err(rusqlite::Error::InvalidQuery),
        }
        // Additive extension to v1. The table itself marks the one-time backfill.
        // Old binaries can still open this DB and their reply updates fire the
        // same trigger. Historical counters have no reliable acceptance date.
        if !tx.table_exists(None, "owner_points")? {
            tx.execute_batch(
                "CREATE TABLE owner_points (
                    owner TEXT PRIMARY KEY NOT NULL,
                    total INTEGER NOT NULL CHECK(typeof(total)='integer' AND total>0),
                    day TEXT, today INTEGER NOT NULL CHECK(today BETWEEN 0 AND total)
                 ) WITHOUT ROWID;
                 INSERT INTO owner_points(owner,total,day,today)
                    SELECT owner,SUM(replies),NULL,0 FROM devices
                    WHERE owner IS NOT NULL AND replies>0 GROUP BY owner;",
            )?;
        }
        // Never rebuild from the device list after revocation or pruning. UTC
        // comes from the database, independent of the worker and browser clocks.
        tx.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS credit_replies AFTER UPDATE OF replies ON devices
             WHEN NEW.owner IS NOT NULL AND NEW.replies>OLD.replies
             BEGIN
               INSERT INTO owner_points(owner,total,day,today)
                 VALUES(NEW.owner,NEW.replies-OLD.replies,date('now'),NEW.replies-OLD.replies)
               ON CONFLICT(owner) DO UPDATE SET
                 total=total+excluded.total,
                 today=excluded.today+CASE WHEN day=excluded.day THEN today ELSE 0 END,
                 day=excluded.day;
             END;",
        )?;
        contributions::init(&tx)?;
        tx.commit()?;
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    // Serialize ownership checks with mutations, including a separate local
    // reviewer process. Never hold the transaction while polling the Guide.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = db.lock().map_err(|_| UNAVAILABLE)?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let result = f(&tx)?;
            tx.commit().map_err(storage)?;
            Ok(result)
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }

    pub(super) async fn device(&self, token: &str, body: Value, now: u64) -> Result<Value> {
        let hash = bearer(token)?;
        let op: Worker = serde_json::from_value(body).map_err(|_| BAD)?;
        if let Worker::Pair { name, digest } = op {
            let token = token.to_owned();
            return self
                .run(move |db| pair(db, &token, &hash, name, digest, now))
                .await;
        }
        self.run(move |db| {
            let d = Device::by_key(db, &hash)?;
            d.current(now)?;
            if d.owner.is_none() && !matches!(op, Worker::Status {} | Worker::Revoke {}) {
                return Err(DENIED);
            }
            // A worker key cannot clear or downgrade a pause imposed by
            // the authenticated owner, even via pause followed by resume.
            if d.paused == OWNER_PAUSE && matches!(op, Worker::Pause {} | Worker::Resume {}) {
                return Err(DENIED);
            }
            match op {
                Worker::Pair { .. } => unreachable!(),
                Worker::Status {} => {}
                Worker::Heartbeat {} => {
                    if d.paused == 0 {
                        db.execute(
                            "UPDATE devices SET heartbeat=?2 WHERE id=?1 AND ?2>=coalesce(heartbeat,0)",
                            params![d.id, now],
                        )
                        .map_err(storage)?;
                    }
                }
                Worker::Pause {} => change(db, &d, Some(WORKER_PAUSE))?,
                Worker::Resume {} => change(db, &d, Some(0))?,
                Worker::Revoke {} => change(db, &d, None)?,
                Worker::Test { ms } => {
                    if !(1..=300000).contains(&ms) {
                        return Err(BAD);
                    }
                    if d.paused != 0 {
                        return Err(DENIED);
                    }
                    db.execute(
                        "UPDATE devices SET test_ms=?2 WHERE id=?1",
                        params![d.id, ms],
                    )
                    .map_err(storage)?;
                }
            }
            if d.owner.is_some() && !matches!(op, Worker::Revoke {}) {
                touch(db, &d.id, now)?;
            }
            response(db, &d.id, now)
        })
        .await
    }

    pub(super) async fn account(
        &self,
        account: &str,
        username: Option<&str>,
        body: Value,
        now: u64,
    ) -> Result<Value> {
        if account.is_empty() {
            return Err(DENIED);
        }
        if body.get("before").is_some_and(Value::is_null) {
            return Err(BAD);
        }
        let username = username
            .filter(|name| contributions::safe(name))
            .map(str::to_owned);
        let owner = account.to_owned();
        let op: Owner = serde_json::from_value(body).map_err(|_| BAD)?;
        self.run(move |db| match op {
            Owner::History { before } => contributions::history(db, &owner, before.as_deref()),
            Owner::Ranking {} => contributions::ranking(db, &owner, username.as_deref(), None),
            Owner::SetRanking { listed } => {
                contributions::ranking(db, &owner, username.as_deref(), Some(listed))
            }
            Owner::List {} => {
                let mut query = db
                    .prepare(&format!(
                    "{FIELDS} WHERE owner=?1 ORDER BY approved DESC, revoked, expires DESC LIMIT 32"
                ))
                    .map_err(storage)?;
                let devices = query
                    .query_map([&owner], Device::read)
                    .map_err(storage)?
                    .map(|r| r.map(|d| d.view(now)))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage)?;
                let (total, today) = db
                    .query_row(
                        "SELECT total,CASE WHEN day=date('now') THEN today ELSE 0 END
                         FROM owner_points WHERE owner=?1",
                        [owner],
                        |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
                    )
                    .optional()
                    .map_err(storage)?
                    .unwrap_or_default();
                Ok(json!({"devices":devices,"points":{"total":total,"today":today}}))
            }
            Owner::Preview { code } => {
                Ok(json!({"device":Device::pending(db, &code, now)?.view(now)}))
            }
            Owner::Claim {
                code,
                id,
                allow_guide,
            } => {
                if !allow_guide || id != Device::pending(db, &code, now)?.id {
                    return Err(DENIED);
                }
                let n: u32 = db
                    .query_row(
                        "SELECT COUNT(*) FROM devices WHERE owner=?1 AND revoked=0 AND expires>?2",
                        params![owner, now],
                        |r| r.get(0),
                    )
                    .map_err(storage)?;
                if n >= MAX_PAIRED {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
                db.execute(
                    "UPDATE devices SET owner=?2, code_hash=NULL, expires=?3,
                     generation=generation+1 WHERE id=?1",
                    params![id, owner, now.saturating_add(DEVICE_TTL)],
                )
                .map_err(storage)?;
                response(db, &id, now)
            }
            Owner::Pause { ref id } | Owner::Resume { ref id } | Owner::Revoke { ref id } => {
                let d = Device::by_id(db, id)?;
                if d.owner.as_ref() != Some(&owner) {
                    return Err(DENIED);
                }
                if !matches!(op, Owner::Revoke { .. }) {
                    d.current(now)?;
                }
                let pause = match op {
                    Owner::Pause { .. } => Some(OWNER_PAUSE),
                    Owner::Resume { .. } => Some(0),
                    _ => None,
                };
                change(db, &d, pause)?;
                response(db, id, now)
            }
        })
        .await
    }

    pub(super) async fn review(
        &self,
        id: &str,
        digest: &str,
        allow: bool,
        now: u64,
    ) -> Result<Value> {
        if !hex(digest, 64) {
            return Err(BAD);
        }
        let id = id.to_owned();
        let digest = digest.to_owned();
        self.run(move |db| {
            let d = Device::by_id(db, &id)?;
            if d.digest != digest || d.owner.is_none() {
                return Err(DENIED);
            }
            if allow {
                d.current(now)?;
                if d.paused != 0 || d.test_ms.is_none() {
                    return Err(DENIED);
                }
                // Pausing, going offline, or expiring does not transfer the
                // seat to anyone else. An operator must explicitly release it.
                let busy: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM devices WHERE approved=1 AND id<>?1)",
                        [&id],
                        |r| r.get(0),
                    )
                    .map_err(storage)?;
                if busy {
                    return Err(CONFLICT);
                }
                if db
                    .execute("UPDATE control SET retired=1 WHERE singleton=1", [])
                    .map_err(storage)?
                    != 1
                {
                    return Err(UNAVAILABLE);
                }
            }
            if d.approved != allow {
                db.execute(
                    "UPDATE devices SET approved=?2, generation=generation+1,
                            gpu_percent=NULL, sampled=NULL WHERE id=?1",
                    params![id, allow],
                )
                .map_err(storage)?;
            }
            response(db, &id, now)
        })
        .await
    }

    pub(super) async fn authorize(&self, token: &str, now: u64) -> Result<(String, i64)> {
        let hash = bearer(token)?;
        self.run(move |db| {
            let d = Device::by_key(db, &hash)?;
            d.active(now)?;
            touch(db, &d.id, now)?;
            Ok((d.id, d.generation))
        })
        .await
    }

    pub(super) async fn legacy(&self) -> bool {
        self.run(|db| {
            db.query_row(
                "SELECT retired=0 AND NOT EXISTS(SELECT 1 FROM devices WHERE approved=1)
                          FROM control WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .map_err(storage)
        })
        .await
        .unwrap_or(false)
    }

    pub(super) async fn sample(
        &self,
        id: &str,
        percent: Option<u8>,
        accepted: bool,
        now: u64,
    ) -> Result<()> {
        if percent.is_some_and(|p| p > 100) {
            return Err(BAD);
        }
        let id = id.to_owned();
        self.run(move |db| {
            let d = Device::by_id(db, &id)?;
            d.active(now)?;
            db.execute(
                "UPDATE devices SET
                replies=replies+?2,
                sampled=CASE WHEN ?3 IS NOT NULL AND ?4>=coalesce(sampled,0) THEN ?4 ELSE sampled END,
                gpu_percent=CASE WHEN ?3 IS NOT NULL AND ?4>=coalesce(sampled,0) THEN ?3 ELSE gpu_percent END
                WHERE id=?1",
                params![id, accepted, percent, now],
            )
            .map_err(storage)?;
            touch(db, &id, now)
        })
        .await
    }
}

fn pair(
    db: &Connection,
    token: &str,
    hash: &[u8],
    name: String,
    digest: String,
    now: u64,
) -> Result<Value> {
    if !hex(&digest, 64)
        || name.len() > 40
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
    {
        return Err(BAD);
    }
    db.execute(
        "DELETE FROM devices WHERE expires<=?1 AND approved=0",
        [now],
    )
    .map_err(storage)?;
    match Device::by_key(db, hash) {
        Ok(d) => {
            if d.revoked || d.owner.is_some() || d.name != name || d.digest != digest {
                return Err(CONFLICT);
            }
            return Ok(json!({"code":code_for(token, &d.id), "id":d.id, "expiresAt":d.expires}));
        }
        Err(StatusCode::UNAUTHORIZED) => {}
        Err(e) => return Err(e),
    }
    let n: u32 = db
        .query_row(
            "SELECT COUNT(*) FROM devices WHERE owner IS NULL",
            [],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if n >= MAX_PENDING {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let id = format!("{:032x}", rand::random::<u128>());
    let code = code_for(token, &id);
    let code_hash = pairing_hash(&code)?;
    let expiry = now.saturating_add(PAIR_TTL);
    db.execute(
        "INSERT INTO devices(id,token_hash,code_hash,name,digest,expires)
                VALUES(?1,?2,?3,?4,?5,?6)",
        params![id, hash, code_hash, name, digest, expiry],
    )
    .map_err(storage)?;
    Ok(json!({"id":id,"code":code,"expiresAt":expiry}))
}

// Only authenticated worker activity renews the lease. A control-panel
// refresh, a claim-code retry, and admin review must never keep it alive.
fn touch(db: &Connection, id: &str, now: u64) -> Result<()> {
    db.execute(
        "UPDATE devices SET expires=?2 WHERE id=?1 AND expires<?2",
        params![id, now.saturating_add(DEVICE_TTL)],
    )
    .map_err(storage)?;
    Ok(())
}

const WORKER_PAUSE: u8 = 1;
const OWNER_PAUSE: u8 = 2;

fn change(db: &Connection, d: &Device, pause: Option<u8>) -> Result<()> {
    match pause {
        Some(paused) if d.paused == paused => return Ok(()),
        Some(paused) => db.execute(
            "UPDATE devices SET paused=?2, generation=generation+1,
             heartbeat=NULL, sampled=NULL, gpu_percent=NULL WHERE id=?1",
            params![d.id, paused],
        ),
        None => db.execute(
            "UPDATE devices SET revoked=1, approved=0, code_hash=NULL, generation=generation+1,
             heartbeat=NULL, sampled=NULL, gpu_percent=NULL WHERE id=?1",
            [&d.id],
        ),
    }
    .map_err(storage)?;
    Ok(())
}
