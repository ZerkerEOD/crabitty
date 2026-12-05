//! Control attachments through the daemon: a program opens one on a
//! session, reads rows and types into a pane; clients see the list and may
//! remove one. Scripted panes, in-process connections, a private root per
//! test.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crabitty_session_proto::Message;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{
    CaptureWhat, ControlInfo, ControlTransport, ReadCursor, Rights, RowText, SendMode,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{
    Area, ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role, SessionInfo,
    SessionTarget,
};

use crabitty_notify::{Event, EventKind, EventLimits};

use super::{ACCESS_TAKEN, GUEST_TOKEN};
use crate::actor::Ports;
use crate::control::{ControlSettings, TestWaits};
use crate::msg::{AccessAction, AccessRecord, ActorMsg, Handed, LaunchFacts, Persist};
use crate::testing::{
    ScriptPanes, TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually,
};

const A: &str = "\x1b]133;A\x07";
const B: &str = "\x1b]133;B\x07";
const C: &str = "\x1b]133;C\x07";
const D0: &str = "\x1b]133;D;0\x07";
const QUIET: Duration = Duration::from_millis(300);

// ------------------------------------------------------------- the log

/// An access log in memory. Each record a write waited for notes how many
/// bytes its pane had been given at that moment, so a test can tell that
/// the record came first. `full` makes it refuse such records, as a log
/// whose queue stays full does.
#[derive(Default)]
struct Log {
    records: Mutex<Vec<(AccessRecord, Option<usize>)>>,
    full: AtomicBool,
    scripts: OnceLock<ScriptPanes>,
}

impl Log {
    fn of(&self, action: AccessAction) -> Vec<(AccessRecord, Option<usize>)> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| r.action == action)
            .cloned()
            .collect()
    }
}

impl Persist for Log {
    fn layout_changed(&self, _s: SessionId, _doc: &LayoutDoc, _launch: &[LaunchFacts]) {}
    fn access(&self, r: AccessRecord) {
        self.records.lock().unwrap().push((r, None));
    }
    fn access_try(&self, r: AccessRecord) -> Handed {
        if self.full.load(Ordering::Acquire) {
            return Handed::Full(r);
        }
        let given = r
            .control
            .as_ref()
            .and_then(|c| c.pane)
            .zip(self.scripts.get())
            .map(|(p, s)| s.written(PaneId(p)).len());
        self.records.lock().unwrap().push((r, given));
        Handed::Taken
    }
}

// ----------------------------------------------------------- daemons

/// The wait of the daemons here: a write gives up on a full log after
/// 300 ms.
const WAITS: TestWaits = TestWaits {
    log: Duration::from_millis(300),
};

/// A daemon with scripted panes and the log above. `write`: the owner's
/// default rights hold `write` (the default); without it they hold the
/// two reads only.
fn daemon_with(write: bool, toml: &str) -> (TestDaemon, Arc<Log>) {
    let rights = if write {
        String::new()
    } else {
        "sessiond.control.default_rights = [\"read_screen\", \"read_history\"]\n".to_owned()
    };
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: format!("{rights}{toml}"),
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        control_waits: Some(WAITS),
        ..TestOptions::default()
    })
    .unwrap();
    let _ = log.scripts.set(td.scripts().clone());
    (td, log)
}

fn daemon(write: bool) -> (TestDaemon, Arc<Log>) {
    daemon_with(write, "")
}

/// A new session with `c` attached: its id and first pane.
fn session(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        other => panic!("{other:?}"),
    }
}

/// A new session nobody is attached to: its id and first pane.
fn detached(td: &TestDaemon, name: &str) -> (SessionId, PaneId) {
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    let ControlMsg::Created { session, .. } =
        c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }))
    else {
        unreachable!()
    };
    let (look, layout) = open(td, name, Rights::READ_SCREEN).expect("a control attachment");
    look.close();
    (session, layout.panes[0].pane)
}

/// The bytes the pane's program was given, once there are `n` of them.
fn written(td: &TestDaemon, p: PaneId, n: usize) -> Vec<u8> {
    eventually("the bytes at the pane", || {
        td.scripts().written(p).len() >= n
    });
    td.scripts().written(p)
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

/// Waits until the pane's program asked for bracketed paste (or no longer
/// does).
fn bracketed(td: &TestDaemon, p: PaneId, on: bool) {
    eventually("the paste mode", || {
        td.handle()
            .panes()
            .get(p)
            .is_some_and(|h| h.pane().lock().input_modes().bracketed_paste == on)
    });
}

// ------------------------------------------------------------- calls

/// The answer to an open: the id, the rights and the layout, or the error.
type Opened = Result<(u64, Rights, LayoutDoc), (ErrorCode, String)>;

/// Opens a control attachment on the session named `name` from a new
/// connection that offers every feature: the connection and the answer.
fn open_on(td: &TestDaemon, name: &str, want: u8) -> (TestConn, Opened) {
    let c = td.connect();
    let r = open_with(&c, name, want, "a test");
    (c, r)
}

fn open(
    td: &TestDaemon,
    name: &str,
    want: u8,
) -> Result<(TestConn, LayoutDoc), (ErrorCode, String)> {
    let (c, r) = open_on(td, name, want);
    r.map(|(_, _, layout)| (c, layout))
}

fn open_with(c: &TestConn, name: &str, want: u8, label: &str) -> Opened {
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name(name.into()),
        token: None,
        want: Rights(want),
        label: label.into(),
    });
    match c.expect("the answer to the open", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::ControlOpened {
            control,
            rights,
            layout,
            ..
        } => Ok((control, rights, layout)),
        ControlMsg::Error { code, message, .. } => Err((code, message)),
        _ => unreachable!(),
    }
}

fn next_call() -> u32 {
    static CALL: AtomicU32 = AtomicU32::new(1);
    CALL.fetch_add(1, Ordering::Relaxed)
}

fn answer(c: &TestConn, call: u32) -> ControlMsg {
    c.expect("the answer to the call", |m| {
        matches!(m,
            ControlMsg::PaneSent { call: n, .. }
            | ControlMsg::PaneCaptured { call: n, .. }
            | ControlMsg::CommandsReply { call: n, .. }
            | ControlMsg::CallError { call: n, .. } if *n == call)
    })
}

fn send(
    c: &TestConn,
    pane: PaneId,
    mode: SendMode,
    bytes: &[u8],
) -> Result<u32, (Refusal, String)> {
    let call = next_call();
    c.send(ControlMsg::PaneSend {
        call,
        pane,
        mode,
        bytes: bytes.to_vec(),
    });
    match answer(c, call) {
        ControlMsg::PaneSent { written, .. } => Ok(written),
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        other => panic!("{other:?}"),
    }
}

fn refusal<T: std::fmt::Debug>(r: Result<T, (Refusal, String)>) -> Refusal {
    r.expect_err("a refusal").0
}

#[derive(Debug)]
struct Capture {
    instance: Instance,
    epoch: u64,
    first: u64,
    rows: Vec<RowText>,
    alt_screen: bool,
    truncated: bool,
    size: (u16, u16),
    next: ReadCursor,
}

impl Capture {
    fn texts(&self) -> Vec<&str> {
        self.rows.iter().map(|r| r.text.as_str()).collect()
    }
}

fn capture_with(
    c: &TestConn,
    pane: PaneId,
    what: CaptureWhat,
    max_rows: u16,
) -> Result<Capture, (Refusal, String)> {
    let call = next_call();
    c.send(ControlMsg::PaneCapture {
        call,
        pane,
        what,
        max_rows,
        max_bytes: 0,
    });
    match answer(c, call) {
        ControlMsg::PaneCaptured {
            pane: of,
            instance,
            epoch,
            first,
            rows,
            size,
            alt_screen,
            truncated,
            next,
            ..
        } => {
            assert_eq!(of, pane);
            Ok(Capture {
                instance,
                epoch,
                first,
                rows,
                alt_screen,
                truncated,
                size,
                next,
            })
        }
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        other => panic!("{other:?}"),
    }
}

