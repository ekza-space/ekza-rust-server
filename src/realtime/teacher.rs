//! Each teacher has a separate audience, presenter and outbound model worker.
//! The browser never receives an inference URL, provider key or worker secret.
use crate::limits::TokenBucket;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use socketioxide::{
    extract::{SocketRef, TryData},
    SocketIo,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

#[derive(Clone, Serialize)]
struct Turn {
    id: u64,
    question: String,
    answer: String,
}
struct Pending {
    id: u64,
    question: String,
}
#[derive(Default)]
struct Stage {
    worker: Option<SocketRef>,
    speaker: Option<SocketRef>,
    pin: Option<(String, Instant)>,
    pending: Option<Pending>,
    turns: Vec<Turn>,
    sequence: u64,
    revision: u64,
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum Command {
    Host {
        key: String,
        model: Option<String>,
        build: Option<String>,
    },
    Pair {
        pin: String,
    },
    Ask {
        question: String,
        language: String,
    },
    Answer {
        id: u64,
        answer: String,
    },
    Fail {
        id: u64,
    },
    Clear,
    Release,
    Renew,
}
type Shared = Arc<Mutex<Stage>>;
type Error = &'static str;
const TTL: Duration = Duration::from_secs(300);
fn equals(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}
impl Stage {
    fn snapshot(&self) -> serde_json::Value {
        json!({"revision":self.revision,"online":self.worker.is_some(),"busy":self.pending.is_some(),
            "presenting":self.speaker.is_some(),"turns":self.turns})
    }
    fn issue(&mut self) {
        if let Some(worker) = &self.worker {
            let code = format!("{:016x}", rand::thread_rng().r#gen::<u64>());
            let _ = worker.emit("pairing", &code);
            self.pin = Some((code, Instant::now()));
        }
    }
    fn release(&mut self) {
        if let Some(s) = self.speaker.take() {
            let _ = s.emit("presenter", &false);
        }
        if let (Some(worker), Some(job)) = (&self.worker, self.pending.take()) {
            let _ = worker.emit("cancel", &job.id);
        }
        self.issue();
    }
    fn leave(&mut self, s: &SocketRef) -> bool {
        if self.worker.as_ref().is_some_and(|x| x.id == s.id) {
            self.worker = None;
            self.pin = None;
            self.release();
        } else if self.speaker.as_ref().is_some_and(|x| x.id == s.id) {
            self.release();
        } else {
            return false;
        }
        true
    }
    fn finish(&mut self, id: u64, answer: Option<String>) -> Result<(), Error> {
        if self.pending.as_ref().is_none_or(|p| p.id != id) {
            return Err("stale");
        }
        let job = self.pending.take().unwrap();
        if let Some(a) = answer.filter(|a| !a.trim().is_empty() && a.chars().count() <= 3500) {
            if self.turns.len() >= 12 {
                self.turns.remove(0);
            }
            self.turns.push(Turn {
                id,
                question: job.question,
                answer: a.trim().into(),
            });
        } else if let Some(s) = &self.speaker {
            let _ = s.emit("teacherError", &"inference");
        }
        Ok(())
    }
    fn act(&mut self, s: &SocketRef, cmd: Command, key: &str) -> Result<Option<u64>, Error> {
        if !s.connected() {
            return Err("offline");
        }
        let worker = self.worker.as_ref().is_some_and(|x| x.id == s.id);
        let speaker = self.speaker.as_ref().is_some_and(|x| x.id == s.id);
        match cmd {
            Command::Host {
                key: given,
                model,
                build,
            } if model.as_deref() == Some(super::education::MODEL)
                && build.as_deref() == Some(super::education::BUILD)
                && key.len() >= 32
                && equals(&given, key)
                && self.worker.is_none() =>
            {
                self.worker = Some(s.clone());
                self.issue();
            }
            Command::Pair { pin }
                if !worker
                    && self.speaker.is_none()
                    && self
                        .pin
                        .as_ref()
                        .is_some_and(|(code, at)| at.elapsed() < TTL && equals(&pin, code)) =>
            {
                self.pin = None;
                self.speaker = Some(s.clone());
                let _ = s.emit("presenter", &true);
                if let Some(w) = &self.worker {
                    let _ = w.emit("paired", &true);
                }
            }
            Command::Ask { question, language } if speaker => {
                if self.pending.is_some() {
                    return Err("busy");
                }
                let question = question.trim();
                if question.is_empty()
                    || question.chars().count() > 500
                    || !matches!(language.as_str(), "ru" | "en" | "zh")
                {
                    return Err("question");
                }
                self.sequence += 1;
                let id = self.sequence;
                let context: Vec<_> = self.turns.iter().rev().take(3).rev().collect();
                self.worker
                    .as_ref()
                    .ok_or("offline")?
                    .emit(
                        "generate",
                        &json!({"id":id,"question":question,"language":language,"context":context}),
                    )
                    .map_err(|_| "offline")?;
                self.pending = Some(Pending {
                    id,
                    question: question.into(),
                });
                return Ok(Some(id));
            }
            Command::Answer { id, answer } if worker => self.finish(id, Some(answer))?,
            Command::Fail { id } if worker => self.finish(id, None)?,
            Command::Clear if speaker && self.pending.is_none() => self.turns.clear(),
            Command::Renew if worker && self.speaker.is_none() => self.issue(),
            Command::Release if speaker => self.release(),
            _ => return Err("denied"),
        }
        Ok(None)
    }
    fn publish(&mut self, io: SocketIo, ns: &'static str) {
        self.revision += 1;
        let snapshot = self.snapshot();
        tokio::spawn(async move {
            if let Some(room) = io.of(ns) {
                let _ = room.emit("lesson", &snapshot).await;
            }
        });
    }
}
fn attach(s: SocketRef, stage: Shared, key: Arc<str>, ns: &'static str) {
    let state = stage.clone();
    let quota = Arc::new(Mutex::new(TokenBucket::new(8, 1.0)));
    s.on(
        "teacher",
        move |s: SocketRef, io: SocketIo, TryData(cmd): TryData<Command>| async move {
            if !quota.lock().is_ok_and(|mut q| q.try_take()) {
                let _ = s.emit("teacherError", &"rate");
                return;
            }
            let Ok(cmd) = cmd else { return };
            let Ok(mut room) = state.lock() else { return };
            match room.act(&s, cmd, &key) {
                Ok(timer) => {
                    room.publish(io.clone(), ns);
                    if let Some(id) = timer {
                        let shared = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(120)).await;
                            if let Ok(mut room) = shared.lock() {
                                if room.finish(id, None).is_ok() {
                                    room.publish(io, ns);
                                }
                            }
                        });
                    }
                }
                Err(error) => {
                    let _ = s.emit("teacherError", &error);
                }
            }
        },
    );
    let shared = stage.clone();
    s.on_disconnect(move |s: SocketRef, io: SocketIo| async move {
        if let Ok(mut room) = shared.lock() {
            if room.leave(&s) {
                room.publish(io, ns);
            }
        }
    });
    if let Ok(room) = stage.lock() {
        let _ = s.emit("lesson", &room.snapshot());
    }
    let _ = s.emit("ready", &true);
}

pub(super) fn register(io: &SocketIo, data: &str) {
    for (topic, ns) in [
        ("agora", "/teacher/agora"),
        ("math", "/teacher/math"),
        ("piano", "/teacher/piano"),
    ] {
        let stage = Shared::default();
        // Missing configuration is read-only. Secrets are provisioned outside static assets.
        let path = Path::new(data)
            .join("teachers")
            .join(format!("{topic}.key"));
        let key: Arc<str> = std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .into();
        io.ns(ns, move |s: SocketRef| async move {
            attach(s, stage.clone(), key.clone(), ns)
        });
    }
}
