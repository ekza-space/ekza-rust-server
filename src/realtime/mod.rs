//! Socket.IO realtime: presence, chat, movement and per-space room state.
//!
//! Trust model
//! - Wallet identity is proven by a server nonce (`auth`). Ekza account identity
//!   uses separately consented Registry space-session tokens (`ekza request`).
//!   Numbered rooms require wallet permissions to edit. A personal Home
//!   has a separate invitation for visiting and Registry ownership for writes.
//! - Room ids are space ids `1..=Config.total_spaces` read from the chain.
//! - Room state writes require the caller to be the current NFT holder, an
//!   on-chain editor, or a configured moderator — resolved via RPC and cached.
//! - Writes are optimistic-concurrency: the client echoes the `serverRevision`
//!   it last saw; a mismatch is rejected with the current state.
//! - Every applied room state write is persisted before it is broadcast.
//! - Ranked chess has durable games. Towers and museum screenings are ephemeral.

pub(crate) mod assets;
mod chess;
pub mod compute_devices;
mod duel;
pub(crate) mod education;
mod ekza;
mod friends;
mod guest;
mod guide;
mod homes;
mod life;
mod piano;
mod planets;
mod props;
mod sandbox;
mod study;
mod teacher;
mod validate;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use socketioxide::extract::{AckSender, SocketRef, State, TryData};
use socketioxide::handler::ConnectHandler;
use socketioxide::socket::Sid;
use socketioxide::{layer::SocketIoLayer, SocketIo};
use solana_pubkey::Pubkey;
use tokio::sync::RwLock;
use tokio::time::{interval, Duration};

use crate::auth;
use crate::chain::{ChainClient, ChainError};
use crate::config::Config;
use crate::limits::ClientLimits;
use crate::store::RoomStore;

pub use validate::{validate_room_state, RoomAssetInstance, RoomProgramState, ValidationError};

/// Payload budget for socket.io (applies to the polling transport; websocket
/// frames are bounded by [`validate`] limits after decode).
pub const MAX_PAYLOAD_BYTES: u64 = 256 * 1024;
const WORLD_BOUND_XZ: f32 = 2_000.0;
const WORLD_BOUND_Y: f32 = 500.0;
const MAX_CHAT_LEN: usize = 500;
const MAX_NICKNAME_LEN: usize = 32;
const MAX_AVATAR_LEN: usize = 512;
const MAX_PRESENCE_TOKEN_LEN: usize = 128;
const MIN_AVATAR_HEIGHT_SCALE: f32 = 0.5;
const MAX_AVATAR_HEIGHT_SCALE: f32 = 2.0;

// ------------------------------------------------------------------- state

#[derive(Clone)]
struct ClientsState {
    inner: Arc<RwLock<HashMap<String, ClientRecord>>>,
    /// Serializes logical presence changes with Socket.IO adapter membership.
    presence_transition: Arc<RwLock<()>>,
    room_programs: Arc<RwLock<HashMap<u32, RoomProgramRecord>>>,
    chain: ChainClient,
    store: RoomStore,
    sandbox: Option<Arc<sandbox::Sandbox>>,
    life: life::Inbox,
    planets: Option<Arc<planets::Studios>>,
    homes: Option<homes::Homes>,
    invitations: Arc<std::sync::Mutex<friends::Games>>,
    moderators: Arc<Vec<Pubkey>>,
    profiles: ekza::Profiles,
    registry: ekza::Registry,
    guide: Option<Arc<guide::Bridge>>,
    guest_rooms: Option<Arc<BTreeMap<u32, u64>>>,
}

/// A world has its own roster and movement stream. Only the main space
/// participates in room programs and ownership checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresenceRoom {
    Space(u32),
    World(u32, u8),
    Planet(u8),
    Home(u128),
    Academy(&'static str),
}

impl PresenceRoom {
    fn parse(raw: &str) -> Option<Self> {
        if let Some(room) = raw.strip_prefix("1/academy/") {
            return [
                "math", "piano", "chess", "museum", "agora", "compute", "garden", "life",
            ]
            .into_iter()
            .find(|key| *key == room)
            .map(Self::Academy);
        }
        if let Some(invite) = raw.strip_prefix("1/home/") {
            return homes::parse_invite(invite).map(Self::Home);
        }
        if let Some(number) = raw.strip_prefix("1/planet/") {
            let id = number.parse::<u8>().ok()?;
            return (planets::valid_id(id) && number == id.to_string()).then_some(Self::Planet(id));
        }
        let (base, slot) = match raw.split_once("/world/") {
            Some((base, slot @ ("1" | "2" | "3"))) => (base, Some(slot.parse().ok()?)),
            Some(_) => return None,
            None => (raw, None),
        };
        let id = base.trim().parse::<u32>().ok()?;
        if id == 0 {
            return None;
        }
        match slot {
            Some(slot) if base == id.to_string() => Some(Self::World(id, slot)),
            Some(_) => None,
            None => Some(Self::Space(id)),
        }
    }
}

impl std::fmt::Display for PresenceRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Space(id) => write!(f, "{id}"),
            Self::World(id, slot) => write!(f, "{id}/world/{slot}"),
            Self::Planet(id) => write!(f, "1/planet/{id}"),
            Self::Home(id) => write!(f, "1/home/{id:032x}"),
            Self::Academy(room) => write!(f, "1/academy/{room}"),
        }
    }
}

struct ClientRecord {
    info: ClientInfo,
    /// Private presence handle for reconnects. Space creates one per tab.
    /// It is deliberately never included in outbound presence payloads.
    presence_token: Option<String>,
    motion: Option<Motion>,
    room_id: Option<PresenceRoom>,
    // A home has one shared movement channel but two separate admission paths.
    // The guest capability must only be echoed to the socket that supplied it.
    home_invite: Option<u128>,
    latest_claim_id: u64,
    last_client_move_seq: u64,
    server_move_seq: u64,
    wallet: Option<Pubkey>,
    nonce: String,
    limits: ClientLimits,
    ekza: ekza::AccountState,
    ekza_limits: crate::limits::TokenBucket,
    wardrobe_limits: crate::limits::TokenBucket,
    sandbox_limits: crate::limits::TokenBucket,
    planet_limits: crate::limits::TokenBucket,
    home_limits: crate::limits::TokenBucket,
    friend_limits: crate::limits::TokenBucket,
    life_limits: crate::limits::TokenBucket,
    study_limits: crate::limits::TokenBucket,
    piano: piano::Stream,
}

impl ClientRecord {
    fn wire_address(&self, room: PresenceRoom) -> String {
        match (room, self.home_invite) {
            (PresenceRoom::Home(_), Some(invite)) => format!("1/home/{invite:032x}"),
            (PresenceRoom::Home(channel), None) => format!("1/visit/{channel:032x}"),
            _ => room.to_string(),
        }
    }

