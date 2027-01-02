//! Two players per arena. The server owns the puzzle, turns and points.
//! All coordinates are fictional grid units. Only the wait for a friend expires. No persistent writes.
use crate::limits::TokenBucket;
use serde::{Deserialize, Serialize};
use socketioxide::{
    extract::{SocketRef, State, TryData},
    handler::ConnectHandler,
    SocketIo,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const NS: &str = "/towers";
const LIMIT: usize = 24;
const PARTY_WAIT: Duration = Duration::from_secs(120);
type Error = &'static str;

#[derive(Default, Clone)]
pub(super) struct Arenas(Arc<Mutex<Lobby>>);
#[derive(Default)]
struct Lobby {
    rev: u64,
    games: Vec<Game>,
    // Delayed joins cannot recreate a party after one player leaves.
    retired: VecDeque<(u128, Instant)>,
}
struct Snapshot {
    rev: u64,
    games: Vec<Game>,
}
#[derive(Serialize)]
struct View<'a> {
    rev: u64,
    games: Vec<&'a Game>,
}
impl Snapshot {
    // All socket responses, including the initial lobby, use this filter.
    fn view(&self, sid: &str) -> View<'_> {
        View {
            rev: self.rev,
            games: self
                .games
                .iter()
                .filter(|g| g.party.is_none() || g.side(sid).is_some())
                .collect(),
        }
    }
}
#[derive(Clone, Serialize)]
struct Pilot {
    id: String,
    name: String,
}
#[derive(Clone, Serialize)]
struct Game {
    #[serde(skip)]
    party: Option<u128>,
    id: u64,
    seed: i32,
    turn: u8,
    pilots: Vec<Pilot>,
    score: [u8; 2],
    shot: Option<Shot>,
    block: Option<Block>,
    winner: Option<usize>,
    ready: [bool; 2],
}
#[derive(Clone, Serialize)]
struct Shot {
    route: i32,
    b: i32,
}
#[derive(Clone, Serialize)]
struct Block {
    t: i32,
    z: i32,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    Party {
        name: String,
        key: String,
    },
    Create {
        name: String,
        level: u8,
    },
    Join {
        name: String,
        id: u64,
    },
    Leave {
        id: u64,
    },
    Shoot {
        id: u64,
        turn: u8,
        route: i32,
        b: i32,
    },
    Block {
        id: u64,
        turn: u8,
        t: i32,
        z: i32,
    },
    Next {
        id: u64,
        turn: u8,
    },
}
fn pilot(id: &str, name: &str) -> Pilot {
    let clean: String = name
        .trim()
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
        .take(18)
        .collect();
    Pilot {
        id: id.to_owned(),
        name: if clean.is_empty() {
            "Гость".into()
        } else {
            clean
        },
    }
}

