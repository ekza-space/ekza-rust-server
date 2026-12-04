//! Room state schema + hard limits. Anything the server re-broadcasts to other
//! browsers is validated here first; this is the only place that decides what
//! a "link" or "model" may point at.

use serde::{Deserialize, Serialize};

pub const MAX_OBJECTS: usize = 200;
pub const MAX_ID_LEN: usize = 64;
pub const MAX_LABEL_LEN: usize = 64;
pub const MAX_COLOR_LEN: usize = 16;
pub const MAX_URL_LEN: usize = 512;
pub const MAX_FILE_NAME_LEN: usize = 128;
pub const MAX_ENV_LEN: usize = 64;
pub const MAX_COORD: f32 = 10_000.0;

pub const ALLOWED_KINDS: &[&str] = &[
    "sphere",
    "cube",
    "torus",
    "cone",
    "link",
    "model",
    "experience",
];

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomAssetInstance {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub position: Vec<f32>,
    pub rotation: Vec<f32>,
    pub scale: Vec<f32>,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_in_new_tab: Option<bool>,
    /// Remote model location (`https://` or `ipfs://`). Inline `data:` URLs are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_data_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomProgramState {
    pub version: u8,
    pub environment_id: String,
    pub objects: Vec<RoomAssetInstance>,
    pub updated_at: u64,
}

