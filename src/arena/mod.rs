//! Reusable two-team match host. The registry lock is used for allocation only.
//! Each room owns one program, one timer and an independent input lock.
mod catalog;
mod programs;
mod room;
mod storage;

use crate::limits::TokenBucket;
use catalog::Directory;
use rand::{distributions::Alphanumeric, Rng};
use room::{Command, Room};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::{
    extract::{SocketRef, TryData},
    SocketIo,
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex, Weak},
    time::Duration,
};

type Error = &'static str;
#[derive(Default)]
struct Rooms {
    all: HashMap<String, Arc<Mutex<Room>>>,
    by_game: HashMap<String, HashSet<String>>,
}
type Session = Arc<Mutex<Option<Weak<Mutex<Room>>>>>;
fn random(len: usize) -> String {
    rand::thread_rng()
        .sample_iter(Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}
fn invite() -> String {
    let chars = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut r = rand::thread_rng();
    (0..12)
        .map(|_| chars[r.gen_range(0..chars.len())] as char)
        .collect()
}
#[derive(Clone)]
pub struct Host {
    dir: Directory,
    rooms: Arc<Mutex<Rooms>>,
    journal: storage::Journal,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    game: String,
    program: String,
    node: Option<String>,
    private: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Quick,
    Private,
    Join,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Join {
    game: String,
    program: String,
    node: String,
    mode: Mode,
    name: String,
    code: Option<String>,
    resume: Option<String>,
}

impl Host {
    pub fn status(&self) -> Value {
        let dir = self.dir.read().unwrap().clone();
        let rooms = self.rooms.lock().unwrap();
        json!({
            "node": dir.node,
            "programs": dir.games.len(),
            "rooms": rooms.all.len(),
            "players": rooms.all.values().map(|r| r.lock().unwrap().count()).sum::<usize>(),
            "writeErrors": self.journal.failed.load(Ordering::Relaxed)
        })
    }
    fn locate(&self, q: Query) -> Result<Value, Error> {
        let dir = self.dir.read().unwrap().clone();
        let g = dir
            .games
            .get(&q.game)
            .filter(|g| g.program == q.program)
            .ok_or("unavailable")?;
        let nodes = g
            .nodes
            .keys()
            .filter(|n| !g.drain.contains(*n))
            .collect::<Vec<_>>();
        let node = if let Some(ref n) = q.node {
            n
        } else if nodes.is_empty() {
            return Err("unavailable");
        } else if q.private {
            nodes[rand::thread_rng().gen_range(0..nodes.len())]
        } else {
            nodes[0]
        };
        let origin = g.nodes.get(node).ok_or("missing")?;
        Ok(json!({"node":node,"origin":origin,"program":g.program,"v":1}))
    }
    fn allocate(&self, s: &SocketRef, req: Join) -> Result<Arc<Mutex<Room>>, Error> {
        let dir = self.dir.read().unwrap().clone();
        if req.node != dir.node {
            return Err("node");
        }
        let name: String = req
            .name
            .trim()
            .chars()
            .filter(|c| {
                !c.is_control() && !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
            .take(20)
            .collect();
        let name = if name.is_empty() {
            format!("Pilot {}", random(4))
        } else {
            name
        };
        let mut rooms = self.rooms.lock().unwrap();
        if matches!(req.mode, Mode::Join) {
            let code = req.code.ok_or("missing")?;
            let room = rooms.all.get(&code).ok_or("missing")?.clone();
            {
                let mut r = room.lock().unwrap();
                if r.game != req.game || r.program() != req.program {
                    return Err("missing");
                }
                r.join(s, name, req.resume)?;
            }
            return Ok(room);
        }
        let binding = dir
            .games
            .get(&req.game)
            .filter(|g| {
                g.program == req.program
                    && g.nodes.contains_key(&dir.node)
                    && !g.drain.contains(&dir.node)
            })
            .ok_or("unavailable")?;
        let factory = programs::resolve(&binding.program).ok_or("unavailable")?;
        let private = matches!(req.mode, Mode::Private);
        let codes = rooms.by_game.get(&req.game);
        let count = codes.map_or(0, HashSet::len);
        if !private {
            // Search just this game's open lobbies. Other programs continue ticking independently.
            let mut best = None;
            let mut filled = 0;
            for code in codes.into_iter().flatten() {
                let room = &rooms.all[code];
                let r = room.lock().unwrap();
                if !r.closed
                    && !r.private
                    && r.available()
                    && r.program() == req.program
                    && r.count() > filled
                {
                    filled = r.count();
                    best = Some(room.clone());
                }
            }
            if let Some(room) = best {
                room.lock().unwrap().join(s, name, None)?;
                return Ok(room);
            }
        }
        if count >= binding.capacity || rooms.all.len() >= 1024 {
            return Err("capacity");
        }
        let mut code = invite();
        while rooms.all.contains_key(&code) {
            code = invite();
        }
        let mut new = Room::new(
            req.game.clone(),
            code.clone(),
            private,
            factory,
            binding.clone(),
            self.journal.clone(),
        );
        new.join(s, name, None)?;
        let room = Arc::new(Mutex::new(new));
        rooms.all.insert(code.clone(), room.clone());
        rooms
            .by_game
            .entry(req.game.clone())
            .or_default()
            .insert(code.clone());
        spawn_clock(
            Arc::downgrade(&self.rooms),
            req.game,
            code,
            Arc::downgrade(&room),
        );
        Ok(room)
    }
}

fn spawn_clock(
    registry: Weak<Mutex<Rooms>>,
    game: String,
    code: String,
    handle: Weak<Mutex<Room>>,
) {
    tokio::spawn(async move {
        let mut next = tokio::time::Instant::now();
        loop {
            let Some(room) = handle.upgrade() else { break };
            let hz = {
                let mut r = room.lock().unwrap();
                if !r.closed {
                    r.tick();
                }
                if r.closed {
                    break;
                }
                r.hz()
            };
            next += Duration::from_secs_f64(1. / hz as f64);
            // Keep a slow node from generating an unbounded burst of catch-up frames.
            next = next.max(tokio::time::Instant::now());
            tokio::time::sleep_until(next).await;
        }
        if let Some(rooms) = registry.upgrade() {
            let mut rooms = rooms.lock().unwrap();
            rooms.all.remove(&code);
            if let Some(codes) = rooms.by_game.get_mut(&game) {
                codes.remove(&code);
                if codes.is_empty() {
                    rooms.by_game.remove(&game);
                }
            }
        }
    });
}

fn current(session: &Session) -> Option<Arc<Mutex<Room>>> {
    session.lock().unwrap().as_ref().and_then(Weak::upgrade)
}
fn spend(bucket: &Mutex<TokenBucket>) -> Result<(), Error> {
    bucket
        .lock()
        .unwrap()
        .try_take()
        .then_some(())
        .ok_or("rate")
}
fn reject<T>(s: &SocketRef, res: Result<T, Error>) {
    if let Err(e) = res {
        let _ = s.emit("failure", &e);
    }
}
fn attach(s: SocketRef, host: Host) {
    let quota = Arc::new(Mutex::new(TokenBucket::new(14, 4.)));
    let m = host.clone();
    let b = quota.clone();
    s.on(
        "locate",
        move |s: SocketRef, TryData(query): TryData<Query>| async move {
            let result = spend(&b).and_then(|_| m.locate(query.map_err(|_| "invalid")?));
            match result {
                Ok(route) => {
                    let _ = s.emit("route", &route);
                }
                Err(e) => reject::<()>(&s, Err(e)),
            }
        },
    );
    let session: Session = Arc::default();
    let peer = session.clone();
    let b = quota.clone();
    s.on(
        "join",
        move |s: SocketRef, TryData(join): TryData<Join>| async move {
            reject(
                &s,
                spend(&b).and_then(|_| {
                    let mut bound = peer.lock().unwrap();
                    if bound.as_ref().and_then(Weak::upgrade).is_some_and(|room| {
                        let r = room.lock().unwrap();
                        !r.closed && r.find(&s).is_some()
                    }) {
                        return Err("occupied");
                    }
                    *bound = Some(Arc::downgrade(
                        &host.allocate(&s, join.map_err(|_| "invalid")?)?,
                    ));
                    Ok(())
                }),
            );
        },
    );
    let peer = session.clone();
    s.on(
        "control",
        move |s: SocketRef, TryData(cmd): TryData<Command>| async move {
            reject(
                &s,
                spend(&quota).and_then(|_| {
                    let room = current(&peer).ok_or("expired")?;
                    let result = room
                        .lock()
                        .unwrap()
                        .command(&s, cmd.map_err(|_| "invalid")?);
                    result
                }),
            );
        },
    );
    let peer = session.clone();
    let inputs = Arc::new(Mutex::new(TokenBucket::new(60, 40.)));
    s.on(
        "input",
        move |s: SocketRef, TryData(data): TryData<Value>| async move {
            if spend(&inputs).is_err() {
                return;
            }
            if let (Ok(input), Some(room)) = (data, current(&peer)) {
                room.lock().unwrap().input(&s, input);
            }
        },
    );
    s.on_disconnect(move |s: SocketRef| async move {
        if let Some(room) = current(&session) {
            room.lock().unwrap().disconnect(&s);
        }
    });
    let _ = s.emit("arena online", &1u8);
}
pub fn mount(io: &SocketIo, root: &str) -> std::io::Result<Host> {
    let root = Path::new(root);
    std::fs::create_dir_all(root)?;
    let host = Host {
        dir: catalog::watch(root)?,
        rooms: Arc::default(),
        journal: storage::Journal::new(root)?,
    };
    let shared = host.clone();
    io.ns(
        "/arena",
        move |s: SocketRef| async move { attach(s, shared) },
    );
    Ok(host)
}
pub fn validate(bytes: &[u8]) -> Result<(), String> {
    catalog::Catalog::parse(bytes).map(|_| ())
}
