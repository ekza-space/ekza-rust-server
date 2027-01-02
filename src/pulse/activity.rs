//! Server-side facts only. No account, room, address or game key enters Pulse.
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Event {
    Coverage,
    Created { by_friend: bool },
    Saved { first: bool },
    Conflict,
    SaveFailure,
    Arrived { via_friend: bool },
    Friends,
    Invited,
    Accepted,
}

impl Event {
    pub(crate) fn record(self) {
        super::record(super::Metric::Activity(self));
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Activity {
    first_at: u64,
    created: u64,
    via_friend: u64,
    saves: u64,
    first_saves: u64,
    conflicts: u64,
    failures: u64,
    arrivals: u64,
    friend_arrivals: u64,
    friends: u64,
    invitations: u64,
    accepted: u64,
}

impl Activity {
    pub(crate) fn apply(&mut self, event: Event, now: u64) {
        if self.first_at == 0 || now < self.first_at {
            self.first_at = now;
        }
        match event {
            Event::Coverage => {}
            Event::Created { by_friend } => {
                self.created += 1;
                self.via_friend += u64::from(by_friend);
            }
            Event::Saved { first } => {
                self.saves += 1;
                self.first_saves += u64::from(first);
            }
            Event::Conflict => self.conflicts += 1,
            Event::SaveFailure => self.failures += 1,
            Event::Arrived { via_friend } => {
                self.arrivals += 1;
                self.friend_arrivals += u64::from(via_friend);
            }
            Event::Friends => self.friends += 1,
            Event::Invited => self.invitations += 1,
            Event::Accepted => self.accepted += 1,
        }
    }
}

// Read only aggregate columns from a single snapshot. Homes have no creation
// timestamps. Current totals are deliberately separate from hourly events.
pub(super) fn inventory(data: &Path) -> Option<Value> {
    let db =
        Connection::open_with_flags(data.join("homes.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(150))
        .ok()?;
    db.query_row(
        "SELECT count(*), count(*) FILTER(WHERE revision > 0), coalesce(sum(revision), 0),
                (SELECT count(*) FROM friend_links WHERE accepted=1)
           FROM homes",
        [],
        |row| {
            Ok(json!({
                "created": row.get::<_, u64>(0)?,
                "saved": row.get::<_, u64>(1)?,
                "saves": row.get::<_, u64>(2)?,
                "friendships": row.get::<_, u64>(3)?,
            }))
        },
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_is_aggregate_only_and_missing_storage_stays_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("homes.sqlite");
        assert_eq!(inventory(dir.path()), None);
        assert!(!path.exists());
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE homes(owner TEXT, invite TEXT, revision INTEGER, layout TEXT);
             CREATE TABLE friend_links(lo TEXT, hi TEXT, accepted INTEGER);",
        )
        .unwrap();
        assert_eq!(
            inventory(dir.path()),
            Some(json!({"created":0,"saved":0,"saves":0,"friendships":0}))
        );
        db.execute_batch(
            "INSERT INTO homes VALUES ('a','secret',3,'painting'),('b','other',0,'[]');
             INSERT INTO friend_links VALUES ('a','b',1),('a','c',0);
             BEGIN IMMEDIATE;
             UPDATE homes SET revision=revision+1;",
        )
        .unwrap();
        assert_eq!(
            inventory(dir.path()),
            Some(json!({"created":2,"saved":1,"saves":3,"friendships":1}))
        );
    }

    #[test]
    fn coverage_and_success_subsets_survive_an_hourly_roundtrip() {
        let mut a = Activity::default();
        a.apply(Event::Coverage, 4100);
        assert_eq!(a.saves, 0);
        for event in [
            Event::Created { by_friend: true },
            Event::Created { by_friend: false },
            Event::Arrived { via_friend: true },
            Event::Saved { first: true },
            Event::Saved { first: false },
            Event::Conflict,
            Event::SaveFailure,
            Event::Friends,
            Event::Invited,
            Event::Accepted,
        ] {
            a.apply(event, 4110);
        }
        let restored: Activity = serde_json::from_slice(&serde_json::to_vec(&a).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            json!({"firstAt":4100,"created":2,"viaFriend":1,"arrivals":1,"friendArrivals":1,
                "saves":2,"firstSaves":1,"conflicts":1,"failures":1,
                "friends":1,"invitations":1,"accepted":1})
        );
    }
}
