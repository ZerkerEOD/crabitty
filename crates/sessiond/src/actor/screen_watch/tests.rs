//! The screen stream through the daemon: frames after a change and none
//! while nothing changes, the newest screen for a reader that fell behind,
//! the end of a pane told by its cause, several sessions in one watch,
//! the limits, a guest's scope, and the access log and the clients' list
//! of controlling programs. Scripted panes, in-process connections (the
//! reader's rate and tables are tested in `conn.rs`), a private root per
//! test.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_session_proto::automation::{ScreenEnd, ScreenPart, WatchTarget};
use crabitty_session_proto::control::{ControlInfo, Rights};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{Area, ClientKind, ControlMsg, ErrorCode, Role, SessionTarget};

use crate::actor::Ports;
use crate::limits::DaemonLimits;
use crate::msg::{AccessAction, AccessRecord, LaunchFacts, Persist};
use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params};

/// Long enough for a frame that would come to come.
const QUIET: Duration = Duration::from_millis(400);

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

fn daemon_with(toml: &str, limits: Option<DaemonLimits>) -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: toml.into(),
        limits,
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

fn daemon() -> (TestDaemon, Arc<Log>) {
    daemon_with("", None)
}

/// A session nobody is attached to, of `rows` rows: its id and first pane.
fn detached(td: &TestDaemon, name: &str, rows: u16) -> (SessionId, PaneId) {
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols: 40, rows }),
        attach: None,
    });
    let sid = match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    };
    let p = *td.scripts().started().last().unwrap();
    (sid, p)
}

fn watch(c: &TestConn, id: u32, panes: &[(SessionId, PaneId)], history: u16, interval_ms: u32) {
    c.send(ControlMsg::ScreenWatch {
        watch: id,
        panes: panes
            .iter()
            .map(|(session, pane)| WatchTarget {
                session: *session,
                pane: *pane,
            })
            .collect(),
        styled: true,
        history,
        interval_ms,
    });
}

/// The next frame of `pane`: its number and screen.
fn frame(c: &TestConn, pane: PaneId) -> (u64, ScreenPart) {
    match c.expect("ScreenFrame", |m| {
        matches!(m, ControlMsg::ScreenFrame { pane: p, .. } if *p == pane)
            || matches!(m, ControlMsg::Error { .. })
    }) {
        ControlMsg::ScreenFrame { seq, part, .. } => (seq, part),
        other => panic!("{other:?}"),
    }
}

fn ack(c: &TestConn, id: u32, pane: PaneId, seq: u64) {
    c.send(ControlMsg::ScreenAck {
        watch: id,
        pane,
        seq,
    });
}

fn text(part: &ScreenPart) -> String {
    part.rows
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The frames and ends that came while nothing came for [`QUIET`].
fn quiet(c: &TestConn) -> Vec<ControlMsg> {
    c.drain(QUIET)
        .into_iter()
        .filter_map(|e| match e {
            TestEvent::Msg(crabitty_session_proto::Message::Control(
                m @ (ControlMsg::ScreenFrame { .. } | ControlMsg::ScreenGone { .. }),
            )) => Some(m),
            _ => None,
        })
        .collect()
}

fn gone(c: &TestConn, pane: PaneId) -> ScreenEnd {
    match c.expect(
        "ScreenGone",
        |m| matches!(m, ControlMsg::ScreenGone { pane: p, .. } if *p == pane),
    ) {
        ControlMsg::ScreenGone { reason, .. } => reason,
        _ => unreachable!(),
    }
}

fn error_code(c: &TestConn) -> ErrorCode {
    match c.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
        ControlMsg::Error { code, .. } => code,
        _ => unreachable!(),
    }
}

