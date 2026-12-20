//! Bring here against a private daemon: who may move what, the refusals
//! and the questions, all or nothing, pane ids and programs kept, what the
//! target's and the source's clients are sent, the source that empties,
//! screen watches, persistence and the access log. Scripted panes unless a
//! test says otherwise; in-process connections (the reader's kind lists
//! are tested in `conn.rs` and `tests/guest_tables.rs`); a private root
//! per test.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_session_proto::automation::{ScreenEnd, WatchTarget};
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, ParkReason};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    Area, AttachParams, ByeReason, ClientKind, ControlMsg, ErrorCode, Message, Role, SessionTarget,
};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Scope};

use super::{NO_PANE, NO_SESSION, NO_TAB, NOT_ADMIN, NOT_ATTACHED, READ_ONLY, SAME, SAVED, TMUX};
use crate::actor::Ports;
use crate::msg::{AccessAction, AccessRecord, LaunchFacts, Persist, StreamCmd};
use crate::testing::{
    TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually, private_root,
};

/// What persistence was told.
#[derive(Default)]
struct Log {
    access: Mutex<Vec<AccessRecord>>,
    closed: Mutex<Vec<(SessionId, PaneId)>>,
    ended: Mutex<Vec<SessionId>>,
    saved: Mutex<Vec<SessionId>>,
    /// The last document and launch facts saved per session.
    docs: Mutex<Vec<(SessionId, LayoutDoc, Vec<LaunchFacts>)>>,
}

impl Persist for Log {
    fn layout_changed(&self, s: SessionId, doc: &LayoutDoc, launch: &[LaunchFacts]) {
        self.saved.lock().unwrap().push(s);
        let mut d = self.docs.lock().unwrap();
        d.retain(|(x, ..)| *x != s);
        d.push((s, doc.clone(), launch.to_vec()));
    }
    fn access(&self, r: AccessRecord) {
        self.access.lock().unwrap().push(r);
    }
    fn session_ended(&self, s: SessionId) {
        self.ended.lock().unwrap().push(s);
    }
    fn pane_closed(&self, s: SessionId, pane: PaneId) {
        self.closed.lock().unwrap().push((s, pane));
    }
}

fn daemon() -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: "shell.on_exit = \"close\"".into(),
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

/// A detached session of `cols` by `rows`: its id and its one pane.
fn detached_sized(td: &TestDaemon, name: &str, cols: u16, rows: u16) -> (SessionId, PaneId) {
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols, rows }),
        attach: None,
    });
    let session = match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    };
    let p = *td.scripts().started().last().expect("a pane");
    (session, p)
}

fn detached(td: &TestDaemon, name: &str) -> (SessionId, PaneId) {
    detached_sized(td, name, 80, 24)
}

fn attach_as(c: &TestConn, sid: SessionId, role: Role) -> LayoutDoc {
    c.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: AttachParams {
            role,
            ..attach_params(80, 24)
        },
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { layout, .. } => layout,
        other => panic!("{other:?}"),
    }
}

fn attach(c: &TestConn, sid: SessionId) -> LayoutDoc {
    attach_as(c, sid, Role::ReadWrite)
}

/// A second tab in `sid` (through an attachment of its own that then
/// leaves): the tab and its pane.
fn new_tab(td: &TestDaemon, sid: SessionId) -> (TabId, PaneId) {
    let c = td.connect();
    attach(&c, sid);
    c.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: Intent::NewTab(Launch::default()),
    });
    let doc = match c.expect(
        "the new tab",
        |m| matches!(m, ControlMsg::LayoutUpdate { doc } if doc.tabs.len() >= 2),
    ) {
        ControlMsg::LayoutUpdate { doc } => doc,
        _ => unreachable!(),
    };
    c.send(ControlMsg::Detach);
    let _ = c.closed_within(Duration::from_secs(5));
    let t = doc.tabs.last().unwrap();
    (t.id, t.root.panes()[0])
}

