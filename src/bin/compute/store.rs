use super::*;
use tokio_postgres::{Client, Transaction};

#[derive(Clone, Default)]
pub struct Live {
    pub pool: Scheduler,
    // These are the only copies outside request/response buffers. Never log or persist.
    pub inputs: BTreeMap<Id, Value>,
    pub answers: BTreeMap<Id, Value>,
}

pub struct Store {
    pub client: Client,
    pub epoch: i64,
    pub live: Live,
}

pub fn name<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

impl Store {
    pub async fn acquire(mut client: Client) -> Result<Self> {
        client.batch_execute("SET search_path = compute, pg_catalog; SET statement_timeout='2s'; SET lock_timeout='500ms'; SET idle_in_transaction_session_timeout='4s'").await?;
        // A session lock dies with this single connection. Never reconnect in place.
        if !client
            .query_one("SELECT pg_try_advisory_lock(751320,1)", &[])
            .await?
            .get::<_, bool>(0)
        {
            return Err(Fault::Conflict);
        }
        let tx = client.transaction().await?;
        let epoch=tx.query_one("INSERT INTO regional_owners VALUES ('guide.v1',1,$1)
          ON CONFLICT(partition_id) DO UPDATE SET epoch=regional_owners.epoch+1, owner_id=$1 RETURNING epoch",
          &[&new_id()]).await?.get(0);
        let now = clock(&tx, epoch).await?;
        tx.execute(
            "UPDATE sessions SET closed_ms=$1 WHERE closed_ms IS NULL",
            &[&now],
        )
        .await?;
        tx.execute("UPDATE jobs SET state='failed',reason='lost_owner' WHERE state IN ('queued','offered','running')",&[]).await?;
        tx.execute("WITH closed AS (UPDATE attempts SET ended_ms=$1, reason='lost_owner' WHERE ended_ms IS NULL RETURNING id,started_ms)
          INSERT INTO usage_attempts(attempt_id,measured_ms,result) SELECT id,$1-started_ms,'lost_owner' FROM closed",&[&now]).await?;
        tx.commit().await?;
        Ok(Self {
            client,
            epoch,
            live: Live::default(),
        })
    }
}

pub async fn clock(tx: &Transaction<'_>, epoch: i64) -> Result<Ms> {
    let now: Ms = tx
        .query_opt(
            "SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint FROM regional_owners
        WHERE partition_id='guide.v1' AND epoch=$1 FOR UPDATE",
            &[&epoch],
        )
        .await?
        .ok_or(Fault::Unavailable)?
        .get(0);
    let local = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Fault::Unavailable)?
        .as_millis() as i64;
    if local.abs_diff(now) > 250 {
        return Err(Fault::Unavailable);
    }
    Ok(now)
}

impl Live {
    pub async fn advance(&mut self, tx: &Transaction<'_>, now: Ms) -> Result<()> {
        self.pool.advance(now)?;
        if !self.pool.sessions.is_empty() {
            let ids: Vec<_> = self.pool.sessions.keys().cloned().collect();
            let valid: BTreeMap<String, i32> = tx
                .query(
                    "SELECT id,grant_version FROM installations WHERE id=ANY($1)
                AND revoked_at IS NULL AND expires_at>clock_timestamp() ORDER BY id FOR SHARE",
                    &[&ids],
                )
                .await?
                .into_iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            for node in ids {
                if valid.get(&node) != Some(&self.pool.sessions[&node].grant) {
                    self.pool.disconnect(&node, true);
                }
            }
        }
        Ok(())
    }

    pub fn prune(&mut self) {
        let pool = &mut self.pool;
        pool.jobs
            .retain(|_, j| j.pending() || (j.phase == Phase::Candidate && j.deadline > pool.now));
        pool.attempts.retain(|_, a| pool.jobs.contains_key(&a.job));
        self.inputs
            .retain(|k, _| pool.jobs.get(k).is_some_and(|j| j.pending()));
        self.answers.retain(|k, _| pool.jobs.contains_key(k));
    }
}

// Changed rows only. Close previous assignments before inserting any replacement.
pub async fn save(tx: &Transaction<'_>, old: &Scheduler, pool: &Scheduler) -> Result<()> {
    for (node, s) in &old.sessions {
        if pool
            .sessions
            .get(node)
            .is_none_or(|current| current.id != s.id)
        {
            tx.execute(
                "UPDATE sessions SET closed_ms=$2 WHERE id=$1",
                &[&s.id, &pool.now],
            )
            .await?;
        }
    }
    for (node, s) in &pool.sessions {
        if old.sessions.get(node) == Some(s) {
            continue;
        }
        tx.execute(
            "UPDATE sessions SET last_seq=$2, seen_ms=$3, status=$4 WHERE id=$1",
            &[&s.id, &s.seq, &s.seen, &name(s.status)],
        )
        .await?;
    }
    for a in pool
        .attempts
        .values()
        .filter(|a| a.ended.is_some() && old.attempts.get(&a.id) != Some(a))
    {
        tx.execute(
            "UPDATE attempts SET ended_ms=$2,reason=$3 WHERE id=$1 AND ended_ms IS NULL",
            &[&a.id, &a.ended, &a.reason],
        )
        .await?;
        let measured = a.started.map(|start| pool.now - start);
        tx.execute("INSERT INTO usage_attempts(attempt_id,measured_ms,result) VALUES($1,$2,$3) ON CONFLICT(attempt_id) DO NOTHING",
            &[&a.id,&measured,&a.reason]).await?;
    }
    for a in pool.attempts.values().filter(|a| a.ended.is_none()) {
        match old.attempts.get(&a.id) {
            None => {
                tx.execute("INSERT INTO attempts(id,job_id,installation,session_id,operator_ref,grant_version,epoch,fence,offered_ms)
                  SELECT $1,$2,id,$4,operator_ref,$5,$6,$7,$8 FROM installations WHERE id=$3",
                  &[&a.id,&a.job,&a.installation,&a.session,&a.grant,&a.epoch,&a.fence,&a.offered]).await?;
            }
            Some(prev) if prev.started != a.started => {
                tx.execute(
                    "UPDATE attempts SET started_ms=$2 WHERE id=$1",
                    &[&a.id, &a.started],
                )
                .await?;
            }
            _ => {}
        }
    }
    for (id, j) in &pool.jobs {
        if old.jobs.get(id) == Some(j) {
            continue;
        }
        let winner = if j.phase == Phase::Candidate {
            j.attempt.as_ref()
        } else {
            None
        };
        tx.execute(
            "UPDATE jobs SET state=$2,fence=$3,reason=$4,winner=$5 WHERE id=$1",
            &[id, &name(j.phase), &j.fence, &j.reason, &winner],
        )
        .await?;
    }
    Ok(())
}