#[test]
fn a_frame_comes_after_a_change_and_none_while_nothing_changes() {
    let (td, _) = daemon();
    let (sid, p) = detached(&td, "work", 5);
    for i in 0..12 {
        td.scripts()
            .output(p, format!("\x1b[31mline {i}\x1b[m\r\n").as_bytes());
    }
    let c = td.connect_as(
        ClientKind::Ctl,
        crabitty_session_proto::features::OFFERED,
        Role::ReadWrite,
    );
    watch(&c, 1, &[(sid, p)], 4, 50);
    // The first frame at once, with the history asked for.
    let (seq, part) = frame(&c, p);
    assert_eq!(seq, 1);
    assert!(text(&part).contains("line 11"), "{part:?}");
    assert_eq!(part.history.len(), 4, "{:?}", part.history);
    assert_eq!(part.history[3].text, "line 7");
    assert_eq!(part.size, (40, 5));
    assert!(!part.alt_screen);
    // With colours, a reset at the end of every row.
    let red = part.rows.iter().find(|r| r.text == "line 11").unwrap();
    assert!(red.ansi.as_deref().unwrap().contains("31"), "{red:?}");
    assert!(
        part.rows
            .iter()
            .all(|r| r.ansi.as_deref().is_some_and(|a| a.ends_with("\x1b[m")))
    );
    ack(&c, 1, p, seq);
    // Nothing changes: nothing comes.
    assert!(quiet(&c).is_empty());
    // A change: the next frame, without history.
    td.scripts().output(p, b"hello\r\n");
    let (seq, part) = frame(&c, p);
    assert_eq!(seq, 2);
    assert!(text(&part).contains("hello"), "{part:?}");
    assert!(part.history.is_empty());
    ack(&c, 1, p, seq);
    assert!(quiet(&c).is_empty());
    // Modes the program sets come with the screen.
    td.scripts()
        .output(p, b"\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?25l");
    let (seq, part) = frame(&c, p);
    assert_eq!(seq, 3);
    assert!(part.modes.app_cursor && part.modes.bracketed_paste);
    assert!(!part.modes.cursor_visible);
    assert_eq!(
        part.modes.mouse,
        crabitty_session_proto::automation::MouseMode::Button
    );
}

/// The pump counts output after the engine parsed it, so a frame read in
/// between already shows what the count announces: the look the count
/// brings finds the same screen and sends nothing (a program that drives
/// sessions got a second, identical frame).
#[test]
fn output_counted_after_the_frame_that_showed_it_sends_no_second_frame() {
    let (td, _) = daemon();
    let (sid, p) = detached(&td, "work", 5);
    let c = td.connect_as(
        ClientKind::Ctl,
        crabitty_session_proto::features::OFFERED,
        Role::ReadWrite,
    );
    watch(&c, 1, &[(sid, p)], 0, 50);
    let (seq, _) = frame(&c, p);
    ack(&c, 1, p, seq);
    // The count comes late, for output the frame already showed.
    td.handle().panes().get(p).unwrap().test_count_output();
    td.handle().nudge();
    assert_eq!(quiet(&c), Vec::new());
    // A real change still sends the next frame.
    td.scripts().output(p, b"later\r\n");
    let (seq, part) = frame(&c, p);
    assert_eq!(seq, 2);
    assert!(text(&part).contains("later"), "{part:?}");
}

#[test]
fn a_reader_that_falls_behind_gets_the_newest_screen_and_not_the_ones_between() {
    let (td, _) = daemon();
    let (sid, p) = detached(&td, "work", 5);
    let c = td.connect();
    watch(&c, 7, &[(sid, p)], 0, 50);
    // Two frames go out without an acknowledgement.
    let (one, _) = frame(&c, p);
    td.scripts().output(p, b"first\r\n");
    let (two, part) = frame(&c, p);
    assert_eq!((one, two), (1, 2));
    assert!(text(&part).contains("first"));
    // Then the screen changes again and again: nothing more comes.
    for i in 0..5 {
        td.scripts().output(p, format!("change {i}\r\n").as_bytes());
        std::thread::sleep(Duration::from_millis(80));
    }
    assert!(quiet(&c).is_empty());
    // One acknowledgement makes room for one frame: the newest screen.
    ack(&c, 7, p, two);
    let (three, part) = frame(&c, p);
    assert_eq!(three, 3);
    assert!(text(&part).contains("change 4"), "{part:?}");
    // And nothing after it: the screens in between were never sent.
    assert!(quiet(&c).is_empty());
    // An acknowledgement past the last frame acknowledges what was sent
    // and no more: two frames go, and a third change waits.
    ack(&c, 7, p, 99);
    for (i, want) in [(0, 4), (1, 5)] {
        td.scripts().output(p, format!("later {i}\r\n").as_bytes());
        assert_eq!(frame(&c, p).0, want);
    }
    td.scripts().output(p, b"later again\r\n");
    assert!(quiet(&c).is_empty(), "two frames wait");
}

