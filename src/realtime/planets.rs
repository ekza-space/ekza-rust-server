//! Free, expiring demo studios. These IDs are not Solana space IDs.
//! The browser's private rental key must never enter a roster, URL or broadcast.
use super::{now_millis, space_room_name, ClientsState, PresenceRoom, RoomStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use socketioxide::extract::{AckSender, SocketRef, State, TryData};
use std::sync::Arc;
use tokio::sync::Mutex;

const COUNT: u8 = 12;
const HOUR: u64 = 3_600_000;
const MAX_POINTS: usize = 8192;

pub(super) fn valid_id(id: u8) -> bool {
    (1..=COUNT).contains(&id)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stroke {
    color: u8,
    width: u8,
    points: Vec<[u16; 2]>,
}

pub(super) fn valid_art(lines: &[Stroke]) -> bool {
    lines.len() <= 256
        && lines.iter().map(|s| s.points.len()).sum::<usize>() <= MAX_POINTS
        && lines.iter().all(|s| {
            s.color <= 11
                && (2..=48).contains(&s.width)
                && !s.points.is_empty()
                && s.points.iter().all(|[x, y]| *x <= 960 && *y <= 540)
        })
}

fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

// Positions are quarter units. Keep the mural, deck edge and entry row clear.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    pub(super) prop: String,
    x: i8,
    z: i8,
    turn: u8,
}
pub(super) fn valid_layout(layout: &[Placement]) -> bool {
    layout.len() <= 18
        && layout.iter().all(|item| {
            (-32..=32).contains(&item.x)
                && (-14..=7).contains(&item.z)
                && item.turn < 8
                && super::props::valid(&item.prop)
        })
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
struct Studio {
    key: String,
    until: u64,
    revision: u64,
    strokes: Vec<Stroke>,
    #[serde(default)]
    layout: Vec<Placement>,
}

impl Studio {
    fn valid(&self) -> bool {
        self.revision < (1u64 << 53)
            && valid_art(&self.strokes)
            && valid_layout(&self.layout)
            && if self.until == 0 {
                self.key.is_empty() && self.strokes.is_empty() && self.layout.is_empty()
            } else {
                valid_key(&self.key)
            }
    }

    fn status(&self, id: u8, key: &str) -> Value {
        json!({"id":id,"until":self.until,"mine":self.until != 0 && self.key==key,"revision":self.revision})
    }

    fn clear(&self) -> Self {
        Self {
            revision: self.revision + 1,
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Op {
    List,
    Open {
        id: u8,
    },
    Rent {
        id: u8,
    },
    Paint {
        id: u8,
        revision: u64,
        strokes: Vec<Stroke>,
    },
    Furnish {
        id: u8,
        revision: u64,
        layout: Vec<Placement>,
    },
    Release {
        id: u8,
        revision: u64,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    key: String,
    action: Op,
}

type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Studios {
    store: RoomStore,
    // Serialize competing claims, including one browser racing for two planets.
    rooms: Mutex<Option<Vec<Studio>>>,
}

impl Studios {
    pub(super) fn start(store: RoomStore) -> Arc<Self> {
        let studios = Arc::new(Self {
            store,
            rooms: Mutex::new(None),
        });
        let weak = Arc::downgrade(&studios);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let Some(studios) = weak.upgrade() else { break };
                // Also remove expired art when nobody is visiting.
                if studios.expire().await.is_err() {
                    tracing::warn!("could not expire planet rentals");
                }
            }
        });
        studios
    }

    async fn load(&self, guard: &mut Option<Vec<Studio>>) -> Result<()> {
        if guard.is_some() {
            return Ok(());
        }
        let mut loaded = Vec::new();
        for id in 1..=COUNT {
            let room = self
                .store
                .load::<Studio>(id.into())
                .await
                .map_err(|_| "storage")?
                .unwrap_or_default();
            if !room.valid() {
                return Err("storage");
            }
            loaded.push(room);
        }
        *guard = Some(loaded);
        Ok(())
    }

    async fn expire(&self) -> Result<()> {
        let mut guard = self.rooms.lock().await;
        self.load(&mut guard).await?;
        self.prune(guard.as_mut().unwrap(), now_millis()).await
    }

    async fn prune(&self, rooms: &mut [Studio], now: u64) -> Result<()> {
        for (index, room) in rooms.iter_mut().enumerate() {
            if room.until > 0 && room.until <= now {
                let empty = room.clear();
                self.store
                    .save(index as u32 + 1, &empty)
                    .await
                    .map_err(|_| "storage")?;
                *room = empty;
            }
        }
        Ok(())
    }

    async fn apply(
        &self,
        key: &str,
        action: Op,
        membership: Option<PresenceRoom>,
        now: u64,
    ) -> Result<(Value, Option<u8>)> {
        if !valid_key(key) {
            return Err("invalid_key");
        }
        let mut guard = self.rooms.lock().await;
        self.load(&mut guard).await?;
        let rooms = guard.as_mut().unwrap();
        self.prune(rooms, now).await?;
        let id = match &action {
            Op::List => {
                let list: Vec<_> = rooms
                    .iter()
                    .enumerate()
                    .map(|(i, s)| s.status(i as u8 + 1, key))
                    .collect();
                return Ok((json!({"now":now,"rooms":list}), None));
            }
            Op::Rent { id }
            | Op::Open { id }
            | Op::Paint { id, .. }
            | Op::Furnish { id, .. }
            | Op::Release { id, .. } => *id,
        };
        if !valid_id(id) {
            return Err("invalid_room");
        }
        let index = usize::from(id - 1);
        let current = &rooms[index];
        let mine = current.until > now && current.key == key;
        if !matches!(action, Op::Rent { .. }) && membership != Some(PresenceRoom::Planet(id)) {
            return Err("wrong_room");
        }
        let next = match action {
            Op::Rent { .. } if !mine => {
                if current.until > now {
                    return Err("taken");
                }
                if rooms.iter().any(|s| s.key == key) {
                    return Err("one_room");
                }
                Some(Studio {
                    key: key.into(),
                    until: now + HOUR,
                    revision: current.revision + 1,
                    strokes: vec![],
                    layout: vec![],
                })
            }
            Op::Paint {
                revision, strokes, ..
            } => {
                if !mine {
                    return Err("not_renter");
                }
                if current.revision != revision {
                    return Err("conflict");
                }
                if !valid_art(&strokes) {
                    return Err("invalid_art");
                }
                Some(Studio {
                    key: key.into(),
                    until: current.until,
                    revision: revision + 1,
                    strokes,
                    layout: current.layout.clone(),
                })
            }
            Op::Furnish {
                revision, layout, ..
            } => {
                if !mine {
                    return Err("not_renter");
                }
                if current.revision != revision {
                    return Err("conflict");
                }
                if !valid_layout(&layout) {
                    return Err("invalid_layout");
                }
                Some(Studio {
                    layout,
                    revision: revision + 1,
                    ..current.clone()
                })
            }
            Op::Release { revision, .. } => {
                if !mine {
                    return Err("not_renter");
                }
                if current.revision != revision {
                    return Err("conflict");
                }
                Some(current.clear())
            }
            Op::Open { .. } | Op::Rent { .. } => None,
            Op::List => unreachable!(),
        };
        let changed = next.is_some();
        if let Some(next) = next {
            self.store
                .save(id.into(), &next)
                .await
                .map_err(|_| "storage")?;
            rooms[index] = next;
        }
        let room = &rooms[index];
        Ok((
            json!({"now":now, "room":room.status(id,key), "strokes":room.strokes,"layout":room.layout}),
            changed.then_some(id),
        ))
    }
}

pub(super) async fn handle(
    s: SocketRef,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(input): TryData<Request>,
) {
    let Some(studios) = &state.planets else {
        return;
    };
    let Ok(input) = input else {
        let _ = ack.send(&json!({"error":"invalid_request"}));
        return;
    };
    let membership = {
        let mut clients = state.inner.write().await;
        let Some(player) = clients.get_mut(&s.id.to_string()) else {
            return;
        };
        if !player.planet_limits.try_take() {
            let _ = ack.send(&json!({"error":"rate_limited"}));
            return;
        }
        player.room_id
    };
    if let Op::Furnish { id, layout, .. } = &input.action {
        if membership != Some(PresenceRoom::Planet(*id)) || !valid_layout(layout) {
            let _ = ack.send(&json!({"error":"invalid_layout"}));
            return;
        }
        let socket = s.id.to_string();
        if !super::props::allow(
            &state,
            &socket,
            layout.iter().map(|v| v.prop.as_str()).collect(),
        )
        .await
        {
            let _ = ack.send(&json!({"error":"license_required"}));
            return;
        }
        if state.room_of(&socket).await != membership {
            let _ = ack.send(&json!({"error":"wrong_room"}));
            return;
        }
    }
    match studios
        .apply(&input.key, input.action, membership, now_millis())
        .await
    {
        Ok((response, changed)) => {
            let _ = ack.send(&response);
            if let Some(id) = changed {
                // Send only an invalidation. Each client gets its own permission from open.
                let _ = s
                    .to(space_room_name(PresenceRoom::Planet(id)))
                    .emit("planet changed", &id)
                    .await;
            }
        }
        Err(error) => {
            let _ = ack.send(&json!({"error":error}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const IN_ROOM: Option<PresenceRoom> = Some(PresenceRoom::Planet(1));
    fn paint(revision: u64) -> Op {
        Op::Paint {
            id: 1,
            revision,
            strokes: vec![Stroke {
                color: 2,
                width: 8,
                points: vec![[2, 3], [4, 5]],
            }],
        }
    }

    #[tokio::test]
    async fn competing_claims_have_one_winner_and_never_leak_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let rooms = Studios::start(RoomStore::open_planets(tmp.path()).await.unwrap());
        let (first, second) = tokio::join!(
            rooms.apply(ALICE, Op::Rent { id: 1 }, None, 1),
            rooms.apply(BOB, Op::Rent { id: 1 }, None, 1)
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let (owner, guest) = if first.is_ok() {
            (ALICE, BOB)
        } else {
            (BOB, ALICE)
        };
        let listing = rooms.apply(guest, Op::List, None, 2).await.unwrap().0;
        assert_eq!(listing["rooms"][0]["mine"], false);
        assert!(!listing.to_string().contains(owner));
        assert_eq!(
            rooms
                .apply(guest, Op::Rent { id: 1 }, None, 3)
                .await
                .unwrap_err(),
            "taken"
        );
        assert_eq!(
            rooms
                .apply(owner, Op::Rent { id: 2 }, None, 3)
                .await
                .unwrap_err(),
            "one_room"
        );
        let resumed = rooms
            .apply(owner, Op::Rent { id: 1 }, None, 4)
            .await
            .unwrap()
            .0;
        assert_eq!(resumed["room"]["until"], 1 + HOUR);
        assert!(!resumed.to_string().contains(owner));
        assert_eq!(
            rooms
                .apply(owner, paint(1), Some(PresenceRoom::Space(1)), 5)
                .await
                .unwrap_err(),
            "wrong_room"
        );
        assert_eq!(
            rooms.apply(guest, paint(1), IN_ROOM, 5).await.unwrap_err(),
            "not_renter"
        );
        assert_eq!(
            rooms
                .apply(guest, Op::Release { id: 1, revision: 1 }, IN_ROOM, 5)
                .await
                .unwrap_err(),
            "not_renter"
        );
    }

    #[tokio::test]
    async fn restart_expiry_and_reuse_keep_old_writers_out() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RoomStore::open_planets(tmp.path()).await.unwrap();
        {
            let rooms = Studios::start(store.clone());
            rooms
                .apply(ALICE, Op::Rent { id: 1 }, None, 10)
                .await
                .unwrap();
            rooms.apply(ALICE, paint(1), IN_ROOM, 11).await.unwrap();
            assert_eq!(
                rooms.apply(ALICE, paint(1), IN_ROOM, 12).await.unwrap_err(),
                "conflict"
            );
        }
        let rooms = Studios::start(store);
        let read = rooms
            .apply(BOB, Op::Open { id: 1 }, IN_ROOM, 100)
            .await
            .unwrap()
            .0;
        assert_eq!(read["strokes"][0]["color"], 2);
        assert!(!read.to_string().contains(ALICE));
        assert_eq!(
            rooms
                .apply(ALICE, paint(2), IN_ROOM, 10 + HOUR)
                .await
                .unwrap_err(),
            "not_renter"
        );
        let free = rooms
            .apply(BOB, Op::Open { id: 1 }, IN_ROOM, 10 + HOUR)
            .await
            .unwrap()
            .0;
        assert_eq!(free["strokes"], json!([]));
        assert_eq!(free["room"]["until"], 0);
        let rented = rooms
            .apply(BOB, Op::Rent { id: 1 }, None, 11 + HOUR)
            .await
            .unwrap()
            .0;
        assert_eq!(rented["room"]["revision"], 4);
        assert_eq!(
            rooms
                .apply(ALICE, paint(2), IN_ROOM, 12 + HOUR)
                .await
                .unwrap_err(),
            "not_renter"
        );
        rooms
            .apply(BOB, Op::Release { id: 1, revision: 4 }, IN_ROOM, 13 + HOUR)
            .await
            .unwrap();
        assert!(rooms
            .apply(BOB, Op::Rent { id: 2 }, None, 14 + HOUR)
            .await
            .is_ok());
    }

    #[test]
    fn only_canonical_rooms_and_bounded_strokes_are_valid() {
        assert_eq!(
            PresenceRoom::parse("1/planet/12"),
            Some(PresenceRoom::Planet(12))
        );
        for invalid in [
            "1/planet/0",
            "1/planet/01",
            "1/planet/13",
            "2/planet/1",
            "1/planet/1:pose",
        ] {
            assert_eq!(PresenceRoom::parse(invalid), None);
        }
        let valid = Stroke {
            color: 11,
            width: 48,
            points: vec![[0, 0], [960, 540]],
        };
        assert!(valid_art(std::slice::from_ref(&valid)));
        assert!(!valid_art(&vec![valid.clone(); 257]));
        assert!(!valid_art(&[Stroke {
            color: 12,
            ..valid.clone()
        }]));
        assert!(!valid_art(&[Stroke {
            width: 1,
            ..valid.clone()
        }]));
        assert!(!valid_art(&[Stroke {
            points: vec![[1, 1]; MAX_POINTS + 1],
            ..valid.clone()
        }]));
        assert!(!valid_art(&[Stroke {
            points: vec![[961, 0]],
            ..valid
        }]));
    }
}
