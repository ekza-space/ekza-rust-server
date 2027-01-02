//! Invitations live only on the current room server. The game code stays
//! here until the intended recipient accepts a single pending invitation.
use super::{account, store::Outcome, ClientRecord, ClientsState, Op, Request, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const LIFETIME: Duration = Duration::from_secs(120);
const COOLDOWN: Duration = Duration::from_secs(15);
const MAX_PENDING: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Game {
    Nightshift,
    Duel,
    Life,
}

pub(super) fn valid_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Game {
    pub(super) fn valid(self, arena: Option<&str>) -> bool {
        match (self, arena) {
            (Self::Life, None) => true,
            (Self::Duel, Some(id)) => valid_id(id),
            // Same logical route as the arena client. Only the directory
            // determines which actual network endpoint serves a node.
            (Self::Nightshift, Some(route)) => route.split_once('.').is_some_and(|(node, code)| {
                node.len() <= 40
                    && node.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    && node.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && code.len() == 12
                    && code.bytes().all(|b| {
                        b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&b.to_ascii_uppercase())
                    })
            }),
            _ => false,
        }
    }
}

struct Invitation {
    id: String,
    from: String,
    to: String,
    socket: String,
    game: Game,
    arena: Option<String>,
    expires: Instant,
}

impl Invitation {
    fn live(&self, clients: &HashMap<String, ClientRecord>) -> bool {
        clients
            .get(&self.socket)
            .and_then(account)
            .is_some_and(|a| a["tag"] == self.from)
    }
    fn between(&self, a: &str, b: &str) -> bool {
        self.from == a && self.to == b || self.from == b && self.to == a
    }
}

#[derive(Default)]
pub(crate) struct Games {
    pending: Vec<Invitation>,
    cooldown: HashMap<(String, String), Instant>,
}

// Verify the host as well as the joining player. A revoked Registry session
// may remain in the presence cache until the next background refresh.
pub(super) async fn verify_host(state: &ClientsState, recipient: &str, id: &str) -> Result<()> {
    let (token, tag, owner) = {
        let clients = state.inner.read().await;
        let invitations = state.invitations.lock().map_err(|_| "unavailable")?;
        let invite = invitations
            .pending
            .iter()
            .find(|i| i.id == id && i.to == recipient && i.expires > Instant::now())
            .ok_or("invite_expired")?;
        let host = clients.get(&invite.socket).ok_or("invite_expired")?;
        let owner = account(host)
            .filter(|a| a["tag"] == invite.from)
            .ok_or("invite_expired")?;
        (
            host.ekza.token.clone().ok_or("invite_expired")?,
            invite.from.clone(),
            owner["id"].clone(),
        )
    };
    let fresh = state
        .registry
        .session(&token)
        .await
        .map_err(|e| match e.0 {
            401 | 403 => "invite_expired",
            _ => super::registry_error(e),
        })?;
    if fresh["account"]["tag"] != tag || fresh["account"]["id"] != owner {
        return Err("invite_expired");
    }
    Ok(())
}

impl Games {
    pub(super) fn leave(&mut self, socket: &str, notify: &mut HashSet<String>) {
        self.pending.retain(|i| {
            if i.socket != socket {
                return true;
            }
            notify.extend([i.from.clone(), i.to.clone()]);
            false
        });
    }

    pub(super) fn apply(
        &mut self,
        socket: &str,
        me: &str,
        request: &Request,
        outcome: &mut Outcome,
        clients: &HashMap<String, ClientRecord>,
        now: Instant,
    ) -> Result<()> {
        self.pending.retain(|i| {
            if i.expires <= now {
                return false;
            }
            if !i.live(clients) {
                outcome.notify.extend([i.from.clone(), i.to.clone()]);
                return false;
            }
            true
        });
        self.cooldown.retain(|_, until| *until > now);
        let friends = outcome.response["friends"].as_array().ok_or("storage")?;
        let tag = request.tag.as_deref().unwrap_or_default();
        match request.op {
            Op::Remove => self.pending.retain(|i| !i.between(me, tag)),
            Op::Settings if request.online == Some(false) => self.pending.retain(|i| i.to != me),
            Op::LeaveGame => self.leave(socket, &mut outcome.notify),
            Op::Play => {
                let game = request.game.ok_or("invalid_request")?;
                if !friends
                    .iter()
                    .any(|f| f["tag"] == tag && f["online"] == true)
                    || !clients
                        .values()
                        .filter_map(account)
                        .any(|a| a["tag"] == tag)
                {
                    return Err("game_unavailable");
                }
                let pair = (me.to_owned(), tag.to_owned());
                if self.cooldown.contains_key(&pair)
                    || self.pending.iter().any(|i| i.between(me, tag))
                {
                    return Err("rate_limited");
                }
                // A duel has one opponent. Nightshift has three other seats.
                let sent = self.pending.iter().filter(|i| i.from == me);
                if sent.clone().count() >= 3
                    || sent.clone().any(|i| {
                        (i.socket == socket && (i.game != game || i.arena != request.arena))
                            || (game == Game::Duel && i.game == Game::Duel)
                    })
                    || self.pending.iter().filter(|i| i.to == tag).count() >= 12
                    || self.pending.len() >= MAX_PENDING
                    || self.cooldown.len() >= MAX_PENDING
                {
                    return Err("game_limit");
                }
                self.cooldown.insert(pair, now + COOLDOWN);
                self.pending.push(Invitation {
                    id: format!("{:032x}", rand::random::<u128>()),
                    from: me.into(),
                    to: tag.into(),
                    socket: socket.into(),
                    game,
                    arena: request.arena.clone(),
                    expires: now + LIFETIME,
                });
            }
            Op::DeclineGame | Op::CancelGame | Op::JoinGame => {
                let id = request.invitation.as_deref().ok_or("invalid_request")?;
                let index = self
                    .pending
                    .iter()
                    .position(|i| {
                        i.id == id
                            && if request.op == Op::CancelGame {
                                i.from == me
                            } else {
                                i.to == me
                            }
                    })
                    .ok_or("invite_expired")?;
                let invite = self.pending.remove(index);
                outcome
                    .notify
                    .extend([invite.from.clone(), invite.to.clone()]);
                if request.op == Op::JoinGame {
                    if !friends.iter().any(|f| f["tag"] == invite.from) {
                        return Err("invite_expired");
                    }
                    outcome.response = json!({"game":invite.game});
                    if let Some(arena) = invite.arena {
                        outcome.response["arena"] = Value::String(arena);
                    }
                    return Ok(());
                }
                if request.op == Op::DeclineGame {
                    outcome.declined = Some((invite.socket, invite.from, invite.id));
                }
            }
            _ => {}
        }

        let mut visible = Vec::new();
        for i in &self.pending {
            let sent = me == i.from;
            if sent || me == i.to {
                let peer = if sent { &i.to } else { &i.from };
                let ttl = (i.expires - now).as_nanos().div_ceil(1_000_000_000);
                visible.push(json!({"id":i.id,"game":i.game,"tag":peer,"sent":sent,"ttl":ttl}));
            }
        }
        if !visible.is_empty() {
            outcome.response["games"] = Value::Array(visible);
        }
        Ok(())
    }
}
