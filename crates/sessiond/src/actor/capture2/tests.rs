//! `PaneCapture2` and `PaneInput` through the daemon: colours, modes and
//! history of a capture, keys typed for the pane's keyboard modes, a
//! bracketed paste, the write budget, the access log, and what a peer from
//! another account may do. Scripted panes, in-process connections, a
//! private root per test.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crabitty_session_proto::automation::{
    CaptureWhat2, InputItem, Key, KeyMods, KeyPress, ScreenPart,
};
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Role, SessionTarget};

use crate::actor::Ports;
use crate::msg::{AccessAction, AccessRecord, Handed, LaunchFacts, Persist};
use crate::testing::{TestConn, TestDaemon, TestOptions, attach_params, eventually};

/// An access log in memory that takes every record.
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
    fn access_try(&self, r: AccessRecord) -> Handed {
        self.0.lock().unwrap().push(r);
        Handed::Taken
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

/// A session named `name` with `c` attached: its first pane.
fn session(c: &TestConn, name: &str) -> PaneId {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { panes, .. } => panes[0].pane,
        other => panic!("{other:?}"),
    }
}

/// Opens a control attachment on `name` from `c` with `want`: the rights
/// granted.
fn open(c: &TestConn, name: &str, want: u8) -> Result<Rights, String> {
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name(name.into()),
        token: None,
        want: Rights(want),
        label: "a test".into(),
    });
    match c.expect("the answer to the open", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::ControlOpened { rights, .. } => Ok(rights),
        ControlMsg::Error { message, .. } => Err(message),
        _ => unreachable!(),
    }
}

fn next_call() -> u32 {
    static CALL: AtomicU32 = AtomicU32::new(1);
    CALL.fetch_add(1, Ordering::Relaxed)
}

fn capture(
    c: &TestConn,
    pane: PaneId,
    what: CaptureWhat2,
    styled: bool,
) -> Result<ScreenPart, (Refusal, String)> {
    let call = next_call();
    c.send(ControlMsg::PaneCapture2 {
        call,
        pane,
        what,
        max_rows: 0,
        max_bytes: 0,
        styled,
    });
    match c.expect("the answer to the capture", |m| {
        matches!(m,
            ControlMsg::PaneCaptured2 { call: n, .. }
            | ControlMsg::CallError { call: n, .. } if *n == call)
    }) {
        ControlMsg::PaneCaptured2 { part, .. } => Ok(part),
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        _ => unreachable!(),
    }
}

fn input(
    c: &TestConn,
    pane: PaneId,
    items: Vec<InputItem>,
) -> Result<(u32, Vec<bool>), (Refusal, String)> {
    let call = next_call();
    c.send(ControlMsg::PaneInput { call, pane, items });
    match c.expect("the answer to the input", |m| {
        matches!(m,
            ControlMsg::PaneInputDone { call: n, .. }
            | ControlMsg::CallError { call: n, .. } if *n == call)
    }) {
        ControlMsg::PaneInputDone { written, lossy, .. } => Ok((written, lossy)),
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        _ => unreachable!(),
    }
}

fn key(key: Key, mods: u8) -> InputItem {
    InputItem::Key(KeyPress {
        key,
        mods: KeyMods(mods),
    })
}

/// Waits until the pane's engine took `check`.
fn engine(td: &TestDaemon, p: PaneId, check: impl Fn(&crabitty_vt_core::Terminal) -> bool) {
    eventually("the pane's engine", || {
        td.handle()
            .panes()
            .get(p)
            .is_some_and(|h| check(&h.pane().lock()))
    });
}