// Same integer puzzle as academy/duel/rules.ts. h(t) = c + bt - kt².
// The common starting height cancels when comparing a shot to the gate.
struct Puzzle {
    duration: i32,
    k: i32,
    b: i32,
    gate: i32,
    curve: i32,
}
fn puzzle(seed: i32, turn: u8, route: i32) -> Puzzle {
    let n = seed + 7 * i32::from(turn);
    let level = turn / 2 + 1;
    let duration = if level == 3 { 6 } else { 6 + n % 3 };
    let k = match level {
        1 => 0,
        2 => 1 + route,
        _ => 1 + n % 2,
    };
    let rise = match level {
        1 => 1 + (n + route) % 3,
        _ => k * (n % 3 - 1),
    };
    let b = k * duration + rise;
    // Do not make any single beat a winning strategy. The third
    // level always needs non-zero depth, including the second root.
    let tick = if level == 3 {
        if rise < 0 {
            4
        } else if (n / 2) % 2 == 1 {
            5
        } else {
            2
        }
    } else {
        2 + (n + route) % (duration - 3)
    };
    Puzzle {
        duration,
        k,
        b,
        gate: tick * (b - k * tick),
        curve: if level == 3 { 1 - 2 * route } else { 0 },
    }
}
impl Puzzle {
    fn catches(&self, t: i32, z: i32) -> bool {
        t * (self.b - self.k * t) == self.gate && 2 * z == self.curve * t * (6 - t) * (t - 3)
    }
}
impl Game {
    fn side(&self, id: &str) -> Option<usize> {
        self.pilots.iter().position(|p| p.id == id)
    }
    fn check(&self, id: &str, turn: u8) -> Result<usize, Error> {
        if self.turn != turn || self.pilots.len() != 2 {
            return Err("turn");
        }
        self.side(id).ok_or("seat")
    }
    fn award(&mut self, side: usize) {
        self.score[side] += 1;
        self.winner = Some(side);
    }
}
impl Lobby {
    fn game(&mut self, id: u64, sid: &str) -> Result<&mut Game, Error> {
        self.games
            .iter_mut()
            .find(|g| g.id == id && (g.party.is_none() || g.side(sid).is_some()))
            .ok_or("gone")
    }
    fn drop_player(&mut self, sid: &str) -> bool {
        let Some(index) = self.games.iter().position(|g| g.side(sid).is_some()) else {
            return false;
        };
        if let Some(key) = self.games.remove(index).party {
            self.retired.push_back((key, Instant::now()));
            if self.retired.len() > 1024 {
                self.retired.pop_front();
            }
        }
        true
    }
    fn create(
        &mut self,
        sid: &str,
        name: &str,
        level: u8,
        party: Option<u128>,
    ) -> Result<(), Error> {
        if !(1..=3).contains(&level) {
            return Err("request");
        }
        if self.games.len() >= LIMIT {
            return Err("full");
        }
        self.games.push(Game {
            party,
            id: self.rev + 1,
            seed: rand::random::<u16>().into(),
            turn: 2 * (level - 1),
            pilots: vec![pilot(sid, name)],
            score: [0; 2],
            shot: None,
            block: None,
            winner: None,
            ready: [false; 2],
        });
        Ok(())
    }
    fn apply(&mut self, sid: &str, cmd: Command) -> Result<(), Error> {
        if matches!(
            cmd,
            Command::Create { .. } | Command::Join { .. } | Command::Party { .. }
        ) && self.games.iter().any(|g| g.side(sid).is_some())
        {
            return Err("seat");
        }
        match cmd {
            Command::Create { name, level } => self.create(sid, &name, level, None)?,
            Command::Party { name, key } => {
                if key.len() != 32
                    || !key
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    return Err("request");
                }
                let key = u128::from_str_radix(&key, 16).map_err(|_| "request")?;
                if let Some(g) = self.games.iter_mut().find(|g| g.party == Some(key)) {
                    if g.pilots.len() != 1 {
                        return Err("full");
                    }
                    g.pilots.push(pilot(sid, &name));
                } else {
                    while self
                        .retired
                        .front()
                        .is_some_and(|(_, at)| at.elapsed() >= PARTY_WAIT)
                    {
                        self.retired.pop_front();
                    }
                    if self.retired.iter().any(|(old, _)| *old == key) {
                        return Err("gone");
                    }
                    self.create(sid, &name, 1, Some(key))?;
                }
            }
            Command::Join { name, id } => {
                let g = self.game(id, sid)?;
                if g.pilots.len() != 1 {
                    return Err("full");
                }
                g.pilots.push(pilot(sid, &name));
            }
            Command::Leave { id } => {
                self.game(id, sid)?.side(sid).ok_or("seat")?;
                self.drop_player(sid);
            }
            Command::Shoot { id, turn, route, b } => {
                let g = self.game(id, sid)?;
                let side = g.check(sid, turn)?;
                if side != usize::from(turn % 2) || g.shot.is_some() {
                    return Err("turn");
                }
                if !(0..=1).contains(&route) {
                    return Err("request");
                }
                let p = puzzle(g.seed, turn, route);
                let base = p.k * p.duration;
                if !(base - 2..=base + 3).contains(&b) {
                    return Err("request");
                }
                g.shot = Some(Shot { route, b });
                if b != p.b {
                    g.award(1 - side);
                }
            }
            Command::Block { id, turn, t, z } => {
                let g = self.game(id, sid)?;
                let side = g.check(sid, turn)?;
                if side == usize::from(turn % 2) || g.winner.is_some() {
                    return Err("turn");
                }
                let p = puzzle(g.seed, turn, g.shot.as_ref().ok_or("turn")?.route);
                if !(2..p.duration).contains(&t)
                    || !(-5..=5).contains(&z)
                    || (p.curve == 0 && z != 0)
                {
                    return Err("request");
                }
                g.block = Some(Block { t, z });
                g.award(if p.catches(t, z) { side } else { 1 - side });
            }
            Command::Next { id, turn } => {
                let g = self.game(id, sid)?;
                let side = g.check(sid, turn)?;
                if g.winner.is_none() || turn == 5 || g.ready[side] {
                    return Err("turn");
                }
                g.ready[side] = true;
                if g.ready == [true, true] {
                    g.turn += 1;
                    g.shot = None;
                    g.block = None;
                    g.winner = None;
                    g.ready = [false; 2];
                }
            }
        }
        Ok(())
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            rev: self.rev,
            games: self.games.clone(),
        }
    }
    fn publish(&mut self) -> Snapshot {
        self.rev += 1;
        self.snapshot()
    }
    fn close_waiting(&mut self, id: u64) -> Option<Snapshot> {
        let game = self
            .games
            .iter()
            .find(|g| g.id == id && g.party.is_some() && g.pilots.len() == 1)?;
        let sid = game.pilots[0].id.clone();
        self.drop_player(&sid);
        Some(self.publish())
    }
}
pub(super) fn register(io: &SocketIo) {
    io.ns(NS, connected.with(prepare));
}
async fn connected(s: SocketRef, State(games): State<Arenas>) {
    let snapshot = games.0.lock().unwrap().snapshot();
    let _ = s.emit("arenas", &snapshot.view(&s.id.to_string()));
}
fn emit(io: SocketIo, snapshot: Snapshot) {
    if let Some(ns) = io.of(NS) {
        for s in ns.sockets() {
            let _ = s.emit("arenas", &snapshot.view(&s.id.to_string()));
        }
    }
}
async fn expire_wait(games: Arenas, io: SocketIo, id: u64) {
    tokio::time::sleep(PARTY_WAIT).await;
    let snapshot = games.0.lock().unwrap().close_waiting(id);
    if let Some(snapshot) = snapshot {
        emit(io, snapshot);
    }
}
async fn prepare(s: SocketRef) -> Result<(), Error> {
    let quota = Arc::new(Mutex::new(TokenBucket::new(12, 3.0)));
    s.on(
        "act",
        move |s: SocketRef,
              io: SocketIo,
              State(games): State<Arenas>,
              TryData(action): TryData<Command>| {
            let allowed = quota.lock().is_ok_and(|mut q| q.try_take());
            async move {
                if !allowed {
                    let _ = s.emit("reject", &"rate");
                    return;
                }
                let snapshot = {
                    let mut room = games.0.lock().unwrap();
                    if !s.connected() {
                        return;
                    }
                    if let Err(reason) = action
                        .map_err(|_| "request")
                        .and_then(|a| room.apply(&s.id.to_string(), a))
                    {
                        let _ = s.emit("reject", &reason);
                        return;
                    }
                    room.publish()
                };
                if snapshot
                    .games
                    .iter()
                    .any(|g| g.id == snapshot.rev && g.party.is_some())
                {
                    tokio::spawn(expire_wait(games.clone(), io.clone(), snapshot.rev));
                }
                emit(io, snapshot);
            }
        },
    );
    s.on_disconnect(
        |s: SocketRef, io: SocketIo, State(games): State<Arenas>| async move {
            let snapshot = {
                let mut room = games.0.lock().unwrap();
                if !room.drop_player(&s.id.to_string()) {
                    return;
                }
                room.publish()
            };
            emit(io, snapshot);
        },
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn six_turns_and_separate_arenas() {
        let mut l = Lobby::default();
        let open = || Command::Create {
            level: 1,
            name: "guest".into(),
        };
        l.apply("a", open()).unwrap();
        l.publish();
        l.apply(
            "b",
            Command::Join {
                name: "b".into(),
                id: 1,
            },
        )
        .unwrap();
        l.apply("c", open()).unwrap();
        assert_eq!(l.apply("b", open()), Err("seat"));
        for turn in 0..6 {
            let (a, b) = if turn % 2 == 0 {
                ("a", "b")
            } else {
                ("b", "a")
            };
            let p = puzzle(l.games[0].seed, turn, 0);
            let shoot = || Command::Shoot {
                id: 1,
                turn,
                route: 0,
                b: p.b,
            };
            assert_eq!(l.apply("c", shoot()), Err("seat"));
            assert_eq!(l.apply(b, shoot()), Err("turn"));
            l.apply(a, shoot()).unwrap();
            assert_eq!(l.apply(a, shoot()), Err("turn"));
            let (t, z) = (2..p.duration)
                .flat_map(|t| (-5..=5).map(move |z| (t, z)))
                .find(|&(t, z)| p.catches(t, z))
                .unwrap();
            let block = || Command::Block { id: 1, turn, t, z };
            assert_eq!(l.apply(a, block()), Err("turn"));
            l.apply(b, block()).unwrap();
            assert_eq!(l.games[0].winner, Some(usize::from(1 - turn % 2)));
            assert_eq!(l.apply(b, block()), Err("turn"));
            if turn < 5 {
                let next = || Command::Next { id: 1, turn };
                l.apply(a, next()).unwrap();
                assert_eq!(l.apply(a, next()), Err("turn"));
                l.apply(b, next()).unwrap();
                assert_eq!(l.apply(a, next()), Err("turn"));
            }
        }
        assert_eq!(l.games[0].score, [3, 3]);
        assert!(l.drop_player("a"));
        assert_eq!(l.games.len(), 1);
        assert_eq!(l.games[0].pilots[0].id, "c");
    }
    fn party(key: &str) -> Command {
        Command::Party {
            name: "private player".into(),
            key: key.to_owned(),
        }
    }

    #[test]
    fn friend_duels_are_unlisted_and_pair_only_by_key() {
        let mut l = Lobby::default();
        let k = "abc12354".repeat(4);
        let other = "12abcd34".repeat(4);
        for bad in [
            "abcd".into(),
            "c".repeat(33),
            "0".repeat(31) + "_",
            k.to_uppercase(),
        ] {
            assert_eq!(l.apply("a", party(&bad)), Err("request"));
        }
        l.apply("guest", party(&k)).unwrap();
        let waiting = l.publish();
        assert_eq!(waiting.view("guest").games.len(), 1);
        assert!(waiting.view("outsider").games.is_empty());
        assert_eq!(
            l.apply(
                "outsider",
                Command::Join {
                    name: "no".into(),
                    id: 1
                }
            ),
            Err("gone")
        );
        assert_eq!(
            l.apply("outsider", Command::Next { id: 1, turn: 0 }),
            Err("gone")
        );
        l.apply("different", party(&other)).unwrap();
        l.publish();
        l.apply("host", party(&k)).unwrap();
        let joined = l.publish();
        assert_eq!(
            joined.view("guest").games[0].id,
            joined.view("host").games[0].id
        );
        assert_eq!(joined.view("different").games.len(), 1);
        assert_ne!(joined.view("different").games[0].id, 1);
        assert!(joined.view("outsider").games.is_empty());
        let serialized = serde_json::to_string(&joined.view("host")).unwrap();
        assert!(!serialized.contains(&k) && !serialized.contains("party"));
        assert_eq!(l.apply("outsider", party(&k)), Err("full"));
        assert_eq!(l.apply("guest", party(&other)), Err("seat"));
        assert!(l.close_waiting(1).is_none());
        let q = puzzle(l.games[0].seed, 0, 0);
        l.apply(
            "guest",
            Command::Shoot {
                id: 1,
                turn: 0,
                route: 0,
                b: q.b,
            },
        )
        .unwrap();
        let snapshot = l.publish();
        assert_eq!(snapshot.view("host").games[0].shot.as_ref().unwrap().b, q.b);
        assert!(snapshot.view("outsider").games.is_empty());
        assert!(l.drop_player("guest"));
        assert_eq!(l.apply("guest", party(&k)), Err("gone"));
        assert!(l.snapshot().view("host").games.is_empty());
        assert!(l.close_waiting(2).is_some());
        assert_eq!(l.apply("late", party(&other)), Err("gone"));
    }

    #[test]
    fn friend_lobby_does_not_change_public_join_or_leave() {
        let mut l = Lobby::default();
        let k = "f".repeat(32);
        l.apply("host", party(&k)).unwrap();
        l.publish();
        l.apply(
            "player",
            Command::Create {
                name: "public".into(),
                level: 2,
            },
        )
        .unwrap();
        let view = l.publish();
        assert_eq!(view.view("other").games.len(), 1);
        assert_eq!(view.view("other").games[0].id, 2);
        l.apply(
            "other",
            Command::Join {
                name: "public2".into(),
                id: 2,
            },
        )
        .unwrap();
        l.publish();
        assert!(l.close_waiting(2).is_none());
        l.apply("host", Command::Leave { id: 1 }).unwrap();
        assert_eq!(l.apply("late", party(&k)), Err("gone"));
        assert_eq!(l.games.len(), 1);
        assert_eq!(l.games[0].pilots.len(), 2);
    }

    #[test]
    fn matching_a_side_view_is_not_enough() {
        let p = puzzle(0, 4, 0);
        assert!(!p.catches(2, 0));
        assert!(p.catches(2, -4));
        let p = puzzle(0, 4, 1);
        assert!(p.catches(2, 4));
    }
}
