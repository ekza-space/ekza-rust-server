use super::*;

impl Store {
    async fn owner(&self, account: &str, body: Value, now: u64) -> Result<Value> {
        self.account(account, Some(account), body, now).await
    }
}

const NOW: u64 = 1_800_000_000;
const GPU: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BUILD: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn pair_request() -> Value {
    json!({"action":"pair", "name":"NGC27 GPU_1.0-x", "digest": BUILD})
}

fn claim(pair: &Value) -> Value {
    json!({"action":"claim","id":pair["id"],"code":pair["code"],"allowGuide":true})
}

async fn tested(db: &Store, key: &str) -> String {
    let pair = db.device(key, pair_request(), NOW).await.unwrap();
    let id = pair["id"].as_str().unwrap();
    let claimed = db.owner("alice", claim(&pair), NOW).await.unwrap();
    assert_eq!(claimed["device"]["state"], "paired");
    assert_eq!(db.review(id, BUILD, true, NOW).await, Err(DENIED));
    let tested = db
        .device(key, json!({"action":"test","ms":987}), NOW)
        .await
        .unwrap();
    assert_eq!(tested["device"]["state"], "review");
    assert_eq!(tested["device"]["testMs"], 987);
    assert_eq!(db.authorize(key, NOW).await, Err(DENIED));
    id.to_owned()
}

