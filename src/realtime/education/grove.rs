//! Public, immutable Kepos snapshots. Separate bounded worker and DB so a
//! multi-megabyte publication never blocks classroom inference or leases.
use super::{
    identity, nonce, storage, Account, ClientsState, Result, SocketRef, TokenBucket, TryData,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::extract::AckSender;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const CHUNK: usize = 128 * 1024;
const MAX: usize = 4 * 1024 * 1024;
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Request {
    List { mine: bool, page: u16 },
    Read { id: String, part: u8 },
    Put { part: u8, data: String, last: bool },
    Remove { id: String },
}
type Message = (SocketRef, AckSender, Request);
type Upload = (String, Vec<u8>, Instant);
struct Store {
    db: Connection,
    uploads: HashMap<String, Upload>,
    writes: HashMap<String, (TokenBucket, Instant)>,
}
fn text<'a>(v: &'a Value, k: &str, n: usize) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty() && s.encode_utf16().count() <= n)
        .ok_or("invalid")
}
fn id(v: &Value) -> Result<&str> {
    text(v, "id", 64).and_then(|s| {
        if s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            Ok(s)
        } else {
            Err("invalid")
        }
    })
}
fn fields(v: &Value, keys: &[&str]) -> Result<()> {
    if v.as_object()
        .is_some_and(|obj| obj.keys().all(|k| keys.contains(&k.as_str())))
    {
        Ok(())
    } else {
        Err("invalid")
    }
}
fn rows<'a>(v: &'a Value, k: &str, n: usize) -> Result<&'a Vec<Value>> {
    v[k].as_array().filter(|a| a.len() <= n).ok_or("invalid")
}
// Validate published data independently of the client. The reader also runs
// @kepos/tree's full validator before displaying or copying a document.
fn inspect(body: &[u8]) -> Result<(String, usize, usize)> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "invalid")?;
    let shared = v["format"] == "kepos.tree/v2";
    if shared {
        fields(
            &v,
            &["format", "title", "turns", "branches", "topics", "view"],
        )?;
        let view = &v["view"];
        fields(view, &["structure", "layout"])?;
        if !matches!(view["structure"].as_str(), Some("original" | "topics"))
            || !matches!(view["layout"].as_str(), Some("lines" | "crown"))
            || (view["structure"] == "topics" && v.get("topics").is_none())
        {
            return Err("invalid");
        }
    } else {
        fields(&v, &["format", "title", "turns", "branches"])?;
        if v["format"] != "kepos.tree/v1" {
            return Err("invalid");
        }
    }
    let title = text(&v, "title", 100)?;
    let turns = rows(&v, "turns", 200)?;
    let branches = rows(&v, "branches", 200)?;
    if turns.is_empty() {
        return Err("invalid");
    }
    let mut known = HashMap::from([("root", "")]);
    for b in branches {
        fields(
            b,
            &[
                "id", "parent", "folder", "title", "at", "side", "start", "quote",
            ],
        )?;
        let parent = text(b, "parent", 64)?;
        let at = text(b, "at", 64)?;
        text(b, "title", 100)?;
        text(b, "quote", 2000)?;
        if !matches!(b["side"].as_str(), Some("answer" | "question"))
            || b["start"].as_u64().unwrap_or(u64::MAX) > 500000
            || !known.contains_key(parent)
            || (b.get("folder").is_some() && !known.contains_key(text(b, "folder", 64)?))
            || known.insert(id(b)?, at).is_some()
        {
            return Err("invalid");
        }
    }
    let mut seen = HashMap::new();
    for t in turns {
        fields(t, &["id", "branch", "question", "answer", "ideas"])?;
        let branch = text(t, "branch", 64)?;
        let at = *known.get(branch).ok_or("invalid")?;
        text(t, "question", 8000)?;
        let answer = t["answer"].as_str().ok_or("invalid")?;
        let len = answer.encode_utf16().count();
        if len > 500000
            || (!at.is_empty() && !seen.contains_key(at))
            || seen.insert(id(t)?, branch).is_some()
        {
            return Err("invalid");
        }
        if t.get("ideas").is_some() {
            if !shared {
                return Err("invalid");
            }
            for idea in rows(t, "ideas", 3)? {
                fields(idea, &["text", "quote", "start"])?;
                text(idea, "text", 100)?;
                let quote = text(idea, "quote", 240)?;
                let offset = idea["start"]
                    .as_u64()
                    .filter(|o| *o <= len as u64)
                    .ok_or("invalid")?;
                if !answer
                    .encode_utf16()
                    .skip(offset as usize)
                    .take(quote.encode_utf16().count())
                    .eq(quote.encode_utf16())
                {
                    return Err("invalid");
                }
            }
        }
    }
    for b in branches {
        if seen.get(text(b, "at", 64)?).copied() != Some(text(b, "parent", 64)?) {
            return Err("invalid");
        }
    }
    if v.get("topics").is_some() {
        let topics = rows(&v, "topics", 12)?;
        if turns.len() < 2 || topics.is_empty() {
            return Err("invalid");
        }
        let mut assigned = HashSet::new();
        for topic in topics {
            fields(topic, &["title", "turns"])?;
            text(topic, "title", 72)?;
            let ids = rows(topic, "turns", 200)?;
            if ids.is_empty() {
                return Err("invalid");
            }
            for t in ids {
                let key = t.as_str().ok_or("invalid")?;
                if !seen.contains_key(key) || !assigned.insert(key) {
                    return Err("invalid");
                }
            }
        }
    }
    Ok((title.to_owned(), turns.len(), branches.len()))
}
impl Store {
    fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
 CREATE TABLE IF NOT EXISTS trees(id TEXT PRIMARY KEY,account TEXT NOT NULL,author TEXT NOT NULL,title TEXT NOT NULL,questions INTEGER NOT NULL,branches INTEGER NOT NULL,body BLOB NOT NULL);
 CREATE INDEX IF NOT EXISTS tree_owner ON trees(account);")?;
        Ok(Self {
            db,
            uploads: HashMap::new(),
            writes: HashMap::new(),
        })
    }
    fn sweep(&mut self) {
        self.uploads
            .retain(|_, (_, _, t)| t.elapsed() < Duration::from_secs(60));
        self.writes
            .retain(|_, (_, t)| t.elapsed() < Duration::from_secs(600));
    }
    fn handle(&mut self, sid: String, user: Option<Account>, cmd: Request) -> Result<Value> {
        let who = user.as_ref().map(|u| u.id.as_str());
        match cmd {
            Request::List { mine, page } => {
                if mine && who.is_none() {
                    return Err("auth");
                }
                let mut query=self.db.prepare("SELECT id,author,title,questions,branches,account FROM trees WHERE ?1=0 OR account=?2 ORDER BY rowid DESC LIMIT 13 OFFSET ?3").map_err(storage)?;
                let mut list=query.query_map(params![mine,who,usize::from(page)*12],|r|{
 Ok(json!({"id":r.get::<_,String>(0)?,"author":r.get::<_,String>(1)?,"title":r.get::<_,String>(2)?,"questions":r.get::<_,usize>(3)?,"branches":r.get::<_,usize>(4)?,"mine":Some(r.get::<_,String>(5)?.as_str())==who}))
 }).map_err(storage)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)?;
                let more = list.len() > 12;
                list.truncate(12);
                Ok(json!({"list":list,"more":more}))
            }
            Request::Read { id, part } => {
                let offset = usize::from(part) * CHUNK;
                self.db.query_row("SELECT author,substr(body,?2+1,?3),length(body) FROM trees WHERE id=?1 AND length(body)>?2",params![id,offset,CHUNK],|r|{
 Ok(json!({"author":r.get::<_,String>(0)?,"data":STANDARD.encode(r.get::<_,Vec<u8>>(1)?),"last":offset+CHUNK>=r.get::<_,usize>(2)?}))
 }).optional().map_err(storage)?.ok_or("missing")
            }
            Request::Remove { id } => {
                let owner = who.ok_or("auth")?;
                if self
                    .db
                    .execute(
                        "DELETE FROM trees WHERE id=?1 AND account=?2",
                        params![id, owner],
                    )
                    .map_err(storage)?
                    == 0
                {
                    return Err("missing");
                }
                Ok(json!({}))
            }
            Request::Put { part, data, last } => {
                let user = user.ok_or("auth")?;
                let mut body = if part == 0 {
                    let (bucket, t) = self
                        .writes
                        .entry(user.id.clone())
                        .or_insert_with(|| (TokenBucket::new(6, 0.05), Instant::now()));
                    *t = Instant::now();
                    if !bucket.try_take() {
                        return Err("rate");
                    }
                    self.uploads.remove(&sid);
                    if !last && self.uploads.len() >= 8 {
                        return Err("busy");
                    }
                    Vec::new()
                } else {
                    let (owner, body, _) = self.uploads.remove(&sid).ok_or("invalid")?;
                    if owner != user.id || body.len() != usize::from(part) * CHUNK {
                        return Err("invalid");
                    }
                    body
                };
                let bytes = STANDARD.decode(data).map_err(|_| "invalid")?;
                if bytes.is_empty()
                    || bytes.len() > CHUNK
                    || (!last && bytes.len() != CHUNK)
                    || body.len() + bytes.len() > MAX
                {
                    return Err("invalid");
                }
                body.extend(bytes);
                if !last {
                    if body.len() >= MAX {
                        return Err("invalid");
                    }
                    self.uploads.insert(sid, (user.id, body, Instant::now()));
                    return Ok(json!({}));
                }
                let (title, questions, branches) = inspect(&body)?;
                let key = nonce();
                let inserted=self.db.execute("INSERT INTO trees SELECT ?1,?2,?3,?4,?5,?6,?7 WHERE (SELECT COUNT(*) FROM trees WHERE account=?2)<10 AND (SELECT COUNT(*) FROM trees)<10000 AND (SELECT IFNULL(SUM(length(body)),0) FROM trees)+length(?7)<=536870912",params![key,user.id,user.name,title,questions,branches,body]).map_err(storage)?;
                if inserted == 0 {
                    return Err("limit");
                }
                Ok(json!({"id":key}))
            }
        }
    }
}
pub(super) fn start(
    root: &Path,
    clients: ClientsState,
) -> std::io::Result<mpsc::SyncSender<Message>> {
    let mut store = Store::open(&root.join("grove.sqlite3")).map_err(std::io::Error::other)?;
    let (tx, rx) = mpsc::sync_channel::<Message>(32);
    std::thread::Builder::new()
        .name("kepos".into())
        .spawn(move || loop {
            store.sweep();
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok((s, ack, req)) if s.connected() => {
                    let result = store.handle(s.id.to_string(), identity(&clients, &s), req);
                    let _ = ack.send(&match result {
                        Ok(data) => json!({"ok":true,"value":data}),
                        Err(e) => json!({"ok":false,"error":e}),
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        })?;
    Ok(tx)
}
pub(super) fn attach(s: &SocketRef, tx: mpsc::SyncSender<Message>) {
    let quota = Arc::new(Mutex::new(TokenBucket::new(78, 5.0)));
    s.on(
        "grove",
        move |s: SocketRef, TryData(req): TryData<Request>, ack: AckSender| async move {
            if let Ok(cmd) = req {
                if quota.lock().is_ok_and(|mut q| q.try_take()) {
                    if let Err(e) = tx.try_send((s, ack, cmd)) {
                        let (_, ack, _) = match e {
                            mpsc::TrySendError::Full(m) | mpsc::TrySendError::Disconnected(m) => m,
                        };
                        let _ = ack.send(&json!({"ok":false,"error":"busy"}));
                    }
                    return;
                }
            }
            let _ = ack.send(&json!({"ok":false,"error":"request"}));
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    fn account(id: &str) -> Option<Account> {
        Some(Account {
            id: id.to_owned(),
            name: "Reader".into(),
        })
    }
    #[test]
    fn publishing_and_revocation() {
        let mut db = Store::open(Path::new(":memory:")).unwrap();
        let put = || {
            Request::Put{part:0,last:true,data:STANDARD.encode(br#"{"format":"kepos.tree/v1","title":"A","branches":[],"turns":[{"id":"q","branch":"root","question":"Q","answer":"A"}]}"#)}
        };
        assert_eq!(db.handle("a".into(), None, put()), Err("auth"));
        let key = db.handle("a".into(), account("a"), put()).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let list = db
            .handle(
                "b".into(),
                None,
                Request::List {
                    mine: false,
                    page: 0,
                },
            )
            .unwrap();
        assert_eq!(list["list"][0]["mine"], false);
        assert_eq!(list["list"][0]["id"], key);
        let read = || Request::Read {
            id: key.clone(),
            part: 0,
        };
        assert!(db.handle("b".into(), None, read()).is_ok());
        let del = || Request::Remove { id: key.clone() };
        assert_eq!(db.handle("b".into(), account("b"), del()), Err("missing"));
        assert!(db.handle("a".into(), account("a"), del()).is_ok());
        assert_eq!(db.handle("b".into(), None, read()), Err("missing"));
    }
    #[test]
    fn reject_invalid_and_cross_account_parts() {
        let mut db = Store::open(Path::new(":memory:")).unwrap();
        let put = |part, last| Request::Put {
            part,
            last,
            data: STANDARD.encode(vec![32; CHUNK]),
        };
        db.handle("a".into(), account("a"), put(0, false)).unwrap();
        assert_eq!(
            db.handle("a".into(), account("b"), put(1, true)),
            Err("invalid")
        );
        assert_eq!(
            db.handle("a".into(), account("b"), put(0, true)),
            Err("invalid")
        );
        assert!(inspect(br#"{"format":"kepos.tree/v1","title":"A","branches":[],"turns":[{"id":"q","branch":"b","question":"Q","answer":"A"}]}"#).is_err());
    }
}