/// An intent of `c`, waited for.
fn intent(c: &TestConn, id: u64, i: Intent) -> IntentOutcome {
    c.send(ControlMsg::Intent {
        id,
        rev: 0,
        intent: i,
    });
    match c.expect(
        "IntentResult",
        |m| matches!(m, ControlMsg::IntentResult { id: x, .. } if *x == id),
    ) {
        ControlMsg::IntentResult { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

/// Sends `MoveIn` and waits for its `MovedIn`.
fn move_in(
    c: &TestConn,
    call: u32,
    into: MoveInto,
    what: MoveWhat,
    confirmed: bool,
) -> MoveOutcome {
    c.send(ControlMsg::MoveIn {
        call,
        into,
        what,
        select: true,
        confirmed,
    });
    match c.expect(
        "MovedIn",
        |m| matches!(m, ControlMsg::MovedIn { call: x, .. } if *x == call),
    ) {
        ControlMsg::MovedIn { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

fn refusal(o: &MoveOutcome) -> (ErrorCode, String) {
    match o {
        MoveOutcome::Refused { code, text } => (*code, text.clone()),
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The live sessions with their pane counts.
fn listed(td: &TestDaemon) -> Vec<(SessionId, u32)> {
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => {
            sessions.into_iter().map(|s| (s.id, s.panes)).collect()
        }
        _ => unreachable!(),
    }
}

fn peer(kind: PeerKind, admin: bool, device: bool) -> PeerInfo {
    PeerInfo {
        kind,
        admin,
        pid: Some(std::process::id()),
        uid: crate::hardening::current_euid(),
        bridge_addr: None,
        device: device.then(|| DeviceRef {
            key_id: "0123456789abcdef0123456789abcdef".into(),
        }),
        role_ceiling: Role::ReadWrite,
        scope: Scope::All,
        account: None,
        account_id: crate::hardening::current_euid()
            .map(crabitty_session_transport::AccountId::Uid),
        integrity: None,
    }
}

// ------------------------------------------------------------- a tab

/// Broken, this shows a tab brought here that ended or restarted its
/// programs, changed its pane ids, did not reach the window's document,
/// streams or keys, stayed in the source, or was not written to the
/// access log and persistence.
#[test]
fn a_tab_is_brought_here_with_its_panes_running() {
    let (td, log) = daemon();
    let (src, _) = detached(&td, "src");
    let (tab, p) = new_tab(&td, src);
    td.scripts().output(p, b"before the move\r\n");
    let instance = td.handle().panes().get(p).unwrap().instance();
    let (dst, _) = detached(&td, "dst");
    let w = td.connect();
    attach(&w, dst);
    let _ = w.drain(Duration::from_millis(150));
    let o = move_in(
        &w,
        7,
        MoveInto::Attached,
        MoveWhat::Tab { session: src, tab },
        false,
    );
    let MoveOutcome::Done {
        session,
        name,
        tabs,
        panes,
        source_ended,
    } = o
    else {
        panic!("{o:?}")
    };
    assert_eq!((session, name.as_str()), (dst, "dst"));
    assert_eq!(tabs, vec![tab], "the tab keeps its id");
    assert_eq!(panes, vec![p], "the pane keeps its id");
    assert!(!source_ended);
    // The window sees the tab arrive, selected; the pane's metadata and
    // stream follow.
    let mut doc_seen = false;
    let mut meta = false;
    let mut started = false;
    for e in w.drain(Duration::from_millis(300)) {
        match e {
            TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc }))
                if doc.tabs.iter().any(|t| t.id == tab) =>
            {
                assert_eq!(doc.active_tab, tab);
                doc_seen = true;
            }
            TestEvent::Msg(Message::Control(ControlMsg::PaneMeta { pane, .. })) if pane == p => {
                meta = true;
            }
            TestEvent::Stream(StreamCmd::Start { pane, .. }) if pane.id() == p => {
                started = true;
            }
            _ => {}
        }
    }
    assert!(doc_seen && meta && started, "{doc_seen} {meta} {started}");
    // The program runs on, the same instance, and takes the window's keys.
    assert!(!td.scripts().terminated(p));
    assert_eq!(td.handle().panes().get(p).unwrap().instance(), instance);
    assert!(w.type_in(p, b"typed"));
    eventually("the keys", || td.scripts().written(p).ends_with(b"typed"));
    // The source keeps its first tab only.
    let l = listed(&td);
    assert!(l.contains(&(src, 1)) && l.contains(&(dst, 2)), "{l:?}");
    // Persistence: the pane's file in the source goes; both are saved.
    assert!(log.closed.lock().unwrap().contains(&(src, p)));
    assert!(log.ended.lock().unwrap().is_empty());
    let saved = log.saved.lock().unwrap().clone();
    assert!(saved.contains(&src) && saved.contains(&dst));
    // The access log names what moved and where from.
    let moved: Vec<AccessRecord> = log
        .access
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.action == AccessAction::Moved)
        .cloned()
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].session, Some(dst));
    assert_eq!(
        moved[0].detail.as_deref(),
        Some(format!("tab @{} from src", tab.0).as_str())
    );
    let _ = td.stop();
}

// ----------------------------------------------------- a whole session

/// Broken, this shows a whole session moved without asking, its parked
/// pane lost or ended, a program ended, its clients not told where it
/// went (or a client without the bit sent a kind it does not know), or the
/// source's files kept.
#[test]
fn a_whole_session_is_asked_for_then_merges_and_its_clients_are_told() {
    let (td, log) = daemon();
    let (src, p1) = detached(&td, "src");
    let (_, p2) = new_tab(&td, src);
    // A parked pane in the source: a split of the first tab, parked.
    let parker = td.connect();
    attach(&parker, src);
    assert!(matches!(
        intent(
            &parker,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Vertical,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p3 = *td.scripts().started().last().unwrap();
    assert!(matches!(
        intent(
            &parker,
            2,
            Intent::Park {
                pane: p3,
                reason: ParkReason::User
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    parker.send(ControlMsg::Detach);
    let _ = parker.closed_within(Duration::from_secs(5));
    let (dst, _) = detached(&td, "dst");
    // Two clients of the source: one that knows bring here, one that does
    // not.
    let knows = td.connect();
    attach(&knows, src);
    let old = td.connect_as(
        ClientKind::Test,
        features::OFFERED & !features::MOVE_IN,
        Role::ReadWrite,
    );
    attach(&old, src);
    let mgmt = td.connect();
    let what = MoveWhat::Session(src);
    // Asked first: the whole session moves, and it is open elsewhere.
    let o = move_in(&mgmt, 1, MoveInto::Session(dst), what, false);
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("All of 'src' moves into 'dst'"), "{q}");
    assert!(q.contains("open in a window or client"), "{q}");
    assert_eq!(listed(&td).len(), 2, "nothing moved");
    // Confirmed.
    let o = move_in(&mgmt, 2, MoveInto::Session(dst), what, true);
    let MoveOutcome::Done {
        session,
        tabs,
        panes,
        source_ended,
        ..
    } = o
    else {
        panic!("{o:?}")
    };
    assert_eq!(session, dst);
    assert!(source_ended);
    assert_eq!(tabs.len(), 2);
    // Shown panes first, tab by tab, then the parked one.
    assert_eq!(panes, vec![p1, p2, p3]);
    // The client that knows the bit is told where it went, then the end.
    let merged = knows.expect("SessionMerged", |m| {
        matches!(m, ControlMsg::SessionMerged { .. })
    });
    assert_eq!(
        merged,
        ControlMsg::SessionMerged {
            session: src,
            into: dst,
            into_name: "dst".into()
        }
    );
    knows.expect("the end", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::SessionEnded
            }
        )
    });
    // The older one only sees the end.
    let mut ended = false;
    for e in old.drain(Duration::from_millis(300)) {
        if let TestEvent::Msg(Message::Control(m)) = e {
            assert!(!matches!(m, ControlMsg::SessionMerged { .. }), "{m:?}");
            ended |= matches!(
                m,
                ControlMsg::Bye {
                    reason: ByeReason::SessionEnded
                }
            );
        }
    }
    assert!(ended);
    // No program ended; the target holds them all, the parked one parked.
    for p in [p1, p2, p3] {
        assert!(!td.scripts().terminated(p), "{p:?}");
    }
    assert_eq!(listed(&td), vec![(dst, 4)]);
    let v = td.connect();
    let doc = attach(&v, dst);
    assert!(doc.tray.iter().any(|c| c.pane == p3), "{doc:?}");
    // The source's files are gone; it ended for good.
    assert!(log.ended.lock().unwrap().contains(&src));
    let _ = td.stop();
}

/// Broken, this shows the last tab of a session with parked panes moved
/// on its own (the parked panes left without a tab, or their programs
/// ended), or moved without the question that says the whole session goes.
#[test]
fn the_last_tab_with_parked_panes_moves_the_whole_session() {
    let (td, _log) = daemon();
    let (src, p1) = detached(&td, "src");
    let c = td.connect();
    let doc = attach(&c, src);
    let tab = doc.tabs[0].id;
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Vertical,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    assert!(matches!(
        intent(
            &c,
            2,
            Intent::Park {
                pane: p2,
                reason: ParkReason::User
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    c.send(ControlMsg::Detach);
    let _ = c.closed_within(Duration::from_secs(5));
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    let what = MoveWhat::Tab { session: src, tab };
    let o = move_in(&m, 1, MoveInto::Session(dst), what, false);
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("last tab of 'src'"), "{q}");
    let o = move_in(&m, 2, MoveInto::Session(dst), what, true);
    assert!(
        matches!(&o, MoveOutcome::Done { source_ended: true, panes, .. } if panes.len() == 2),
        "{o:?}"
    );
    assert!(!td.scripts().terminated(p1) && !td.scripts().terminated(p2));
    let _ = td.stop();
}

// -------------------------------------------------------------- a pane

/// Broken, this shows a pane brought here that did not become a split
/// beside the focused pane, ended its program, or was taken out of its
/// source when the split was refused (all or nothing).
#[test]
fn a_pane_becomes_a_split_here_or_nothing_moves() {
    let (td, _log) = daemon();
    let (src, p1) = detached(&td, "src");
    let c = td.connect();
    attach(&c, src);
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Horizontal,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    c.send(ControlMsg::Detach);
    let _ = c.closed_within(Duration::from_secs(5));
    // A target too small to split: refused, and nothing moved.
    let (tiny, tiny_pane) = detached_sized(&td, "tiny", 2, 2);
    let m = td.connect();
    let what = |beside: Option<PaneId>| MoveWhat::Pane {
        session: src,
        pane: p2,
        beside,
        axis: Some(Axis::Vertical),
    };
    let o = move_in(&m, 1, MoveInto::Session(tiny), what(None), true);
    let (code, _) = refusal(&o);
    assert_eq!(code, ErrorCode::Invalid);
    let l = listed(&td);
    assert!(l.contains(&(src, 2)) && l.contains(&(tiny, 1)), "{l:?}");
    // A pane to put it beside that is not in the target.
    let (dst, dp) = detached(&td, "dst");
    let o = move_in(&m, 2, MoveInto::Session(dst), what(Some(tiny_pane)), true);
    assert_eq!(refusal(&o).0, ErrorCode::NotFound);
    // Beside the target's pane: done, split, the program running.
    let o = move_in(&m, 3, MoveInto::Session(dst), what(Some(dp)), true);
    assert!(
        matches!(&o, MoveOutcome::Done { panes, source_ended: false, tabs, .. }
            if *panes == vec![p2] && tabs.is_empty()),
        "{o:?}"
    );
    let v = td.connect();
    let doc = attach(&v, dst);
    assert_eq!(doc.tabs.len(), 1);
    assert_eq!(doc.tabs[0].root.panes(), vec![dp, p2]);
    assert!(!td.scripts().terminated(p2));
    let l = listed(&td);
    assert!(l.contains(&(src, 1)) && l.contains(&(dst, 2)), "{l:?}");
    let _ = td.stop();
}

/// Broken, this shows a session's only pane moved away and the empty
/// source left behind, or ended with its program.
#[test]
fn the_only_pane_of_a_session_moves_and_the_source_goes() {
    let (td, _log) = daemon();
    let (src, p) = detached(&td, "src");
    let (dst, dp) = detached(&td, "dst");
    let m = td.connect();
    let o = move_in(
        &m,
        1,
        MoveInto::Session(dst),
        MoveWhat::Pane {
            session: src,
            pane: p,
            beside: Some(dp),
            axis: None,
        },
        false,
    );
    assert!(
        matches!(
            o,
            MoveOutcome::Done {
                source_ended: true,
                ..
            }
        ),
        "{o:?}"
    );
    assert_eq!(listed(&td), vec![(dst, 2)]);
    assert!(!td.scripts().terminated(p));
    let _ = td.stop();
}

// ------------------------------------------------------------- who may

/// Broken, this shows a move made by a read-only attachment, a guest, a
/// paired device that is not an admin, a peer that is not an admin, a
/// control connection, or `into: Attached` on a connection attached to
/// nothing; or a refused move that changed something.
#[test]
fn only_a_connection_that_may_manage_moves_anything() {
    let (td, _log) = daemon();
    let (src, _) = detached(&td, "src");
    let (tab, _) = new_tab(&td, src);
    let (dst, _) = detached(&td, "dst");
    let what = MoveWhat::Tab { session: src, tab };
    let before = listed(&td);
    // A read-only attachment of the target.
    let ro = td.connect();
    attach_as(&ro, dst, Role::ReadOnly);
    let o = move_in(&ro, 1, MoveInto::Attached, what, true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, READ_ONLY.into()));
    // A management connection that names no session asks for "here".
    let m = td.connect();
    let o = move_in(&m, 2, MoveInto::Attached, what, true);
    assert_eq!(refusal(&o), (ErrorCode::Invalid, NOT_ATTACHED.into()));
    // A local peer that is no admin, and a paired device that may write
    // but is no admin.
    let n = td.connect_peer(ClientKind::Test, features::OFFERED, Role::ReadWrite, false);
    let o = move_in(&n, 3, MoveInto::Session(dst), what, true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, NOT_ADMIN.into()));
    let d = td.connect_with(
        ClientKind::Mobile,
        features::OFFERED,
        peer(PeerKind::Tls, false, true),
    );
    let o = move_in(&d, 4, MoveInto::Session(dst), what, true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, NOT_ADMIN.into()));
    // A peer whose ceiling is read-only.
    let rc = td.connect_as(ClientKind::Test, features::OFFERED, Role::ReadOnly);
    let o = move_in(&rc, 5, MoveInto::Session(dst), what, true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, READ_ONLY.into()));
    // A guest: its kind list refuses the kind before the move is looked at.
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["dst", "src"]);
    attach(&g, dst);
    g.send(ControlMsg::MoveIn {
        call: 6,
        into: MoveInto::Attached,
        what,
        select: true,
        confirmed: true,
    });
    match g.expect("the refusal", |m| {
        matches!(m, ControlMsg::Error { .. } | ControlMsg::MovedIn { .. })
    }) {
        ControlMsg::Error { code, message, .. } => {
            assert_eq!(code, ErrorCode::Forbidden);
            assert_eq!(message, crate::conn::GUEST_REFUSED);
        }
        other => panic!("{other:?}"),
    }
    // A control connection: its kind list refuses it too.
    let ctl = td.connect();
    ctl.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("dst".into()),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: "a program".into(),
    });
    ctl.expect("the open's answer", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    });
    ctl.send(ControlMsg::MoveIn {
        call: 7,
        into: MoveInto::Session(dst),
        what,
        select: true,
        confirmed: true,
    });
    assert!(matches!(
        ctl.expect("the refusal", |m| matches!(
            m,
            ControlMsg::Error { .. } | ControlMsg::MovedIn { .. }
        )),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert_eq!(listed(&td), before, "nothing moved");
    // An admin device may; so may the owner's window attached read-write.
    let a = td.connect_with(
        ClientKind::Mobile,
        features::OFFERED,
        peer(PeerKind::Tls, true, true),
    );
    let o = move_in(&a, 8, MoveInto::Session(dst), what, true);
    assert!(matches!(o, MoveOutcome::Done { .. }), "{o:?}");
    let (tab2, _) = new_tab(&td, src);
    let w = td.connect();
    attach(&w, dst);
    let o = move_in(
        &w,
        9,
        MoveInto::Attached,
        MoveWhat::Tab {
            session: src,
            tab: tab2,
        },
        true,
    );
    assert!(matches!(o, MoveOutcome::Done { .. }), "{o:?}");
    let _ = td.stop();
}

/// Broken, this shows a move into the same session, of a tab or pane that
/// is not there, or of a session that does not exist taken (or answered
/// with a bare error instead of `MovedIn`).
#[test]
fn what_is_not_there_is_refused_in_the_answer() {
    let (td, _log) = daemon();
    let (src, p) = detached(&td, "src");
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    // A pane of the target named as the source's: the same session.
    let o = move_in(
        &m,
        100,
        MoveInto::Session(dst),
        MoveWhat::Pane {
            session: dst,
            pane: p,
            beside: None,
            axis: None,
        },
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::Invalid, SAME.into()));
    let cases = [
        (MoveWhat::Session(dst), ErrorCode::Invalid, SAME),
        (
            MoveWhat::Session(SessionId(u64::MAX - 3)),
            ErrorCode::NotFound,
            NO_SESSION,
        ),
        (
            MoveWhat::Tab {
                session: src,
                tab: TabId(u64::MAX - 5),
            },
            ErrorCode::NotFound,
            NO_TAB,
        ),
        (
            MoveWhat::Pane {
                session: src,
                pane: PaneId(u64::MAX - 7),
                beside: None,
                axis: None,
            },
            ErrorCode::NotFound,
            NO_PANE,
        ),
    ];
    for (i, (what, code, text)) in cases.into_iter().enumerate() {
        let call = u32::try_from(i).unwrap();
        let o = move_in(&m, call, MoveInto::Session(dst), what, true);
        assert_eq!(refusal(&o), (code, text.into()), "{what:?}");
    }
    let _ = td.stop();
}