#[test]
fn a_capture_has_colours_modes_and_history_when_asked() {
    let (td, log) = daemon();
    let owner = td.connect();
    let p = session(&owner, "work");
    let mut out = String::new();
    for i in 1..=30 {
        out.push_str(&format!("line {i}\r\n"));
    }
    out.push_str("\x1b[31mred\x1b[m\x1b[?1h\x1b[?2004h\x1b[?25l");
    td.scripts().output(p, out.as_bytes());
    engine(&td, p, |t| t.input_modes().bracketed_paste);
    let c = td.connect();
    open(&c, "work", Rights::READ_SCREEN | Rights::READ_HISTORY).unwrap();
    let part = capture(&c, p, CaptureWhat2::Screen, true).unwrap();
    assert_eq!(part.rows.len(), 24);
    let last = part.rows.iter().rfind(|r| !r.text.is_empty()).unwrap();
    assert_eq!(last.text, "red");
    assert!(
        last.ansi.as_deref().unwrap().starts_with("\x1b[0;31mred"),
        "{last:?}"
    );
    assert!(part.modes.app_cursor && part.modes.bracketed_paste);
    assert!(!part.modes.cursor_visible);
    assert_eq!(part.size, (80, 24));
    assert!(part.history.is_empty(), "none asked for");
    let part = capture(&c, p, CaptureWhat2::ScreenWithHistory { rows: 3 }, false).unwrap();
    assert_eq!(
        part.history
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>(),
        ["line 5", "line 6", "line 7"]
    );
    assert!(part.rows.iter().all(|r| r.ansi.is_none()));
    // A read is logged as a capture's is.
    let reads = log.of(AccessAction::ControlCapture);
    assert_eq!(reads.len(), 1, "the first read at once, the next summed");
    // No row: refused.
    assert_eq!(
        capture(&c, p, CaptureWhat2::ScreenWithHistory { rows: 0 }, false)
            .unwrap_err()
            .0,
        Refusal::Invalid
    );
}

#[test]
fn history_needs_the_right_to_read_it() {
    let (td, _) = daemon();
    let owner = td.connect();
    let p = session(&owner, "work");
    let c = td.connect();
    open(&c, "work", Rights::READ_SCREEN).unwrap();
    capture(&c, p, CaptureWhat2::Screen, true).unwrap();
    assert_eq!(
        capture(&c, p, CaptureWhat2::ScreenWithHistory { rows: 5 }, false)
            .unwrap_err()
            .0,
        Refusal::Forbidden
    );
    assert_eq!(
        capture(&c, p, CaptureWhat2::Tail { rows: 5 }, false)
            .unwrap_err()
            .0,
        Refusal::Forbidden
    );
}

#[test]
fn keys_are_typed_for_the_panes_keyboard_modes() {
    let (td, log) = daemon();
    let owner = td.connect();
    let p = session(&owner, "work");
    let c = td.connect();
    open(&c, "work", Rights::WRITE).unwrap();
    let typed = |from: usize| td.scripts().written(p)[from..].to_vec();
    let at = td.scripts().written(p).len();
    assert_eq!(
        input(
            &c,
            p,
            vec![
                key(Key::Enter, 0),
                key(Key::Char('c'), KeyMods::CTRL),
                key(Key::Up, 0),
                key(Key::Enter, KeyMods::SHIFT),
            ]
        ),
        Ok((6, vec![false, false, false, true]))
    );
    eventually("the keys", || typed(at).len() >= 6);
    assert_eq!(typed(at), b"\r\x03\x1b[A\r");
    // Application cursor keys, then modifyOtherKeys 2.
    td.scripts().output(p, b"\x1b[?1h\x1b[>4;2m");
    engine(&td, p, |t| t.input_modes().modify_other_keys == 2);
    let at = td.scripts().written(p).len();
    assert_eq!(
        input(
            &c,
            p,
            vec![key(Key::Up, 0), key(Key::Enter, KeyMods::SHIFT)]
        ),
        Ok((13, vec![false, false]))
    );
    eventually("the keys", || typed(at).len() >= 13);
    assert_eq!(typed(at), b"\x1bOA\x1b[27;2;13~");
    // The kitty keyboard protocol.
    td.scripts().output(p, b"\x1b[>4;0m\x1b[>1u");
    engine(&td, p, |t| t.input_modes().kitty.0 == 1);
    let at = td.scripts().written(p).len();
    assert_eq!(
        input(&c, p, vec![key(Key::Enter, KeyMods::SHIFT)]),
        Ok((7, vec![false]))
    );
    eventually("the key", || typed(at).len() >= 7);
    assert_eq!(typed(at), b"\x1b[13;2u");
    // Each input is one write in the access log, with its bytes' count.
    let sends = log.of(AccessAction::ControlSend);
    assert_eq!(sends.len(), 3);
    assert_eq!(
        sends
            .iter()
            .map(|r| r.control.as_ref().and_then(|c| c.bytes))
            .collect::<Vec<_>>(),
        [Some(6), Some(13), Some(7)]
    );
}