#[test]
fn a_stalled_watcher_does_not_hold_up_the_pane() {
    let (td, _) = daemon();
    let (sid, p) = detached(&td, "work", 5);
    let c = td.connect();
    watch(&c, 1, &[(sid, p)], 0, 50);
    let _ = frame(&c, p);
    // The watcher never acknowledges. The pane's output goes on and its
    // screen is the newest, as a peek shows.
    let started = std::time::Instant::now();
    for i in 0..2000 {
        td.scripts().output(p, format!("row {i}\r\n").as_bytes());
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    crate::testing::eventually("the last row on the screen", || {
        td.handle().panes().get(p).is_some_and(|h| {
            let pane = h.pane();
            let t = pane.lock();
            super::screen_part(&t, false, 0)
                .0
                .rows
                .iter()
                .any(|r| r.text == "row 1999")
        })
    });
    // At most two frames went out in all.
    let frames = quiet(&c)
        .into_iter()
        .filter(|m| matches!(m, ControlMsg::ScreenFrame { .. }))
        .count();
    assert!(frames <= 1, "{frames} frames after the first");
}

#[test]
fn exit_close_and_session_end_each_say_so() {
    let (td, _) = daemon_with("shell.on_exit = \"hold\"\n", None);
    let (s1, held) = detached(&td, "held", 5);
    let (s2, ends) = detached(&td, "ends", 5);
    // A session with two panes, one of which is closed.
    let owner = td.connect();
    owner.send(ControlMsg::NewSession {
        name: Some("split".into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let (s3, p1) = match owner.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        _ => unreachable!(),
    };
    owner.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: Intent::Split {
            pane: p1,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    });
    owner.expect("the split", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                outcome: IntentOutcome::Applied { .. },
                ..
            }
        )
    });
    let p2 = *td.scripts().started().last().unwrap();
    let c = td.connect();
    watch(&c, 1, &[(s1, held), (s2, ends), (s3, p1), (s3, p2)], 0, 50);
    for p in [held, ends, p1, p2] {
        let (seq, _) = frame(&c, p);
        ack(&c, 1, p, seq);
    }
    // The program ends, printing on its way out: the last screen, then
    // how it ended. A held pane sends nothing after.
    td.scripts().output(held, b"bye\r\n");
    td.scripts().exit(held, 3);
    let last = c.expect("the last frame or the end", |m| {
        matches!(m, ControlMsg::ScreenFrame { pane, .. } | ControlMsg::ScreenGone { pane, .. } if *pane == held)
    });
    if let ControlMsg::ScreenFrame { part, .. } = &last {
        assert!(text(part).contains("bye"), "{part:?}");
        assert_eq!(
            gone(&c, held),
            ScreenEnd::Exited {
                exit: Some(crabitty_session_proto::layout::ExitDoc {
                    code: Some(3),
                    signal: None
                })
            }
        );
    } else {
        panic!("no last frame before the end: {last:?}");
    }
    assert!(quiet(&c).is_empty());
    // A pane closed.
    owner.send(ControlMsg::Intent {
        id: 2,
        rev: 0,
        intent: Intent::ClosePane {
            pane: p2,
            confirmed: true,
        },
    });
    assert_eq!(gone(&c, p2), ScreenEnd::Closed);
    // A session ended.
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Id(s2),
    });
    assert_eq!(gone(&c, ends), ScreenEnd::SessionEnded);
    // The held pane ends when its session does.
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Id(s1),
    });
    assert_eq!(gone(&c, held), ScreenEnd::SessionEnded);
    // The other pane goes on.
    td.scripts().output(p1, b"still here\r\n");
    assert!(text(&frame(&c, p1).1).contains("still here"));
}

