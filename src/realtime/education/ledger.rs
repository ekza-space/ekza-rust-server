//! Durable social credit. Never store questions, answers, network addresses or device keys.
use super::{Account, BUILD, MODEL};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;

#[derive(Default, Serialize)]
pub(super) struct Score {
    name: String,
    points: u64,
    tokens: u64,
    models: Vec<Usage>,
}

#[derive(Serialize)]
struct Usage {
    model: String,
    answers: u64,
    tokens: u64,
}
pub(super) struct Ledger(Connection);

impl Ledger {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS equipment (
             digest BLOB PRIMARY KEY, account TEXT NOT NULL, name TEXT NOT NULL, official INTEGER NOT NULL,
             expires INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS equipment_owner ON equipment(account);
            CREATE TABLE IF NOT EXISTS reviewed_installations (
             digest BLOB PRIMARY KEY, build TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS model_usage (
             account TEXT NOT NULL, model TEXT NOT NULL, answers INTEGER NOT NULL, tokens INTEGER NOT NULL,
             PRIMARY KEY (account,model));
            CREATE TABLE IF NOT EXISTS scores (
             account TEXT PRIMARY KEY, name TEXT NOT NULL, points INTEGER NOT NULL, tokens INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS thanks (
             contributor TEXT NOT NULL, student TEXT NOT NULL, day TEXT NOT NULL, count INTEGER NOT NULL,
             PRIMARY KEY (contributor,student,day));")?;
        Ok(Self(db))
    }
    // A grant can attribute work only. It is not a Registry session or teacher key.
    pub fn registered(&self, user: &str) -> rusqlite::Result<u32> {
        self.0.query_row(
            "SELECT count(*) FROM equipment WHERE account=?1 AND expires>unixepoch()",
            [user],
            |r| r.get(0),
        )
    }
    pub fn enroll(&self, digest: &[u8], owner: &Account, official: bool) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM equipment WHERE expires<=unixepoch()", [])?;
        self.0.execute(
            "INSERT INTO equipment VALUES(?1,?2,?3,?4,unixepoch()+7776000)",
            params![digest, owner.id, owner.name, official],
        )?;
        Ok(())
    }
    pub fn restore(&self, digest: &[u8], official: bool) -> rusqlite::Result<Option<Account>> {
        self.0
            .query_row(
                "SELECT account,name FROM equipment
            WHERE digest=?1 AND official=?2 AND expires>unixepoch()",
                params![digest, official],
                |r| {
                    Ok(Account {
                        id: r.get(0)?,
                        name: r.get(1)?,
                    })
                },
            )
            .optional()
    }
    // Written out of band by the operator after checking the enrolled machine.
    // Enrollment alone never grants access to learner questions.
    pub fn approved(&self, tag: &[u8]) -> bool {
        self.0.query_row("SELECT EXISTS(SELECT 1 FROM reviewed_installations r JOIN equipment e USING(digest)
        WHERE r.digest=?1 AND build=?2 AND e.official=0 AND expires>unixepoch())",
        params![tag,BUILD], |r| r.get(0)).unwrap_or(false)
    }
    pub fn suspend(&self, tag: &[u8]) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM reviewed_installations WHERE digest=?1", [tag])?;
        Ok(())
    }
    pub fn forget_devices(&self, account: &str) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM equipment WHERE account=?1", [account])?;
        Ok(())
    }
    pub fn delivered(
        &mut self,
        owner: &Account,
        student: &str,
        tokens: u32,
    ) -> rusqlite::Result<()> {
        if owner.id == student || tokens == 0 {
            return Ok(());
        }
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO scores VALUES(?1,?2,0,?3)
            ON CONFLICT(account) DO UPDATE SET name=excluded.name,tokens=tokens+excluded.tokens",
            params![owner.id, owner.name, tokens],
        )?;
        tx.execute(
            "INSERT INTO model_usage VALUES(?1,?2,1,?3)
        ON CONFLICT(account,model) DO UPDATE SET answers=answers+1,tokens=tokens+excluded.tokens",
            params![owner.id, MODEL, tokens],
        )?;
        tx.commit()
    }
    // A card can display the two totals without learning the donor identity used in the ledger.
    pub fn card(root: &Path, account: String) -> Option<serde_json::Value> {
        let db = Connection::open_with_flags(
            root.join("education.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        let score = Self(db).mine(&account).ok()?;
        (score.tokens > 0).then(|| serde_json::json!({"points":score.points,"tokens":score.tokens,"models":score.models}))
    }
    // Called at most once for a delivered turn. An exaggerated token claim cannot buy rank.
    pub fn thank(&mut self, owner: &Account, student: &str, tokens: u32) -> rusqlite::Result<bool> {
        if owner.id == student || tokens == 0 {
            return Ok(false);
        }
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM thanks WHERE day < date('now')", [])?;
        let credited = tx.execute(
            "INSERT INTO thanks VALUES(?1,?2,date('now'),1)
            ON CONFLICT(contributor,student,day) DO UPDATE SET count=count+1 WHERE count<10",
            params![owner.id, student],
        )?;
        if credited == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE scores SET points=points+1 WHERE account=?1",
            [&owner.id],
        )?;
        tx.commit()?;
        Ok(true)
    }
    pub fn mine(&self, id: &str) -> rusqlite::Result<Score> {
        let mut score = self
            .0
            .query_row(
                "SELECT name, points, tokens FROM scores WHERE account=?1",
                [id],
                |r| {
                    Ok(Score {
                        name: r.get(0)?,
                        points: r.get(1)?,
                        tokens: r.get(2)?,
                        models: vec![],
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        let mut stmt=self.0.prepare("SELECT model,answers,tokens FROM model_usage WHERE account=?1 ORDER BY tokens DESC,model")?;
        score.models = stmt
            .query_map([id], |r| {
                Ok(Usage {
                    model: r.get(0)?,
                    answers: r.get(1)?,
                    tokens: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(score)
    }
    pub fn top(&self) -> rusqlite::Result<Vec<Score>> {
        let mut stmt = self.0.prepare(
            "SELECT account FROM scores WHERE tokens>0 ORDER BY tokens DESC,points DESC,name,account LIMIT 10",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|id| self.mine(&id?)).collect()
    }
}

#[test]
fn independent_endorsements_only() {
    let mut db = Ledger::open(Path::new(":memory:")).unwrap();
    let user = Account {
        id: "one".into(),
        name: "Ada".into(),
    };
    db.delivered(&user, "one", 90).unwrap();
    assert_eq!(db.mine("one").unwrap().tokens, 0);
    db.delivered(&user, "two", 610).unwrap();
    db.delivered(&user, "three", 20).unwrap();
    let totals = db.top().unwrap();
    assert_eq!(totals[0].models[0].model, MODEL);
    assert_eq!(totals[0].models[0].answers, 2);
    assert_eq!(totals[0].models[0].tokens, 630);
    assert!(!db.thank(&user, "one", 90).unwrap());
    assert!(!db.thank(&user, "two", 0).unwrap());
    for _ in 0..10 {
        assert!(db.thank(&user, "two", 50).unwrap());
    }
    assert!(!db.thank(&user, "two", 90).unwrap());
    assert!(db.thank(&user, "three", 20).unwrap());
    assert_eq!(db.mine("one").unwrap().tokens, 630);
    assert_eq!(db.top().unwrap()[0].points, 11);
}

#[test]
fn registration_is_scoped_and_revocable() {
    let store = Ledger::open(Path::new(":memory:")).unwrap();
    let user = Account {
        id: "alice".into(),
        name: "Alice".into(),
    };
    store.enroll(b"tag", &user, false).unwrap();
    assert!(store.restore(b"tag", true).unwrap().is_none());
    assert!(store.restore(b"other", false).unwrap().is_none());
    assert_eq!(store.restore(b"tag", false).unwrap().unwrap().id, "alice");
    store.forget_devices("other").unwrap();
    assert_eq!(store.registered("alice").unwrap(), 1);
    store
        .0
        .execute("UPDATE equipment SET expires=0", [])
        .unwrap();
    assert!(store.restore(b"tag", false).unwrap().is_none());
    assert_eq!(store.registered("alice").unwrap(), 0);
    store.enroll(b"new", &user, true).unwrap();
    store.forget_devices("alice").unwrap();
    assert!(store.restore(b"new", true).unwrap().is_none());
}