#[tokio::test]
async fn pair_is_retryable_short_lived_consent_bound_and_single_use() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let pair = db.device(GPU, pair_request(), NOW).await.unwrap();
    assert_eq!(pair["expiresAt"], NOW + 600);
    assert!(pairing_hash(pair["code"].as_str().unwrap()).is_ok());
    assert_eq!(
        pair,
        db.device(GPU, pair_request(), NOW + 59).await.unwrap()
    );
    let preview = json!({"action":"preview","code":pair["code"]});
    let view = db.owner("alice", preview.clone(), NOW).await.unwrap();
    assert_eq!(
        view,
        json!({"device":{
            "id":pair["id"],"name":pair_request()["name"],"state":"pending",
            "digest":BUILD,"testMs":null,"approved":false,"expiresAt":NOW+600,
            "online":false,"lastSeen":null,"gpuPercent":null,"replies":0,
        }})
    );
    assert_eq!(
        db.owner("alice", preview.clone(), NOW + 600).await,
        Err(StatusCode::GONE)
    );
    let new = db.device(GPU, pair_request(), NOW + 600).await.unwrap();
    assert_ne!(pair["id"], new["id"]);
    assert_eq!(db.owner("alice", preview, NOW + 600).await, Err(DENIED));
    let mut invalid = claim(&new);
    invalid["allowGuide"] = json!(false);
    assert_eq!(db.owner("alice", invalid, NOW + 601).await, Err(DENIED));
    let mut wrong = claim(&new);
    wrong["id"] = pair["id"].clone();
    assert_eq!(db.owner("alice", wrong, NOW + 601).await, Err(DENIED));
    let second = Store::open(dir.path()).unwrap();
    let (a, b) = tokio::join!(
        db.owner("alice", claim(&new), NOW + 601),
        second.owner("bob", claim(&new), NOW + 601)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let stranger = if a.is_ok() { "bob" } else { "alice" };
    assert_eq!(
        db.owner(stranger, json!({"action":"list"}), NOW + 602)
            .await
            .unwrap(),
        json!({"devices":[],"points":{"total":0,"today":0}})
    );
    for action in ["pause", "resume", "revoke"] {
        assert_eq!(
            db.owner(stranger, json!({"action":action,"id":new["id"]}), NOW + 602)
                .await,
            Err(DENIED)
        );
    }
    assert_eq!(
        db.device(GPU, pair_request(), NOW + 602).await,
        Err(CONFLICT)
    );
    let db = db.0.lock().unwrap();
    let (key, code): (Vec<u8>, Option<Vec<u8>>) = db
        .query_row("SELECT token_hash,code_hash FROM devices", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(key, bearer(GPU).unwrap());
    assert!(code.is_none());
}

#[tokio::test]
async fn exclusive_review_is_atomic_durable_and_does_not_restore_shared_access() {
    let dir = tempfile::tempdir().unwrap();
    let server = Store::open(dir.path()).unwrap();
    let admin = Store::open(dir.path()).unwrap();
    let a = tested(&server, GPU).await;
    let b = tested(&server, OTHER).await;
    assert_eq!(admin.review(&a, OTHER, true, NOW).await, Err(DENIED));
    assert!(server.legacy().await);
    let (first, second) = tokio::join!(
        admin.review(&a, BUILD, true, NOW),
        server.review(&b, BUILD, true, NOW)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let (live, token, waiting) = if first.is_ok() {
        (&a, GPU, &b)
    } else {
        (&b, OTHER, &a)
    };
    assert!(!server.legacy().await);
    let (id, generation) = server.authorize(token, NOW).await.unwrap();
    assert_eq!(id, *live);
    assert_eq!(admin.review(waiting, BUILD, true, NOW).await, Err(CONFLICT));
    admin.review(live, BUILD, false, NOW).await.unwrap();
    assert!(!server.legacy().await);
    assert_eq!(server.authorize(token, NOW).await, Err(DENIED));
    admin.review(live, BUILD, true, NOW).await.unwrap();
    assert!(server.authorize(token, NOW).await.unwrap().1 > generation);
    server
        .device(token, json!({"action":"revoke"}), NOW)
        .await
        .unwrap();
    assert_eq!(server.authorize(token, NOW).await, Err(StatusCode::GONE));
    assert_eq!(
        admin.review(live, BUILD, true, NOW).await,
        Err(StatusCode::GONE)
    );
    drop(admin);
    drop(server);
    let reopened = Store::open(dir.path()).unwrap();
    assert!(!reopened.legacy().await);
    assert_eq!(
        reopened.review(waiting, BUILD, true, NOW).await.unwrap()["device"]["state"],
        "active"
    );
}

#[tokio::test]
async fn worker_cannot_clear_or_downgrade_the_owners_pause() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let id = tested(&db, GPU).await;
    db.review(&id, BUILD, true, NOW).await.unwrap();
    let (_, generation) = db.authorize(GPU, NOW).await.unwrap();
    db.device(GPU, json!({"action":"pause"}), NOW)
        .await
        .unwrap();
    assert_eq!(db.authorize(GPU, NOW).await, Err(DENIED));
    db.device(GPU, json!({"action":"resume"}), NOW)
        .await
        .unwrap();
    assert!(db.authorize(GPU, NOW).await.unwrap().1 > generation);
    db.device(GPU, json!({"action":"pause"}), NOW)
        .await
        .unwrap();
    let response = db
        .owner("alice", json!({"action":"pause","id":id}), NOW)
        .await
        .unwrap();
    assert_eq!(response["device"]["state"], "paused");
    assert_eq!(response["device"]["approved"], true);
    for action in ["resume", "pause", "resume"] {
        assert_eq!(
            db.device(GPU, json!({"action":action}), NOW).await,
            Err(DENIED)
        );
    }
    assert_eq!(db.authorize(GPU, NOW).await, Err(DENIED));
    assert_eq!(db.sample(&id, Some(95), true, NOW).await, Err(DENIED));
    assert!(!db.legacy().await);
    db.owner("alice", json!({"action":"resume","id":id}), NOW)
        .await
        .unwrap();
    assert!(db.authorize(GPU, NOW).await.unwrap().1 > generation);
    db.owner("alice", json!({"action":"revoke","id":id}), NOW)
        .await
        .unwrap();
    assert_eq!(
        db.device(GPU, json!({"action":"status"}), NOW).await,
        Err(StatusCode::GONE)
    );
    assert!(!db.legacy().await);
}

#[tokio::test]
async fn samples_heartbeats_and_idle_expiry_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let id = tested(&db, GPU).await;
    db.review(&id, BUILD, true, NOW).await.unwrap();
    db.sample(&id, Some(0), false, NOW).await.unwrap();
    assert_eq!(db.sample(&id, Some(101), true, NOW).await, Err(BAD));
    let status = json!({"action":"status"});
    let device = &db.device(GPU, status.clone(), NOW).await.unwrap()["device"];
    assert_eq!(device["online"], false);
    assert_eq!(device["gpuPercent"], 0);
    db.device(GPU, json!({"action":"heartbeat"}), NOW + 1)
        .await
        .unwrap();
    db.sample(&id, None, true, NOW + 20).await.unwrap();
    for (offset, online, load) in [
        (20, true, json!(0)),
        (21, true, Value::Null),
        (41, true, Value::Null),
        (42, false, Value::Null),
    ] {
        let d = &db.device(GPU, status.clone(), NOW + offset).await.unwrap()["device"];
        assert_eq!(d["online"], online);
        assert_eq!(d["lastSeen"], NOW + 1);
        assert_eq!(d["gpuPercent"], load);
        assert_eq!(d["replies"], 1);
    }
    let renewal = NOW + DEVICE_TTL;
    let d = db.device(GPU, status, renewal).await.unwrap();
    assert_eq!(d["device"]["expiresAt"], renewal + DEVICE_TTL);
    db.owner("alice", json!({"action":"list"}), renewal + 100)
        .await
        .unwrap();
    assert_eq!(
        db.authorize(GPU, renewal + DEVICE_TTL).await,
        Err(StatusCode::GONE)
    );
    assert!(!db.legacy().await);
}