    fn new() -> Self {
        Self {
            info: ClientInfo::default(),
            presence_token: None,
            motion: None,
            room_id: None,
            home_invite: None,
            latest_claim_id: 0,
            last_client_move_seq: 0,
            server_move_seq: 0,
            wallet: None,
            nonce: auth::new_nonce(),
            limits: ClientLimits::default(),
            ekza: ekza::AccountState::default(),
            ekza_limits: crate::limits::TokenBucket::new(8, 1.0),
            wardrobe_limits: crate::limits::TokenBucket::new(3, 1.0),
            sandbox_limits: crate::limits::TokenBucket::new(16, 8.0),
            life_limits: crate::limits::TokenBucket::new(4, 2.0),
            study_limits: crate::limits::TokenBucket::new(8, 4.0),
            piano: Default::default(),
            planet_limits: crate::limits::TokenBucket::new(12, 3.0),
            home_limits: crate::limits::TokenBucket::new(8, 1.0),
            friend_limits: crate::limits::TokenBucket::new(10, 1.0),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct RoomProgramRecord {
    state: RoomProgramState,
    revision: u64,
    #[serde(default)]
    updated_by: Option<String>,
    #[serde(default)]
    updated_at_ms: u64,
}

enum RoomUpdateError {
    Unavailable(RoomErrorCode),
    Rejected(RoomProgramRecord, RoomErrorCode),
}

#[derive(Clone)]
struct Motion {
    target: [f32; 3],
    speed: f32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    study: Option<study::Board>,
    #[serde(skip_serializing_if = "Option::is_none")]
    piano: Option<piano::Stage>,
    pub position: Vec<f32>,
    pub rotation: f32,
    pub avatar: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_height_scale: Option<f32>,
    pub nickname: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet: Option<String>,
}

impl Default for ClientInfo {
    fn default() -> Self {
        Self {
            study: None,
            piano: None,
            position: vec![0.0, 0.0, 0.0],
            rotation: 0.0,
            avatar: String::new(),
            avatar_height_scale: None,
            nickname: String::new(),
            wallet: None,
        }
    }
}

enum Limit {
    Chat,
    Moves,
    RoomUpdates,
    Auth,
    Joins,
}

impl ClientsState {
    fn new(chain: ChainClient, store: RoomStore, moderators: Vec<Pubkey>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            presence_transition: Arc::new(RwLock::new(())),
            room_programs: Arc::new(RwLock::new(HashMap::new())),
            chain,
            store,
            sandbox: None,
            life: life::Inbox::default(),
            planets: None,
            homes: None,
            invitations: Default::default(),
            moderators: Arc::new(moderators),
            profiles: ekza::Profiles::default(),
            registry: ekza::Registry::new(String::new()),
            guide: None,
            guest_rooms: None,
        }
    }

    async fn insert_default(&self, id: String) {
        let mut guard = self.inner.write().await;
        guard.entry(id).or_insert_with(|| {
            let mut record = ClientRecord::new();
            if self.guest_rooms.is_some() {
                record.info = guest::initial_info();
            }
            record
        });
    }

    /// Spend one token of `which` for client `id`. `false` = rate limited.
    async fn allow(&self, id: &str, which: Limit) -> bool {
        let mut guard = self.inner.write().await;
        let Some(rec) = guard.get_mut(id) else {
            return false;
        };
        let bucket = match which {
            Limit::Chat => &mut rec.limits.chat,
            Limit::Moves => &mut rec.limits.moves,
            Limit::RoomUpdates => &mut rec.limits.room_updates,
            Limit::Auth => &mut rec.limits.auth,
            Limit::Joins => &mut rec.limits.joins,
        };
        bucket.try_take()
    }

    async fn authenticate(
        &self,
        id: &str,
        pubkey_b58: &str,
        signature_b58: &str,
    ) -> Result<(Pubkey, Option<PresenceRoom>), auth::AuthError> {
        let mut guard = self.inner.write().await;
        let rec = guard.get_mut(id).ok_or(auth::AuthError::Mismatch)?;
        let wallet = auth::verify(pubkey_b58, signature_b58, &rec.nonce)?;
        // Nonce is single-use: rotate it so the same signature cannot re-auth.
        rec.nonce = auth::new_nonce();
        rec.wallet = Some(wallet);
        rec.info.wallet = Some(wallet.to_string());
        Ok((wallet, rec.room_id))
    }

    async fn wallet_of(&self, id: &str) -> Option<Pubkey> {
        self.inner.read().await.get(id).and_then(|rec| rec.wallet)
    }

    async fn update_user_data(
        &self,
        id: &str,
        data: UserDataPayload,
    ) -> Option<(ClientInfo, Option<PresenceRoom>, Vec<String>)> {
        let mut guard = self.inner.write().await;
        let data = if self.guest_rooms.is_some() {
            guest::profile(data)
        } else {
            data
        };
        let update_presence_token = data.presence_token.is_some();
        let presence_token = sanitize_presence_token(data.presence_token.as_deref());
        let (info, room_id, presence_token) = {
            // Never recreate a record after `disconnect` while a delayed event
            // handler is still finishing.
            let entry = guard.get_mut(id)?;
            let requested = data.avatar.unwrap_or_default();
            // This is also used by legacy clients and wallet sessions. Neither a
            // signed wallet nor a public model reference is a Hub sign-in.
            if entry.ekza.session.is_none() {
                entry.info.avatar = if guest::bundled(&requested) {
                    requested
                } else {
                    guest::DEFAULT.to_owned()
                };
            } else if let Some(approved) = &entry.ekza.avatar {
                entry.info.avatar = approved.reference();
            } else if !requested.starts_with(ekza::PREFIX) {
                entry.info.avatar = truncate(&requested, MAX_AVATAR_LEN);
            }
            entry.info.avatar_height_scale =
                if entry.ekza.session.is_none() || entry.ekza.avatar.is_some() {
                    None
                } else {
                    sanitize_avatar_height_scale(data.avatar_height_scale)
                };
            entry.info.nickname = if let Some(session) = &entry.ekza.session {
                truncate(ekza::display_name(&session["account"]), MAX_NICKNAME_LEN)
            } else {
                truncate(data.nickname.unwrap_or_default().trim(), MAX_NICKNAME_LEN)
            };
            if update_presence_token {
                entry.presence_token = presence_token;
            }
            (
                entry.info.clone(),
                entry.room_id,
                entry.presence_token.clone(),
            )
        };
        let superseded = room_id
            .map(|room_id| {
                supersede_duplicate_presence(&mut guard, id, room_id, presence_token.as_deref())
            })
            .unwrap_or_default();
        Some((info, room_id, superseded))
    }

    /// Record a route-generation before any potentially slow room lookup.
    /// A lower generation can never overwrite a newer navigation intent.
    async fn note_presence_claim(&self, id: &str, claim_id: Option<u64>) -> bool {
        let mut guard = self.inner.write().await;
        let Some(entry) = guard.get_mut(id) else {
            return false;
        };
        match claim_id {
            Some(claim_id) if claim_id >= entry.latest_claim_id => {
                entry.latest_claim_id = claim_id;
                true
            }
            Some(_) => false,
            // Legacy clients do not carry generations. Once a modern claim
            // was seen on this socket, do not let an old-format delayed event
            // override it.
            None => entry.latest_claim_id == 0,
        }
    }

    async fn set_room(
        &self,
        id: &str,
        room_id: PresenceRoom,
        home_invite: Option<u128>,
        presence_token: Option<String>,
        claim_id: Option<u64>,
    ) -> Option<(Option<PresenceRoom>, ClientInfo, Vec<String>)> {
        let mut guard = self.inner.write().await;
        let (previous_room, info, presence_token) = {
            // See `update_user_data`: a disconnected socket must stay gone.
            let entry = guard.get_mut(id)?;
            let claim_is_current = match claim_id {
                Some(claim_id) => claim_id == entry.latest_claim_id,
                None => entry.latest_claim_id == 0,
            };
            if !claim_is_current {
                return None;
            }
            if let Some(presence_token) = presence_token {
                entry.presence_token = sanitize_presence_token(Some(&presence_token));
            }
            entry.home_invite = home_invite;
            let previous_room = entry.room_id.replace(room_id);
            if previous_room != Some(room_id) {
                entry.info.study = None;
                entry.info.piano = None;
                entry.piano = Default::default();
                // Never carry a coordinate from a different scene into the initial roster.
                entry.info.position = match room_id {
                    PresenceRoom::Space(_) => vec![0.0; 3],
                    // Wait for the first actual pose before rendering a world visitor.
                    PresenceRoom::World(_, _)
                    | PresenceRoom::Planet(_)
                    | PresenceRoom::Home(_)
                    | PresenceRoom::Academy(_) => Vec::new(),
                };
                entry.info.rotation = 0.0;
                entry.last_client_move_seq = 0;
                entry.server_move_seq = 0;
            }
            (
                previous_room,
                entry.info.clone(),
                entry.presence_token.clone(),
            )
        };
        let superseded =
            supersede_duplicate_presence(&mut guard, id, room_id, presence_token.as_deref());
        Some((previous_room, info, superseded))
    }

    async fn room_of(&self, id: &str) -> Option<PresenceRoom> {
        self.inner.read().await.get(id).and_then(|rec| rec.room_id)
    }

    async fn take_current_room(&self, id: &str) -> Option<PresenceRoom> {
        let mut guard = self.inner.write().await;
        let entry = guard.get_mut(id)?;
        entry.motion = None;
        entry.info.study = None;
        entry.info.piano = None;
        entry.piano = Default::default();
        entry.room_id.take()
    }

    async fn clear_room(
        &self,
        id: &str,
        room_id: PresenceRoom,
        claim_id: Option<u64>,
    ) -> Option<PresenceRoom> {
        let mut guard = self.inner.write().await;
        let entry = guard.get_mut(id)?;
        let claim_is_current = match claim_id {
            Some(claim_id) => claim_id == entry.latest_claim_id,
            None => entry.latest_claim_id == 0,
        };
        if !claim_is_current {
            return None;
        }
        if entry.room_id != Some(room_id) {
            return None;
        }
        entry.motion = None;
        entry.info.study = None;
        entry.info.piano = None;
        entry.piano = Default::default();
        entry.room_id.take()
    }

    async fn update_move(
        &self,
        id: &str,
        position: [f32; 3],
        rotation: f32,
        client_seq: Option<u64>,
    ) -> Option<(ClientInfo, PresenceRoom, u64)> {
        let mut guard = self.inner.write().await;
        let entry = guard.get_mut(id)?;
        let room_id = entry.room_id?;
        if let Some(seq) = client_seq {
            if seq <= entry.last_client_move_seq {
                return None;
            }
            entry.last_client_move_seq = seq;
        }
        entry.motion = None;
        entry.info.position = position.to_vec();
        entry.info.rotation = rotation;
        entry.server_move_seq = entry.server_move_seq.saturating_add(1);
        Some((entry.info.clone(), room_id, entry.server_move_seq))
    }

    async fn remove(&self, id: &str) -> Option<PresenceRoom> {
        let mut guard = self.inner.write().await;
        guard.remove(id).and_then(|rec| rec.room_id)
    }

    async fn snapshot_room(&self, room_id: PresenceRoom) -> HashMap<String, ClientInfo> {
        let guard = self.inner.read().await;
        guard
            .iter()
            .filter(|(_, rec)| rec.room_id == Some(room_id))
            .map(|(id, rec)| (id.clone(), rec.info.clone()))
            .collect()
    }

    async fn get_with_room(&self, id: &str) -> Option<(ClientInfo, Option<PresenceRoom>)> {
        let guard = self.inner.read().await;
        guard.get(id).map(|rec| (rec.info.clone(), rec.room_id))
    }

    async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    // ------------------------------------------------------------ rooms

    /// Validate a client-supplied room id against on-chain supply.
    async fn parse_presence_room(&self, raw: &str) -> Result<PresenceRoom, RoomErrorCode> {
        let room = PresenceRoom::parse(raw).ok_or(RoomErrorCode::InvalidRoom)?;
        match room {
            PresenceRoom::Space(id) => {
                self.validate_room_id(id, raw).await?;
                self.ensure_room_loaded(id).await?;
            }
            PresenceRoom::Academy(_) => {
                if self.guest_rooms.is_some() {
                    return Err(RoomErrorCode::InvalidRoom);
                }
                self.validate_room_id(1, raw).await?;
            }
            PresenceRoom::Home(invite) => {
                if self.guest_rooms.is_some() {
                    return Err(RoomErrorCode::InvalidRoom);
                }
                let homes = self.homes.as_ref().ok_or(RoomErrorCode::StorageFailed)?;
                return homes
                    .guest_channel(invite)
                    .await
                    .map_err(|_| RoomErrorCode::StorageFailed)?
                    .map(PresenceRoom::Home)
                    .ok_or(RoomErrorCode::InvalidRoom);
            }
            PresenceRoom::Planet(_) => {
                if self.guest_rooms.is_some() || self.planets.is_none() {
                    return Err(RoomErrorCode::InvalidRoom);
                }
                self.validate_room_id(1, raw).await?;
            }
            PresenceRoom::World(id, _) => {
                // The restricted guest service serves only reviewed spaces.
                if self.guest_rooms.is_some() {
                    return Err(RoomErrorCode::InvalidRoom);
                }
                self.validate_room_id(id, raw).await?;
            }
        }
        Ok(room)
    }

    async fn parse_room_id(&self, raw: &str) -> Result<u32, RoomErrorCode> {
        let id: u32 = raw.trim().parse().map_err(|_| RoomErrorCode::InvalidRoom)?;
        self.validate_room_id(id, raw).await?;
        Ok(id)
    }

    async fn validate_room_id(&self, id: u32, raw: &str) -> Result<(), RoomErrorCode> {
        if id == 0
            || self
                .guest_rooms
                .as_ref()
                .is_some_and(|rooms| !rooms.contains_key(&id) || raw != id.to_string())
        {
            return Err(RoomErrorCode::InvalidRoom);
        }
        let config = self
            .chain
            .config()
            .await
            .map_err(|_| RoomErrorCode::ChainUnavailable)?;
        if id > config.total_spaces {
            return Err(RoomErrorCode::InvalidRoom);
        }
        Ok(())
    }

    /// Only a missing file represents a new room. A failed read must remain
    /// retryable and must never allow a revision-zero write over existing data.
    async fn ensure_room_loaded(&self, room_id: u32) -> Result<(), RoomErrorCode> {
        if self.room_programs.read().await.contains_key(&room_id) {
            return Ok(());
        }
        let mut loaded = match self.store.load::<RoomProgramRecord>(room_id).await {
            Ok(Some(rec)) => {
                if let Err(err) = validate_room_state(&rec.state) {
                    tracing::error!(room_id, ?err, "invalid room in store");
                    return Err(RoomErrorCode::StorageFailed);
                }
                rec
            }
            Ok(None) => RoomProgramRecord {
                state: RoomProgramState::empty(now_millis()),
                revision: 0,
                updated_by: None,
                updated_at_ms: 0,
            },
            Err(err) => {
                tracing::error!(room_id, ?err, "failed to load room from store");
                return Err(RoomErrorCode::StorageFailed);
            }
        };
        if let Some(rooms) = &self.guest_rooms {
            guest::project(&mut loaded, rooms.get(&room_id).copied())?;
        }
        let mut guard = self.room_programs.write().await;
        guard.entry(room_id).or_insert(loaded);
        Ok(())
    }

    async fn room_program(&self, room_id: u32) -> Result<RoomProgramRecord, RoomErrorCode> {
        self.ensure_room_loaded(room_id).await?;
        self.room_programs
            .read()
            .await
            .get(&room_id)
            .cloned()
            .ok_or(RoomErrorCode::StorageFailed)
    }

    /// Apply an update if `expected_revision` matches. Persists before returning.
    async fn apply_room_update(
        &self,
        room_id: u32,
        expected_revision: u64,
        mut state: RoomProgramState,
        writer_version: Option<u8>,
        by: &Pubkey,
    ) -> Result<RoomProgramRecord, RoomUpdateError> {
        if self.guest_rooms.is_some() {
            return Err(RoomUpdateError::Unavailable(RoomErrorCode::Forbidden));
        }
        self.ensure_room_loaded(room_id)
            .await
            .map_err(RoomUpdateError::Unavailable)?;
        let mut guard = self.room_programs.write().await;
        let entry = guard
            .get_mut(&room_id)
            .ok_or(RoomUpdateError::Unavailable(RoomErrorCode::StorageFailed))?;
        if entry.revision != expected_revision {
            return Err(RoomUpdateError::Rejected(
                entry.clone(),
                RoomErrorCode::StaleRevision,
            ));
        }
        if !validate::supports_room_write(entry.state.version, state.version, writer_version) {
            return Err(RoomUpdateError::Rejected(
                entry.clone(),
                RoomErrorCode::InvalidState,
            ));
        }
        let now = now_millis();
        state.updated_at = now;
        let next = RoomProgramRecord {
            state,
            revision: entry.revision + 1,
            updated_by: Some(by.to_string()),
            updated_at_ms: now,
        };
        if let Err(err) = self.store.save(room_id, &next).await {
            tracing::error!(room_id, ?err, "failed to persist room");
            return Err(RoomUpdateError::Rejected(
                entry.clone(),
                RoomErrorCode::StorageFailed,
            ));
        }
        *entry = next.clone();
        Ok(next)
    }

    async fn access_for(&self, room_id: u32, wallet: &Pubkey) -> Result<RoomAccess, RoomErrorCode> {
        if self.moderators.contains(wallet) {
            return Ok(RoomAccess {
                can_edit: true,
                holder: None,
                is_open: true,
                minted: true,
            });
        }
        match self.chain.space_access(room_id).await {
            Ok(access) => Ok(RoomAccess {
                can_edit: access.can_edit(wallet),
                holder: access.holder.map(|h| h.to_string()),
                is_open: access.is_open,
                minted: true,
            }),
            Err(ChainError::NotFound) => Ok(RoomAccess {
                can_edit: false,
                holder: None,
                is_open: true,
                minted: false,
            }),
            Err(err) => {
                tracing::warn!(room_id, ?err, "ownership lookup failed");
                Err(RoomErrorCode::ChainUnavailable)
            }
        }
    }

    async fn set_goto(
        &self,
        id: &str,
        target: [f32; 3],
        speed: f32,
        rotation: Option<f32>,
    ) -> Option<PresenceRoom> {
        let mut guard = self.inner.write().await;
        let entry = guard.get_mut(id)?;
        let room_id = entry.room_id?;
        entry.motion = Some(Motion { target, speed });
        if let Some(rot) = rotation {
            entry.info.rotation = rot;
        }
        Some(room_id)
    }

    async fn tick_motions(&self, dt_secs: f32) -> Vec<(PresenceRoom, MoveBroadcast)> {
        let mut out = Vec::new();
        let mut guard = self.inner.write().await;

        for (id, rec) in guard.iter_mut() {
            let Some(motion) = rec.motion.clone() else {
                continue;
            };
            let Some(room_id) = rec.room_id else {
                rec.motion = None;
                continue;
            };

            let cur = to_vec3(&rec.info.position).unwrap_or([0.0, 0.0, 0.0]);
            let dx = motion.target[0] - cur[0];
            let dy = motion.target[1] - cur[1];
            let dz = motion.target[2] - cur[2];
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();

            let step = (motion.speed.max(0.0)) * dt_secs.max(0.0);
            let next = if dist <= 1e-4 || step <= 1e-6 || dist <= step {
                rec.motion = None;
                motion.target
            } else {
                let inv = 1.0 / dist;
                [
                    cur[0] + dx * inv * step,
                    cur[1] + dy * inv * step,
                    cur[2] + dz * inv * step,
                ]
            };

            rec.info.position = vec![next[0], next[1], next[2]];
            rec.server_move_seq = rec.server_move_seq.saturating_add(1);

            out.push((
                room_id,
                MoveBroadcast {
                    pose: MovePose {
                        sprint: false,
                        id: id.clone(),
                        position: rec.info.position.clone(),
                        rotation: rec.info.rotation,
                        server_seq: rec.server_move_seq,
                        server_time: now_millis(),
                        client_seq: None,
                    },
                    avatar: rec.info.avatar.clone(),
                    avatar_height_scale: rec.info.avatar_height_scale,
                    nickname: rec.info.nickname.clone(),
                },
            ));
        }

        out
    }
}

// ---------------------------------------------------------------- payloads

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserDataPayload {
    avatar: Option<String>,
    avatar_height_scale: Option<f32>,
    nickname: Option<String>,
    presence_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JoinSpaceInput {
    RoomId(String),
    WithPresence {
        #[serde(rename = "roomId")]
        room_id: String,
        #[serde(rename = "presenceToken")]
        presence_token: Option<String>,
        #[serde(default, rename = "compactMoves")]
        compact_moves: bool,
        #[serde(rename = "claimId")]
        claim_id: Option<u64>,
    },
}

impl JoinSpaceInput {
    fn into_parts(self) -> (String, Option<String>, Option<u64>, bool) {
        match self {
            Self::RoomId(room_id) => (room_id, None, None, false),
            Self::WithPresence {
                room_id,
                presence_token,
                claim_id,
                compact_moves,
            } => (room_id, presence_token, claim_id, compact_moves),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LeaveSpaceInput {
    RoomId(String),
    WithClaim {
        #[serde(rename = "roomId")]
        room_id: String,
        #[serde(rename = "claimId")]
        claim_id: Option<u64>,
    },
}

impl LeaveSpaceInput {
    fn into_parts(self) -> (String, Option<u64>) {
        match self {
            Self::RoomId(room_id) => (room_id, None),
            Self::WithClaim { room_id, claim_id } => (room_id, claim_id),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChatMessageInput {
    Text(String),
    Object {
        message: String,
        // Parse separately so malformed guide metadata never breaks normal chat.
        guide: Option<serde_json::Value>,
        #[serde(rename = "roomId")]
        room_id: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MovePayload {
    #[serde(default)]
    sprint: bool,
    position: Option<Vec<f32>>,
    rotation: Option<f32>,
    seq: Option<u64>,
    #[allow(dead_code)]
    sent_at: Option<u64>,
}

#[derive(Deserialize)]
struct GotoPayload {
    position: Option<Vec<f32>>,
    speed: Option<f32>,
    rotation: Option<f32>,
}

#[derive(Deserialize)]
struct AuthPayload {
    pubkey: String,
    signature: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthNonceBroadcast {
    nonce: String,
    message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthResultBroadcast {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NewUserBroadcast {
    id: String,
    user_data: ClientInfo,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceSupersededBroadcast {
    room_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceReadyBroadcast {
    room_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_id: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveBroadcast {
    #[serde(flatten)]
    pose: MovePose,
    avatar: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar_height_scale: Option<f32>,
    nickname: String,
}

// Older web clients and agents read appearance on every move. Opted-in
// receivers already have it from "existing clients" and "new user".
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MovePose {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sprint: bool,
    id: String,
    position: Vec<f32>,
    rotation: f32,
    server_seq: u64,
    server_time: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_seq: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatBroadcast {
    id: String,
    room_id: String,
    message_id: String,
    nickname: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoomProgramRequestPayload {
    room_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoomProgramUpdatePayload {
    room_id: String,
    state: RoomProgramState,
    server_revision: Option<u64>,
    writer_version: Option<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoomProgramBroadcast {
    max_writer_version: u8,
    room_id: String,
    state: RoomProgramState,
    server_revision: u64,
    server_time: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected: Option<RoomErrorCode>,
}

#[derive(Clone, Copy, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoomErrorCode {
    InvalidRoom,
    ChainUnavailable,
    AuthRequired,
    Forbidden,
    StaleRevision,
    InvalidState,
    RateLimited,
    StorageFailed,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoomErrorBroadcast {
    room_id: String,
    code: RoomErrorCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_id: Option<u64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RoomAccess {
    can_edit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    holder: Option<String>,
    is_open: bool,
    minted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RoomAccessBroadcast {
    room_id: String,
    #[serde(flatten)]
    access: RoomAccess,
}

// ------------------------------------------------------------------ wiring

pub async fn build_layer(
    config: &Config,
) -> Result<(SocketIoLayer, SocketIo, axum::Router), crate::store::StoreError> {
    let chain = ChainClient::new(
        config.solana_rpc_url.clone(),
        config.space_program_id,
        Duration::from_secs(config.ownership_cache_secs),
    );
    let store = RoomStore::open(&config.data_dir).await?;
    let mut state = ClientsState::new(chain, store, config.moderators.clone());
    state.guest_rooms = config.guest_rooms.clone().map(Arc::new);
    let public_guide = std::env::var("EKZA_HALL_GUIDE_PUBLIC").as_deref() == Ok("1");
    if state.guest_rooms.is_none() {
        state.profiles = ekza::Profiles::open(&config.data_dir).await?;
        state.registry = ekza::Registry::new(config.ekza_registry_url.clone());
        if config.host == "127.0.0.1" || public_guide {
            state.guide = guide::Bridge::from_env().map(Arc::new);
        }
        let store = RoomStore::open_sandboxes(&config.data_dir).await?;
        state.sandbox = Some(Arc::new(sandbox::Sandbox::new(store)));
        let store = RoomStore::open_planets(&config.data_dir).await?;
        state.planets = Some(planets::Studios::start(store));
        // A storage outage in personal homes must not disable unrelated rooms.
        match homes::Homes::open(&config.data_dir) {
            Ok(homes) => state.homes = Some(homes),
            Err(_) => tracing::error!("personal home storage unavailable"),
        }
    }
    let api = guide::routes(
        state.guide.clone().filter(|_| public_guide),
        state.registry.clone(),
        std::path::Path::new(&config.data_dir),
    )?;
    let club = if state.guest_rooms.is_none() {
        chess::Club::open(state.clone(), &config.data_dir)?
    } else {
        chess::Club::default()
    };
    let (layer, io) = SocketIo::builder()
        .req_path(config.socket_path())
        .with_state(state.clone())
        .with_state(assets::Assets(config.data_dir.clone()))
        .with_state(club.clone())
        .with_state(duel::Arenas::default())
        .max_payload(MAX_PAYLOAD_BYTES)
        .build_layer();
    if state.guest_rooms.is_none() {
        if let Err(error) = crate::arena::mount(&io, &config.data_dir) {
            tracing::error!(%error, "arena unavailable");
        }
        chess::register(&io);
        teacher::register(&io, &config.data_dir);
        education::register(&io, state.clone(), &config.data_dir)?;
        club.start_screenings();
        duel::register(&io);
        ekza::start_refresh(io.clone(), state.clone());
        life::start(io.clone(), state.clone());
        start_motion_loop(io.clone(), state);
    }
    Ok((layer, io, api))
}

/// Dedicated chess-only preview. No account, storage or RPC dependencies.
pub fn chess_layer() -> SocketIoLayer {
    let club = chess::Club::default();
    club.start_screenings();
    let (layer, io) = SocketIo::builder()
        .with_state(club)
        .max_payload(4096)
        .build_layer();
    chess::register(&io);
    layer
}

pub fn register_handlers(io: &SocketIo) {
    io.ns("/", on_connect.with(prepare_socket));
}

// Socket.IO sends CONNECT before scheduling the async connect handler. A
// fast client may immediately send its profile, sign-in and room claim.
// Install the listeners and membership record before acknowledging it.
async fn prepare_socket(
    s: SocketRef,
    io: SocketIo,
    State(state): State<ClientsState>,
) -> Result<(), &'static str> {
    let sid = s.id;
    state.insert_default(sid.to_string()).await;
    if state.guest_rooms.is_none() {
        s.on("auth", on_auth);
        s.on("ekza request", ekza::on_request);
        s.on("chat message", on_chat_message);
        s.on("life place", life::place);
        s.on("math study", study::change);
        s.on("piano stage", piano::announce);
        s.on("piano watch", piano::watch);
        s.on("piano keys", piano::frame);
        s.on("goto", on_goto);
        s.on("room program update", on_room_program_update);
        assets::listen(&s);
        s.on("planet request", planets::handle);
        s.on("home request", homes::handle);
        s.on("friends request", friends::handle);
        s.on("sandbox sync", sandbox::sync);
        s.on("sandbox edit", sandbox::edit);
    }
    s.on("set user data", on_set_user_data);
    s.on("move", on_move);
    s.on("join-space", on_join_space);
    s.on("leave-space", on_leave_space);
    s.on("request room program", on_request_room_program);
    s.on_disconnect(on_disconnect);
    // A transport lost during the handshake can skip the disconnect hook.
    // Never retain its provisional record or touch a joined socket.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if io.get_socket(sid).is_none() {
            let mut clients = state.inner.write().await;
            let id = sid.to_string();
            if clients.get(&id).is_some_and(|c| c.room_id.is_none()) {
                clients.remove(&id);
            }
        }
    });
    Ok(())
}

async fn on_connect(s: SocketRef, state: State<ClientsState>) {
    let id = s.id.to_string();
    let (nonce, count) = {
        let clients = state.inner.read().await;
        let Some(rec) = clients.get(&id) else { return };
        (rec.nonce.clone(), clients.len())
    };
    tracing::info!(client_id = %id, client_count = count, "client connected");
    if state.guest_rooms.is_none() {
        let _ = s.emit(
            "auth nonce",
            &AuthNonceBroadcast {
                message: auth::auth_message(&nonce),
                nonce,
            },
        );
    }
}

async fn on_auth(s: SocketRef, state: State<ClientsState>, TryData(payload): TryData<AuthPayload>) {
    let id = s.id.to_string();
    if !state.allow(&id, Limit::Auth).await {
        let _ = s.emit(
            "auth result",
            &AuthResultBroadcast {
                ok: false,
                wallet: None,
                error: Some("rate_limited"),
            },
        );
        return;
    }
    let Ok(payload) = payload else {
        let _ = s.emit(
            "auth result",
            &AuthResultBroadcast {
                ok: false,
                wallet: None,
                error: Some("bad_payload"),
            },
        );
        return;
    };
    match state
        .authenticate(&id, &payload.pubkey, &payload.signature)
        .await
    {
        Ok((wallet, room_id)) => {
            tracing::info!(client_id = %id, wallet = %wallet, "client authenticated");
            let _ = s.emit(
                "auth result",
                &AuthResultBroadcast {
                    ok: true,
                    wallet: Some(wallet.to_string()),
                    error: None,
                },
            );
            if let Some(PresenceRoom::Space(room_id)) = room_id {
                // Ownership lookup may be slow. Resolve it without blocking
                // all presence transitions, then revalidate the room while a
                // read guard keeps the access + presence broadcasts ordered
                // before any supersede/delete transition.
                let access = state.access_for(room_id, &wallet).await;
                let _presence_read = state.presence_transition.read().await;
                let Some((info, Some(current_room))) = state.get_with_room(&id).await else {
                    return;
                };
                if current_room != PresenceRoom::Space(room_id) {
                    return;
                }

                match access {
                    Ok(access) => {
                        let _ = s.emit(
                            "room access",
                            &RoomAccessBroadcast {
                                room_id: room_id.to_string(),
                                access,
                            },
                        );
                    }
                    Err(code) => {
                        emit_room_error(&s, room_id, code, None);
                    }
                }

                // Presence now carries the wallet.
                let _ = s
                    .to(space_room_name(room_id))
                    .emit(
                        "new user",
                        &NewUserBroadcast {
                            id,
                            user_data: info,
                        },
                    )
                    .await;
            }
        }
        Err(err) => {
            tracing::warn!(client_id = %id, ?err, "auth failed");
            let _ = s.emit(
                "auth result",
                &AuthResultBroadcast {
                    ok: false,
                    wallet: None,
                    error: Some("invalid_signature"),
                },
            );
        }
    }
}

async fn emit_room_access(
    s: &SocketRef,
    state: &ClientsState,
    room_id: u32,
    wallet: Option<Pubkey>,
) {
    let access = match wallet {
        Some(wallet) => match state.access_for(room_id, &wallet).await {
            Ok(access) => access,
            Err(code) => {
                emit_room_error(s, room_id, code, None);
                return;
            }
        },
        None => RoomAccess {
            can_edit: false,
            holder: None,
            is_open: true,
            minted: true,
        },
    };
    let _ = s.emit(
        "room access",
        &RoomAccessBroadcast {
            room_id: room_id.to_string(),
            access,
        },
    );
}

fn emit_room_error(
    s: &SocketRef,
    room_id: impl ToString,
    code: RoomErrorCode,
    detail: Option<String>,
) {
    let _ = s.emit(
        "room error",
        &RoomErrorBroadcast {
            room_id: room_id.to_string(),
            code,
            detail,
            claim_id: None,
        },
    );
}

fn emit_room_claim_error(
    s: &SocketRef,
    room_id: impl ToString,
    code: RoomErrorCode,
    claim_id: Option<u64>,
) {
    let _ = s.emit(
        "room error",
        &RoomErrorBroadcast {
            room_id: room_id.to_string(),
            code,
            detail: None,
            claim_id,
        },
    );
}

async fn on_chat_message(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    ack: AckSender,
    TryData(payload): TryData<ChatMessageInput>,
) {
    use serde_json::json;
    let id = s.id.to_string();
    let (text, expected_room, guide) = match payload {
        Ok(ChatMessageInput::Text(text)) => (text, None, None),
        Ok(ChatMessageInput::Object {
            message,
            room_id,
            guide,
        }) => (message, room_id, guide),
        Err(_) => {
            let _ = ack.send(&json!({"ok": false, "error": "invalid_message"}));
            return;
        }
    };
    // Lock membership through the broadcast. Legacy clients omit the expected
    // room and the ack callback. Their previous broadcast contract still works.
    let _presence_read = state.presence_transition.read().await;
    let Some((info, room_id, room_id_text)) =
        state.inner.read().await.get(&id).and_then(|client| {
            let room = client.room_id?;
            Some((client.info.clone(), room, client.wire_address(room)))
        })
    else {
        let _ = ack.send(&json!({"ok": false, "error": "wrong_room"}));
        return;
    };
    if expected_room
        .as_ref()
        .is_some_and(|room| room != &room_id_text)
    {
        let _ = ack.send(&json!({"ok": false, "error": "wrong_room"}));
        return;
    }
    let message = truncate(text.trim(), MAX_CHAT_LEN);
    if message.is_empty() {
        let _ = ack.send(&json!({"ok": false, "error": "invalid_message"}));
        return;
    }
    if !state.allow(&id, Limit::Chat).await {
        let _ = ack.send(&json!({"ok": false, "error": "rate_limited"}));
        return;
    }
    tracing::debug!(client_id = %id, len = message.len(), "chat message");
    let mut payload = ChatBroadcast {
        id,
        room_id: room_id_text,
        message_id: format!("{:032x}", rand::random::<u128>()),
        nickname: info.nickname,
        message,
        wallet: info.wallet,
    };
    if matches!(room_id, PresenceRoom::Home(_)) {
        // Never forward the sender's guest credential to a friend visit.
        let clients = state.inner.read().await;
        for (peer, record) in clients.iter().filter(|(_, c)| c.room_id == Some(room_id)) {
            if let Some(socket) = peer.parse::<Sid>().ok().and_then(|sid| io.get_socket(sid)) {
                payload.room_id = record.wire_address(room_id);
                let _ = socket.emit("chat message", &payload);
            }
        }
    } else if let Err(err) = s
        .within(space_room_name(room_id))
        .emit("chat message", &payload)
        .await
    {
        tracing::warn!(?err, "failed to emit chat message");
        let _ = ack.send(&json!({"ok": false, "error": "unconfirmed"}));
        return;
    }
    let _ = ack.send(&json!({"ok": true, "messageId": payload.message_id}));
    drop(_presence_read);
    if let (PresenceRoom::Space(1), Some(request)) = (room_id, guide) {
        guide::reply(&state, &io, &s, request, &payload).await;
    }
}

async fn on_set_user_data(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    TryData(payload): TryData<UserDataPayload>,
) {
    let id = s.id.to_string();
    let Ok(payload) = payload else { return };
    let budget = {
        let mut clients = state.inner.write().await;
        let Some(rec) = clients.get_mut(&id) else {
            return;
        };
        // Session, equip and clear already publish authoritative profiles.
        // Don't spend the next change on an identical echo from the renderer.
        if payload.nickname.as_deref() == Some(rec.info.nickname.as_str())
            && payload.avatar.as_deref() == Some(rec.info.avatar.as_str())
            && payload.avatar_height_scale == rec.info.avatar_height_scale
            && payload.presence_token == rec.presence_token
        {
            return;
        }
        rec.limits.user_data.take_or_retry_ms()
    };
    if let Err(delay) = budget {
        let _ = s.emit("profile deferred", &delay);
        return;
    }
    let _presence_transition = state.presence_transition.write().await;
    let Some((user_data, room_id, superseded)) = state.update_user_data(&id, payload).await else {
        return;
    };
    let Some(room_id) = room_id else {
        return;
    };
    evict_superseded_presences(&io, &state, room_id, superseded).await;
    let payload = NewUserBroadcast { id, user_data };
    if let Err(err) = s
        .to(space_room_name(room_id))
        .emit("new user", &payload)
        .await
    {
        tracing::warn!(?err, "failed to emit new user");
    }
}

async fn on_move(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    TryData(payload): TryData<MovePayload>,
) {
    // Never trust a client-provided `id`; identity is the socket.
    let id = s.id.to_string();
    let Ok(payload) = payload else { return };
    let Some(position) = payload.position.as_deref().and_then(to_vec3) else {
        return;
    };
    if !in_world_bounds(position) {
        return;
    }
    let rotation = payload.rotation.unwrap_or(0.0);
    if !rotation.is_finite() {
        return;
    }
    if !state.allow(&id, Limit::Moves).await {
        return;
    }

    let _presence_read = state.presence_transition.read().await;
    let Some((user, room_id, server_seq)) = state
        .update_move(&id, position, rotation, payload.seq)
        .await
    else {
        return;
    };
    let payload = MoveBroadcast {
        pose: MovePose {
            sprint: payload.sprint,
            id,
            position: user.position,
            rotation,
            server_seq,
            server_time: now_millis(),
            client_seq: payload.seq,
        },
        avatar: user.avatar,
        avatar_height_scale: user.avatar_height_scale,
        nickname: user.nickname,
    };
    emit_movement(&io, Some(&s), room_id, &payload).await;
}

async fn on_goto(s: SocketRef, state: State<ClientsState>, TryData(payload): TryData<GotoPayload>) {
    let id = s.id.to_string();
    let Ok(payload) = payload else { return };
    let Some(target) = payload.position.as_deref().and_then(to_vec3) else {
        return;
    };
    if !in_world_bounds(target) || !state.allow(&id, Limit::Moves).await {
        return;
    }
    let _presence_read = state.presence_transition.read().await;
    let speed = payload.speed.unwrap_or(3.0).clamp(0.1, 50.0);
    let _ = state.set_goto(&id, target, speed, payload.rotation).await;
}

async fn on_join_space(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    TryData(payload): TryData<JoinSpaceInput>,
) {
    let id = s.id.to_string();
    let Ok(payload) = payload else { return };
    let (raw, presence_token, claim_id, compact_moves) = payload.into_parts();

    // Record ordering before the on-chain room validation below. This short
    // transition also prevents the claim generation from changing halfway
    // through another room-membership broadcast.
    {
        let _presence_transition = state.presence_transition.write().await;
        if !state.note_presence_claim(&id, claim_id).await {
            return;
        }
        let previous_room = state.take_current_room(&id).await;
        if let Some(previous_room) = previous_room {
            let previous_socket_room = space_room_name(previous_room);
            leave_space_channels(&s, previous_room);
            if let Err(err) = s.to(previous_socket_room).emit("delete", &id).await {
                tracing::warn!(?err, "failed to emit delete while beginning room claim");
            }
        }
    }
    if !state.allow(&id, Limit::Joins).await {
        emit_room_claim_error(&s, raw, RoomErrorCode::RateLimited, claim_id);
        return;
    }
    // Resolve public room references or verify a friend's session before
    // locking membership. Never hold the presence lock across a network call.
    let resolved = if let Some(code) = raw.strip_prefix("1/visit/") {
        homes::verify_visitor(&state, &id, code)
            .await
            .map(|(channel, actor)| (PresenceRoom::Home(channel), Some(actor)))
    } else {
        state
            .parse_presence_room(&raw)
            .await
            .map(|room| (room, None))
    };
    let (room_id, visitor) = match resolved {
        Ok(room) => room,
        Err(code) => {
            emit_room_claim_error(&s, raw, code, claim_id);
            return;
        }
    };
    let _visits = if let (PresenceRoom::Home(channel), Some(actor)) = (room_id, visitor) {
        let Some(homes) = &state.homes else { return };
        let guard = homes.visits.lock().await;
        if let Err(code) = homes::admit_visitor(&state, &id, channel, actor).await {
            emit_room_claim_error(&s, raw, code, claim_id);
            return;
        }
        Some(guard)
    } else {
        None
    };
    let presence_transition = state.presence_transition.write().await;
    let home_invite = raw.strip_prefix("1/home/").and_then(homes::parse_invite);
    let socket_room = space_room_name(room_id);
    let Some((previous_room, user_data, superseded)) = state
        .set_room(&id, room_id, home_invite, presence_token, claim_id)
        .await
    else {
        return;
    };

    // `begin room claim` already detached the current room. Keep this branch
    // for legacy/re-entrant safety if state is ever populated between phases.
    if let Some(previous_room) = previous_room.filter(|prev| *prev != room_id) {
        let previous_socket_room = space_room_name(previous_room);
        leave_space_channels(&s, previous_room);
        if let Err(err) = s.to(previous_socket_room).emit("delete", &id).await {
            tracing::warn!(?err, "failed to emit delete on room switch");
        }
    }

    evict_superseded_presences(&io, &state, room_id, superseded).await;
    s.join([socket_room.clone(), movement_room(room_id, compact_moves)]);
    // Count admissions, including reconnects, rather than snapshot reads.
    // Owners enter with the normal link; only a verified friend uses the alias.
    if matches!(room_id, PresenceRoom::Home(_)) && previous_room != Some(room_id) {
        crate::pulse::activity::Event::Arrived {
            via_friend: home_invite.is_none(),
        }
        .record();
    }

    let clients = state.snapshot_room(room_id).await;
    if let Err(err) = s.emit("existing clients", &clients) {
        tracing::warn!(?err, "failed to emit room clients");
    }
    if let Err(err) = s.emit(
        "presence ready",
        &PresenceReadyBroadcast {
            room_id: if matches!(room_id, PresenceRoom::Home(_)) {
                raw
            } else {
                room_id.to_string()
            },
            claim_id,
        },
    ) {
        tracing::warn!(?err, "failed to confirm room presence");
    }

    if !user_data.nickname.is_empty() || !user_data.avatar.is_empty() {
        let payload = NewUserBroadcast {
            id: id.clone(),
            user_data,
        };
        if let Err(err) = s.to(socket_room.clone()).emit("new user", &payload).await {
            tracing::warn!(?err, "failed to emit new user on room join");
        }
    }

    drop(presence_transition);

    let PresenceRoom::Space(room_id) = room_id else {
        return;
    };
    emit_room_snapshot(&s, &state, room_id).await;

    let wallet = state.wallet_of(&id).await;
    emit_room_access(&s, &state, room_id, wallet).await;
}

async fn on_leave_space(
    s: SocketRef,
    state: State<ClientsState>,
    TryData(payload): TryData<LeaveSpaceInput>,
) {
    let Ok(payload) = payload else { return };
    let (raw, claim_id) = payload.into_parts();
    let id = s.id.to_string();
    let _presence_transition = state.presence_transition.write().await;
    // A user can close a visit while the Registry check is still pending.
    // Cancel that claim even if there is no active home membership yet.
    if !state.note_presence_claim(&id, claim_id).await {
        return;
    }
    let room_id = if raw.starts_with("1/home/") || raw.starts_with("1/visit/") {
        let clients = state.inner.read().await;
        let Some(client) = clients.get(&id) else {
            return;
        };
        let Some(room @ PresenceRoom::Home(_)) = client.room_id else {
            return;
        };
        if raw != client.wire_address(room) {
            return;
        }
        room
    } else {
        let Some(room) = PresenceRoom::parse(&raw) else {
            return;
        };
        room
    };
    let Some(left_room) = state.clear_room(&id, room_id, claim_id).await else {
        return;
    };
    let socket_room = space_room_name(left_room);
    leave_space_channels(&s, left_room);
    if let Err(err) = s.to(socket_room).emit("delete", &id).await {
        tracing::warn!(?err, "failed to emit delete on leave");
    }
}

async fn emit_room_snapshot(s: &SocketRef, state: &ClientsState, room_id: u32) {
    let record = match state.room_program(room_id).await {
        Ok(record) => record,
        Err(code) => {
            emit_room_error(s, room_id, code, None);
            return;
        }
    };
    let _ = s.emit(
        "room program state",
        &RoomProgramBroadcast {
            max_writer_version: if state.guest_rooms.is_some() {
                0
            } else {
                validate::MAX_ROOM_VERSION
            },
            room_id: room_id.to_string(),
            state: record.state,
            server_revision: record.revision,
            server_time: now_millis(),
            source_client_id: None,
            rejected: None,
        },
    );
}

async fn on_request_room_program(
    s: SocketRef,
    state: State<ClientsState>,
    TryData(payload): TryData<RoomProgramRequestPayload>,
) {
    let id = s.id.to_string();
    let Ok(payload) = payload else { return };
    if !state.allow(&id, Limit::Joins).await {
        return;
    }
    let room_id = match state.parse_room_id(&payload.room_id).await {
        Ok(room_id) => room_id,
        Err(code) => {
            emit_room_error(&s, payload.room_id, code, None);
            return;
        }
    };
    // Reading a room does not move the client into it; `join-space` does.
    if state.room_of(&id).await != Some(PresenceRoom::Space(room_id)) {
        emit_room_error(
            &s,
            room_id,
            RoomErrorCode::Forbidden,
            Some("join the space first".into()),
        );
        return;
    }
    emit_room_snapshot(&s, &state, room_id).await;
}

async fn on_room_program_update(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    State(assets): State<assets::Assets>,
    TryData(payload): TryData<RoomProgramUpdatePayload>,
) {
    let id = s.id.to_string();
    let payload = match payload {
        Ok(payload) => payload,
        Err(err) => {
            tracing::debug!(client_id = %id, ?err, "room update: bad payload");
            emit_room_error(
                &s,
                "?",
                RoomErrorCode::InvalidState,
                Some("malformed payload".into()),
            );
            return;
        }
    };
    let room_id = match state.parse_room_id(&payload.room_id).await {
        Ok(room_id) => room_id,
        Err(code) => {
            emit_room_error(&s, payload.room_id, code, None);
            return;
        }
    };
    if state.room_of(&id).await != Some(PresenceRoom::Space(room_id)) {
        emit_room_error(
            &s,
            room_id,
            RoomErrorCode::Forbidden,
            Some("join the space first".into()),
        );
        return;
    }
    if !state.allow(&id, Limit::RoomUpdates).await {
        emit_room_error(&s, room_id, RoomErrorCode::RateLimited, None);
        return;
    }
    let Some(wallet) = state.wallet_of(&id).await else {
        emit_room_error(&s, room_id, RoomErrorCode::AuthRequired, None);
        return;
    };
    match state.access_for(room_id, &wallet).await {
        Ok(access) if access.can_edit => {}
        Ok(_) => {
            emit_room_error(&s, room_id, RoomErrorCode::Forbidden, None);
            return;
        }
        Err(code) => {
            emit_room_error(&s, room_id, code, None);
            return;
        }
    }
    if let Err(err) = validate_room_state(&payload.state) {
        emit_room_error(
            &s,
            room_id,
            RoomErrorCode::InvalidState,
            Some(err.to_string()),
        );
        return;
    }

    if !assets.contains_all(room_id, &payload.state).await {
        emit_room_error(
            &s,
            room_id,
            RoomErrorCode::InvalidState,
            Some("Missing room model.".into()),
        );
        return;
    }
    let ids = payload
        .state
        .objects
        .iter()
        .filter_map(|o| o.model_data_url.as_deref()?.strip_prefix("ekza:prop:"))
        .collect();
    if !props::allow(&state, &id, ids).await {
        emit_room_error(
            &s,
            room_id,
            RoomErrorCode::Forbidden,
            Some("Missing Hub placement licence.".into()),
        );
        return;
    }
    let expected = payload.server_revision.unwrap_or(0);
    match state
        .apply_room_update(
            room_id,
            expected,
            payload.state,
            payload.writer_version,
            &wallet,
        )
        .await
    {
        Ok(record) => {
            let broadcast = RoomProgramBroadcast {
                max_writer_version: validate::MAX_ROOM_VERSION,
                room_id: room_id.to_string(),
                state: record.state,
                server_revision: record.revision,
                server_time: now_millis(),
                source_client_id: Some(id),
                rejected: None,
            };
            if let Err(err) = io
                .within(space_room_name(room_id))
                .emit("room program state", &broadcast)
                .await
            {
                tracing::warn!(?err, "failed to emit room program state");
            }
        }
        Err(RoomUpdateError::Unavailable(code)) => emit_room_error(&s, room_id, code, None),
        Err(RoomUpdateError::Rejected(current, code)) => {
            let _ = s.emit(
                "room program state",
                &RoomProgramBroadcast {
                    max_writer_version: validate::MAX_ROOM_VERSION,
                    room_id: room_id.to_string(),
                    state: current.state,
                    server_revision: current.revision,
                    server_time: now_millis(),
                    source_client_id: None,
                    rejected: Some(code),
                },
            );
        }
    }
}

async fn on_disconnect(s: SocketRef, io: SocketIo, state: State<ClientsState>) {
    let id = s.id.to_string();
    let _presence_transition = state.presence_transition.write().await;
    let room_id = state.remove(&id).await;
    friends::end_games(&state, &io, &id).await;
    let count = state.len().await;
    tracing::info!(client_id = %id, client_count = count, "client disconnected");
    if let Some(room_id) = room_id {
        if let Err(err) = io
            .within(space_room_name(room_id))
            .emit("delete", &id)
            .await
        {
            tracing::warn!(?err, "failed to emit delete");
        }
    }
}

// ----------------------------------------------------------------- helpers

fn supersede_duplicate_presence(
    clients: &mut HashMap<String, ClientRecord>,
    current_id: &str,
    room_id: PresenceRoom,
    presence_token: Option<&str>,
) -> Vec<String> {
    let Some(presence_token) = presence_token else {
        return Vec::new();
    };

    clients
        .iter_mut()
        .filter_map(|(id, record)| {
            let duplicate = id != current_id
                && record.room_id == Some(room_id)
                && record.presence_token.as_deref() == Some(presence_token);
            duplicate.then(|| {
                record.info.study = None;
                record.info.piano = None;
                record.piano = Default::default();
                record.room_id = None;
                record.motion = None;
                id.clone()
            })
        })
        .collect()
}

async fn evict_superseded_presences(
    io: &SocketIo,
    state: &ClientsState,
    room_id: PresenceRoom,
    superseded: Vec<String>,
) {
    if superseded.is_empty() {
        return;
    }
    let socket_room = space_room_name(room_id);

    for id in &superseded {
        if let Ok(sid) = id.parse::<Sid>() {
            if let Some(socket) = io.get_socket(sid) {
                let _ = socket.emit(
                    "presence superseded",
                    &PresenceSupersededBroadcast {
                        room_id: state
                            .inner
                            .read()
                            .await
                            .get(id)
                            .map(|c| c.wire_address(room_id))
                            .unwrap_or_else(|| room_id.to_string()),
                    },
                );
                leave_space_channels(&socket, room_id);
            }
        }
    }
    for id in superseded {
        // The channel name can contain a bearer invitation.
        tracing::info!(client_id = %id, "duplicate browser presence superseded");
        if let Err(err) = io.within(socket_room.clone()).emit("delete", &id).await {
            tracing::warn!(?err, "failed to emit delete for superseded presence");
        }
    }
}

fn to_vec3(v: &[f32]) -> Option<[f32; 3]> {
    if v.len() != 3 || !v.iter().all(|n| n.is_finite()) {
        return None;
    }
    Some([v[0], v[1], v[2]])
}

fn in_world_bounds(p: [f32; 3]) -> bool {
    p[0].abs() <= WORLD_BOUND_XZ && p[2].abs() <= WORLD_BOUND_XZ && p[1].abs() <= WORLD_BOUND_Y
}

fn truncate(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn sanitize_avatar_height_scale(value: Option<f32>) -> Option<f32> {
    value
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(MIN_AVATAR_HEIGHT_SCALE, MAX_AVATAR_HEIGHT_SCALE))
}

fn sanitize_presence_token(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let valid_length = (16..=MAX_PRESENCE_TOKEN_LEN).contains(&value.len());
    let valid_chars = value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    (valid_length && valid_chars).then(|| value.to_string())
}

fn space_room_name(room_id: impl std::fmt::Display) -> String {
    format!("space:{room_id}")
}

fn movement_room(room_id: PresenceRoom, compact: bool) -> String {
    let stream = if compact { "pose" } else { "move" };
    format!("space:{room_id}:{stream}")
}

// All membership transitions hold the presence write lock. Leaving must also
// remove motion subscriptions, including a displaced browser's old socket.
fn leave_space_channels(socket: &SocketRef, room_id: PresenceRoom) {
    if room_id == PresenceRoom::Academy("piano") {
        piano::clear(socket);
    }
    socket.leave([
        space_room_name(room_id),
        movement_room(room_id, false),
        movement_room(room_id, true),
    ]);
}

async fn emit_movement(
    io: &SocketIo,
    sender: Option<&SocketRef>,
    room_id: PresenceRoom,
    packet: &MoveBroadcast,
) {
    if let Err(err) = io
        .within(movement_room(room_id, false))
        .emit("move", packet)
        .await
    {
        tracing::warn!(?err, "failed to emit legacy move");
    }
    let room = movement_room(room_id, true);
    let recipients = match sender {
        Some(socket) => socket.to(room),
        None => io.within(room),
    };
    if let Err(err) = recipients.emit("move", &packet.pose).await {
        tracing::warn!(?err, "failed to emit compact move");
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn start_motion_loop(io: SocketIo, state: ClientsState) {
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_millis(50));
        let dt_secs = 0.05_f32;
        loop {
            ticker.tick().await;
            // Keep every generated motion update ordered before a possible
            // supersede/delete transition. Otherwise a queued move could
            // resurrect a just-removed remote avatar on clients.
            let _presence_read = state.presence_transition.read().await;
            let updates = state.tick_motions(dt_secs).await;
            if updates.is_empty() {
                continue;
            }
            for (room_id, payload) in updates {
                emit_movement(&io, None, room_id, &payload).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_room_load_cannot_be_cached_or_overwritten_and_can_recover() {
        let dir = tempfile::tempdir().unwrap();
        let store = RoomStore::open(dir.path()).await.unwrap();
        let chain = ChainClient::new(
            "http://127.0.0.1".into(),
            Pubkey::default(),
            Duration::from_secs(1),
        );
        let state = ClientsState::new(chain, store.clone(), vec![]);
        let path = dir.path().join("rooms/7.json");
        let damaged = b"{truncated";
        tokio::fs::write(&path, damaged).await.unwrap();

        assert_eq!(
            state.ensure_room_loaded(7).await,
            Err(RoomErrorCode::StorageFailed)
        );
        assert!(matches!(
            state.room_program(7).await,
            Err(RoomErrorCode::StorageFailed)
        ));
        assert!(matches!(
            state
                .apply_room_update(
                    7,
                    0,
                    RoomProgramState::empty(0),
                    Some(2),
                    &Pubkey::default()
                )
                .await,
            Err(RoomUpdateError::Unavailable(RoomErrorCode::StorageFailed))
        ));
        assert!(!state.room_programs.read().await.contains_key(&7));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), damaged);

        let mut record = RoomProgramRecord {
            state: RoomProgramState::empty(123),
            revision: 42,
            updated_by: None,
            updated_at_ms: 123,
        };
        record.state.version = 99;
        store.save(7, &record).await.unwrap();
        assert_eq!(
            state.ensure_room_loaded(7).await,
            Err(RoomErrorCode::StorageFailed)
        );
        record.state.version = 2;
        store.save(7, &record).await.unwrap();
        assert_eq!(state.room_program(7).await.unwrap().revision, 42);

        // A non-file path produces an I/O error, distinct from a missing room.
        tokio::fs::create_dir(dir.path().join("rooms/8.json"))
            .await
            .unwrap();
        assert_eq!(
            state.ensure_room_loaded(8).await,
            Err(RoomErrorCode::StorageFailed)
        );
        assert!(!state.room_programs.read().await.contains_key(&8));
        assert_eq!(state.room_program(9).await.unwrap().revision, 0);
    }

    #[test]
    fn avatar_height_scale_is_finite_and_clamped() {
        assert_eq!(sanitize_avatar_height_scale(None), None);
        assert_eq!(sanitize_avatar_height_scale(Some(f32::NAN)), None);
        assert_eq!(sanitize_avatar_height_scale(Some(f32::INFINITY)), None);
        assert_eq!(sanitize_avatar_height_scale(Some(0.25)), Some(0.5));
        assert_eq!(sanitize_avatar_height_scale(Some(1.25)), Some(1.25));
        assert_eq!(sanitize_avatar_height_scale(Some(4.0)), Some(2.0));
    }

    #[test]
    fn avatar_height_scale_uses_optional_camel_case_json() {
        let payload: UserDataPayload = serde_json::from_value(serde_json::json!({
            "nickname": "Wang",
            "avatar": "ipfs://avatar",
            "avatarHeightScale": 1.25
        }))
        .expect("valid user data");
        assert_eq!(payload.avatar_height_scale, Some(1.25));

        let value = serde_json::to_value(ClientInfo {
            avatar_height_scale: Some(1.25),
            ..ClientInfo::default()
        })
        .expect("serializable client info");
        assert_eq!(
            value.get("avatarHeightScale"),
            Some(&serde_json::json!(1.25))
        );
        assert!(value.get("avatar_height_scale").is_none());

        let value =
            serde_json::to_value(ClientInfo::default()).expect("serializable default client info");
        assert!(value.get("avatarHeightScale").is_none());
    }

    #[test]
    fn presence_token_is_private_and_strictly_validated() {
        assert_eq!(sanitize_presence_token(None), None);
        assert_eq!(sanitize_presence_token(Some("short")), None);
        assert_eq!(sanitize_presence_token(Some("0123456789abcdef!")), None);
        assert_eq!(
            sanitize_presence_token(Some(" 01234567-89ab-cdef-0123-456789abcdef ")),
            Some("01234567-89ab-cdef-0123-456789abcdef".to_string())
        );

        let payload: UserDataPayload = serde_json::from_value(serde_json::json!({
            "nickname": "Wang",
            "avatar": "ipfs://avatar",
            "presenceToken": "01234567-89ab-cdef-0123-456789abcdef"
        }))
        .expect("valid user data");
        assert_eq!(
            payload.presence_token.as_deref(),
            Some("01234567-89ab-cdef-0123-456789abcdef")
        );

        let outbound = serde_json::to_value(ClientInfo::default()).expect("client info");
        assert!(outbound.get("presenceToken").is_none());
    }

    #[test]
    fn join_space_accepts_legacy_and_atomic_presence_payloads() {
        let legacy: JoinSpaceInput =
            serde_json::from_value(serde_json::json!("7")).expect("legacy room id");
        assert_eq!(legacy.into_parts(), ("7".to_string(), None, None, false));

        let modern: JoinSpaceInput = serde_json::from_value(serde_json::json!({
            "roomId": "7",
            "presenceToken": "01234567-89ab-cdef-0123-456789abcdef",
            "claimId": 42
        }))
        .expect("presence-aware room claim");
        assert_eq!(
            modern.into_parts(),
            (
                "7".to_string(),
                Some("01234567-89ab-cdef-0123-456789abcdef".to_string()),
                Some(42),
                false
            )
        );

        let compact: JoinSpaceInput = serde_json::from_value(serde_json::json!({
            "roomId": "7", "claimId": 43, "compactMoves": true
        }))
        .unwrap();
        assert_eq!(
            compact.into_parts(),
            ("7".to_string(), None, Some(43), true)
        );

        let leave: LeaveSpaceInput = serde_json::from_value(serde_json::json!({
            "roomId": "7",
            "claimId": 43
        }))
        .expect("claim-aware leave");
        assert_eq!(leave.into_parts(), ("7".to_string(), Some(43)));
    }

    #[test]
    fn compact_moves_preserve_the_pose_and_legacy_fields_stay_flat() {
        let mut packet = MoveBroadcast {
            pose: MovePose {
                sprint: false,
                id: "guest".into(),
                position: vec![1.0, 2.0, 3.0],
                rotation: 1.5,
                server_seq: 7,
                server_time: 42,
                client_seq: Some(11),
            },
            avatar: "witch.glb".into(),
            avatar_height_scale: Some(1.0),
            nickname: "Guest".into(),
        };
        let pose = serde_json::to_value(&packet.pose).unwrap();
        assert_eq!(
            pose,
            serde_json::json!({
                "id": "guest", "position": [1.0, 2.0, 3.0], "rotation": 1.5,
                "serverSeq": 7, "serverTime": 42, "clientSeq": 11
            })
        );
        let mut full = serde_json::to_value(&packet).unwrap();
        let fields = full.as_object_mut().unwrap();
        assert_eq!(fields.remove("avatar").unwrap(), "witch.glb");
        assert_eq!(fields.remove("nickname").unwrap(), "Guest");
        assert_eq!(fields.remove("avatarHeightScale").unwrap(), 1.0);
        assert_eq!(full, pose);
        let legacy: MovePayload = serde_json::from_value(pose).unwrap();
        assert!(!legacy.sprint);
        packet.pose.sprint = true;
        for data in [
            serde_json::to_value(&packet.pose).unwrap(),
            serde_json::to_value(&packet).unwrap(),
        ] {
            assert!(serde_json::from_value::<MovePayload>(data).unwrap().sprint);
        }
    }

    #[test]
    fn academy_rosters_have_exact_room_names() {
        for name in [
            "math", "piano", "chess", "museum", "agora", "compute", "garden", "life",
        ] {
            let channel = format!("1/academy/{name}");
            let room = PresenceRoom::parse(&channel).unwrap();
            assert_eq!(room, PresenceRoom::Academy(name));
            assert_eq!(room.to_string(), channel);
            assert_ne!(
                space_room_name(room),
                space_room_name(PresenceRoom::Space(1))
            );
        }
        for raw in [
            "1/academy/",
            "2/academy/math",
            "1/academy/Math",
            "1/academy/chess/3",
        ] {
            assert!(PresenceRoom::parse(raw).is_none());
        }
    }

    #[test]
    fn world_presence_uses_distinct_canonical_channels() {
        let sandbox = PresenceRoom::World(1, 3);
        assert_eq!(PresenceRoom::parse("1/world/3"), Some(sandbox));
        assert_eq!(sandbox.to_string(), "1/world/3");
        for other in [
            PresenceRoom::Space(1),
            PresenceRoom::Space(3),
            PresenceRoom::World(1, 2),
            PresenceRoom::World(2, 3),
        ] {
            assert_ne!(space_room_name(sandbox), space_room_name(other));
            for compact in [true, false] {
                assert_ne!(
                    movement_room(sandbox, compact),
                    movement_room(other, compact)
                );
            }
        }
        for invalid in [
            "0/world/1",
            "01/world/3",
            " 1/world/1",
            "1/world/0",
            "1/world/4",
            "1/world/03",
            "1/world/2/link",
            "4294967296/world/2",
            "1/world/3:move",
        ] {
            assert_eq!(PresenceRoom::parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn newest_socket_supersedes_same_browser_presence_in_room() {
        let token = "01234567-89ab-cdef-0123-456789abcdef";
        let mut clients = HashMap::new();

        let mut old_same_room = ClientRecord::new();
        old_same_room.room_id = Some(PresenceRoom::Space(1));
        old_same_room.presence_token = Some(token.to_string());
        old_same_room.motion = Some(Motion {
            target: [1.0, 0.0, 0.0],
            speed: 1.0,
        });
        clients.insert("old".to_string(), old_same_room);

        let mut other_browser = ClientRecord::new();
        other_browser.room_id = Some(PresenceRoom::Space(1));
        other_browser.presence_token = Some("fedcba98-7654-3210-fedc-ba9876543210".to_string());
        clients.insert("other".to_string(), other_browser);

        let mut same_browser_other_room = ClientRecord::new();
        same_browser_other_room.room_id = Some(PresenceRoom::Space(2));
        same_browser_other_room.presence_token = Some(token.to_string());
        clients.insert("other-room".to_string(), same_browser_other_room);

        let mut current = ClientRecord::new();
        current.room_id = Some(PresenceRoom::Space(1));
        current.presence_token = Some(token.to_string());
        clients.insert("current".to_string(), current);

        let superseded = supersede_duplicate_presence(
            &mut clients,
            "current",
            PresenceRoom::Space(1),
            Some(token),
        );

        assert_eq!(superseded, vec!["old"]);
        assert_eq!(clients["old"].room_id, None);
        assert!(clients["old"].motion.is_none());
        assert_eq!(clients["current"].room_id, Some(PresenceRoom::Space(1)));
        assert_eq!(clients["other"].room_id, Some(PresenceRoom::Space(1)));
        assert_eq!(clients["other-room"].room_id, Some(PresenceRoom::Space(2)));
    }
}