#[test]
fn two_sessions_in_one_watch_and_an_unwatch() {
    let (td, _) = daemon();
    let (s1, a) = detached(&td, "one", 5);
    let (s2, b) = detached(&td, "two", 5);
    let c = td.connect();
    watch(&c, 1, &[(s1, a)], 0, 50);
    // A second watch message with the same id adds a pane.
    watch(&c, 1, &[(s2, b), (s1, a)], 0, 50);
    for p in [a, b] {
        let (seq, _) = frame(&c, p);
        ack(&c, 1, p, seq);
    }
    // The pane named again is not sent again.
    assert!(quiet(&c).is_empty());
    td.scripts().output(a, b"in one\r\n");
    td.scripts().output(b, b"in two\r\n");
    let (sa, fa) = frame(&c, a);
    let (sb, fb) = frame(&c, b);
    assert!(text(&fa).contains("in one") && text(&fb).contains("in two"));
    ack(&c, 1, a, sa);
    ack(&c, 1, b, sb);
    c.send(ControlMsg::ScreenUnwatch {
        watch: 1,
        panes: vec![a],
    });
    td.scripts().output(a, b"again one\r\n");
    td.scripts().output(b, b"again two\r\n");
    let got = quiet(&c);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(matches!(got[0], ControlMsg::ScreenFrame { pane, .. } if pane == b));
    // An unwatch of every pane of the watch.
    c.send(ControlMsg::ScreenUnwatch {
        watch: 1,
        panes: Vec::new(),
    });
    td.scripts().output(b, b"nobody looks\r\n");
    assert!(quiet(&c).is_empty());
}

#[test]
fn the_limits_refuse_a_watch_whole() {
    let limits = DaemonLimits {
        screen_watchers: 1,
        screen_watch_panes: 2,
        ..DaemonLimits::default()
    };
    let (td, log) = daemon_with("", Some(limits));
    let (s, a) = detached(&td, "one", 5);
    let (s2, b) = detached(&td, "two", 5);
    let (s3, x) = detached(&td, "three", 5);
    let first = td.connect();
    watch(&first, 1, &[(s, a), (s2, b)], 0, 50);
    let _ = frame(&first, a);
    let _ = frame(&first, b);
    // A third pane on the same connection: refused, nothing added.
    watch(&first, 2, &[(s3, x)], 0, 50);
    assert_eq!(error_code(&first), ErrorCode::Limit);
    // A second connection: refused.
    let second = td.connect();
    watch(&second, 1, &[(s3, x)], 0, 50);
    assert_eq!(error_code(&second), ErrorCode::Limit);
    assert_eq!(log.of(AccessAction::Refused).len(), 2);
    // Once the first one goes, the second one may.
    first.close();
    watch(&second, 1, &[(s3, x)], 0, 50);
    let (seq, _) = frame(&second, x);
    assert_eq!(seq, 1);
    // An interval out of range is refused as it is.
    watch(&second, 3, &[(s3, x)], 0, 49);
    assert_eq!(error_code(&second), ErrorCode::Invalid);
}

#[test]
fn a_read_only_guest_watches_inside_its_scope_only() {
    let (td, _) = daemon();
    let (shared, p) = detached(&td, "shared", 5);
    let (private, q) = detached(&td, "private", 5);
    let guest = td.connect_guest(ClientKind::Ctl, Role::ReadOnly, &["shared"]);
    watch(
        &guest,
        1,
        &[(shared, p), (private, q), (shared, PaneId(u64::MAX))],
        0,
        50,
    );
    // Outside the scope and a pane that does not exist read the same,
    // and are told at once, before the first frame.
    assert_eq!(gone(&guest, q), ScreenEnd::Forbidden);
    // (The last number: ids are counted up for the whole process, and a
    // small fixed one can be a real pane's.)
    assert_eq!(gone(&guest, PaneId(u64::MAX)), ScreenEnd::Forbidden);
    let (seq, _) = frame(&guest, p);
    assert_eq!(seq, 1);
    // A pane of a session named with another session's id: the same.
    watch(&guest, 2, &[(shared, q)], 0, 50);
    assert_eq!(gone(&guest, q), ScreenEnd::Forbidden);
    // History is a read of its own; a read-only account may read it.
    watch(&guest, 3, &[(shared, p)], 10, 50);
    let (seq, _) = frame(&guest, p);
    assert_eq!(seq, 1);
}