/// Broken, this shows a saved (dormant) session moved, or moved into,
/// before it was started.
#[test]
fn a_saved_session_must_be_started_first() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.resurrect = \"ask\"\n".into(),
        root: Some(root),
        ..TestOptions::default()
    };
    let saved = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let (sid, _) = detached(&td, "kept");
        // Stopped as by a signal: the session stays on disk.
        td.stop();
        sid
    };
    let td = TestDaemon::start_with(opts).unwrap();
    let (live, _) = detached(&td, "live");
    let m = td.connect();
    let o = move_in(
        &m,
        1,
        MoveInto::Session(live),
        MoveWhat::Session(saved),
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::Invalid, SAVED.into()));
    let (tab, _) = new_tab(&td, live);
    let o = move_in(
        &m,
        2,
        MoveInto::Session(saved),
        MoveWhat::Tab { session: live, tab },
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::Invalid, SAVED.into()));
    let _ = td.stop();
}

/// Broken, this shows a session that mirrors tmux taking part in a move
/// (tmux decides its layout; its panes are tmux's).
#[test]
fn a_tmux_session_takes_no_part() {
    use crate::tmux::adopt::{TmuxIo, TmuxSettings};
    use crate::tmux::fake::{FakeConn, FakeTmux};
    let mut t = FakeTmux::new();
    let _ = t.add_session("work", 80, 24);
    t.attach(None);
    let conn = FakeConn::new(t);
    let c2 = conn.clone();
    let spawn = Arc::new(move || {
        let (r, w) = c2.ends();
        let c3 = c2.clone();
        Ok(TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c3.close()),
        })
    });
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        tmux: TmuxSettings {
            pause_after_s: 5,
            spawn: Some(spawn),
            ..TmuxSettings::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    let tmux = *listed(&td)
        .iter()
        .map(|(s, _)| s)
        .next()
        .expect("the adopted session");
    let (own, p) = detached(&td, "own");
    let o = move_in(&c, 1, MoveInto::Session(own), MoveWhat::Session(tmux), true);
    assert_eq!(refusal(&o), (ErrorCode::Unsupported, TMUX.into()));
    let o = move_in(
        &c,
        2,
        MoveInto::Session(tmux),
        MoveWhat::Pane {
            session: own,
            pane: p,
            beside: None,
            axis: None,
        },
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::Unsupported, TMUX.into()));
    assert!(!td.scripts().terminated(p));
    drop(conn);
    let _ = td.stop();
}

