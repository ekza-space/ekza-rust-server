//! Independent GPU pool for private practice. A single thread owns leases,
//! retries, and SQLite. A classroom presenter never delegates a public turn.
mod ledger;

use super::ClientsState;
use crate::limits::TokenBucket;
use ledger::Ledger;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::{
    extract::{SocketRef, TryData},
    SocketIo,
};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

pub(super) async fn card(root: &Path, account: &str) -> Option<Value> {
    let data = root.to_owned();
    let id = account.to_owned();
    tokio::task::spawn_blocking(move || Ledger::card(&data, id))
        .await
        .ok()
        .flatten()
}

const SUBJECTS: [&str; 3] = ["agora", "math", "piano"];
const PIN_LIFE: Duration = Duration::from_secs(300);
const MAX_WAIT: Duration = Duration::from_secs(100);
const LEASE: Duration = Duration::from_secs(120);
const MAX_NODES: usize = 256;
const MAX_REQUESTS: usize = 32;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone)]
struct Account {
    id: String,
    name: String,
}
fn identity(clients: &ClientsState, s: &SocketRef) -> Option<Account> {
    let guard = clients.inner.blocking_read();
    let rec = guard.get(&s.id.to_string())?;
    rec.ekza.token.as_ref()?;
    let account = &rec.ekza.session.as_ref()?["account"];
    Some(Account {
        id: account["id"].as_str()?.to_owned(),
        name: account["username"].as_str()?.chars().take(40).collect(),
    })
}
fn nonce() -> String {
    format!("{:032x}", rand::thread_rng().r#gen::<u128>())
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum Command {
    Stats {
        topic: String,
    },
    Offer {
        topic: String,
        key: Option<String>,
    },
    Link {
        code: String,
        topic: String,
    },
    Withdraw,
    Ask {
        topic: String,
        question: String,
        language: String,
        community: bool,
    },
    Cancel,
    Forget,
    Answer {
        id: String,
        answer: String,
        tokens: u32,
    },
    Fail {
        id: String,
    },
    Thanks {
        id: String,
    },
}
struct Node {
    socket: SocketRef,
    topic: String,
    official: bool,
    owner: Option<Account>,
    code: Option<(String, Instant)>,
    task: Option<Lease>,
    last_used: u64,
    cooldown: Option<Instant>,
}
struct Request {
    socket: SocketRef,
    student: String,
    topic: String,
    question: String,
    language: String,
    community: bool,
    queued: Instant,
    context: Vec<Value>,
    failed: Option<String>,
}
struct Lease {
    job: Request,
    id: String,
    started: Instant,
}
struct Receipt {
    id: String,
    owner: Account,
    tokens: u32,
}
struct Conversation {
    student: String,
    topic: String,
    community: bool,
    turns: Vec<Value>,
    receipt: Option<Receipt>,
    updated: Instant,
}
struct Pool {
    clients: ClientsState,
    db: Ledger,
    keys: HashMap<String, String>,
    nodes: Vec<Node>,
    queue: VecDeque<Request>,
    history: HashMap<String, Conversation>,
    counter: u64,
    budgets: HashMap<String, (TokenBucket, Instant)>,
}
fn error(s: &SocketRef, reason: &str) {
    let _ = s.emit("eduError", &reason);
}
fn check(topic: &str) -> Result<()> {
    if SUBJECTS.contains(&topic) {
        Ok(())
    } else {
        Err("topic")
    }
}
fn storage(e: rusqlite::Error) -> &'static str {
    tracing::error!(%e,"education ledger");
    "storage"
}
impl Node {
    fn available(&self) -> bool {
        self.socket.connected()
            && (self.official || self.owner.is_some())
            && self.cooldown.is_none_or(|t| Instant::now() >= t)
    }
    fn matches(&self, r: &Request) -> bool {
        self.topic == r.topic
            && self.available()
            && (self.official || r.community)
            && (self.official || self.owner.as_ref().is_none_or(|a| a.id != r.student))
            && r.failed
                .as_ref()
                .is_none_or(|id| *id != self.socket.id.to_string())
    }
    fn issue(&mut self) {
        let code = format!("{:016x}", rand::thread_rng().r#gen::<u64>());
        let _ = self.socket.emit("eduCode", &code);
        self.code = Some((code, Instant::now()));
    }
    fn abort(&mut self) -> Option<Request> {
        let task = self.task.take()?;
        let _ = self.socket.emit("eduCancel", &task.id);
        Some(task.job)
    }
}
impl Pool {
    fn stats(&self, s: &SocketRef, topic: &str) -> Result<()> {
        check(topic)?;
        let me = identity(&self.clients, s);
        let account = me.as_ref().map(|a| a.id.as_str());
        let mine = |n: &&Node| {
            n.owner
                .as_ref()
                .is_some_and(|o| Some(o.id.as_str()) == account)
        };
        let active = self
            .nodes
            .iter()
            .filter(|n| n.topic == topic && n.available());
        let official = active.clone().filter(|n| n.official).count();
        let community = active.filter(|n| !n.official && !mine(n)).count();
        let owned = self.nodes.iter().filter(mine).count();
        let waiting = self.queue.iter().filter(|q| q.topic == topic).count();
        let score = account
            .map(|id| self.db.mine(id))
            .transpose()
            .map_err(storage)?;
        let _ = s.emit(
            "eduStats",
            &json!({"topic":topic,"owned":owned,"official":official,"community":community,
       "waiting":waiting,"mine":score,"top":self.db.top().map_err(storage)?}),
        );
        Ok(())
    }
    fn handle(&mut self, s: &SocketRef, cmd: Command) -> Result<()> {
        if !s.connected() {
            return Err("offline");
        }
        let sid = s.id.to_string();
        let me = || identity(&self.clients, s).ok_or("auth");
        match cmd {
            Command::Stats { topic } => self.stats(s, &topic)?,
            Command::Offer { topic, key } => {
                check(&topic)?;
                if self.nodes.len() >= MAX_NODES || self.nodes.iter().any(|n| n.socket.id == s.id) {
                    return Err("busy");
                }
                let official = if let Some(key) = key {
                    if !self.keys.get(&topic).is_some_and(|k| {
                        k.len() >= 32 && bool::from(k.as_bytes().ct_eq(key.as_bytes()))
                    }) {
                        return Err("denied");
                    }
                    true
                } else {
                    false
                };
                let mut node = Node {
                    socket: s.clone(),
                    topic,
                    official,
                    owner: None,
                    code: None,
                    task: None,
                    last_used: 0,
                    cooldown: None,
                };
                node.issue();
                self.nodes.push(node);
            }
            Command::Link { code, topic } => {
                let user = me()?;
                if self
                    .nodes
                    .iter()
                    .filter(|n| n.owner.as_ref().is_some_and(|o| o.id == user.id))
                    .count()
                    >= 3
                {
                    return Err("busy");
                }
                let node = self
                    .nodes
                    .iter_mut()
                    .find(|n| {
                        n.topic == topic
                            && n.socket.connected()
                            && n.code.as_ref().is_some_and(|(pin, at)| {
                                at.elapsed() < PIN_LIFE
                                    && bool::from(code.as_bytes().ct_eq(pin.as_bytes()))
                            })
                    })
                    .ok_or("code")?;
                node.code = None;
                node.owner = Some(user);
                let _ = node.socket.emit("eduLinked", &true);
                let _ = s.emit("eduLinked", &true);
            }
            Command::Withdraw => {
                let user = me()?;
                let mut retry = vec![];
                self.nodes.retain_mut(|n| {
                    if n.owner.as_ref().is_none_or(|a| a.id != user.id) {
                        return true;
                    }
                    n.owner = None;
                    if n.official {
                        n.issue();
                        return true;
                    }
                    if let Some(q) = n.abort() {
                        retry.push((q, n.socket.id.to_string()));
                    }
                    let _ = n.socket.emit("eduRevoked", &true);
                    false
                });
                for (r, id) in retry {
                    self.retry(r, id)
                }
                let _ = s.emit("eduLinked", &false);
            }
            Command::Ask {
                topic,
                question,
                language,
                community,
            } => {
                check(&topic)?;
                let user = me()?;
                let q = question.trim();
                if q.is_empty()
                    || q.chars().count() > 500
                    || !matches!(language.as_str(), "ru" | "en" | "zh")
                {
                    return Err("question");
                }
                if self.queue.len() >= MAX_REQUESTS
                    || self.queue.iter().any(|j| j.student == user.id)
                    || self
                        .nodes
                        .iter()
                        .any(|n| n.task.as_ref().is_some_and(|t| t.job.student == user.id))
                {
                    return Err("busy");
                }
                let context = self
                    .history
                    .get(&sid)
                    .filter(|h| {
                        h.student == user.id && h.topic == topic && h.community == community
                    })
                    .map(|h| h.turns.clone())
                    .unwrap_or_default();
                let job = Request {
                    socket: s.clone(),
                    student: user.id.clone(),
                    question: q.into(),
                    language,
                    topic,
                    community,
                    queued: Instant::now(),
                    failed: None,
                    context,
                };
                if !self.nodes.iter().any(|n| n.matches(&job)) {
                    return Err("offline");
                }
                let (budget, last) = self
                    .budgets
                    .entry(user.id)
                    .or_insert_with(|| (TokenBucket::new(4, 1.0 / 15.0), Instant::now()));
                if !budget.try_take() {
                    return Err("rate");
                }
                *last = Instant::now();
                self.queue.push_back(job);
                let _ = s.emit("eduProgress", &"queued");
            }
            Command::Forget | Command::Cancel => {
                self.cancel(s);
                if matches!(cmd, Command::Forget) {
                    self.history.remove(&sid);
                }
                let _ = s.emit("eduProgress", &"idle");
            }
            Command::Answer { id, answer, tokens } => {
                let (job, owner, official) = self.take(s, &id)?;
                let text = answer.trim();
                if text.is_empty()
                    || text.chars().count() > 3500
                    || tokens > 850
                    || tokens as usize > text.len() + 4
                {
                    self.retry(job, sid);
                    return Err("answer");
                }
                if job.socket.connected()
                    && identity(&self.clients, &job.socket).is_some_and(|a| a.id == job.student)
                {
                    let receipt =
                        owner
                            .filter(|o| o.id != job.student && tokens > 0)
                            .map(|owner| Receipt {
                                id: id.clone(),
                                owner,
                                tokens,
                            });
                    let msg = json!({"id":id,"question":job.question,"answer":text,"tokens":tokens,"official":official,
                           "eligible":receipt.is_some()});
                    if job.socket.emit("eduReply", &msg).is_ok() {
                        if let Some(r) = &receipt {
                            if let Err(e) = self.db.delivered(&r.owner, &job.student, r.tokens) {
                                storage(e);
                            }
                        }
                        let mut turns = job.context;
                        if turns.len() >= 2 {
                            turns.remove(0);
                        }
                        turns.push(json!({"question":job.question,"answer":text.chars().take(650).collect::<String>()}));
                        self.history.insert(
                            job.socket.id.to_string(),
                            Conversation {
                                student: job.student,
                                topic: job.topic,
                                community: job.community,
                                turns,
                                receipt,
                                updated: Instant::now(),
                            },
                        );
                    }
                } else {
                    error(&job.socket, "auth")
                }
                let _ = s.emit("eduDone", &id);
            }
            Command::Fail { id } => {
                let (job, _, _) = self.take(s, &id)?;
                self.retry(job, sid);
            }
            Command::Thanks { id } => {
                let user = me()?;
                let h = self
                    .history
                    .get_mut(&sid)
                    .filter(|h| h.student == user.id)
                    .ok_or("expired")?;
                let r = h.receipt.as_ref().filter(|r| r.id == id).ok_or("expired")?;
                let success = self
                    .db
                    .thank(&r.owner, &user.id, r.tokens)
                    .map_err(storage)?;
                h.receipt = None;
                let _ = s.emit("eduThanks", &json!({"id":id,"credited":success}));
            }
        }
        Ok(())
    }
    fn cancel(&mut self, s: &SocketRef) {
        self.queue.retain(|q| q.socket.id != s.id);
        for node in &mut self.nodes {
            if node.task.as_ref().is_some_and(|a| a.job.socket.id == s.id) {
                node.abort();
            }
        }
    }
    fn take(&mut self, s: &SocketRef, id: &str) -> Result<(Request, Option<Account>, bool)> {
        let n = self
            .nodes
            .iter_mut()
            .find(|n| n.socket.id == s.id)
            .ok_or("denied")?;
        if n.task
            .as_ref()
            .is_none_or(|t| t.id != id || t.started.elapsed() >= LEASE)
        {
            return Err("expired");
        }
        Ok((n.task.take().unwrap().job, n.owner.clone(), n.official))
    }
    fn retry(&mut self, mut q: Request, sid: String) {
        if let Some(node) = self
            .nodes
            .iter_mut()
            .find(|n| n.socket.id.to_string() == sid)
        {
            node.cooldown = Some(Instant::now() + Duration::from_secs(30));
        }
        if q.failed.is_some() {
            error(&q.socket, "failed");
            return;
        }
        q.failed = Some(sid);
        q.queued = Instant::now();
        if self.nodes.iter().any(|n| n.matches(&q)) {
            let _ = q.socket.emit("eduProgress", &"retry");
            self.queue.push_front(q);
        } else {
            error(&q.socket, "failed")
        }
    }
    fn sweep(&mut self) {
        let mut retry = vec![];
        self.nodes.retain_mut(|n| {
            let live = n.socket.connected();
            if !live
                || n.task
                    .as_ref()
                    .is_some_and(|t| t.started.elapsed() >= LEASE)
            {
                if let Some(job) = n.abort() {
                    retry.push((job, n.socket.id.to_string()));
                }
            }
            if live
                && n.code
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= PIN_LIFE)
            {
                if !n.official {
                    let _ = n.socket.emit("eduRevoked", &true);
                    return false;
                }
                n.issue();
            }
            live
        });
        for (job, id) in retry {
            self.retry(job, id)
        }
        self.history
            .retain(|_, h| h.updated.elapsed() < Duration::from_secs(900));
        self.budgets
            .retain(|_, (_, last)| last.elapsed() < Duration::from_secs(300));
    }
    fn dispatch(&mut self) {
        // FIFO per compatible capability, least recently used idle machine first.
        for _ in 0..self.queue.len() {
            let job = self.queue.pop_front().unwrap();
            if !job.socket.connected() {
                continue;
            }
            if job.queued.elapsed() >= MAX_WAIT {
                error(&job.socket, "expired");
                continue;
            }
            let Some(index) = self
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.matches(&job) && n.task.is_none())
                .min_by_key(|(_, n)| n.last_used)
                .map(|(i, _)| i)
            else {
                if self.nodes.iter().any(|n| n.matches(&job)) {
                    self.queue.push_back(job)
                } else {
                    error(&job.socket, "offline")
                }
                continue;
            };
            if identity(&self.clients, &job.socket).is_none_or(|a| a.id != job.student) {
                error(&job.socket, "auth");
                continue;
            }
            self.counter += 1;
            let n = &mut self.nodes[index];
            n.last_used = self.counter;
            let id = nonce();
            let payload = json!({"id":id,"question":job.question,"language":job.language,"context":job.context});
            if n.socket.emit("eduJob", &payload).is_err() {
                let sid = n.socket.id.to_string();
                self.retry(job, sid);
                continue;
            }
            let _ = job.socket.emit("eduProgress", &"running");
            n.task = Some(Lease {
                job,
                id,
                started: Instant::now(),
            });
        }
    }
}