#[tokio::test]
async fn strict_inputs_and_broken_control_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    for body in [
        json!({"action":"pair","name":" GPU","digest":BUILD}),
        json!({"action":"pair","name":"G\n","digest":BUILD}),
        json!({"action":"pair","name":"a".repeat(41),"digest":BUILD}),
        json!({"action":"pair","name":"a","digest":"x"}),
        json!({"action":"status","ms":1}),
        json!({"action":"test","ms":1,"allowGuide":true}),
    ] {
        assert_eq!(db.device(GPU, body, NOW).await, Err(BAD));
    }
    assert_eq!(
        db.device("invalid", pair_request(), NOW).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    tested(&db, GPU).await;
    for ms in [0, 300001] {
        assert_eq!(
            db.device(GPU, json!({"action":"test","ms":ms}), NOW).await,
            Err(BAD)
        );
    }
    db.0.lock()
        .unwrap()
        .execute("DELETE FROM control", [])
        .unwrap();
    assert!(!db.legacy().await);
    assert!(Store::open(dir.path()).is_err());
}

#[tokio::test]
async fn per_account_limits_and_expired_grants_never_auto_assign_a_new_device() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let active = tested(&db, GPU).await;
    db.review(&active, BUILD, true, NOW).await.unwrap();
    for index in 1..MAX_PAIRED {
        tested(&db, &format!("{index:064x}")).await;
    }
    let pending = db.device(OTHER, pair_request(), NOW).await.unwrap();
    assert_eq!(
        db.owner("alice", claim(&pending), NOW).await,
        Err(StatusCode::TOO_MANY_REQUESTS)
    );
    // Refused claims don't consume the code. Bind this one to the other account.
    let other = db.owner("bob", claim(&pending), NOW).await.unwrap();
    let other_id = other["device"]["id"].as_str().unwrap();
    let later = NOW + DEVICE_TTL - 10;
    db.device(OTHER, json!({"action":"test","ms":300000}), later)
        .await
        .unwrap();
    let expired = NOW + DEVICE_TTL;
    assert_eq!(db.authorize(GPU, expired).await, Err(StatusCode::GONE));
    assert_eq!(
        db.review(other_id, BUILD, true, expired).await,
        Err(CONFLICT)
    );
    db.review(&active, BUILD, false, expired).await.unwrap();
    assert!(!db.legacy().await);
    db.review(other_id, BUILD, true, expired).await.unwrap();
    assert_eq!(db.authorize(OTHER, expired).await.unwrap().0, other_id);
}