impl RoomProgramState {
    pub fn empty(now_ms: u64) -> Self {
        Self {
            version: 1,
            environment_id: "cosmic-grass".to_string(),
            objects: Vec::new(),
            updated_at: now_ms,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("unsupported state version {0}")]
    Version(u8),
    #[error("environmentId too long")]
    Environment,
    #[error("too many objects ({0} > {MAX_OBJECTS})")]
    TooManyObjects(usize),
    #[error("object {0}: {1}")]
    Object(usize, &'static str),
}

fn check_vec3(v: &[f32]) -> bool {
    v.len() == 3 && v.iter().all(|n| n.is_finite() && n.abs() <= MAX_COORD)
}

fn allowed_link(url: &str) -> bool {
    url.len() <= MAX_URL_LEN
        && (url.starts_with("https://") || url.starts_with("http://"))
        && !url.chars().any(char::is_control)
}

fn allowed_model(url: &str) -> bool {
    url.len() <= MAX_URL_LEN
        && (url.starts_with("https://") || url.starts_with("ipfs://"))
        && !url.chars().any(char::is_control)
}

fn allowed_manifest(value: &str) -> bool {
    if value.len() > MAX_URL_LEN
        || !(value.starts_with("https://") || value.starts_with("http://"))
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
}

// Legacy clients spread unknown version fields when editing full snapshots.
// Therefore both the document version and explicit writer support are required.
pub(super) fn supports_room_write(stored: u8, incoming: u8, writer: Option<u8>) -> bool {
    incoming >= stored && incoming <= writer.unwrap_or(1)
}

pub fn validate_room_state(state: &RoomProgramState) -> Result<(), ValidationError> {
    if !matches!(state.version, 1 | 2) {
        return Err(ValidationError::Version(state.version));
    }
    if state.environment_id.len() > MAX_ENV_LEN {
        return Err(ValidationError::Environment);
    }
    if state.objects.len() > MAX_OBJECTS {
        return Err(ValidationError::TooManyObjects(state.objects.len()));
    }
    let mut object_ids = std::collections::HashSet::new();
    for (i, o) in state.objects.iter().enumerate() {
        let err = |m| ValidationError::Object(i, m);
        if o.id.is_empty() || o.id.len() > MAX_ID_LEN {
            return Err(err("bad id"));
        }
        if !ALLOWED_KINDS.contains(&o.kind.as_str()) {
            return Err(err("unknown kind"));
        }
        if state.version == 2 && !object_ids.insert(&o.id) {
            return Err(err("duplicate object id"));
        }
        if o.kind == "experience" {
            let valid_release = o.release_id.as_ref().is_some_and(|release| {
                release.len() == 64
                    && release
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
            if state.version != 2 || !valid_release {
                return Err(err(
                    "experience requires v2 and a lowercase SHA-256 releaseId",
                ));
            }
            if o.manifest_url
                .as_deref()
                .is_some_and(|url| !allowed_manifest(url))
            {
                return Err(err("invalid community release manifest URL"));
            }
        } else if o.release_id.is_some() || o.manifest_url.is_some() {
            return Err(err("release only applies to an experience"));
        }
        if o.label.len() > MAX_LABEL_LEN {
            return Err(err("label too long"));
        }
        if o.color.len() > MAX_COLOR_LEN {
            return Err(err("color too long"));
        }
        if !check_vec3(&o.position) || !check_vec3(&o.rotation) || !check_vec3(&o.scale) {
            return Err(err("bad transform"));
        }
        if let Some(url) = &o.link_url {
            if !url.is_empty() && !allowed_link(url) {
                return Err(err("link must be http(s) and <= 512 chars"));
            }
        }
        if let Some(url) = &o.model_data_url {
            if !allowed_model(url) {
                return Err(err("model must be https:// or ipfs:// (no inline data)"));
            }
        }
        if let Some(name) = &o.model_file_name {
            if name.len() > MAX_FILE_NAME_LEN {
                return Err(err("model file name too long"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(kind: &str) -> RoomAssetInstance {
        RoomAssetInstance {
            id: "a".into(),
            kind: kind.into(),
            label: "x".into(),
            position: vec![0.0, 1.0, 2.0],
            rotation: vec![0.0, 0.0, 0.0],
            scale: vec![1.0, 1.0, 1.0],
            color: "#fff".into(),
            link_url: None,
            open_in_new_tab: None,
            model_data_url: None,
            model_file_name: None,
            release_id: None,
            manifest_url: None,
        }
    }

    fn state(objects: Vec<RoomAssetInstance>) -> RoomProgramState {
        RoomProgramState {
            version: 1,
            environment_id: "studio-grid".into(),
            objects,
            updated_at: 0,
        }
    }

    #[test]
    fn accepts_sane_state() {
        let mut link = obj("link");
        link.link_url = Some("https://ekza.io".into());
        let mut model = obj("model");
        model.model_data_url = Some("ipfs://bafy".into());
        assert_eq!(
            validate_room_state(&state(vec![obj("cube"), link, model])),
            Ok(())
        );
    }

    #[test]
    fn rejects_javascript_links_and_inline_models() {
        let mut link = obj("link");
        link.link_url = Some("javascript:alert(1)".into());
        assert!(validate_room_state(&state(vec![link])).is_err());

        let mut model = obj("model");
        model.model_data_url = Some("data:model/gltf-binary;base64,AAAA".into());
        assert!(validate_room_state(&state(vec![model])).is_err());
    }

    #[test]
    fn rejects_garbage_transforms_kinds_and_size() {
        let mut bad = obj("cube");
        bad.position = vec![f32::NAN, 0.0, 0.0];
        assert!(validate_room_state(&state(vec![bad])).is_err());
        assert!(validate_room_state(&state(vec![obj("exploit")])).is_err());
        let many = (0..=MAX_OBJECTS).map(|_| obj("cube")).collect();
        assert!(matches!(
            validate_room_state(&state(many)),
            Err(ValidationError::TooManyObjects(_))
        ));
        let mut s = state(vec![]);
        s.version = 3;
        assert!(validate_room_state(&s).is_err());
    }

    #[test]
    fn immutable_game_placement_requires_v2() {
        let mut game = obj("experience");
        game.release_id = Some("01ab".repeat(16));
        let mut room = state(vec![game]);
        assert!(validate_room_state(&room).is_err());
        room.version = 2;
        assert_eq!(validate_room_state(&room), Ok(()));
        room.objects[0].manifest_url = Some("https://cdn.example/game/manifest.json".into());
        assert_eq!(validate_room_state(&room), Ok(()));
        room.objects[0].manifest_url = Some("http://cdn.example/game/manifest.json".into());
        assert!(validate_room_state(&room).is_err());
        room.objects[0].manifest_url = None;
        room.objects[0].release_id = Some("https://some-game.test/entry.js".into());
        assert!(validate_room_state(&room).is_err());
        room.objects[0].release_id = None;
        assert!(validate_room_state(&room).is_err());
    }

    #[test]
    fn requires_web_manifest_without_credentials_or_fragments() {
        for url in [
            "https://studio.example/r.json",
            "http://127.0.0.1:7127/r",
            "http://[::1]:8080/r",
        ] {
            assert!(allowed_manifest(url), "{url}");
        }
        for url in [
            "http://example.test/r",
            "https://me:pass@cdn.example/r",
            "https://example.test/r#fragment",
            "data:application/json,123",
            "/r",
            "https://local host/r",
        ] {
            assert!(!allowed_manifest(url), "{url}");
        }
    }

    #[test]
    fn prevents_legacy_writers_replacing_an_upgraded_room() {
        assert!(supports_room_write(1, 1, None));
        assert!(supports_room_write(1, 2, Some(2)));
        assert!(supports_room_write(2, 2, Some(2)));
        assert!(!supports_room_write(2, 2, None));
        assert!(!supports_room_write(2, 1, Some(2)));
    }
}
