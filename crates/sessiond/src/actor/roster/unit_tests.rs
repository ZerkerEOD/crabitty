//! The roster's rules on a clock the test steps: when a roster goes out,
//! what the typing mark is made of, and which name each receiver sees.

use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{ClientId, PaneId, SessionId};
use crabitty_session_proto::msg::{ClientKind, Role};
use crabitty_session_proto::sharing::{RosterEntry, RosterWho};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Scope};

use super::{Out, SEND_EVERY, Sample, TICK, who_and_label};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A roster that differs from the others by `n`.
fn roster(n: u64) -> Vec<RosterEntry> {
    vec![RosterEntry {
        client: ClientId(n),
        me: true,
        who: RosterWho::Owner,
        label: "alex".into(),
        kind: ClientKind::Gui,
        role: Role::ReadWrite,
        focused: None,
        typing: false,
    }]
}

#[test]
fn the_first_change_goes_at_once_and_five_in_a_second_give_two_messages() {
    let t0 = Instant::now();
    let mut o = Out::new(SessionId(1));
    // Right after `Attached`.
    assert_eq!(o.offer(roster(1), t0), Some(roster(1)));
    // Four more changes within the second: none goes out, one is owed at
    // its end.
    for (i, at) in [100, 300, 500, 900].into_iter().enumerate() {
        assert_eq!(o.offer(roster(2 + i as u64), t0 + ms(at)), None);
        assert_eq!(o.due(), Some(t0 + SEND_EVERY));
    }
    // At the end of the second the newest is made again and goes out.
    assert_eq!(o.offer(roster(5), t0 + SEND_EVERY), Some(roster(5)));
    assert_eq!(o.due(), None);
}

#[test]
fn nothing_goes_out_while_nothing_changes() {
    let t0 = Instant::now();
    let mut o = Out::new(SessionId(1));
    assert!(o.offer(roster(1), t0).is_some());
    for s in 1..20 {
        assert_eq!(o.offer(roster(1), t0 + ms(500 * s)), None);
        assert_eq!(o.due(), None);
    }
    // A change and its undoing within the second: nothing is owed, since
    // the client already has what it would get.
    let t1 = t0 + Duration::from_secs(20);
    assert!(o.offer(roster(2), t1).is_some());
    assert_eq!(o.offer(roster(3), t1 + ms(100)), None);
    assert!(o.due().is_some());
    assert_eq!(o.offer(roster(2), t1 + ms(200)), None);
    assert_eq!(o.due(), None);
}

#[test]
fn a_client_never_gets_more_than_one_a_second() {
    let t0 = Instant::now();
    let mut o = Out::new(SessionId(1));
    let mut sent = Vec::new();
    // A change every 50 ms for ten seconds, and the owed one made again at
    // its time, as the actor's timers do.
    let mut n = 0;
    let mut at = t0;
    while at < t0 + Duration::from_secs(10) {
        n += 1;
        if o.offer(roster(n), at).is_some() {
            sent.push(at);
        }
        if let Some(d) = o.due()
            && d <= at + ms(50)
            && o.offer(roster(n), d).is_some()
        {
            sent.push(d);
        }
        at += ms(50);
    }
    assert!(sent.len() >= 9 && sent.len() <= 11, "{}", sent.len());
    for w in sent.windows(2) {
        assert!(w[1] - w[0] >= SEND_EVERY, "{:?}", w[1] - w[0]);
    }
}

#[test]
fn typing_follows_the_tick_and_carries_no_count() {
    let mut s = Sample::new(10, None);
    assert!(!s.typing());
    // No input between two reads.
    s.tick(10, None);
    assert!(!s.typing());
    // One key in the first tick: the mark holds for that tick and the
    // next, then drops.
    s.tick(11, None);
    assert!(s.typing());
    s.tick(11, None);
    assert!(s.typing());
    s.tick(11, None);
    assert!(!s.typing());
    // A hundred keys give the same marks as one: the stamp moved, which
    // is all that is kept.
    let mut many = Sample::new(0, None);
    let mut one = Sample::new(0, None);
    many.tick(100, None);
    one.tick(1, None);
    assert_eq!(many.typing(), one.typing());
    many.tick(100, None);
    one.tick(1, None);
    assert_eq!(many.typing(), one.typing());
    // The focus is what the last read saw.
    s.tick(11, Some(PaneId(4)));
    assert_eq!(s.focused, Some(PaneId(4)));
    assert_eq!(TICK, Duration::from_secs(2));
}

fn peer(kind: PeerKind, device: Option<&str>, account: Option<&str>) -> PeerInfo {
    PeerInfo {
        kind,
        admin: false,
        pid: Some(1),
        uid: Some(1000),
        bridge_addr: None,
        device: device.map(|k| DeviceRef { key_id: k.into() }),
        role_ceiling: Role::ReadWrite,
        scope: Scope::All,
        account: account.map(Into::into),
        account_id: Some(crabitty_session_transport::AccountId::Uid(1000)),
        integrity: None,
    }
}

#[test]
fn a_device_name_goes_to_an_admin_receiver_only() {
    let name = |_: &PeerInfo| Some("dana's phone".to_owned());
    let phone = peer(PeerKind::Tls, Some(&"07".repeat(16)), None);
    assert_eq!(
        who_and_label(false, Some(&phone), true, "alex", name),
        (RosterWho::Device, "dana's phone".into())
    );
    assert_eq!(
        who_and_label(false, Some(&phone), false, "alex", name),
        (RosterWho::Device, "alex".into())
    );
    // A device whose name is not known is the owner's.
    assert_eq!(
        who_and_label(false, Some(&phone), true, "alex", |_| None),
        (RosterWho::Device, "alex".into())
    );
    // The owner, here or over SSH, to anyone.
    for kind in [PeerKind::Local, PeerKind::Ssh] {
        for admin in [true, false] {
            assert_eq!(
                who_and_label(false, Some(&peer(kind, None, None)), admin, "alex", name),
                (RosterWho::Owner, "alex".into())
            );
        }
    }
    // Another account: the name it is listed under, to anyone.
    let sam = peer(PeerKind::Shared, None, Some("sam"));
    for admin in [true, false] {
        assert_eq!(
            who_and_label(true, Some(&sam), admin, "alex", name),
            (RosterWho::Account, "sam".into())
        );
    }
    // A guest's slot without its connection is still a guest, never the
    // owner.
    assert_eq!(
        who_and_label(true, None, true, "alex", name),
        (RosterWho::Account, String::new())
    );
}
