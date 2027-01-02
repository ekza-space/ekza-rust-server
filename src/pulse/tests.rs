use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;

fn event(seq: u32, world: &str, elapsed: u64) -> Visit {
    Visit {
        id: "b".repeat(32),
        seq,
        world: world.into(),
        lang: "zh".into(),
        device: "mobile".into(),
        active: true,
        elapsed,
        journey: None,
        day: None,
        launch: None,
        boot: None,
        failed: None,
    }
}

#[test]
fn separates_entries_from_session_and_conserves_time() {
    let mut c = counts::Counts::default();
    c.visit(event(1, "hall", 0), 3590);
    c.visit(event(2, "chess", 20_000), 3610);
    c.visit(event(2, "chess", 20_000), 3611);
    c.visit(event(1, "club", 0), 3612);
    c.visit(event(3, "piano", 51_000), 3641);
    c.visit(event(4, "piano", 65_000), 3655);
    assert_eq!(c.hours[&0].sessions, 1);
    assert_eq!(c.hours[&0].engaged, 1);
    assert_eq!(c.hours[&0].lengths, [0, 1, 0, 0]);
    assert_eq!(c.hours[&0].session_ms, 65_000);
    assert_eq!(c.hours[&0].worlds["hall"].ms, 10_000);
    let hour = &c.hours[&1];
    assert_eq!(hour.sessions, 0);
    assert_eq!(hour.worlds["hall"].ms, 10_000);
    assert_eq!(hour.worlds["chess"].ms, 31_000);
    assert_eq!(hour.worlds["piano"].ms, 14_000);
    assert_eq!(hour.worlds["piano"].entries, 1);
    assert_eq!(hour.routes["hall:chess"], 1);
    assert!(!hour.worlds.contains_key("club"));
}

#[test]
fn concurrent_visits_pause_timeout_and_restart() {
    let mut c = counts::Counts::default();
    c.visit(event(1, "hall", 0), 1);
    let mut other = event(1, "club", 0);
    other.id = "f".repeat(32);
    c.visit(other, 2);
    assert_eq!(c.hours[&0].peak, 2);
    c.visit(
        Visit {
            active: false,
            ..event(2, "hall", 2000)
        },
        3,
    );
    assert_eq!(c.online["hall"], 0);
    c.tick(53);
    assert_eq!(c.online["club"], 0);
    c.visit(event(3, "hall", 2000), 66);
    assert_eq!(c.hours[&0].sessions, 2);
    c.visit(event(4, "hall", 3000), 1900);
    assert_eq!(c.hours[&0].sessions, 3);
    assert_eq!(c.hours[&0].session_ms, 2000);
    c.visit(event(5, "hall", 9999999), 1901);
    assert!(c.hours[&0].session_ms <= 4000);
}