#[test]
fn the_owners_settings_decide_as_for_a_control_attachment() {
    let (td, _) = daemon_with(
        "sessiond.control.default_rights = [\"read_screen\"]\n",
        None,
    );
    let (s, p) = detached(&td, "work", 5);
    let c = td.connect();
    watch(&c, 1, &[(s, p)], 10, 50);
    assert_eq!(error_code(&c), ErrorCode::Forbidden);
    watch(&c, 1, &[(s, p)], 0, 50);
    assert_eq!(frame(&c, p).0, 1);
    let (td, _) = daemon_with("sessiond.control.enabled = false\n", None);
    let (s, p) = detached(&td, "work", 5);
    let c = td.connect();
    watch(&c, 1, &[(s, p)], 0, 50);
    assert_eq!(error_code(&c), ErrorCode::Forbidden);
}

fn notices(events: &[TestEvent]) -> Vec<Vec<ControlInfo>> {
    events
        .iter()
        .filter_map(|e| match e {
            TestEvent::Msg(crabitty_session_proto::Message::Control(
                ControlMsg::ControlNotice { controls, .. },
            )) => Some(controls.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn the_access_log_and_the_notice_once_per_watched_session() {
    let (td, log) = daemon();
    let owner = td.connect();
    owner.send(ControlMsg::NewSession {
        name: Some("work".into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let (work, p1) = match owner.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        _ => unreachable!(),
    };
    owner.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: Intent::Split {
            pane: p1,
            axis: Axis::Vertical,
            launch: Launch::default(),
        },
    });
    owner.expect("the split", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                outcome: IntentOutcome::Applied { .. },
                ..
            }
        )
    });
    let p2 = *td.scripts().started().last().unwrap();
    let (other, q) = detached(&td, "other", 5);
    let _ = owner.drain(QUIET);
    let c = td.connect();
    watch(&c, 1, &[(work, p1), (work, p2), (other, q)], 10, 50);
    for p in [p1, p2, q] {
        let (seq, _) = frame(&c, p);
        ack(&c, 1, p, seq);
    }
    let opened = log.of(AccessAction::ControlOpen);
    assert_eq!(opened.len(), 2, "{opened:?}");
    let mut sessions: Vec<_> = opened.iter().filter_map(|r| r.session).collect();
    sessions.sort();
    assert_eq!(sessions, [work, other]);
    let rights = opened[0].control.as_ref().unwrap().rights.clone();
    assert_eq!(rights.as_deref(), Some("read_screen,read_history"));
    // The attached client hears of the stream once, as a program that reads.
    let seen = notices(&owner.drain(QUIET));
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].len(), 1);
    assert!(seen[0][0].label.ends_with(" stream"), "{:?}", seen[0][0]);
    assert_eq!(seen[0][0].rights, Rights(Rights::READS));
    // Frames add neither records nor notices.
    for i in 0..3 {
        td.scripts().output(p1, format!("frame {i}\r\n").as_bytes());
        let (seq, _) = frame(&c, p1);
        ack(&c, 1, p1, seq);
    }
    assert!(notices(&owner.drain(QUIET)).is_empty());
    assert_eq!(log.of(AccessAction::ControlOpen).len(), 2);
    assert!(log.of(AccessAction::ControlCapture).is_empty());
    // One of the two panes of the session goes: the watch of the session
    // holds.
    c.send(ControlMsg::ScreenUnwatch {
        watch: 1,
        panes: vec![p1],
    });
    assert!(notices(&owner.drain(QUIET)).is_empty());
    assert!(log.of(AccessAction::ControlClose).is_empty());
    // The connection goes: each session's entry closes once, and the
    // client hears the list without it.
    c.close();
    let seen = notices(&owner.drain(QUIET));
    assert_eq!(seen, [Vec::<ControlInfo>::new()]);
    let closed = log.of(AccessAction::ControlClose);
    assert_eq!(closed.len(), 2, "{closed:?}");
    let ids: Vec<u64> = opened
        .iter()
        .map(|r| r.control.as_ref().unwrap().control)
        .collect();
    for r in &closed {
        assert!(ids.contains(&r.control.as_ref().unwrap().control), "{r:?}");
    }
}
