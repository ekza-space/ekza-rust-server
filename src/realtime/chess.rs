//! Ephemeral public chess tables. Only the server assigns seats and makes moves.
//! A table ends when a seated player disconnects. No wallet or persistent room data.
use crate::limits::TokenBucket;
use cozy_chess::{
    util::{display_uci_move, parse_uci_move},
    BitBoard, Board, Color, GameStatus, Piece,
};
use serde::{Deserialize, Serialize};
use socketioxide::{
    extract::{SocketRef, State, TryData},
    handler::ConnectHandler,
    SocketIo,
};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

const NS: &str = "/chess";
const LIMIT: usize = 24;
type Error = &'static str;

#[derive(Clone, Default)]
pub(super) struct Club(Arc<AsyncMutex<Room>>);
#[derive(Default)]
struct Room {
    revision: u64,
    next_id: u64,
    tables: Vec<Table>,
}

#[derive(Clone, Serialize)]
struct Player {
    id: String,
    name: String,
}
#[derive(Default)]
struct Table {
    id: u64,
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
    id: u64,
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
    Sit { table: u64, name: String },
    Move { table: u64, ply: u32, uci: String },
    Leave { table: u64 },
    Resign { table: u64 },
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
                    id: t.id,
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
        t.concede(side);
        if side == Color::White {
            t.white = None
        } else {
            t.black = None
        }
        self.tables
            .retain(|t| t.white.is_some() || t.black.is_some());
        Ok(())
    }
    fn act(&mut self, id: &str, action: Action) -> Result<(), Error> {
        match action {
            Action::Sit { table, name } => {
                if self.tables.iter().any(|t| t.side(id).is_some()) {
                    return Err("seat");
                }
                let name: String = name
                    .trim()
                    .chars()
                    .filter(|c| {
                        !c.is_control()
                            && !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                    })
                    .take(18)
                    .collect();
                let player = Some(Player {
                    id: id.to_owned(),
                    name: if name.is_empty() {
                        "Гость".to_string()
                    } else {
                        name
                    },
                });
                if table == 0 {
                    if self.tables.len() >= LIMIT {
                        return Err("full");
                    }
                    self.next_id += 1;
                    self.tables.push(Table {
                        id: self.next_id,
                        white: player,
                        ..Table::default()
                    });
                } else {
                    let t = self
                        .tables
                        .iter_mut()
                        .find(|t| t.id == table && t.result.is_none() && t.black.is_none())
                        .ok_or("occupied")?;
                    t.black = player;
                }
            }
            Action::Move { table, ply, uci } => {
                let t = self
                    .tables
                    .iter_mut()
                    .find(|t| t.id == table)
                    .ok_or("seat")?;
                t.play(t.side(id).ok_or("seat")?, ply, uci)?;
            }
            Action::Leave { table } => self.leave(id, Some(table))?,
            Action::Resign { table } => {
                let t = self
                    .tables
                    .iter_mut()
                    .find(|t| t.id == table && t.playing())
                    .ok_or("seat")?;
                t.concede(t.side(id).ok_or("seat")?);
            }
        }
        Ok(())
    }
}

pub(super) fn register(io: &SocketIo) {
    io.ns(NS, connected.with(prepare));
}
async fn connected(s: SocketRef, State(club): State<Club>) {
    let _ = s.emit("club", &club.0.lock().await.snapshot());
}
async fn prepare(s: SocketRef) -> Result<(), Error> {
    let quota = Arc::new(Mutex::new(TokenBucket::new(12, 4.0)));
    s.on(
        "act",
        move |s: SocketRef,
              io: SocketIo,
              State(club): State<Club>,
              TryData(action): TryData<Action>| {
            let allowed = quota.lock().is_ok_and(|mut q| q.try_take());
            async move {
                if !allowed {
                    let _ = s.emit("reject", &"rate");
                    return;
                }
                let mut room = club.0.lock().await;
                if !s.connected() {
                    return;
                }
                if let Err(reason) = action
                    .map_err(|_| "request")
                    .and_then(|a| room.act(&s.id.to_string(), a))
                {
                    let _ = s.emit("reject", &reason);
                    return;
                }
                room.revision += 1;
                let snapshot = room.snapshot();
                drop(room);
                if let Some(ns) = io.of(NS) {
                    let _ = ns.emit("club", &snapshot).await;
                }
            }
        },
    );
    s.on_disconnect(
        |s: SocketRef, io: SocketIo, State(club): State<Club>| async move {
            let mut room = club.0.lock().await;
            if room.leave(&s.id.to_string(), None).is_err() {
                return;
            }
            room.revision += 1;
            let snapshot = room.snapshot();
            drop(room);
            if let Some(ns) = io.of(NS) {
                let _ = ns.emit("club", &snapshot).await;
            }
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sit(table: u64) -> Action {
        Action::Sit {
            table,
            name: "Guest".into(),
        }
    }
    fn pair() -> Room {
        let mut r = Room::default();
        r.act("amy", sit(0)).unwrap();
        r.act("bob", sit(1)).unwrap();
        r
    }
    fn play(r: &mut Room, id: &str, ply: u32, uci: &str) -> Result<(), Error> {
        r.act(
            id,
            Action::Move {
                table: 1,
                ply,
                uci: uci.into(),
            },
        )
    }
    #[test]
    fn seats_turns_and_positions_are_isolated() {
        let mut r = pair();
        assert_eq!(r.act("amy", sit(0)), Err("seat"));
        assert_eq!(r.act("charlie", sit(1)), Err("occupied"));
        r.act("charlie", sit(0)).unwrap();
        assert_eq!(play(&mut r, "charlie", 0, "e2e4"), Err("seat"));
        assert_eq!(play(&mut r, "bob", 0, "e2e4"), Err("turn"));
        assert_eq!(play(&mut r, "amy", 0, "e2e5"), Err("illegal"));
        play(&mut r, "amy", 0, "e2e4").unwrap();
        assert_eq!(play(&mut r, "bob", 0, "e7e5"), Err("turn"));
        assert_eq!(r.tables[1].ply, 0);
        r.leave("amy", None).unwrap();
        assert_eq!(r.tables[0].result, Some("whiteLeft"));
        assert_eq!(r.act("d", sit(1)), Err("occupied"));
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
            r.act(&i.to_string(), sit(0)).unwrap()
        }
        assert_eq!(r.act("last", sit(0)), Err("full"));
        r.leave("0", None).unwrap();
        r.act("last", sit(0)).unwrap();
        let mut r = pair();
        r.tables[0].board = "8/P6k/8/8/8/8/2K5/8 w - - 0 1".parse().unwrap();
        assert!(play(&mut r, "amy", 0, "a7a8").is_err());
        play(&mut r, "amy", 0, "a7a8n").unwrap();
        assert_eq!(r.tables[0].result, Some("draw"));
    }
}
