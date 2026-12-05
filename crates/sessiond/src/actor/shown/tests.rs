//! Who shows a session, against a private daemon: the places clients say,
//! `SessionShown` after `SessionTree`, what a guest is told and what is
//! told of a guest, and the raise of another client's window. Scripted
//! panes, in-process connections, a private root per test.

use std::time::Duration;

use crabitty_session_proto::features;
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    Area, ClientKind, ControlMsg, ErrorCode, Message, Role, SessionTarget,
};
use crabitty_session_proto::sharing::RosterWho;
use crabitty_session_proto::shown::ShownSession;
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Scope};

use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params};

fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .unwrap()
}

fn detached(td: &TestDaemon, name: &str) -> SessionId {
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    }
}

/// Attaches `c` to `sid`: its client id.
fn attach(c: &TestConn, sid: SessionId) -> ClientId {
    c.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { client_id, .. } => client_id,
        other => panic!("{other:?}"),
    }
}

fn place(c: &TestConn, tag: u8, window: u64, raise: bool) {
    c.send(ControlMsg::ClientPlace {
        process: [tag; 16],
        window,
        raise,
    });
}

/// The tree, then what follows it: the `SessionShown` when one came.
fn tree(c: &TestConn) -> Option<Vec<ShownSession>> {
    c.send(ControlMsg::TreeRequest { dormant: false });
    c.expect("the tree", |m| matches!(m, ControlMsg::SessionTree { .. }));
    // `SessionShown` is sent right after the tree, or not at all.
    match c.recv_control(Duration::from_millis(300)) {
        Some(ControlMsg::SessionShown { sessions }) => Some(sessions),
        _ => None,
    }
}

/// Broken, this shows the place a window said lost, sent before the tree
/// (or to a connection without the bit), a session nobody shows listed
/// with views, or a view's kind, role or connection wrong.
#[test]
fn the_tree_is_followed_by_who_shows_each_session() {
    let td = daemon();
    let work = detached(&td, "work");
    let idle = detached(&td, "idle");
    let a = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    let ca = attach(&a, work);
    place(&a, 7, 3, true);
    let b = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadWrite);
    let cb = attach(&b, work);
    let reader = td.connect();
    let shown = tree(&reader).expect("SessionShown after the tree");
    assert_eq!(shown.len(), 1, "a session nobody shows is left out");
    assert_eq!(shown[0].session, work);
    assert!(!shown.iter().any(|s| s.session == idle));
    let views = &shown[0].views;
    assert_eq!(views.len(), 2);
    let va = views.iter().find(|v| v.client == ca).unwrap();
    assert_eq!(va.kind, ClientKind::Gui);
    assert_eq!(va.who, RosterWho::Owner);
    assert_eq!(va.role, Role::ReadWrite);
    assert!(va.connected);
    assert_eq!(
        (va.process, va.window, va.raise),
        (Some([7; 16]), Some(3), true)
    );
    // A client that said nothing has no place.
    let vb = views.iter().find(|v| v.client == cb).unwrap();
    assert_eq!(vb.kind, ClientKind::Tui);
    assert_eq!((vb.process, vb.window, vb.raise), (None, None, false));
    // A new place replaces the old one.
    place(&a, 8, 4, false);
    let shown = tree(&reader).unwrap();
    let va = shown[0].views.iter().find(|v| v.client == ca).unwrap();
    assert_eq!(
        (va.process, va.window, va.raise),
        (Some([8; 16]), Some(4), false)
    );
    // A connection without the bit gets the tree only.
    let old = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::SHOWN,
        Role::ReadWrite,
    );
    assert!(tree(&old).is_none());
    // A place sent by a connection that is not attached is not kept.
    place(&reader, 9, 9, true);
    let shown = tree(&reader).unwrap();
    assert!(
        shown
            .iter()
            .flat_map(|s| &s.views)
            .all(|v| v.process != Some([9; 16]))
    );
    let _ = td.stop();
}

/// Broken, this shows a guest told about a session outside its scope, or
/// told which process or window of the owner shows a session, or the
/// owner told a guest's process or window.
#[test]
fn a_guest_reads_its_scope_stripped_and_is_shown_stripped() {
    let td = daemon();
    let work = detached(&td, "work");
    let other = detached(&td, "other");
    let w = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    attach(&w, work);
    place(&w, 1, 1, true);
    let w2 = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    attach(&w2, other);
    place(&w2, 2, 2, true);
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    let gid = attach(&g, work);
    // A guest's place is taken and never passed on.
    place(&g, 3, 3, true);
    let shown = tree(&g).expect("a guest negotiates the bit");
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].session, work);
    for v in &shown[0].views {
        assert_eq!((v.process, v.window, v.raise), (None, None, false), "{v:?}");
    }
    // The owner sees the guest's view stripped and its own whole.
    let owner = td.connect();
    let shown = tree(&owner).unwrap();
    let s = shown.iter().find(|s| s.session == work).unwrap();
    let gv = s.views.iter().find(|v| v.client == gid).unwrap();
    assert_eq!(gv.who, RosterWho::Account);
    assert_eq!((gv.process, gv.window, gv.raise), (None, None, false));
    assert!(s.views.iter().any(|v| v.process == Some([1; 16])));
    let _ = td.stop();
}