// ------------------------------------------------- what follows a pane

/// Broken, this shows a screen watch of a moved pane ended when its old
/// session went (it follows the pane), or its frames still naming the old
/// session.
#[test]
fn a_screen_watch_follows_a_moved_pane_past_its_old_session_s_end() {
    let (td, _log) = daemon();
    let (src, p) = detached(&td, "src");
    let (dst, dp) = detached(&td, "dst");
    let watcher = td.connect();
    watcher.send(ControlMsg::ScreenWatch {
        watch: 1,
        panes: vec![WatchTarget {
            session: src,
            pane: p,
        }],
        styled: false,
        history: 0,
        interval_ms: 50,
    });
    watcher.expect("the first frame", |m| {
        matches!(m, ControlMsg::ScreenFrame { pane, session, .. } if *pane == p && *session == src)
    });
    let m = td.connect();
    let o = move_in(
        &m,
        1,
        MoveInto::Session(dst),
        MoveWhat::Pane {
            session: src,
            pane: p,
            beside: Some(dp),
            axis: None,
        },
        true,
    );
    assert!(
        matches!(
            o,
            MoveOutcome::Done {
                source_ended: true,
                ..
            }
        ),
        "{o:?}"
    );
    td.scripts().output(p, b"after the move\r\n");
    let mut framed = false;
    for e in watcher.drain(Duration::from_millis(500)) {
        if let TestEvent::Msg(Message::Control(m)) = e {
            match m {
                ControlMsg::ScreenGone { reason, .. } => {
                    assert!(
                        !matches!(reason, ScreenEnd::SessionEnded | ScreenEnd::Closed),
                        "{reason:?}"
                    );
                }
                ControlMsg::ScreenFrame { session, .. } => {
                    assert_eq!(session, dst);
                    framed = true;
                }
                _ => {}
            }
        }
    }
    assert!(framed, "a frame of the moved pane, in its new session");
    let _ = td.stop();
}