#[test]
fn a_paste_item_is_bracketed_when_the_pane_asked() {
    let (td, _) = daemon();
    let owner = td.connect();
    let p = session(&owner, "work");
    td.scripts().output(p, b"\x1b[?2004h");
    engine(&td, p, |t| t.input_modes().bracketed_paste);
    let c = td.connect();
    open(&c, "work", Rights::WRITE).unwrap();
    let at = td.scripts().written(p).len();
    let r = input(
        &c,
        p,
        vec![
            InputItem::Paste("echo hi".into()),
            InputItem::Text("!".into()),
            key(Key::Enter, 0),
        ],
    );
    assert_eq!(r, Ok((21, vec![false, false, false])));
    eventually("the paste", || td.scripts().written(p).len() >= at + 21);
    assert_eq!(
        &td.scripts().written(p)[at..],
        b"\x1b[200~echo hi\x1b[201~!\r"
    );
}

#[test]
fn an_input_is_refused_without_the_right_to_write_and_over_the_budget() {
    let (td, log) = daemon();
    let owner = td.connect();
    let p = session(&owner, "work");
    let reader = td.connect();
    open(&reader, "work", Rights::READ_SCREEN).unwrap();
    assert_eq!(
        input(&reader, p, vec![key(Key::Enter, 0)]).unwrap_err().0,
        Refusal::Forbidden
    );
    assert!(log.of(AccessAction::ControlSend).is_empty());
    // A pane of another session is not found.
    let other = session(&td.connect(), "other");
    let writer = td.connect();
    open(&writer, "work", Rights::WRITE).unwrap();
    assert_eq!(
        input(&writer, other, vec![key(Key::Enter, 0)])
            .unwrap_err()
            .0,
        Refusal::NotFound
    );
    // Inputs share the write budget: a burst, then a refusal.
    let refused = (0..crate::control::WRITES_BURST + 5)
        .filter_map(|_| input(&writer, p, vec![key(Key::Char('x'), 0)]).err())
        .collect::<Vec<_>>();
    assert!(
        refused.iter().any(|(name, _)| *name == Refusal::Limited),
        "{refused:?}"
    );
    // An unknown modifier is refused before anything else.
    assert_eq!(
        input(&writer, p, vec![key(Key::Enter, 8)]).unwrap_err().0,
        Refusal::Invalid
    );
}

#[test]
fn a_guest_keeps_its_role_and_its_sessions() {
    let (td, log) = daemon();
    let owner = td.connect();
    let p = session(&owner, "shared");
    let _q = session(&td.connect(), "private");
    // Read-only: reads with colours, never types.
    let ro = td.connect_guest(ClientKind::Ctl, Role::ReadOnly, &["shared"]);
    let rights = open(&ro, "shared", Rights::ALL.0).unwrap();
    assert!(!rights.has(Rights::WRITE));
    capture(&ro, p, CaptureWhat2::Screen, true).unwrap();
    capture(&ro, p, CaptureWhat2::ScreenWithHistory { rows: 2 }, true).unwrap();
    assert_eq!(
        input(&ro, p, vec![key(Key::Enter, 0)]).unwrap_err().0,
        Refusal::Forbidden
    );
    assert!(log.of(AccessAction::ControlSend).is_empty());
    // A session outside its entry cannot be opened.
    let other = td.connect_guest(ClientKind::Ctl, Role::ReadWrite, &["shared"]);
    assert!(open(&other, "private", Rights::ALL.0).is_err());
    // Read-write: types.
    let rw = td.connect_guest(ClientKind::Ctl, Role::ReadWrite, &["shared"]);
    open(&rw, "shared", Rights::ALL.0).unwrap();
    assert_eq!(
        input(&rw, p, vec![key(Key::Enter, 0)]),
        Ok((1, vec![false]))
    );
}
