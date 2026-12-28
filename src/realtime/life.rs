//! One ephemeral Conway field per Space server. Only the server advances time.
//! Clients may add a named pattern. No clear, arbitrary cells or clock controls.
use super::{space_room_name, ClientsState, PresenceRoom};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use socketioxide::{
    extract::{SocketRef, State, TryData},
    SocketIo,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{interval, MissedTickBehavior},
};

const ROOM: PresenceRoom = PresenceRoom::Academy("life");
const WIDTH: usize = 64;
const HEIGHT: usize = 48;
const SIZE: usize = WIDTH * HEIGHT;
const MAX_BATCH: usize = 12;
pub(super) type Inbox = Arc<Mutex<Vec<(String, Placement)>>>;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Pattern {
    Glider,
    Ship,
    Pulsar,
    Pentomino,
    Gun,
}

impl Pattern {
    fn rows(self) -> &'static [&'static str] {
        match self {
            Self::Glider => &[".O.", "..O", "OOO"],
            Self::Ship => &[".O..O", "O....", "O...O", "OOOO."],
            Self::Pentomino => &[".OO", "OO.", ".O."],
            Self::Pulsar => &[
                "..OOO...OOO..",
                "",
                "O....O.O....O",
                "O....O.O....O",
                "O....O.O....O",
                "..OOO...OOO..",
                "",
                "..OOO...OOO..",
                "O....O.O....O",
                "O....O.O....O",
                "O....O.O....O",
                "",
                "..OOO...OOO..",
            ],
            Self::Gun => &[
                "........................O",
                "......................O.O",
                "............OO......OO............OO",
                "...........O...O....OO............OO",
                "OO........O.....O...OO",
                "OO........O...O.OO....O.O",
                "..........O.....O.......O",
                "...........O...O",
                "............OO",
            ],
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    tool: Pattern,
    x: u8,
    z: u8,
    turns: u8,
}
impl Placement {
    fn valid(self) -> bool {
        self.x < WIDTH as u8 && self.z < HEIGHT as u8 && self.turns < 4
    }
}

pub(super) async fn place(
    s: SocketRef,
    State(state): State<ClientsState>,
    TryData(data): TryData<Placement>,
) {
    let Ok(input) = data else { return };
    if !input.valid() {
        return;
    }
    let id = s.id.to_string();
    let _membership = state.presence_transition.read().await;
    {
        let mut clients = state.inner.write().await;
        let Some(client) = clients.get_mut(&id) else {
            return;
        };
        if client.room_id != Some(ROOM) || !client.life_limits.try_take() {
            return;
        }
    }
    let mut queue = state.life.lock().await;
    if queue.len() < MAX_BATCH {
        queue.push((id, input));
    }
}

struct Field {
    cells: [i16; SIZE],
    generation: u64,
}
impl Field {
    fn empty() -> Self {
        Self {
            cells: [0; SIZE],
            generation: 0,
        }
    }
    fn seed() -> Self {
        use Pattern::*;
        let mut f = Self::empty();
        for (tool, x, z, turns) in [
            (Pulsar, 14, 14, 0),
            (Pulsar, 49, 33, 0),
            (Ship, 51, 6, 0),
            (Ship, 12, 41, 2),
            (Pentomino, 30, 22, 0),
            (Pentomino, 55, 17, 1),
            (Pentomino, 8, 30, 3),
        ] {
            f.stamp(Placement { tool, x, z, turns });
        }
        for k in 0..4 {
            f.stamp(Placement {
                tool: Glider,
                x: 24 + k * 5,
                z: 6,
                turns: 0,
            });
            f.stamp(Placement {
                tool: Glider,
                x: 40 - k * 5,
                z: 41,
                turns: 2,
            });
        }
        for (x, z) in [(33, 13), (23, 31)] {
            for (a, b) in [(1, 0), (3, 1), (0, 2), (1, 2), (4, 2), (5, 2), (6, 2)] {
                f.cells[(z + b) * WIDTH + x + a] = 1;
            }
        }
        f
    }
    fn stamp(&mut self, input: Placement) {
        let rows = input.tool.rows();
        let cx = (rows.iter().map(|r| r.len()).max().unwrap() / 2) as isize;
        for (z, row) in rows.iter().enumerate() {
            for (x, _) in row.bytes().enumerate().filter(|(_, b)| *b == b'O') {
                let (mut dx, mut dz) = (x as isize - cx, z as isize - (rows.len() / 2) as isize);
                for _ in 0..input.turns {
                    (dx, dz) = (-dz, dx);
                }
                let x = (input.x as isize + dx).rem_euclid(WIDTH as isize) as usize;
                let z = (input.z as isize + dz).rem_euclid(HEIGHT as isize) as usize;
                let age = &mut self.cells[z * WIDTH + x];
                *age = (*age).max(1);
            }
        }
    }
    fn step(&mut self) {
        let mut next = [0; SIZE];
        for (i, out) in next.iter_mut().enumerate() {
            let (x, z) = (i % WIDTH, i / WIDTH);
            let age = self.cells[i];
            let mut n = 0;
            for row in [(z + HEIGHT - 1) % HEIGHT, z, (z + 1) % HEIGHT] {
                for col in [(x + WIDTH - 1) % WIDTH, x, (x + 1) % WIDTH] {
                    let j = row * WIDTH + col;
                    n += usize::from(j != i && self.cells[j] > 0);
                }
            }
            *out = if n == 3 || (age > 0 && n == 2) {
                (age + 1).clamp(1, 247)
            } else if age > 0 {
                -8
            } else {
                (age + 1).min(0)
            };
        }
        self.cells = next;
        self.generation += 1;
    }
    // Complete frame, so joining and reconnecting need no replay. Only empty
    // runs use two bytes (0, length). 248..255 represent trails -8..-1.
    fn encode(&self) -> String {
        let mut bytes = Vec::with_capacity(SIZE);
        let mut rest = self.cells.as_slice();
        while let Some(&v) = rest.first() {
            if v != 0 {
                bytes.push(v as u8);
                rest = &rest[1..];
                continue;
            }
            let len = rest.iter().take(255).take_while(|&&v| v == 0).count();
            bytes.extend_from_slice(&[0, len as u8]);
            rest = &rest[len..];
        }
        STANDARD.encode(bytes)
    }
}

pub(super) fn start(io: SocketIo, state: ClientsState) {
    tokio::spawn(async move {
        let mut clock = interval(Duration::from_millis(250));
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut field = None;
        let mut idle = 0;
        loop {
            clock.tick().await;
            let _membership = state.presence_transition.read().await;
            let pending = std::mem::take(&mut *state.life.lock().await);
            let clients = state.inner.read().await;
            if !clients.values().any(|c| c.room_id == Some(ROOM)) {
                idle += 1;
                if idle >= 240 {
                    field = None;
                    idle = 0;
                }
                continue;
            }
            idle = 0;
            let f = field.get_or_insert_with(Field::seed);
            let mut drops = Vec::new();
            for (id, input) in pending {
                let Some(c) = clients.get(&id).filter(|c| c.room_id == Some(ROOM)) else {
                    continue;
                };
                f.stamp(input);
                drops.push(serde_json::json!({"by":c.info.nickname,"x":input.x,"z":input.z,"tool":input.tool}));
            }
            drop(clients);
            let frame =
                serde_json::json!({"generation":f.generation,"cells":f.encode(),"drops":drops});
            if let Err(e) = io
                .within(space_room_name(ROOM))
                .emit("life frame", &frame)
                .await
            {
                tracing::warn!(?e, "life broadcast failed");
            }
            drop(_membership);
            f.step();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_bounded_patterns() {
        assert!(!Placement {
            tool: Pattern::Ship,
            x: 64,
            z: 0,
            turns: 2
        }
        .valid());
        assert!(!Placement {
            tool: Pattern::Gun,
            x: 0,
            z: 48,
            turns: 1
        }
        .valid());
        assert!(!Placement {
            tool: Pattern::Glider,
            x: 0,
            z: 0,
            turns: 4
        }
        .valid());
        assert!(
            serde_json::from_str::<Placement>(r#"{"tool":"clear","x":1,"z":2,"turns":0}"#).is_err()
        );
    }
    #[test]
    fn glider_wraps_and_trails_are_dead() {
        let mut f = Field::empty();
        f.stamp(Placement {
            tool: Pattern::Glider,
            x: 63,
            z: 47,
            turns: 0,
        });
        for _ in 0..4 {
            f.step()
        }
        let mut expected = Field::empty();
        expected.stamp(Placement {
            tool: Pattern::Glider,
            x: 0,
            z: 0,
            turns: 0,
        });
        assert_eq!(f.cells.map(|v| v > 0), expected.cells.map(|v| v > 0));
        assert!(f.cells.iter().any(|v| *v < 0));
    }
}