async fn points(db: &Store, owner: &str) -> Value {
    db.owner(owner, json!({"action":"list"}), NOW)
        .await
        .unwrap()["points"]
        .clone()
}

#[tokio::test]
async fn points_import_v1_once_survive_old_writers_and_device_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let a = tested(&db, GPU).await;
    let b = tested(&db, OTHER).await;
    db.owner("alice", json!({"action":"revoke","id":a}), NOW)
        .await
        .unwrap();
    let pending = db.device(BUILD, pair_request(), NOW).await.unwrap();
    db.owner("bob", claim(&pending), NOW).await.unwrap();
    {
        // Recreate the preceding binary's v1 layout in this disposable fixture.
        let conn = db.0.lock().unwrap();
        conn.execute_batch(
            "DROP TRIGGER log_replies; DROP TABLE owner_point_days;
            DROP TABLE owner_point_history; DROP TABLE owner_ranking;
            DROP TRIGGER credit_replies; DROP TABLE owner_points;",
        )
        .unwrap();
        conn.execute("UPDATE devices SET replies=5 WHERE id=?1", [&a])
            .unwrap();
        conn.execute(
            "UPDATE devices SET replies=3,expires=?2 WHERE id=?1",
            params![b, NOW],
        )
        .unwrap();
        conn.execute("UPDATE devices SET replies=9 WHERE owner='bob'", [])
            .unwrap();
    }
    drop(db);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":8,"today":0}));
    assert_eq!(points(&db, "bob").await, json!({"total":9,"today":0}));
    drop(db);
    {
        // A v1 writer knows only the device counters and doesn't call Store::open.
        let old = Connection::open(dir.path().join("compute-devices.sqlite")).unwrap();
        let version: u32 = old
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
        old.execute("UPDATE devices SET replies=replies+1 WHERE owner='bob'", [])
            .unwrap();
        old.execute("UPDATE devices SET replies=replies WHERE owner='bob'", [])
            .unwrap();
    }
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":8,"today":0}));
    assert_eq!(points(&db, "bob").await, json!({"total":10,"today":1}));
    db.device(GPU, pair_request(), NOW + DEVICE_TTL + 1)
        .await
        .unwrap();
    drop(db);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(
        db.owner("alice", json!({"action":"list"}), NOW + DEVICE_TTL + 1)
            .await
            .unwrap(),
        json!({"devices":[],"points":{"total":8,"today":0}})
    );
    assert_eq!(points(&db, "bob").await["total"], 10);
}

#[tokio::test]
async fn points_only_credit_committed_results_and_roll_over_at_utc_midnight() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let id = tested(&db, GPU).await;
    assert_eq!(db.sample(&id, None, true, NOW).await, Err(DENIED));
    db.review(&id, BUILD, true, NOW).await.unwrap();
    db.sample(&id, Some(99), false, NOW).await.unwrap();
    db.sample(&id, None, false, NOW).await.unwrap();
    let aborted: Result<()> = db
        .run(|conn| {
            conn.execute("UPDATE devices SET replies=replies+1", [])
                .map_err(storage)?;
            Err(UNAVAILABLE)
        })
        .await;
    assert_eq!(aborted, Err(UNAVAILABLE));
    assert_eq!(points(&db, "alice").await, json!({"total":0,"today":0}));
    db.sample(&id, None, true, NOW).await.unwrap();
    db.sample(&id, None, true, NOW).await.unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":2,"today":2}));
    assert_eq!(points(&db, "bob").await, json!({"total":0,"today":0}));
    let status = db
        .device(GPU, json!({"action":"status"}), NOW)
        .await
        .unwrap();
    assert!(status.get("points").is_none() && status["device"].get("points").is_none());
    db.0.lock()
        .unwrap()
        .execute("UPDATE owner_points SET day=date('now','-1 day')", [])
        .unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":2,"today":0}));
    db.sample(&id, None, true, NOW).await.unwrap();
    db.device(GPU, json!({"action":"revoke"}), NOW)
        .await
        .unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":3,"today":1}));
}

