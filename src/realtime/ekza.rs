//! Space's account and catalogue boundary. Registry credentials never enter presence.
use super::*;
mod profiles;
pub(super) use profiles::Profiles;
use serde_json::{json, Value};
use socketioxide::extract::AckSender;
use std::time::Instant;
use tokio::sync::Mutex;

pub const PREFIX: &str = "ekza-v2:";
pub(super) fn display_name(account: &Value) -> &str {
    account["displayName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| account["username"].as_str())
        .unwrap_or("Guest")
}

const PROJECT: &str = "ekza-space";
const PROFILE: &str = "vrm-humanoid-v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Rendition {
    pub platform: String,
    pub profile: String,
    pub format: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub download_url: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Avatar {
    pub id: String,
    pub revision_id: String,
    pub name: String,
    pub thumbnail_url: Option<String>,
    pub license: Value,
    pub rendition: Rendition,
}
impl Avatar {
    pub fn reference(&self) -> String {
        format!(
            "{PREFIX}{}",
            serde_json::to_string(&self.rendition).expect("rendition serializes")
        )
    }
}
type CatalogueCache = Arc<Mutex<Option<(Instant, Vec<Avatar>)>>>;

#[derive(Clone)]
pub struct Registry {
    base: String,
    http: reqwest::Client,
    cache: CatalogueCache,
}
#[derive(Debug)]
pub struct Failure(pub u16, pub &'static str);
type Result<T> = std::result::Result<T, Failure>;

impl Registry {
    pub fn new(base: String) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(12))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("HTTP client"),
            cache: Arc::new(Mutex::new(None)),
        }
    }
    pub(super) async fn request(
        &self,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> Result<Value> {
        if self.base.is_empty() {
            return Err(Failure(
                503,
                "Ekza connection is not configured on this Space server.",
            ));
        }
        let mut req = if let Some(body) = body {
            self.http.post(format!("{}{path}", self.base)).json(&body)
        } else {
            self.http.get(format!("{}{path}", self.base))
        };
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let mut res = req
            .send()
            .await
            .map_err(|_| Failure(503, "Registry is unavailable. Try again."))?;
        if !res.status().is_success() {
            return Err(Failure(
                res.status().as_u16(),
                "Registry refused this request. Reconnect if your connection expired.",
            ));
        }
        if res
            .headers()
            .get("x-studio-status")
            .is_some_and(|v| v == "unavailable")
        {
            return Err(Failure(503, "Catalogue is temporarily incomplete."));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|_| Failure(503, "Registry response was interrupted."))?
        {
            if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
                return Err(Failure(502, "Registry response is too large."));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| Failure(502, "Registry returned invalid JSON."))
    }
    pub async fn catalogue(&self, force: bool) -> Result<Vec<Avatar>> {
        let mut cache = self.cache.lock().await;
        if !force {
            if let Some((at, items)) = &*cache {
                if at.elapsed() < Duration::from_secs(60) {
                    return Ok(items.clone());
                }
            }
        }
        let v = self
            .request(
                "/v2/avatars?project=ekza-space&platform=universal&profile=vrm-humanoid-v1",
                None,
                None,
            )
            .await?;
        if v["schema"] != "ekza.avatar.catalog.v2"
            || v["count"].as_u64() != v["items"].as_array().map(|a| a.len() as u64)
        {
            return Err(Failure(502, "Incomplete catalogue."));
        }
        let items = parse_items(&v["items"], &self.base)?;
        *cache = Some((Instant::now(), items.clone()));
        Ok(items)
    }
    pub(super) async fn session(&self, token: &str) -> Result<Value> {
        if !(32..=256).contains(&token.len()) {
            return Err(Failure(401, "Reconnect your Ekza account."));
        }
        let value = self
            .request("/v1/account/session", Some(json!({})), Some(token))
            .await?;
        if value["projectId"] != PROJECT
            || !value["account"]["id"].as_str().is_some_and(uuid)
            || value["account"]["username"].as_str().is_none()
            || value["expiresAt"].as_str().is_none()
        {
            return Err(Failure(502, "Invalid Space session."));
        }
        Ok(value)
    }
}
fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
pub fn parse_items(value: &Value, base: &str) -> Result<Vec<Avatar>> {
    let items = value
        .as_array()
        .ok_or(Failure(502, "Invalid catalogue items."))?;
    let mut result = Vec::new();
    for item in items {
        let renditions = item["renditions"]
            .as_array()
            .ok_or(Failure(502, "Invalid renditions."))?;
        let support = item["projectSupport"]
            .as_array()
            .ok_or(Failure(502, "Invalid approvals."))?;
        if item["access"] != "free"
            || item["origin"]["kind"] != "studio"
            || !support.iter().any(|s| {
                s["projectId"] == PROJECT
                    && s["platform"] == "universal"
                    && s["profile"] == PROFILE
                    && s["status"] == "approved"
            })
        {
            continue;
        }
        let bad = || Failure(502, "Invalid approved Space rendition.");
        let id = item["id"]
            .as_str()
            .filter(|s| s.strip_prefix("ekza:avatar:").is_some_and(uuid))
            .ok_or_else(bad)?;
        let revision = item["origin"]["revisionId"]
            .as_str()
            .filter(|s| uuid(s))
            .ok_or_else(bad)?;
        let found: Vec<_> = renditions
            .iter()
            .filter(|r| r["platform"] == "universal" && r["profile"] == PROFILE)
            .collect();
        if found.len() != 1 {
            return Err(bad());
        }
        let r: Rendition = serde_json::from_value(found[0].clone()).map_err(|_| bad())?;
        if !["vrm0", "vrm1"].contains(&r.format.as_str())
            || r.sha256.len() != 64
            || !r
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !(20..=50 * 1024 * 1024).contains(&r.size_bytes)
            || r.download_url != format!("{base}/v1/studio/assets/{}/rendition", r.sha256)
        {
            return Err(bad());
        }
        if item["license"]["text"].as_str().is_none()
            || item["license"]["attribution"].as_str().is_none()
        {
            return Err(bad());
        }
        if result.iter().any(|a: &Avatar| a.id == id) {
            return Err(Failure(502, "Ambiguous Space release."));
        }
        result.push(Avatar {
            id: id.into(),
            revision_id: revision.into(),
            name: item["name"].as_str().ok_or_else(bad)?.into(),
            thumbnail_url: item["thumbnailUrl"].as_str().map(String::from),
            license: item["license"].clone(),
            rendition: r,
        });
    }
    Ok(result)
}

