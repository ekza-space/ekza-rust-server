//! The public building experiment is confined to /space/1#world=3.
//! Personal drafts, shared links and the hall program never enter this store.
use super::{space_room_name, ClientsState, PresenceRoom, RoomStore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use socketioxide::extract::{AckSender, SocketRef, State, TryData};
use std::collections::BTreeMap;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};

const SPACE: u32 = 1;
const ROOM: PresenceRoom = PresenceRoom::World(SPACE, 3);
// Match the immutable Blank canvas seed and cell indices in orbit-isles/model.ts.
const SIDE: u16 = 33;
const LAYER: u16 = SIDE * SIDE;
const VOLUME: u16 = LAYER * 20;
const LIMIT: usize = 2048;
const MAX_REVISION: u64 = 9_007_199_254_740_991;

fn cell(id: u16) -> (i32, u16, i32) {
    (
        (id % SIDE) as i32 - 16,
        id / LAYER,
        (id / SIDE % SIDE) as i32 - 16,
    )
}

fn base(id: u16) -> u8 {
    let (x, y, z) = cell(id);
    if y != 3 || x.abs() > 10 || z.abs() > 10 {
        0
    } else if x == 0 && z == 5 {
        6
    } else if x.abs() == 10 || z.abs() == 10 {
        3
    } else {
        5
    }
}

fn editable(id: u16) -> bool {
    let (x, y, z) = cell(id);
    id < VOLUME && !(x.abs() <= 2 && z == 5 && (3..=6).contains(&y))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Board {
    version: u8,
    revision: u64,
    cells: BTreeMap<u16, u8>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    id: u16,
    from: u8,
    value: u8,
}

#[derive(Serialize)]
struct Patch {
    id: u16,
    value: u8,
    revision: u64,
}

impl Board {
    fn empty() -> Self {
        Self {
            version: 1,
            revision: 0,
            cells: BTreeMap::new(),
        }
    }

    fn valid(&self) -> bool {
        self.version == 1
            && self.revision <= MAX_REVISION
            && self.revision >= self.cells.len() as u64
            && self.cells.len() <= LIMIT
            && self
                .cells
                .iter()
                .all(|(&id, &v)| editable(id) && v <= 7 && v != base(id))
    }

    fn apply(&mut self, Edit { id, from, value }: Edit) -> Result<Patch, &'static str> {
        if !editable(id) || value > 7 || (from == 0) == (value == 0) {
            return Err("invalid_cell");
        }
        // Compare just this cell. Edits to unrelated cells can safely race.
        let seed = base(id);
        if self.cells.get(&id).copied().unwrap_or(seed) != from {
            return Err("conflict");
        }
        if self.revision == MAX_REVISION {
            return Err("storage");
        }
        if value == seed {
            self.cells.remove(&id);
        } else {
            if self.cells.len() >= LIMIT && !self.cells.contains_key(&id) {
                return Err("full");
            }
            self.cells.insert(id, value);
        }
        self.revision += 1;
        Ok(Patch {
            id,
            value,
            revision: self.revision,
        })
    }
}

pub(super) struct Sandbox {
    store: RoomStore,
    board: Mutex<Option<Board>>,
}

impl Sandbox {
    pub(super) fn new(store: RoomStore) -> Self {
        Self {
            store,
            board: Mutex::new(None),
        }
    }

    // This lock orders initial snapshots, disk commits and delta broadcasts.
    // Disk I/O never holds the global roster or a room program lock.
    async fn load(&self) -> Result<MappedMutexGuard<'_, Board>, &'static str> {
        let mut board = self.board.lock().await;
        if board.is_none() {
            *board = Some(match self.store.load::<Board>(SPACE).await {
                Ok(None) => Board::empty(),
                Ok(Some(saved)) if saved.valid() => saved,
                other => {
                    tracing::error!(error = ?other.err(), "unreadable sandbox, refusing to overwrite");
                    return Err("storage");
                }
            });
        }
        Ok(MutexGuard::map(board, |loaded| {
            loaded.as_mut().expect("initialized above")
        }))
    }

    async fn commit(&self, board: &mut Board, change: Edit) -> Result<Patch, &'static str> {
        let mut next = board.clone();
        let patch = next.apply(change)?;
        self.store.save(SPACE, &next).await.map_err(|err| {
            tracing::error!(?err, "failed to persist sandbox");
            "storage"
        })?;
        *board = next;
        Ok(patch)
    }
}

async fn authorize<'a>(state: &'a ClientsState, id: &str) -> Result<&'a Sandbox, &'static str> {
    let mut clients = state.inner.write().await;
    let player = clients.get_mut(id).ok_or("wrong_room")?;
    if player.room_id != Some(ROOM) {
        return Err("wrong_room");
    }
    if !player.sandbox_limits.try_take() {
        return Err("rate_limited");
    }
    state.sandbox.as_deref().ok_or("wrong_room")
}

fn reject(ack: AckSender, error: &str) {
    let _ = ack.send(&json!({ "error": error }));
}

pub(super) async fn sync(s: SocketRef, state: State<ClientsState>, ack: AckSender) {
    let id = s.id.to_string();
    let sandbox = match authorize(&state, &id).await {
        Ok(sandbox) => sandbox,
        Err(error) => return reject(ack, error),
    };
    match sandbox.load().await {
        Ok(board) => {
            let _ = ack.send(&*board);
        }
        Err(error) => reject(ack, error),
    }
}