fn date(db: &Store, offset: i32) -> String {
    db.0.lock()
        .unwrap()
        .query_row("SELECT date('now',?1||' days')", [offset], |r| r.get(0))
        .unwrap()
}

async fn calendar(db: &Store, owner: &str) -> Value {
    db.owner(owner, json!({"action":"history"}), NOW)
        .await
        .unwrap()
}

#[tokio::test]
async fn calendar_imports_the_last_retained_utc_bucket_once_and_keeps_old_totals() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let id = tested(&db, GPU).await;
    db.review(&id, BUILD, true, NOW).await.unwrap();
    let today = date(&db, 0);
    let yesterday = date(&db, -1);
    // Stand in for a points-only v1 database before the calendar update.
    db.0.lock()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER log_replies; DROP TABLE owner_point_days;
         DROP TABLE owner_point_history; DROP TABLE owner_ranking;
         INSERT INTO owner_points VALUES('alice',8,date('now','-1 day'),3),
            ('bob',10,date('now'),2),('carol',6,NULL,0);",
        )
        .unwrap();
    drop(db);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(
        calendar(&db, "alice").await,
        json!({"since":yesterday,"through":today,"undated":5,"days":[{"date":yesterday,"points":3}]})
    );
    assert_eq!(
        calendar(&db, "bob").await,
        json!({"since":today,"through":today,"undated":8,"days":[{"date":today,"points":2}]})
    );
    assert_eq!(
        calendar(&db, "carol").await,
        json!({"since":today,"through":today,"undated":6,"days":[]})
    );
    assert_eq!(
        calendar(&db, "new").await,
        json!({"since":today,"through":today,"undated":0,"days":[]})
    );
    db.sample(&id, None, true, NOW).await.unwrap();
    db.sample(&id, None, true, NOW).await.unwrap();
    db.sample(&id, Some(80), false, NOW).await.unwrap();
    db.device(GPU, json!({"action":"revoke"}), NOW)
        .await
        .unwrap();
    db.device(GPU, pair_request(), NOW + DEVICE_TTL + 1)
        .await
        .unwrap();
    drop(db);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(points(&db, "alice").await, json!({"total":10,"today":2}));
    assert_eq!(
        calendar(&db, "alice").await,
        json!({"since":yesterday,"through":today,"undated":5,
        "days":[{"date":yesterday,"points":3},{"date":today,"points":2}]})
    );
}

#[tokio::test]
async fn calendar_is_private_and_pages_by_thirty_dates_not_credit_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    db.0.lock()
        .unwrap()
        .execute_batch(
            "INSERT INTO owner_point_history VALUES('alice',date('now','-30 days'),4);
         INSERT INTO owner_point_days VALUES
            ('alice',date('now','-30 days'),2),('alice',date('now','-29 days'),3),
            ('alice',date('now'),1),('bob',date('now'),88);",
        )
        .unwrap();
    let first = calendar(&db, "alice").await;
    assert_eq!(
        first["days"],
        json!([{"date":date(&db,-29),"points":3},{"date":date(&db,0),"points":1}])
    );
    let second = db
        .owner(
            "alice",
            json!({"action":"history","before":date(&db,-29)}),
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(
        second,
        json!({"since":date(&db,-30),"through":date(&db,-30),"undated":4,
        "days":[{"date":date(&db,-30),"points":2}]})
    );
    for before in [
        json!(null),
        json!(false),
        json!("2025-02-29"),
        json!("bad"),
        json!(date(&db, 1)),
        json!(date(&db, -30)),
    ] {
        assert_eq!(
            db.owner("alice", json!({"action":"history","before":before}), NOW)
                .await,
            Err(BAD)
        );
    }
    for body in [
        json!({"action":"history","owner":"bob"}),
        json!({"action":"ranking","id":"bob"}),
        json!({"action":"setRanking","listed":true,"username":"other"}),
        json!({"action":"setRanking","listed":"false"}),
    ] {
        assert_eq!(db.owner("alice", body, NOW).await, Err(BAD));
    }
    for op in ["history", "ranking", "setRanking"] {
        assert_eq!(db.device(GPU, json!({"action":op}), NOW).await, Err(BAD));
    }
}

