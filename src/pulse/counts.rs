//! A tab sends cumulative foreground time. The previous world owns the interval
//! ending at a transition. Session IDs, sequences and timestamps never serialize.
use super::{journey, Visit};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const IDLE: u64 = 30 * 60;
const ONLINE: u64 = 50;
const MAX_TABS: usize = 30_000;
pub(super) const HISTORY: u64 = 30 * 24;

#[derive(Default, Debug, Serialize, Deserialize)]
pub(super) struct World {
    pub entries: u64,
    pub ms: u64,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub(super) struct Hour {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<journey::Product>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<super::activity::Activity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<super::compute::Compute>,
    pub sessions: u64,
    pub engaged: u64,
    pub session_ms: u64,
    pub peak: u32,
    pub worlds: BTreeMap<String, World>,
    pub devices: BTreeMap<String, u64>,
    pub languages: BTreeMap<String, u64>,
    pub routes: BTreeMap<String, u64>,
    pub lengths: [u64; 4],
}

struct Tab {
    started: u64,
    first: u64,
    seen: u64,
    seq: u32,
    world: String,
    active: bool,
    elapsed: u64,
    credited: u64,
    engaged: bool,
    burst: u8,
    launch: Option<u64>,
    ready: bool,
    failed: bool,
    day: Option<u64>,
}

#[derive(Default)]
pub(super) struct Counts {
    journeys: journey::Journeys,
    tabs: HashMap<String, Tab>,
    pub hours: BTreeMap<u64, Hour>,
    pub dirty: BTreeSet<u64>,
    pub online: BTreeMap<String, u32>,
    sampled: u64,
    latest: u64,
}

fn length(ms: u64) -> usize {
    [60_000, 300_000, 900_000].partition_point(|cut| *cut <= ms)
}

fn destination(world: &str) -> bool {
    !matches!(world, "hall" | "planets" | "games" | "site")
}

impl Counts {
    fn hour(&mut self, h: u64) -> &mut Hour {
        self.dirty.insert(h);
        self.hours.entry(h).or_default()
    }

    pub(super) fn product(&mut self, h: u64) -> &mut journey::Product {
        self.hour(h).product.get_or_insert_with(Default::default)
    }

    pub fn landing(&mut self, event: journey::Landing, now: u64) -> bool {
        self.tick(now);
        let Some((hour, delta)) = self.journeys.landing(event, now) else {
            return false;
        };
        if delta != 0 {
            self.product(hour).apply(delta);
        }
        true
    }

    pub(super) fn metric(&mut self, metric: super::Metric, now: u64) {
        use super::Metric;
        let h = self.hour(now / 3600);
        match metric {
            Metric::Activity(event) => h
                .activity
                .get_or_insert_with(Default::default)
                .apply(event, now),
            Metric::Compute(event) => h
                .compute
                .get_or_insert_with(Default::default)
                .apply(event, now),
        }
    }

    fn peak(&mut self, now: u64) {
        let n = self.online.values().sum::<u32>();
        let h = now / 3600;
        if n > 0 && self.hours.get(&h).is_none_or(|v| n > v.peak) {
            self.hour(h).peak = n;
        }
    }

    pub fn tick(&mut self, now: u64) {
        if self.sampled == now {
            return;
        }
        self.sampled = now;
        self.journeys.expire(now);
        self.tabs.retain(|_, t| {
            let age = now.saturating_sub(t.seen);
            if t.active && (age >= ONLINE || now.saturating_sub(t.first) >= 86400) {
                t.active = false;
                *self.online.entry(t.world.clone()).or_default() -= 1;
            }
            age < IDLE && now.saturating_sub(t.first) < 86400
        });
        self.peak(now);
    }

