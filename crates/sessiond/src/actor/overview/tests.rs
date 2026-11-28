//! The overview through the daemon: the tree of sessions, tabs, panes and
//! parked panes, a peek at a pane's screen, who may ask, and the access
//! log. Scripted panes, in-process connections (the reader's rates and
//! lists are tested in `conn.rs`), a private root per test.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_session_proto::Limits;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, ParkReason};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role, SessionInfo, SessionTarget,
};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::grid::Color;

use super::{NO_SUCH_PANE, PEEK_LOG_EVERY, PeekLog, fit};
use crate::actor::Ports;
use crate::msg::{AccessAction, AccessRecord, ConnId, LaunchFacts, Persist};
use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually};

const QUIET: Duration = Duration::from_millis(300);

/// An access log in memory.
#[derive(Default)]
struct Log(Mutex<Vec<AccessRecord>>);

impl Log {
    fn of(&self, action: AccessAction) -> Vec<AccessRecord> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.action == action)
            .cloned()
            .collect()
    }
}

impl Persist for Log {
    fn layout_changed(&self, _s: SessionId, _doc: &LayoutDoc, _launch: &[LaunchFacts]) {}
    fn access(&self, r: AccessRecord) {
        self.0.lock().unwrap().push(r);
    }
}

fn daemon() -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

/// A new session with `c` attached: its id and its first document.
fn session(c: &TestConn, name: &str, launch: Launch) -> (SessionId, LayoutDoc) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch,
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached {
            session, layout, ..
        } => (session, layout),
        other => panic!("{other:?}"),
    }
}

/// Sends an intent from the attached `c`; its outcome must be `Applied`.
/// Returns the newest document `c` was sent by then.
fn step(c: &TestConn, id: u64, intent: Intent) -> LayoutDoc {
    c.send(ControlMsg::Intent { id, rev: 0, intent });
    let mut last = None;
    let mut outcome = None;
    while outcome.is_none() {
        match c.recv_control(Duration::from_secs(10)) {
            Some(ControlMsg::LayoutUpdate { doc }) => last = Some(doc),
            Some(ControlMsg::IntentResult {
                id: got,
                outcome: o,
            }) if got == id => {
                outcome = Some(o);
            }
            Some(_) => {}
            None => panic!("no answer to intent {id}"),
        }
    }
    assert!(
        matches!(outcome, Some(IntentOutcome::Applied { .. })),
        "{outcome:?}"
    );
    for e in c.drain(QUIET) {
        if let TestEvent::Msg(crabitty_session_proto::Message::Control(
            ControlMsg::LayoutUpdate { doc },
        )) = e
        {
            last = Some(doc);
        }
    }
    last.expect("a document after the intent")
}

