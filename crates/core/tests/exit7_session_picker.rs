//! Exit test E12, `exit7_session_picker` (mobile spec 18.7, 20.4;
//! supporter-services 6.5, 7.7, 15 "Connect"): the desktop session picker
//! lists the paired daemons the local daemon reports in `KnownDaemons`,
//! offers each paired path, and attaches to a paired daemon through the
//! local daemon's `Dial`; a daemon whose key changed has one row whose only
//! action is "pair again", and nothing is dialled for it.
//!
//! The world: a `TestDaemon` (the local daemon, its own connection code on
//! a private socket) whose dialler is scripted: it answers `KnownDaemons`
//! with three paired daemons and, for a `Dial`, records the target, answers
//! `Dialed` and plays the remote daemon on the spliced connection (the
//! inner hello and `ListSessions`). The window's connector speaks the
//! session protocol to that socket as the GUI executable's does: the
//! picker rows come from the wire answer, and listing a paired daemon's
//! sessions dials it through the local daemon.
//!
//! Headless: the window runs over the generated test fonts and the
//! recording host (no display, no GPU).

#![cfg(target_os = "linux")]

mod support;

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::launch::PairedVia;
use crabitty_core::pairing_ui::{PageKind, PageOpener};
use crabitty_core::session::{AttachTarget, Role, SessionConnector, SessionLink, ViewMode};
use crabitty_core::session_picker::KnownDaemon;
use crabitty_core::{InputEvent, KeyInput, Waker};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, DialTarget, ErrorAbout, ErrorCode, KnownDaemonInfo,
    LimitSummary, SessionInfo,
};
use crabitty_session_proto::{Decoder, Encoder, Limits, MIN_MAX_FRAME, Message, features};
use crabitty_session_transport::{Autostart, Endpoint, PeerInfo, PeerKind, Transport};
use crabitty_sessiond::actor::Ports;
use crabitty_sessiond::msg::DialPort;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
use support::{Harness, config};

const WAIT: Duration = Duration::from_secs(10);

// ------------------------------------------------------------ the world

/// A paired daemon as the scripted local daemon knows it: the
/// `KnownDaemons` entry and the pin the GUI reads from the local
/// daemon's file (its key, its routing id, the key presented last).
struct Paired {
    info: KnownDaemonInfo,
    key: Vec<u8>,
    routing_id: Option<[u8; 16]>,
    presented: Option<[u8; 16]>,
}

fn key_of(b: u8) -> Vec<u8> {
    let mut k = vec![b; 65];
    k[0] = 4;
    k
}

/// buildbox: both paths; tunnelled: hosted only; moved: its key changed
/// (the local daemon kept the mark and the presented key).
fn paired() -> Vec<Paired> {
    let info =
        |b: u8, name: &str, endpoints: &[&str], hosted: bool, role, key_changed| KnownDaemonInfo {
            key_id: [b; 16],
            name: name.into(),
            endpoints: endpoints.iter().map(|e| (*e).to_owned()).collect(),
            broker_url: hosted.then(|| "https://broker.example".to_owned()),
            role,
            notify_epoch: 1,
            rotating: false,
            key_changed,
            ticket_exp_ms: hosted.then_some(4_000_000_000_000),
        };
    vec![
        Paired {
            info: info(
                0xab,
                "buildbox",
                &["192.0.2.7:7420", "[2001:db8::7]:7420"],
                true,
                DeviceRole::ReadWrite,
                false,
            ),
            key: key_of(0xab),
            routing_id: Some([0x1b; 16]),
            presented: None,
        },
        Paired {
            info: info(0xcd, "tunnelled", &[], true, DeviceRole::ReadOnly, false),
            key: key_of(0xcd),
            routing_id: Some([0x1c; 16]),
            presented: None,
        },
        Paired {
            info: info(
                0xef,
                "moved",
                &["192.0.2.8:7420"],
                false,
                DeviceRole::Admin,
                true,
            ),
            key: key_of(0xef),
            routing_id: None,
            presented: Some([0x99; 16]),
        },
    ]
}