/// Broken, this shows the panes that moved listed under their old
/// session anywhere the daemon reports them (the tree), or a pane id
/// that changed in the move.
#[test]
fn the_tree_shows_the_moved_panes_under_their_new_session() {
    let (td, _log) = daemon();
    let (src, _) = detached(&td, "src");
    let (tab, p) = new_tab(&td, src);
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    let o = move_in(
        &m,
        1,
        MoveInto::Session(dst),
        MoveWhat::Tab { session: src, tab },
        true,
    );
    assert!(matches!(o, MoveOutcome::Done { .. }), "{o:?}");
    m.send(ControlMsg::TreeRequest { dormant: false });
    let ControlMsg::SessionTree { sessions, .. } =
        m.expect("the tree", |m| matches!(m, ControlMsg::SessionTree { .. }))
    else {
        unreachable!()
    };
    let panes_of = |sid: SessionId| -> BTreeSet<PaneId> {
        sessions
            .iter()
            .find(|s| s.info.id == sid)
            .map(|s| {
                s.tabs
                    .iter()
                    .flat_map(|t| t.panes.iter().map(|p| p.pane))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(panes_of(dst).contains(&p));
    assert!(!panes_of(src).contains(&p));
    let _ = td.stop();
}

// ------------------------------------------------------- a pane as a tab

/// Broken, this shows a pane brought in as a tab that landed in a split,
/// ended or restarted its program, changed its id, was not named in the
/// answer with its new tab, stayed in its source, or left an emptied
/// source behind.
#[test]
fn a_pane_arrives_as_a_tab_of_its_own_with_its_program_running() {
    let (td, log) = daemon();
    let (src, p1) = detached(&td, "src");
    let c = td.connect();
    attach(&c, src);
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Horizontal,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    c.send(ControlMsg::Detach);
    let _ = c.closed_within(Duration::from_secs(5));
    let instance = td.handle().panes().get(p2).unwrap().instance();
    let (dst, dp) = detached(&td, "dst");
    let w = td.connect();
    attach(&w, dst);
    let _ = w.drain(Duration::from_millis(150));
    let o = move_in(
        &w,
        1,
        MoveInto::Attached,
        MoveWhat::PaneAsTab {
            session: src,
            pane: p2,
        },
        false,
    );
    let MoveOutcome::Done {
        session,
        tabs,
        panes,
        source_ended,
        ..
    } = o
    else {
        panic!("{o:?}")
    };
    assert_eq!(session, dst);
    assert_eq!(panes, vec![p2], "the pane keeps its id");
    assert_eq!(tabs.len(), 1, "the answer names the new tab");
    assert!(!source_ended);
    // The window sees a second tab holding only the pane, selected.
    let mut seen = false;
    for e in w.drain(Duration::from_millis(300)) {
        if let TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc })) = e
            && doc.tabs.len() == 2
        {
            let t = doc.tabs.iter().find(|t| t.id == tabs[0]).expect("the tab");
            assert_eq!(t.root.panes(), vec![p2]);
            assert_eq!(doc.active_tab, tabs[0]);
            assert_eq!(doc.tabs[0].root.panes(), vec![dp], "no split here");
            seen = true;
        }
    }
    assert!(seen);
    assert!(!td.scripts().terminated(p2));
    assert_eq!(td.handle().panes().get(p2).unwrap().instance(), instance);
    let l = listed(&td);
    assert!(l.contains(&(src, 1)) && l.contains(&(dst, 2)), "{l:?}");
    let moved: Vec<String> = log
        .access
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.action == AccessAction::Moved)
        .filter_map(|r| r.detail.clone())
        .collect();
    assert_eq!(moved, vec![format!("pane %{} from src as a tab", p2.0)]);
    // The source's last pane: the source goes, the program runs on.
    let o = move_in(
        &w,
        2,
        MoveInto::Attached,
        MoveWhat::PaneAsTab {
            session: src,
            pane: p1,
        },
        true,
    );
    assert!(
        matches!(o, MoveOutcome::Done { source_ended: true, ref tabs, .. } if tabs.len() == 1),
        "{o:?}"
    );
    assert_eq!(listed(&td), vec![(dst, 3)]);
    assert!(!td.scripts().terminated(p1));
    let _ = td.stop();
}