/// Sends `RaiseView` from `c`: the answer's `sent`.
fn raise(c: &TestConn, call: u32, session: SessionId, client: ClientId) -> bool {
    c.send(ControlMsg::RaiseView {
        call,
        session,
        client,
        token: Some("_TIME1234".into()),
        focus: Some((TabId(1), PaneId(2))),
    });
    match c.expect(
        "RaiseDone",
        |m| matches!(m, ControlMsg::RaiseDone { call: x, .. } if *x == call),
    ) {
        ControlMsg::RaiseDone { sent, .. } => sent,
        _ => unreachable!(),
    }
}

/// Whether `c` was asked to raise its window (within a short wait).
fn asked(c: &TestConn) -> Option<ControlMsg> {
    c.drain(Duration::from_millis(200))
        .into_iter()
        .find_map(|e| match e {
            TestEvent::Msg(Message::Control(m @ ControlMsg::RaiseAsked { .. })) => Some(m),
            _ => None,
        })
}

/// Broken, this shows a window asked to come forward by another account,
/// by a paired device that names no account, for a session it does not
/// show, when it never said it can be raised, or a token or focus changed
/// on the way; or a raise not passed on within one account.
#[test]
fn a_raise_goes_only_to_a_window_of_the_same_account_that_can_be_raised() {
    let td = daemon();
    let work = detached(&td, "work");
    let other = detached(&td, "other");
    let target = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    let tid = attach(&target, work);
    let asker = td.connect();
    // Not said yet: nothing is sent.
    assert!(!raise(&asker, 1, work, tid));
    assert!(asked(&target).is_none());
    place(&target, 5, 1, false);
    assert!(!raise(&asker, 2, work, tid));
    assert!(asked(&target).is_none());
    // Said it can: passed on as it came.
    place(&target, 5, 1, true);
    assert!(raise(&asker, 3, work, tid));
    assert_eq!(
        asked(&target),
        Some(ControlMsg::RaiseAsked {
            session: work,
            token: Some("_TIME1234".into()),
            focus: Some((TabId(1), PaneId(2))),
        })
    );
    // Another session than the one it shows.
    assert!(!raise(&asker, 4, other, tid));
    // A client that does not exist.
    assert!(!raise(&asker, 5, work, ClientId(u64::MAX - 1)));
    // A paired device that names no account is not the same account.
    let device = td.connect_with(
        ClientKind::Mobile,
        features::OFFERED,
        PeerInfo {
            kind: PeerKind::Tls,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: Some(DeviceRef {
                key_id: "0123456789abcdef0123456789abcdef".into(),
            }),
            role_ceiling: Role::ReadWrite,
            scope: Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        },
    );
    assert!(!raise(&device, 6, work, tid));
    assert!(asked(&target).is_none());
    // A guest may not ask at all: its kind list refuses it.
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    g.send(ControlMsg::RaiseView {
        call: 7,
        session: work,
        client: tid,
        token: None,
        focus: None,
    });
    match g.expect("the refusal", |m| {
        matches!(m, ControlMsg::Error { .. } | ControlMsg::RaiseDone { .. })
    }) {
        ControlMsg::Error { code, .. } => assert_eq!(code, ErrorCode::Forbidden),
        other => panic!("{other:?}"),
    }
    assert!(asked(&target).is_none());
    let _ = td.stop();
}

/// Broken, this shows a tree with nobody showing any session (or no
/// session at all) not followed by `SessionShown`: a client that waits for
/// it after each tree would wait its whole time for nothing.
#[test]
fn an_empty_list_still_follows_the_tree() {
    let td = daemon();
    let c = td.connect();
    // No session at all.
    assert_eq!(tree(&c), Some(Vec::new()));
    // A session nobody shows.
    let _ = detached(&td, "idle");
    assert_eq!(tree(&c), Some(Vec::new()));
    // A guest whose scope holds nothing that runs.
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["absent"]);
    assert_eq!(tree(&g), Some(Vec::new()));
    let _ = td.stop();
}