#[derive(Default)]
pub struct AccountState {
    pub token: Option<String>,
    pub session: Option<Value>,
    pub avatar: Option<Avatar>,
    pub device: Option<String>,
    pub gate: Arc<Mutex<()>>,
    pub trail_gate: Arc<Mutex<()>>,
    pub wardrobe_gate: Arc<Mutex<()>>,
}

// Never forward arbitrary paths, headers, or a browser-supplied credential.
// Registry checks the active link and actual owner in the save transaction.
#[derive(Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TrailOperation {
    Open {
        share_id: String,
    },
    Load {
        account_id: String,
        room: u32,
    },
    List {
        account_id: String,
    },
    Save {
        account_id: String,
        room: u32,
        revision: u32,
        code: String,
    },
    Publish {
        account_id: String,
        room: u32,
        revision: u32,
    },
    Unpublish {
        account_id: String,
        room: u32,
        revision: u32,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WardrobeOperation {
    Load { account_id: String },
    Save { account_id: String, avatar: String },
}

enum MapKind {
    Trail,
    World,
}

async fn map_request(
    state: &ClientsState,
    id: &str,
    operation: TrailOperation,
    kind: MapKind,
) -> Result<Value> {
    let data =
        serde_json::to_value(&operation).map_err(|_| Failure(400, "Invalid trail request."))?;
    let (endpoint, max_room) = match kind {
        MapKind::Trail => ("/v1/account/space/trails", 9_999_999),
        MapKind::World => ("/v1/account/space/worlds", 3),
    };
    let room = data["room"].as_u64();
    let invalid = data["code"].as_str().is_some_and(|s| match kind {
        MapKind::Trail => s.len() != 68 || !s.starts_with("sky1-"),
        MapKind::World => {
            !(5..=6149).contains(&s.len())
                || (s.len() - 5) % 3 != 0
                || !s.starts_with(&format!("oi1-{}", room.unwrap_or(0)))
                || !s
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        }
    });
    if invalid || room.is_some_and(|r| !(1..=max_room).contains(&r)) {
        return Err(Failure(422, "Invalid map data."));
    }
    if let TrailOperation::Open { share_id } = operation {
        if !uuid(&share_id) {
            return Err(Failure(422, "Invalid trail link."));
        }
        return state.registry.request(endpoint, Some(data), None).await;
    }
    account_request(state, id, endpoint, data).await
}

pub(super) async fn account_request(
    state: &ClientsState,
    id: &str,
    endpoint: &'static str,
    data: Value,
) -> Result<Value> {
    let token = {
        let clients = state.inner.read().await;
        let rec = clients.get(id).ok_or(Failure(410, "Disconnected."))?;
        if rec.ekza.session.as_ref().map(|s| &s["account"]["id"]) != Some(&data["accountId"]) {
            return Err(Failure(401, "Connect the same Ekza account again."));
        }
        rec.ekza
            .token
            .clone()
            .ok_or(Failure(401, "Connect your Ekza account."))?
    };
    let response = state
        .registry
        .request(endpoint, Some(data), Some(&token))
        .await;
    let clients = state.inner.read().await;
    if clients.get(id).and_then(|c| c.ekza.token.as_ref()) != Some(&token) {
        return Err(Failure(401, "The active account changed."));
    }
    response
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Request {
    EditIdentity {
        #[serde(rename = "accountId")]
        account_id: String,
        handle: String,
        #[serde(rename = "displayName")]
        display_name: String,
        listed: bool,
    },
    FindPlayers {
        #[serde(rename = "accountId")]
        account_id: String,
        query: String,
    },
    PlayerCard {
        target: String,
    },
    SaveCard {
        #[serde(rename = "accountId")]
        account_id: String,
        settings: profiles::Settings,
    },
    Catalogue,
    SpaceProps,
    SpaceWardrobe {
        operation: WardrobeOperation,
    },
    SpaceTrail {
        operation: TrailOperation,
    },
    SpaceWorld {
        operation: TrailOperation,
    },
    Device,
    Poll {
        #[serde(rename = "deviceCode")]
        device_code: String,
    },
    Session {
        token: String,
    },
    Library,
    Logout,
    Clear {
        avatar: String,
    },
    Equip {
        id: String,
        #[serde(rename = "revisionId")]
        revision_id: String,
        sha256: String,
    },
}

pub async fn on_request(
    s: SocketRef,
    io: SocketIo,
    state: State<ClientsState>,
    TryData(payload): TryData<Request>,
    ack: AckSender,
) {
    let id = s.id.to_string();
    let gate = {
        let mut clients = state.inner.write().await;
        let Some(rec) = clients.get_mut(&id) else {
            return;
        };
        // Saving an appearance must not consume the request needed to clear
        // the previous equip or sign out. Keep both budgets bounded.
        let wardrobe = matches!(payload, Ok(Request::SpaceWardrobe { .. }));
        let budget = if wardrobe {
            &mut rec.wardrobe_limits
        } else {
            &mut rec.ekza_limits
        };
        if !budget.try_take() {
            let _ = ack
                .send(&json!({"ok":false,"status":429,"error":"Please wait before trying again."}));
            return;
        }
        if wardrobe {
            rec.ekza.wardrobe_gate.clone()
        } else if matches!(
            payload,
            Ok(Request::SpaceTrail { .. } | Request::SpaceWorld { .. })
        ) {
            rec.ekza.trail_gate.clone()
        } else {
            rec.ekza.gate.clone()
        }
    };
    let Ok(request) = payload else {
        let _ = ack.send(&json!({"ok":false,"status":400,"error":"Invalid Ekza request."}));
        return;
    };
    let Ok(_gate) = gate.try_lock() else {
        let _ = ack.send(&json!({"ok":false,"status":429,"error":"An Ekza request is already in progress. Please retry."}));
        return;
    };
    let changes_presence = matches!(
        request,
        Request::Session { .. }
            | Request::Equip { .. }
            | Request::Logout
            | Request::Clear { .. }
            | Request::Library
    );
    let result = execute(&state, &io, &id, request).await;
    // Refresh presence after both success and explicit revocation, never expose tokens.
    if changes_presence {
        broadcast(&io, &state, &id).await;
    }
    let response = match result {
        Ok(data) => json!({"ok":true,"data":data}),
        Err(Failure(status, error)) => json!({"ok":false,"status":status,"error":error}),
    };
    let _ = ack.send(&response);
}
async fn execute(state: &ClientsState, io: &SocketIo, id: &str, req: Request) -> Result<Value> {
    let registry = &state.registry;
    match req {
        Request::EditIdentity {
            account_id,
            handle,
            display_name,
            listed,
        } => profiles::identity(state, io, id, account_id, handle, display_name, listed).await,
        Request::FindPlayers { account_id, query } => {
            profiles::search(state, id, account_id, query).await
        }
        Request::PlayerCard { target } => profiles::card(state, id, target).await,
        Request::SaveCard {
            account_id,
            settings,
        } => profiles::save(state, id, account_id, settings).await,
        Request::SpaceWardrobe { operation } => {
            if let WardrobeOperation::Save { avatar, .. } = &operation {
                if avatar.len() > 64
                    || !["hub:", "builtin:", "ekza:avatar:"]
                        .iter()
                        .any(|prefix| avatar.starts_with(prefix))
                {
                    return Err(Failure(422, "Choose a Space avatar."));
                }
            }
            let data = serde_json::to_value(operation)
                .map_err(|_| Failure(400, "Invalid avatar request."))?;
            let reply = account_request(state, id, "/v1/account/space/wardrobe", data).await?;
            Ok(json!({"avatar":reply["avatar"]}))
        }
        Request::SpaceTrail { operation } => {
            map_request(state, id, operation, MapKind::Trail).await
        }
        Request::SpaceWorld { operation } => {
            map_request(state, id, operation, MapKind::World).await
        }
        Request::SpaceProps => Ok(json!({"owned": super::props::library(state,id).await?})),
        Request::Catalogue => Ok(json!({"items":registry.catalogue(false).await?})),
        Request::Device => {
            let v = registry
                .request(
                    "/v1/account/device",
                    Some(json!({"projectId":PROJECT,"scope":"space-session"})),
                    None,
                )
                .await?;
            let code = v["deviceCode"]
                .as_str()
                .filter(|s| (32..=128).contains(&s.len()))
                .ok_or(Failure(502, "Invalid connection code."))?;
            let mut clients = state.inner.write().await;
            if let Some(rec) = clients.get_mut(id) {
                rec.ekza.device = Some(code.into());
            }
            Ok(v)
        }
        Request::Poll { device_code } => {
            if state
                .inner
                .read()
                .await
                .get(id)
                .is_none_or(|r| r.ekza.device.as_deref() != Some(&device_code))
            {
                return Err(Failure(410, "Start a new connection."));
            }
            let v = registry
                .request(
                    "/v1/account/device/poll",
                    Some(json!({"deviceCode":device_code})),
                    None,
                )
                .await?;
            if v["status"] == "approved"
                && (v["scope"] != "space-session" || v["projectId"] != PROJECT)
            {
                return Err(Failure(401, "The connection does not allow Space sign-in."));
            }
            Ok(v)
        }
        Request::Session { token } => match registry.session(&token).await {
            Ok(session) => {
                let mut clients = state.inner.write().await;
                let rec = clients.get_mut(id).ok_or(Failure(410, "Disconnected."))?;
                let changed = rec.ekza.session.as_ref().map(|s| &s["account"]["id"])
                    != Some(&session["account"]["id"]);
                let switching = changed && rec.ekza.session.is_some();
                if changed {
                    rec.ekza.avatar = None;
                    if !guest::bundled(&rec.info.avatar) {
                        rec.info.avatar = guest::DEFAULT.into();
                    }
                    rec.info.avatar_height_scale = None;
                }
                rec.info.nickname = truncate(display_name(&session["account"]), MAX_NICKNAME_LEN);
                rec.ekza.token = Some(token);
                rec.ekza.session = Some(session.clone());
                drop(clients);
                if switching {
                    super::friends::end_games(state, io, id).await;
                    super::homes::refresh_visits(state, io).await;
                }
                Ok(session)
            }
            Err(err) => {
                if err.0 == 401 || err.0 == 403 {
                    clear_account(state, io, id).await;
                }
                Err(err)
            }
        },
        Request::Library => {
            let token = state
                .inner
                .read()
                .await
                .get(id)
                .and_then(|r| r.ekza.token.clone())
                .ok_or(Failure(401, "Connect your Ekza account."))?;
            // Session permission and revocation are checked independently of catalogue availability.
            if let Err(err) = registry.session(&token).await {
                if err.0 == 401 || err.0 == 403 {
                    clear_account(state, io, id).await;
                }
                return Err(err);
            }
            let v = registry
                .request("/v1/account/library", None, Some(&token))
                .await?;
            if v["schema"] != "ekza.account.library.v1" || v["projectId"] != PROJECT {
                return Err(Failure(502, "Invalid library."));
            }
            Ok(json!({"items":parse_items(&v["items"], &registry.base)?}))
        }
        Request::Clear { avatar } => {
            if avatar.starts_with(PREFIX) {
                return Err(Failure(400, "Choose an approved avatar through equip."));
            }
            if let Some(rec) = state.inner.write().await.get_mut(id) {
                if rec.ekza.session.is_none() && !guest::bundled(&avatar) {
                    return Err(Failure(401, "Sign in to Ekza Hub to wear this avatar."));
                }
                rec.ekza.avatar = None;
                rec.info.avatar_height_scale = None;
                rec.info.avatar = truncate(&avatar, MAX_AVATAR_LEN);
            }
            Ok(json!({}))
        }
        Request::Logout => {
            clear_account(state, io, id).await;
            Ok(json!({}))
        }
        Request::Equip {
            id: avatar_id,
            revision_id,
            sha256,
        } => {
            // Session changes and equip use the same per-socket gate.
            if state
                .inner
                .read()
                .await
                .get(id)
                .is_none_or(|c| c.ekza.session.is_none())
            {
                return Err(Failure(401, "Sign in to Ekza Hub to wear this avatar."));
            }
            let avatar = registry
                .catalogue(false)
                .await?
                .into_iter()
                .find(|a| {
                    a.id == avatar_id
                        && a.revision_id == revision_id
                        && a.rendition.sha256 == sha256
                })
                .ok_or(Failure(
                    409,
                    "This Space version is no longer approved. Refresh the catalogue.",
                ))?;
            let reference = avatar.reference();
            let mut clients = state.inner.write().await;
            let rec = clients.get_mut(id).ok_or(Failure(410, "Disconnected."))?;
            rec.info.avatar = reference.clone();
            rec.info.avatar_height_scale = None;
            rec.ekza.avatar = Some(avatar.clone());
            Ok(json!({"avatar":avatar,"networkAvatar":reference}))
        }
    }
}
async fn clear_account(state: &ClientsState, io: &SocketIo, id: &str) {
    if let Some(rec) = state.inner.write().await.get_mut(id) {
        rec.ekza.token = None;
        rec.ekza.session = None;
        rec.ekza.device = None;
        rec.ekza.avatar = None;
        rec.info.nickname = "Guest".into();
        rec.info.avatar = guest::DEFAULT.into();
        rec.info.avatar_height_scale = None;
    }
    super::friends::end_games(state, io, id).await;
    super::homes::refresh_visits(state, io).await;
}
async fn broadcast(io: &SocketIo, state: &ClientsState, id: &str) {
    let value = state
        .inner
        .read()
        .await
        .get(id)
        .and_then(|r| r.room_id.map(|room| (room, r.info.clone())));
    if let Some((room, user_data)) = value {
        let _ = io
            .to(space_room_name(room))
            .emit(
                "new user",
                &NewUserBroadcast {
                    id: id.into(),
                    user_data,
                },
            )
            .await;
    }
}
/// Successful refresh revokes withdrawn releases. An outage never means an empty catalogue.
pub fn start_refresh(io: SocketIo, state: ClientsState) {
    use futures_util::{stream, StreamExt};
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(60));
        tick.tick().await;
        loop {
            tick.tick().await;
            let ids: Vec<_> = state.inner.read().await.keys().cloned().collect();
            if ids.is_empty() {
                continue;
            }
            let catalogue = state.registry.catalogue(true).await;
            stream::iter(ids)
                .for_each_concurrent(8, |id| {
                    refresh_client(&io, &state, id, catalogue.as_ref().ok().map(Vec::as_slice))
                })
                .await;
        }
    });
}
async fn refresh_client(
    io: &SocketIo,
    state: &ClientsState,
    id: String,
    catalogue: Option<&[Avatar]>,
) {
    let gate = state
        .inner
        .read()
        .await
        .get(&id)
        .map(|r| r.ekza.gate.clone());
    let Some(gate) = gate else { return };
    let _gate = gate.lock().await;
    let token = state
        .inner
        .read()
        .await
        .get(&id)
        .and_then(|r| r.ekza.token.clone());
    let mut revoked = None;
    if let Some(token) = token {
        if let Err(err) = state.registry.session(&token).await {
            if err.0 == 401 || err.0 == 403 {
                clear_account(state, io, &id).await;
                revoked = Some("account");
            }
        }
    }
    if let Some(items) = catalogue {
        let mut clients = state.inner.write().await;
        if let Some(rec) = clients.get_mut(&id) {
            if rec.ekza.avatar.as_ref().is_some_and(|a| {
                !items.iter().any(|b| {
                    a.id == b.id && a.revision_id == b.revision_id && a.rendition == b.rendition
                })
            }) {
                rec.ekza.avatar = None;
                rec.info.avatar = guest::DEFAULT.into();
                rec.info.avatar_height_scale = None;
                revoked = Some("avatar");
            }
        }
    }
    if let Some(kind) = revoked {
        if let Some(s) = io.sockets().into_iter().find(|s| s.id.to_string() == id) {
            let _ = s.emit("ekza revoked", &json!({"kind":kind}));
        }
        broadcast(io, state, &id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item() -> Value {
        json!({"id":"ekza:avatar:11111111-1111-4111-8111-111111111111","name":"Robert",
            "access":"free","origin":{"kind":"studio","revisionId":"22222222-2222-4222-8222-222222222222"},
            "license":{"text":"CC0","attribution":"Artist"},
            "renditions":[{"platform":"universal","profile":PROFILE,"format":"vrm1","sha256":"a".repeat(64),"sizeBytes":20,
                "downloadUrl":format!("https://registry.test/v1/studio/assets/{}/rendition","a".repeat(64))}],
            "projectSupport":[{"projectId":PROJECT,"platform":"universal","profile":PROFILE,"status":"approved"}]})
    }
    #[test]
    fn rejects_foreign_downloads_and_ambiguous_releases() {
        let a = item();
        assert_eq!(
            parse_items(&json!([a]), "https://registry.test")
                .unwrap()
                .len(),
            1
        );
        assert!(parse_items(&json!([a, a]), "https://registry.test").is_err());
        let mut wrong = a.clone();
        wrong["renditions"][0]["downloadUrl"] = json!("https://other.test/file.vrm");
        assert!(parse_items(&json!([wrong]), "https://registry.test").is_err());
    }
    #[test]
    fn ownership_or_another_projects_approval_is_not_a_free_space_grant() {
        let mut a = item();
        a["access"] = json!("owned");
        assert!(parse_items(&json!([a]), "https://registry.test")
            .unwrap()
            .is_empty());
        a["access"] = json!("free");
        a["projectSupport"][0]["projectId"] = json!("omoba");
        assert!(parse_items(&json!([a]), "https://registry.test")
            .unwrap()
            .is_empty());
    }
}
