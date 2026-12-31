use super::*;
use rand::{rngs::StdRng, SeedableRng};

fn pool() -> Scheduler {
    let mut s = Scheduler::default();
    for n in ["a", "b"] {
        s.connect(n, n, 1, 1, 6000).unwrap();
        s.heartbeat(n, n, 1, 1, Status::Ready).unwrap();
        s.poll(n, n, 1).unwrap();
    }
    s
}
fn schedule(s: &mut Scheduler) {
    s.dispatch(&mut StdRng::seed_from_u64(975));
    for (node, session) in &s.sessions {
        if let Some(id) = &session.slot.active {
            let a = &s.attempts[id];
            assert_eq!(a.installation, *node);
            assert!(a.ended.is_none());
            assert_eq!(s.jobs[&a.job].attempt.as_ref(), Some(id));
        }
    }
}
fn start(s: &mut Scheduler, job: &str) -> Attempt {
    schedule(s);
    let a = s.attempts[s.jobs[job].attempt.as_ref().unwrap()].clone();
    assert_eq!(
        s.accept(&a.installation, &a.session, 1, &a.id, a.fence)
            .unwrap(),
        job
    );
    a
}
fn end(s: &mut Scheduler, a: &Attempt, ok: bool) -> Result<Id> {
    s.finish(&a.installation, &a.session, 1, &a.id, a.fence, ok)
}

#[test]
fn deterministic_distinct_offers_and_bounded_burst() {
    let simulate = || {
        let mut s = pool();
        for i in 0..50 {
            let r = s.enqueue(&format!("guest{i}"), 15000);
            if i >= 6 {
                assert_eq!(r, Err(Error::Limited))
            } else {
                r.unwrap()
            }
        }
        let a = start(&mut s, "guest0");
        let b = start(&mut s, "guest1");
        assert_ne!(a.installation, b.installation);
        s.advance(1200).unwrap();
        assert_eq!(
            s.jobs
                .values()
                .filter(|j| j.phase == Phase::Expired)
                .count(),
            4
        );
        assert_eq!(s.attempts.len(), 2);
        s
    };
    assert_eq!(simulate(), simulate());
}
#[test]
fn second_offer_on_different_device_keeps_deadline_and_fences_old_result() {
    let mut s = pool();
    s.enqueue("turn", 15000).unwrap();
    let a = start(&mut s, "turn");
    s.advance(2000).unwrap();
    end(&mut s, &a, false).unwrap();
    let b = start(&mut s, "turn");
    assert_ne!(a.session, b.session);
    assert_eq!(b.fence, 2);
    assert_eq!(s.jobs["turn"].deadline, 15000);
    assert!(end(&mut s, &a, true).is_err());
    assert_eq!(
        s.sessions[&b.installation].slot.active.as_ref(),
        Some(&b.id)
    );
    end(&mut s, &b, true).unwrap();
    let before = s.clone();
    assert!(end(&mut s, &b, true).is_err());
    assert_eq!(s, before);
    assert_eq!(s.jobs["turn"].phase, Phase::Candidate);
}
#[test]
fn no_capacity_or_insufficient_time() {
    let mut s = pool();
    for status in [
        Status::Warming,
        Status::Paused,
        Status::Busy,
        Status::Draining,
    ] {
        let seq = s.sessions["a"].seq + 1;
        for n in ["a", "b"] {
            s.heartbeat(n, n, 1, seq, status).unwrap()
        }
        let id = format!("{status:?}");
        s.enqueue(&id, 15000).unwrap();
        assert_eq!(s.jobs[&id].reason, Some("no_capacity"));
    }
    let mut s = pool();
    s.enqueue("late", 15000).unwrap();
    let a = start(&mut s, "late");
    s.advance(13000).unwrap();
    end(&mut s, &a, false).unwrap();
    assert_eq!(s.jobs["late"].phase, Phase::Failed);
}
#[test]
fn cancellation_and_revocation_win_before_and_after_accept() {
    for revoke in [true, false] {
        for accepted in [true, false] {
            let mut s = pool();
            s.enqueue("j", 15000).unwrap();
            schedule(&mut s);
            let a = s.attempts.values().next().unwrap().clone();
            let n = &a.installation;
            if accepted {
                start(&mut s, "j");
            }
            if revoke {
                s.disconnect(n, true)
            } else {
                s.cancel("j").unwrap()
            }
            assert!(s.accept(n, n, 1, &a.id, 1).is_err());
            assert!(end(&mut s, &a, true).is_err());
            assert_eq!(s.jobs["j"].phase, Phase::Cancelled);
        }
    }
}
#[test]
fn ignores_replays_and_never_renews_a_lease_from_old_heartbeat() {
    let mut s = pool();
    assert!(s.connect("a", "another", 2, 1, 5000).is_err());
    assert!(s.poll("a", "a", 1).is_err());
    s.advance(14999).unwrap();
    assert!(s.heartbeat("a", "a", 1, 1, Status::Ready).is_err());
    s.advance(15000).unwrap();
    assert!(s.sessions.is_empty());
    s.connect("a", "new", 2, 1, 5000).unwrap();
    assert!(s.heartbeat("a", "a", 1, 2, Status::Ready).is_err());
    assert!(s.heartbeat("a", "new", 1, 2, Status::Ready).is_err());
    assert!(s.advance(0).is_err());
}
#[test]
fn unaccepted_offers_and_wrong_fences_cannot_read_or_release() {
    let mut s = pool();
    s.enqueue("j", 15000).unwrap();
    schedule(&mut s);
    let a = s.attempts.values().next().unwrap().clone();
    let n = &a.installation;
    assert!(s.accept(n, n, 1, &a.id, 2).is_err());
    s.advance(800).unwrap();
    assert!(s.accept(n, n, 1, &a.id, 1).is_err());
    let b = start(&mut s, "j");
    let other = &b.installation;
    s.accept(other, other, 1, &b.id, 2).unwrap();
    s.heartbeat(other, other, 1, 2, Status::Ready).unwrap();
    assert!(s.poll(other, other, 1).is_err());
    end(&mut s, &b, false).unwrap();
    assert_eq!(s.jobs["j"].phase, Phase::Failed);
}
#[test]
fn prioritizes_near_fastest_then_least_recently_used() {
    let mut s = pool();
    s.sessions.get_mut("a").unwrap().slot.forecast = 5000;
    s.enqueue("1", 15000).unwrap();
    let a = start(&mut s, "1");
    assert_eq!(a.installation, "a");
    end(&mut s, &a, true).unwrap();
    s.sessions.get_mut("b").unwrap().slot.forecast = 5500;
    s.poll("a", "a", 1).unwrap();
    s.enqueue("2", 15000).unwrap();
    assert_eq!(start(&mut s, "2").installation, "b");
}
