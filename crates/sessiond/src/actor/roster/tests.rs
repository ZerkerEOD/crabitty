//! Who is attached, through the daemon: what each kind of receiver is
//! told, when, and that nobody hears of a session it is not attached to.
//! Scripted panes, in-process connections, a private root per test.
//!
//! The timing rules themselves are tested on a stepped clock in
//! `unit_tests.rs`; here one test waits for a real tick (two seconds) to
//! show that the marks are read from the clients at all.

use std::sync::Arc;
use std::time::Duration;

use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    ByeReason, ClientKind, ControlMsg, Presence, Role, SessionTarget,
};
use crabitty_session_proto::sharing::{RosterEntry, RosterWho};
use crabitty_session_proto::{Encoder, MAX_MAX_FRAME, Message, features};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Scope};

use crate::actor::Ports;
use crate::listen::testkit::FakeDevices;
use crate::msg::{ActorMsg, DevicesPort, KeyId};
use crate::sharing::{ListUpdate, next_seq};
use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params};

/// The paired device's name in the registry.
const PHONE: &str = "dana's phone";
/// The daemon's account name in the tests (`ActorConfig::owner`).
const OWNER: &str = "alex";
/// Long enough for a merged roster (one second) to fall due.
const SETTLE: Duration = Duration::from_millis(1500);

fn daemon() -> TestDaemon {
    let devices = Arc::new(FakeDevices::default());
    devices.name(KeyId([7; 16]), PHONE);
    TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            devices: Some(devices as Arc<dyn DevicesPort>),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap()
}

/// A paired device's connection; an admin device when `admin`.
fn device(td: &TestDaemon, admin: bool) -> TestConn {
    td.connect_with(
        ClientKind::Mobile,
        features::OFFERED,
        PeerInfo {
            kind: PeerKind::Tls,
            admin,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: Some(DeviceRef {
                key_id: "07".repeat(16),
            }),
            role_ceiling: Role::ReadWrite,
            scope: Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        },
    )
}

/// A new session `name` with `c` attached: its id and first pane.
fn create(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    attached(c)
}

fn attached(c: &TestConn) -> (SessionId, PaneId) {
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        other => panic!("{other:?}"),
    }
}

fn attach(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name(name.into()),
        params: attach_params(80, 24),
    });
    attached(c)
}

/// The next roster `c` gets for which `f` holds.
fn roster_where(c: &TestConn, f: impl Fn(&[RosterEntry]) -> bool) -> (SessionId, Vec<RosterEntry>) {
    match c.expect(
        "Roster",
        |m| matches!(m, ControlMsg::Roster { entries, .. } if f(entries)),
    ) {
        ControlMsg::Roster { session, entries } => (session, entries),
        _ => unreachable!(),
    }
}

fn roster(c: &TestConn) -> (SessionId, Vec<RosterEntry>) {
    roster_where(c, |_| true)
}

/// Every roster in what `c` gets until nothing comes for `quiet`.
fn rosters(c: &TestConn, quiet: Duration) -> Vec<(SessionId, Vec<RosterEntry>)> {
    c.drain(quiet)
        .into_iter()
        .filter_map(|e| match e {
            TestEvent::Msg(Message::Control(ControlMsg::Roster { session, entries })) => {
                Some((session, entries))
            }
            _ => None,
        })
        .collect()
}

/// The wire bytes of a roster.
fn wire(session: SessionId, entries: &[RosterEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    Encoder::new(MAX_MAX_FRAME, false)
        .encode(
            &Message::Control(ControlMsg::Roster {
                session,
                entries: entries.to_vec(),
            }),
            &mut out,
        )
        .unwrap();
    out
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes.windows(text.len()).any(|w| w == text.as_bytes())
}

fn by_who(entries: &[RosterEntry], who: RosterWho) -> Vec<&RosterEntry> {
    entries.iter().filter(|e| e.who == who).collect()
}

#[test]
fn each_receiver_is_told_who_is_there_with_the_names_it_may_see() {
    let td = daemon();
    let owner = td.connect();
    let (sid, _) = create(&owner, "build");
    // Right after `Attached`: the owner alone.
    let (s, e) = roster(&owner);
    assert_eq!(s, sid);
    assert_eq!(e.len(), 1);
    assert!(e[0].me);
    assert_eq!((e[0].who, e[0].label.as_str()), (RosterWho::Owner, OWNER));
    assert_eq!(e[0].role, Role::ReadWrite);
    assert_eq!(e[0].kind, ClientKind::Test);

    // A paired device that is no admin: it sees itself under the owner's
    // name, not under its own.
    let phone = device(&td, false);
    attach(&phone, "build");
    let (_, e) = roster(&phone);
    assert_eq!(e.len(), 2);
    let me: Vec<_> = e.iter().filter(|x| x.me).collect();
    assert_eq!(me.len(), 1);
    assert_eq!(
        (me[0].who, me[0].label.as_str(), me[0].kind),
        (RosterWho::Device, OWNER, ClientKind::Mobile)
    );
    assert!(!holds(&wire(sid, &e), PHONE));

    // Another account, read-only.
    let guest = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["build"]);
    attach(&guest, "build");
    let (s, e) = roster(&guest);
    assert_eq!(s, sid);
    assert_eq!(e.len(), 3);
    let own = by_who(&e, RosterWho::Account);
    assert_eq!(own.len(), 1);
    assert!(own[0].me);
    assert_eq!(
        (own[0].label.as_str(), own[0].role),
        ("guest", Role::ReadOnly)
    );
    assert_eq!(by_who(&e, RosterWho::Owner)[0].label, OWNER);
    assert_eq!(by_who(&e, RosterWho::Device)[0].label, OWNER);
    // The device's own name is nowhere in what the guest was sent.
    assert!(!holds(&wire(s, &e), PHONE));

    // The owner, an admin, is told the device's name and the account's.
    let (_, e) = roster_where(&owner, |e| e.len() == 3);
    assert_eq!(by_who(&e, RosterWho::Device)[0].label, PHONE);
    assert_eq!(by_who(&e, RosterWho::Account)[0].label, "guest");
    assert!(by_who(&e, RosterWho::Owner)[0].me);
    // So is an admin device.
    let tablet = device(&td, true);
    attach(&tablet, "build");
    let (_, e) = roster(&tablet);
    assert_eq!(e.len(), 4);
    assert!(
        e.iter()
            .filter(|x| x.who == RosterWho::Device)
            .all(|x| x.label == PHONE)
    );

    // Whatever the phone and the guest got later, it never named the
    // device.
    for c in [&phone, &guest] {
        for (s, e) in rosters(c, SETTLE) {
            assert!(!holds(&wire(s, &e), PHONE));
            assert!(e.iter().all(|x| x.label != PHONE));
        }
    }
}

