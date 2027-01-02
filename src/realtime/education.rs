//! Independent GPU pool for private practice. A single thread owns leases,
//! retries, and SQLite. A classroom presenter never delegates a public turn.
mod archive;
mod grove;
mod ledger;
pub(crate) use archive::report;
use archive::{now, Archive, Mode};

use super::ClientsState;
use crate::{limits::TokenBucket, pulse::compute};
use ledger::Ledger;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use socketioxide::{
    extract::{SocketRef, TryData},
    SocketIo,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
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

pub(super) const MODEL: &str = "gemma4:26b-a4b-it-q4_K_M";
pub(super) const BUILD: &str = "5571076f3d70050487b26b341705799e0ab29b808164f90d20d4cf84f699d251";

fn fallback(language: &str) -> &'static str {
    match language {
        "ru" => {
            "Не удалось подтвердить ответ. Попробуйте переформулировать вопрос по теме занятия."
        }
        "zh" => "未能验证回答。请根据本课主题重新提问。",
        _ => "We could not verify this answer. Try rephrasing your question about the lesson.",
    }
}
const SUBJECTS: [&str; 4] = ["agora", "math", "piano", "garden"];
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
        name: super::ekza::display_name(account)
            .chars()
            .take(40)
            .collect(),
    })
}
fn nonce() -> String {
    format!("{:032x}", rand::thread_rng().r#gen::<u128>())
}
// Garden trees live on the device. Never mix the selected path with the
// last dialogue on the socket, or accept a client-supplied chat role.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchTurn {
    question: String,
    answer: String,
}
fn branch_context(turns: Vec<BranchTurn>) -> Result<Vec<Value>> {
    if turns.len() > 2
        || turns
            .iter()
            .any(|t| t.question.chars().count() > 500 || t.answer.chars().count() > 650)
    {
        return Err("question");
    }
    Ok(turns
        .into_iter()
        .map(|t| json!({"question":t.question,"answer":t.answer}))
        .collect())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum Command {
    Facility,
    Inventory {
        devices: Vec<String>,
    },
    Stats {
        topic: String,
    },
    Offer {
        model: Option<String>,
        build: Option<String>,
        topic: String,
        key: Option<String>,
        grant: Option<String>,
        #[serde(default)]
        persistent: bool,
        #[serde(default)]
        extra: HashMap<String, String>,
    },
    Link {
        #[serde(default)]
        remember: bool,
        code: String,
        topic: String,
    },
    Withdraw,
    Ask {
        topic: String,
        question: String,
        language: String,
        community: bool,
        #[serde(default)]
        mode: Mode,
        #[serde(default)]
        branch: Vec<BranchTurn>,
    },
    Browse {
        topic: String,
        mine: bool,
        page: u32,
    },
    Read {
        topic: String,
        id: String,
        after: u32,
    },
    Delete {
        id: String,
    },
    Cancel,
    Forget,
    Answer {
        id: String,
        answer: String,
        tokens: u32,
        #[serde(default)]
        unrelated: bool,
        #[serde(default)]
        refused: bool,
    },
    Verdict {
        id: String,
        allowed: bool,
    },
    Fail {
        id: String,
    },
    Thanks {
        id: String,
    },
}
struct Node {
    approved: bool,
    persistent: bool,
    digest: Option<[u8; 32]>,
    // Opaque per-relay device tags. Never written to disk or broadcast.
    devices: Option<Vec<String>>,
    socket: SocketRef,
    topics: Vec<String>,
    official: bool,
    owner: Option<Account>,
    code: Option<(String, Instant)>,
    task: Option<Lease>,
    last_used: u64,
    cooldown: Option<Instant>,
}
struct Delivery<'a> {
    id: String,
    owner: Option<Account>,
    official: bool,
    text: &'a str,
    tokens: u32,
    refused: bool,
    flagged: bool,
}
struct Draft {
    text: String,
    tokens: u32,
    author: Account,
    tag: [u8; 32],
    source: SocketRef,
}
struct Request {
    draft: Option<Draft>,
    author: String,
    socket: SocketRef,
    student: String,
    thread: Option<String>,
    mode: Mode,
    topic: String,
    question: String,
    language: String,
    community: bool,
    received: Instant, // Unlike queued, survives reviews and retries.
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
    thread: Option<String>,
    mode: Mode,
    topic: String,
    community: bool,
    turns: Vec<Value>,
    receipt: Option<Receipt>,
    updated: Instant,
}
struct Pool {
    inventory_salt: String,
    clients: ClientsState,
    db: Ledger,
    archive: Archive,
    pruned: Instant,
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
            && (self.official || (self.approved && self.owner.is_some()))
            && self.cooldown.is_none_or(|t| Instant::now() >= t)
    }
    fn matches(&self, r: &Request) -> bool {
        self.topics.contains(&r.topic)
            && self.available()
            && (self.official || (r.community && r.draft.is_none()))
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
    fn facility(&self) -> Value {
        let mut machines = 0;
        let mut unreported = 0;
        let mut busy = 0;
        let mut cooling = 0;
        let mut devices = HashSet::new();
        let mut official = HashSet::new();
        for n in &self.nodes {
            if !n.socket.connected() || (!n.official && n.owner.is_none()) {
                continue;
            }
            machines += 1;
            busy += usize::from(n.task.is_some());
            cooling += usize::from(!n.available());
            if let Some(tags) = &n.devices {
                devices.extend(tags.iter());
                if n.official {
                    official.extend(tags.iter())
                }
            } else {
                unreported += 1
            }
        }
        json!({"nodes":machines,"unreported":unreported,"gpu":devices.len(),
            "officialGpu":official.len(),"busy":busy,"cooling":cooling,"waiting":self.queue.len()})
    }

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
            .filter(|n| n.topics.iter().any(|t| t == topic) && n.available());
        let official = active.clone().filter(|n| n.official).count();
        let community = active.filter(|n| !n.official && !mine(n)).count();
        let owned = self.nodes.iter().filter(mine).count();
        let pending = self
            .nodes
            .iter()
            .filter(mine)
            .filter(|n| !n.official && !n.approved)
            .count();
        let waiting = self.queue.iter().filter(|q| q.topic == topic).count();
        let (warnings, blocked) = account
            .map(|id| self.archive.status(id, now()))
            .transpose()
            .map_err(storage)?
            .unwrap_or_default();
        let registered = account
            .map(|id| self.db.registered(id))
            .transpose()
            .map_err(storage)?
            .unwrap_or(0);
        let score = account
            .map(|id| self.db.mine(id))
            .transpose()
            .map_err(storage)?;
        let _ = s.emit(
            "eduStats",
            &json!({"topic":topic,"owned":owned,"pending":pending,"registered":registered,"official":official,"community":community,
       "waiting":waiting,"warnings":warnings,"blocked":blocked,"mine":score,"top":self.db.top().map_err(storage)?}),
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
            Command::Facility => {
                let _ = s.emit("eduFacility", &self.facility());
            }
            Command::Inventory { devices } => {
                let node = self
                    .nodes
                    .iter_mut()
                    .find(|n| n.socket.id == s.id)
                    .ok_or("denied")?;
                if node.devices.is_some()
                    || devices.len() > 16
                    || devices.iter().any(|id| {
                        id.len() != 64
                            || !id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                {
                    return Err("denied");
                }
                node.devices = Some(devices);
            }
            Command::Browse { topic, mine, page } => {
                check(&topic)?;
                let user = if mine { Some(me()?) } else { None };
                let mut entries = self
                    .archive
                    .list(&topic, user.as_ref(), page)
                    .map_err(storage)?;
                let more = entries.len() > 20;
                entries.truncate(20);
                let live: std::collections::HashSet<_> = self
                    .history
                    .values()
                    .filter_map(|h| h.thread.as_deref())
                    .collect();
                for e in &mut entries {
                    e["live"] = json!(live.contains(e["id"].as_str().unwrap_or_default()));
                }
                let _ = s.emit(
                    "eduList",
                    &json!({"entries":entries,"mine":mine,"page":page,"more":more,"topic":topic}),
                );
            }
            Command::Read { topic, id, after } => {
                check(&topic)?;
                let doc = self
                    .archive
                    .read(&topic, &id, me().ok().as_ref(), after)
                    .map_err(storage)?;
                let live = self
                    .history
                    .values()
                    .any(|h| h.thread.as_ref() == Some(&id));
                let _ = s.emit(
                    "eduRead",
                    &json!({"id":id,"doc":doc,"live":live,"after":after}),
                );
            }
            Command::Delete { id } => {
                if !self.archive.delete(&id, &me()?.id).map_err(storage)? {
                    return Err("expired");
                }
                self.history.retain(|_, h| h.thread.as_ref() != Some(&id));
                let _ = s.emit("eduDeleted", &id);
            }
            Command::Offer {
                model,
                build,
                topic,
                key,
                extra,
                grant,
                persistent,
            } => {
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
                if model.as_deref() != Some(MODEL) || build.as_deref() != Some(BUILD) {
                    return Err("model");
                }
                let mut topics = vec![topic];
                for (other, credential) in extra {
                    check(&other)?;
                    if topics.contains(&other)
                        || (official
                            && !self.keys.get(&other).is_some_and(|k| {
                                k.len() >= 32
                                    && bool::from(k.as_bytes().ct_eq(credential.as_bytes()))
                            }))
                    {
                        return Err("denied");
                    }
                    topics.push(other);
                }
                let mut owner = None;
                let mut digest = None;
                if let Some(grant) = grant.filter(|g| persistent && g.len() == 64) {
                    let tag: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
                    if let Some(user) = self.db.restore(&tag, official).map_err(storage)? {
                        if self
                            .nodes
                            .iter()
                            .any(|n| n.socket.connected() && n.digest == Some(tag))
                            || self
                                .nodes
                                .iter()
                                .filter(|n| {
                                    n.socket.connected()
                                        && n.owner.as_ref().is_some_and(|o| o.id == user.id)
                                })
                                .count()
                                >= 3
                        {
                            return Err("busy");
                        }
                        owner = Some(user);
                        digest = Some(tag);
                    }
                }
                let approved = digest.as_ref().is_some_and(|tag| self.db.approved(tag));
                let mut node = Node {
                    approved,
                    persistent,
                    digest,
                    devices: None,
                    socket: s.clone(),
                    topics,
                    official,
                    owner,
                    code: None,
                    task: None,
                    last_used: 0,
                    cooldown: None,
                };
                if node.owner.is_some() {
                    let _ = node.socket.emit("eduLinked", &true);
                } else {
                    node.issue();
                }
                let _ = s.emit("eduInventory", &self.inventory_salt);
                if !official {
                    let _ = s.emit("eduAdmission", &approved);
                }
                self.nodes.push(node);
            }
            Command::Link {
                code,
                topic,
                remember,
            } => {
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
                        n.topics.iter().any(|t| t == &topic)
                            && n.socket.connected()
                            && n.code.as_ref().is_some_and(|(pin, at)| {
                                at.elapsed() < PIN_LIFE
                                    && bool::from(code.as_bytes().ct_eq(pin.as_bytes()))
                            })
                    })
                    .ok_or("code")?;
                if remember && node.persistent {
                    if self.db.registered(&user.id).map_err(storage)? >= 3 {
                        return Err("registry_full");
                    }
                    let grant = format!("{}{}", nonce(), nonce());
                    let tag: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
                    self.db
                        .enroll(&tag, &user, node.official)
                        .map_err(storage)?;
                    node.digest = Some(tag);
                    let _ = node.socket.emit("eduGrant", &grant);
                }
                node.code = None;
                node.owner = Some(user);
                let _ = node.socket.emit("eduLinked", &true);
                let _ = s.emit("eduLinked", &true);
            }
            Command::Withdraw => {
                let user = me()?;
                self.db.forget_devices(&user.id).map_err(storage)?;
                let mut retry = vec![];
                self.nodes.retain_mut(|n| {
                    if n.owner.as_ref().is_none_or(|a| a.id != user.id) {
                        return true;
                    }
                    n.owner = None;
                    n.digest = None;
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
                mode,
                branch,
            } => {
                check(&topic)?;
                if (topic == "garden" && mode != Mode::Temporary)
                    || (topic != "garden" && !branch.is_empty())
                {
                    return Err("denied");
                }
                let selected = branch_context(branch)?;
                let user = me()?;
                if community && mode == Mode::Public {
                    return Err("denied");
                }
                if self.archive.status(&user.id, now()).map_err(storage)?.1 > 0 {
                    self.stats(s, &topic)?;
                    return Err("blocked");
                }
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
                let prior = self.history.get(&sid).filter(|h| {
                    h.student == user.id
                        && h.topic == topic
                        && h.community == community
                        && h.mode == mode
                        && h.updated.elapsed() < Duration::from_secs(900)
                });
                let thread = prior.and_then(|h| h.thread.clone());
                let context = if topic == "garden" {
                    selected
                } else {
                    prior.map(|h| h.turns.clone()).unwrap_or_default()
                };
                let job = Request {
                    draft: None,
                    author: user.name,
                    mode,
                    thread,
                    socket: s.clone(),
                    student: user.id.clone(),
                    question: q.into(),
                    language,
                    topic,
                    community,
                    received: Instant::now(),
                    queued: Instant::now(),
                    failed: None,
                    context,
                };
                if !self.nodes.iter().any(|n| n.official && n.matches(&job)) {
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
                self.archive
                    .record(&job.topic, true, false, false, false, 0)
                    .map_err(storage)?;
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
            Command::Answer {
                id,
                answer,
                tokens,
                unrelated,
                refused,
            } => {
                let (mut job, owner, official) = self.take(s, &id)?;
                if job.draft.is_some() {
                    self.retry(job, sid);
                    return Err("answer");
                }
                let text = answer.trim();
                if refused || unrelated {
                    let flagged = official && unrelated && refused && tokens == 0;
                    return self.deliver(
                        s,
                        job,
                        Delivery {
                            id,
                            owner,
                            official,
                            text: "",
                            tokens: 0,
                            refused: true,
                            flagged,
                        },
                    );
                }
                if text.is_empty()
                    || text.chars().count() > 3500
                    || tokens == 0
                    || tokens > 850
                    || tokens as usize > text.len() + 4
                    || text
                        .chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                {
                    self.retry(job, sid);
                    return Err("answer");
                }
                if official {
                    return self.deliver(
                        s,
                        job,
                        Delivery {
                            id,
                            owner,
                            official,
                            text,
                            tokens,
                            refused: false,
                            flagged: false,
                        },
                    );
                }
                // A volunteer may only propose a draft. It cannot issue a verdict,
                // warn the learner, publish an answer or write credit.
                let tag = self
                    .nodes
                    .iter()
                    .find(|n| n.socket.id == s.id)
                    .and_then(|n| n.digest)
                    .ok_or("denied")?;
                if !self.db.approved(&tag) || self.queue.len() >= MAX_REQUESTS {
                    error(&job.socket, "failed");
                    return Err("denied");
                }
                job.draft = Some(Draft {
                    text: text.into(),
                    tokens,
                    author: owner.ok_or("auth")?,
                    tag,
                    source: s.clone(),
                });
                job.queued = Instant::now();
                job.failed = None;
                self.queue.push_front(job);
            }
            Command::Verdict { id, allowed } => {
                let (mut job, _, official) = self.take(s, &id)?;
                if !official || job.draft.is_none() {
                    self.retry(job, sid);
                    return Err("denied");
                }
                let draft = job.draft.take().unwrap();
                let valid = self.db.approved(&draft.tag)
                    && self.nodes.iter().any(|n| {
                        n.socket.id == draft.source.id
                            && n.socket.connected()
                            && n.digest == Some(draft.tag)
                    });
                if !allowed {
                    if let Some(n) = self.nodes.iter_mut().find(|n| n.digest == Some(draft.tag)) {
                        n.approved = false;
                        let _ = n.socket.emit("eduAdmission", &false);
                    }
                    if let Err(e) = self.db.suspend(&draft.tag) {
                        storage(e);
                    }
                }
                if allowed && valid {
                    let _ = draft.source.emit("eduDone", &id);
                }
                return self.deliver(
                    s,
                    job,
                    Delivery {
                        id,
                        owner: Some(draft.author),
                        official: false,
                        text: &draft.text,
                        tokens: draft.tokens,
                        refused: !allowed || !valid,
                        flagged: false,
                    },
                );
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
    fn deliver(&mut self, s: &SocketRef, job: Request, reply: Delivery<'_>) -> Result<()> {
        let Delivery {
            id,
            owner,
            official,
            text,
            tokens,
            refused,
            flagged,
        } = reply;
        if job.socket.connected()
            && identity(&self.clients, &job.socket).is_some_and(|a| a.id == job.student)
        {
            let rejected = refused;
            let tokens = if rejected { 0 } else { tokens };
            let text = if rejected {
                fallback(&job.language)
            } else {
                text
            };
            if flagged {
                if let Err(e) = self.archive.warn(&job.student, now()) {
                    storage(e);
                }
            }
            if let Err(e) = self.archive.record(
                &job.topic,
                false,
                !rejected,
                !rejected && job.mode == Mode::Public,
                flagged,
                tokens,
            ) {
                storage(e);
            }
            let thread = if rejected || job.mode == Mode::Temporary {
                None
            } else {
                self.archive.save(&job, text, official).unwrap_or_else(|e| {
                    storage(e);
                    None
                })
            };
            let receipt = owner
                .filter(|o| o.id != job.student && tokens > 0)
                .map(|owner| Receipt {
                    id: id.clone(),
                    owner,
                    tokens,
                });
            let msg = json!({"id":id,"question":job.question,"answer":text,"tokens":tokens,"official":official,
                           "model":(!rejected).then_some(MODEL),"eligible":receipt.is_some(),"thread":thread,"refused":rejected,"flagged":flagged});
            if job.socket.emit("eduReply", &msg).is_ok() {
                if rejected {
                    let _ = self.stats(&job.socket, &job.topic);
                    let _ = s.emit("eduDone", &id);
                    return Ok(());
                }
                compute::record(compute::Event::Tutor(job.received.elapsed()));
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
                        mode: job.mode,
                        thread,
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
        if self.pruned.elapsed() >= Duration::from_secs(3600) {
            if let Err(e) = self.archive.prune(now()) {
                storage(e);
            }
            self.pruned = Instant::now();
        }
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
            if !self.nodes.iter().any(|n| n.official && n.matches(&job)) {
                error(&job.socket, "offline");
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
            if !n.official && !n.digest.as_ref().is_some_and(|tag| self.db.approved(tag)) {
                n.approved = false;
                self.queue.push_front(job);
                continue;
            }
            n.last_used = self.counter;
            let id = nonce();
            let mut payload = json!({"id":id,"topic":job.topic,"question":job.question,"language":job.language,"context":job.context});
            if let Some(draft) = &job.draft {
                debug_assert!(n.official);
                payload["draft"] = json!(draft.text);
            }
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
    let grove = grove::start(Path::new(root), clients.clone())?;
    let mut pool = Pool {
        inventory_salt: nonce(),
        archive: Archive::open(&Path::new(root).join("dialogues.sqlite3"))
            .map_err(std::io::Error::other)?,
        pruned: Instant::now(),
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
                let sample = swept.elapsed() >= Duration::from_secs(1);
                if sample {
                    pool.sweep();
                    swept = Instant::now();
                }
                pool.dispatch();
                if sample {
                    // One eligible connection offers one lease slot. This
                    // describes relay occupancy, never physical GPU load.
                    let mut slots = 0;
                    let mut busy = 0;
                    for n in pool.nodes.iter().filter(|n| n.available()) {
                        slots += 1;
                        busy += usize::from(n.task.is_some());
                    }
                    compute::record(compute::Event::Relay {
                        slots,
                        busy,
                        waiting: pool.queue.len(),
                    });
                }
            }
        })?;
    io.ns("/education", move |s: SocketRef| async move {
        grove::attach(&s, grove.clone());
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

#[test]
fn garden_uses_bounded_plain_text_paths() {
    let turn = || BranchTurn {
        question: "why?".into(),
        answer: "a".repeat(650),
    };
    assert_eq!(branch_context(vec![turn(), turn()]).unwrap().len(), 2);
    assert!(branch_context(vec![turn(), turn(), turn()]).is_err());
    assert!(branch_context(vec![BranchTurn {
        answer: "a".repeat(651),
        ..turn()
    }])
    .is_err());
    assert!(serde_json::from_value::<BranchTurn>(
        json!({"question":"x","answer":"a","role":"system"})
    )
    .is_err());
}
