//! Invite-only screenings. Only the host controls time. A guest may view
//! a public game but cannot send positions, scores, names or arbitrary text.
use super::{Club, Error, SocketRef, State, TokenBucket, TryData};
use rand::{distributions::Alphanumeric, Rng};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    List {
        before: i64,
        mine: bool,
    },
    Record {
        game: i64,
    },
    Create {
        game: i64,
        ply: usize,
    },
    Join {
        code: String,
    },
    Seek {
        code: String,
        ply: usize,
        playing: bool,
    },
    Exit,
}

struct Screening {
    game: i64,
    end: usize,
    ply: usize,
    revision: u64,
    next: Option<Instant>,
    audience: Vec<SocketRef>,
}

impl Screening {
    fn send(&mut self, code: &str) {
        self.revision += 1;
        let ids = self
            .audience
            .iter()
            .map(|s| s.id.to_string())
            .collect::<Vec<_>>();
        let msg = json!({"code":code,"game":self.game,"ply":self.ply,"playing":self.next.is_some(),"members":ids,"revision":self.revision});
        for s in &self.audience {
            let _ = s.emit("screen", &msg);
        }
    }
}

#[derive(Default)]
pub(super) struct Screenings(HashMap<String, Screening>);

impl Screenings {
    pub fn leave(&mut self, id: &str) {
        self.0.retain(|code, room| {
            let old = room.audience.len();
            room.audience.retain(|s| s.id.to_string() != id);
            if room.audience.is_empty() {
                return false;
            }
            if old != room.audience.len() {
                room.send(code)
            }
            true
        });
    }
    fn apply(&mut self, s: &SocketRef, req: Request, end: usize) -> Result<(), Error> {
        if !s.connected() {
            return Err("offline");
        }
        let id = s.id.to_string();
        match req {
            Request::Create { game, ply } => {
                if self.0.len() >= 256 || ply > end {
                    return Err("full");
                }
                self.leave(&id);
                let code = loop {
                    let k: String = rand::thread_rng()
                        .sample_iter(Alphanumeric)
                        .take(16)
                        .map(char::from)
                        .collect();
                    if !self.0.contains_key(&k) {
                        break k;
                    }
                };
                let room = self.0.entry(code.clone()).or_insert(Screening {
                    game,
                    end,
                    ply,
                    revision: 0,
                    next: None,
                    audience: vec![s.clone()],
                });
                room.send(&code);
            }
            Request::Join { code } => {
                let room = self.0.get_mut(&code).ok_or("missing")?;
                if room.audience.iter().any(|a| a.id == s.id) {
                    room.send(&code);
                    return Ok(());
                }
                if room.audience.len() >= 12 {
                    return Err("full");
                }
                self.leave(&id);
                let room = self.0.get_mut(&code).ok_or("missing")?;
                room.audience.push(s.clone());
                room.send(&code);
            }
            Request::Seek { code, ply, playing } => {
                let room = self.0.get_mut(&code).ok_or("missing")?;
                if room.audience[0].id != s.id || ply > room.end {
                    return Err("host");
                }
                room.ply = ply;
                room.next = (playing && ply < room.end)
                    .then(|| Instant::now() + Duration::from_millis(1700));
                room.send(&code);
            }
            Request::Exit => {
                self.leave(&id);
                let _ = s.emit("screen", &());
            }
            _ => return Err("request"),
        }
        Ok(())
    }
}
impl Club {
    pub(in crate::realtime) fn start_screenings(&self) {
        let screens = Arc::downgrade(&self.screens);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(120));
            loop {
                tick.tick().await;
                let Some(screens) = screens.upgrade() else {
                    break;
                };
                let Ok(mut rooms) = screens.lock() else { break };
                let now = Instant::now();
                for (code, room) in &mut rooms.0 {
                    if room.next.is_some_and(|t| t <= now) {
                        room.ply += 1;
                        room.next =
                            (room.ply < room.end).then(|| now + Duration::from_millis(1700));
                        room.send(code);
                    }
                }
            }
        });
    }

    async fn museum(&self, s: &SocketRef, req: Request) -> Result<(), Error> {
        let mut end = 0;
        match req {
            Request::List { before, mine } => {
                let account = if mine {
                    Some(
                        self.identity(&s.id.to_string())
                            .await
                            .ok_or("auth")?
                            .account,
                    )
                } else {
                    None
                };
                let list = self
                    .run(move |r| {
                        r.db.as_ref()
                            .ok_or("offline")?
                            .listing(before, account.as_deref())
                            .map_err(super::storage)
                    })
                    .await?;
                let _ = s.emit("archive", &list);
                return Ok(());
            }
            Request::Record { game } => {
                let record = self
                    .run(move |r| {
                        r.db.as_ref()
                            .ok_or("offline")?
                            .replay(game)
                            .map_err(super::storage)?
                            .ok_or("missing")
                    })
                    .await?;
                let _ = s.emit("record", &record);
                return Ok(());
            }
            Request::Create { game, .. } => {
                // Negative IDs address bundled Chess Pocket games. Positive
                // IDs can only refer to a completed server-side game.
                end = match game {
                    -47538 => 33,
                    -25263 => 82,
                    -63921 => 25,
                    -37523 => 74,
                    -12716 => 37,
                    id if id > 0 => {
                        self.run(move |r| {
                            let data =
                                r.db.as_ref()
                                    .ok_or("offline")?
                                    .replay(id)
                                    .map_err(super::storage)?
                                    .ok_or("missing")?;
                            Ok(data["ply"].as_u64().ok_or("missing")? as usize)
                        })
                        .await?
                    }
                    _ => return Err("missing"),
                };
            }
            _ => {}
        }
        self.screens
            .lock()
            .map_err(|_| "offline")?
            .apply(s, req, end)
    }
}

pub(super) fn listen(s: &SocketRef) {
    let quota = Arc::new(Mutex::new(TokenBucket::new(14, 5.0)));
    s.on(
        "museum",
        move |s: SocketRef, State(club): State<Club>, TryData(req): TryData<Request>| {
            let allowed = quota.lock().is_ok_and(|mut q| q.try_take());
            async move {
                let result = if !allowed {
                    Err("rate")
                } else if let Ok(request) = req {
                    club.museum(&s, request).await
                } else {
                    Err("request")
                };
                if let Err(e) = result {
                    let _ = s.emit("museum error", &e);
                }
            }
        },
    );
}
