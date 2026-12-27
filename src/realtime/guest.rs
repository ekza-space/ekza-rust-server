//! Data exposed by an isolated guest server. Never persist the projection.
use super::{ClientInfo, RoomErrorCode, RoomProgramRecord, UserDataPayload};

// Keep this in sync with Core's bundled defaultAvatars.ts, without accepting
// arbitrary URL suffixes, absolute references or account avatar descriptors.
const AVATARS: &[&str] = &[
    "/avatars/defaults/orbit.glb",
    "/avatars/defaults/orbit-kitten.glb",
    "/avatars/defaults/witch.glb",
    "/avatars/defaults/astronaut.glb",
    "/avatars/defaults/chad.glb",
    "/avatars/defaults/jennifer.glb",
    "/avatars/defaults/david.glb",
    "/avatars/defaults/dracula.glb",
    "/avatars/defaults/zombie.glb",
    "/avatars/defaults/kate.glb",
    "/avatars/defaults/old-moustache.glb",
    "/avatars/defaults/robert.glb",
];

const NAME: &str = "Guest";

pub(super) fn bundled(avatar: &str) -> bool {
    AVATARS.contains(&avatar)
}

pub(super) const DEFAULT: &str = AVATARS[0];

// The join handler can run before the first profile update. Existing peers
// should see a complete anonymous player even if no update ever arrives.
pub(super) fn initial_info() -> ClientInfo {
    ClientInfo {
        nickname: NAME.into(),
        avatar: AVATARS[0].into(),
        ..ClientInfo::default()
    }
}

pub(super) fn profile(mut data: UserDataPayload) -> UserDataPayload {
    data.nickname = Some(NAME.into());
    data.avatar_height_scale = None;
    if !data.avatar.as_deref().is_some_and(bundled) {
        data.avatar = Some(AVATARS[0].into());
    }
    data
}

pub(super) fn project(
    record: &mut RoomProgramRecord,
    expected: Option<u64>,
) -> Result<(), RoomErrorCode> {
    let state = &mut record.state;
    if Some(record.revision) != expected
        || (record.revision == 0 && !state.objects.is_empty())
        || !matches!(
            state.environment_id.as_str(),
            "cosmic-grass" | "studio-grid" | "empty-space"
        )
    {
        return Err(RoomErrorCode::Forbidden);
    }
    for (index, object) in state.objects.iter_mut().enumerate() {
        if !matches!(object.kind.as_str(), "cube" | "sphere" | "cone" | "torus")
            || !object.color.strip_prefix('#').is_some_and(|hex| {
                matches!(hex.len(), 3 | 6) && hex.bytes().all(|c| c.is_ascii_hexdigit())
            })
        {
            return Err(RoomErrorCode::Forbidden);
        }
        // A stored primitive may contain metadata from another editor. Only
        // expose the reviewed geometry, color and physics, even on re-request.
        object.id = format!("object-{index}");
        object.label = object.kind.clone();
        object.link_url = None;
        object.open_in_new_tab = None;
        object.model_data_url = None;
        object.model_file_name = None;
        object.release_id = None;
        object.manifest_url = None;
    }
    record.updated_by = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn room() -> RoomProgramRecord {
        serde_json::from_value(json!({
            "revision": 3, "updated_by": "private",
            "state": { "version": 3, "updatedAt": 1, "environmentId": "studio-grid",
              "objects": [{
                "id": "private-id", "kind":"cube", "label":"private-label", "physics":"spawn",
                "position":[0,0,0], "rotation":[0,0,0], "scale":[4,1,4], "color":"#bef",
                "linkUrl":"https://example.invalid/private", "openInNewTab":true,
                "modelDataUrl":"https://example.invalid/private", "modelFileName":"private.glb"
              }]
            }
        }))
        .unwrap()
    }

    #[test]
    fn projection_rejects_unreviewed_content_and_preserves_physics() {
        for expected in [None, Some(2), Some(4)] {
            assert_eq!(
                project(&mut room(), expected),
                Err(RoomErrorCode::Forbidden)
            );
        }
        for kind in ["link", "experience", "model"] {
            let mut record = room();
            record.state.objects[0].kind = kind.to_string();
            assert_eq!(project(&mut record, Some(3)), Err(RoomErrorCode::Forbidden));
        }
        let mut record = room();
        project(&mut record, Some(3)).unwrap();
        assert_eq!(record.state.objects[0].physics.as_deref(), Some("spawn"));
        assert!(!serde_json::to_string(&record).unwrap().contains("private"));
        super::super::validate_room_state(&record.state).unwrap();
    }

    #[test]
    fn a_guest_without_profile_data_is_visible_immediately() {
        let info = initial_info();
        assert_eq!(info.nickname, "Guest");
        assert_eq!(info.avatar, "/avatars/defaults/orbit.glb");
        assert_eq!(info.avatar_height_scale, None);
        assert_eq!(info.wallet, None);
    }

    #[test]
    fn profile_only_preserves_bundled_choices_and_private_presence_token() {
        let fallback = "/avatars/defaults/orbit.glb";
        for (input, expected) in AVATARS.iter().map(|&url| (url, url)).chain([
            ("/avatars/defaults/unknown.glb", fallback),
            ("https://invalid.example/private", fallback),
            ("/avatars/defaults/kate.glb?x", fallback),
        ]) {
            let p = profile(UserDataPayload {
                nickname: Some("private".into()),
                avatar: Some(input.into()),
                avatar_height_scale: Some(1.5),
                presence_token: Some("tab".into()),
            });
            assert_eq!(p.avatar.as_deref(), Some(expected));
            assert_eq!(p.nickname.as_deref(), Some("Guest"));
            assert_eq!(p.avatar_height_scale, None);
            assert_eq!(p.presence_token.as_deref(), Some("tab"));
        }
    }
}
