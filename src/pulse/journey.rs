//! Ordered, bounded page journeys. Only aggregate counters survive a restart.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum Stage {
    Open,
    Tour,
    Classic,
    Depart,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Landing {
    pub id: String,
    pub stage: Stage,
}

pub(super) fn valid(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|n| n.is_ascii_digit() || (b'a'..=b'f').contains(&n))
}

// A browser sends at most one class on its first active Space visit of a UTC day.
// No browser identifier or first-visit timestamp crosses the wire.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum Day {
    First,
    D1,
    D7,
    Back,
}

#[derive(Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Product {
    pub open: u64,
    pub tour: u64,
    pub classic: u64,
    pub depart: u64,
    pub arrive: u64,
    pub ready: u64,
    pub minute: u64,
    pub first: u64,
    pub back: u64,
    pub d1: u64,
    pub d7: u64,
    pub starts: u64,
    pub playable: u64,
    pub errors: u64,
    pub boot_ms: u64,
    pub slow: u64,
}

impl Product {
    pub fn day(&mut self, day: Day) {
        match day {
            Day::First => self.first += 1,
            Day::D1 => {
                self.back += 1;
                self.d1 += 1;
            }
            Day::D7 => {
                self.back += 1;
                self.d7 += 1;
            }
            Day::Back => self.back += 1,
        }
    }
}

const OPEN: u8 = 1;
const TOUR: u8 = 2;
const CLASSIC: u8 = 4;
const DEPART: u8 = 8;
const ARRIVE: u8 = 16;
const READY: u8 = 32;
const MINUTE: u8 = 64;
const TTL: u64 = 1800;
const LIMIT: usize = 30000;

#[derive(Default)]
pub(super) struct Journeys(HashMap<String, Journey>);
struct Journey {
    first: u64,
    hour: u64,
    seen: u8,
    credited: u8,
}

impl Journeys {
    pub fn expire(&mut self, now: u64) {
        self.0.retain(|_, j| now.saturating_sub(j.first) < TTL);
    }
    pub fn landing(&mut self, event: Landing, now: u64) -> Option<(u64, u8)> {
        let bits = match event.stage {
            Stage::Open => OPEN,
            Stage::Tour => TOUR,
            Stage::Classic => CLASSIC,
            Stage::Depart => DEPART,
        };
        self.note(event.id, bits, now)
    }
    pub fn space(&mut self, id: String, ready: bool, minute: bool, now: u64) -> Option<(u64, u8)> {
        self.note(
            id,
            ARRIVE | (if ready { READY } else { 0 }) | (if minute { MINUTE } else { 0 }),
            now,
        )
    }
    fn note(&mut self, id: String, bits: u8, now: u64) -> Option<(u64, u8)> {
        if self.0.len() >= LIMIT && !self.0.contains_key(&id) {
            return None;
        }
        let j = self.0.entry(id).or_insert(Journey {
            first: now,
            hour: now / 3600,
            seen: 0,
            credited: 0,
        });
        if bits == OPEN && j.seen & OPEN == 0 {
            j.hour = now / 3600;
        }
        j.seen |= bits;
        // A keepalive POST from the departing page can arrive after the next page.
        // Count each stage once, only when all preceding stages are accounted for.
        let mut eligible = 0;
        for stage in [OPEN, DEPART, ARRIVE, READY, MINUTE] {
            if j.seen & stage == 0 {
                break;
            }
            eligible |= stage;
        }
        if eligible & OPEN != 0 {
            eligible |= j.seen & (TOUR | CLASSIC);
        }
        let delta = eligible & !j.credited;
        j.credited |= eligible;
        Some((j.hour, delta))
    }
}
impl Product {
    pub fn apply(&mut self, delta: u8) {
        self.open += u64::from(delta & OPEN != 0);
        self.tour += u64::from(delta & TOUR != 0);
        self.classic += u64::from(delta & CLASSIC != 0);
        self.depart += u64::from(delta & DEPART != 0);
        self.arrive += u64::from(delta & ARRIVE != 0);
        self.ready += u64::from(delta & READY != 0);
        self.minute += u64::from(delta & MINUTE != 0);
    }
}

// Use only complete UTC days. A partial first or last day would bias D1/D7.
// Keep missing observation days distinct from a measured zero.
pub(super) fn cohorts(
    hours: &BTreeMap<u64, super::counts::Hour>,
    now: u64,
) -> Vec<serde_json::Value> {
    let today = now / 86400;
    let mut days = BTreeMap::<u64, (u64, u64, u64, u8)>::new();
    for (&h, bin) in hours {
        if h / 24 >= today {
            continue;
        }
        if let Some(p) = &bin.product {
            let d = days.entry(h / 24).or_default();
            d.0 += p.first;
            d.1 += p.d1;
            d.2 += p.d7;
            d.3 += 1;
        }
    }
    days.iter().filter(|(_,r)| r.0>0 && r.3==24).map(|(&day,r)| {
        let complete = |n| days.get(&(day+n)).filter(|d| d.3==24);
        serde_json::json!({"day":day,"first":r.0,"d1":complete(1u64).map(|d|d.1),"d7":complete(7u64).map(|d|d.2)})
    }).collect()
}