enum Event {
    Message(SocketRef, Command),
    Gone(SocketRef),
}
pub(super) fn register(io: &SocketIo, clients: ClientsState, root: &str) -> std::io::Result<()> {
    let db =
        Ledger::open(&Path::new(root).join("education.sqlite3")).map_err(std::io::Error::other)?;
    let keys = SUBJECTS
        .iter()
        .filter_map(|name| {
            let k = std::fs::read_to_string(
                Path::new(root).join("teachers").join(format!("{name}.key")),
            )
            .ok()?;
            Some((name.to_string(), k.trim().to_owned()))
        })
        .collect();
    let mut pool = Pool {
        clients,
        keys,
        db,
        nodes: vec![],
        queue: VecDeque::new(),
        history: HashMap::new(),
        counter: 0,
        budgets: HashMap::new(),
    };
    let (tx, rx) = mpsc::sync_channel(512);
    std::thread::Builder::new()
        .name("education".into())
        .spawn(move || {
            let mut swept = Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(Event::Message(s, cmd)) => {
                        if let Err(e) = pool.handle(&s, cmd) {
                            error(&s, e)
                        }
                    }
                    Ok(Event::Gone(s)) => {
                        pool.cancel(&s);
                        pool.history.remove(&s.id.to_string());
                        pool.sweep();
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if swept.elapsed() >= Duration::from_secs(1) {
                    pool.sweep();
                    swept = Instant::now();
                }
                pool.dispatch();
            }
        })?;
    io.ns("/education", move |s: SocketRef| async move {
        let sender = tx.clone();
        let quota = Arc::new(Mutex::new(TokenBucket::new(14, 2.0)));
        s.on(
            "education",
            move |s: SocketRef, TryData(cmd): TryData<Command>| async move {
                if !quota.lock().is_ok_and(|mut q| q.try_take()) {
                    error(&s, "rate");
                    return;
                }
                match cmd {
                    Ok(cmd) => {
                        if sender.try_send(Event::Message(s.clone(), cmd)).is_err() {
                            error(&s, "busy")
                        }
                    }
                    Err(_) => error(&s, "request"),
                }
            },
        );
        let sender = tx.clone();
        s.on_disconnect(move |s: SocketRef| async move {
            let _ = sender.try_send(Event::Gone(s));
        });
        let _ = s.emit("eduReady", &true);
    });
    Ok(())
}
