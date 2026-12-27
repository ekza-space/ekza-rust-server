//! Separate from contribution credit. Text is retained only for an explicitly
//! selected archive mode; Pulse reads only hourly counters.
use super::{nonce, Account, Request};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
const DAY: i64 = 86400;
const WINDOW: i64 = 90 * DAY;
#[derive(Default, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode {
    #[default]
    Temporary,
    Private,
    Public,
}

pub(super) struct Archive(Connection);
impl Archive {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
 PRAGMA foreign_keys=ON;
 CREATE TABLE IF NOT EXISTS dialogues(
 id TEXT PRIMARY KEY,account TEXT NOT NULL,author TEXT NOT NULL,topic TEXT NOT NULL,
 public INTEGER NOT NULL,title TEXT NOT NULL,updated INTEGER NOT NULL,size INTEGER NOT NULL);
 CREATE INDEX IF NOT EXISTS by_owner ON dialogues(topic,account,updated DESC);
 CREATE INDEX IF NOT EXISTS by_room ON dialogues(topic,public,updated DESC);
 CREATE INDEX IF NOT EXISTS by_age ON dialogues(updated);
 CREATE TABLE IF NOT EXISTS replies(
 thread TEXT REFERENCES dialogues(id) ON DELETE CASCADE,n INTEGER, question TEXT NOT NULL,
 answer TEXT NOT NULL, official INTEGER NOT NULL, PRIMARY KEY(thread,n));
 CREATE TABLE IF NOT EXISTS discipline(account TEXT PRIMARY KEY,strikes INTEGER,level INTEGER,until INTEGER,updated INTEGER);
 CREATE TABLE IF NOT EXISTS demand(hour INTEGER,topic TEXT,asked INTEGER DEFAULT 0,answered INTEGER DEFAULT 0,
 shared INTEGER DEFAULT 0,flagged INTEGER DEFAULT 0,tokens INTEGER DEFAULT 0, PRIMARY KEY(hour,topic));")?;
        let store = Self(db);
        store.prune(now())?;
        Ok(store)
    }
    pub fn prune(&self, t: i64) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM dialogues WHERE updated<=?1", [t - WINDOW])?;
        self.0
            .execute("DELETE FROM demand WHERE hour<?1", [t / 3600 - 719])?;
        self.0
            .execute("DELETE FROM discipline WHERE updated<=?1", [t - 7 * DAY])?;
        Ok(())
    }
    pub fn record(
        &self,
        topic: &str,
        asked: bool,
        answered: bool,
        shared: bool,
        flagged: bool,
        tokens: u32,
    ) -> rusqlite::Result<()> {
        self.0.execute("INSERT INTO demand VALUES(?1,?2,?3,?4,?5,?6,?7)
 ON CONFLICT(hour,topic) DO UPDATE SET asked=asked+excluded.asked,answered=answered+excluded.answered,
 shared=shared+excluded.shared,flagged=flagged+excluded.flagged,tokens=tokens+excluded.tokens",
 params![now()/3600,topic,asked,answered,shared,flagged,tokens])?;
        Ok(())
    }
    fn state(&self, account: &str, t: i64) -> rusqlite::Result<(i64, usize, i64)> {
        let (strikes, level, until, last): (i64, usize, i64, i64) = self
            .0
            .query_row(
                "SELECT strikes,level,until,updated FROM discipline WHERE account=?1",
                [account],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .unwrap_or_default();
        Ok((
            if t - last >= DAY { 0 } else { strikes },
            if t - last >= 7 * DAY { 0 } else { level },
            until.max(0),
        ))
    }
    pub fn status(&self, account: &str, t: i64) -> rusqlite::Result<(i64, i64)> {
        let (count, _, until) = self.state(account, t)?;
        Ok((count, (until - t).max(0)))
    }
    pub fn warn(&self, account: &str, t: i64) -> rusqlite::Result<()> {
        let (mut n, mut level, mut until) = self.state(account, t)?;
        if until > t {
            return Ok(());
        }
        n += 1;
        if n >= 3 {
            n = 0;
            until = t + [300, 1800, 7200, DAY][level.min(3)];
            level = (level + 1).min(3);
        }
        self.0.execute(
            "INSERT OR REPLACE INTO discipline VALUES(?1,?2,?3,?4,?5)",
            params![account, n, level, until, t],
        )?;
        Ok(())
    }
    pub fn save(
        &mut self,
        job: &Request,
        answer: &str,
        official: bool,
    ) -> rusqlite::Result<Option<String>> {
        if job.mode == Mode::Temporary {
            return Ok(None);
        }
        let tx = self.0.transaction()?;
        let t = now();
        let public = job.mode == Mode::Public;
        // A bounded chapter keeps the reader's initial payload small. Check
        // ownership before rolling over or appending to an existing chapter.
        let prior = if let Some(id) = &job.thread {
            let size:Option<u32>=tx.query_row(
               "SELECT size FROM dialogues WHERE id=?1 AND topic=?2 AND account=?3 AND public=?4",
               params![id,job.topic,job.student,public],|r|r.get(0)
            ).optional()?;
            let Some(size) = size else { return Ok(None) };
            (size < 40).then(|| id.clone())
        } else {
            None
        };
        let id = prior.clone().unwrap_or_else(nonce);
        if prior.is_none() {
            tx.execute(
                "INSERT INTO dialogues VALUES(?1,?2,?3,?4,?5,?6,?7,0)",
                params![
                    id,
                    job.student,
                    job.author,
                    job.topic,
                    public,
                    job.question.chars().take(100).collect::<String>(),
                    t
                ],
            )?;
        }
        let n: i64 = tx.query_row(
            "UPDATE dialogues SET updated=?1,size=size+1 WHERE id=?2 RETURNING size",
            params![t, id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO replies VALUES(?1,?2,?3,?4,?5)",
            params![id, n, job.question, answer, official],
        )?;
        tx.commit()?;
        Ok(Some(id))
    }
    pub fn list(
        &self,
        topic: &str,
        mine: Option<&Account>,
        page: u32,
    ) -> rusqlite::Result<Vec<Value>> {
        let filter = if mine.is_some() {
            "account=?4"
        } else {
            "public=1 AND ?4 IS NULL"
        };
        let mut query = self.0.prepare(&format!(
            "SELECT id,author,title,updated,size,public FROM dialogues
             WHERE topic=?1 AND updated>?2 AND {filter}
             ORDER BY updated DESC,rowid DESC LIMIT 21 OFFSET ?3"
        ))?;
        let rows = query.query_map(
            params![
                topic,
                now() - WINDOW,
                i64::from(page.min(10000)) * 20,
                mine.map(|a| &a.id)
            ],
            |r| {
                Ok(json!({
                    "id":r.get::<_,String>(0)?,
                    "author":r.get::<_,String>(1)?,
                    "title":r.get::<_,String>(2)?,
                    "updated":r.get::<_,i64>(3)?,
                    "size":r.get::<_,i64>(4)?,
                    "public":r.get::<_,bool>(5)?
                }))
            },
        )?;
        rows.collect()
    }
    pub fn read(
        &self,
        topic: &str,
        id: &str,
        me: Option<&Account>,
        after: u32,
    ) -> rusqlite::Result<Option<Value>> {
        let row = self
            .0
            .query_row(
                "SELECT author,size,public,account=?4 FROM dialogues
             WHERE id=?1 AND topic=?2 AND updated>?3 AND (public=1 OR account=?4)",
                params![id, topic, now() - WINDOW, me.map(|a| &a.id)],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, u32>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, Option<bool>>(3)?.unwrap_or(false),
                    ))
                },
            )
            .optional()?;
        let Some((author, size, public, mine)) = row else {
            return Ok(None);
        };
        let mut stmt = self.0.prepare(
            "SELECT n,question,answer,official FROM replies WHERE thread=?1 AND n>?2 ORDER BY n",
        )?;
        let replies = stmt
            .query_map(params![id, after], |r| {
                Ok(json!({
                    "n":r.get::<_,u32>(0)?,
                    "question":r.get::<_,String>(1)?,
                    "answer":r.get::<_,String>(2)?,
                    "official":r.get::<_,bool>(3)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(
            json!({"id":id,"author":author,"public":public,"mine":mine,"size":size,"replies":replies}),
        ))
    }
    pub fn delete(&self, id: &str, owner: &str) -> rusqlite::Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM dialogues WHERE id=?1 AND account=?2",
            params![id, owner],
        )? == 1)
    }
}
pub(crate) fn report(root: &Path, hours: u64) -> rusqlite::Result<Vec<Value>> {
    let db = Connection::open_with_flags(
        root.join("dialogues.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut stmt = db.prepare(
        "SELECT topic,SUM(asked),SUM(answered),SUM(shared),SUM(flagged),SUM(tokens)
         FROM demand WHERE hour>?1 GROUP BY topic ORDER BY SUM(asked) DESC",
    )?;
    let rows = stmt.query_map([now() / 3600 - hours as i64], |r| {
        Ok(json!({
            "topic":r.get::<_,String>(0)?,
            "asked":r.get::<_,i64>(1)?,
            "answered":r.get::<_,i64>(2)?,
            "shared":r.get::<_,i64>(3)?,
            "flagged":r.get::<_,i64>(4)?,
            "tokens":r.get::<_,i64>(5)?
        }))
    })?;
    rows.collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_data_is_separate_from_pulse() {
        let dir = std::env::temp_dir().join(nonce());
        std::fs::create_dir(&dir).unwrap();
        let db = Archive::open(&dir.join("dialogues.sqlite3")).unwrap();
        let t = now();
        db.0.execute(
            "INSERT INTO dialogues VALUES('test','account','name','math',0,'secret',?1,1)",
            [t],
        )
        .unwrap();
        db.0.execute(
            "INSERT INTO replies VALUES('test',1,'private','text',1)",
            [],
        )
        .unwrap();
        db.record("math", true, false, false, false, 0).unwrap();
        db.record("math", false, true, false, false, 17).unwrap();
        assert_eq!(
            report(&dir, 24).unwrap(),
            vec![json!({"topic":"math","asked":1,"answered":1,"shared":0,"flagged":0,"tokens":17})]
        );
        db.prune(t + WINDOW).unwrap();
        assert_eq!(
            db.0.query_row("SELECT COUNT(*) FROM replies", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(report(&dir, 24).unwrap().is_empty());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn escalating_and_expiring() {
        let a = Archive::open(Path::new(":memory:")).unwrap();
        let mut t = now();
        for delay in [300, 1800, 7200, DAY, DAY] {
            for i in 1..=2 {
                a.warn("s", t).unwrap();
                assert_eq!(a.status("s", t).unwrap(), (i, 0));
            }
            a.warn("s", t).unwrap();
            a.warn("s", t + 1).unwrap();
            assert_eq!(a.status("s", t).unwrap(), (0, delay));
            assert_eq!(a.status("other", t).unwrap(), (0, 0));
            t += delay;
        }
        t += 7 * DAY;
        for _ in 0..3 {
            a.warn("s", t).unwrap()
        }
        assert_eq!(a.status("s", t).unwrap(), (0, 300));
    }
}