/// The fingerprint the picker shows (supporter-services 7.6): `SHA256:`
/// and the key id in standard base64 without padding. The GUI computes
/// it; the core holds no hash.
fn fingerprint(key_id: &[u8; 16]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("SHA256:");
    for chunk in key_id.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

fn session(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(7),
        name: name.into(),
        tabs: 2,
        panes: 3,
        cols: 120,
        rows: 40,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

// ------------------------------------------------- the wire, both sides

/// One side of a session-protocol connection as whole control messages.
struct Wire {
    t: Box<dyn Transport>,
    dec: Decoder,
    enc: Encoder,
}

impl Wire {
    fn new(t: Box<dyn Transport>) -> Self {
        Self {
            t,
            dec: Decoder::new(Limits::default()),
            enc: Encoder::new(MIN_MAX_FRAME, false),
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

    /// The next control message (other messages skipped); `None` at the
    /// end of the stream.
    fn recv(&mut self) -> Result<Option<ControlMsg>, String> {
        let mut buf = [0u8; 16 << 10];
        loop {
            while let Some(m) = self.dec.next().map_err(|e| e.to_string())? {
                if let Message::Control(c) = m {
                    return Ok(Some(c));
                }
            }
            let n = self.t.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(None);
            }
            self.dec.push(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }

    /// The first control message `f` accepts; an `Error` or the end of
    /// the stream is the error.
    fn expect(
        &mut self,
        what: &str,
        f: impl Fn(&ControlMsg) -> bool,
    ) -> Result<ControlMsg, String> {
        loop {
            match self.recv()? {
                Some(m) if f(&m) => return Ok(m),
                Some(ControlMsg::Error { message, .. }) => {
                    return Err(format!("{what}: {message}"));
                }
                Some(_) => {}
                None => return Err(format!("{what}: the connection ended")),
            }
        }
    }

    /// The client's hello (a GUI's features without compression).
    fn client_hello(&mut self) -> Result<(), String> {
        self.send(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit7".into(),
            client_kind: ClientKind::Gui,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: MIN_MAX_FRAME,
            resume: false,
        })?;
        match self.expect("the hello", |m| {
            matches!(
                m,
                ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
            )
        })? {
            ControlMsg::ServerHello { features: f, .. } => {
                self.dec.set_features(f);
                Ok(())
            }
            other => Err(format!("hello refused: {other:?}")),
        }
    }
}

/// What the scripted dialler saw.
#[derive(Default)]
struct Dials {
    /// Every `Dial`: the peer's kind and the target.
    targets: Vec<(PeerKind, DialTarget)>,
    /// The remote daemon's `ListSessions` requests answered.
    listed: usize,
}

/// The local daemon's dialler, scripted.
struct ScriptedDial {
    paired: Vec<Paired>,
    dials: Arc<Mutex<Dials>>,
}

impl ScriptedDial {
    /// The paired daemon a target pins (by its key).
    fn pinned(&self, t: &DialTarget) -> Option<&Paired> {
        let key = match t {
            DialTarget::Tls { daemon_key, .. } | DialTarget::Broker { daemon_key, .. } => {
                daemon_key
            }
        };
        self.paired.iter().find(|p| &p.key == key)
    }
}

impl DialPort for ScriptedDial {
    fn dial(&self, peer: &PeerInfo, target: DialTarget, local: Box<dyn Transport>) {
        self.dials
            .lock()
            .unwrap()
            .targets
            .push((peer.kind, target.clone()));
        let key_id = self.pinned(&target).map(|p| p.info.key_id);
        let dials = Arc::clone(&self.dials);
        // The remote daemon on the splice: the inner hello, then its
        // sessions.
        std::thread::spawn(move || {
            let mut w = Wire::new(local);
            let Some(key_id) = key_id else {
                let _ = w.send(ControlMsg::Error {
                    code: ErrorCode::Failed,
                    message: "no such daemon".into(),
                    about: ErrorAbout::Request,
                });
                return;
            };
            let _ = w.send(ControlMsg::Dialed {
                daemon_key_id: key_id,
            });
            while let Ok(Some(m)) = w.recv() {
                let answer = match m {
                    ControlMsg::ClientHello { features: f, .. } => ControlMsg::ServerHello {
                        version: 1,
                        app_version: "remote".into(),
                        daemon_epoch: Default::default(),
                        host_label: "remote".into(),
                        daemon_key_id: Some(key_id),
                        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                        saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                        features: f & !features::ZSTD,
                        max_frame: MIN_MAX_FRAME,
                        admin: false,
                        role_ceiling: Role::ReadWrite,
                        limits: LimitSummary::default(),
                    },
                    ControlMsg::ListSessions { .. } => {
                        dials.lock().unwrap().listed += 1;
                        ControlMsg::SessionList {
                            sessions: vec![session("remote-work"), session("remote-build")],
                        }
                    }
                    _ => continue,
                };
                if w.send(answer).is_err() {
                    return;
                }
            }
        });
    }

    fn pair_via(&self, _peer: &PeerInfo, _c: ControlMsg) -> ControlMsg {
        ControlMsg::Error {
            code: ErrorCode::Unsupported,
            message: "not in this test".into(),
            about: ErrorAbout::Request,
        }
    }

    fn known_daemons(&self) -> ControlMsg {
        ControlMsg::KnownDaemonsReply {
            daemons: self.paired.iter().map(|p| p.info.clone()).collect(),
        }
    }
}

// ---------------------------------------------- the window's connector

/// The window's connector: the session protocol to the local daemon's
/// socket, as the GUI executable's connector speaks it.
struct DaemonConnector {
    /// The local daemon's socket.
    endpoint: Endpoint,
    /// The pins of the local daemon's file (the GUI reads them there).
    pins: Vec<Paired>,
    /// `list_paired` calls: (selector, path).
    paired_lists: Mutex<Vec<(String, Option<PairedVia>)>>,
}

impl DaemonConnector {
    fn connect(&self) -> Result<Wire, String> {
        let t = crabitty_session_transport::connect_local(&self.endpoint, Autostart::Never)
            .map_err(|e| format!("{e:?}"))?;
        let mut w = Wire::new(t);
        w.client_hello()?;
        Ok(w)
    }

    fn known(&self) -> Result<Vec<KnownDaemonInfo>, String> {
        let mut w = self.connect()?;
        w.send(ControlMsg::KnownDaemons)?;
        match w.expect("KnownDaemons", |m| {
            matches!(m, ControlMsg::KnownDaemonsReply { .. })
        })? {
            ControlMsg::KnownDaemonsReply { daemons } => Ok(daemons),
            _ => unreachable!(),
        }
    }

    fn pin(&self, key_id: &[u8; 16]) -> Option<&Paired> {
        self.pins.iter().find(|p| &p.info.key_id == key_id)
    }

    /// The dial target of `daemon` (its selector) by `via`, as the GUI
    /// resolves it; a daemon whose key changed is never dialled.
    fn target(&self, daemon: &str, via: Option<PairedVia>) -> Result<DialTarget, String> {
        let known = self.known()?;
        let d = known
            .iter()
            .find(|k| hex(&k.key_id) == daemon)
            .ok_or_else(|| format!("no paired host {daemon}"))?;
        if d.key_changed {
            return Err(format!("the key of {} changed: pair again", d.name));
        }
        let pin = self.pin(&d.key_id).ok_or("no pin")?;
        let direct = d.endpoints.first().map(|addr| DialTarget::Tls {
            addr: addr.clone(),
            daemon_key: pin.key.clone(),
        });
        let hosted = match (&d.broker_url, pin.routing_id) {
            (Some(url), Some(routing_id)) => Some(DialTarget::Broker {
                url: url.clone(),
                routing_id,
                daemon_key: pin.key.clone(),
                ticket: vec![0; 106],
            }),
            _ => None,
        };
        let chosen = match via {
            Some(PairedVia::Direct) => direct,
            Some(PairedVia::Hosted) => hosted,
            None => direct.or(hosted),
        };
        chosen.ok_or_else(|| "no such path".to_owned())
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl SessionConnector for DaemonConnector {
    fn list(&self, host: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        if host.is_some() {
            return Err("no SSH hosts in this test".into());
        }
        let mut w = self.connect()?;
        w.send(ControlMsg::ListSessions { dormant: true })?;
        match w.expect("ListSessions", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        })? {
            ControlMsg::SessionList { sessions } => Ok(sessions),
            _ => unreachable!(),
        }
    }

    /// `KnownDaemons` from the local daemon, joined with the pins (the
    /// GUI's `picker_daemon`).
    fn known_daemons(&self) -> Result<Vec<KnownDaemon>, String> {
        Ok(self
            .known()?
            .iter()
            .map(|k| KnownDaemon {
                key_id: k.key_id,
                name: k.name.clone(),
                endpoints: k.endpoints.iter().take(4).cloned().collect(),
                hosted: k.broker_url.is_some()
                    && self.pin(&k.key_id).is_some_and(|p| p.routing_id.is_some()),
                role: match k.role {
                    DeviceRole::ReadOnly => "read-only",
                    DeviceRole::ReadWrite => "read-write",
                    DeviceRole::Admin => "admin",
                }
                .to_owned(),
                fingerprint: fingerprint(&k.key_id),
                key_changed: k.key_changed.then(|| {
                    self.pin(&k.key_id)
                        .and_then(|p| p.presented)
                        .map(|x| fingerprint(&x))
                }),
            })
            .collect())
    }

    /// The paired daemon's sessions through the local daemon's `Dial`.
    fn list_paired(
        &self,
        daemon: &str,
        via: Option<PairedVia>,
    ) -> Result<Vec<SessionInfo>, String> {
        self.paired_lists
            .lock()
            .unwrap()
            .push((daemon.to_owned(), via));
        let target = self.target(daemon, via)?;
        let mut w = self.connect()?;
        w.send(ControlMsg::Dial { target })?;
        w.expect("Dialed", |m| matches!(m, ControlMsg::Dialed { .. }))?;
        // The splice: the remote daemon's own hello, then its sessions.
        w.client_hello()?;
        w.send(ControlMsg::ListSessions { dormant: true })?;
        match w.expect("the remote's sessions", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        })? {
            ControlMsg::SessionList { sessions } => Ok(sessions),
            _ => unreachable!(),
        }
    }

    fn attach(
        &self,
        _: AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("the window asks the shell for a session window; not in this test".into())
    }
}

/// The pages the window opened.
#[derive(Default)]
struct Pages(Mutex<Vec<PageKind>>);

impl PageOpener for Pages {
    fn open(&self, kind: PageKind, _host: Option<String>) {
        self.0.lock().unwrap().push(kind);
    }
}

struct World {
    /// The local daemon, running for the whole test binary.
    _daemon: Mutex<TestDaemon>,
    connector: Arc<DaemonConnector>,
    dials: Arc<Mutex<Dials>>,
    pages: Arc<Pages>,
}

/// The process's world (the connector and the page opener are
/// process-wide).
fn world() -> &'static World {
    static W: OnceLock<World> = OnceLock::new();
    W.get_or_init(|| {
        let dials = Arc::new(Mutex::new(Dials::default()));
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            ports: Ports {
                dial: Some(Arc::new(ScriptedDial {
                    paired: paired(),
                    dials: Arc::clone(&dials),
                })),
                ..Ports::default()
            },
            ..TestOptions::default()
        })
        .expect("the local daemon starts");
        let connector = Arc::new(DaemonConnector {
            endpoint: td.endpoint(),
            pins: paired(),
            paired_lists: Mutex::new(Vec::new()),
        });
        crabitty_core::instance::set_session_connector(Some(connector.clone()));
        let pages = Arc::new(Pages::default());
        assert!(crabitty_core::pairing_ui::install_opener(pages.clone()));
        World {
            _daemon: Mutex::new(td),
            connector,
            dials,
            pages,
        }
    })
}

// ------------------------------------------------------------ the window

fn harness() -> Harness {
    world();
    let mut c = config();
    c.session.reattach_banner = false;
    Harness::with_config(80, 10, c)
}

fn key(h: &mut Harness, key: Key, text: &str) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key,
            mods: Modifiers::NONE,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.to_owned(),
        },
        physical: None,
    }));
}