fn tree(c: &TestConn, dormant: bool) -> (Vec<TreeSession>, bool) {
    c.send(ControlMsg::TreeRequest { dormant });
    match c.expect("SessionTree", |m| {
        matches!(m, ControlMsg::SessionTree { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::SessionTree {
            sessions,
            truncated,
        } => (sessions, truncated),
        other => panic!("{other:?}"),
    }
}

fn list(c: &TestConn) -> Vec<SessionInfo> {
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

/// What a peek answered: the screen's instance, size and container, or
/// the error's code, message and subject.
type Peeked = Result<(Instance, u16, u16, Vec<u8>), (ErrorCode, String, ErrorAbout)>;

fn peek(c: &TestConn, session: SessionId, pane: PaneId) -> Peeked {
    static CALL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let call = CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    c.send(ControlMsg::PanePeek {
        call,
        session,
        pane,
    });
    match c.expect("the answer to the peek", |m| {
        matches!(m, ControlMsg::PanePeeked { call: n, .. } if *n == call)
            || matches!(m, ControlMsg::Error { .. })
    }) {
        ControlMsg::PanePeeked {
            pane: got,
            instance,
            cols,
            rows,
            container,
            ..
        } => {
            assert_eq!(got, pane);
            Ok((instance, cols, rows, container))
        }
        ControlMsg::Error {
            code,
            message,
            about,
        } => Err((code, message, about)),
        _ => unreachable!(),
    }
}

/// The terminal a peek's container shows.
fn screen(container: &[u8]) -> crabitty_vt_core::Terminal {
    let d = crabitty_session_proto::snapshot::decode(container, &Limits::default()).unwrap();
    crabitty_vt_core::Terminal::restore_state_mode(
        &d.state,
        crabitty_vt_core::Config::default(),
        crabitty_vt_core::snapshot::RestoreMode::Display,
    )
    .unwrap()
}

/// The text of every row of the screen.
fn rows(t: &crabitty_vt_core::Terminal) -> Vec<String> {
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
        .collect()
}

fn out(td: &TestDaemon, p: PaneId, text: &str) {
    td.scripts().output(p, text.as_bytes());
}

/// Waits until the pane's screen shows `needle`.
fn shown(td: &TestDaemon, p: PaneId, needle: &str) {
    eventually("the output on the screen", || {
        td.handle().panes().get(p).is_some_and(|h| {
            let pane = h.pane();
            let t = pane.lock();
            (0..t.size().rows).any(|r| {
                t.grid()
                    .active_row(r)
                    .is_some_and(|row| row.text().contains(needle))
            })
        })
    });
}

fn ids(panes: &[TreePane]) -> Vec<PaneId> {
    panes.iter().map(|p| p.pane).collect()
}

// --------------------------------------------------------------- the tree

#[test]
fn tree_lists_tabs_panes_and_parked_in_order() {
    let (td, _) = daemon();
    let c = td.connect();
    let launch = Launch {
        cwd: Some("/tmp".into()),
        ..Launch::default()
    };
    let (sid, doc) = session(&c, "tree", launch);
    let p1 = doc.tabs[0].focused;
    let doc = step(
        &c,
        1,
        Intent::Split {
            pane: p1,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    );
    let p2 = doc.panes.iter().map(|f| f.pane).find(|p| *p != p1).unwrap();
    let doc = step(
        &c,
        2,
        Intent::Split {
            pane: p2,
            axis: Axis::Vertical,
            launch: Launch::default(),
        },
    );
    let p3 = doc
        .panes
        .iter()
        .map(|f| f.pane)
        .find(|p| *p != p1 && *p != p2)
        .unwrap();
    step(
        &c,
        3,
        Intent::Park {
            pane: p3,
            reason: ParkReason::User,
        },
    );
    let first_tab = doc.tabs[0].id;
    step(&c, 4, Intent::NewTab(Launch::default()));
    let doc = step(
        &c,
        5,
        Intent::RenameTab {
            tab: first_tab,
            name: Some("logs".into()),
        },
    );
    out(&td, p1, "\x1b]2;editor\x07");

    // Asked from another connection, which is attached to nothing.
    let o = td.connect();
    eventually("the title in the tree", || {
        let (t, _) = tree(&o, false);
        t.iter()
            .flat_map(|s| s.tabs.iter().flat_map(|t| t.panes.iter()))
            .any(|p| p.pane == p1 && p.title == "editor")
    });
    let (sessions, truncated) = tree(&o, false);
    assert!(!truncated);
    let s = sessions.iter().find(|s| s.info.id == sid).unwrap();
    // The `ls` entry, as `ListSessions` gives it.
    let entry = list(&o).into_iter().find(|i| i.id == sid).unwrap();
    assert_eq!(
        (&s.info.name, s.info.tabs, s.info.panes, s.info.clients),
        (&entry.name, entry.tabs, entry.panes, entry.clients)
    );
    assert_eq!((s.info.tabs, s.info.panes, s.info.clients), (2, 4, 1));
    // Tabs in order, with their names and the active one; panes in tree
    // order; the focused pane of each tab; the tray as parked.
    assert_eq!(
        s.tabs.iter().map(|t| t.tab).collect::<Vec<TabId>>(),
        doc.tabs.iter().map(|t| t.id).collect::<Vec<_>>()
    );
    for (t, d) in s.tabs.iter().zip(&doc.tabs) {
        assert_eq!(ids(&t.panes), d.root.panes());
        assert_eq!(t.active, d.id == doc.active_tab);
        assert_eq!(t.name, d.name);
        for p in &t.panes {
            assert_eq!(p.focused, p.pane == d.focused, "{p:?}");
            assert!(p.cols > 0 && p.rows > 0, "{p:?}");
            assert!(!p.exited);
        }
    }
    assert_eq!(ids(&s.tabs[0].panes), [p1, p2]);
    assert_eq!(s.tabs[0].name.as_deref(), Some("logs"));
    assert!(!s.tabs[0].active && s.tabs[1].active);
    assert_eq!(s.tabs[1].panes.len(), 1);
    assert_eq!(ids(&s.parked), [p3]);
    assert!(!s.parked[0].focused);
    // The pane's facts: its title, its folder.
    let first = &s.tabs[0].panes[0];
    assert_eq!(first.title, "editor");
    assert_eq!(first.cwd.as_deref(), Some("/tmp"));
}

#[test]
fn tree_of_a_guest_holds_only_its_scope() {
    let (td, _) = daemon();
    let owner = td.connect();
    let (shared, _) = session(&owner, "shared", Launch::default());
    let owner2 = td.connect();
    let (private, _) = session(&owner2, "private", Launch::default());
    let guest = td.connect_guest(ClientKind::Test, Role::ReadOnly, &["shared"]);
    // Dormant sessions are never a guest's, even when it asks.
    let (sessions, truncated) = tree(&guest, true);
    assert!(!truncated);
    assert_eq!(
        sessions.iter().map(|s| s.info.id).collect::<Vec<_>>(),
        [shared]
    );
    // The owner sees both.
    let (all, _) = tree(&td.connect(), true);
    let mut got: Vec<SessionId> = all.iter().map(|s| s.info.id).collect();
    got.sort();
    let mut want = vec![shared, private];
    want.sort();
    assert_eq!(got, want);
}

/// Over the cap the dormant sessions go first, then every folder and
/// program name, then whole sessions from the end.
#[test]
fn tree_is_truncated_dormant_first() {
    let make = |id: u64, dormant: bool| TreeSession {
        info: SessionInfo {
            id: SessionId(id),
            name: format!("s{id}"),
            tabs: 1,
            panes: 4,
            cols: 80,
            rows: 24,
            policy: crabitty_session_proto::intent::SizePolicy::Smallest,
            clients: 0,
            created_ms: 1,
            last_attached_ms: None,
            dormant,
            tmux: false,
            last_active_ms: None,
            running: false,
        },
        tabs: vec![TreeTab {
            tab: TabId(id),
            name: None,
            active: true,
            panes: (0..4)
                .map(|p| TreePane {
                    pane: PaneId(id * 10 + p),
                    title: "t".repeat(10),
                    cwd: Some("c".repeat(200)),
                    program: "p".repeat(60),
                    cols: 80,
                    rows: 24,
                    focused: p == 0,
                    running: Some(false),
                    exited: false,
                    command_since_ms: None,
                })
                .collect(),
        }],
        parked: Vec::new(),
    };
    let all = vec![make(1, false), make(2, false), make(3, true)];
    let len = |s: &[TreeSession]| crabitty_session_proto::overview::tree_body_len(s, true);
    let whole = len(&all);
    // It fits: nothing is left out.
    let (got, cut) = fit(all.clone(), whole);
    assert!(!cut);
    assert_eq!(got, all);
    // One byte less: the dormant session goes, the live ones stay whole.
    let (got, cut) = fit(all.clone(), whole - 1);
    assert!(cut);
    assert_eq!(got, all[..2]);
    // Less than the two live ones: their folders and programs go.
    let live = len(&all[..2]);
    let (got, cut) = fit(all.clone(), live - 1);
    assert!(cut);
    assert_eq!(got.len(), 2);
    for s in &got {
        for t in &s.tabs {
            for p in &t.panes {
                assert_eq!((p.cwd.as_deref(), p.program.as_str()), (None, ""));
                assert_eq!(p.title, "t".repeat(10), "titles stay");
            }
        }
    }
    // Less than one bare session's room for two: the last goes.
    let bare = len(&got[..1]);
    let (got, cut) = fit(all, bare + 5);
    assert!(cut);
    assert_eq!(
        got.iter().map(|s| s.info.id).collect::<Vec<_>>(),
        [SessionId(1)]
    );
}

// --------------------------------------------------------------- the peek

#[test]
fn peek_returns_the_visible_screen_with_colours() {
    let (td, _) = daemon();
    let c = td.connect();
    let (sid, doc) = session(&c, "peek", Launch::default());
    let p = doc.tabs[0].focused;
    let line = "\x1b[31mred words\x1b[0m and plain\r\n";
    // More than a screen, so that there would be scrollback to send.
    for i in 0..40 {
        out(&td, p, &format!("line {i}\r\n"));
    }
    out(&td, p, line);
    shown(&td, p, "red words");
    let (instance, cols, rows_n, container) = peek(&td.connect(), sid, p).unwrap();
    let h = td.handle().panes().get(p).unwrap();
    assert_eq!(instance, h.instance());
    assert_eq!((cols, rows_n), h.size());
    let t = screen(&container);
    let text = rows(&t);
    let at = text
        .iter()
        .position(|r| r.contains("red words"))
        .unwrap_or_else(|| panic!("{text:?}"));
    let row = t.grid().active_row(u16::try_from(at).unwrap()).unwrap();
    let red = row
        .cells()
        .find(|c| !c.cell().is_empty())
        .map(|c| *c.style())
        .unwrap();
    assert_eq!(red.fg, Color::Palette(1));
    // The visible screen only: no history row was sent.
    let d = crabitty_session_proto::snapshot::decode(&container, &Limits::default()).unwrap();
    assert!(
        !rows(&t).iter().any(|r| r.contains("line 0")),
        "a history row in the preview"
    );
    assert_eq!(d.state.primary.history.len(), 0);
}

#[test]
fn peek_of_a_parked_pane_works() {
    let (td, _) = daemon();
    let c = td.connect();
    let (sid, doc) = session(&c, "parked", Launch::default());
    let p1 = doc.tabs[0].focused;
    let doc = step(
        &c,
        1,
        Intent::Split {
            pane: p1,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    );
    let p2 = doc.panes.iter().map(|f| f.pane).find(|p| *p != p1).unwrap();
    out(&td, p2, "made in the second pane\r\n");
    shown(&td, p2, "made in the second pane");
    let doc = step(
        &c,
        2,
        Intent::Park {
            pane: p2,
            reason: ParkReason::User,
        },
    );
    assert_eq!(doc.tray[0].pane, p2);
    let (_, _, _, container) = peek(&td.connect(), sid, p2).unwrap();
    assert!(
        rows(&screen(&container))
            .iter()
            .any(|r| r.contains("made in the second pane"))
    );
}

#[test]
fn peek_outside_the_session_is_not_found() {
    let (td, _) = daemon();
    let a = td.connect();
    let (s1, d1) = session(&a, "one", Launch::default());
    let b = td.connect();
    let (s2, d2) = session(&b, "two", Launch::default());
    let (p1, p2) = (d1.tabs[0].focused, d2.tabs[0].focused);
    let o = td.connect();
    let not_found = |r: Peeked, pane: PaneId| {
        assert_eq!(
            r.expect_err("a refusal"),
            (
                ErrorCode::NotFound,
                NO_SUCH_PANE.to_owned(),
                ErrorAbout::Pane(pane)
            )
        );
    };
    // A pane of another session, a session that does not exist, a pane
    // that does not exist.
    not_found(peek(&o, s1, p2), p2);
    not_found(peek(&o, SessionId(u64::MAX), p1), p1);
    not_found(peek(&o, s1, PaneId(u64::MAX)), PaneId(u64::MAX));
    assert!(peek(&o, s1, p1).is_ok());
    // A guest: a session outside its scope answers as one that does not
    // exist, with the same text.
    let guest = td.connect_guest(ClientKind::Test, Role::ReadOnly, &["one"]);
    assert!(peek(&guest, s1, p1).is_ok());
    not_found(peek(&guest, s2, p2), p2);
    not_found(peek(&guest, s1, p2), p2);
}

#[test]
fn peek_does_not_attach_or_touch_the_roster() {
    let (td, log) = daemon();
    let a = td.connect();
    let (sid, doc) = session(&a, "quiet", Launch::default());
    let p = doc.tabs[0].focused;
    let before = list(&td.connect())
        .into_iter()
        .find(|i| i.id == sid)
        .unwrap();
    // The attached client has heard everything there is by now.
    let _ = a.drain(QUIET);
    let records = log.0.lock().unwrap().len();
    let o = td.connect();
    for _ in 0..3 {
        assert!(peek(&o, sid, p).is_ok());
        let (_, _) = tree(&o, false);
    }
    // The attached client is told nothing: no roster, no document, no
    // stream change.
    let heard: Vec<_> = a
        .drain(QUIET)
        .into_iter()
        .filter(|e| {
            !matches!(
                e,
                TestEvent::Msg(crabitty_session_proto::Message::Control(
                    ControlMsg::Pong { .. }
                ))
            )
        })
        .collect();
    assert!(heard.is_empty(), "{heard:?}");
    // The session has the one client it had, and its attach time and last
    // activity did not move.
    let after = list(&td.connect())
        .into_iter()
        .find(|i| i.id == sid)
        .unwrap();
    assert_eq!(after.clients, 1);
    assert_eq!(after.last_attached_ms, before.last_attached_ms);
    // (The list turns the panes' monotonic clocks into wall-clock time
    // when it is built, so two lists of an idle session may differ by the
    // rounding of that conversion; output or input would move it by far
    // more.)
    let moved = after
        .last_active_ms
        .zip(before.last_active_ms)
        .map(|(a, b)| a.abs_diff(b));
    assert!(moved.is_some_and(|d| d <= 5), "{moved:?}");
    // The peeking connection holds no attachment: input from it goes
    // nowhere.
    assert!(o.input(p, b"x").is_err());
    // The owner's peeks write nothing to the access log.
    assert_eq!(log.0.lock().unwrap().len(), records);
}

// ---------------------------------------------------------- who may ask

#[test]
fn control_attachments_cannot_tree_or_peek() {
    let (td, _) = daemon();
    let a = td.connect();
    let (sid, doc) = session(&a, "ctl", Launch::default());
    let p = doc.tabs[0].focused;
    let c = td.connect();
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("ctl".into()),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: "a test".into(),
    });
    c.expect("ControlOpened", |m| {
        matches!(m, ControlMsg::ControlOpened { .. })
    });
    for m in [
        ControlMsg::TreeRequest { dormant: false },
        ControlMsg::PanePeek {
            call: 1,
            session: sid,
            pane: p,
        },
    ] {
        c.send(m.clone());
        match c.expect("the refusal", |m| {
            matches!(
                m,
                ControlMsg::Error { .. }
                    | ControlMsg::SessionTree { .. }
                    | ControlMsg::PanePeeked { .. }
            )
        }) {
            ControlMsg::Error { code, message, .. } => {
                assert_eq!(code, ErrorCode::Forbidden, "{m:?}");
                assert_eq!(message, crate::conn::CONTROL_REFUSED, "{m:?}");
            }
            other => panic!("{m:?} was answered {other:?}"),
        }
    }
}

#[test]
fn guest_peeks_are_in_the_access_log() {
    let (td, log) = daemon();
    let owner = td.connect();
    let (sid, doc) = session(&owner, "shared", Launch::default());
    let p1 = doc.tabs[0].focused;
    let doc = step(
        &owner,
        1,
        Intent::Split {
            pane: p1,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    );
    let p2 = doc.panes.iter().map(|f| f.pane).find(|p| *p != p1).unwrap();
    let guest = td.connect_guest(ClientKind::Test, Role::ReadOnly, &["shared"]);
    // A preview refreshes once a second: one record for the pane.
    for _ in 0..5 {
        assert!(peek(&guest, sid, p1).is_ok());
    }
    // Another pane is another record.
    assert!(peek(&guest, sid, p2).is_ok());
    // A refused peek writes no peek record.
    assert!(peek(&guest, SessionId(u64::MAX), p1).is_err());
    let peeks = log.of(AccessAction::Peek);
    assert_eq!(peeks.len(), 2, "{peeks:?}");
    for (r, p) in peeks.iter().zip([p1, p2]) {
        assert_eq!(r.session, Some(sid));
        assert_eq!(r.transport, PeerKind::Shared);
        assert!(r.uid.is_some());
        assert_eq!(
            r.detail.as_deref(),
            Some(format!("guest: pane {}", p.0).as_str())
        );
    }
    // A peek is not an attachment: no attach record for the guest.
    assert!(
        log.of(AccessAction::Attach)
            .iter()
            .all(|r| r.transport != PeerKind::Shared)
    );
}

#[test]
fn a_guest_peek_is_logged_again_after_a_minute() {
    let t0 = std::time::Instant::now();
    let mut l = PeekLog::default();
    let (c, p) = (ConnId(1), PaneId(5));
    assert!(l.due(c, p, t0));
    assert!(!l.due(c, p, t0 + Duration::from_secs(59)));
    // Another connection, another pane: their own first records.
    assert!(l.due(ConnId(2), p, t0));
    assert!(l.due(c, PaneId(6), t0));
    assert!(l.due(c, p, t0 + PEEK_LOG_EVERY));
    // What is older than a minute is forgotten.
    assert!(!l.due(c, p, t0 + PEEK_LOG_EVERY + Duration::from_secs(1)));
    assert!(l.due(c, p, t0 + 3 * PEEK_LOG_EVERY));
}
