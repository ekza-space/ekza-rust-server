use super::{
    catalog::Game,
    programs::{Factory, Outcome, Program},
    random,
    storage::{Journal, Record},
    Error,
};
use serde::Deserialize;
use serde_json::{json, Value};
use socketioxide::extract::SocketRef;
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_secs(15);
struct Seat {
    socket: Option<SocketRef>,
    away: Option<Instant>,
    ticket: String,
    name: String,
    ready: bool,
    swap: bool,
}
impl Seat {
    fn matches(&self, s: &SocketRef) -> bool {
        self.socket.as_ref().is_some_and(|p| p.id == s.id)
    }
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Command {
    Ready,
    Switch,
    Again,
    Leave,
}

pub struct Room {
    pub game: String,
    pub code: String,
    pub private: bool,
    seats: Vec<Option<Seat>>,
    factory: Factory,
    binding: Game,
    journal: Journal,
    running: Option<Box<dyn Program>>,
    result: Option<Value>,
    started: Instant,
    activity: Instant,
    revision: u64,
    frame_no: u64,
    pub closed: bool,
}
impl Room {
    pub fn new(
        game: String,
        code: String,
        private: bool,
        factory: Factory,
        binding: Game,
        journal: Journal,
    ) -> Self {
        Self {
            game,
            code,
            private,
            seats: std::iter::repeat_with(|| None)
                .take(2 * factory.team_size)
                .collect(),
            factory,
            binding,
            journal,
            running: None,
            result: None,
            started: Instant::now(),
            activity: Instant::now(),
            revision: 0,
            frame_no: 0,
            closed: false,
        }
    }
    pub fn program(&self) -> &str {
        &self.binding.program
    }
    pub fn count(&self) -> usize {
        self.seats.iter().flatten().count()
    }
    pub fn hz(&self) -> u32 {
        if self.running.is_some() {
            self.factory.tick_hz
        } else {
            4
        }
    }
    pub fn available(&self) -> bool {
        !self.closed
            && self.running.is_none()
            && self.result.is_none()
            && self.count() < self.seats.len()
    }
    pub fn find(&self, s: &SocketRef) -> Option<usize> {
        self.seats
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.matches(s)))
    }
    fn ticket(&self, i: usize) {
        if let Some(p) = &self.seats[i] {
            if let Some(s) = &p.socket {
                let _ = s.emit(
                    "ticket",
                    &json!({"code":self.code,"slot":i,"resume":p.ticket}),
                );
            }
        }
    }
    pub fn join(
        &mut self,
        s: &SocketRef,
        name: String,
        resume: Option<String>,
    ) -> Result<(), Error> {
        if self.closed || !s.connected() {
            return Err("missing");
        }
        let n = self.factory.team_size;
        let slot = if let Some(token) = resume {
            let i = self
                .seats
                .iter()
                .position(|p| p.as_ref().is_some_and(|p| p.ticket == token))
                .ok_or("expired")?;
            let p = self.seats[i].as_mut().unwrap();
            if let Some(old) = p.socket.replace(s.clone()) {
                let _ = old.emit("failure", &"replaced");
            }
            p.away = None;
            if let Some(m) = self.running.as_mut() {
                m.idle(i)
            }
            i
        } else {
            if !self.available() {
                return Err(if self.running.is_some() {
                    "started"
                } else {
                    "full"
                });
            }
            // Fill the shorter side first, preserving the four slot identities.
            let start = if self.seats[..n].iter().flatten().count()
                > self.seats[n..].iter().flatten().count()
            {
                n
            } else {
                0
            };
            let slot = (start..start + n)
                .find(|&i| self.seats[i].is_none())
                .ok_or("full")?;
            self.seats[slot] = Some(Seat {
                socket: Some(s.clone()),
                name,
                ticket: random(32),
                away: None,
                ready: false,
                swap: false,
            });
            slot
        };
        self.activity = Instant::now();
        self.ticket(slot);
        self.publish();
        Ok(())
    }
    fn publish(&mut self) {
        self.revision += 1;
        let seats = self
            .seats
            .iter()
            .map(|seat| {
                seat.as_ref().map(|p| {
            json!({"name": p.name, "online": p.socket.is_some(), "ready": p.ready, "swap": p.swap})
        })
            })
            .collect::<Vec<_>>();
        let phase = if self.running.is_some() {
            "match"
        } else if self.result.is_some() {
            "result"
        } else {
            "lobby"
        };
        let data = json!({
            "code": self.code, "rev": self.revision, "phase": phase,
            "private": self.private, "seats": seats, "result": self.result
        });
        self.emit("arena", &data);
    }
    fn emit(&self, event: &'static str, data: &Value) {
        for s in self
            .seats
            .iter()
            .flatten()
            .filter_map(|p| p.socket.as_ref())
        {
            let _ = s.emit(event, data);
        }
    }
    pub fn command(&mut self, s: &SocketRef, cmd: Command) -> Result<(), Error> {
        let i = self.find(s).ok_or("expired")?;
        if matches!(cmd, Command::Leave) {
            self.remove(i);
            let _ = s.emit("left", &true);
            self.publish();
            return Ok(());
        }
        if self.running.is_some() {
            return Err("started");
        }
        self.activity = Instant::now();
        match cmd {
            Command::Again if self.result.is_some() => {
                self.result = None;
                for seat in self.seats.iter_mut().flatten() {
                    seat.ready = false;
                    seat.swap = false;
                }
                self.seats[i].as_mut().unwrap().ready = true;
            }
            Command::Ready | Command::Again if self.result.is_none() => {
                let p = self.seats[i].as_mut().unwrap();
                p.ready = matches!(cmd, Command::Again) || !p.ready;
                p.swap = false;
            }
            Command::Switch if self.result.is_none() => {
                let n = self.factory.team_size;
                let other = (1 - i / n) * n;
                let p = self.seats[i].as_mut().unwrap();
                p.ready = false;
                p.swap = !p.swap;
                if p.swap {
                    if let Some(j) = (other..other + n).find(|&j| {
                        self.seats[j]
                            .as_ref()
                            .is_none_or(|p| p.swap && p.socket.is_some())
                    }) {
                        self.seats.swap(i, j);
                        for k in [i, j] {
                            if let Some(p) = &mut self.seats[k] {
                                p.swap = false;
                                p.ready = false;
                            }
                            self.ticket(k);
                        }
                    }
                }
            }
            _ => return Err("phase"),
        }
        if self
            .seats
            .iter()
            .all(|p| p.as_ref().is_some_and(|p| p.ready && p.socket.is_some()))
        {
            self.started = Instant::now();
            self.frame_no = 0;
            self.running = Some((self.factory.create)());
            for seat in self.seats.iter_mut().flatten() {
                seat.ready = false;
            }
        }
        self.publish();
        Ok(())
    }
    pub fn input(&mut self, s: &SocketRef, payload: Value) {
        if let Some(i) = self.find(s) {
            if let Some(m) = self.running.as_mut() {
                m.input(i, payload)
            }
        }
    }
    pub fn disconnect(&mut self, s: &SocketRef) {
        if let Some(i) = self.find(s) {
            if let Some(m) = self.running.as_mut() {
                m.idle(i)
            }
            let p = self.seats[i].as_mut().unwrap();
            p.socket = None;
            p.away = Some(Instant::now());
            p.swap = false;
            p.ready = false;
            self.publish();
        }
    }
    fn remove(&mut self, i: usize) {
        if let Some(m) = self.running.as_mut() {
            let outcome = m.forfeit(i);
            self.finish(outcome);
        }
        self.seats[i] = None;
        if self.count() == 0 {
            self.closed = true;
        }
    }
    fn finish(&mut self, end: Outcome) {
        self.running = None;
        self.activity = Instant::now();
        self.result = Some(json!({"winner":end.winner,"score":end.score,"reason":end.reason}));
        if let Some(binding) = &self.binding.storage {
            self.journal.finish(
                binding,
                Record {
                    game: self.game.clone(),
                    program: self.binding.program.clone(),
                    seconds: self.started.elapsed().as_secs(),
                    private: self.private,
                    match_id: random(24),
                    outcome: end,
                },
            );
        }
    }
    pub fn tick(&mut self) {
        let mut dirty = false;
        for i in 0..self.seats.len() {
            if self.seats[i]
                .as_ref()
                .and_then(|p| p.away)
                .is_some_and(|at| at.elapsed() >= GRACE)
            {
                self.remove(i);
                dirty = true;
            }
        }
        if let Some(m) = self.running.as_mut() {
            self.frame_no += 1;
            let end = m.step();
            if self.frame_no % 2 == 1 || end.is_some() {
                let frame = m.frame();
                self.emit("frame",&json!({"code":self.code,"rev":self.revision,"tick":self.frame_no,"state":frame}));
            }
            if let Some(outcome) = end {
                self.finish(outcome);
                dirty = true
            }
        } else if self.activity.elapsed() > Duration::from_secs(600) {
            self.closed = true;
            self.emit("failure", &json!("expired"));
        }
        if dirty {
            self.publish();
        }
    }
}
