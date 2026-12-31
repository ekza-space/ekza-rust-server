use super::*;

// Text is available only in the live owner. This query also works after a restart.
const LOOKUP: &str = "SELECT j.id,j.turn_id,j.state,j.reason,j.deadline_ms,j.winner,a.operator_ref,
    coalesce(r.outcome,'none'),coalesce(NOT j.withdrawn AND i.revoked_at IS NULL
      AND i.expires_at>clock_timestamp() AND i.grant_version=a.grant_version
      AND r.outcome IS DISTINCT FROM 'discarded',false),r.reply_id
    FROM jobs j LEFT JOIN attempts a ON j.winner=a.id
    LEFT JOIN installations i ON a.installation=i.id LEFT JOIN receipts r ON j.id=r.job_id ";

fn timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if !(b.len() == 20 || (22..=24).contains(&b.len())) || b.last() != Some(&b'Z') {
        return false;
    }
    b[..b.len() - 1].iter().enumerate().all(|(i, c)| match i {
        4 | 7 => *c == b'-',
        10 => *c == b'T',
        13 | 16 => *c == b':',
        19 => *c == b'.',
        _ => c.is_ascii_digit(),
    })
}

pub async fn handle(
    tx: &Transaction<'_>,
    live: &mut Live,
    epoch: i64,
    parts: &[&str],
    r: &Request,
    digest: &[u8],
) -> Result<Reply> {
    let b = &r.body;
    let now = live.pool.now;
    if parts == ["jobs"] && !r.get {
        fields(
            b,
            &[
                "turn_id",
                "profile",
                "policy_version",
                "subject_ref",
                "author_ref",
                "budget_ms",
                "expires_at",
                "input",
            ],
        )?;
        let turn = b["turn_id"].as_str().ok_or(Fault::Invalid)?;
        check(hex(turn, 32) && r.turn.as_deref() == Some(turn))?;
        let budget = Ms::from(int(&b["budget_ms"], 1000, 15000)?);
        if b["profile"] != PROFILE
            || b["subject_ref"] != "orbit-kitten"
            || b["author_ref"] != "studio-1"
            || b["policy_version"] != 7
        {
            return Err(Fault::Forbidden);
        }
        let input = &b["input"];
        fields(input, &["prompt", "system"])?;
        for (key, limit) in [("prompt", 16000), ("system", 5000)] {
            check(
                input[key]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.len() <= limit),
            )?;
        }
        let expires = b["expires_at"].as_str().ok_or(Fault::Invalid)?;
        check(timestamp(expires))?;
        if let Some(row) = tx
            .query_opt("SELECT id,fingerprint FROM jobs WHERE turn_id=$1", &[&turn])
            .await?
        {
            if row.get::<_, Vec<u8>>(1) != digest {
                return Err(Fault::Conflict);
            }
            return Ok(Reply::Done(json!({"job_id":row.get::<_,String>(0)})));
        }
        let absolute: Ms = tx
            .query_one(
                "SELECT floor(extract(epoch from $1::text::timestamptz)*1000)::bigint",
                &[&expires],
            )
            .await?
            .get(0);
        let deadline = absolute.min(now + budget);
        let id = new_id();
        live.pool.enqueue(&id, deadline)?;
        tx.execute("INSERT INTO jobs(id,turn_id,fingerprint,owner_epoch,created_ms,deadline_ms,subject_ref,author_ref,policy_version,state)
                    VALUES($1,$2,$3,$4,$5,$6,'orbit-kitten','studio-1',7,'queued')",
            &[&id,&turn,&digest,&epoch,&now,&deadline]).await?;
        live.inputs.insert(id.clone(), input.clone());
        return Ok(Reply::Done(json!({"job_id":id})));
    }
    let (key, column) = match parts {
        ["turns", key] if r.get => (*key, "turn_id"),
        ["jobs", key] if r.get => (*key, "id"),
        ["jobs", key, "events" | "cancel"] if !r.get => (*key, "id"),
        _ => return Err(Fault::Missing),
    };
    let row = tx
        .query_opt(&format!("{LOOKUP} WHERE j.{column}=$1"), &[&key])
        .await?
        .ok_or(Fault::Missing)?;
    let id: &str = row.get(0);
    let state: &str = row.get(2);
    let winner: Option<&str> = row.get(5);
    let outcome: &str = row.get(7);
    let allowed: bool = row.get(8);
    if parts[0] == "turns" {
        let mut v = json!({"turn_id":key,"job_id":id,"state":state,"outcome":outcome,"use_allowed":allowed});
        if let Some(a) = winner {
            v["winner_attempt_id"] = json!(a);
            v["operator_ref"] = json!(row.get::<_, &str>(6));
        }
        return Ok(Reply::Done(v));
    }
    if r.get {
        let left = row.get::<_, Ms>(4) - now;
        let mut value = json!({"job_id":id,"state":state});
        match state {
            "cancelled" | "failed" | "expired" => value["reason"] = json!(row.get::<_, &str>(3)),
            "candidate" => {
                if !allowed || left <= 0 {
                    return Err(Fault::Expired);
                }
                value = live.answers.get(id).ok_or(Fault::Expired)?.clone();
                value["job_id"] = json!(id);
                value["state"] = json!(state);
                value["remaining_ms"] = json!(left);
            }
            _ => value["remaining_ms"] = json!(left),
        }
        return Ok(Reply::Done(value));
    }
    if parts[2] == "cancel" {
        fields(b, &["reason"])?;
        check(matches!(
            b["reason"].as_str(),
            Some("forgotten" | "client_left" | "revoked" | "deadline" | "replaced")
        ))?;
        if state == "candidate" {
            tx.execute("UPDATE jobs SET withdrawn=true WHERE id=$1", &[&id])
                .await?;
            live.answers.remove(id);
        } else if live.pool.jobs.contains_key(id) {
            live.pool.cancel(id)?
        }
        return Ok(Reply::Empty);
    }
    fields(b, &["event_id", "attempt_id", "kind", "reply_id"])?;
    let event = uuid(&b["event_id"])?;
    let attempt = uuid(&b["attempt_id"])?;
    let reply = b["reply_id"]
        .as_str()
        .filter(|s| hex(s, 32))
        .ok_or(Fault::Invalid)?;
    let kind = b["kind"].as_str().ok_or(Fault::Invalid)?;
    check(matches!(
        kind,
        "discarded" | "committed" | "published" | "acknowledged"
    ))?;
    if let Some(saved) = tx
        .query_opt(
            "SELECT digest,job_id FROM inbox WHERE event_id=$1",
            &[&event],
        )
        .await?
    {
        if saved.get::<_, Vec<u8>>(0) != digest || saved.get::<_, &str>(1) != id {
            return Err(Fault::Conflict);
        }
        return Ok(Reply::Empty);
    }
    if winner != Some(attempt) || row.get::<_, Option<&str>>(9).is_some_and(|v| v != reply) {
        return Err(Fault::Conflict);
    }
    match (outcome, kind) {
        ("none", "committed" | "discarded") => {
            if kind == "committed" && !allowed {
                return Err(Fault::Forbidden);
            }
            let committed = (kind == "committed").then_some(now);
            tx.execute("INSERT INTO receipts(job_id,attempt_id,reply_id,outcome,committed_ms) VALUES($1,$2,$3,$4,$5)",
                &[&id,&attempt,&reply,&kind,&committed]).await?;
            live.answers.remove(id);
        }
        ("committed", "published") => {
            tx.execute(
                "UPDATE receipts SET outcome='published',published_ms=$2 WHERE job_id=$1",
                &[&id, &now],
            )
            .await?;
        }
        ("published", "acknowledged") => {
            tx.execute(
                "UPDATE receipts SET outcome='acknowledged',ack_ms=$2 WHERE job_id=$1",
                &[&id, &now],
            )
            .await?;
        }
        _ => return Err(Fault::Conflict),
    }
    tx.execute(
        "INSERT INTO inbox VALUES($1,$2,$3,$4)",
        &[&event, &id, &digest, &now],
    )
    .await?;
    Ok(Reply::Empty)
}
