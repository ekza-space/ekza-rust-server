//! Spectators and museum guests need no account. A rated seat always belongs
//! to the Ekza account verified on the same connection's main namespace.
mod clock;
mod voice;
use clock::{Blitz, Clock};
mod league;
mod museum;
use super::ClientsState;
use crate::limits::TokenBucket;
use cozy_chess::{
    util::{display_uci_move, parse_uci_move},
    BitBoard, Board, Color, GameStatus, Piece,
};
use league::League;
use museum::Screenings;
use serde::{Deserialize, Serialize};
use socketioxide::{
    extract::{SocketRef, State, TryData},
    handler::ConnectHandler,
    SocketIo,
};
use std::sync::{Arc, Mutex};

const NS: &str = "/chess";
const LIMIT: usize = 24;
type Error = &'static str;

#[derive(Clone, Default)]
pub(super) struct Club {
    room: Arc<Mutex<Room>>,
    clients: Option<ClientsState>,
    screens: Arc<Mutex<Screenings>>,
}
impl Club {
    pub fn open(clients: ClientsState, root: &str) -> std::io::Result<Self> {
        let db = League::open(std::path::Path::new(root)).map_err(std::io::Error::other)?;
        Ok(Self {
            clients: Some(clients),
            room: Arc::new(Mutex::new(Room {
                db: Some(db),
                ..Room::default()
            })),
            ..Self::default()
        })
    }
    async fn identity(&self, id: &str) -> Option<Player> {
        let clients = self.clients.as_ref()?.inner.read().await;
        let rec = clients.get(id)?;
        rec.ekza.token.as_ref()?;
        let account = &rec.ekza.session.as_ref()?["account"];
        Some(Player {
            id: id.to_owned(),
            account: account["id"].as_str()?.to_owned(),
            name: super::ekza::display_name(account).to_owned(),
        })
    }
    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Room) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let room = self.room.clone();
        tokio::task::spawn_blocking(move || job(&mut *room.lock().map_err(|_| "storage")?))
            .await
            .map_err(|_| "storage")?
    }
}
fn storage(e: rusqlite::Error) -> Error {
    tracing::error!(%e,"chess archive");
    "storage"
}
#[derive(Default)]
struct Room {
    revision: u64,
    next_id: u64,
    tables: Vec<Table>,
    db: Option<League>,
}

#[derive(Clone, Serialize)]
struct Player {
    #[serde(skip)]
    account: String,
    id: String,
    name: String,
}
#[derive(Default, Clone)]
struct Table {
    clock: Option<Clock>,
    voice: voice::Call,
    moves: Vec<String>,
    game: Option<i64>,
    delta: Option<i32>,
    id: u64,
    slot: usize,
    white: Option<Player>,
    black: Option<Player>,
    board: Board,
    history: Vec<Board>,
    last: Option<String>,
    ply: u32,
    result: Option<&'static str>,
}

#[derive(Serialize)]
struct Snapshot {
    revision: u64,
    limit: usize,
    tables: Vec<Position>,
}
#[derive(Serialize)]
struct Position {
    clock: Option<clock::Reading>,
    game: Option<i64>,
    delta: Option<i32>,
    id: u64,
    slot: usize,
    white: Option<Player>,
    black: Option<Player>,
    fen: String,
    last: Option<String>,
    ply: u32,
    result: Option<&'static str>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Action {
    Sit {
        table: u64,
        slot: Option<usize>,
        blitz: Option<Blitz>,
    },
    Move {
        table: u64,
        ply: u32,
        uci: String,
    },
    Leave {
        table: u64,
    },
    Resign {
        table: u64,
    },
}