fn type_text(h: &mut Harness, s: &str) {
    for c in s.chars() {
        key(h, Key::Char(c), &c.to_string());
    }
}

fn enter(h: &mut Harness) {
    key(h, Key::Named(NamedKey::Enter), "");
}

/// Wakes the window until `cond` holds (listings run on a thread).
fn until(h: &mut Harness, what: &str, mut cond: impl FnMut(&Harness) -> bool) {
    let end = Instant::now() + WAIT;
    let mut seen = h.waker.count();
    while !cond(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        seen = h.waker.wait_past(seen, Duration::from_millis(20));
        h.wake();
    }
}

fn header_is(h: &Harness, header: &str) -> bool {
    h.window
        .palette()
        .is_some_and(|p| p.header.as_deref() == Some(header))
}

fn titles(h: &Harness) -> Vec<String> {
    h.window
        .palette()
        .map(|p| p.rows().iter().map(|e| e.title.to_string()).collect())
        .unwrap_or_default()
}

/// "Sessions: Attach…" from the palette, as a user reaches it.
fn open_picker(h: &mut Harness) {
    h.window
        .perform(
            &mut h.host,
            &ActionRef::parse("open_palette:sessions").unwrap(),
        )
        .unwrap();
    until(h, "the picker", |h| header_is(h, "Sessions"));
}

