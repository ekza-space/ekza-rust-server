use super::{homes, HashSet, Op, Player, Request, Result};
use crate::pulse::activity::Event;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

const MAX_FRIENDS: usize = 128;
const MAX_PENDING: usize = 40;

pub(crate) fn schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS friend_profiles (
            tag TEXT PRIMARY KEY NOT NULL,
            account TEXT UNIQUE,
            handle TEXT NOT NULL,
            display_name TEXT NOT NULL,
            show_online INTEGER NOT NULL DEFAULT 1,
            allow_visits INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS friend_links (
            lo TEXT NOT NULL REFERENCES friend_profiles(tag),
            hi TEXT NOT NULL REFERENCES friend_profiles(tag),
            sender TEXT NOT NULL,
            accepted INTEGER NOT NULL DEFAULT 0 CHECK (accepted IN (0,1)),
            PRIMARY KEY (lo, hi),
            CHECK (lo < hi AND sender IN (lo,hi))
        );
        CREATE INDEX IF NOT EXISTS friend_links_hi ON friend_links(hi);",
    )
}

// A tag alone never authorizes a visit. Both sides must have verified owners.
pub(crate) fn may_visit(db: &Connection, visitor: &str, owner: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM friend_profiles v, friend_profiles o, friend_links f
            WHERE v.account=?1 AND o.account=?2 AND o.allow_visits=1
              AND f.lo=min(v.tag,o.tag) AND f.hi=max(v.tag,o.tag) AND f.accepted=1
        )",
        [visitor, owner],
        |r| r.get(0),
    )
}

fn storage(_: rusqlite::Error) -> &'static str {
    "storage"
}