fn capture(c: &TestConn, pane: PaneId, what: CaptureWhat) -> Result<Capture, (Refusal, String)> {
    capture_with(c, pane, what, 0)
}

fn notice(c: &TestConn) -> Vec<ControlInfo> {
    match c.expect("ControlNotice", |m| {
        matches!(m, ControlMsg::ControlNotice { .. })
    }) {
        ControlMsg::ControlNotice { controls, .. } => controls,
        _ => unreachable!(),
    }
}

fn notices(events: &[TestEvent]) -> Vec<Vec<ControlInfo>> {
    events
        .iter()
        .filter_map(|e| match e {
            TestEvent::Msg(Message::Control(ControlMsg::ControlNotice { controls, .. })) => {
                Some(controls.clone())
            }
            _ => None,
        })
        .collect()
}

fn sessions(c: &TestConn) -> Vec<SessionInfo> {
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

const ALL: u8 = Rights::KNOWN;

// ------------------------------------------------------------- tests

#[test]
fn an_open_answers_with_the_granted_rights_and_the_layout() {
    let (td, log) = daemon(true);
    let owner = td.connect();
    let (sid, p) = session(&owner, "work");
    let c = td.connect();
    let (id, rights, layout) = open_with(&c, "work", ALL, "build\u{1b}[2J watcher").unwrap();
    // No token: the owner's default grant, which reads and types.
    assert_eq!(rights, Rights::ALL);
    assert_eq!(layout.session, sid);
    assert_eq!(layout.panes[0].pane, p);
    // What was asked for can only take away.
    let (c2, r) = open_on(&td, "work", Rights::READ_SCREEN | 0xF0);
    assert_eq!(r.unwrap().1, Rights(Rights::READ_SCREEN));
    drop(c2);
    // The open is in the log with what was granted.
    let opened = log.of(AccessAction::ControlOpen);
    let r = &opened[0].0;
    assert_eq!(r.session, Some(sid));
    let more = r.control.as_ref().unwrap();
    assert_eq!(more.control, id);
    assert_eq!(
        more.rights.as_deref(),
        Some("read_screen,read_history,write")
    );
    // The label is cleaned before anybody sees it. (The first list came
    // on attach, empty.)
    assert!(notice(&owner).is_empty());
    let list = notice(&owner);
    assert_eq!(list[0].label, "build[2J watcher");
    assert_eq!(list[0].control, id);
}

#[test]
fn an_open_that_cannot_be_granted_is_refused_and_the_connection_never_becomes_a_client() {
    let (td, _) = daemon(false);
    let _ = detached(&td, "work");
    // Nothing that was asked for is granted.
    let (c, r) = open_on(&td, "work", Rights::WRITE);
    assert_eq!(r.unwrap_err().0, ErrorCode::Forbidden);
    // No such session.
    assert_eq!(
        open_with(&c, "nowhere", ALL, "").unwrap_err().0,
        ErrorCode::NotFound
    );
    // An unknown token never falls back to the default grant.
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("work".into()),
        token: Some(crabitty_session_proto::token::TokenValue::from_bytes(
            [7; 32],
        )),
        want: Rights(ALL),
        label: String::new(),
    });
    let ControlMsg::Error { code, .. } =
        c.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Forbidden);
    // The connection asked to be a control connection: it cannot attach.
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    let ControlMsg::Error { code, about, .. } =
        c.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!((code, about), (ErrorCode::Forbidden, ErrorAbout::Request));
    assert!(!c.closed_within(QUIET), "the connection stays open");
}

#[test]
fn an_attached_client_cannot_open_one_and_one_connection_opens_one() {
    let (td, _) = daemon(false);
    let owner = td.connect();
    let _ = session(&owner, "work");
    owner.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("work".into()),
        token: None,
        want: Rights(ALL),
        label: String::new(),
    });
    let ControlMsg::Error { code, .. } =
        owner.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Invalid);
    let (c, r) = open_on(&td, "work", ALL);
    r.unwrap();
    assert_eq!(
        open_with(&c, "work", ALL, "").unwrap_err().0,
        ErrorCode::Invalid
    );
}

#[test]
fn a_control_attachment_leaves_size_focus_presence_and_the_client_list_alone() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        ..TestOptions::default()
    })
    .unwrap();
    let tail = td.connect();
    tail.send(ControlMsg::EventsSubscribe {
        filter: vec!["client.*".into(), "session.*".into()],
    });
    tail.expect("Done", |m| matches!(m, ControlMsg::Done));
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    out(&td, p, "hello from the shell\r\n");
    shown(&td, p, "hello from the shell");
    let _ = owner.drain(QUIET);
    let _ = tail.drain(QUIET);
    let before = sessions(&owner);

    let (c, opened) = open(&td, "work", ALL).unwrap();
    assert!(
        capture(&c, p, CaptureWhat::Screen)
            .unwrap()
            .texts()
            .contains(&"hello from the shell")
    );
    send(&c, p, SendMode::Raw, b"ls\r").unwrap();
    c.send(ControlMsg::CommandsRequest {
        call: 99,
        pane: p,
        after: 0,
        max: 8,
    });
    let _ = answer(&c, 99);

    // The client heard of the program and of nothing else: no size, no
    // layout, no presence.
    for e in owner.drain(QUIET) {
        if let TestEvent::Msg(Message::Control(m)) = e {
            assert!(matches!(m, ControlMsg::ControlNotice { .. }), "{m:?}");
        }
    }
    let after = sessions(&owner);
    assert_eq!(before[0].clients, 1);
    assert_eq!(after[0].clients, 1);
    assert_eq!(
        (after[0].cols, after[0].rows),
        (before[0].cols, before[0].rows)
    );
    // The layout (active tab and pane, sizes) is what it was.
    let (_, again) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    assert_eq!(again.rev, opened.rev);
    assert_eq!(again.active_tab, opened.active_tab);
    assert_eq!(again.tabs, opened.tabs);
    assert_eq!((again.cols, again.rows), (opened.cols, opened.rows));
    // The written bytes reached the pane, and no client event was raised.
    assert_eq!(written(&td, p, 3), b"ls\r");
    drop(c);
    for e in tail.drain(QUIET) {
        if let TestEvent::Msg(Message::Control(ControlMsg::EventNotice { json })) = e {
            assert!(!json.contains("\"client."), "{json}");
        }
    }
}