pub(super) async fn edit(
    s: SocketRef,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(payload): TryData<Edit>,
) {
    let id = s.id.to_string();
    let sandbox = match authorize(&state, &id).await {
        Ok(sandbox) => sandbox,
        Err(error) => return reject(ack, error),
    };
    let Ok(change) = payload else {
        return reject(ack, "invalid_cell");
    };
    let mut board = match sandbox.load().await {
        Ok(board) => board,
        Err(error) => return reject(ack, error),
    };
    // The player could have left while waiting for another write.
    if state.room_of(&id).await != Some(ROOM) {
        return reject(ack, "wrong_room");
    }
    match sandbox.commit(&mut board, change).await {
        Ok(patch) => {
            if let Err(err) = s
                .to(space_room_name(ROOM))
                .emit("sandbox block", &patch)
                .await
            {
                tracing::warn!(?err, "could not deliver sandbox edit");
            }
            let _ = ack.send(&patch);
        }
        Err(error) => reject(ack, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(x: i32, y: u16, z: i32) -> u16 {
        y * LAYER + ((z + 16) as u16) * SIDE + (x + 16) as u16
    }
    fn block(id: u16) -> Edit {
        Edit {
            id,
            from: 0,
            value: 4,
        }
    }

    #[test]
    fn edits_are_cell_scoped_and_the_public_landing_always_stays_clear() {
        let mut board = Board::empty();
        for x in -2..=2 {
            for y in 3..=6 {
                assert!(!editable(id(x, y, 5)));
            }
        }
        assert_eq!(base(id(0, 3, 5)), 6);
        assert_eq!(base(id(-10, 3, 4)), 3);
        assert_eq!(base(id(-9, 3, 4)), 5);
        assert_eq!(base(id(11, 3, 4)), 0);
        let a = block(id(0, 4, 0));
        let b = block(id(1, 4, 0));
        for bad in [
            block(VOLUME),
            block(id(2, 4, 5)),
            Edit { value: 8, ..a },
            Edit { value: 0, ..a },
        ] {
            assert!(matches!(board.apply(bad), Err("invalid_cell")));
        }
        assert_eq!(board.apply(a).unwrap().revision, 1);
        assert_eq!(board.apply(b).unwrap().revision, 2);
        assert!(matches!(board.apply(a), Err("conflict")));
        assert!(matches!(
            board.apply(Edit {
                from: 2,
                value: 0,
                ..a
            }),
            Err("conflict")
        ));
        assert_eq!(
            board
                .apply(Edit {
                    from: 4,
                    value: 0,
                    ..a
                })
                .unwrap()
                .revision,
            3
        );
        assert_eq!(board.cells.len(), 1);
        assert!(board.valid());
    }

    #[test]
    fn full_world_can_still_be_mined_and_restored() {
        let mut board = Board::empty();
        for i in 0..LIMIT as u16 {
            board.apply(block(i)).unwrap();
        }
        assert!(matches!(board.apply(block(LIMIT as u16)), Err("full")));
        board
            .apply(Edit {
                id: 0,
                from: 4,
                value: 0,
            })
            .unwrap();
        let floor = id(1, 3, 0);
        board
            .apply(Edit {
                id: floor,
                from: 5,
                value: 0,
            })
            .unwrap();
        assert_eq!(board.cells.get(&floor), Some(&0));
        board
            .apply(Edit {
                id: floor,
                from: 0,
                value: 5,
            })
            .unwrap();
        assert_eq!(board.cells.len(), LIMIT - 1);
        assert!(board.valid());
    }

    #[tokio::test]
    async fn restart_preserves_holes_and_blocks_and_failed_saves_never_advance_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = RoomStore::open_sandboxes(dir.path()).await.unwrap();
        let sandbox = Sandbox::new(store.clone());
        let mut board = sandbox.load().await.unwrap();
        let placed = block(id(1, 4, 1));
        let hole = Edit {
            id: id(2, 3, 0),
            from: 5,
            value: 0,
        };
        sandbox.commit(&mut board, placed).await.unwrap();
        sandbox.commit(&mut board, hole).await.unwrap();
        tokio::fs::create_dir(dir.path().join("sandboxes/1.json.tmp"))
            .await
            .unwrap();
        assert!(matches!(
            sandbox.commit(&mut board, block(8)).await,
            Err("storage")
        ));
        assert_eq!(board.revision, 2);
        assert!(!board.cells.contains_key(&8));
        let restarted = Sandbox::new(store);
        let saved = restarted.load().await.unwrap();
        assert_eq!(saved.revision, 2);
        assert_eq!(saved.cells, BTreeMap::from([(placed.id, 4), (hole.id, 0)]));
        assert!(!dir.path().join("rooms/1.json").exists());
    }

    #[tokio::test]
    async fn damaged_or_incompatible_data_is_never_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(RoomStore::open_sandboxes(dir.path()).await.unwrap());
        let file = dir.path().join("sandboxes/1.json");
        for data in [
            "{bad",
            r#"{"version":2,"revision":0,"cells":{}}"#,
            r#"{"version":1,"revision":3,"cells":{"2":8}}"#,
        ] {
            tokio::fs::write(&file, data).await.unwrap();
            assert!(matches!(sandbox.load().await, Err("storage")));
            assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), data);
        }
        tokio::fs::write(&file, r#"{"version":1,"revision":3,"cells":{"2":4}}"#)
            .await
            .unwrap();
        assert_eq!(sandbox.load().await.unwrap().revision, 3);
    }
}