#[test]
fn a_guest_closed_by_the_list_is_gone_from_the_next_roster() {
    let td = daemon();
    let owner = td.connect();
    create(&owner, "build");
    let guest = td.connect_guest(ClientKind::Tui, Role::ReadWrite, &["build"]);
    attach(&guest, "build");
    let (_, e) = roster(&guest);
    assert_eq!(e.len(), 2);
    let (_, e) = roster_where(&owner, |e| e.len() == 2);
    let g = by_who(&e, RosterWho::Account);
    assert_eq!((g[0].role, g[0].kind), (Role::ReadWrite, ClientKind::Tui));
    // The owner takes the account off the list.
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: false,
        accounts: Vec::new(),
        resolved: Vec::new(),
    }));
    guest.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )
    });
    // Nothing after its `Bye`.
    for e in guest.drain(SETTLE) {
        assert!(
            !matches!(
                e,
                TestEvent::Msg(Message::Control(ControlMsg::Roster { .. }))
            ),
            "{e:?}"
        );
    }
    let (_, e) = roster_where(&owner, |e| e.len() == 1);
    assert!(e[0].me && e[0].who == RosterWho::Owner);
}

#[test]
fn a_guest_never_hears_of_a_session_it_is_not_attached_to() {
    let td = daemon();
    let owner = td.connect();
    let (build, _) = create(&owner, "build");
    let other_owner = td.connect();
    let (other, _) = create(&other_owner, "other");
    let guest = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["build"]);
    attach(&guest, "build");
    // Comings and goings on the other session.
    for _ in 0..3 {
        let c = td.connect();
        attach(&c, "other");
        c.close();
    }
    let got = rosters(&guest, SETTLE);
    assert!(!got.is_empty());
    for (s, e) in &got {
        assert_eq!(*s, build);
        assert_eq!(e.len(), 2, "{e:?}");
    }
    // The other session's own client saw them.
    assert!(
        rosters(&other_owner, SETTLE)
            .iter()
            .all(|(s, _)| *s == other)
    );
}

#[test]
fn a_client_without_the_bit_is_sent_none() {
    let td = daemon();
    let old = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::ROSTER,
        Role::ReadWrite,
    );
    create(&old, "build");
    let new = td.connect();
    attach(&new, "build");
    let (_, e) = roster(&new);
    // It is listed all the same: it is attached.
    assert_eq!(e.len(), 2);
    assert!(rosters(&old, SETTLE).is_empty());
}

#[test]
fn focus_and_typing_reach_the_others_on_the_tick() {
    let td = daemon();
    let owner = td.connect();
    let (_, pane) = create(&owner, "build");
    let guest = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["build"]);
    attach(&guest, "build");
    let (_, e) = roster(&guest);
    let o = by_who(&e, RosterWho::Owner)[0].clone();
    assert!(!o.typing);
    assert_eq!(o.focused, None);
    // The owner's window gets focus and the owner types.
    owner.send(ControlMsg::Presence(Presence {
        focused: true,
        ..Presence::default()
    }));
    owner.input(pane, b"x").unwrap();
    let (_, e) = roster_where(&guest, |e| {
        e.iter()
            .any(|x| x.who == RosterWho::Owner && x.typing && x.focused == Some(pane))
    });
    assert_eq!(e.len(), 2);
    // A read-only guest is never typing, whatever it sends.
    assert!(guest.input(pane, b"y").is_err());
    assert!(!by_who(&e, RosterWho::Account)[0].typing);
}

#[test]
fn a_client_that_attaches_later_is_not_told_marks_from_before() {
    let td = daemon();
    let owner = td.connect();
    let (_, pane) = create(&owner, "build");
    let first = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["build"]);
    attach(&first, "build");
    roster(&first);
    owner.send(ControlMsg::Presence(Presence {
        focused: true,
        ..Presence::default()
    }));
    owner.input(pane, b"x").unwrap();
    roster_where(&first, |e| {
        e.iter()
            .any(|x| x.who == RosterWho::Owner && x.typing && x.focused == Some(pane))
    });
    // The guest leaves, so nobody is there to tell, and the owner's
    // window loses the focus.
    first.close();
    roster_where(&owner, |e| e.len() == 1);
    owner.send(ControlMsg::Presence(Presence::default()));
    // The first roster of the next one holds what is so now.
    let second = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["build"]);
    attach(&second, "build");
    let (_, e) = roster(&second);
    assert_eq!(e.len(), 2);
    let o = by_who(&e, RosterWho::Owner)[0];
    assert!(!o.typing);
    assert_eq!(o.focused, None);
}