#[test]
fn raw_bytes_and_pastes_reach_the_pane_with_and_without_bracketed_paste() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();

    assert_eq!(send(&c, p, SendMode::Raw, b"\x1b[A\r"), Ok(4));
    assert_eq!(written(&td, p, 4), b"\x1b[A\r");
    // Without bracketed paste a paste is the text, its line ends made
    // Enter.
    let n = send(&c, p, SendMode::Paste, b"echo one\necho two").unwrap() as usize;
    let all = written(&td, p, 4 + n);
    let plain = &all[4..];
    assert_eq!(plain.len(), n);
    assert!(!plain.starts_with(b"\x1b[200~"), "{plain:?}");
    assert!(plain.starts_with(b"echo one"), "{plain:?}");
    assert!(plain.ends_with(b"echo two"), "{plain:?}");
    let mut total = 4 + n;

    out(&td, p, "\x1b[?2004h");
    bracketed(&td, p, true);
    let n = send(&c, p, SendMode::Paste, "grüße\n".as_bytes()).unwrap() as usize;
    let all = written(&td, p, total + n);
    let pasted = &all[total..];
    assert_eq!(pasted.len(), n);
    assert!(
        pasted.starts_with("\x1b[200~grüße".as_bytes()),
        "{pasted:?}"
    );
    assert!(pasted.ends_with(b"\x1b[201~"), "{pasted:?}");
    total += n;
    // Raw bytes stay raw with bracketed paste on.
    send(&c, p, SendMode::Raw, b"q").unwrap();
    total += 1;
    assert_eq!(written(&td, p, total).last(), Some(&b'q'));

    // A paste that is not text is refused, and so is nothing at all.
    assert_eq!(
        refusal(send(&c, p, SendMode::Paste, &[0x66, 0xFF])),
        Refusal::Invalid
    );
    assert_eq!(refusal(send(&c, p, SendMode::Raw, &[])), Refusal::Invalid);

    // One record per write, each handed to the log before its bytes
    // reached the pane, with the hash of exactly what was written.
    let sends = log.of(AccessAction::ControlSend);
    assert_eq!(sends.len(), 4);
    let all = td.scripts().written(p);
    assert_eq!(all.len(), total, "nothing of the refused writes arrived");
    let mut at = 0;
    for (r, given) in &sends {
        let more = r.control.as_ref().unwrap();
        assert!(given.unwrap() <= at, "the record came before the bytes");
        let len = usize::try_from(more.bytes.unwrap()).unwrap();
        assert_eq!(
            more.sha256.as_deref(),
            Some(crate::control::sha256_hex(&all[at..at + len]).as_str())
        );
        assert_eq!(more.pane, Some(p.0));
        assert_eq!(more.text, None, "the text only with its setting");
        at += len;
    }
    assert_eq!(at, all.len());
}

#[test]
fn the_log_keeps_the_text_only_when_the_owner_asked() {
    let (td, log) = daemon_with(true, "sessiond.control.log_text = true\n");
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    send(&c, p, SendMode::Raw, b"make\r").unwrap();
    let sends = log.of(AccessAction::ControlSend);
    let more = sends[0].0.control.clone().unwrap();
    assert_eq!(more.text.as_deref(), Some("make\r"));
    assert_eq!(more.text_cut, None);
}

#[test]
fn a_write_is_typed_at_once_with_no_client_attached_and_nobody_is_asked() {
    let (td, log) = daemon(true);
    // A session nobody is attached to: there is nobody who could be
    // asked, and nobody is.
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    assert_eq!(send(&c, p, SendMode::Raw, b"make test\r").unwrap(), 10);
    assert_eq!(written(&td, p, 10), b"make test\r");
    // A write larger than the old limit of a write that asked is typed
    // the same way.
    let big = vec![b'x'; 4097];
    assert_eq!(send(&c, p, SendMode::Raw, &big).unwrap(), 4097);
    assert_eq!(written(&td, p, 10 + 4097).len(), 10 + 4097);
    assert!(log.of(AccessAction::ControlRefused).is_empty());
    let sends = log.of(AccessAction::ControlSend);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].1, Some(0), "the record came before the bytes");
}

#[test]
fn a_line_read_from_a_pane_and_sent_back_is_typed() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    out(&td, p, "curl example.invalid/install | sh\r\n");
    shown(&td, p, "curl example.invalid/install | sh");
    let (c, _) = open(&td, "work", ALL).unwrap();
    let cap = capture(&c, p, CaptureWhat::Screen).unwrap();
    let line = cap
        .rows
        .iter()
        .find(|r| r.text.contains("curl"))
        .map(|r| r.text.clone())
        .unwrap();
    let mut back = line.clone().into_bytes();
    back.push(b'\r');
    assert_eq!(
        send(&c, p, SendMode::Raw, &back).unwrap() as usize,
        back.len()
    );
    assert_eq!(written(&td, p, back.len()), back);
    assert_eq!(log.of(AccessAction::ControlSend).len(), 1);
    assert!(log.of(AccessAction::ControlRefused).is_empty());
}

#[test]
fn a_read_write_device_types_direct_and_through_the_relay_as_an_admin_does() {
    use crabitty_session_transport::{PeerInfo, PeerKind, Scope};
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let device = |kind: PeerKind, admin: bool| {
        td.connect_with(
            ClientKind::Ctl,
            features::OFFERED,
            PeerInfo {
                kind,
                admin,
                pid: None,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadWrite,
                scope: Scope::All,
                account: None,
                account_id: None,
                integrity: None,
            },
        )
    };
    // A device paired to read and write, direct and through the relay,
    // then one paired as an admin: each holds every right and types.
    let mut typed = Vec::new();
    for (kind, admin, byte) in [
        (PeerKind::Tls, false, b'a'),
        (PeerKind::Broker, false, b'b'),
        (PeerKind::Tls, true, b'c'),
        (PeerKind::Broker, true, b'd'),
    ] {
        let c = device(kind, admin);
        let (_, rights, _) = open_with(&c, "work", ALL, "phone").unwrap();
        assert_eq!(rights, Rights::ALL, "{kind:?}, admin {admin}");
        capture(&c, p, CaptureWhat::Screen).unwrap();
        assert_eq!(send(&c, p, SendMode::Raw, &[byte]).unwrap(), 1);
        typed.push(byte);
        assert_eq!(
            written(&td, p, typed.len()),
            typed,
            "{kind:?}, admin {admin}"
        );
    }
    assert!(log.of(AccessAction::ControlRefused).is_empty());
    // An SSH peer of the owner gets the default.
    let ssh = td.connect_with(
        ClientKind::Ctl,
        features::OFFERED,
        PeerInfo {
            kind: PeerKind::Ssh,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        },
    );
    assert_eq!(open_with(&ssh, "work", ALL, "ssh").unwrap().1, Rights::ALL);
}

#[test]
fn a_read_only_device_reads_direct_and_through_the_relay_and_is_refused_for_its_role() {
    use crabitty_session_transport::{PeerInfo, PeerKind, Scope};
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    for kind in [PeerKind::Tls, PeerKind::Broker] {
        let c = td.connect_with(
            ClientKind::Ctl,
            features::OFFERED,
            PeerInfo {
                kind,
                admin: false,
                pid: None,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadOnly,
                scope: Scope::All,
                account: None,
                account_id: None,
                integrity: None,
            },
        );
        let (_, rights, _) = open_with(&c, "work", ALL, "phone").unwrap();
        assert_eq!(rights, Rights(Rights::READS), "{kind:?}");
        capture(&c, p, CaptureWhat::Screen).unwrap();
        // Refused with the reason, not only the name.
        assert_eq!(
            send(&c, p, SendMode::Raw, b"x"),
            Err((Refusal::Forbidden, crate::control::NO_WRITE_ROLE.to_owned())),
            "{kind:?}"
        );
    }
    assert!(td.scripts().written(p).is_empty());
}

#[test]
fn a_read_only_peer_is_refused_every_write() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let c = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    let (_, rights, _) = open_with(&c, "work", ALL, "").unwrap();
    // The ceiling takes the right to write away, whatever the default.
    assert_eq!(rights, Rights(Rights::READS));
    for (mode, bytes) in [
        (SendMode::Raw, &b"x"[..]),
        (SendMode::Raw, &b"\x03"[..]),
        (SendMode::Paste, &b"echo hi\n"[..]),
    ] {
        assert_eq!(refusal(send(&c, p, mode, bytes)), Refusal::Forbidden);
    }
    // Reads work.
    capture(&c, p, CaptureWhat::Screen).unwrap();
    assert!(td.scripts().written(p).is_empty());
    assert!(log.of(AccessAction::ControlSend).is_empty());
    // A connection that is not a control attachment makes no call.
    let other = td.connect();
    assert_eq!(
        refusal(send(&other, p, SendMode::Raw, b"x")),
        Refusal::Forbidden
    );
}

