use super::*;
use rusqlite::Connection;

const ALICE: &str = "11111111";
const BOB: &str = "22222222";

fn database() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE homes(owner TEXT PRIMARY KEY, invite TEXT); CREATE TABLE home_channels(owner TEXT PRIMARY KEY,channel TEXT);")
        .unwrap();
    schema(&c).unwrap();
    c
}

fn player(tag: &str) -> Player {
    Player {
        tag: tag.into(),
        owner: Some(format!("private-{tag}")),
        name: format!("Player {tag}"),
        handle: format!("a{tag}"),
    }
}

fn run(db: &mut Connection, me: &str, action: Value) -> Result<Value> {
    let mut body = action;
    let actor = player(me);
    body["accountId"] = json!(actor.owner);
    let req: Request = serde_json::from_value(body).unwrap();
    req.validate()?;
    let target = req.tag.as_ref().map(|t| Player {
        owner: None,
        ..player(t)
    });
    let online = HashSet::from([format!("private-{BOB}")]);
    Ok(store::apply(db, &actor, &req, target.as_ref(), &online)?.response)
}

fn send(db: &mut Connection, sender: &str, action: &str, other: &str) -> Result<Value> {
    run(db, sender, json!({"op":action,"tag":other}))
}

#[test]
fn rejects_partial_settings_mutable_handles_and_extra_sender() {
    for mut body in [
        json!({"op":"list","tag":BOB}),
        json!({"op":"settings","online":false}),
        json!({"op":"request","tag":"@bob"}),
        json!({"op":"accept","tag":"1234567"}),
        json!({"op":"visit","tag":"１２３４５６７８"}),
        json!({"op":"remove","tag":BOB,"visits":true}),
    ] {
        body["accountId"] = json!("test");
        assert_eq!(
            serde_json::from_value::<Request>(body).unwrap().validate(),
            Err("invalid_request")
        );
    }
    assert!(serde_json::from_value::<Request>(
        json!({"op":"request","accountId":"test","tag":BOB,"sender":ALICE})
    )
    .is_err());
}

#[test]
fn pending_requests_are_directional_private_and_never_implicitly_accepted() {
    let mut c = database();
    let alice = send(&mut c, ALICE, "request", BOB).unwrap();
    assert_eq!(alice["outgoing"][0]["tag"], BOB);
    assert!(alice["outgoing"][0].get("online").is_none());
    assert_eq!(send(&mut c, BOB, "request", ALICE), Err("conflict"));
    for (actor, op, peer) in [
        (ALICE, "accept", BOB),
        (ALICE, "decline", BOB),
        (BOB, "cancel", ALICE),
        (BOB, "remove", ALICE),
    ] {
        assert_eq!(send(&mut c, actor, op, peer), Err("conflict"));
    }
    let bob = run(&mut c, BOB, json!({"op":"list"})).unwrap();
    assert_eq!(bob["friends"], json!([]));
    assert_eq!(bob["incoming"][0]["tag"], ALICE);
    assert!(bob["incoming"][0].get("canVisit").is_none());
    send(&mut c, BOB, "decline", ALICE).unwrap();
    send(&mut c, BOB, "request", ALICE).unwrap();
    send(&mut c, BOB, "cancel", ALICE).unwrap();
    assert_eq!(send(&mut c, ALICE, "accept", BOB), Err("conflict"));
}

#[test]
fn a_friend_can_hide_presence_and_close_visits_independently() {
    let mut c = database();
    let visitor = format!("private-{ALICE}");
    let owner = format!("private-{BOB}");
    send(&mut c, ALICE, "request", BOB).unwrap();
    assert!(!may_visit(&c, &visitor, &owner).unwrap());
    assert_eq!(send(&mut c, ALICE, "visit", BOB), Err("visit_unavailable"));
    send(&mut c, BOB, "accept", ALICE).unwrap();
    let before = run(&mut c, ALICE, json!({"op":"list"})).unwrap();
    assert_eq!(before["friends"][0]["online"], true);
    assert_eq!(before["friends"][0]["canVisit"], true);
    assert!(!before.to_string().contains("private-"));
    let first = send(&mut c, ALICE, "visit", BOB).unwrap();
    assert!(first["visit"].is_string());
    assert_eq!(send(&mut c, ALICE, "visit", BOB).unwrap(), first);
    run(
        &mut c,
        BOB,
        json!({"op":"settings","online":false,"visits":true}),
    )
    .unwrap();
    let after = run(&mut c, ALICE, json!({"op":"list"})).unwrap();
    assert_eq!(after["friends"][0]["online"], false);
    assert_eq!(after["friends"][0]["canVisit"], true);
    assert!(may_visit(&c, &visitor, &owner).unwrap());
    run(
        &mut c,
        BOB,
        json!({"op":"settings","online":true,"visits":false}),
    )
    .unwrap();
    assert!(!may_visit(&c, &visitor, &owner).unwrap());
    assert!(may_visit(&c, &owner, &visitor).unwrap());
    assert_eq!(send(&mut c, ALICE, "visit", BOB), Err("visit_unavailable"));
    send(&mut c, ALICE, "remove", BOB).unwrap();
    assert!(!may_visit(&c, &owner, &visitor).unwrap());
    assert_eq!(
        run(&mut c, BOB, json!({"op":"list"})).unwrap()["friends"],
        json!([])
    );
}

#[test]
fn offline_identity_is_bound_once_then_tracks_renames() {
    let mut c = database();
    send(&mut c, ALICE, "request", BOB).unwrap();
    send(&mut c, BOB, "accept", ALICE).unwrap();
    let mut bob = player(BOB);
    bob.handle = "renamed".to_owned();
    let body = |actor: &Player| {
        serde_json::from_value::<Request>(json!({"accountId":actor.owner,"op":"list"})).unwrap()
    };
    store::apply(&mut c, &bob, &body(&bob), None, &HashSet::new()).unwrap();
    bob.owner = Some("different".to_owned());
    assert_eq!(
        store::apply(&mut c, &bob, &body(&bob), None, &HashSet::new()).err(),
        Some("conflict")
    );
    schema(&c).unwrap();
    let view = run(&mut c, ALICE, json!({"op":"list"})).unwrap();
    assert_eq!(view["friends"][0]["handle"], "renamed");
}

#[test]
fn pending_limit_rolls_back_untrusted_profile() {
    let mut c = database();
    for index in 0..40 {
        send(&mut c, ALICE, "request", &(30_000_000 + index).to_string()).unwrap();
    }
    assert_eq!(send(&mut c, ALICE, "request", BOB), Err("limit"));
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM friend_profiles", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        41
    );
}