fn insufficient(b: &Board) -> bool {
    let count = b.occupied().len() - 2;
    let bishops = b.pieces(Piece::Bishop);
    if bishops.len() == count {
        return (bishops & BitBoard::DARK_SQUARES).is_empty()
            || (bishops & BitBoard::LIGHT_SQUARES).is_empty();
    }
    count == 1 && b.pieces(Piece::Knight).len() == 1
}
impl Table {
    fn side(&self, id: &str) -> Option<Color> {
        if self.white.as_ref().is_some_and(|p| p.id == id) {
            Some(Color::White)
        } else if self.black.as_ref().is_some_and(|p| p.id == id) {
            Some(Color::Black)
        } else {
            None
        }
    }
    fn playing(&self) -> bool {
        self.white.is_some() && self.black.is_some() && self.result.is_none()
    }
    fn concede(&mut self, side: Color) {
        if self.playing() {
            if let Some(c) = &mut self.clock {
                c.stop(self.board.side_to_move(), std::time::Instant::now(), false);
            }
            self.result = Some(if side == Color::White {
                "whiteLeft"
            } else {
                "blackLeft"
            });
        }
    }
    fn play(&mut self, side: Color, ply: u32, uci: String) -> Result<(), Error> {
        if !self.playing() || self.ply != ply || self.board.side_to_move() != side {
            return Err("turn");
        }
        if !(4..=5).contains(&uci.len()) || !uci.is_ascii() {
            return Err("illegal");
        }
        let mv = parse_uci_move(&self.board, &uci).map_err(|_| "illegal")?;
        if display_uci_move(&self.board, mv).to_string() != uci {
            return Err("illegal");
        }
        let previous = self.board.clone();
        self.board.try_play(mv).map_err(|_| "illegal")?;
        self.ply += 1;
        self.moves.push(uci.clone());
        self.last = Some(uci);
        // No position before a pawn move/capture can repeat. The 50-move
        // rule bounds this history to 100 half-moves.
        if self.board.halfmove_clock() == 0 {
            self.history.clear()
        } else {
            self.history.push(previous)
        }
        self.result = match self.board.status() {
            GameStatus::Won => Some(if side == Color::White {
                "whiteMate"
            } else {
                "blackMate"
            }),
            GameStatus::Drawn => Some("draw"),
            GameStatus::Ongoing
                if insufficient(&self.board)
                    || self
                        .history
                        .iter()
                        .filter(|b| b.same_position(&self.board))
                        .count()
                        >= 2 =>
            {
                Some("draw")
            }
            _ => None,
        };
        Ok(())
    }
}
impl Room {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            limit: LIMIT,
            tables: self
                .tables
                .iter()
                .map(|t| Position {
                    clock: t.clock.as_ref().map(|c| c.read(t.board.side_to_move())),
                    game: t.game,
                    delta: t.delta,
                    id: t.id,
                    slot: t.slot,
                    white: t.white.clone(),
                    black: t.black.clone(),
                    fen: t.board.to_string(),
                    ply: t.ply,
                    last: t.last.clone(),
                    result: t.result,
                })
                .collect(),
        }
    }
    fn leave(&mut self, id: &str, table: Option<u64>) -> Result<(), Error> {
        let t = self
            .tables
            .iter_mut()
            .find(|t| table.is_none_or(|n| n == t.id) && t.side(id).is_some())
            .ok_or("seat")?;
        let side = t.side(id).ok_or("seat")?;
        if t.playing() {
            if !t.expired(std::time::Instant::now()) {
                t.concede(side);
            }
            t.finish(&mut self.db);
        }
        if side == Color::White {
            t.white = None
        } else {
            t.black = None
        }
        self.tables
            .retain(|t| t.white.is_some() || t.black.is_some());
        Ok(())
    }
    fn act(&mut self, player: Player, action: Action) -> Result<(), Error> {
        let id = player.id.clone();
        if self
            .tables
            .iter()
            .flat_map(|t| [t.white.as_ref(), t.black.as_ref()])
            .flatten()
            .any(|p| p.id == id && p.account != player.account)
        {
            return Err("auth");
        }
        match action {
            Action::Sit { table, slot, blitz } => {
                if self.tables.iter().any(|t| t.side(&id).is_some()) {
                    return Err("seat");
                }
                if self
                    .tables
                    .iter()
                    .flat_map(|t| [t.white.as_ref(), t.black.as_ref()])
                    .flatten()
                    .any(|p| p.account == player.account)
                {
                    return Err("duplicate");
                }
                if table == 0 {
                    if self.tables.len() >= LIMIT {
                        return Err("full");
                    }
                    // A table's physical location stays fixed until its last player leaves.
                    // Older clients request the first available location.
                    let slot = (0..LIMIT)
                        .find(|&i| {
                            slot.is_none_or(|wanted| wanted == i)
                                && !self.tables.iter().any(|t| t.slot == i)
                        })
                        .ok_or("occupied")?;
                    self.next_id += 1;
                    self.tables.push(Table {
                        id: self.next_id,
                        clock: blitz.map(Clock::new),
                        slot,
                        white: Some(player),
                        ..Table::default()
                    });
                } else {
                    let t = self
                        .tables
                        .iter_mut()
                        .find(|t| t.id == table && t.result.is_none() && t.black.is_none())
                        .ok_or("occupied")?;
                    if t.clock.as_ref().map(|c| c.mode) != blitz {
                        return Err("blitz");
                    }
                    if let Some(db) = self.db.as_mut() {
                        t.game = Some(
                            db.begin(t.white.as_ref().ok_or("seat")?, &player)
                                .map_err(storage)?,
                        );
                    }
                    t.black = Some(player);
                    if let Some(c) = &mut t.clock {
                        c.start();
                    }
                }
            }
            Action::Move { table, ply, uci } => {
                let t = self
                    .tables
                    .iter_mut()
                    .find(|t| t.id == table)
                    .ok_or("seat")?;
                let side = t.side(&id).ok_or("seat")?;
                let now = std::time::Instant::now();
                if t.expired(now) {
                    t.finish(&mut self.db);
                    return Ok(());
                }
                let previous = t.clone();
                t.play(side, ply, uci)?;
                if let Some(c) = &mut t.clock {
                    c.stop(side, now, true);
                }
                if let Err(e) = save(&mut self.db, t) {
                    *t = previous;
                    return Err(e);
                }
                if t.playing() {
                    if let Some(c) = &mut t.clock {
                        c.start();
                    }
                }
            }
            Action::Leave { table } => self.leave(&id, Some(table))?,
            Action::Resign { table } => {
                let t = self
                    .tables
                    .iter_mut()
                    .find(|t| t.id == table && t.playing())
                    .ok_or("seat")?;
                let side = t.side(&id).ok_or("seat")?;
                if t.expired(std::time::Instant::now()) {
                    t.finish(&mut self.db);
                    return Ok(());
                }
                let previous = t.clone();
                t.concede(side);
                if let Err(e) = save(&mut self.db, t) {
                    *t = previous;
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

pub(super) fn register(io: &SocketIo) {
    io.ns(NS, connected.with(prepare));
}
fn save(db: &mut Option<League>, table: &mut Table) -> Result<(), Error> {
    if let Some(db) = db.as_mut() {
        table.delta = db.record(table).map_err(storage)?;
    }
    Ok(())
}
async fn connected(s: SocketRef, State(club): State<Club>) {
    if let Ok(snapshot) = club.run(|r| Ok(r.snapshot())).await {
        let _ = s.emit("club", &snapshot);
    }
}
async fn broadcast(io: SocketIo, snapshot: Snapshot) {
    if let Some(ns) = io.of(NS) {
        let _ = ns.emit("club", &snapshot).await;
    }
}
async fn prepare(s: SocketRef) -> Result<(), Error> {
    museum::listen(&s);
    voice::listen(&s);
    let quota = Arc::new(Mutex::new(TokenBucket::new(12, 4.0)));
    s.on(
        "act",
        move |s: SocketRef,
              io: SocketIo,
              State(club): State<Club>,
              TryData(action): TryData<Action>| {
            let allowed = quota.lock().is_ok_and(|mut q| q.try_take());
            async move {
                let outcome = async {
                    if !allowed {
                        return Err("rate");
                    }
                    let action = action.map_err(|_| "request")?;
                    let id = s.id.to_string();
                    let player = club.identity(&id).await;
                    let active = s.clone();
                    let watch = match action {
                        Action::Sit {
                            table,
                            blitz: Some(_),
                            ..
                        } if table != 0 => Some(table),
                        _ => None,
                    };
                    club.run(move |room| {
                        if !active.connected() {
                            return Err("seat");
                        }
                        if let Action::Leave { table } = action {
                            room.leave(&id, Some(table))?;
                        } else {
                            room.act(player.ok_or("auth")?, action)?;
                        }
                        room.revision += 1;
                        Ok((room.snapshot(), watch))
                    })
                    .await
                }
                .await;
                match outcome {
                    Ok((snapshot, watch)) => {
                        if let Some(id) = watch {
                            tokio::spawn(clock::watch(club, io.clone(), id));
                        }
                        broadcast(io, snapshot).await
                    }
                    Err(e) => {
                        let _ = s.emit("reject", &e);
                    }
                }
            }
        },
    );
    s.on_disconnect(
        |s: SocketRef, io: SocketIo, State(club): State<Club>| async move {
            if let Ok(mut screens) = club.screens.lock() {
                screens.leave(&s.id.to_string());
            }
            if let Ok(snapshot) = club
                .run(move |room| {
                    room.leave(&s.id.to_string(), None)?;
                    room.revision += 1;
                    Ok(room.snapshot())
                })
                .await
            {
                broadcast(io, snapshot).await;
            }
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn user(id: &str) -> Player {
        Player {
            id: id.to_owned(),
            name: id.to_owned(),
            account: id.to_owned(),
        }
    }
    fn sit(table: u64) -> Action {
        Action::Sit {
            table,
            slot: None,
            blitz: None,
        }
    }
    fn pair() -> Room {
        let mut r = Room::default();
        r.act(user("amy"), sit(0)).unwrap();
        r.act(user("bob"), sit(1)).unwrap();
        r
    }
    fn play(r: &mut Room, id: &str, ply: u32, uci: &str) -> Result<(), Error> {
        r.act(
            user(id),
            Action::Move {
                table: 1,
                ply,
                uci: uci.into(),
            },
        )
    }
    #[test]
    fn physical_slots_are_stable_and_cannot_be_double_booked() {
        let mut r = Room::default();
        let create = |slot| Action::Sit {
            blitz: None,
            table: 0,
            slot: Some(slot),
        };
        r.act(user("amy"), create(2)).unwrap();
        assert_eq!(r.act(user("bob"), create(2)), Err("occupied"));
        assert_eq!(r.act(user("bob"), create(LIMIT)), Err("occupied"));
        r.act(user("bob"), sit(0)).unwrap();
        r.leave("amy", None).unwrap();
        r.act(user("sam"), create(2)).unwrap();
        let slots: Vec<_> = r
            .snapshot()
            .tables
            .into_iter()
            .map(|t| (t.id, t.slot))
            .collect();
        assert_eq!(slots, vec![(2, 0), (3, 2)]);
    }
    #[test]
    fn seats_turns_and_positions_are_isolated() {
        let mut r = pair();
        assert_eq!(r.act(user("amy"), sit(0)), Err("seat"));
        assert_eq!(r.act(user("charlie"), sit(1)), Err("occupied"));
        r.act(user("charlie"), sit(0)).unwrap();
        assert_eq!(play(&mut r, "charlie", 0, "e2e4"), Err("seat"));
        assert_eq!(play(&mut r, "bob", 0, "e2e4"), Err("turn"));
        assert_eq!(play(&mut r, "amy", 0, "e2e5"), Err("illegal"));
        play(&mut r, "amy", 0, "e2e4").unwrap();
        assert_eq!(play(&mut r, "bob", 0, "e7e5"), Err("turn"));
        assert_eq!(r.tables[1].ply, 0);
        r.leave("amy", None).unwrap();
        assert_eq!(r.tables[0].result, Some("whiteLeft"));
        assert_eq!(r.act(user("d"), sit(1)), Err("occupied"));
        r.leave("bob", None).unwrap();
        assert_eq!(r.tables[0].id, 2);
        r.leave("charlie", None).unwrap();
        assert!(r.tables.is_empty());
    }
    fn sequence(moves: &str) -> Room {
        let mut room = pair();
        for (i, uci) in moves.split_whitespace().enumerate() {
            play(
                &mut room,
                if i % 2 == 0 { "amy" } else { "bob" },
                i as u32,
                uci,
            )
            .unwrap();
        }
        room
    }
    #[test]
    fn mate_draw_castle_and_en_passant() {
        let mut r = sequence("f2f3 e7e5 g2g4 d8h4");
        assert_eq!(r.tables[0].result, Some("blackMate"));
        assert_eq!(play(&mut r, "amy", 4, "b2b4"), Err("turn"));
        let draw = sequence("g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 f3g1 f6g8");
        assert_eq!(draw.tables[0].result, Some("draw"));
        let mut castle = sequence("e2e4 e7e5 g1f3 b8c6 f1c4 g8f6");
        assert_eq!(play(&mut castle, "amy", 6, "e1h1"), Err("illegal"));
        play(&mut castle, "amy", 6, "e1g1").unwrap();
        assert!(castle.tables[0].board.to_string().contains("RNBQ1RK1"));
        let ep = sequence("e2e4 a7a6 e4e5 d7d5 e5d6");
        assert!(ep.tables[0].board.to_string().contains("/p2P4/8/"));
    }
    #[test]
    fn table_limit_and_promotion() {
        let mut r = Room::default();
        for i in 0..LIMIT {
            r.act(user(&i.to_string()), sit(0)).unwrap()
        }
        assert_eq!(r.act(user("last"), sit(0)), Err("full"));
        r.leave("0", None).unwrap();
        r.act(user("last"), sit(0)).unwrap();
        let mut r = pair();
        r.tables[0].board = "8/P6k/8/8/8/8/2K5/8 w - - 0 1".parse().unwrap();
        assert!(play(&mut r, "amy", 0, "a7a8").is_err());
        play(&mut r, "amy", 0, "a7a8n").unwrap();
        assert_eq!(r.tables[0].result, Some("draw"));
    }
}
