//! Completed matches only. No account IDs, names, invite or reconnect codes.
//! One bounded writer, no filesystem work on the simulation threads.
use super::programs::Outcome;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
};

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Table {
    Matches,
    Daily,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    database: String,
    tables: Vec<Table>,
}
impl Binding {
    pub fn valid(&self) -> bool {
        super::catalog::id(&self.database)
            && !self.tables.is_empty()
            && self.tables.len() <= 2
            && self.tables.first() != self.tables.get(1)
    }
}
pub struct Record {
    pub game: String,
    pub program: String,
    pub match_id: String,
    pub outcome: Outcome,
    pub seconds: u64,
    pub private: bool,
}
fn save(dir: &Path, b: &Binding, r: &Record) -> rusqlite::Result<()> {
    let mut conn = Connection::open(dir.join(format!("{}.sqlite3", b.database)))?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    let tx = conn.transaction()?;
    if b.tables.contains(&Table::Matches) {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS arena_matches (
     id TEXT PRIMARY KEY, game TEXT NOT NULL, program TEXT NOT NULL, ended INTEGER NOT NULL,
     seconds INTEGER NOT NULL, private INTEGER NOT NULL, winner INTEGER NOT NULL,
     score_a INTEGER NOT NULL, score_b INTEGER NOT NULL, reason TEXT NOT NULL
    ); CREATE INDEX IF NOT EXISTS arena_game_time ON arena_matches(game, ended);",
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO arena_matches VALUES (?1,?2,?3,unixepoch(),?4,?5,?6,?7,?8,?9)",
            params![
                r.match_id,
                r.game,
                r.program,
                r.seconds,
                r.private,
                r.outcome.winner,
                r.outcome.score[0],
                r.outcome.score[1],
                r.outcome.reason
            ],
        )?;
        if inserted == 0 {
            return Ok(());
        }
    }
    if b.tables.contains(&Table::Daily) {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS arena_daily (
      day TEXT NOT NULL,game TEXT NOT NULL,program TEXT NOT NULL,
      matches INTEGER NOT NULL, seconds INTEGER NOT NULL, forfeits INTEGER NOT NULL,
      PRIMARY KEY(day,game,program));",
        )?;
        tx.execute("INSERT INTO arena_daily VALUES (date('now'),?1,?2,1,?3,?4)
      ON CONFLICT(day,game,program) DO UPDATE SET matches=matches+1,seconds=seconds+excluded.seconds,forfeits=forfeits+excluded.forfeits",
    params![r.game,r.program,r.seconds,r.outcome.reason=="left"])?;
    }
    tx.commit()
}
#[derive(Clone)]
pub struct Journal {
    tx: mpsc::SyncSender<(Binding, Record)>,
    pub failed: Arc<AtomicU64>,
}
impl Journal {
    pub fn new(root: &Path) -> std::io::Result<Self> {
        let dir = root.join("arena");
        std::fs::create_dir_all(&dir)?;
        let (tx, rx) = mpsc::sync_channel(512);
        let failed = Arc::new(AtomicU64::default());
        let errors = failed.clone();
        std::thread::Builder::new()
            .name("arena-journal".into())
            .spawn(move || {
                for (binding, entry) in rx {
                    if let Err(error) = save(&dir, &binding, &entry) {
                        errors.fetch_add(1, Ordering::Relaxed);
                        tracing::error!(%error,"arena result not saved");
                    }
                }
            })?;
        Ok(Self { tx, failed })
    }
    pub fn finish(&self, binding: &Binding, record: Record) {
        if self.tx.try_send((binding.clone(), record)).is_err() {
            self.failed.fetch_add(1, Ordering::Relaxed);
            tracing::error!("arena result queue unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_tables_and_result_accounting_are_isolated() {
        let root = tempfile::tempdir().unwrap();
        let r = Record {
            program: "test-v1".into(),
            game: "test".into(),
            match_id: "arbitrary".into(),
            outcome: Outcome {
                score: [0, 2],
                winner: 1,
                reason: "left",
            },
            seconds: 53,
            private: true,
        };
        let mut b = Binding {
            database: "one".into(),
            tables: vec![Table::Matches, Table::Daily],
        };
        for _ in 0..2 {
            save(root.path(), &b, &r).unwrap()
        }
        b.database = "two".into();
        b.tables = vec![Table::Daily];
        save(root.path(), &b, &r).unwrap();
        for name in ["one", "two"] {
            let db = Connection::open(root.path().join(format!("{name}.sqlite3"))).unwrap();
            let data: (i32, i32, i32) = db
                .query_row(
                    "SELECT matches,seconds,forfeits FROM arena_daily",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(data, (1, 53, 1));
            assert_eq!(
                db.table_exists(None, "arena_matches").unwrap(),
                name == "one"
            );
        }
    }
}
