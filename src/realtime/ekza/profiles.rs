//! Public cards are resolved from a live room socket, never from a supplied account name.
use super::*;
use std::path::PathBuf;
use tokio::fs;

#[derive(Default, Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    bio: String,
    show_date: bool,
    show_library: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Profiles {
    root: Option<PathBuf>,
    writes: Arc<Mutex<()>>,
}

impl Profiles {
    pub(crate) async fn open(data: &str) -> std::io::Result<Self> {
        let path = PathBuf::from(data).join("profiles");
        fs::create_dir_all(&path).await?;
        Ok(Self {
            root: Some(path),
            ..Default::default()
        })
    }

    fn path(&self, account: &str) -> Result<PathBuf> {
        let root = self
            .root
            .as_ref()
            .filter(|_| uuid(account))
            .ok_or(Failure(503, "Profiles unavailable."))?;
        Ok(root.join(format!("{account}.json")))
    }

    async fn read(&self, account: &str) -> Result<Settings> {
        match fs::read(self.path(account)?).await {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|_| Failure(503, "Invalid profile.")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(_) => Err(Failure(503, "Profile unavailable.")),
        }
    }

    async fn save(&self, account: &str, settings: &Settings) -> Result<()> {
        let path = self.path(account)?;
        let _lock = self.writes.lock().await;
        let error = || Failure(503, "Profile could not be saved.");
        if settings == &Settings::default() {
            return match fs::remove_file(path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(error()),
                _ => Ok(()),
            };
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(settings).map_err(|_| error())?)
            .await
            .map_err(|_| error())?;
        fs::rename(tmp, path).await.map_err(|_| error())
    }
}

fn room_of(
    clients: &HashMap<String, ClientRecord>,
    viewer: &str,
    target: &str,
) -> Result<PresenceRoom> {
    clients
        .get(viewer)
        .and_then(|c| c.room_id)
        .filter(|room| clients.get(target).and_then(|c| c.room_id) == Some(*room))
        .ok_or(Failure(404, "Player left the room."))
}

pub(super) async fn save(
    state: &ClientsState,
    viewer: &str,
    account: String,
    mut settings: Settings,
) -> Result<Value> {
    settings.bio = settings.bio.trim().to_owned();
    if settings.bio.chars().count() > 240
        || settings.bio.chars().any(|c| c.is_control() && c != '\n')
    {
        return Err(Failure(422, "Invalid profile text."));
    }
    let token = {
        let clients = state.inner.read().await;
        room_of(&clients, viewer, viewer)?;
        clients[viewer]
            .ekza
            .token
            .clone()
            .ok_or(Failure(401, "Sign in to Ekza."))?
    };
    let session = state.registry.session(&token).await?;
    if session["account"]["id"].as_str() != Some(&account) {
        return Err(Failure(403, "Account changed."));
    }
    // The calling socket holds its account gate throughout the write.
    state.profiles.save(&account, &settings).await?;
    Ok(json!({"saved":true}))
}

pub(super) async fn card(state: &ClientsState, viewer: &str, target: String) -> Result<Value> {
    let (room, token) = {
        let clients = state.inner.read().await;
        let room = room_of(&clients, viewer, &target)?;
        let Some(token) = clients[&target].ekza.token.clone() else {
            return Ok(json!({"member":false}));
        };
        (room, token)
    };
    let registry = &state.registry;
    let session = registry.session(&token).await?;
    let account = session["account"]["id"]
        .as_str()
        .ok_or(Failure(401, "Account unavailable."))?;
    let settings = state.profiles.read(account).await?;
    let own = viewer == target;
    let (date, library) = tokio::join!(
        async {
            if !own && !settings.show_date {
                return None;
            }
            let value = registry
                .request(
                    "/v1/account/space/member-date",
                    Some(json!({})),
                    Some(&token),
                )
                .await
                .ok()?;
            value["registeredOn"].as_str().map(str::to_owned)
        },
        async {
            if !own && !settings.show_library {
                return None;
            }
            let v = registry
                .request("/v1/account/library", None, Some(&token))
                .await
                .ok()?;
            if v["schema"] != "ekza.account.library.v1"
                || v["projectId"] != PROJECT
                || v["account"]["id"] != account
            {
                return None;
            }
            let avatars = parse_items(&v["items"], &registry.base).ok()?;
            Some(
                avatars
                    .into_iter()
                    .map(|a| json!({"id":a.id,"name":a.name}))
                    .collect::<Vec<_>>(),
            )
        }
    );
    let score = match state
        .profiles
        .root
        .as_deref()
        .and_then(|path| path.parent())
    {
        Some(data) => education::card(data, account).await,
        None => None,
    };
    // Recheck the privacy choices and both room memberships after network I/O.
    if state.profiles.read(account).await? != settings {
        return Err(Failure(409, "Profile changed."));
    }
    let clients = state.inner.read().await;
    if room_of(&clients, viewer, &target)? != room
        || clients[&target].ekza.token.as_ref() != Some(&token)
    {
        return Err(Failure(404, "Player left the room."));
    }
    let mut profile = json!({"member":true, "username":session["account"]["username"], "bio":settings.bio,
        "showDate":settings.show_date,"showLibrary":settings.show_library,
        "registeredOn":date,"avatars":library});
    for key in ["displayName", "handle", "tag"] {
        profile[key] = session["account"][key].clone();
    }
    if own {
        profile["listed"] = session["account"]["listed"].clone();
    }
    if let Some(value) = score {
        profile["education"] = value;
    }
    Ok(profile)
}

