use super::super::{ekza, ChainClient, Duration, Pubkey, RoomErrorCode, RoomStore};
use super::*;

fn packet(value: Value) -> Request {
    serde_json::from_value(value).unwrap()
}

#[test]
fn canonical_room_ids_and_strict_requests() {
    let code = "000000000000000000000000000000ab";
    let name = format!("1/home/{code}");
    assert_eq!(PresenceRoom::parse(&name), Some(PresenceRoom::Home(0xab)));
    assert_eq!(PresenceRoom::Home(0xab).to_string(), name);
    for bad in [
        "0".repeat(32),
        code.to_uppercase(),
        code[1..].into(),
        format!("+{}", &code[1..]),
        format!("{code} "),
        format!("{code}/1"),
    ] {
        assert!(PresenceRoom::parse(&format!("1/home/{bad}")).is_none());
        assert_eq!(
            packet(json!({"op":"open","invite":bad})).target(),
            Err("invalid_home")
        );
    }
    assert!(PresenceRoom::parse(&format!("2/home/{code}")).is_none());
    for bad in [
        json!({"op":"mine","owner":"mallory"}),
        json!({"op":"open","invite":code,"mine":true}),
        json!({"op":"paint","invite":code,"revision":-1,"strokes":[]}),
        json!({"op":"furnish","invite":code,"layout":[]}),
        json!({"op":"rent","invite":code}),
    ] {
        assert!(serde_json::from_value::<Request>(bad).is_err());
    }
}

#[tokio::test]
async fn one_home_per_account_persists_both_edits_and_rejects_stale_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let first = Homes::open(root).unwrap();
    let second = Homes::open(root).unwrap();
    let (a, b) = tokio::join!(
        first.run(|db| mine(db, "alice")),
        second.run(|db| mine(db, "alice"))
    );
    let created = a.unwrap();
    assert_eq!(created, b.unwrap());
    let code = created["invite"].as_str().unwrap().to_owned();
    assert_eq!(created, json!({"invite":code}));
    assert_ne!(created, first.run(|db| mine(db, "bob")).await.unwrap());
    let id = parse_invite(&code).unwrap();
    let channel = first.guest_channel(id).await.unwrap().unwrap();
    assert_ne!(channel, id);
    assert_eq!(first.guest_channel(channel).await.unwrap(), None);
    let layout = json!([{"prop":"cloud-sofa","x":0,"z":1,"turn":7}]);
    let art = json!([{"color":11,"width":2,"points":[[0,0],[960,540]]}]);
    let furnish = packet(json!({"op":"furnish","invite":code,"revision":0,"layout":layout}));
    let (updated, changed) = first
        .run(move |db| apply(db, Some("alice"), furnish))
        .await
        .unwrap();
    assert_eq!(changed, Some(id));
    assert_eq!(
        updated["room"],
        json!({"id":1,"until":0,"mine":true,"revision":1})
    );
    let stale = packet(json!({"op":"paint","invite":code,"revision":0,"strokes":art}));
    assert_eq!(
        second.run(move |db| apply(db, Some("alice"), stale)).await,
        Err("conflict")
    );
    let paint = packet(json!({"op":"paint","invite":code,"revision":1,"strokes":art}));
    let (_, changed) = second
        .run(move |db| apply(db, Some("alice"), paint))
        .await
        .unwrap();
    assert_eq!(changed, Some(id));
    drop(first);
    drop(second);

    let reopened = Homes::open(root).unwrap();
    assert_eq!(reopened.guest_channel(id).await.unwrap(), Some(channel));
    assert_eq!(created, reopened.run(|db| mine(db, "alice")).await.unwrap());
    let open = packet(json!({"op":"open","invite":code}));
    let (view, changed) = reopened.run(move |db| apply(db, None, open)).await.unwrap();
    assert_eq!(changed, None);
    assert!(view["now"].as_u64().unwrap() > 0);
    // Exact shape prevents accidental exposure of an account or credentials.
    assert_eq!(
        view,
        json!({"now":view["now"],"room":{"id":1,"until":0,"mine":false,"revision":2},
        "layout":layout,"strokes":art})
    );
}

