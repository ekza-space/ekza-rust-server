//! Editors upload one GLB at a time, in acknowledged chunks below the
//! Socket.IO payload cap. The room document contains only a stable reference.
use super::{ClientsState, Limit, PresenceRoom};
use axum::{
    extract::{Path, State as HttpState},
    http::{header, StatusCode},
    response::IntoResponse,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use socketioxide::extract::{AckSender, SocketRef, State, TryData};
use std::sync::Arc;
use tokio::sync::Mutex;

const FILE_LIMIT: usize = 16 * 1024 * 1024;
const ROOM_LIMIT: usize = 64 * 1024 * 1024;
const CHUNK: usize = 120 * 1024;

#[derive(Clone)]
pub(super) struct Assets(pub String);
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    room_id: String,
    offset: usize,
    total: usize,
    data: String,
}
struct Upload {
    room: u32,
    total: usize,
    wallet: solana_pubkey::Pubkey,
    bytes: Vec<u8>,
}

pub(super) fn listen(s: &SocketRef) {
    let pending = Arc::new(Mutex::new(None));
    s.on(
        "room asset",
        move |s: SocketRef,
              State(state): State<ClientsState>,
              State(assets): State<Assets>,
              TryData(chunk): TryData<Chunk>,
              ack: AckSender| {
            let pending = pending.clone();
            async move {
                let result = match chunk {
                    Ok(chunk) => receive(&s.id.to_string(), &state, &assets, &pending, chunk).await,
                    Err(_) => Err("invalid"),
                };
                let _ = ack.send(&match result {
                    Ok(hash) => json!({"ok":true,"hash":hash}),
                    Err(error) => json!({"error":error}),
                });
            }
        },
    );
}

async fn receive(
    id: &str,
    state: &ClientsState,
    assets: &Assets,
    pending: &Mutex<Option<Upload>>,
    chunk: Chunk,
) -> Result<Option<String>, &'static str> {
    let mut slot = pending.try_lock().map_err(|_| "busy")?;
    let room = state
        .parse_room_id(&chunk.room_id)
        .await
        .map_err(|_| "invalid")?;
    if state.room_of(id).await != Some(PresenceRoom::Space(room)) {
        return Err("forbidden");
    }
    let wallet = state.wallet_of(id).await.ok_or("forbidden")?;
    if chunk.total > FILE_LIMIT || chunk.offset >= chunk.total || chunk.data.len() > CHUNK * 4 / 3 {
        return Err("invalid");
    }
    let bytes = STANDARD.decode(&chunk.data).map_err(|_| "invalid")?;
    if bytes.len() != CHUNK.min(chunk.total - chunk.offset) {
        return Err("invalid");
    }
    let complete = chunk.offset + bytes.len() == chunk.total;
    if chunk.offset == 0 && !state.allow(id, Limit::RoomUpdates).await {
        return Err("rate");
    }
    if (chunk.offset == 0 || complete)
        && !state
            .access_for(room, &wallet)
            .await
            .is_ok_and(|a| a.can_edit)
    {
        return Err("forbidden");
    }
    if chunk.offset == 0 {
        *slot = Some(Upload {
            room,
            total: chunk.total,
            wallet,
            bytes: Vec::new(),
        });
    }
    let upload = slot.as_mut().ok_or("restart")?;
    if upload.room != room
        || upload.wallet != wallet
        || upload.total != chunk.total
        || upload.bytes.len() != chunk.offset
    {
        return Err("restart");
    }
    upload.bytes.extend_from_slice(&bytes);
    if !complete {
        return Ok(None);
    }
    let upload = slot.take().ok_or("restart")?;
    let assets = assets.clone();
    tokio::task::spawn_blocking(move || {
        if !valid_glb(&upload.bytes) {
            return Err("invalid");
        }
        assets
            .store(room, &upload.bytes)
            .map_err(|_| "storage")?
            .ok_or("quota")
            .map(Some)
    })
    .await
    .map_err(|_| "storage")?
}

fn valid_glb(data: &[u8]) -> bool {
    let word = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap()) as usize;
    if data.len() < 28
        || data.len() > FILE_LIMIT
        || &data[..4] != b"glTF"
        || word(4) != 2
        || word(8) != data.len()
        || &data[16..20] != b"JSON"
        || word(12) > data.len() - 28
        || word(12) % 4 != 0
    {
        return false;
    }
    let end = 20 + word(12);
    if &data[end + 4..end + 8] != b"BIN\0"
        || word(end) != data.len() - end - 8
        || word(end) % 4 != 0
    {
        return false;
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&data[20..end]) else {
        return false;
    };
    doc["asset"]["version"] == "2.0"
        && doc["meshes"].as_array().is_some_and(|m| !m.is_empty())
        && doc["buffers"].as_array().is_some_and(|buffers| {
            buffers.len() == 1
                && buffers[0].get("uri").is_none()
                && buffers[0]["byteLength"].as_u64().is_some_and(|size| {
                    size > 0 && size <= word(end) as u64 && word(end) as u64 - size <= 3
                })
        })
        && doc.get("images").is_none_or(|images| {
            images.as_array().is_some_and(|list| {
                list.iter()
                    .all(|image| image.get("uri").is_none() && image["bufferView"].is_u64())
            })
        })
}