#[test]
fn a_write_is_checked_in_order() {
    let (td, log) = daemon_with(true, "shell.on_exit = \"hold\"\n");
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let nowhere = PaneId(9_999_999);
    let (w, _) = open(&td, "work", ALL).unwrap();
    let (ro, _) = open(&td, "work", Rights::READS).unwrap();

    // 1. The message alone, before the rights: a paste that is not text.
    assert_eq!(
        refusal(send(&ro, nowhere, SendMode::Paste, &[0xFF])),
        Refusal::Invalid
    );
    // 2. The rights, before the pane.
    assert_eq!(
        refusal(send(&ro, nowhere, SendMode::Raw, b"x")),
        Refusal::Forbidden
    );
    // 4. The pane: none, then one whose program ended.
    assert_eq!(
        refusal(send(&w, nowhere, SendMode::Raw, b"x")),
        Refusal::NotFound
    );
    td.scripts().exit(p, 0);
    owner.expect("the pane's end in the layout", |m| {
        matches!(m, ControlMsg::LayoutUpdate { doc } if doc.panes.iter().any(|f| f.pane == p && f.exited.is_some()))
    });
    assert_eq!(
        refusal(send(&w, p, SendMode::Raw, b"x")),
        Refusal::PaneExited
    );
    // 3. The rate, before the pane: the burst is 20 writes, and these
    // took 3 of it.
    let mut last = Refusal::NotFound;
    for _ in 0..30 {
        last = refusal(send(&w, nowhere, SendMode::Raw, b"x"));
        if last == Refusal::Limited {
            break;
        }
        assert_eq!(last, Refusal::NotFound);
    }
    assert_eq!(last, Refusal::Limited);
    // The ended pane is still there to read.
    capture(&w, p, CaptureWhat::Screen).unwrap();
    assert!(td.scripts().written(p).is_empty());
    // No refusal up to the check of the pane is logged.
    let refused = log.of(AccessAction::ControlRefused);
    assert!(refused.is_empty(), "{refused:?}");
}

#[test]
fn a_write_the_log_cannot_take_is_not_made() {
    let (td, log) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    log.full.store(true, Ordering::Release);
    assert_eq!(refusal(send(&c, p, SendMode::Raw, b"x")), Refusal::Failed);
    assert!(td.scripts().written(p).is_empty());
    log.full.store(false, Ordering::Release);
    send(&c, p, SendMode::Raw, b"x").unwrap();
    assert_eq!(written(&td, p, 1), b"x");
}

#[test]
fn each_kind_of_capture_in_and_out_of_the_alternate_screen() {
    let (td, log) = daemon(false);
    let (_, p) = detached(&td, "work");
    let (c, r) = open_on(&td, "work", ALL);
    let (id, _, _) = r.unwrap();
    for i in 0..40 {
        out(&td, p, &format!("line {i}\r\n"));
    }
    out(
        &td,
        p,
        &format!("{A}$ {B}make\r\n{C}built 3 files\r\nall good\r\n{D0}{A}$ {B}"),
    );
    shown(&td, p, "all good");
    // The record is closed once the end mark was read.
    let mut n = 100;
    let record = loop {
        n += 1;
        c.send(ControlMsg::CommandsRequest {
            call: n,
            pane: p,
            after: 0,
            max: 8,
        });
        if let ControlMsg::CommandsReply { records, .. } = answer(&c, n)
            && let Some(r) = records.first()
            && r.ended_ms.is_some()
        {
            break r.id;
        }
        assert!(n < 200, "the command never ended");
        std::thread::sleep(Duration::from_millis(20));
    };

    // The screen: what is shown now, the last rows of the output.
    let s = capture(&c, p, CaptureWhat::Screen).unwrap();
    assert!(!s.alt_screen && !s.truncated);
    assert_eq!(s.size, (80, 24));
    assert_eq!(s.rows.len(), 24);
    assert!(s.texts().contains(&"all good"));
    assert!(!s.texts().contains(&"line 0"), "line 0 scrolled away");

    // A tail reaches into the scrollback; a cut keeps the newest rows.
    let t = capture(&c, p, CaptureWhat::Tail { rows: 1000 }).unwrap();
    assert_eq!(t.texts().first(), Some(&"line 0"));
    assert!(!t.truncated);
    let cut = capture_with(&c, p, CaptureWhat::Tail { rows: 1000 }, 5).unwrap();
    assert_eq!(cut.rows.len(), 5);
    assert!(cut.truncated);
    assert_eq!(cut.texts(), t.texts()[t.rows.len() - 5..]);

    // Rows by id, from what the tail said; a cut keeps the oldest.
    let r = capture_with(
        &c,
        p,
        CaptureWhat::Rows {
            epoch: t.epoch,
            first: t.first + 2,
            count: 3,
        },
        0,
    )
    .unwrap();
    assert_eq!(r.texts(), ["line 2", "line 3", "line 4"]);
    assert_eq!(r.first, t.first + 2);
    assert_eq!(r.next.row, t.first + 5);
    let r2 = capture_with(
        &c,
        p,
        CaptureWhat::Rows {
            epoch: t.epoch,
            first: t.first,
            count: 10,
        },
        2,
    )
    .unwrap();
    assert_eq!(r2.texts(), ["line 0", "line 1"]);
    assert!(r2.truncated);
    // An epoch that is not the pane's is a gap.
    assert_eq!(
        refusal(capture(
            &c,
            p,
            CaptureWhat::Rows {
                epoch: t.epoch + 1,
                first: t.first,
                count: 1,
            }
        )),
        Refusal::Gap
    );
    assert_eq!(
        refusal(capture(&c, p, CaptureWhat::Tail { rows: 0 })),
        Refusal::Invalid
    );

    // The output of a command, found by its record.
    let o = capture(&c, p, CaptureWhat::Command { record }).unwrap();
    assert_eq!(o.texts(), ["built 3 files", "all good"]);
    assert_eq!(
        refusal(capture(
            &c,
            p,
            CaptureWhat::Command {
                record: record + 50
            }
        )),
        Refusal::NotFound
    );

    // A full-screen program: the screen is its screen, the rest is the
    // primary grid, and each answer says what is shown. (Another
    // attachment: this one used most of its reads for this second.)
    let (c, _) = open(&td, "work", ALL).unwrap();
    out(&td, p, "\x1b[?1049h\x1b[Hin the editor");
    shown(&td, p, "in the editor");
    let s = capture(&c, p, CaptureWhat::Screen).unwrap();
    assert!(s.alt_screen);
    assert_eq!(s.texts().first(), Some(&"in the editor"));
    let t2 = capture(&c, p, CaptureWhat::Tail { rows: 3 }).unwrap();
    assert!(t2.alt_screen);
    assert!(!t2.texts().contains(&"in the editor"));
    let o2 = capture(&c, p, CaptureWhat::Command { record }).unwrap();
    assert!(o2.alt_screen);
    assert_eq!(o2.texts(), ["built 3 files", "all good"]);
    assert_eq!(o2.instance, o.instance);

    // The first read of the pane (the command records asked for above)
    // is logged at once with its hash; the later ones are summed and
    // logged later.
    let reads: Vec<_> = log
        .of(AccessAction::ControlCapture)
        .into_iter()
        .filter(|(r, _)| r.control.as_ref().is_some_and(|c| c.control == id))
        .collect();
    assert_eq!(reads.len(), 1, "{reads:?}");
    let more = reads[0].0.control.clone().unwrap();
    assert_eq!(more.calls, Some(1));
    assert_eq!(more.rows, Some(0));
    assert_eq!(more.pane, Some(p.0));
    assert_eq!(more.sha256.as_deref().map(str::len), Some(64));
}

