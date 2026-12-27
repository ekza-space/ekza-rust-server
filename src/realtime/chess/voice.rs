//! Private, transient signalling. Never put invitations, SDP or microphone
//! state in a club snapshot, spectator feed, game record or analytics event.
use super::*;
use serde_json::{json, Value};

#[derive(Default, Clone)]
pub(super) struct Call {
    joined: [bool; 2],
    epoch: u64,
    offered: bool,
    answered: bool,
}

#[derive(Deserialize)]
struct Message {
    table: u64,
    kind: String,
    epoch: Option<u64>,
    sdp: Option<String>,
}

impl Call {
    fn apply(&mut self, side: Color, msg: Message) -> Result<Value, Error> {
        let kind = msg.kind.as_str();
        match kind {
            "join" => self.joined[side as usize] = true,
            "leave" => {
                *self = Self {
                    epoch: self.epoch + 1,
                    ..Self::default()
                }
            }
            "offer" | "answer" if self.joined == [true, true] && msg.epoch == Some(self.epoch) => {
                let sdp = msg.sdp.ok_or("signal")?;
                let mut media = sdp.lines().filter(|l| l.starts_with("m="));
                if sdp.len() > 16384
                    || !media.next().is_some_and(|l| l.starts_with("m=audio "))
                    || media.next().is_some()
                {
                    return Err("signal");
                }
                match (kind, side, self.offered, self.answered) {
                    ("offer", Color::White, false, false) => self.offered = true,
                    ("answer", Color::Black, true, false) => self.answered = true,
                    _ => return Err("signal"),
                }
                return Ok(json!({"table":msg.table,"kind":kind,"epoch":self.epoch,"sdp":sdp}));
            }
            _ => return Err("signal"),
        }
        Ok(json!({"table":msg.table,"kind":"state","epoch":self.epoch,"joined":self.joined}))
    }
}

pub(super) fn listen(s: &SocketRef) {
    let quota = Arc::new(Mutex::new(TokenBucket::new(8, 0.6)));
    s.on(
        "voice",
        move |s: SocketRef,
              io: SocketIo,
              State(club): State<Club>,
              TryData(msg): TryData<Message>| {
            let allowed = quota.lock().is_ok_and(|mut q| q.try_take());
            async move {
                let Ok(msg) = msg else { return };
                let id = s.id.to_string();
                let Some(user) = club.identity(&id).await else {
                    return;
                };
                if !allowed && msg.kind != "leave" {
                    let _ = s.emit("voice-error", &msg.table);
                    return;
                }
                let table = msg.table;
                let response = club
                    .run(move |room| {
                        let t = room
                            .tables
                            .iter_mut()
                            .find(|t| t.id == table && t.playing())
                            .ok_or("seat")?;
                        let side = t.side(&id).ok_or("seat")?;
                        let seats = [t.white.as_ref().unwrap(), t.black.as_ref().unwrap()];
                        if seats[side as usize].account != user.account {
                            return Err("auth");
                        }
                        let ns = io.of(NS).ok_or("offline")?;
                        let state = matches!(msg.kind.as_str(), "join" | "leave");
                        if !allowed && !t.voice.joined[side as usize] {
                            return Err("rate");
                        }
                        let packet = t.voice.apply(side, msg)?;
                        for player in seats {
                            if player.id == id && !state {
                                continue;
                            }
                            if let Some(peer) =
                                player.id.parse().ok().and_then(|sid| ns.get_socket(sid))
                            {
                                let _ = peer.emit("voice", &packet);
                            }
                        }
                        Ok(())
                    })
                    .await;
                if response.is_err() {
                    let _ = s.emit("voice-error", &table);
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_players_must_opt_in_and_old_descriptions_cannot_be_replayed() {
        let mut call = Call::default();
        let msg = |kind: &str| Message {
            table: 1,
            kind: kind.into(),
            epoch: Some(0),
            sdp: Some("v=0\r\nm=audio 9 RTP/AVP 0\r\n".into()),
        };
        call.apply(Color::White, msg("join")).unwrap();
        assert!(call.apply(Color::White, msg("offer")).is_err());
        call.apply(Color::Black, msg("join")).unwrap();
        assert!(call.apply(Color::Black, msg("offer")).is_err());
        assert!(call
            .apply(
                Color::White,
                Message {
                    sdp: Some("m=video 9 RTP/AVP 0".into()),
                    ..msg("offer")
                }
            )
            .is_err());
        call.apply(Color::White, msg("offer")).unwrap();
        call.apply(Color::Black, msg("answer")).unwrap();
        call.apply(Color::Black, msg("leave")).unwrap();
        assert_eq!(call.joined, [false, false]);
        call.apply(Color::White, msg("join")).unwrap();
        call.apply(Color::Black, msg("join")).unwrap();
        assert!(call.apply(Color::White, msg("offer")).is_err());
    }
}