// ----------------------------------------------------------------- tests

/// The model alone: the rows the picker builds from the local daemon's
/// `KnownDaemons` answer, one per daemon and path, and one "pair again"
/// row for the daemon whose key changed.
#[test]
fn the_picker_rows_follow_the_known_daemons_answer() {
    let w = world();
    let known = w.connector.known_daemons().expect("KnownDaemons answers");
    assert_eq!(known.len(), 3, "every paired daemon");
    let rows = crabitty_core::session_picker::entries(&known);
    let row = |name: &str, via| {
        rows.iter()
            .filter(|e| e.title == name && e.via == via)
            .collect::<Vec<_>>()
    };
    use crabitty_core::session_picker::Via;
    let direct = row("buildbox", Via::Direct);
    assert_eq!(direct.len(), 1, "{rows:?}");
    assert!(direct[0].detail.contains("192.0.2.7:7420"), "{rows:?}");
    assert!(direct[0].detail.contains("read-write"), "{rows:?}");
    assert!(!direct[0].key_changed);
    assert_eq!(row("buildbox", Via::Hosted).len(), 1, "{rows:?}");
    assert_eq!(row("tunnelled", Via::Hosted).len(), 1, "{rows:?}");
    assert!(row("tunnelled", Via::Direct).is_empty(), "{rows:?}");
    let moved: Vec<_> = rows.iter().filter(|e| e.title == "moved").collect();
    assert_eq!(moved.len(), 1, "one row, no path offered: {rows:?}");
    assert!(moved[0].key_changed);
    assert!(moved[0].detail.contains("pair again"), "{rows:?}");
    let d = known.iter().find(|d| d.name == "moved").unwrap();
    let f = crabitty_core::session_picker::key_changed_failure(d).expect("a key-changed failure");
    let (_, lines, action) = crabitty_core::session_picker::failure_view(&f);
    assert_eq!(action, Some("Pair again\u{2026}"), "the one action");
    assert!(lines.iter().any(|l| l.contains(&fingerprint(&[0xef; 16]))));
    assert!(lines.iter().any(|l| l.contains(&fingerprint(&[0x99; 16]))));
}