#[tokio::test]
async fn requires_key_rejects_personal_fields_and_saves_only_totals() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "a".repeat(64);
    let (api, worker) = start(dir.path().to_owned(), secret.clone()).unwrap();
    let report = |key: String| {
        Request::get("/api/v1/pulse/report?hours=24")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap()
    };
    let visit = |extra: &str| {
        Request::post("/api/v1/pulse/visit")
        .header("origin","https://space.ekza.io").header("content-type","application/json")
        .body(Body::from(format!(r#"{{"id":"{}","seq":1,"active":true,"world":"academy","lang":"en","elapsed":0,"device":"desktop"{}}}"#,"b".repeat(32),extra))).unwrap()
    };
    assert_eq!(
        api.clone()
            .oneshot(report("wrong".into()))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(!event(1, "#trail=user-data", 0).valid());
    assert!(event(1, "home", 0).valid());
    assert!(!event(1, "#home=user-data", 0).valid());
    assert_eq!(
        api.clone()
            .oneshot(visit(r#","name":"never"#))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        api.clone().oneshot(visit("")).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let response = api.oneshot(report(secret)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    worker.shutdown();
    let file = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains(&"b".repeat(32)));
    assert!(text.contains("academy"));
    let later = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let restored = store::load(dir.path(), later).unwrap();
    assert_eq!(restored.hours.values().next().unwrap().sessions, 1);
    assert!(restored.online.is_empty());
    assert!(store::load(dir.path(), later + 31 * 86400)
        .unwrap()
        .hours
        .is_empty());
    assert!(!file.exists());
}
#[test]
fn joins_late_departure_once_and_credits_the_opening_hour() {
    use journey::{Day, Landing, Stage};
    let mut c = counts::Counts::default();
    let landing = |stage| Landing {
        id: "d".repeat(32),
        stage,
    };
    c.landing(landing(Stage::Open), 3599);
    c.landing(landing(Stage::Classic), 3600);
    let sample = |seq, elapsed| Visit {
        launch: Some(true),
        journey: Some("d".repeat(32)),
        boot: Some(10_001),
        day: Some(Day::First),
        ..event(seq, "hall", elapsed)
    };
    c.visit(sample(1, 0), 3601);
    assert_eq!(c.hours[&0].product.as_ref().unwrap().ready, 0);
    c.landing(landing(Stage::Depart), 3602);
    c.landing(landing(Stage::Depart), 3603);
    c.visit(sample(2, 30000), 3631);
    c.visit(sample(3, 60000), 3661);
    let p = c.hours[&0].product.as_ref().unwrap();
    assert_eq!(
        (p.open, p.tour, p.classic, p.depart, p.arrive, p.ready, p.minute),
        (1, 0, 1, 1, 1, 1, 1)
    );
    let p = c.hours[&1].product.as_ref().unwrap();
    assert_eq!(
        (p.first, p.starts, p.playable, p.boot_ms, p.slow),
        (1, 1, 1, 10001, 1)
    );
    c.landing(landing(Stage::Tour), 5400);
    c.visit(
        Visit {
            day: Some(Day::D1),
            ..event(1, "hall", 0)
        },
        86410,
    );
    assert_eq!(c.hours[&24].product.as_ref().unwrap().d1, 1);
    assert_eq!(c.hours[&0].product.as_ref().unwrap().tour, 0);
    assert!(!c
        .report(5400, 24, 1, true)
        .to_string()
        .contains(&"d".repeat(32)));
}

#[test]
fn complete_utc_cohorts_distinguish_zero_missing_and_pending() {
    let mut c = counts::Counts::default();
    for h in 0..(24 * 9) {
        if h != 50 {
            c.product(h);
        }
    }
    c.product(0).first = 5;
    c.product(24).first = 3;
    c.product(24).day(journey::Day::D1);
    c.product(72).first = 1;
    c.product(24 * 8).day(journey::Day::D7);
    let rows = journey::cohorts(&c.hours, 86400 * 9);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["d1"], 1);
    assert_eq!(rows[0]["d7"], 0);
    assert!(rows[1]["d1"].is_null());
    assert_eq!(rows[1]["d7"], 1);
    assert!(rows[2]["d7"].is_null());
    let old: counts::Hour = serde_json::from_str(r#"{"sessions":2,"engaged":1,"session_ms":10,"peak":1,"worlds":{},"devices":{},"languages":{},"routes":{},"lengths":[2,0,0,0]}"#).unwrap();
    assert!(old.product.is_none());
}

#[tokio::test]
async fn landing_is_origin_scoped_and_persists_only_counters() {
    let dir = tempfile::tempdir().unwrap();
    let (api, worker) = start(dir.path().to_owned(), "c".repeat(64)).unwrap();
    for (origin, extra, status) in [
        ("https://space.ekza.io", "", 403),
        ("https://ekza.io", r#","url":"forbidden""#, 422),
        ("https://www.ekza.io", "", 204),
        ("https://ekza.io", "", 204),
    ] {
        let request = Request::post("/api/v1/pulse/landing")
            .header("origin", origin)
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"id":"{}","stage":"open"{extra}}}"#,
                "d".repeat(32)
            )))
            .unwrap();
        assert_eq!(api.clone().oneshot(request).await.unwrap().status(), status);
    }
    worker.shutdown();
    let file = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(file).unwrap();
    assert!(text.contains(r#""open":1"#));
    assert!(!text.contains(&"d".repeat(32)));
}