/// Broken, this shows a pane brought in as a tab past the rules of every
/// other move: into its own session, by a read-only attachment, a pane
/// that is not there, or past the target's tab limit; or a refusal that
/// moved something.
#[test]
fn a_pane_as_a_tab_follows_the_rules_of_every_move() {
    let (td, _log) = daemon();
    let (src, p1) = detached(&td, "src");
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    let what = |session, pane| MoveWhat::PaneAsTab { session, pane };
    let before = listed(&td);
    let o = move_in(&m, 1, MoveInto::Session(src), what(src, p1), true);
    assert_eq!(refusal(&o), (ErrorCode::Invalid, SAME.into()));
    let o = move_in(
        &m,
        2,
        MoveInto::Session(dst),
        what(src, PaneId(u64::MAX - 7)),
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::NotFound, NO_PANE.into()));
    let ro = td.connect();
    attach_as(&ro, dst, Role::ReadOnly);
    let o = move_in(&ro, 3, MoveInto::Attached, what(src, p1), true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, READ_ONLY.into()));
    // The source open in a window: asked first.
    let open = td.connect();
    attach(&open, src);
    let o = move_in(&m, 4, MoveInto::Session(dst), what(src, p1), false);
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("open in a window or client"), "{q}");
    assert_eq!(listed(&td), before, "nothing moved");
    let _ = td.stop();
}

/// Broken, this shows the session daemon asking "it is open in a window"
/// about the very window the person moved the tab out of, so every move
/// of a tab to another window would stop at a question; or no question
/// when a second window shows the same session.
#[test]
fn a_window_that_gives_a_tab_of_its_own_session_is_not_asked_about_itself() {
    let (td, _log) = daemon();
    let (src, _) = detached(&td, "src");
    let (tab, p) = new_tab(&td, src);
    let (tab2, _) = new_tab(&td, src);
    let (dst, _) = detached(&td, "dst");
    let before = listed(&td);
    // The window of the source asks, and it is the only one showing it.
    let w = td.connect();
    attach(&w, src);
    let _ = w.drain(Duration::from_millis(150));
    let o = move_in(
        &w,
        1,
        MoveInto::Session(dst),
        MoveWhat::Tab { session: src, tab },
        false,
    );
    let MoveOutcome::Done {
        session,
        panes,
        source_ended,
        ..
    } = o
    else {
        panic!("{o:?}")
    };
    assert_eq!(session, dst);
    assert_eq!(panes, vec![p]);
    assert!(!source_ended);
    assert_ne!(listed(&td), before, "the tab moved");
    // A second window on the source: now the daemon asks, and nothing moves.
    let other = td.connect();
    attach(&other, src);
    let _ = other.drain(Duration::from_millis(150));
    let moved = listed(&td);
    let o = move_in(
        &w,
        2,
        MoveInto::Session(dst),
        MoveWhat::Tab {
            session: src,
            tab: tab2,
        },
        false,
    );
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("open in a window or client"), "{q}");
    assert_eq!(listed(&td), moved, "nothing moved");
    let _ = td.stop();
}

/// Broken, this shows a pane brought as a tab from a session nobody else
/// sees into one shared with another account without the question that
/// says it becomes visible to them.
#[test]
fn a_pane_as_a_tab_into_a_shared_session_is_asked_for() {
    let (td, _log) = daemon();
    let (src, p1) = detached(&td, "src");
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    // Another account is given "dst" (and only it).
    let _guest = td.connect_guest(ClientKind::Gui, Role::ReadOnly, &["dst"]);
    // The list is applied before the move is looked at.
    m.send(ControlMsg::Ping { nonce: 77 });
    m.expect(
        "Pong",
        |x| matches!(x, ControlMsg::Pong { nonce } if *nonce == 77),
    );
    let what = MoveWhat::PaneAsTab {
        session: src,
        pane: p1,
    };
    let o = move_in(&m, 1, MoveInto::Session(dst), what, false);
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("'dst' is shared with other accounts"), "{q}");
    assert!(listed(&td).contains(&(src, 1)), "nothing moved");
    let o = move_in(&m, 2, MoveInto::Session(dst), what, true);
    assert!(matches!(o, MoveOutcome::Done { .. }), "{o:?}");
    assert!(!td.scripts().terminated(p1));
    let _ = td.stop();
}

// ------------------------------------------------ pane moves in a session