/// E12: the picker lists the paired daemons, a pick lists the paired
/// daemon's sessions through `Dial` (the pinned key, the chosen path), a
/// pick of a session opens a session window on that daemon by that path,
/// and the key-changed daemon offers only "pair again" and dials nothing.
#[test]
fn the_picker_lists_paired_daemons_and_attaches_through_dial() {
    let w = world();
    let mut h = harness();

    // The local picker: local sessions first (none), then the paired
    // daemons with their paths.
    open_picker(&mut h);
    let t = titles(&h);
    let has = |f: &dyn Fn(&String) -> bool| t.iter().any(f);
    assert!(
        has(&|s| s.starts_with("buildbox") && s.contains("direct") && s.contains("192.0.2.7")),
        "{t:?}"
    );
    assert!(
        has(&|s| s.starts_with("buildbox") && s.contains("tunnel service")),
        "{t:?}"
    );
    assert!(
        has(&|s| s.starts_with("tunnelled") && s.contains("tunnel service")),
        "{t:?}"
    );
    assert_eq!(
        t.iter().filter(|s| s.starts_with("moved")).count(),
        1,
        "{t:?}"
    );
    assert!(
        has(&|s| s.starts_with("moved") && s.contains("key changed")),
        "{t:?}"
    );
    assert!(
        w.dials.lock().unwrap().targets.is_empty(),
        "listing dials nothing"
    );

    // buildbox, direct: its sessions through the local daemon's Dial.
    type_text(&mut h, "buildbox direct");
    enter(&mut h);
    until(&mut h, "the paired picker", |h| {
        header_is(h, "Sessions on buildbox")
    });
    let sel = hex(&[0xab; 16]);
    assert!(
        w.connector
            .paired_lists
            .lock()
            .unwrap()
            .contains(&(sel.clone(), Some(PairedVia::Direct)))
    );
    {
        let d = w.dials.lock().unwrap();
        assert_eq!(d.targets.len(), 1, "one dial");
        let (peer, target) = &d.targets[0];
        assert_eq!(*peer, PeerKind::Local, "a local client's dial");
        assert_eq!(
            *target,
            DialTarget::Tls {
                addr: "192.0.2.7:7420".into(),
                daemon_key: key_of(0xab),
            },
            "the first endpoint, pinned to the paired key"
        );
        assert_eq!(d.listed, 1, "the remote daemon listed its sessions");
    }
    let t = titles(&h);
    assert!(t.iter().any(|s| s.starts_with("remote-work")), "{t:?}");
    assert!(t.iter().any(|s| s.starts_with("remote-build")), "{t:?}");

    // A session: a session window on that daemon by that path.
    type_text(&mut h, "remote-work");
    enter(&mut h);
    let s = h
        .host
        .window_requests
        .last()
        .and_then(|r| r.session.clone())
        .expect("a session window");
    assert_eq!(s.paired.as_deref(), Some(sel.as_str()));
    assert_eq!(s.via, Some(PairedVia::Direct));
    assert_eq!(s.session.as_deref(), Some("remote-work"));
    assert_eq!(s.host, None);
    assert!(!s.new);

    // The hosted path of buildbox dials the broker route.
    open_picker(&mut h);
    type_text(&mut h, "buildbox tunnel");
    enter(&mut h);
    until(&mut h, "the paired picker (hosted)", |h| {
        header_is(h, "Sessions on buildbox")
    });
    {
        let d = w.dials.lock().unwrap();
        assert_eq!(d.targets.len(), 2);
        match &d.targets[1].1 {
            DialTarget::Broker {
                url,
                routing_id,
                daemon_key,
                ..
            } => {
                assert_eq!(url, "https://broker.example");
                assert_eq!(*routing_id, [0x1b; 16]);
                assert_eq!(*daemon_key, key_of(0xab));
            }
            other => panic!("not the hosted route: {other:?}"),
        }
    }

    // The key-changed daemon: both fingerprints and only "pair again";
    // never a dial.
    open_picker(&mut h);
    let dialled = w.dials.lock().unwrap().targets.len();
    let listed = w.connector.paired_lists.lock().unwrap().len();
    // A shell that shows the dialog and answers later.
    h.host.confirm_answer = true;
    type_text(&mut h, "moved");
    enter(&mut h);
    let (id, c) = h
        .host
        .confirms
        .last()
        .expect("the key-changed dialog")
        .clone();
    assert_eq!(c.title, "The key of moved changed");
    assert!(
        c.detail
            .contains(&format!("Known key: {}", fingerprint(&[0xef; 16]))),
        "{}",
        c.detail
    );
    assert!(
        c.detail
            .contains(&format!("Presented key: {}", fingerprint(&[0x99; 16]))),
        "{}",
        c.detail
    );
    assert_eq!(c.accept, "Pair again\u{2026}", "the one action");
    assert!(!c.destructive);
    assert_eq!(w.dials.lock().unwrap().targets.len(), dialled, "no dial");
    assert_eq!(
        w.connector.paired_lists.lock().unwrap().len(),
        listed,
        "no listing"
    );
    // Its action opens pairing with the host, nothing else.
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(
        w.pages.0.lock().unwrap().as_slice(),
        &[PageKind::PairHost],
        "pair again"
    );
    assert_eq!(w.dials.lock().unwrap().targets.len(), dialled, "no dial");
}