#[tokio::test]
async fn visitors_and_bad_content_cannot_modify_a_home() {
    let dir = tempfile::tempdir().unwrap();
    let homes = Homes::open(dir.path().to_str().unwrap()).unwrap();
    homes
        .run(|db| {
            let created = mine(db, "alice")?;
            let invite = &created["invite"];
            for actor in [None, Some("bob")] {
                for op in [
                    json!({"op":"paint","invite":invite,"revision":0,"strokes":[]}),
                    json!({"op":"furnish","invite":invite,"revision":0,"layout":[]}),
                ] {
                    assert_eq!(apply(db, actor, packet(op)), Err("not_owner"));
                }
            }
            let layout = packet(json!({"op":"furnish","invite":invite,"revision":0,
            "layout":[{"prop":"unknown","x":0,"z":1,"turn":0}]}));
            assert_eq!(apply(db, Some("alice"), layout), Err("invalid_layout"));
            let art = packet(json!({"op":"paint","invite":invite,"revision":0,
            "strokes":[{"color":0,"width":2,"points":[[961,0]]}]}));
            assert_eq!(apply(db, Some("alice"), art), Err("invalid_art"));
            let (home, _) = apply(db, None, packet(json!({"op":"open","invite":invite})))?;
            assert_eq!(home["room"]["revision"], 0);
            let missing = packet(json!({"op":"open","invite":new_invite()}));
            assert_eq!(apply(db, None, missing), Err("invalid_home"));
            Ok(())
        })
        .await
        .unwrap();
}

async fn setup(dir: &tempfile::TempDir) -> ClientsState {
    let chain = ChainClient::new(
        "http://127.0.0.1".into(),
        Pubkey::default(),
        Duration::from_secs(1),
    );
    let mut state = ClientsState::new(chain, RoomStore::open(dir.path()).await.unwrap(), vec![]);
    state.homes = Some(Homes::open(dir.path().to_str().unwrap()).unwrap());
    state.insert_default("visitor".into()).await;
    state.insert_default("alice".into()).await;
    state
}

#[tokio::test]
async fn guest_visits_need_exact_membership_and_restricted_servers_deny_homes() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = setup(&dir).await;
    let created = state
        .homes
        .as_ref()
        .unwrap()
        .run(|db| mine(db, "alice"))
        .await
        .unwrap();
    let invite = &created["invite"];
    let name = format!("1/home/{}", invite.as_str().unwrap());
    let room = state.parse_presence_room(&name).await.unwrap();
    assert_eq!(
        state
            .parse_presence_room(&format!("1/home/{}", new_invite()))
            .await,
        Err(RoomErrorCode::InvalidRoom)
    );
    let open = || Some(packet(json!({"op":"open","invite":invite})));
    assert_eq!(
        execute(&state, "visitor", Some(Request::Mine {})).await,
        Err("login_required")
    );
    assert_eq!(execute(&state, "visitor", open()).await, Err("wrong_room"));
    state
        .set_room(
            "visitor",
            room,
            parse_invite(invite.as_str().unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        execute(&state, "visitor", open()).await.unwrap().0["room"]["mine"],
        false
    );
    let paint = packet(json!({"op":"paint","invite":invite,"revision":0,"strokes":[]}));
    assert_eq!(
        execute(&state, "visitor", Some(paint)).await,
        Err("not_owner")
    );
    state
        .set_room("visitor", PresenceRoom::Planet(1), None, None, None)
        .await
        .unwrap();
    assert_eq!(execute(&state, "visitor", open()).await, Err("wrong_room"));
    state.guest_rooms = Some(Arc::new(Default::default()));
    assert_eq!(
        state.parse_presence_room(&name).await,
        Err(RoomErrorCode::InvalidRoom)
    );
    for _ in 0..8 {
        assert_eq!(execute(&state, "alice", None).await, Err("invalid_request"));
    }
    assert_eq!(execute(&state, "alice", None).await, Err("rate_limited"));
}