/// The next document `c` is sent that `f` accepts.
fn doc_where(c: &TestConn, f: impl Fn(&LayoutDoc) -> bool) -> LayoutDoc {
    match c.expect(
        "a document",
        |m| matches!(m, ControlMsg::LayoutUpdate { doc } if f(doc)),
    ) {
        ControlMsg::LayoutUpdate { doc } => doc,
        _ => unreachable!(),
    }
}

/// What was saved last for `sid`, written to a file's bytes and read back
/// as a daemon reads it at start, as a layout.
fn saved_and_loaded(log: &Log, sid: SessionId) -> crabitty_core::session_layout::SessionLayout {
    let (_, doc, launch) = log
        .docs
        .lock()
        .unwrap()
        .iter()
        .find(|(s, ..)| *s == sid)
        .cloned()
        .expect("a saved document");
    let saved = crate::persist::SavedSession::new(1, 1, doc, &launch);
    crate::persist::SavedSession::decode(&saved.encode(), Some(sid))
        .and_then(|s| s.validate())
        .expect("the saved layout loads")
}

/// Waits until what was saved last for `sid` loads as `want`: the daemon
/// saves a changed layout after it has told the clients, so a client's
/// document can be here a moment before the save.
fn assert_saved(log: &Log, sid: SessionId, want: &crabitty_core::session_layout::SessionLayout) {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let got = saved_and_loaded(log, sid);
        if &got == want {
            return;
        }
        assert!(
            std::time::Instant::now() < until,
            "saved {got:?}\nlive {want:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn live(doc: &LayoutDoc) -> crabitty_core::session_layout::SessionLayout {
    crabitty_core::session_layout::SessionLayout::from_doc(
        doc,
        &mut crabitty_core::session_layout::IdentityIds,
    )
    .unwrap()
}

/// Broken, this shows a pane move inside a session that ended or
/// restarted a program, changed an id, reached one client and not the
/// other, was refused for a guest given the session, was let through for
/// a read-only client, or was saved as another layout than the one
/// clients see (so a restart would bring back the old arrangement).
#[test]
fn pane_moves_inside_a_session_reach_every_client_and_are_saved() {
    let (td, log) = daemon();
    let (sid, p1) = detached(&td, "s");
    let a = td.connect();
    attach(&a, sid);
    let b = td.connect();
    attach(&b, sid);
    assert!(matches!(
        intent(
            &a,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Horizontal,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    let instance = td.handle().panes().get(p2).unwrap().instance();
    // A pane to a tab of its own.
    assert!(matches!(
        intent(&a, 2, Intent::PaneToTab { pane: p2 }),
        IntentOutcome::Applied { .. }
    ));
    let two_tabs = |d: &LayoutDoc| d.tabs.len() == 2;
    let da = doc_where(&a, two_tabs);
    let db = doc_where(&b, two_tabs);
    assert_eq!(da.tabs, db.tabs, "both clients see the same tabs");
    assert_eq!(da.tabs[1].root.panes(), vec![p2]);
    assert_eq!(da.active_tab, da.tabs[1].id);
    assert_saved(&log, sid, &live(&db));
    // Back into the first tab, below p1.
    let first = da.tabs[0].id;
    assert!(matches!(
        intent(
            &a,
            3,
            Intent::JoinPane {
                pane: p2,
                tab: first,
                beside: Some(p1),
                axis: Some(Axis::Vertical),
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let one_tab = |d: &LayoutDoc| d.tabs.len() == 1;
    let db = doc_where(&b, one_tab);
    assert_eq!(db.tabs[0].root.panes(), vec![p1, p2]);
    assert_eq!(db.tabs[0].focused, p2);
    assert_saved(&log, sid, &live(&db));
    // Swapped with the pane above it.
    assert!(matches!(
        intent(
            &a,
            4,
            Intent::SwapPane {
                pane: p2,
                dir: crabitty_session_proto::intent::Dir::Up,
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let swapped = |d: &LayoutDoc| d.tabs.len() == 1 && d.tabs[0].root.panes() == vec![p2, p1];
    let db = doc_where(&b, swapped);
    assert_eq!(db.tabs[0].focused, p2);
    assert_saved(&log, sid, &live(&db));
    // Nothing up there now: refused with a sentence.
    match intent(
        &a,
        5,
        Intent::SwapPane {
            pane: p2,
            dir: crabitty_session_proto::intent::Dir::Up,
        },
    ) {
        IntentOutcome::Failed(t) => assert!(t.contains("above"), "{t}"),
        other => panic!("{other:?}"),
    }
    // A read-only client may not; a guest given the session may.
    let ro = td.connect();
    attach_as(&ro, sid, Role::ReadOnly);
    assert_eq!(
        intent(
            &ro,
            6,
            Intent::SwapPane {
                pane: p2,
                dir: crabitty_session_proto::intent::Dir::Down,
            }
        ),
        IntentOutcome::Forbidden
    );
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["s"]);
    attach(&g, sid);
    assert!(matches!(
        intent(
            &g,
            7,
            Intent::SwapPane {
                pane: p2,
                dir: crabitty_session_proto::intent::Dir::Down,
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    assert!(matches!(
        intent(&g, 8, Intent::PaneToTab { pane: p1 }),
        IntentOutcome::Applied { .. }
    ));
    // No program ended or restarted, no id changed.
    for p in [p1, p2] {
        assert!(!td.scripts().terminated(p), "{p:?}");
    }
    assert_eq!(td.handle().panes().get(p2).unwrap().instance(), instance);
    let l = listed(&td);
    assert_eq!(l, vec![(sid, 2)]);
    let _ = td.stop();
}

// ------------------------------------------------------- a tab at a place

/// A session "dst" of three tabs (its first pane's tab, then two more),
/// with a window attached to it that has seen its document: the session,
/// its tabs in order and the window.
fn three_tabs(td: &TestDaemon) -> (SessionId, Vec<TabId>, TestConn) {
    let (dst, _) = detached(td, "dst");
    new_tab(td, dst);
    new_tab(td, dst);
    let w = td.connect();
    let doc = attach(&w, dst);
    let _ = w.drain(Duration::from_millis(150));
    (dst, doc.tabs.iter().map(|t| t.id).collect(), w)
}

/// Broken, this shows a tab dropped on a place in another window's tab
/// row landing after the last tab whatever the place (or before it, or
/// unselected), a place past the end refused instead of clamped, a pane
/// of it ended or given a new id, or the answer naming another tab.
#[test]
fn a_tab_at_a_place_lands_there_selected() {
    let (td, _log) = daemon();
    let (src, _) = detached(&td, "src");
    let (t1, p1) = new_tab(&td, src);
    let (t2, p2) = new_tab(&td, src);
    let (t3, p3) = new_tab(&td, src);
    let (dst, before, w) = three_tabs(&td);
    let m = td.connect();
    // (tab, its pane, the place asked for, where it must stand)
    for (call, (tab, pane, index, at)) in
        [(t1, p1, 0, 0usize), (t2, p2, 2, 2), (t3, p3, u16::MAX, 5)]
            .into_iter()
            .enumerate()
    {
        let call = u32::try_from(call).unwrap() + 1;
        let what = MoveWhat::TabAt {
            session: src,
            tab,
            index,
        };
        let o = move_in(&m, call, MoveInto::Session(dst), what, true);
        let MoveOutcome::Done {
            session,
            tabs,
            panes,
            source_ended,
            ..
        } = o
        else {
            panic!("{o:?}")
        };
        assert_eq!(session, dst);
        assert_eq!(tabs, vec![tab], "the tab keeps its id");
        assert_eq!(panes, vec![pane], "the pane keeps its id");
        assert!(!source_ended);
        let doc = doc_where(&w, |d| d.tabs.iter().any(|t| t.id == tab));
        let order: Vec<TabId> = doc.tabs.iter().map(|t| t.id).collect();
        assert_eq!(order.iter().position(|t| *t == tab), Some(at), "{order:?}");
        assert_eq!(doc.active_tab, tab, "selected");
        assert!(!td.scripts().terminated(pane));
    }
    // The target's own tabs kept their order around the moved ones.
    let v = td.connect();
    let doc = attach(&v, dst);
    let order: Vec<TabId> = doc.tabs.iter().map(|t| t.id).collect();
    assert_eq!(
        order,
        vec![t1, before[0], t2, before[1], before[2], t3],
        "{order:?}"
    );
    let _ = td.stop();
}

/// Broken, this shows the last tab of a session with parked panes taken
/// to a place without the question that says the whole session goes, its
/// parked panes left behind or ended, or the tab not at its place once
/// the person agreed.
#[test]
fn the_last_tab_at_a_place_with_parked_panes_is_asked_for_then_moves_whole() {
    let (td, _log) = daemon();
    let (src, p1) = detached(&td, "src");
    let c = td.connect();
    let doc = attach(&c, src);
    let tab = doc.tabs[0].id;
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Vertical,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    assert!(matches!(
        intent(
            &c,
            2,
            Intent::Park {
                pane: p2,
                reason: ParkReason::User
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    c.send(ControlMsg::Detach);
    let _ = c.closed_within(Duration::from_secs(5));
    let (dst, before, w) = three_tabs(&td);
    let m = td.connect();
    let what = MoveWhat::TabAt {
        session: src,
        tab,
        index: 1,
    };
    let o = move_in(&m, 1, MoveInto::Session(dst), what, false);
    let MoveOutcome::NeedsConfirm(q) = &o else {
        panic!("{o:?}")
    };
    assert!(q.contains("last tab of 'src'"), "{q}");
    assert!(listed(&td).contains(&(src, 2)), "nothing moved");
    let o = move_in(&m, 2, MoveInto::Session(dst), what, true);
    assert!(
        matches!(&o, MoveOutcome::Done { source_ended: true, panes, tabs, .. }
            if panes.len() == 2 && *tabs == vec![tab]),
        "{o:?}"
    );
    let doc = doc_where(&w, |d| d.tabs.iter().any(|t| t.id == tab));
    let order: Vec<TabId> = doc.tabs.iter().map(|t| t.id).collect();
    assert_eq!(order, vec![before[0], tab, before[1], before[2]]);
    assert_eq!(doc.active_tab, tab);
    assert!(
        doc.tray.iter().any(|t| t.pane == p2),
        "the parked pane came"
    );
    assert!(!td.scripts().terminated(p1) && !td.scripts().terminated(p2));
    let _ = td.stop();
}

/// Broken, this shows a tab at a place moved past the rules of a tab:
/// into its own session, a tab that is not there, by a read-only
/// attachment; or a refusal that moved something.
#[test]
fn a_tab_at_a_place_follows_the_rules_of_a_tab_and_a_refusal_moves_nothing() {
    let (td, _log) = daemon();
    let (src, _) = detached(&td, "src");
    let (tab, _) = new_tab(&td, src);
    let (dst, _) = detached(&td, "dst");
    let m = td.connect();
    let what = |session, tab| MoveWhat::TabAt {
        session,
        tab,
        index: 0,
    };
    let before = listed(&td);
    let o = move_in(&m, 1, MoveInto::Session(src), what(src, tab), true);
    assert_eq!(refusal(&o), (ErrorCode::Invalid, SAME.into()));
    let o = move_in(
        &m,
        2,
        MoveInto::Session(dst),
        what(src, TabId(u64::MAX - 3)),
        true,
    );
    assert_eq!(refusal(&o), (ErrorCode::NotFound, NO_TAB.into()));
    let ro = td.connect();
    attach_as(&ro, dst, Role::ReadOnly);
    let o = move_in(&ro, 3, MoveInto::Attached, what(src, tab), true);
    assert_eq!(refusal(&o), (ErrorCode::Forbidden, READ_ONLY.into()));
    assert_eq!(listed(&td), before, "nothing moved");
    let _ = td.stop();
}