// Names are mutable. Authentication, saves and live room membership always use
// the verified account ID or socket ID, never a public handle.
pub(super) async fn identity(
    state: &ClientsState,
    io: &SocketIo,
    viewer: &str,
    owner: String,
    handle: String,
    name: String,
    listed: bool,
) -> Result<Value> {
    if handle.len() > 33 || name.chars().count() > 64 {
        return Err(Failure(422, "Invalid name."));
    }
    let body = json!({"accountId":owner,"handle":handle,"displayName":name,"listed":listed});
    let result = account_request(state, viewer, "/v1/account/space/identity", body).await?;
    if result["displayName"].as_str().is_none()
        || result["tag"].as_str().is_none()
        || result["handle"].as_str().is_none()
    {
        return Err(Failure(502, "Invalid player identity."));
    }
    let mut affected = Vec::new();
    {
        let mut clients = state.inner.write().await;
        for (id, rec) in clients.iter_mut() {
            let Some(session) = rec.ekza.session.as_mut() else {
                continue;
            };
            let account = &mut session["account"];
            if account["id"] != owner {
                continue;
            }
            for key in ["displayName", "handle", "listed", "tag"] {
                account[key] = result[key].clone();
            }
            rec.info.nickname = truncate(display_name(account), MAX_NICKNAME_LEN);
            affected.push(id.clone());
        }
    }
    for socket in io.sockets() {
        if affected.contains(&socket.id.to_string()) {
            let _ = socket.emit(
                "ekza identity",
                &json!({"accountId":owner,"identity":result}),
            );
        }
    }
    for id in affected {
        broadcast(io, state, &id).await;
    }
    Ok(result)
}

pub(super) async fn search(
    state: &ClientsState,
    viewer: &str,
    owner: String,
    query: String,
) -> Result<Value> {
    if query.trim().is_empty() || query.chars().count() > 65 {
        return Err(Failure(422, "Enter a name, @handle or #number."));
    }
    let result = account_request(
        state,
        viewer,
        "/v1/account/space/players",
        json!({"accountId":owner,"query":query}),
    )
    .await?;
    let clients = state.inner.read().await;
    let room = room_of(&clients, viewer, viewer)?;
    let mut items = Vec::new();
    for entry in result["items"]
        .as_array()
        .ok_or(Failure(502, "Directory unavailable."))?
        .iter()
        .take(20)
    {
        let Some(tag) = entry["tag"].as_str() else {
            continue;
        };
        let mut item =
            json!({"handle":entry["handle"],"displayName":entry["displayName"],"tag":tag});
        // Only give out a live card link when the existing room check can succeed.
        if let Some((id, _)) = clients.iter().find(|(_, c)| {
            c.room_id == Some(room)
                && c.ekza
                    .session
                    .as_ref()
                    .is_some_and(|s| s["account"]["tag"] == tag)
        }) {
            item["target"] = json!(id);
        }
        items.push(item);
    }
    Ok(json!({"items":items}))
}