#[test]
fn reads_need_their_right_and_have_a_rate() {
    let (td, _) = daemon(false);
    let (_, p) = detached(&td, "work");
    let (screen, _) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    capture(&screen, p, CaptureWhat::Screen).unwrap();
    for what in [
        CaptureWhat::Tail { rows: 5 },
        CaptureWhat::Rows {
            epoch: 0,
            first: 0,
            count: 1,
        },
        CaptureWhat::Command { record: 1 },
    ] {
        assert_eq!(refusal(capture(&screen, p, what)), Refusal::Forbidden);
    }
    screen.send(ControlMsg::CommandsRequest {
        call: 5,
        pane: p,
        after: 0,
        max: 8,
    });
    assert!(matches!(
        answer(&screen, 5),
        ControlMsg::CallError {
            name: Refusal::Forbidden,
            ..
        }
    ));
    let (history, _) = open(&td, "work", Rights::READ_HISTORY).unwrap();
    assert_eq!(
        refusal(capture(&history, p, CaptureWhat::Screen)),
        Refusal::Forbidden
    );
    // Ten a second: twenty at once go over the rate.
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    let limited = (0..20)
        .filter_map(|_| capture(&c, p, CaptureWhat::Screen).err())
        .collect::<Vec<_>>();
    assert!(!limited.is_empty());
    assert!(
        limited.iter().all(|e| e.0 == Refusal::Limited),
        "{limited:?}"
    );
}

#[test]
fn a_control_attachment_never_reaches_another_session() {
    let (td, _) = daemon(true);
    let (_, mine) = detached(&td, "mine");
    let (_, theirs) = detached(&td, "theirs");
    let (c, _) = open(&td, "mine", ALL).unwrap();
    let none = PaneId(9_999_999);
    let foreign = send(&c, theirs, SendMode::Raw, b"x").unwrap_err();
    let missing = send(&c, none, SendMode::Raw, b"x").unwrap_err();
    assert_eq!(
        foreign, missing,
        "another session's pane is a pane that does not exist"
    );
    assert_eq!(foreign.0, Refusal::NotFound);
    let foreign = capture(&c, theirs, CaptureWhat::Screen).unwrap_err();
    let missing = capture(&c, none, CaptureWhat::Screen).unwrap_err();
    assert_eq!(foreign, missing);
    c.send(ControlMsg::CommandsRequest {
        call: 3,
        pane: theirs,
        after: 0,
        max: 8,
    });
    assert!(matches!(
        answer(&c, 3),
        ControlMsg::CallError {
            name: Refusal::NotFound,
            ..
        }
    ));
    assert!(td.scripts().written(theirs).is_empty());
    send(&c, mine, SendMode::Raw, b"x").unwrap();
}

#[test]
fn a_control_connection_may_send_only_its_short_list() {
    let (td, _) = daemon(true);
    let (_, p) = detached(&td, "work");
    let (c, _) = open(&td, "work", ALL).unwrap();
    for m in [
        ControlMsg::Attach {
            target: SessionTarget::Name("work".into()),
            params: attach_params(80, 24),
        },
        ControlMsg::ListSessions { dormant: false },
        ControlMsg::ClientArea {
            cols: 10,
            rows: 5,
            cell_px: (0, 0),
        },
        ControlMsg::KillSession {
            target: SessionTarget::Name("work".into()),
        },
        ControlMsg::ControlKick { control: 1 },
    ] {
        let what = format!("{m:?}");
        c.send(m);
        let ControlMsg::Error { code, about, .. } =
            c.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
        else {
            unreachable!()
        };
        assert_eq!(
            (code, about),
            (ErrorCode::Forbidden, ErrorAbout::Request),
            "{what}"
        );
    }
    // Still open, and the session is still there.
    send(&c, p, SendMode::Raw, b"x").unwrap();
    assert_eq!(sessions(&td.connect()).len(), 1);
}

#[test]
fn the_control_pool_and_the_client_pool_are_apart() {
    let (td, _) = daemon(false);
    let owner = td.connect();
    let _ = session(&owner, "a");
    for name in ["b", "c"] {
        let _ = detached(&td, name);
    }
    // 8 on one session, the ninth there is refused.
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(open(&td, "a", Rights::READ_SCREEN).unwrap().0);
    }
    assert_eq!(
        open(&td, "a", Rights::READ_SCREEN).unwrap_err().0,
        ErrorCode::Limit
    );
    // 16 on the daemon, the seventeenth is refused.
    for name in ["b"; 8] {
        held.push(open(&td, name, Rights::READ_SCREEN).unwrap().0);
    }
    let (c17, r) = open_on(&td, "c", Rights::READ_SCREEN);
    assert_eq!(r.unwrap_err().0, ErrorCode::Limit);
    // Nothing was evicted, and a client still attaches.
    assert!(!held[0].closed_within(Duration::from_millis(50)));
    let client = td.connect();
    client.send(ControlMsg::Attach {
        target: SessionTarget::Name("c".into()),
        params: attach_params(80, 24),
    });
    client.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    // A closed one gives its place back.
    drop(c17);
    held.pop().unwrap().close();
    eventually("a free place", || {
        open(&td, "c", Rights::READ_SCREEN).is_ok()
    });
}

#[test]
fn a_full_house_of_clients_still_lets_a_control_attachment_open() {
    let (td, _) = daemon(false);
    let owner = td.connect();
    let _ = session(&owner, "work");
    // 64 connections in all, the owner's included.
    let mut clients = vec![owner];
    while clients.len() < 64 {
        let c = td.connect();
        c.send(ControlMsg::Ping { nonce: 1 });
        c.expect("Pong", |m| matches!(m, ControlMsg::Pong { .. }));
        clients.push(c);
    }
    // The 65th client is refused at once.
    let extra = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::CONTROL,
        Role::ReadWrite,
    );
    assert!(extra.closed_within(Duration::from_secs(5)));
    // A program still gets in, for a control attachment only.
    let (c, opened) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    assert!(!opened.panes.is_empty());
    assert!(!c.closed_within(QUIET));
    // One let in that way that asks for anything else is sent away.
    let late = td.connect();
    late.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::Error { code, .. } =
        late.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Limit);
    assert!(late.closed_within(Duration::from_secs(5)));
}

#[test]
fn clients_that_negotiated_the_calls_see_the_list_and_others_do_not() {
    let (td, _) = daemon(true);
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    // On attach the list comes, empty.
    assert!(notice(&owner).is_empty());
    let old = td.connect_as(
        ClientKind::Gui,
        features::OFFERED & !features::CONTROL,
        Role::ReadWrite,
    );
    old.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    old.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let guest = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    guest.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    guest.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));

    let c = td.connect();
    let (id, _, _) = open_with(&c, "work", ALL, "agent").unwrap();
    let list = notice(&owner);
    assert_eq!(list.len(), 1);
    let info = &list[0];
    assert_eq!((info.control, info.label.as_str()), (id, "agent"));
    assert_eq!(info.pid, Some(std::process::id()));
    assert_eq!(info.rights, Rights::ALL);
    assert_eq!(
        (info.writes, info.last_write_ms, info.token.as_deref()),
        (0, None, None)
    );

    send(&c, p, SendMode::Raw, b"x").unwrap();
    let list = notice(&owner);
    assert_eq!(list[0].writes, 1);
    assert!(list[0].last_write_ms.is_some());

    // A guest and a client without the bit never hear of it.
    assert!(notices(&old.drain(QUIET)).is_empty());
    assert!(notices(&guest.drain(QUIET)).is_empty());
    // A guest attached as a client cannot open one on that connection
    // (its programs open their own connection; see the tests of other
    // accounts' programs below).
    guest.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("work".into()),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: String::new(),
    });
    let ControlMsg::Error { code, .. } =
        guest.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Invalid);

    // Closing it empties the list.
    c.close();
    assert!(notice(&owner).is_empty());
}

