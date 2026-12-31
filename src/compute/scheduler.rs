//! A single partition, one guide profile, one slot per approved installation.
//! Call advance before a command and dispatch afterwards, all at the same time.
//! The caller owns authorization, idempotency, and the commit boundary. It can
//! discard a speculative clone on conflict without releasing a real assignment.
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type Id = String;
pub type Ms = i64;
pub const STALE: Ms = 15_000;
pub const POLL: Ms = 10_000;
const WAIT: Ms = 1_200;
const ACCEPT: Ms = 800;
const RETURN: Ms = 500;
const MAX_PENDING: usize = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Missing,
    Conflict,
    Expired,
    Limited,
    Invalid,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Warming,
    Ready,
    Busy,
    Draining,
    Paused,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Session {
    pub id: Id,
    pub installation: Id,
    pub epoch: i32,
    pub grant: i32,
    pub seq: i32,
    pub seen: Ms,
    pub status: Status,
    pub poll_until: Ms,
    pub slot: Slot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Slot {
    pub forecast: Ms,
    pub last_used: u64,
    pub active: Option<Id>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Offered,
    Running,
    Candidate,
    Cancelled,
    Expired,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Job {
    pub id: Id,
    pub phase: Phase,
    pub deadline: Ms,
    pub wait_until: Ms,
    pub order: u64,
    pub fence: i32,
    pub attempt: Option<Id>,
    pub reason: Option<&'static str>,
    excluded: Option<Id>,
}
impl Job {
    pub fn pending(&self) -> bool {
        matches!(self.phase, Phase::Queued | Phase::Offered | Phase::Running)
    }
    pub fn generate_until(&self) -> Ms {
        self.deadline - RETURN
    }
    fn close(&mut self, phase: Phase, reason: &'static str) {
        self.phase = phase;
        self.reason = Some(reason);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attempt {
    pub id: Id,
    pub job: Id,
    pub installation: Id,
    pub session: Id,
    pub epoch: i32,
    pub grant: i32,
    pub fence: i32,
    pub offered: Ms,
    pub started: Option<Ms>,
    pub ended: Option<Ms>,
    pub reason: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scheduler {
    pub now: Ms,
    /// Indexed by approved installation, never a self-reported device ID.
    pub sessions: BTreeMap<Id, Session>,
    pub jobs: BTreeMap<Id, Job>,
    pub attempts: BTreeMap<Id, Attempt>,
    counter: u64,
}

pub fn uuid(rng: &mut impl Rng) -> Id {
    let n = (rng.gen::<u128>() & !(0xf000u128 << 64 | 3u128 << 62)) | 4u128 << 76 | 2u128 << 62;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        n >> 96,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n >> 48) as u16,
        n & 0xffffffffffff
    )
}

impl Scheduler {
    pub fn connect(
        &mut self,
        installation: &str,
        id: &str,
        epoch: i32,
        grant: i32,
        forecast: Ms,
    ) -> Result<()> {
        if self.sessions.contains_key(installation) {
            return Err(Error::Conflict);
        }
        if forecast <= 0 || epoch < 1 || grant < 1 {
            return Err(Error::Invalid);
        }
        self.sessions.insert(
            installation.into(),
            Session {
                installation: installation.into(),
                id: id.into(),
                epoch,
                grant,
                seq: 0,
                seen: self.now,
                status: Status::Warming,
                poll_until: 0,
                slot: Slot {
                    forecast,
                    last_used: 0,
                    active: None,
                },
            },
        );
        Ok(())
    }

    pub fn session(&self, installation: &str, id: &str, epoch: i32) -> Result<&Session> {
        let s = self
            .sessions
            .get(installation)
            .filter(|s| s.id == id)
            .ok_or(Error::Missing)?;
        if s.epoch != epoch {
            return Err(Error::Conflict);
        }
        Ok(s)
    }

    pub fn heartbeat(
        &mut self,
        installation: &str,
        id: &str,
        epoch: i32,
        seq: i32,
        status: Status,
    ) -> Result<()> {
        let s = self.session(installation, id, epoch)?;
        if seq <= s.seq {
            return Err(Error::Conflict);
        }
        let active = s.slot.active.clone();
        let s = self.sessions.get_mut(installation).unwrap();
        s.seen = self.now;
        s.seq = seq;
        s.status = status;
        if status != Status::Ready {
            s.poll_until = 0;
            if let Some(a) = active {
                if status == Status::Paused || self.attempts[&a].started.is_none() {
                    self.stop(&a, "withdrawn", true);
                }
            }
        }
        Ok(())
    }

    pub fn poll(&mut self, installation: &str, id: &str, epoch: i32) -> Result<()> {
        let s = self.session(installation, id, epoch)?;
        if s.status != Status::Ready || s.slot.active.is_some() || s.poll_until > self.now {
            return Err(Error::Conflict);
        }
        self.sessions.get_mut(installation).unwrap().poll_until = self.now + POLL;
        Ok(())
    }

    /// The absolute deadline is fixed at admission. A retry never extends it.
    pub fn enqueue(&mut self, id: &str, deadline: Ms) -> Result<()> {
        if deadline <= self.now + RETURN || deadline > self.now + 15_000 {
            return Err(Error::Expired);
        }
        if self.jobs.contains_key(id) {
            return Err(Error::Conflict);
        }
        if self.jobs.values().filter(|j| j.pending()).count() >= MAX_PENDING {
            return Err(Error::Limited);
        }
        self.counter += 1;
        let mut job = Job {
            id: id.into(),
            phase: Phase::Queued,
            order: self.counter,
            deadline,
            wait_until: self.now + WAIT,
            fence: 0,
            attempt: None,
            reason: None,
            excluded: None,
        };
        if !self.sessions.values().any(|s| self.eligible(s, &job)) {
            job.close(Phase::Expired, "no_capacity");
        }
        self.jobs.insert(id.into(), job);
        Ok(())
    }

    fn eligible(&self, s: &Session, j: &Job) -> bool {
        s.status == Status::Ready
            && s.seen + STALE > self.now
            && s.slot.active.is_none()
            && j.excluded.as_ref() != Some(&s.installation)
            && self.now + s.slot.forecast < j.generate_until()
    }

    fn choose(&self, job: &Job, rng: &mut impl Rng) -> Option<Id> {
        let available = || {
            self.sessions
                .values()
                .filter(|s| s.poll_until > self.now && self.eligible(s, job))
        };
        let best = available().map(|s| s.slot.forecast).min()?;
        available()
            .filter(|s| s.slot.forecast * 10 <= best * 11)
            .min_by_key(|s| (s.slot.last_used, rng.gen::<u64>()))
            .map(|s| s.installation.clone())
    }

    pub fn dispatch(&mut self, rng: &mut impl Rng) {
        let mut fifo: Vec<_> = self
            .jobs
            .values()
            .filter(|j| j.phase == Phase::Queued)
            .map(|j| (j.order, j.id.clone()))
            .collect();
        fifo.sort_unstable();
        for (_, id) in fifo {
            let Some(node) = self.choose(&self.jobs[&id], rng) else {
                continue;
            };
            let s = self.sessions.get_mut(&node).unwrap();
            let job = self.jobs.get_mut(&id).unwrap();
            job.fence += 1;
            let a = Attempt {
                id: uuid(rng),
                job: id,
                installation: node,
                session: s.id.clone(),
                epoch: s.epoch,
                grant: s.grant,
                fence: job.fence,
                offered: self.now,
                started: None,
                ended: None,
                reason: None,
            };
            self.counter += 1;
            s.slot.last_used = self.counter;
            s.poll_until = 0;
            s.slot.active = Some(a.id.clone());
            job.phase = Phase::Offered;
            job.attempt = Some(a.id.clone());
            self.attempts.insert(a.id.clone(), a);
        }
    }

    pub fn check(
        &self,
        node: &str,
        session: &str,
        epoch: i32,
        attempt: &str,
        fence: i32,
    ) -> Result<&Attempt> {
        let s = self.session(node, session, epoch)?;
        let a = self
            .attempts
            .get(attempt)
            .filter(|a| a.installation == node && a.session == session)
            .ok_or(Error::Missing)?;
        if a.ended.is_some()
            || a.grant != s.grant
            || a.fence != fence
            || s.slot.active.as_deref() != Some(attempt)
            || self.jobs[&a.job].attempt.as_deref() != Some(attempt)
        {
            return Err(Error::Conflict);
        }
        Ok(a)
    }

    pub fn accept(
        &mut self,
        node: &str,
        session: &str,
        epoch: i32,
        attempt: &str,
        fence: i32,
    ) -> Result<Id> {
        let a = self.check(node, session, epoch, attempt, fence)?;
        let id = a.job.clone();
        if a.started.is_none() {
            if self.sessions[node].status != Status::Ready || self.now >= a.offered + ACCEPT {
                return Err(Error::Expired);
            }
            self.attempts.get_mut(attempt).unwrap().started = Some(self.now);
            self.jobs.get_mut(&id).unwrap().phase = Phase::Running;
        }
        Ok(id)
    }

    pub fn finish(
        &mut self,
        node: &str,
        session: &str,
        epoch: i32,
        attempt: &str,
        fence: i32,
        generated: bool,
    ) -> Result<Id> {
        let a = self.check(node, session, epoch, attempt, fence)?;
        if a.started.is_none() && generated {
            return Err(Error::Conflict);
        }
        let id = a.job.clone();
        if generated {
            self.stop(attempt, "generated", false);
            self.jobs.get_mut(&id).unwrap().phase = Phase::Candidate;
        } else {
            self.stop(attempt, "worker_failed", true);
        }
        Ok(id)
    }

    fn stop(&mut self, attempt: &str, reason: &'static str, retry: bool) {
        let a = self.attempts.get_mut(attempt).unwrap();
        if a.ended.is_some() {
            return;
        }
        a.ended = Some(self.now);
        a.reason = Some(reason);
        if let Some(s) = self.sessions.get_mut(&a.installation) {
            if s.slot.active.as_deref() == Some(attempt) {
                s.slot.active = None
            }
        }
        if retry {
            let job = self.jobs.get_mut(&a.job).unwrap();
            job.excluded = Some(a.installation.clone());
            job.attempt = None;
            job.wait_until = self.now + WAIT;
            if job.fence < 2
                && self.sessions.values().any(|s| {
                    s.status == Status::Ready
                        && job.excluded.as_ref() != Some(&s.installation)
                        && s.slot.active.is_none()
                        && self.now + s.slot.forecast < job.generate_until()
                })
            {
                job.phase = Phase::Queued;
            } else {
                job.close(Phase::Failed, "worker_failed");
            }
        }
    }

    pub fn cancel(&mut self, id: &str) -> Result<()> {
        let j = self.jobs.get(id).ok_or(Error::Missing)?;
        if j.phase == Phase::Candidate {
            return Err(Error::Conflict);
        }
        if j.pending() {
            if let Some(a) = j.attempt.clone() {
                self.stop(&a, "app_cancelled", false)
            }
            self.jobs
                .get_mut(id)
                .unwrap()
                .close(Phase::Cancelled, "app_cancelled");
        }
        Ok(())
    }

    pub fn disconnect(&mut self, node: &str, revoked: bool) {
        if let Some(s) = self.sessions.remove(node) {
            if let Some(a) = s.slot.active {
                if revoked {
                    self.stop(&a, "revoked", false);
                    let job = &self.attempts[&a].job;
                    self.jobs
                        .get_mut(job)
                        .unwrap()
                        .close(Phase::Cancelled, "revoked");
                } else {
                    self.stop(&a, "disconnected", true)
                }
            }
        }
    }

    pub fn advance(&mut self, now: Ms) -> Result<()> {
        if now < self.now {
            return Err(Error::Invalid);
        }
        self.now = now;
        let stale: Vec<_> = self
            .sessions
            .values()
            .filter(|s| s.seen + STALE <= now)
            .map(|s| s.installation.clone())
            .collect();
        for node in stale {
            self.disconnect(&node, false)
        }
        let pending: Vec<_> = self
            .jobs
            .values()
            .filter(|j| j.pending())
            .map(|j| j.id.clone())
            .collect();
        for id in pending {
            let j = &self.jobs[&id];
            if j.generate_until() <= now || (j.phase == Phase::Queued && j.wait_until <= now) {
                if let Some(a) = j.attempt.clone() {
                    self.stop(&a, "deadline", false)
                }
                self.jobs
                    .get_mut(&id)
                    .unwrap()
                    .close(Phase::Expired, "deadline");
            } else if j.phase == Phase::Offered {
                let a = j.attempt.clone().unwrap();
                if self.attempts[&a].offered + ACCEPT <= now {
                    self.stop(&a, "unaccepted", true)
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
