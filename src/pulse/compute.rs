//! Numeric, server-observed samples for the protected Pulse report.
//! No player, job, prompt or device identifiers cross this boundary.
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug)]
pub(crate) enum Event {
    Gpu(u8),
    Relay {
        slots: usize,
        busy: usize,
        waiting: usize,
    },
    Guide {
        kepos: bool,
        elapsed: Duration,
    },
    GuideUnavailable,
    Tutor(Duration),
}

pub(crate) fn record(event: Event) {
    super::record(super::Metric::Compute(event));
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Compute {
    #[serde(skip_serializing_if = "Option::is_none")]
    gpu: Option<Gpu>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay: Option<Relay>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guide: Option<Guide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tutor: Option<Latency>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Gpu {
    samples: u64,
    sum: u64,
    peak: u8,
    last: u8,
    at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Relay {
    slots: usize,
    busy: usize,
    waiting: usize,
    at: u64,
    peak_waiting: usize,
    slot_samples: u64,
    busy_samples: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Guide {
    kepos: u64,
    other: u64,
    unavailable: u64,
    latency: Latency,
}

// Inclusive milliseconds followed by an overflow bucket. Keep the edges
// stable for stored data and space/src/analytics/dashboard/compute.ts.
const BOUNDS: [u64; 25] = [
    25, 50, 100, 250, 500, 750, 1000, 1500, 2000, 3000, 4000, 5000, 7500, 10000, 12500, 15000,
    20000, 25000, 30000, 45000, 60000, 90000, 120000, 180000, 300000,
];
#[derive(Debug, Default, Serialize, Deserialize)]
struct Latency([u64; BOUNDS.len() + 1]);

impl Latency {
    fn observe(&mut self, elapsed: Duration) {
        let i = BOUNDS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        self.0[i] += 1;
    }
}

impl Compute {
    pub(crate) fn apply(&mut self, event: Event, now: u64) {
        match event {
            Event::Gpu(percent) => {
                if percent > 100 {
                    return;
                }
                let gpu = self.gpu.get_or_insert_with(Gpu::default);
                gpu.samples += 1;
                gpu.sum += u64::from(percent);
                gpu.peak = gpu.peak.max(percent);
                gpu.last = percent;
                gpu.at = now;
            }
            Event::Relay {
                slots,
                busy,
                waiting,
            } => {
                let relay = self.relay.get_or_insert_with(Relay::default);
                relay.slots = slots;
                relay.busy = busy;
                relay.waiting = waiting;
                relay.at = now;
                relay.peak_waiting = relay.peak_waiting.max(waiting);
                relay.slot_samples += slots as u64;
                relay.busy_samples += busy as u64;
            }
            Event::Guide { kepos, elapsed } => {
                let guide = self.guide.get_or_insert_with(Guide::default);
                if kepos {
                    guide.kepos += 1;
                } else {
                    guide.other += 1;
                }
                guide.latency.observe(elapsed);
            }
            Event::GuideUnavailable => {
                self.guide.get_or_insert_with(Guide::default).unavailable += 1;
            }
            Event::Tutor(elapsed) => self
                .tutor
                .get_or_insert_with(Latency::default)
                .observe(elapsed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_hardware_and_empty_relay_are_distinct_from_missing_data() {
        let mut c = Compute::default();
        c.apply(Event::Gpu(101), 1);
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({}));
        c.apply(Event::Gpu(100), 2);
        c.apply(Event::Gpu(0), 3);
        c.apply(
            Event::Relay {
                slots: 2,
                busy: 1,
                waiting: 4,
            },
            3,
        );
        c.apply(
            Event::Relay {
                slots: 0,
                busy: 0,
                waiting: 0,
            },
            4,
        );
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({
                "gpu":{"sum":100,"samples":2,"last":0,"at":3,"peak":100},
                "relay":{"slots":0,"busy":0,"waiting":0,"at":4,"peak_waiting":4,"slot_samples":2,"busy_samples":1}
            })
        );
    }

    #[test]
    fn latency_counts_successful_replies_only_and_preserves_bounds_across_restarts() {
        let mut c = Compute::default();
        c.apply(Event::GuideUnavailable, 1);
        c.apply(
            Event::Guide {
                kepos: false,
                elapsed: Duration::from_millis(25),
            },
            2,
        );
        c.apply(
            Event::Guide {
                kepos: true,
                elapsed: Duration::from_micros(25001),
            },
            3,
        );
        c.apply(Event::Tutor(Duration::from_secs(301)), 4);
        let mut c: Compute = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        c.apply(
            Event::Guide {
                kepos: true,
                elapsed: Duration::from_millis(1000),
            },
            5,
        );
        let g = c.guide.unwrap();
        assert_eq!((g.kepos, g.other, g.unavailable), (2, 1, 1));
        assert_eq!(g.latency.0[0], 1);
        assert_eq!(g.latency.0[1], 1);
        assert_eq!(g.latency.0[6], 1);
        assert_eq!(g.latency.0.iter().sum::<u64>(), 3);
        assert_eq!(c.tutor.unwrap().0[25], 1);
    }
}
