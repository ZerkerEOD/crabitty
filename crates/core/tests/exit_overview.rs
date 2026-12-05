//! The overview end to end below the window: the model asks a daemon for
//! its tree and a pane's screen through a connector's overview link, and
//! shows what came back.
//!
//! The world: a `TestDaemon` (scripted panes) on a private socket. The
//! connector here is a test double that speaks the session protocol to
//! that socket on the link's calls (the GUI's real connector does the same
//! on a thread; it is tested in the GUI crate): `TreeRequest` when the
//! daemon offers the overview, else `ListSessions`, and `PanePeek`. It
//! never starts a daemon. Nothing opens a window.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_core::overview_model::{
    NO_PREVIEW_OLDER, NodeKind, Overview, OverviewEffect, OverviewKey, PaneSource, PreviewOk,
};
use crabitty_core::session::{
    AttachTarget, OVERVIEW_NOT_RUNNING, OVERVIEW_UNAVAILABLE, OverviewAnswer, OverviewLink,
    OverviewPeek, OverviewTarget, OverviewTree, Role, SessionConnector, SessionInfo, SessionLink,
    ViewMode,
};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ClientKind, ControlMsg};
use crabitty_session_proto::{Decoder, Encoder, Limits, MIN_MAX_FRAME, Message, features};
use crabitty_session_transport::{Autostart, Endpoint, Transport, TransportError};
use crabitty_sessiond::testing::{TestConn, TestDaemon, attach_params};
use crabitty_vt_core::grid::Color;

const WAIT: Duration = Duration::from_secs(10);

// ------------------------------------------------------------ the wire

/// The client side of a session-protocol connection as whole control
/// messages.
struct Wire {
    t: Box<dyn Transport>,
    dec: Decoder,
    enc: Encoder,
    features: u64,
}

impl Wire {
    fn open(endpoint: &Endpoint, offered: u64) -> Result<Self, String> {
        let t =
            crabitty_session_transport::connect_local(endpoint, Autostart::Never).map_err(|e| {
                match e {
                    TransportError::NotRunning => OVERVIEW_NOT_RUNNING.to_owned(),
                    e => e.to_string(),
                }
            })?;
        let mut w = Self {
            t,
            dec: Decoder::new(Limits::default()),
            enc: Encoder::new(MIN_MAX_FRAME, false),
            features: 0,
        };
        w.send(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit-overview".into(),
            client_kind: ClientKind::Gui,
            features: offered,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: MIN_MAX_FRAME,
            resume: false,
        })?;
        match w.expect(|m| matches!(m, ControlMsg::ServerHello { .. }))? {
            ControlMsg::ServerHello { features: f, .. } => {
                w.dec.set_features(f);
                w.features = f;
                Ok(w)
            }
            _ => unreachable!(),
        }
    }

    fn send(&mut self, m: ControlMsg) -> Result<(), String> {
        let mut out = Vec::new();
        self.enc
            .encode(&Message::Control(m), &mut out)
            .map_err(|e| e.to_string())?;
        self.t.write_all(&out).map_err(|e| e.to_string())?;
        self.t.flush().map_err(|e| e.to_string())
    }

    /// The first control message `f` accepts; an `Error` is its message.
    fn expect(&mut self, f: impl Fn(&ControlMsg) -> bool) -> Result<ControlMsg, String> {
        let mut buf = [0u8; 16 << 10];
        loop {
            while let Some(m) = self.dec.next().map_err(|e| e.to_string())? {
                match m {
                    Message::Control(c) if f(&c) => return Ok(c),
                    Message::Control(ControlMsg::Error { message, .. }) => return Err(message),
                    _ => {}
                }
            }
            let n = self.t.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the connection ended".into());
            }
            self.dec.push(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }
}

// ------------------------------------------------------- the connector

#[derive(Default)]
struct CountWaker(AtomicU64);

impl Waker for CountWaker {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A connector whose overview links speak to `endpoint`, offering
/// `offered` in their hello.
struct Double {
    endpoint: Endpoint,
    offered: u64,
}

impl SessionConnector for Double {
    fn list(&self, _: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        Err("not used".into())
    }

