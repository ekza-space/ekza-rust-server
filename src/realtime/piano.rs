//! A public performance belongs to one socket in the piano room. Presence
//! holds the programme only. Key frames go to visible neighbours, never to disk.
use super::{space_room_name, ClientsState, PresenceRoom};
use crate::limits::TokenBucket;
use serde::{Deserialize, Serialize};
use socketioxide::extract::{SocketRef, State, TryData};

const ROOM: PresenceRoom = PresenceRoom::Academy("piano");
const PREFIX: &str = "piano-keys:";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stage {
    title: String,
    hand: String,
    demo: bool,
}
impl Stage {
    fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && self.title.chars().count() <= 96
            && !self.title.chars().any(char::is_control)
            && matches!(self.hand.as_str(), "right" | "left" | "both" | "free")
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Announce {
    seq: u32,
    stage: Option<Stage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Watch {
    seq: u32,
    ids: Vec<String>,
}

// MIDI key, signed attack velocity (negative for left), strike number.
// Each packet replaces the entire chord, so a dropped release cannot latch a voice.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frame {
    seq: u32,
    keys: Vec<(u8, i8, u32)>,
}
impl Frame {
    fn valid(&self) -> bool {
        let mut seen = [false; 109];
        self.keys.len() <= 24
            && self.keys.iter().all(|&(key, v, _)| {
                (21..=108).contains(&key)
                    && (1..=127).contains(&v.unsigned_abs())
                    && !std::mem::replace(&mut seen[usize::from(key)], true)
            })
    }
}
pub(super) struct Stream {
    stage: u32,
    watch: u32,
    frame: u32,
    changes: TokenBucket,
    frames: TokenBucket,
    subscriptions: TokenBucket,
}
impl Default for Stream {
    fn default() -> Self {
        Self {
            stage: 0,
            watch: 0,
            frame: 0,
            changes: TokenBucket::new(12, 5.0),
            frames: TokenBucket::new(140, 90.0),
            subscriptions: TokenBucket::new(20, 8.0),
        }
    }
}

pub(super) fn clear(s: &SocketRef) {
    for room in s.rooms() {
        if room.starts_with(PREFIX) {
            s.leave(room);
        }
    }
}

pub(super) async fn watch(s: SocketRef, state: State<ClientsState>, TryData(data): TryData<Watch>) {
    let Ok(Watch { seq, ids }) = data else { return };
    if ids.len() > 5 || ids.iter().any(|id| id.len() > 64) {
        return;
    }
    let id = s.id.to_string();
    let _membership = state.presence_transition.read().await;
    let mut records = state.inner.write().await;
    let Some(rec) = records.get_mut(&id) else {
        return;
    };
    if rec.room_id != Some(ROOM)
        || seq <= rec.piano.watch
        || (!ids.is_empty() && !rec.piano.subscriptions.try_take())
    {
        return;
    }
    rec.piano.watch = seq;
    clear(&s);
    for other in ids {
        if other != id && records.get(&other).is_some_and(|r| r.room_id == Some(ROOM)) {
            s.join(format!("{PREFIX}{other}"));
        }
    }
}

pub(super) async fn announce(
    s: SocketRef,
    state: State<ClientsState>,
    TryData(data): TryData<Announce>,
) {
    let Ok(Announce { seq, stage }) = data else {
        return;
    };
    if stage.as_ref().is_some_and(|p| !p.valid()) {
        return;
    }
    let id = s.id.to_string();
    let _membership = state.presence_transition.read().await;
    {
        let mut records = state.inner.write().await;
        let Some(rec) = records.get_mut(&id) else {
            return;
        };
        if rec.room_id != Some(ROOM) || seq <= rec.piano.stage {
            return;
        }
        if stage.is_some() && !rec.piano.changes.try_take() {
            return;
        }
        rec.piano.stage = seq;
        if rec.info.piano == stage {
            return;
        }
        rec.info.piano.clone_from(&stage);
    }
    let patch = serde_json::json!({"id":id,"userData":{"piano":stage}});
    let _ = s.to(space_room_name(ROOM)).emit("new user", &patch).await;
}

pub(super) async fn frame(s: SocketRef, state: State<ClientsState>, TryData(data): TryData<Frame>) {
    let Ok(frame) = data else { return };
    if !frame.valid() {
        return;
    }
    let id = s.id.to_string();
    let _membership = state.presence_transition.read().await;
    {
        let mut records = state.inner.write().await;
        let Some(rec) = records.get_mut(&id) else {
            return;
        };
        if rec.room_id != Some(ROOM)
            || rec.info.piano.is_none()
            || frame.seq <= rec.piano.frame
            || !rec.piano.frames.try_take()
        {
            return;
        }
        rec.piano.frame = frame.seq;
    }
    let payload = serde_json::json!({"id":id,"seq":frame.seq,"keys":frame.keys});
    let _ = s
        .to(format!("{PREFIX}{id}"))
        .emit("piano keys", &payload)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_ranges_and_no_sender_spoofing() {
        let mut f = Frame {
            seq: 1,
            keys: vec![(21, -1, 1), (108, 127, 3)],
        };
        assert!(f.valid());
        f.keys.push((21, 4, 2));
        assert!(!f.valid());
        for note in [(0, 80, 2), (109, 80, 2), (21, -128, 3), (42, 0, 2)] {
            f.keys = vec![note];
            assert!(!f.valid());
        }
        assert!(serde_json::from_str::<Frame>(r#"{"id":"other","seq":1,"keys":[]}"#).is_err());
    }
}