#[tokio::test]
async fn ranking_is_private_by_default_requires_credits_and_freezes_the_verified_handle() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    let join = json!({"action":"setRanking","listed":true});
    let leave = json!({"action":"setRanking","listed":false});
    let board = json!({"action":"ranking"});
    assert_eq!(db.owner("alice", join.clone(), NOW).await, Err(DENIED));
    let id = tested(&db, GPU).await;
    db.review(&id, BUILD, true, NOW).await.unwrap();
    db.sample(&id, None, true, NOW).await.unwrap();
    assert_eq!(
        db.owner("alice", board.clone(), NOW).await.unwrap(),
        json!({"listed":false,"username":"alice","rank":null,"participants":0,"entries":[]})
    );
    for unsafe_name in [
        None,
        Some("bad@name"),
        Some("a@example.org"),
        Some("bad name"),
        Some("someone\n"),
        Some(GPU),
        Some("_name"),
        Some("<html>"),
    ] {
        assert_eq!(
            db.account("alice", unsafe_name, join.clone(), NOW).await,
            Err(DENIED)
        );
        assert_eq!(
            db.account("alice", unsafe_name, board.clone(), NOW)
                .await
                .unwrap()["username"],
            Value::Null
        );
    }
    let public = db
        .account("alice", Some("Kit.2-x_0"), join.clone(), NOW)
        .await
        .unwrap();
    assert_eq!(
        public,
        json!({"listed":true,"username":"Kit.2-x_0","rank":1,"participants":1,
        "entries":[{"username":"Kit.2-x_0","rank":1,"total":1,"me":true}]})
    );
    drop(db);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(
        db.account("alice", Some("changed"), join, NOW)
            .await
            .unwrap(),
        public
    );
    assert_eq!(
        db.owner("bob", board.clone(), NOW).await.unwrap(),
        json!({"listed":false,"username":"bob","rank":null,"participants":1,
        "entries":[{"username":"Kit.2-x_0","rank":1,"total":1,"me":false}]})
    );
    for _ in 0..2 {
        assert_eq!(
            db.account("alice", None, leave.clone(), NOW).await.unwrap(),
            json!({"listed":false,"username":null,"rank":null,"participants":0,"entries":[]})
        );
    }
    assert_eq!(
        db.owner("bob", board, NOW).await.unwrap()["participants"],
        0
    );
    assert_eq!(points(&db, "alice").await["total"], 1);
}

#[tokio::test]
async fn ranking_shares_ties_and_returns_own_place_beyond_the_first_hundred() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(dir.path()).unwrap();
    db.0.lock().unwrap().execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<101)
         INSERT INTO owner_points SELECT printf('user%03d',i),CASE WHEN i<3 THEN 42 ELSE 20 END,NULL,0 FROM n;
         INSERT INTO owner_points VALUES('alice',1,NULL,0);
         INSERT INTO owner_ranking SELECT owner,owner FROM owner_points;"
    ).unwrap();
    let view = db
        .owner("alice", json!({"action":"ranking"}), NOW)
        .await
        .unwrap();
    assert_eq!(view["participants"], 102);
    assert_eq!(view["rank"], 102);
    let entries = view["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 100);
    assert_eq!(entries[0]["rank"], 1);
    assert_eq!(entries[1]["rank"], 1);
    assert_eq!(entries[2]["rank"], 3);
    assert_eq!(entries[99]["username"], "user100");
    assert!(entries.iter().all(|e| e["me"] == false));
}