    fn overview(
        &self,
        target: OverviewTarget,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        assert_eq!(target, OverviewTarget::Local, "only the local daemon here");
        Ok(Box::new(Link {
            endpoint: self.endpoint.clone(),
            offered: self.offered,
            wire: None,
            answers: Vec::new(),
            waker,
        }))
    }

    fn attach(
        &self,
        _: AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("not used".into())
    }
}

/// A connector without the overview: the trait's default.
struct Older;

impl SessionConnector for Older {
    fn list(&self, _: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        Ok(Vec::new())
    }

    fn attach(
        &self,
        _: AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("not used".into())
    }
}

/// Carries each request out at once (a test may block) and keeps the
/// answer for `take_answers`.
struct Link {
    endpoint: Endpoint,
    offered: u64,
    wire: Option<Wire>,
    answers: Vec<OverviewAnswer>,
    waker: Arc<dyn Waker>,
}

impl Link {
    fn wire(&mut self) -> Result<&mut Wire, String> {
        if self.wire.is_none() {
            self.wire = Some(Wire::open(&self.endpoint, self.offered)?);
        }
        Ok(self.wire.as_mut().unwrap())
    }

    fn tree(&mut self, dormant: bool) -> Result<OverviewTree, String> {
        let w = self.wire()?;
        if w.features & features::OVERVIEW == 0 {
            w.send(ControlMsg::ListSessions { dormant })?;
            return match w.expect(|m| matches!(m, ControlMsg::SessionList { .. }))? {
                ControlMsg::SessionList { sessions } => Ok(OverviewTree::Flat(sessions)),
                _ => unreachable!(),
            };
        }
        w.send(ControlMsg::TreeRequest { dormant })?;
        match w.expect(|m| matches!(m, ControlMsg::SessionTree { .. }))? {
            ControlMsg::SessionTree {
                mut sessions,
                truncated,
            } => {
                for s in &mut sessions {
                    s.sanitize();
                }
                Ok(OverviewTree::Tree {
                    sessions,
                    truncated,
                })
            }
            _ => unreachable!(),
        }
    }

    fn peek(&mut self, session: SessionId, pane: PaneId) -> Result<OverviewPeek, String> {
        let w = self.wire()?;
        if w.features & features::OVERVIEW == 0 {
            return Err(NO_PREVIEW_OLDER.into());
        }
        w.send(ControlMsg::PanePeek {
            call: 1,
            session,
            pane,
        })?;
        match w.expect(|m| matches!(m, ControlMsg::PanePeeked { .. }))? {
            ControlMsg::PanePeeked {
                cols,
                rows,
                container,
                ..
            } => {
                let d = crabitty_session_proto::snapshot::decode(&container, &Limits::default())
                    .map_err(|e| e.to_string())?;
                let terminal = crabitty_vt_core::Terminal::restore_state_mode(
                    &d.state,
                    crabitty_vt_core::Config::default(),
                    crabitty_vt_core::snapshot::RestoreMode::Display,
                )
                .map_err(|e| format!("{e:?}"))?;
                Ok(OverviewPeek {
                    cols,
                    rows,
                    terminal: Box::new(terminal),
                })
            }
            _ => unreachable!(),
        }
    }
}

impl OverviewLink for Link {
    fn ask_tree(&mut self, dormant: bool) {
        let a = self.tree(dormant);
        self.answers.push(OverviewAnswer::Tree(a));
        self.waker.wake();
    }

    fn ask_peek(&mut self, session: SessionId, pane: PaneId) {
        let result = self.peek(session, pane);
        self.answers.push(OverviewAnswer::Peek {
            session,
            pane,
            result,
        });
        self.waker.wake();
    }

    fn take_answers(&mut self) -> Vec<OverviewAnswer> {
        std::mem::take(&mut self.answers)
    }
}

// ------------------------------------------------------------ the world

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A new session of `c` (attached): its id and its first pane.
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
        ControlMsg::Attached {
            session, layout, ..
        } => (session, layout.tabs[0].focused),
        other => panic!("{other:?}"),
    }
}