fn remember(db: &Connection, player: &Player, create: bool) -> Result<()> {
    let owner: Option<Option<String>> = db
        .query_row(
            "SELECT account FROM friend_profiles WHERE tag=?1",
            [&player.tag],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    match owner {
        Some(Some(bound)) if player.owner.as_ref().is_some_and(|id| id != &bound) => {
            return Err("conflict");
        }
        None if !create => return Ok(()),
        _ => {}
    }
    db.execute(
        "INSERT INTO friend_profiles(tag,account,handle,display_name) VALUES (?1,?2,?3,?4)
         ON CONFLICT(tag) DO UPDATE SET
            account=COALESCE(account, ?2), handle=?3, display_name=?4
         WHERE (account IS NULL AND ?2 IS NOT NULL) OR handle!=?3 OR display_name!=?4",
        params![player.tag, player.owner, player.handle, player.name],
    )
    .map_err(storage)?;
    Ok(())
}

fn counts(db: &Connection, tag: &str) -> Result<(usize, usize, usize)> {
    db.query_row(
        "SELECT COUNT(*) FILTER (WHERE accepted=1),
                COUNT(*) FILTER (WHERE accepted=0 AND sender=?1),
                COUNT(*) FILTER (WHERE accepted=0 AND sender!=?1)
         FROM friend_links WHERE lo=?1 OR hi=?1",
        [tag],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(storage)
}

fn change(db: &Connection, me: &str, other: &str, op: Op) -> Result<()> {
    let (lo, hi) = (me.min(other), me.max(other));
    let affected = match op {
        Op::Request | Op::Accept => {
            let (mine, outgoing, _) = counts(db, me)?;
            let (theirs, _, incoming) = counts(db, other)?;
            if mine >= MAX_FRIENDS || theirs >= MAX_FRIENDS {
                return Err("limit");
            }
            if op == Op::Request {
                if outgoing >= MAX_PENDING || incoming >= MAX_PENDING {
                    return Err("limit");
                }
                // A crossed request is not an implicit acceptance.
                db.execute(
                    "INSERT INTO friend_links (lo,hi,sender) VALUES (?1,?2,?3)
                     ON CONFLICT(lo,hi) DO NOTHING", [lo,hi,me],
                )
            } else {
                db.execute(
                    "UPDATE friend_links SET accepted=1 WHERE lo=?1 AND hi=?2 AND sender=?3 AND accepted=0",
                    [lo,hi,other],
                )
            }
        }
        Op::Cancel | Op::Decline => db.execute(
            "DELETE FROM friend_links WHERE lo=?1 AND hi=?2 AND sender=?3 AND accepted=0",
            [lo,hi,if op == Op::Cancel {me} else {other}],
        ),
        Op::Remove => db.execute(
            "DELETE FROM friend_links WHERE lo=?1 AND hi=?2 AND accepted=1", [lo,hi],
        ),
        _ => return Err("invalid_request"),
    }.map_err(storage)?;
    if affected != 1 {
        return Err("conflict");
    }
    Ok(())
}

pub(super) struct Outcome {
    pub response: Value,
    pub notify: HashSet<String>,
    pub revoke: bool,
    pub declined: Option<(String, String, String)>,
}

fn snapshot(
    db: &Connection,
    tag: &str,
    online: &HashSet<String>,
    notify_peers: bool,
) -> Result<Outcome> {
    let mut statement = db
        .prepare(
            "SELECT p.tag,p.handle,p.display_name,p.account,f.accepted,f.sender,p.show_online,
                p.allow_visits
         FROM friend_links f JOIN friend_profiles p
           ON p.tag=CASE WHEN f.lo=?1 THEN f.hi ELSE f.lo END
         WHERE f.lo=?1 OR f.hi=?1 ORDER BY p.display_name COLLATE NOCASE,p.tag",
        )
        .map_err(storage)?;
    let mut rows = statement.query([tag]).map_err(storage)?;
    let mut friends = Vec::new();
    let mut incoming = Vec::new();
    let mut outgoing = Vec::new();
    let mut notify = HashSet::new();
    while let Some(row) = rows.next().map_err(storage)? {
        let peer: String = row.get(0).map_err(storage)?;
        let mut data = json!({
            "tag":peer,
            "handle":row.get::<_, String>(1).map_err(storage)?,
            "displayName":row.get::<_, String>(2).map_err(storage)?,
        });
        if row.get::<_, bool>(4).map_err(storage)? {
            let account: String = row.get(3).map_err(storage)?;
            data["online"] =
                json!(row.get::<_, bool>(6).map_err(storage)? && online.contains(&account));
            data["canVisit"] = json!(row.get::<_, bool>(7).map_err(storage)?);
            if notify_peers {
                notify.insert(peer);
            }
            friends.push(data);
        } else if row.get::<_, String>(5).map_err(storage)? == tag {
            outgoing.push(data);
        } else {
            incoming.push(data);
        }
    }
    let (show, visits): (bool, bool) = db
        .query_row(
            "SELECT show_online,allow_visits FROM friend_profiles WHERE tag=?1",
            [tag],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(storage)?
        .unwrap_or((true, true));
    Ok(Outcome {
        response: json!({"friends":friends,"incoming":incoming,"outgoing":outgoing,
            "settings":{"online":show,"visits":visits}}),
        notify,
        revoke: false,
        declined: None,
    })
}

pub(super) fn apply(
    db: &mut Connection,
    me: &Player,
    request: &Request,
    target: Option<&Player>,
    online: &HashSet<String>,
) -> Result<Outcome> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    remember(&tx, me, matches!(request.op, Op::Request | Op::Settings))?;
    let tag = request.tag.as_deref().unwrap_or_default();
    match request.op {
        Op::Visit => {
            let owner: String = tx
                .query_row(
                    "SELECT account FROM friend_profiles WHERE tag=?1 AND account IS NOT NULL",
                    [tag],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?
                .ok_or("visit_unavailable")?;
            if !may_visit(&tx, &request.account_id, &owner).map_err(storage)? {
                return Err("visit_unavailable");
            }
            // Friends can meet even if neither has opened My Space yet.
            // Allocate only after mutual consent and the owner's access check.
            let created = homes::ensure_home(&tx, &owner)?;
            let visit = homes::channel_for(&tx, &owner)
                .map_err(storage)?
                .ok_or("visit_unavailable")?;
            tx.commit().map_err(storage)?;
            if created {
                Event::Created { by_friend: true }.record();
            }
            return Ok(Outcome {
                response: json!({"visit":visit}),
                notify: HashSet::new(),
                revoke: false,
                declined: None,
            });
        }
        Op::List | Op::Play | Op::JoinGame | Op::DeclineGame | Op::CancelGame | Op::LeaveGame => {}
        Op::Settings => {
            tx.execute(
                "UPDATE friend_profiles SET show_online=?1,allow_visits=?2 WHERE tag=?3",
                params![request.online, request.visits, me.tag],
            )
            .map_err(storage)?;
        }
        op => {
            if op == Op::Request {
                let target = target.filter(|p| p.tag == tag).ok_or("not_found")?;
                remember(&tx, target, true)?;
            }
            change(&tx, &me.tag, tag, op)?;
        }
    }
    let mut outcome = snapshot(&tx, &me.tag, online, request.op == Op::Settings)?;
    tx.commit().map_err(storage)?;
    if request.op == Op::Accept {
        Event::Friends.record();
    }
    if request.op != Op::List {
        outcome.notify.insert(me.tag.clone());
        if let Some(other) = &request.tag {
            outcome.notify.insert(other.clone());
        }
    }
    outcome.revoke = request.op == Op::Remove || request.visits == Some(false);
    Ok(outcome)
}