pub(super) fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
}

impl Assets {
    fn path(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.0).join("room-assets.sqlite3")
    }
    fn store(&self, room: u32, bytes: &[u8]) -> rusqlite::Result<Option<String>> {
        let mut db = Connection::open(self.path())?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS models(room INTEGER NOT NULL, hash TEXT NOT NULL, data BLOB NOT NULL, PRIMARY KEY(room,hash))")?;
        let hash = format!("{:x}", Sha256::digest(bytes));
        let (size, count): (usize, usize) = tx.query_row(
            "SELECT COALESCE(SUM(length(data)),0),count(*) FROM models WHERE room=?1 AND hash<>?2",
            params![room, hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if size + bytes.len() > ROOM_LIMIT || count >= 200 {
            return Ok(None);
        }
        tx.execute(
            "INSERT OR IGNORE INTO models VALUES(?1,?2,?3)",
            params![room, hash, bytes],
        )?;
        tx.commit()?;
        Ok(Some(hash))
    }
    fn read(&self, room: u32, hash: &str) -> rusqlite::Result<Vec<u8>> {
        Connection::open_with_flags(self.path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .query_row(
                "SELECT data FROM models WHERE room=?1 AND hash=?2",
                params![room, hash],
                |r| r.get(0),
            )
    }
}

pub(crate) async fn download(
    HttpState(state): HttpState<crate::state::AppState>,
    Path((room, hash)): Path<(u32, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    if state.config.guest_rooms.is_some() || !valid_hash(&hash) {
        return Err(StatusCode::NOT_FOUND);
    }
    let assets = Assets(state.config.data_dir.clone());
    let bytes = tokio::task::spawn_blocking(move || assets.read(room, &hash))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [
            (header::CONTENT_TYPE, "model/gltf-binary"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    ))
}

impl Assets {
    pub(super) async fn contains_all(
        &self,
        room: u32,
        program: &super::validate::RoomProgramState,
    ) -> bool {
        let hashes: std::collections::HashSet<_> = program
            .objects
            .iter()
            .filter_map(|obj| {
                obj.model_data_url
                    .as_deref()?
                    .strip_prefix("ekza:asset:")
                    .map(str::to_owned)
            })
            .collect();
        if hashes.is_empty() {
            return true;
        }
        let path = self.path();
        tokio::task::spawn_blocking(move || {
            let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut query = db.prepare("SELECT 1 FROM models WHERE room=?1 AND hash=?2")?;
            for hash in hashes {
                if !query.exists(params![room, hash])? {
                    return Ok(false);
                }
            }
            Ok::<bool, rusqlite::Error>(true)
        })
        .await
        .is_ok_and(|v| matches!(v, Ok(true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn glb(extra: &str) -> Vec<u8> {
        let mut json=format!(r#"{{"asset":{{"version":"2.0"}},"meshes":[{{}}],"buffers":[{{"byteLength":4}}]{extra}}}"#).into_bytes();
        json.resize(json.len().next_multiple_of(4), b' ');
        let mut bytes = b"glTF\x02\0\0\0".to_vec();
        bytes.extend(((json.len() + 32) as u32).to_le_bytes());
        bytes.extend((json.len() as u32).to_le_bytes());
        bytes.extend(b"JSON");
        bytes.extend(json);
        bytes.extend(b"\x04\0\0\0BIN\0abcd");
        bytes
    }
    #[test]
    fn only_embedded_glb() {
        let bytes = glb("");
        assert!(valid_glb(&bytes));
        for n in 0..bytes.len() {
            assert!(!valid_glb(&bytes[..n]))
        }
        assert!(!valid_glb(&glb(
            r#","images":[{"uri":"https://example.org/a.png"}]"#
        )));
        let mut invalid = bytes;
        invalid[12..16].fill(255);
        assert!(!valid_glb(&invalid));
    }
    #[test]
    fn deduplicated_room_scoped_storage() {
        let dir = tempfile::tempdir().unwrap();
        let db = Assets(dir.path().to_string_lossy().to_string());
        let bytes = glb("");
        let hash = db.store(3, &bytes).unwrap().unwrap();
        assert!(valid_hash(&hash));
        assert_eq!(db.store(3, &bytes).unwrap().unwrap(), hash);
        assert_eq!(db.read(3, &hash).unwrap(), bytes);
        assert!(db.read(2, &hash).is_err());
        let conn = Connection::open(db.path()).unwrap();
        conn.execute(
            "INSERT INTO models VALUES (3,'other',zeroblob(?1))",
            [ROOM_LIMIT - bytes.len()],
        )
        .unwrap();
        assert!(db.store(3, b"extra").unwrap().is_none());
        assert_eq!(db.store(3, &bytes).unwrap().unwrap(), hash);
    }
}