#[tokio::test]
async fn registry_revalidates_both_discovery_and_edits() {
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::post,
        Json, Router,
    };
    const ALICE: &str = "11111111-2222-4333-8444-555555555555";
    let dir = tempfile::tempdir().unwrap();
    let mut state = setup(&dir).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    state.registry = ekza::Registry::new(format!("http://{}", listener.local_addr().unwrap()));
    let app = Router::new().route(
        "/v1/account/session",
        post(|headers: HeaderMap| async move {
            if headers["authorization"] != format!("Bearer {}", "a".repeat(32)) {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Ok(Json(
                json!({"projectId":"ekza-space","account":{"id":ALICE,"username":"alice"},
            "expiresAt":"2099-01-01T00:00:00Z"}),
            ))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    {
        let mut clients = state.inner.write().await;
        let client = clients.get_mut("alice").unwrap();
        client.ekza.session = Some(json!({"account":{"id":ALICE}}));
        client.ekza.token = Some("a".repeat(32));
    }
    let (created, _) = execute(&state, "alice", Some(Request::Mine {}))
        .await
        .unwrap();
    let invite = &created["invite"];
    let room = state
        .parse_presence_room(&format!("1/home/{}", invite.as_str().unwrap()))
        .await
        .unwrap();
    state
        .set_room(
            "alice",
            room,
            parse_invite(invite.as_str().unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    let save = |base: u64| {
        Some(packet(
            json!({"op":"furnish","invite":invite,"revision":base,"layout":[]}),
        ))
    };
    let (home, _) = execute(&state, "alice", save(0)).await.unwrap();
    assert_eq!(home["room"]["mine"], true);
    state
        .inner
        .write()
        .await
        .get_mut("alice")
        .unwrap()
        .ekza
        .token = Some("b".repeat(32));
    assert_eq!(
        execute(&state, "alice", Some(Request::Mine {})).await,
        Err("login_required")
    );
    assert_eq!(
        execute(&state, "alice", save(1)).await,
        Err("login_required")
    );
    server.abort();
}

#[tokio::test]
async fn visits_share_the_roster_but_never_the_bearer_address() {
    let dir = tempfile::tempdir().unwrap();
    let state = setup(&dir).await;
    let (invite,channel) = state.homes.as_ref().unwrap().run(|db| {
        assert_eq!(channel_for(db,"alice").unwrap(),None);
        let invite = mine(db,"alice")?["invite"].as_str().unwrap().to_owned();
        let channel = channel_for(db,"alice").unwrap().unwrap();
        db.execute_batch(
            "INSERT INTO friend_profiles(tag,account,handle,display_name) VALUES
              ('10000001','alice','alice','Alice'),('10000002','bob','bob','Bob');
             INSERT INTO friend_links(lo,hi,sender,accepted) VALUES('10000001','10000002','10000001',1);"
        ).unwrap();
        Ok((invite,channel))
    }).await.unwrap();
    let guest_route = format!("1/home/{invite}");
    let friend_route = format!("1/visit/{channel}");
    let room = state.parse_presence_room(&guest_route).await.unwrap();
    let channel_id = parse_invite(&channel).unwrap();
    assert_eq!(room, PresenceRoom::Home(channel_id));
    assert_eq!(
        state
            .parse_presence_room(&format!("1/home/{channel}"))
            .await,
        Err(RoomErrorCode::InvalidRoom)
    );
    assert!(verify_visitor(&state, "visitor", &channel).await.is_err());
    let actor = ("bob".to_owned(), "token".to_owned());
    {
        let mut clients = state.inner.write().await;
        let client = clients.get_mut("visitor").unwrap();
        client.ekza.session = Some(json!({"account":{"id":actor.0}}));
        client.ekza.token = Some(actor.1.clone());
    }
    admit_visitor(&state, "visitor", channel_id, actor.clone())
        .await
        .unwrap();
    state
        .set_room("alice", room, parse_invite(&invite), None, None)
        .await
        .unwrap();
    state
        .set_room("visitor", room, None, None, None)
        .await
        .unwrap();
    assert_eq!(state.snapshot_room(room).await.len(), 2);
    {
        let clients = state.inner.read().await;
        assert_eq!(clients["alice"].wire_address(room), guest_route);
        assert_eq!(clients["visitor"].wire_address(room), friend_route);
    }
    let paint = || {
        Some(packet(
            json!({"op":"paint","invite":channel,"revision":0,"strokes":[]}),
        ))
    };
    assert_eq!(execute(&state, "visitor", paint()).await, Err("not_owner"));
    let guest_read = Some(packet(json!({"op":"open","invite":invite})));
    assert_eq!(
        execute(&state, "visitor", guest_read).await,
        Err("wrong_room")
    );
    state
        .homes
        .as_ref()
        .unwrap()
        .run(move |db| {
            assert!(authorized_home(db, "bob", channel_id)?.is_some());
            assert_eq!(authorized_home(db, "carol", channel_id)?, None);
            db.execute(
                "UPDATE friend_profiles SET allow_visits=0 WHERE account='alice'",
                [],
            )
            .unwrap();
            assert_eq!(authorized_home(db, "bob", channel_id)?, None);
            Ok(())
        })
        .await
        .unwrap();
    let (_, io) = SocketIo::new_layer();
    io.ns("/", |_socket: SocketRef| async {});
    refresh_visits(&state, &io).await;
    assert_eq!(state.room_of("visitor").await, None);
    assert_eq!(state.room_of("alice").await, Some(room));
    assert_eq!(
        admit_visitor(&state, "visitor", channel_id, actor).await,
        Err(RoomErrorCode::InvalidRoom)
    );
}