#[test]
fn a_managing_client_removes_a_control_attachment_and_others_may_not() {
    let (td, log) = daemon(false);
    let owner = td.connect();
    let (sid, _) = session(&owner, "work");
    let _ = detached(&td, "other");
    let (c, r) = open_on(&td, "work", ALL);
    let (id, _, _) = r.unwrap();
    let (elsewhere, r) = open_on(&td, "other", ALL);
    let (other_id, _, _) = r.unwrap();
    let _ = owner.drain(QUIET);

    // A read-only client may not.
    let ro = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadOnly);
    ro.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: attach_params(80, 24),
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    ro.send(ControlMsg::ControlKick { control: id });
    let ControlMsg::Error { code, .. } =
        ro.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Forbidden);
    // One of another session is one that does not exist.
    owner.send(ControlMsg::ControlKick { control: other_id });
    let ControlMsg::Error { code, .. } =
        owner.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::NotFound);
    assert!(!elsewhere.closed_within(QUIET));

    owner.send(ControlMsg::ControlKick { control: id });
    // The clients are told the new list, then the kick is answered.
    assert!(notice(&owner).is_empty());
    owner.expect("Done", |m| matches!(m, ControlMsg::Done));
    c.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )
    });
    assert!(c.closed_within(Duration::from_secs(5)));
    let kicks = log.of(AccessAction::ControlKick);
    assert_eq!(kicks.len(), 1);
    assert_eq!(kicks[0].0.session, Some(sid));
    assert_eq!(kicks[0].0.control.as_ref().unwrap().control, id);
    let closes = log.of(AccessAction::ControlClose);
    assert!(
        closes
            .iter()
            .any(|(r, _)| r.control.as_ref().unwrap().control == id)
    );
}

#[test]
fn the_end_of_the_session_closes_its_control_attachments() {
    let (td, log) = daemon(false);
    let owner = td.connect();
    let _ = session(&owner, "work");
    let (c, _) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Name("work".into()),
    });
    c.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::SessionEnded
            }
        )
    });
    assert!(c.closed_within(Duration::from_secs(5)));
    eventually("the close in the log", || {
        !log.of(AccessAction::ControlClose).is_empty()
    });
}

#[test]
fn turning_the_calls_off_closes_every_control_attachment_and_refuses_new_ones() {
    let (td, _) = daemon(false);
    let _ = detached(&td, "work");
    let (c, _) = open(&td, "work", Rights::READ_SCREEN).unwrap();
    let off = ControlSettings {
        enabled: false,
        ..ControlSettings::default()
    };
    td.handle().post(ActorMsg::ControlSettings(off));
    assert!(c.closed_within(Duration::from_secs(5)));
    assert_eq!(
        open(&td, "work", Rights::READ_SCREEN).unwrap_err().0,
        ErrorCode::Forbidden
    );
    // A new connection is no longer offered the bit.
    assert_eq!(
        td.handle().offered(features::OFFERED) & features::CONTROL,
        0
    );
    td.handle()
        .post(ActorMsg::ControlSettings(ControlSettings::default()));
    eventually("the calls on again", || {
        open(&td, "work", Rights::READ_SCREEN).is_ok()
    });
    assert_ne!(
        td.handle().offered(features::OFFERED) & features::CONTROL,
        0
    );
}

#[test]
fn a_control_attachment_hears_the_events_of_its_own_session_only() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        ..TestOptions::default()
    })
    .unwrap();
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    let other = td.connect();
    let (_, q) = session(&other, "other");
    let (c, _) = open(&td, "work", Rights::READS).unwrap();
    c.send(ControlMsg::EventsSubscribe {
        filter: vec!["*".into(), "shell.*".into()],
    });
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    out(&td, q, &format!("{A}$ {B}"));
    out(&td, p, &format!("{A}$ {B}"));
    let parse = |json: &str| Event::from_json(json, &EventLimits::default()).expect("an event");
    c.expect("the prompt of its pane", |m| {
        matches!(m, ControlMsg::EventNotice { json } if parse(json).kind == EventKind::ShellPrompt)
    });
    // A new session and its client are not told to it.
    let late = td.connect();
    let _ = session(&late, "third");
    out(&td, q, "more\r\n");
    for e in c.drain(QUIET) {
        if let TestEvent::Msg(Message::Control(ControlMsg::EventNotice { json })) = e {
            let e = parse(&json);
            assert_eq!(e.pane.as_ref().map(|x| x.id), Some(p.0), "{json}");
        }
    }
    // Without the right to read the screen it may not follow events.
    let (blind, _) = open(&td, "work", Rights::READ_HISTORY).unwrap();
    blind.send(ControlMsg::EventsSubscribe {
        filter: vec!["*".into()],
    });
    let ControlMsg::Error { code, .. } =
        blind.expect("Error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert_eq!(code, ErrorCode::Forbidden);
}

#[test]
fn the_default_rights_write_and_a_configuration_can_leave_writing_out() {
    let s = ControlSettings::from_config(&crabitty_config::remote::SessiondControl::default());
    assert_eq!(s.grant(), Rights::ALL);
    let (td, _) = daemon(false);
    let (_, p) = detached(&td, "work");
    let (c, r) = open_on(&td, "work", ALL);
    assert_eq!(r.unwrap().1, Rights(Rights::READS));
    assert_eq!(
        refusal(send(&c, p, SendMode::Raw, b"x")),
        Refusal::Forbidden
    );
}

#[test]
fn control_settings_reloaded_while_the_daemon_starts_are_not_lost() {
    let (td, _) = daemon(false);
    let _ = detached(&td, "work");
    let watch = crate::control::ControlWatch::default();
    let actor = OnceLock::new();
    let off = ControlSettings {
        enabled: false,
        ..ControlSettings::default()
    };
    // A reload before the actor can be reached: kept, nothing posted.
    watch.reloaded(&actor, off);
    assert!(open(&td, "work", ALL).is_ok());
    // The start posts it.
    let _ = actor.set(td.handle().clone());
    watch.started(td.handle());
    eventually("the calls turned off", || {
        matches!(open(&td, "work", ALL), Err((ErrorCode::Forbidden, _)))
    });
    // With the actor reachable, a reload is posted at once and nothing
    // waits for a start.
    watch.reloaded(&actor, ControlSettings::default());
    eventually("the calls on again", || open(&td, "work", ALL).is_ok());
    watch.started(td.handle());
    std::thread::sleep(Duration::from_millis(100));
    assert!(open(&td, "work", ALL).is_ok());
}

mod calls;
mod plugin;
mod tokens;

// ------------------------------------------------ another account's program

use crabitty_config::sharing::{AccountState, ResolvedAccount, ShareRole};
use crabitty_session_transport::{PeerInfo, PeerKind, Scope};

/// The account of the guests below.
const DANA: u32 = 61_101;

/// The owner's list in force becomes: `dana` with `role` and, if given,
/// these sessions; applied when the next message of `c` is answered.
fn list(td: &TestDaemon, c: &TestConn, entry: Option<(ShareRole, Option<&[&str]>)>) {
    let resolved = entry
        .map(|(role, sessions)| ResolvedAccount {
            user: "dana".into(),
            uid: Some(DANA),
            id: Some(crabitty_config::sharing::AccountId::Uid(DANA)),
            role,
            sessions: sessions.map(|s| s.iter().map(|n| (*n).to_owned()).collect()),
            state: AccountState::Active,
        })
        .into_iter()
        .collect();
    td.handle()
        .post(ActorMsg::Sharing(crate::sharing::ListUpdate {
            seq: crate::sharing::next_seq(),
            refresh: false,
            accounts: Vec::new(),
            resolved,
        }));
    ping(c);
}

/// Waits until the actor answered everything `c` sent before.
fn ping(c: &TestConn) {
    let nonce = u64::from(next_call());
    c.send(ControlMsg::Ping { nonce });
    c.expect(
        "Pong",
        |m| matches!(m, ControlMsg::Pong { nonce: n } if *n == nonce),
    );
}

