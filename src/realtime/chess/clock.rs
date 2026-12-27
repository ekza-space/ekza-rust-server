use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
pub(super) enum Blitz {
    #[serde(rename = "3+2")]
    Fischer,
    #[serde(rename = "5+0")]
    Sudden,
}

#[derive(Clone)]
pub(super) struct Clock {
    pub mode: Blitz,
    left: [Duration; 2],
    since: Option<Instant>,
}

#[derive(Serialize)]
pub(super) struct Reading {
    mode: Blitz,
    ms: [u64; 2],
}

impl Clock {
    pub fn new(mode: Blitz) -> Self {
        let seconds = if mode == Blitz::Fischer { 180 } else { 300 };
        Self {
            mode,
            left: [Duration::from_secs(seconds); 2],
            since: None,
        }
    }
    pub fn start(&mut self) {
        self.since = Some(Instant::now());
    }
    fn remaining(&self, side: Color, now: Instant) -> [Duration; 2] {
        let mut left = self.left;
        if let Some(start) = self.since {
            left[side as usize] = left[side as usize].saturating_sub(now.duration_since(start));
        }
        left
    }
    pub fn read(&self, side: Color) -> Reading {
        Reading {
            mode: self.mode,
            ms: self
                .remaining(side, Instant::now())
                .map(|d| d.as_millis() as u64),
        }
    }
    pub fn stop(&mut self, side: Color, now: Instant, moved: bool) {
        self.left = self.remaining(side, now);
        if moved && self.mode == Blitz::Fischer {
            self.left[side as usize] += Duration::from_secs(2);
        }
        self.since = None;
    }
}

impl Table {
    // Check at the point where a move or resignation is serialized, not just
    // on timer wake-up. A late move cannot beat the clock by racing the task.
    pub fn expired(&mut self, now: Instant) -> bool {
        if !self.playing() {
            return false;
        }
        let Some(clock) = self.clock.as_mut() else {
            return false;
        };
        let side = self.board.side_to_move();
        if !clock.remaining(side, now)[side as usize].is_zero() {
            return false;
        }
        clock.stop(side, now, false);
        let opponent = self.board.colors(!side);
        let alone = opponent.len() == 1;
        let minor = (opponent
            & (self.board.pieces(Piece::Bishop) | self.board.pieces(Piece::Knight)))
        .len()
            == 1;
        self.result = Some(
            if alone || (opponent.len() == 2 && minor && self.board.colors(side).len() == 1) {
                "draw"
            } else if side == Color::White {
                "whiteTime"
            } else {
                "blackTime"
            },
        );
        true
    }
    pub fn finish(&mut self, db: &mut Option<League>) {
        if save(db, self).is_err() {
            self.result = Some("interrupted");
        }
    }
}

// One sleeper per blitz game. The smaller bank bounds the earliest possible
// flag even if the turn changes repeatedly. No ticks are broadcast.
pub(super) async fn watch(club: Club, io: SocketIo, id: u64) {
    loop {
        let outcome = club
            .run(move |room| {
                let t = room
                    .tables
                    .iter_mut()
                    .find(|t| t.id == id && t.playing())
                    .ok_or("seat")?;
                let now = Instant::now();
                if t.expired(now) {
                    t.finish(&mut room.db);
                    room.revision += 1;
                    return Ok(Err(room.snapshot()));
                }
                let clock = t.clock.as_ref().ok_or("seat")?;
                let [a, b] = clock.remaining(t.board.side_to_move(), now);
                Ok(Ok(a
                    .min(b)
                    .clamp(Duration::from_millis(75), Duration::from_secs(10))))
            })
            .await;
        match outcome {
            Ok(Ok(delay)) => tokio::time::sleep(delay).await,
            Ok(Err(snapshot)) => {
                broadcast(io, snapshot).await;
                return;
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn player(id: &str) -> Player {
        Player {
            id: id.into(),
            name: id.into(),
            account: id.into(),
        }
    }
    fn sit(table: u64) -> Action {
        Action::Sit {
            table,
            slot: None,
            blitz: Some(Blitz::Fischer),
        }
    }
    #[test]
    fn accept_control_increment_legal_moves_only_and_reject_late_move() {
        let mut r = Room::default();
        r.act(player("a"), sit(0)).unwrap();
        assert!(r.tables[0].clock.as_ref().unwrap().since.is_none());
        assert_eq!(
            r.act(
                player("b"),
                Action::Sit {
                    table: 1,
                    slot: None,
                    blitz: None
                }
            ),
            Err("blitz")
        );
        r.act(player("b"), sit(1)).unwrap();
        let mv = |ply, uci: &str| Action::Move {
            table: 1,
            ply,
            uci: uci.into(),
        };
        let start = r.tables[0].clock.as_ref().unwrap().since.unwrap();
        assert_eq!(r.act(player("a"), mv(0, "e2e5")), Err("illegal"));
        assert_eq!(r.tables[0].clock.as_ref().unwrap().since, Some(start));
        r.act(player("a"), mv(0, "e2e4")).unwrap();
        let c = r.tables[0].clock.as_mut().unwrap();
        assert!(c.left[0] > Duration::from_secs(180));
        assert_eq!(c.left[1], Duration::from_secs(180));
        c.left[1] = Duration::ZERO;
        r.act(player("b"), mv(1, "e7e5")).unwrap();
        assert_eq!(r.tables[0].result, Some("blackTime"));
        assert_eq!(r.tables[0].ply, 1);
        assert!(r.tables[0].clock.as_ref().unwrap().since.is_none());
    }
    #[test]
    fn timeout_without_move_is_persisted_and_rated() {
        let dir = std::env::temp_dir().join(format!("ekza-blitz-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut r = Room {
            db: Some(League::open(&dir).unwrap()),
            ..Room::default()
        };
        r.act(player("a"), sit(0)).unwrap();
        r.act(player("b"), sit(1)).unwrap();
        for (i, uci) in ["e2e4", "e7e5", "g1f3", "b8c6"].iter().enumerate() {
            r.act(
                player(if i % 2 == 0 { "a" } else { "b" }),
                Action::Move {
                    table: 1,
                    ply: i as u32,
                    uci: uci.to_string(),
                },
            )
            .unwrap();
        }
        let t = &mut r.tables[0];
        let now = Instant::now() + Duration::from_secs(310);
        assert!(t.expired(now));
        t.finish(&mut r.db);
        assert_eq!(t.result, Some("whiteTime"));
        assert!(t.delta.unwrap() < 0);
        assert!(!t.expired(now));
        drop(r);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
