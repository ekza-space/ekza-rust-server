//! The game log and both ratings commit in the same SQLite transaction.
//! The durable IDs are Registry accounts, never socket IDs or client names.
use super::{Player, Table};
use rusqlite::{params, Connection, OptionalExtension, Result};
use serde_json::{json, Value};
use std::path::Path;

pub(super) struct League(Connection);

impl League {
    pub fn open(root: &Path) -> Result<Self> {
        let db = Connection::open(root.join("chess.sqlite3"))?;
        db.execute_batch("
            PRAGMA foreign_keys=ON;
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS players (
                account TEXT PRIMARY KEY, name TEXT NOT NULL, rating INTEGER NOT NULL DEFAULT 1200,
                wins INTEGER NOT NULL DEFAULT 0, draws INTEGER NOT NULL DEFAULT 0, losses INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS games (
                id INTEGER PRIMARY KEY, white TEXT NOT NULL REFERENCES players(account),
                black TEXT NOT NULL REFERENCES players(account), white_name TEXT NOT NULL, black_name TEXT NOT NULL,
                started INTEGER NOT NULL DEFAULT (unixepoch()), ended INTEGER, result TEXT, delta INTEGER,
                moves TEXT NOT NULL DEFAULT '', ply INTEGER NOT NULL DEFAULT 0, CHECK(white<>black)
            );
            CREATE INDEX IF NOT EXISTS chess_rank ON players(rating DESC);
            CREATE INDEX IF NOT EXISTS chess_white ON games(white,id DESC);
            CREATE INDEX IF NOT EXISTS chess_black ON games(black,id DESC);
            UPDATE games SET result='interrupted',ended=unixepoch() WHERE result IS NULL;
        ")?;
        Ok(Self(db))
    }

    pub fn begin(&mut self, w: &Player, b: &Player) -> Result<i64> {
        let tx = self.0.transaction()?;
        for p in [w, b] {
            tx.execute(
                "INSERT INTO players(account,name) VALUES(?1,?2)
            ON CONFLICT(account) DO UPDATE SET name=excluded.name",
                params![p.account, p.name],
            )?;
        }
        tx.execute(
            "INSERT INTO games(white,black,white_name,black_name) VALUES(?1,?2,?3,?4)",
            params![w.account, b.account, w.name, b.name],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    pub fn record(&mut self, table: &Table) -> Result<Option<i32>> {
        let id = table.game.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let tx = self.0.transaction()?;
        let changed = tx.execute(
            "UPDATE games SET ply=?2, moves=?3, result=?4,
          ended=CASE WHEN ?4 IS NOT NULL THEN unixepoch() END WHERE id=?1 AND result IS NULL",
            params![id, table.ply, table.moves.join(" "), table.result],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let mut delta = None;
        // A quick abort before both players have made two moves is unrated.
        if let Some(result) = table.result.filter(|_| table.ply >= 4) {
            let (w,b,wr,br):(String,String,i32,i32)=tx.query_row(
              "SELECT white,black,w.rating,b.rating FROM games g JOIN players w ON g.white=w.account
               JOIN players b ON g.black=b.account WHERE g.id=?1",[id],
              |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            let score = match result {
                "whiteMate" | "blackLeft" | "blackTime" => 1.0,
                "blackMate" | "whiteLeft" | "whiteTime" => 0.0,
                "draw" => 0.5,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            let expected = 1.0 / (1.0 + 10.0_f64.powf(f64::from(br - wr) / 400.0));
            let d = (24.0 * (score - expected)).round() as i32;
            for (account, change, points) in [(w, d, score), (b, -d, 1.0 - score)] {
                tx.execute("UPDATE players SET rating=rating+?1, wins=wins+?2, draws=draws+?3, losses=losses+?4
                  WHERE account=?5",params![change,points==1.0,points==0.5,points==0.0,account])?;
            }
            tx.execute("UPDATE games SET delta=?1 WHERE id=?2", params![d, id])?;
            delta = Some(d);
        }
        tx.commit()?;
        Ok(delta)
    }

    pub fn listing(&self, before: i64, account: Option<&str>) -> Result<Value> {
        let mut stmt = self.0.prepare(
            "SELECT name,rating,wins,draws,losses FROM players WHERE wins+draws+losses>0
           ORDER BY rating DESC,wins DESC,name,account LIMIT 50",
        )?;
        let leaders = stmt
            .query_map([], |r| {
                Ok(json!({
                    "name":r.get::<_,String>(0)?,"rating":r.get::<_,i64>(1)?,
                    "wins":r.get::<_,i64>(2)?,"draws":r.get::<_,i64>(3)?,"losses":r.get::<_,i64>(4)?
                }))
            })?
            .collect::<Result<Vec<_>>>()?;
        let mut stmt = self.0.prepare(
            "SELECT id,white_name,black_name,ply,result,delta,ended FROM games
           WHERE result IS NOT NULL AND ply>0 AND id<?1 AND (?2 IS NULL OR white=?2 OR black=?2)
           ORDER BY id DESC LIMIT 13",
        )?;
        let mut games=stmt.query_map(params![if before>0{before}else{i64::MAX},account],|r|Ok(json!({
            "id":r.get::<_,i64>(0)?,"white":r.get::<_,String>(1)?,"black":r.get::<_,String>(2)?,
            "ply":r.get::<_,i64>(3)?,"result":r.get::<_,String>(4)?,"delta":r.get::<_,Option<i64>>(5)?,
            "time":r.get::<_,i64>(6)?
        })))?.collect::<Result<Vec<_>>>()?;
        let more = games.len() > 12;
        games.truncate(12);
        Ok(json!({"games":games,"leaders":leaders,"more":more,"mine":account.is_some()}))
    }

    pub fn replay(&self, id: i64) -> Result<Option<Value>> {
        self.0.query_row("SELECT white_name,black_name,moves,result,ended,ply,delta FROM games
          WHERE id=?1 AND result IS NOT NULL AND ply>0",[id],|r| Ok(json!({
            "id":id,"white":r.get::<_,String>(0)?,"black":r.get::<_,String>(1)?,
            "moves":r.get::<_,String>(2)?,"result":r.get::<_,String>(3)?,
            "time":r.get::<_,i64>(4)?,"ply":r.get::<_,usize>(5)?,"delta":r.get::<_,Option<i64>>(6)?
        }))).optional()
    }
}
