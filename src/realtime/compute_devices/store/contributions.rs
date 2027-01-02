//! Private contribution calendar and an explicit, revocable public handle.
//! These tables never store individual job IDs, prompts or device details.
use super::*;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    // Runs inside Store::init's IMMEDIATE transaction, after owner_points.
    // The last known bucket need not be today's. Older credits are undated.
    if !db.table_exists(None, "owner_point_history")? {
        db.execute_batch(
            "CREATE TABLE owner_point_history (
                owner TEXT PRIMARY KEY NOT NULL, since TEXT NOT NULL,
                undated INTEGER NOT NULL CHECK(undated>=0)
             ) WITHOUT ROWID;
             CREATE TABLE owner_point_days (
                owner TEXT NOT NULL, day TEXT NOT NULL, points INTEGER NOT NULL CHECK(points>0),
                PRIMARY KEY(owner,day)
             ) WITHOUT ROWID;
             INSERT INTO owner_point_days(owner,day,points)
                SELECT owner,day,today FROM owner_points
                WHERE today>0 AND day=date(day,'+0 days') AND day<=date('now');
             INSERT INTO owner_point_history(owner,since,undated)
                SELECT owner,coalesce(d.day,date('now')),total-coalesce(d.points,0)
                FROM owner_points LEFT JOIN owner_point_days d USING(owner);",
        )?;
    }
    // Independent of the execution order of the v1 total and calendar triggers.
    // A previous binary writing to this DB keeps both counters up to date.
    db.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS log_replies AFTER UPDATE OF replies ON devices
         WHEN NEW.owner IS NOT NULL AND NEW.replies>OLD.replies
         BEGIN
           INSERT INTO owner_point_history(owner,since,undated)
             VALUES(NEW.owner,date('now'),0) ON CONFLICT(owner) DO NOTHING;
           INSERT INTO owner_point_days(owner,day,points)
             VALUES(NEW.owner,date('now'),NEW.replies-OLD.replies)
             ON CONFLICT(owner,day) DO UPDATE SET points=points+excluded.points;
         END;
         CREATE TABLE IF NOT EXISTS owner_ranking (
            owner TEXT PRIMARY KEY NOT NULL, username TEXT NOT NULL
         ) WITHOUT ROWID;",
    )
}

pub(super) fn history(db: &Connection, owner: &str, before: Option<&str>) -> Result<Value> {
    if before.is_some_and(|s| s.len() != 10 || !s.is_ascii()) {
        return Err(BAD);
    }
    // Force normalization to reject e.g. February 31. Exclusive cursor,
    // fixed 30 calendar days per page, including days with no activity.
    let (through, since, undated): (String, String, u64) = db
        .query_row(
            "SELECT CASE WHEN ?2 IS NULL THEN date('now') ELSE date(?2,'-1 day') END,
                    coalesce(h.since,date('now')),coalesce(h.undated,0)
               FROM (SELECT 1) LEFT JOIN owner_point_history h ON h.owner=?1
              WHERE ?2 IS NULL OR (?2=date(?2,'+0 days') AND ?2<=date('now') AND ?2>'0001-01-01')",
            params![owner, before],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(storage)?
        .ok_or(BAD)?;
    if through < since {
        return Err(BAD);
    }
    let mut statement = db
        .prepare(
            "SELECT day,points FROM owner_point_days
          WHERE owner=?1 AND day BETWEEN date(?2,'-29 days') AND ?2 ORDER BY day",
        )
        .map_err(storage)?;
    let days = statement
        .query_map(params![owner, through], |r| {
            Ok(json!({"date":r.get::<_, String>(0)?, "points":r.get::<_, u64>(1)?}))
        })
        .map_err(storage)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage)?;
    Ok(json!({"through":through,"since":since,"undated":undated,"days":days}))
}

// Conservative subset of Registry handles, shorter than even the minimum
// bearer length. Never fall back to a display name, email or account ID.
pub(super) fn safe(name: &str) -> bool {
    (3..=31).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

pub(super) fn ranking(
    db: &Connection,
    owner: &str,
    username: Option<&str>,
    listed: Option<bool>,
) -> Result<Value> {
    if listed == Some(false) {
        db.execute("DELETE FROM owner_ranking WHERE owner=?1", [owner])
            .map_err(storage)?;
    }
    // Consent names one exact handle. Even repeated joins cannot silently
    // replace it after a Registry rename. Leaving removes the snapshot.
    let snapshot: Option<String> = db
        .query_row(
            "SELECT username FROM owner_ranking WHERE owner=?1",
            [owner],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    let username = snapshot.as_deref().or(username);
    if listed == Some(true) && snapshot.is_none() {
        let handle = username.ok_or(DENIED)?;
        let changes = db
            .execute(
                "INSERT INTO owner_ranking(owner,username)
                SELECT owner,?2 FROM owner_points WHERE owner=?1 AND total>0",
                params![owner, handle],
            )
            .map_err(storage)?;
        if changes == 0 {
            return Err(DENIED);
        }
    }
    let mut query = db.prepare(
        "WITH board AS (
           SELECT username,total,owner=?1 AS me, COUNT(*) OVER () AS participants,
              RANK() OVER (ORDER BY total DESC) AS place,
              ROW_NUMBER() OVER (ORDER BY total DESC, username COLLATE NOCASE, username, owner) AS pos
           FROM owner_ranking JOIN owner_points USING(owner)
         )
         SELECT username,total,me,participants,place,pos FROM board WHERE pos<=100 OR me ORDER BY pos"
    ).map_err(storage)?;
    let mut entries = Vec::new();
    let mut participants = 0u64;
    let mut rank = None;
    let mut rows = query.query([owner]).map_err(storage)?;
    while let Some(row) = rows.next().map_err(storage)? {
        let me: bool = row.get(2).map_err(storage)?;
        participants = row.get(3).map_err(storage)?;
        let place: u64 = row.get(4).map_err(storage)?;
        if me {
            rank = Some(place);
        }
        if row.get::<_, u64>(5).map_err(storage)? <= 100 {
            let name: String = row.get(0).map_err(storage)?;
            let total: u64 = row.get(1).map_err(storage)?;
            entries.push(json!({"username":name,"rank":place,"total":total,"me":me}));
        }
    }
    Ok(
        json!({"listed":rank.is_some(),"username":username,"rank":rank,"participants":participants,"entries":entries}),
    )
}
