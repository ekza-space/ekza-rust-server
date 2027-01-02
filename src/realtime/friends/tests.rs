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

#[test]
fn game_invites_accept_only_the_game_specific_route_and_fields() {
    let parse = |mut body: Value| {
        body["accountId"] = json!("test");
        serde_json::from_value::<Request>(body)
            .ok()
            .is_some_and(|r| r.validate().is_ok())
    };
    let id = "b".repeat(32);
    for game in [
        json!({"op":"play","tag":BOB,"game":"nightshift","arena":"eu-3.ABCDEFGHJK23"}),
        json!({"op":"play","tag":BOB,"game":"duel","arena":id}),
        json!({"op":"play","tag":BOB,"game":"life"}),
        json!({"op":"join_game","invitation":id}),
        json!({"op":"leave_game"}),
    ] {
        assert!(parse(game));
    }
    for body in [
        json!({"op":"play","tag":BOB,"game":"nightshift","arena":"https://evil.example/"}),
        json!({"op":"play","tag":BOB,"game":"nightshift","arena":"main.ABCDEFGHIJK0"}),
        json!({"op":"play","tag":BOB,"game":"duel","arena":id.to_uppercase()}),
        json!({"op":"play","tag":BOB,"game":"duel"}),
        json!({"op":"play","tag":BOB,"game":"life","arena":id}),
        json!({"op":"play","tag":BOB,"game":"other"}),
        json!({"op":"join_game","invitation":"wrong"}),
        json!({"op":"join_game","invitation":id,"tag":BOB}),
        json!({"op":"cancel_game","invitation":id,"game":"life"}),
        json!({"op":"leave_game","tag":BOB}),
        json!({"op":"list","invitation":id}),
        json!({"op":"request","tag":BOB,"arena":id}),
    ] {
        assert!(!parse(body));
    }
}

struct Party {
    db: Connection,
    clients: std::collections::HashMap<String, ClientRecord>,
    games: Games,
    now: std::time::Instant,
}

impl Party {
    fn new() -> Self {
        let mut db = database();
        let mut clients = std::collections::HashMap::new();
        for tag in [ALICE, BOB, "33333333", "44444444", "55555555"] {
            let mut socket = ClientRecord::new();
            socket.ekza.token = Some("test".into());
            socket.ekza.session = Some(json!({"account":{"id":player(tag).owner,"tag":tag}}));
            clients.insert(tag.to_string(), socket);
            if tag != ALICE {
                send(&mut db, ALICE, "request", tag).unwrap();
                send(&mut db, tag, "accept", ALICE).unwrap();
            }
        }
        Self {
            db,
            clients,
            games: Games::default(),
            now: std::time::Instant::now(),
        }
    }

    fn act(&mut self, tag: &str, mut body: Value) -> Result<Value> {
        let actor = player(tag);
        body["accountId"] = json!(actor.owner);
        let req: Request = serde_json::from_value(body).unwrap();
        req.validate()?;
        let online = self
            .clients
            .keys()
            .map(|t| player(t).owner.unwrap())
            .collect();
        let mut result = store::apply(&mut self.db, &actor, &req, None, &online)?;
        self.games
            .apply(tag, tag, &req, &mut result, &self.clients, self.now)?;
        Ok(result.response)
    }

    fn advance(&mut self, seconds: u64) {
        self.now += std::time::Duration::from_secs(seconds);
    }
}

#[test]
fn game_invites_expire_by_monotonic_time_and_stop_after_removal() {
    let mut party = Party::new();
    let play = json!({"op":"play","tag":BOB,"game":"life"});
    let out = party.act(ALICE, play.clone()).unwrap();
    let join = json!({"op":"join_game","invitation":out["games"][0]["id"]});
    party.advance(119);
    assert_eq!(
        party.act(BOB, json!({"op":"list"})).unwrap()["games"][0]["ttl"],
        1
    );
    party.advance(1);
    assert_eq!(party.act(BOB, join), Err("invite_expired"));
    let out = party.act(ALICE, play).unwrap();
    let join = json!({"op":"join_game","invitation":out["games"][0]["id"]});
    party.act(ALICE, json!({"op":"remove","tag":BOB})).unwrap();
    send(&mut party.db, ALICE, "request", BOB).unwrap();
    send(&mut party.db, BOB, "accept", ALICE).unwrap();
    assert_eq!(party.act(BOB, join), Err("invite_expired"));
}

#[test]
fn game_invites_enforce_capacity_and_cooldown_without_leaking_keys() {
    let mut party = Party::new();
    let lobby =
        |tag: &str| json!({"op":"play","tag":tag,"game":"nightshift","arena":"main.ABCDEFGHJK23"});
    let out = party.act(ALICE, lobby(BOB)).unwrap();
    assert!(!out.to_string().contains("main."));
    for other in ["33333333", "44444444"] {
        party.act(ALICE, lobby(other)).unwrap();
    }
    assert_eq!(party.act(ALICE, lobby("55555555")), Err("game_limit"));
    party
        .act(
            ALICE,
            json!({"op":"cancel_game","invitation":out["games"][0]["id"]}),
        )
        .unwrap();
    assert_eq!(party.act(ALICE, lobby(BOB)), Err("rate_limited"));
    party.act(ALICE, json!({"op":"leave_game"})).unwrap();
    for peer in [BOB, "33333333", "44444444"] {
        assert!(party
            .act(peer, json!({"op":"list"}))
            .unwrap()
            .get("games")
            .is_none());
    }
    party.advance(16);
    let duel = |tag: &str| json!({"op":"play","tag":tag,"game":"duel","arena":"a".repeat(32)});
    let sent = party.act(ALICE, duel(BOB)).unwrap();
    assert_eq!(party.act(ALICE, duel("33333333")), Err("game_limit"));
    let joined = party
        .act(
            BOB,
            json!({"op":"join_game","invitation":sent["games"][0]["id"]}),
        )
        .unwrap();
    assert_eq!(joined, json!({"game":"duel","arena":"a".repeat(32)}));
}
