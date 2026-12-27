//! A public board snapshot in the math roster. No answers, grades, timers or history.
//! Other clients decide whether to take a copy. Nothing commands their local lesson.
use super::{space_room_name, ClientsState, PresenceRoom};
use serde::{Deserialize, Serialize};
use socketioxide::extract::{SocketRef, State, TryData};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Board {
    module: u8,
    x10: i16,
    volume: bool,
    quiz: bool,
}
impl Board {
    fn valid(self) -> bool {
        (1..=28).contains(&self.module) && (-1000..=1000).contains(&self.x10)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    study: Option<Board>,
}

pub(super) async fn change(
    s: SocketRef,
    state: State<ClientsState>,
    TryData(data): TryData<Update>,
) {
    let Ok(Update { study }) = data else { return };
    if study.is_some_and(|b| !b.valid()) {
        return;
    }
    let id = s.id.to_string();
    let room = PresenceRoom::Academy("math");
    let _membership = state.presence_transition.read().await;
    {
        let mut records = state.inner.write().await;
        let Some(rec) = records.get_mut(&id) else {
            return;
        };
        if rec.room_id != Some(room) || rec.info.study == study {
            return;
        }
        // Always allow opting out, even after a burst of slider changes.
        if study.is_some() && !rec.study_limits.try_take() {
            return;
        }
        rec.info.study = study;
    }
    let patch = serde_json::json!({"id":id, "userData":{"study":study}});
    if let Err(err) = s.to(space_room_name(room)).emit("new user", &patch).await {
        tracing::warn!(?err, "failed to publish study status");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_bounded_board_can_be_shared() {
        let mut board = Board {
            module: 12,
            x10: 20,
            volume: false,
            quiz: true,
        };
        assert!(board.valid());
        board.module = 29;
        assert!(!board.valid());
        board.module = 1;
        board.x10 = 32000;
        assert!(!board.valid());
        assert!(serde_json::from_str::<Update>(r#"{"id":"other","study":null}"#).is_err());
        assert!(serde_json::from_str::<Update>(
            r#"{"study":{"module":1,"x10":1,"volume":false,"quiz":true,"answer":1}}"#
        )
        .is_err());
    }
}