/// Waits until `pane`'s screen on the daemon shows `needle`.
fn shown(td: &TestDaemon, pane: PaneId, needle: &str) {
    let end = Instant::now() + WAIT;
    loop {
        let on = td.handle().panes().get(pane).is_some_and(|h| {
            let p = h.pane();
            let t = p.lock();
            (0..t.size().rows).any(|r| {
                t.grid()
                    .active_row(r)
                    .is_some_and(|row| row.text().contains(needle))
            })
        });
        if on {
            return;
        }
        assert!(Instant::now() < end, "{needle:?} never showed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The overview's caller in miniature: carries the effects out through
/// the connector and feeds the answers back. Returns the preview's
/// terminal when one arrived.
struct Caller {
    model: Overview,
    links: Vec<(OverviewTarget, Box<dyn OverviewLink>)>,
    shown: Option<Box<crabitty_vt_core::Terminal>>,
    waker: Arc<CountWaker>,
}

impl Caller {
    fn new() -> Self {
        Self {
            model: Overview::new(None, false, None),
            links: Vec::new(),
            shown: None,
            waker: Arc::new(CountWaker::default()),
        }
    }

    fn run(&mut self, c: &dyn SessionConnector, effects: Vec<OverviewEffect>) {
        for e in effects {
            match e {
                OverviewEffect::Connect(t) => {
                    let waker: Arc<dyn Waker> = self.waker.clone();
                    match c.overview(t.clone(), waker) {
                        Ok(l) => self.links.push((t, l)),
                        Err(why) => {
                            let more = self.model.tree_arrived(&t, Err(why), now_ms());
                            self.run(c, more);
                        }
                    }
                }
                OverviewEffect::AskTree(t) => {
                    if let Some((_, l)) = self.links.iter_mut().find(|(x, _)| *x == t) {
                        l.ask_tree(true);
                    }
                }
                OverviewEffect::AskPreview(PaneSource::Remote {
                    daemon,
                    session,
                    pane,
                }) => {
                    if let Some((_, l)) = self.links.iter_mut().find(|(x, _)| *x == daemon) {
                        l.ask_peek(session, pane);
                    }
                }
                _ => {}
            }
        }
        // What the links answered.
        let mut more = Vec::new();
        for (t, l) in &mut self.links {
            for a in l.take_answers() {
                match a {
                    OverviewAnswer::Tree(r) => {
                        more.extend(self.model.tree_arrived(t, r, now_ms()));
                    }
                    OverviewAnswer::Peek {
                        session,
                        pane,
                        result,
                    } => {
                        let source = PaneSource::Remote {
                            daemon: t.clone(),
                            session,
                            pane,
                        };
                        let ok = result.as_ref().map(|p| PreviewOk {
                            cols: p.cols,
                            rows: p.rows,
                        });
                        if self
                            .model
                            .preview_arrived(&source, ok.map_err(Clone::clone))
                        {
                            self.shown = result.ok().map(|p| p.terminal);
                        }
                    }
                    // This double's links send neither.
                    OverviewAnswer::Shown(_) | OverviewAnswer::RaiseDone { .. } => {}
                }
            }
        }
        if !more.is_empty() {
            self.run(c, more);
        }
    }

    fn select(&mut self, c: &dyn SessionConnector, id: &str) {
        let i = self
            .model
            .rows()
            .iter()
            .position(|r| r.id.0 == id)
            .unwrap_or_else(|| panic!("no row {id}"));
        let e = self.model.select_row(i);
        self.run(c, e);
    }

    fn row_titles(&self) -> Vec<String> {
        self.model
            .rows()
            .iter()
            .map(|r| format!("{}{}", "  ".repeat(r.depth.into()), r.title))
            .collect()
    }
}

fn red_cell(t: &crabitty_vt_core::Terminal, needle: &str) -> Color {
    let at = (0..t.size().rows)
        .find(|r| {
            t.grid()
                .active_row(*r)
                .is_some_and(|row| row.text().contains(needle))
        })
        .unwrap_or_else(|| panic!("{needle:?} is not on the preview"));
    let row = t.grid().active_row(at).unwrap();
    row.cells()
        .find(|c| !c.cell().is_empty())
        .map(|c| c.style().fg)
        .unwrap()
}

// ------------------------------------------------------------- the tests

#[test]
fn the_tree_of_a_daemon_arrives_and_is_shown() {
    let td = TestDaemon::scripted().expect("test daemon");
    let owner = td.connect();
    let (sid, pane) = session(&owner, "work");
    td.scripts()
        .output(pane, b"\x1b[31mred words\x1b[0m and plain\r\n");
    shown(&td, pane, "red words");
    let c = Double {
        endpoint: td.endpoint(),
        offered: features::OFFERED & !features::ZSTD,
    };
    let mut caller = Caller::new();
    let start = caller.model.start();
    caller.run(&c, start);
    let rows = caller.row_titles();
    let base = format!("d:local/s{}", sid.0);
    let s = caller
        .model
        .rows()
        .iter()
        .find(|r| r.id.0 == base)
        .unwrap_or_else(|| panic!("the session is not listed: {rows:?}"));
    assert_eq!(s.title, "work");
    assert!(matches!(s.kind, NodeKind::Session { .. }));
    assert!(s.detail.contains("1 client"), "{}", s.detail);
    // Expanded, it shows its tab and pane, and the pane's preview comes
    // from a peek: the screen in its colours.
    caller.select(&c, &base);
    let e = caller.model.key(OverviewKey::Right);
    caller.run(&c, e);
    let pane_row = format!("{base}/p{}", pane.0);
    caller.select(&c, &pane_row);
    let p = caller.model.preview().expect("a preview");
    assert!(p.ready, "{p:?}");
    assert!(p.header.contains("80\u{d7}24"), "{}", p.header);
    let t = caller.shown.as_ref().expect("the preview's terminal");
    assert_eq!(red_cell(t, "red words"), Color::Palette(1));
    assert!(caller.waker.0.load(Ordering::Relaxed) > 0, "the link woke");
    // A connector without the overview refuses in one sentence.
    let waker: Arc<dyn Waker> = Arc::new(CountWaker::default());
    assert_eq!(
        Older
            .overview(OverviewTarget::Local, waker)
            .err()
            .as_deref(),
        Some(OVERVIEW_UNAVAILABLE)
    );
}

#[test]
fn falls_back_to_the_flat_list_without_the_bit() {
    let td = TestDaemon::scripted().expect("test daemon");
    let owner = td.connect();
    let (sid, _) = session(&owner, "older");
    let c = Double {
        endpoint: td.endpoint(),
        offered: features::OFFERED & !features::ZSTD & !features::OVERVIEW,
    };
    let mut caller = Caller::new();
    let start = caller.model.start();
    caller.run(&c, start);
    let rows = caller.row_titles();
    assert!(
        rows.iter().any(|r| r.trim() == NO_PREVIEW_OLDER),
        "{rows:?}"
    );
    let base = format!("d:local/s{}", sid.0);
    let s = caller
        .model
        .rows()
        .iter()
        .find(|r| r.id.0 == base)
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!(s.title, "older");
    assert!(!s.expandable, "a leaf without tabs or panes");
    caller.select(&c, &base);
    let p = caller.model.preview().unwrap();
    assert_eq!(p.source, None);
    assert_eq!(p.error.as_deref(), Some(NO_PREVIEW_OLDER));
    assert!(caller.shown.is_none());
}

#[test]
fn the_local_daemon_is_never_started() {
    let td = TestDaemon::scripted().expect("test daemon");
    // A private folder with no daemon's folder in it.
    let root = crabitty_sessiond::testing::private_root().unwrap();
    let path = root.join("run").join("nobody.sock");
    let c = Double {
        endpoint: Endpoint { path },
        offered: features::OFFERED & !features::ZSTD,
    };
    let mut caller = Caller::new();
    let start = caller.model.start();
    // The overview connects to the local daemon when it opens, and to
    // nothing else.
    assert!(
        start
            .iter()
            .filter(|e| matches!(e, OverviewEffect::Connect(_)))
            .eq([&OverviewEffect::Connect(OverviewTarget::Local)]),
        "{start:?}"
    );
    caller.run(&c, start);
    let rows = caller.row_titles();
    assert!(
        rows.iter().any(|r| r.trim() == OVERVIEW_NOT_RUNNING),
        "{rows:?}"
    );
    assert!(!root.join("run").exists(), "a daemon's folder was made");
    // Asking again does not start it either.
    let e = caller.model.key(OverviewKey::Refresh);
    caller.run(&c, e);
    assert!(!root.join("run").exists());
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}
