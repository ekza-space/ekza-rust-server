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
    if let Some(value) = score {
        profile["education"] = value;
    }
    Ok(profile)
}