    pub fn visit(&mut self, v: Visit, now: u64) -> bool {
        self.tick(now);
        let h = now / 3600;
        let mut tab = match self.tabs.remove(&v.id) {
            Some(mut t) => {
                if v.seq <= t.seq || v.elapsed < t.elapsed {
                    self.tabs.insert(v.id, t);
                    return true; // delayed or repeated packet
                }
                if now == t.seen && t.burst >= 8 {
                    self.tabs.insert(v.id, t);
                    return false;
                }
                t.burst = if now == t.seen { t.burst + 1 } else { 1 };
                // Bound time by the server clock. Missing updates cannot fill
                // the entire background gap or a disconnected night.
                let ms = (v.elapsed - t.elapsed)
                    .min(((now.saturating_sub(t.first) + 1) * 1000).saturating_sub(t.credited))
                    .min(((now.saturating_sub(t.seen) + 1) * 1000).min(ONLINE * 1000));
                if ms > 0 {
                    let before = length(t.credited);
                    t.credited += ms;
                    let group = self.hour(t.started);
                    group.session_ms += ms;
                    group.lengths[before] -= 1;
                    group.lengths[length(t.credited)] += 1;
                    let here = ms.min(now % 3600 * 1000);
                    self.hour(h).worlds.entry(t.world.clone()).or_default().ms += here;
                    if ms > here && t.seen / 3600 < h {
                        self.hour(h - 1)
                            .worlds
                            .entry(t.world.clone())
                            .or_default()
                            .ms += ms - here;
                    } else if ms > here {
                        self.hour(h).worlds.entry(t.world.clone()).or_default().ms += ms - here;
                    }
                }
                if t.world != v.world {
                    let hour = self.hour(h);
                    *hour
                        .routes
                        .entry(format!("{}:{}", t.world, v.world))
                        .or_default() += 1;
                    hour.worlds.entry(v.world.clone()).or_default().entries += 1;
                }
                if t.active {
                    *self.online.entry(t.world.clone()).or_default() -= 1;
                }
                t
            }
            None => {
                if self.tabs.len() >= MAX_TABS {
                    return false;
                }
                let hour = self.hour(h);
                hour.sessions += 1;
                hour.lengths[0] += 1;
                hour.worlds.entry(v.world.clone()).or_default().entries += 1;
                *hour.devices.entry(v.device).or_default() += 1;
                *hour.languages.entry(v.lang).or_default() += 1;
                Tab {
                    started: h,
                    first: now,
                    seen: now,
                    seq: 0,
                    world: String::new(),
                    active: false,
                    elapsed: 0,
                    credited: 0,
                    engaged: false,
                    burst: 1,
                    launch: None,
                    ready: false,
                    failed: false,
                    day: None,
                }
            }
        };
        if let Some(day) = v.day {
            if v.active && tab.day != Some(now / 86400) {
                self.product(h).day(day);
                tab.day = Some(now / 86400);
            }
        }
        if v.launch == Some(true) {
            let start = *tab.launch.get_or_insert_with(|| {
                self.product(h).starts += 1;
                h
            });
            if !tab.ready {
                let p = self.product(start);
                if v.failed == Some(true) && !tab.failed {
                    tab.failed = true;
                    p.errors += 1;
                }
                if let Some(ms) = v.boot {
                    tab.ready = true;
                    p.playable += 1;
                    p.boot_ms += ms;
                    p.slow += u64::from(ms > 10_000);
                }
            }
            if let Some(id) = v.journey {
                if let Some((hour, delta)) =
                    self.journeys
                        .space(id, tab.ready, tab.credited >= 60_000, now)
                {
                    if delta != 0 {
                        self.product(hour).apply(delta);
                    }
                }
            }
        }
        if !tab.engaged && destination(&v.world) {
            tab.engaged = true;
            self.hour(tab.started).engaged += 1;
        }
        tab.seen = now;
        tab.active = v.active;
        tab.world = v.world;
        tab.elapsed = v.elapsed;
        tab.seq = v.seq;
        if tab.active {
            *self.online.entry(tab.world.clone()).or_default() += 1;
            self.peak(now);
        }
        self.latest = now;
        self.tabs.insert(v.id, tab);
        true
    }

    pub fn report(&mut self, now: u64, hours: u64, uptime: u64, saved: bool) -> serde_json::Value {
        self.tick(now);
        let end = now / 3600;
        let start = end.saturating_sub(hours - 1);
        let bins = self.hours.range(start..=end).collect::<BTreeMap<_, _>>();
        serde_json::json!({
            "now": now, "uptime": uptime, "latest": self.latest, "storage": saved,
            "online": self.online, "hours": bins, "cohorts":journey::cohorts(&self.hours,now)
        })
    }
}
