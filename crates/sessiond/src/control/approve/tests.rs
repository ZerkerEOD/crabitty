use std::time::{Duration, Instant};

use crabitty_session_proto::control::ApprovalChoice;

use super::*;

const S: u64 = 7;

fn asks() -> (Asks<u32>, Instant) {
    (Asks::default(), Instant::now())
}

#[test]
fn an_answer_counts_only_from_the_connection_it_was_shown_to() {
    let (mut a, now) = asks();
    let id = a.push(S, 1, now + APPROVAL_WAIT, true).unwrap();
    // Not shown yet: nobody can answer.
    assert_eq!(a.answer(10, id, ApprovalChoice::Once), None);
    assert!(a.show(id, 10, 100));
    // Another connection, another id: ignored, and the request stays.
    assert_eq!(a.answer(11, id, ApprovalChoice::Once), None);
    assert_eq!(a.answer(10, id + 1, ApprovalChoice::Once), None);
    let d = a.answer(10, id, ApprovalChoice::Once).unwrap();
    assert_eq!(
        d,
        Decided {
            id,
            key: 1,
            verdict: Verdict::Once,
            client: 100
        }
    );
    // A second answer finds nothing.
    assert_eq!(a.answer(10, id, ApprovalChoice::Once), None);
    assert!(a.is_empty());
}

#[test]
fn session_without_the_offer_is_a_denial() {
    assert_eq!(verdict(ApprovalChoice::Session, true), Verdict::Session);
    assert_eq!(verdict(ApprovalChoice::Session, false), Verdict::Deny);
    assert_eq!(verdict(ApprovalChoice::Deny, true), Verdict::Deny);
    assert_eq!(verdict(ApprovalChoice::Once, false), Verdict::Once);
    let (mut a, now) = asks();
    let id = a.push(S, 1, now + APPROVAL_WAIT, false).unwrap();
    assert!(a.show(id, 1, 1));
    let d = a.answer(1, id, ApprovalChoice::Session).unwrap();
    assert_eq!(d.verdict, Verdict::Deny);
}

#[test]
fn one_is_shown_and_four_wait_per_session() {
    let (mut a, now) = asks();
    let until = now + APPROVAL_WAIT;
    let ids: Vec<u64> = (0..5).map(|k| a.push(S, k, until, true).unwrap()).collect();
    assert_eq!(a.push(S, 9, until, true), Err(Full::Session));
    // Another session has its own line.
    assert!(a.push(S + 1, 9, until, true).is_ok());
    // Only the first can be shown, and only once.
    assert!(!a.show(ids[1], 1, 1));
    assert!(a.show(ids[0], 1, 1));
    assert_eq!(a.next_to_show(S), None);
    assert!(!a.show(ids[1], 1, 1));
    assert!(a.shows_to(1));
    assert!(a.well_formed());
    let _ = a.answer(1, ids[0], ApprovalChoice::Deny).unwrap();
    assert_eq!(a.next_to_show(S), Some((ids[1], 1)));
    assert!(a.push(S, 10, until, true).is_ok());
    assert!(a.well_formed());
}

#[test]
fn time_out_cancel_and_a_lost_approver_take_requests_out() {
    let (mut a, now) = asks();
    let x = a.push(S, 1, now + Duration::from_secs(1), true).unwrap();
    let y = a.push(S, 2, now + Duration::from_secs(5), true).unwrap();
    let z = a
        .push(S + 1, 3, now + Duration::from_secs(5), true)
        .unwrap();
    assert!(a.show(x, 4, 40));
    assert!(a.show(z, 5, 50));
    assert_eq!(a.deadline(), Some(now + Duration::from_secs(1)));
    let late = a.due(now + Duration::from_secs(2));
    assert_eq!(late.len(), 1);
    assert_eq!(late[0].id, x);
    assert_eq!(
        late[0].place,
        Place::Shown {
            conn: 4,
            client: 40
        }
    );
    assert_eq!(a.answer(4, x, ApprovalChoice::Once), None);
    let gone = a.remove_key(2).unwrap();
    assert_eq!((gone.id, gone.place), (y, Place::Waiting));
    let lost = a.approvers_lost(|conn, _| conn != 5);
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].id, z);
    assert!(a.is_empty());
    assert!(a.well_formed());
}

#[test]
fn three_denials_pause_and_each_later_one_doubles_the_pause() {
    let now = Instant::now();
    let mut t = Tired::default();
    for _ in 0..2 {
        t.denied(now);
        assert_eq!(t.check(now), Ok(()));
    }
    t.denied(now);
    assert_eq!(t.check(now), Err(PAUSE_FIRST));
    let after = now + PAUSE_FIRST;
    assert_eq!(t.check(after), Ok(()));
    t.denied(after);
    assert_eq!(t.check(after), Err(PAUSE_FIRST * 2));
    let mut at = after;
    for _ in 0..10 {
        t.denied(at);
        let left = t.check(at).unwrap_err();
        assert!(left <= PAUSE_MAX);
        at += left;
    }
    assert_eq!(
        t.check(at - Duration::from_secs(1)),
        Err(Duration::from_secs(1))
    );
    // An allowed write starts again from the beginning.
    t.allowed();
    assert_eq!(t.check(now), Ok(()));
    assert_eq!(t.denials(), 0);
    t.denied(now);
    t.denied(now);
    t.denied(now);
    assert_eq!(t.check(now), Err(PAUSE_FIRST));
}