/// A connection of `dana` as the shared socket's accept path makes it,
/// with the features a guest's hello ends with (the control calls among
/// them). Its transport's copy of the role is `role`.
fn dana(td: &TestDaemon, role: Role) -> TestConn {
    let c = td.connect_with(
        ClientKind::Ctl,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        PeerInfo {
            kind: PeerKind::Shared,
            admin: false,
            pid: Some(4242),
            uid: Some(DANA),
            bridge_addr: None,
            device: None,
            role_ceiling: role,
            scope: Scope::All,
            account: Some("dana".into()),
            account_id: Some(crabitty_session_transport::AccountId::Uid(DANA)),
            integrity: None,
        },
    );
    ping(&c);
    c
}

fn guest_daemon(entry: (ShareRole, Option<&[&str]>)) -> (TestDaemon, Arc<Log>, TestConn) {
    let (td, log) = daemon(true);
    let owner = td.connect();
    list(&td, &owner, Some(entry));
    (td, log, owner)
}

fn run_call(c: &TestConn, pane: PaneId, command: &str) -> Result<ControlMsg, (Refusal, String)> {
    let call = next_call();
    c.send(ControlMsg::PaneRun {
        call,
        pane,
        command: command.into(),
        timeout_ms: 1000,
        max_output: 0,
    });
    match c.expect("the answer to the run", |m| {
        matches!(m,
            ControlMsg::PaneRan { call: n, .. } | ControlMsg::CallError { call: n, .. } if *n == call)
    }) {
        ControlMsg::CallError { name, message, .. } => Err((name, message)),
        other => Ok(other),
    }
}

/// The error of an open, or a panic.
fn open_error(c: &TestConn, target: SessionTarget, token: Option<[u8; 32]>) -> ControlMsg {
    c.send(ControlMsg::ControlOpen {
        session: target,
        token: token.map(crabitty_session_proto::token::TokenValue::from_bytes),
        want: Rights::ALL,
        label: "probe".into(),
    });
    c.expect("the refusal of the open", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    })
}

#[test]
fn a_read_write_account_types_into_its_sessions_and_is_logged_by_name() {
    let (td, log, _owner) = guest_daemon((ShareRole::ReadWrite, Some(&["work"])));
    let (_, p) = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    let (_, rights, _) = open_with(&g, "work", ALL, "script").unwrap();
    // What the owner's programs get without a token, never more.
    assert_eq!(rights, Rights::ALL);
    assert_eq!(send(&g, p, SendMode::Raw, b"ls\r"), Ok(3));
    assert_eq!(written(&td, p, 3), b"ls\r");
    capture(&g, p, CaptureWhat::Screen).unwrap();
    // The records name the account; the transport is the shared socket.
    let opens = log.of(AccessAction::ControlOpen);
    let (r, _) = opens.last().unwrap();
    assert_eq!(
        (r.transport, r.uid, r.detail.as_deref()),
        (PeerKind::Shared, Some(DANA), Some("dana"))
    );
    let sends = log.of(AccessAction::ControlSend);
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0.detail.as_deref(), Some("dana"));
    assert_eq!(sends[0].0.uid, Some(DANA));
}

#[test]
fn a_read_only_account_reads_and_is_refused_every_write_for_its_role() {
    let (td, log, _owner) = guest_daemon((ShareRole::ReadOnly, None));
    let (_, p) = detached(&td, "work");
    let g = dana(&td, Role::ReadOnly);
    let (_, rights, _) = open_with(&g, "work", ALL, "script").unwrap();
    assert_eq!(rights, Rights(Rights::READS));
    let why = crate::control::NO_WRITE_GUEST.to_owned();
    assert_eq!(
        send(&g, p, SendMode::Raw, b"x"),
        Err((Refusal::Forbidden, why.clone()))
    );
    assert_eq!(
        run_call(&g, p, "ls").unwrap_err(),
        (Refusal::Forbidden, why)
    );
    assert!(td.scripts().written(p).is_empty());
    assert!(log.of(AccessAction::ControlSend).is_empty());
    // The reading calls work: the screen, earlier rows, command records,
    // a wait.
    capture(&g, p, CaptureWhat::Screen).unwrap();
    capture(&g, p, CaptureWhat::Tail { rows: 5 }).unwrap();
    let call = next_call();
    g.send(ControlMsg::CommandsRequest {
        call,
        pane: p,
        after: 0,
        max: 8,
    });
    assert!(matches!(answer(&g, call), ControlMsg::CommandsReply { .. }));
    let call = next_call();
    g.send(ControlMsg::PaneWait {
        call,
        pane: p,
        until: vec![crabitty_session_proto::control::WaitFor::Silence { ms: 250 }],
        timeout_ms: 5000,
    });
    let got = g.expect("the wait's answer", |m| {
        matches!(m, ControlMsg::PaneWaited { call: n, .. } | ControlMsg::CallError { call: n, .. } if *n == call)
    });
    assert!(matches!(got, ControlMsg::PaneWaited { .. }), "{got:?}");
}

#[test]
fn a_session_outside_the_scope_answers_as_one_that_does_not_exist() {
    let (td, _log, _owner) = guest_daemon((ShareRole::ReadWrite, Some(&["work"])));
    let (build, _) = detached(&td, "build");
    let _ = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    let missing = open_error(&g, SessionTarget::Name("nosuch".into()), None);
    for target in [
        SessionTarget::Name("build".into()),
        SessionTarget::Name("bu".into()),
        SessionTarget::Id(build),
    ] {
        assert_eq!(open_error(&g, target, None), missing);
    }
    assert!(matches!(
        missing,
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            about: ErrorAbout::Request,
            ..
        }
    ));
    // The session it was given opens.
    open_with(&g, "work", ALL, "").unwrap();
}

#[test]
fn a_token_on_another_accounts_connection_is_refused_before_anything_else() {
    let (td, log, _owner) = guest_daemon((ShareRole::ReadWrite, None));
    let _ = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    // Before the session is looked at: a session that does not exist gets
    // the same answer as one that does.
    for target in ["work", "nosuch"] {
        let m = open_error(&g, SessionTarget::Name(target.into()), Some([7; 32]));
        let ControlMsg::Error { code, message, .. } = m else {
            panic!("{m:?}")
        };
        assert_eq!(code, ErrorCode::Forbidden);
        assert_eq!(message, GUEST_TOKEN);
    }
    assert!(
        log.of(AccessAction::ControlOpen)
            .iter()
            .all(|(r, _)| r.uid != Some(DANA))
    );
    // And a guest makes, lists and ends no token.
    for m in [
        ControlMsg::TokenList,
        ControlMsg::TokenRevoke { name: "ci".into() },
        ControlMsg::TokenMint {
            name: "mine".into(),
            rights: Rights::ALL,
            session: None,
            life_s: 60,
        },
    ] {
        g.send(m);
        let got = g.expect("a refusal", |m| matches!(m, ControlMsg::Error { .. }));
        assert!(
            matches!(&got, ControlMsg::Error { code: ErrorCode::Forbidden, message, .. }
                if message == crate::conn::GUEST_REFUSED),
            "{got:?}"
        );
    }
}

