use super::*;

pub async fn handle(
    tx: &Transaction<'_>,
    live: &mut Live,
    parts: &[&str],
    r: &Request,
    digest: &[u8],
    first: bool,
) -> Result<Reply> {
    let auth=tx.query_opt("SELECT id,grant_version,manifest,forecast_ms,revoked_at IS NULL AND expires_at>clock_timestamp()
      FROM installations WHERE key_hash=$1 FOR UPDATE",&[&Sha256::digest(r.key.as_bytes()).to_vec()]).await?.ok_or(Fault::Auth)?;
    if !auth.get::<_, bool>(4) {
        return Err(Fault::Forbidden);
    }
    let node: String = auth.get(0);
    let b = &r.body;
    let pool = &mut live.pool;
    let now = pool.now;
    match parts {
        ["sessions"] => {
            fields(b, &["boot_id", "profile", "manifest_digest"])?;
            let boot = uuid(&b["boot_id"])?;
            if b["profile"] != PROFILE || b["manifest_digest"] != auth.get::<_, String>(2) {
                return Err(Fault::Forbidden);
            }
            let (sid,epoch)=if let Some(row)=tx.query_opt("SELECT id,epoch,closed_ms IS NULL FROM sessions WHERE installation=$1 AND boot_id=$2",&[&node,&boot]).await?{
                if !row.get::<_,bool>(2){return Err(Fault::Conflict)}
                (row.get::<_,String>(0),row.get::<_,i32>(1))
            }else{
                let epoch=tx.query_one("UPDATE installations SET next_epoch=next_epoch+1 WHERE id=$1 RETURNING next_epoch",&[&node]).await?.get(0);
                let sid=new_id();
                let grant=auth.get(1);
                pool.connect(&node,&sid,epoch,grant,auth.get::<_,i32>(3).into())?;
                tx.execute("INSERT INTO sessions(id,installation,boot_id,epoch,grant_version,last_seq,seen_ms,status)
                    VALUES($1,$2,$3,$4,$5,0,$6,'warming')",&[&sid,&node,&boot,&epoch,&grant,&now]).await?;
                (sid,epoch)
            };
            Ok(Reply::Done(
                json!({"session_id":sid,"epoch":epoch,"heartbeat_ms":5000,"stale_ms":15000}),
            ))
        }
        ["sessions", sid, "heartbeat"] => {
            fields(
                b,
                &[
                    "epoch",
                    "seq",
                    "status",
                    "active_attempt_id",
                    "gpu_percent",
                    "vram_mib",
                ],
            )?;
            let epoch = positive(&b["epoch"])?;
            let status: Status =
                serde_json::from_value(b["status"].clone()).map_err(|_| Fault::Invalid)?;
            let gpu = b.get("gpu_percent").map(|v| int(v, 0, 100)).transpose()?;
            let vram = b.get("vram_mib").map(|v| int(v, 0, 1048576)).transpose()?;
            let active = b.get("active_attempt_id").map(uuid).transpose()?;
            pool.heartbeat(&node, sid, epoch, positive(&b["seq"])?, status)?;
            tx.execute(
                "UPDATE sessions SET gpu_percent=$2,vram_mib=$3 WHERE id=$1",
                &[sid, &gpu, &vram],
            )
            .await?;
            if let Some(id) = active {
                if pool.sessions[&node].slot.active.as_deref() != Some(id) {
                    return Ok(Reply::Done(json!({"command":"cancel","attempt_id":id})));
                }
            }
            Ok(Reply::Done(
                json!({"command":if status==Status::Draining{"drain"}else{"continue"}}),
            ))
        }
        ["sessions", sid, "offers"] => {
            fields(b, &["epoch"])?;
            let epoch = positive(&b["epoch"])?;
            if first {
                pool.poll(&node, sid, epoch)?
            }
            let s = pool.session(&node, sid, epoch)?;
            if let Some(id) = &s.slot.active {
                let a = &pool.attempts[id];
                let left = pool.jobs[&a.job].generate_until() - now;
                if a.started.is_some() {
                    return Err(Fault::Conflict);
                }
                return Ok(Reply::Done(
                    json!({"attempt_id":id,"profile":PROFILE,"fence":a.fence,
                    "accept_within_ms":(a.offered+800-now).min(left),"remaining_ms":left}),
                ));
            }
            if s.poll_until <= now {
                return Ok(Reply::Empty);
            }
            Ok(Reply::Wait)
        }
        ["attempts", attempt, "accept"] => {
            fields(b, &["session_id", "epoch", "fence"])?;
            let job = pool.accept(
                &node,
                uuid(&b["session_id"])?,
                positive(&b["epoch"])?,
                attempt,
                positive(&b["fence"])?,
            )?;
            let input = live.inputs.get(&job).ok_or(Fault::Expired)?;
            Ok(Reply::Done(
                json!({"profile":PROFILE,"remaining_ms":pool.jobs[&job].generate_until()-now,"input":input}),
            ))
        }
        ["attempts", attempt, "finish"] => {
            let sid = uuid(&b["session_id"])?;
            let epoch = positive(&b["epoch"])?;
            let fence = positive(&b["fence"])?;
            if let Some(row)=tx.query_opt("SELECT finish_digest FROM attempts WHERE id=$1 AND installation=$2 AND session_id=$3 AND finish_digest IS NOT NULL",
                &[attempt,&node,&sid]).await?{
                return if row.get::<_,Vec<u8>>(0)==digest {Ok(Reply::Empty)}else{Err(Fault::Conflict)}
            }
            let a = pool.check(&node, sid, epoch, attempt, fence)?;
            let measured = a.started.map(|t| now - t);
            let generated = b["outcome"] == "generated";
            let input = b
                .get("input_tokens")
                .map(|v| int(v, i32::from(generated), 4096))
                .transpose()?;
            let output = b
                .get("output_tokens")
                .map(|v| int(v, i32::from(generated), 192))
                .transpose()?;
            let reason = if generated {
                fields(
                    b,
                    &[
                        "session_id",
                        "epoch",
                        "fence",
                        "outcome",
                        "input_tokens",
                        "output_tokens",
                        "model_result",
                    ],
                )?;
                check(input.is_some() && output.is_some())?;
                let choice = &b["model_result"];
                fields(choice, &["target", "reply", "action"])?;
                check(
                    choice["target"] == 1
                        && choice["reply"]
                            .as_str()
                            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 240)
                        && matches!(
                            choice["action"].as_str(),
                            Some("ask" | "help" | "press" | "resist" | "reconcile")
                        ),
                )?;
                "generated"
            } else {
                fields(
                    b,
                    &[
                        "session_id",
                        "epoch",
                        "fence",
                        "outcome",
                        "input_tokens",
                        "output_tokens",
                        "reason",
                    ],
                )?;
                let why = b["reason"].as_str().ok_or(Fault::Invalid)?;
                check(
                    b["outcome"] == "failed"
                        && matches!(
                            why,
                            "busy"
                                | "model_unavailable"
                                | "cancelled"
                                | "timeout"
                                | "invalid_output"
                                | "device_error"
                        ),
                )?;
                if measured.is_none() && why != "busy" {
                    return Err(Fault::Conflict);
                }
                why
            };
            let job = pool.finish(&node, sid, epoch, attempt, fence, generated)?;
            if generated {
                live.answers.insert(job,json!({"model_result":b["model_result"],"attempt_id":attempt,"input_tokens":input,"output_tokens":output}));
            }
            tx.execute(
                "UPDATE attempts SET finish_digest=$2 WHERE id=$1",
                &[attempt, &digest],
            )
            .await?;
            tx.execute(
                "INSERT INTO usage_attempts VALUES($1,$2,$3,$4,$5)",
                &[attempt, &input, &output, &measured, &reason],
            )
            .await?;
            Ok(Reply::Empty)
        }
        _ => Err(Fault::Missing),
    }
}