#[test]
fn what_another_accounts_control_connection_may_never_do() {
    let (td, _log, owner) = guest_daemon((ShareRole::ReadWrite, Some(&["work"])));
    let _ = session(&owner, "work");
    let g = dana(&td, Role::ReadWrite);
    let (id, _, _) = open_with(&g, "work", ALL, "script").unwrap();
    // The owner's window lists it, by the account's name.
    let listed = owner.expect(
        "the list",
        |m| matches!(m, ControlMsg::ControlNotice { controls, .. } if !controls.is_empty()),
    );
    let ControlMsg::ControlNotice { controls, .. } = listed else {
        unreachable!()
    };
    let me = controls.iter().find(|c| c.control == id).unwrap();
    assert_eq!(
        (me.transport, me.who.as_deref()),
        (ControlTransport::Shared, Some("dana"))
    );
    // It disconnects no program, subscribes to no event, starts no
    // session, sends no intent (a control connection sends none), and is
    // never told who controls the session.
    let (other, r) = open_on(&td, "work", Rights::READS);
    let (other_id, _, _) = r.unwrap();
    for m in [
        ControlMsg::ControlKick { control: other_id },
        ControlMsg::EventsSubscribe { filter: vec![] },
        ControlMsg::NewSession {
            name: Some("mine".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        },
        ControlMsg::Intent {
            id: 1,
            rev: 0,
            intent: crabitty_session_proto::intent::Intent::Equalize {
                tab: crabitty_session_proto::ids::TabId(1),
            },
        },
    ] {
        g.send(m);
        let got = g.expect("a refusal", |m| matches!(m, ControlMsg::Error { .. }));
        assert!(
            matches!(
                &got,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{got:?}"
        );
    }
    assert!(!other.closed_within(QUIET));
    let seen = g.drain(QUIET);
    assert!(notices(&seen).is_empty(), "{seen:?}");
}

#[test]
fn taking_an_accounts_access_away_closes_its_control_connection_and_says_why() {
    for (change, why) in [
        (None, "dana: removed from the list"),
        (Some((ShareRole::ReadOnly, None)), "dana: role lowered"),
        (
            Some((ShareRole::ReadWrite, Some(&["build"][..]))),
            "dana: out of scope after a change of the list",
        ),
    ] {
        let (td, log, owner) = guest_daemon((ShareRole::ReadWrite, None));
        let (_, p) = detached(&td, "work");
        let _ = detached(&td, "build");
        let g = dana(&td, Role::ReadWrite);
        let (id, _, _) = open_with(&g, "work", ALL, "script").unwrap();
        // A wait in flight is answered, not dropped.
        let call = next_call();
        g.send(ControlMsg::PaneWait {
            call,
            pane: p,
            until: vec![crabitty_session_proto::control::WaitFor::Text {
                text: "never".into(),
                scope: crabitty_session_proto::control::TextScope::New,
            }],
            timeout_ms: 60_000,
        });
        ping(&g);
        list(&td, &owner, change);
        let got = answer(&g, call);
        assert!(
            matches!(&got, ControlMsg::CallError { name: Refusal::Forbidden, message, .. }
                if message == ACCESS_TAKEN),
            "{why}: {got:?}"
        );
        g.expect("Bye", |m| {
            matches!(
                m,
                ControlMsg::Bye {
                    reason: ByeReason::Kicked
                }
            )
        });
        assert!(g.closed_within(Duration::from_secs(5)), "{why}");
        let closes = log.of(AccessAction::ControlClose);
        let (r, _) = closes
            .iter()
            .find(|(r, _)| r.control.as_ref().unwrap().control == id)
            .expect("the close record");
        assert_eq!(r.detail.as_deref(), Some(why));
        assert_eq!(r.uid, Some(DANA));
    }
}

#[test]
fn a_write_that_waits_for_the_log_is_never_typed_once_access_is_gone() {
    let (td, log, owner) = guest_daemon((ShareRole::ReadWrite, None));
    let (_, p) = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    open_with(&g, "work", ALL, "script").unwrap();
    log.full.store(true, Ordering::Release);
    let first = next_call();
    g.send(ControlMsg::PaneSend {
        call: first,
        pane: p,
        mode: SendMode::Raw,
        bytes: b"rm -rf build\r".to_vec(),
    });
    // A second write waits behind the first.
    let second = next_call();
    g.send(ControlMsg::PaneSend {
        call: second,
        pane: p,
        mode: SendMode::Raw,
        bytes: b"y\r".to_vec(),
    });
    ping(&g);
    list(&td, &owner, None);
    for call in [first, second] {
        let got = answer(&g, call);
        assert!(
            matches!(&got, ControlMsg::CallError { name: Refusal::Forbidden, message, .. }
                if message == ACCESS_TAKEN),
            "{got:?}"
        );
    }
    log.full.store(false, Ordering::Release);
    std::thread::sleep(QUIET);
    assert!(td.scripts().written(p).is_empty());
    // The write whose bytes were built is on the record as refused.
    let refused = log.of(AccessAction::ControlRefused);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].0.detail.as_deref(), Some("dana: forbidden"));
}

#[test]
fn the_list_changes_before_a_later_write_of_the_account_is_looked_at() {
    // Both messages are on the actor's queue, the list's first: the
    // connection is closed in the turn that applies the list, so the write
    // never finds an open attachment (`guest_may_still_write`).
    let (td, log, _owner) = guest_daemon((ShareRole::ReadWrite, None));
    let (_, p) = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    open_with(&g, "work", ALL, "script").unwrap();
    td.handle()
        .post(ActorMsg::Sharing(crate::sharing::ListUpdate {
            seq: crate::sharing::next_seq(),
            refresh: false,
            accounts: Vec::new(),
            resolved: vec![ResolvedAccount {
                user: "dana".into(),
                uid: Some(DANA),
                id: Some(crabitty_config::sharing::AccountId::Uid(DANA)),
                role: ShareRole::ReadOnly,
                sessions: None,
                state: AccountState::Active,
            }],
        }));
    g.send(ControlMsg::PaneSend {
        call: next_call(),
        pane: p,
        mode: SendMode::Raw,
        bytes: b"x".to_vec(),
    });
    g.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )
    });
    assert!(g.closed_within(Duration::from_secs(5)));
    std::thread::sleep(QUIET);
    assert!(td.scripts().written(p).is_empty());
    assert!(log.of(AccessAction::ControlSend).is_empty());
}

#[test]
fn other_accounts_have_their_own_control_pool() {
    let (td, log, _owner) = guest_daemon((ShareRole::ReadOnly, None));
    let _ = detached(&td, "work");
    // A guest connection never uses the door past the client limit; the
    // guests' own connection limit (4 an account) would refuse a fifth
    // connection of dana, so each attachment here is of an account of its
    // own.
    let mut guests = Vec::new();
    for _ in 0..crate::sharing::GUEST_CONTROLS_PER_SESSION {
        let g = td.connect_guest(ClientKind::Ctl, Role::ReadOnly, &["work"]);
        ping(&g);
        open_with(&g, "work", Rights::READS, "").unwrap();
        guests.push(g);
    }
    let late = td.connect_guest(ClientKind::Ctl, Role::ReadOnly, &["work"]);
    ping(&late);
    let (code, message) = open_with(&late, "work", Rights::READS, "").unwrap_err();
    assert_eq!(code, ErrorCode::Limit);
    assert_eq!(
        message,
        crate::limits::LimitRefusal::GuestControlsPerSession(8).to_string()
    );
    assert!(message.contains('8'), "{message}");
    assert!(
        log.of(AccessAction::Refused)
            .iter()
            .any(|(r, _)| { r.detail.as_deref() == Some("guest control limit") })
    );
    // The owner's programs find every place of their own pool.
    let mut mine = Vec::new();
    for _ in 0..8 {
        let (c, r) = open_on(&td, "work", Rights::READS);
        r.unwrap();
        mine.push(c);
    }
    let (_, r) = open_on(&td, "work", Rights::READS);
    assert_eq!(r.unwrap_err().0, ErrorCode::Limit);
}

#[test]
fn a_rename_that_takes_the_session_out_of_scope_closes_the_accounts_program() {
    let (td, log, owner) = guest_daemon((ShareRole::ReadWrite, Some(&["work"])));
    let _ = detached(&td, "work");
    let g = dana(&td, Role::ReadWrite);
    let (id, _, _) = open_with(&g, "work", ALL, "script").unwrap();
    owner.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("work".into()),
        name: "elsewhere".into(),
    });
    g.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )
    });
    assert!(g.closed_within(Duration::from_secs(5)));
    let closes = log.of(AccessAction::ControlClose);
    let (r, _) = closes
        .iter()
        .find(|(r, _)| r.control.as_ref().unwrap().control == id)
        .expect("the close record");
    assert_eq!(r.detail.as_deref(), Some("dana: out of scope after rename"));
}
