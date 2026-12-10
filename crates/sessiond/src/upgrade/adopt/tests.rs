//! The adopt endpoint against a daemon in this process (window-handover
//! 12): a scripted peer for every refusal, and the window's half
//! ([`Client`]) with real PTYs the test starts itself.
//!
//! Every folder the daemon uses (state, data, cache, configuration, the
//! socket's directory) is under a private root handed to it directly, as
//! `testing::TestDaemon` does; nothing of the environment is read for a
//! path and nothing in it is changed.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::fd::AsFd as _;
use std::sync::mpsc::Sender;

use crabitty_session_proto::features;
use crabitty_session_proto::ids::TabId;
use crabitty_session_proto::intent::{Axis, Launch, SizePolicy};
use crabitty_session_proto::layout::{ExitDoc, Node, Progress, TabDoc, TaskStateDoc, TrayDoc};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, Message, Role, SessionInfo, SessionTarget,
};
use crabitty_session_transport::{Endpoint, PeerInfo, PeerKind};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::snapshot::SaveOptions;

use super::super::pane::{Registry, UpgradeFactory};
use super::super::wire::LaunchMsg;
use super::*;
use crate::actor::ActorConfig;
use crate::clients::DaemonInfo;
use crate::limits::DaemonLimits;
use crate::msg::{ConnId, ConnInfo, ConnPort, StreamCmd};
use crate::testing::{WAIT, attach_params, eventually, private_root, skip};

const APP: &str = "0.0.0-test";
const SLEEP: &str = "exec sleep 600";
const SIZE: (u16, u16) = (80, 24);
const FULL: SaveOptions = SaveOptions { history_rows: None };

mod whereami;

// ------------------------------------------------------------- the daemon

#[derive(Default)]
struct Options {
    /// Changes to the configured limits.
    limits: Option<fn(&mut DaemonLimits)>,
    /// More configuration (dotted keys).
    toml: &'static str,
    /// The endpoint serves another user than this process's.
    other_user: bool,
}

/// A daemon in this process whose pane factory is the upgradable one, with
/// the adopt endpoint beside its (unbound) socket.
struct Daemon {
    root: PathBuf,
    /// The adopt socket.
    path: PathBuf,
    handle: ActorHandle,
    adopted: Adoptions,
    gate: Arc<Mutex<()>>,
    startup: crabitty_core::Startup,
    limits: DaemonLimits,
    log_dir: PathBuf,
    server: Option<Server>,
    running: Option<crate::actor::Running>,
    services: Option<crate::actor::Services>,
}

impl Daemon {
    fn start() -> Self {
        Self::start_with(&Options::default())
    }

    fn start_with(o: &Options) -> Self {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = private_root().expect("a private root");
        let state = root.join("state");
        crate::hardening::check_daemon_dirs(&state).expect("private state folders");
        let config_path = root.join("config.toml");
        let toml = format!(
            "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n{}\n\
             [notify]\ndefault_rules = false\n",
            o.toml
        );
        std::fs::write(&config_path, toml).expect("the test's configuration");
        let sources = crabitty_config::Sources {
            user: Some(config_path),
            ..crabitty_config::Sources::default()
        };
        let startup = crabitty_core::Startup::load_from(sources.clone(), None);
        assert!(startup.load_ok, "test config: {:?}", startup.diagnostics);
        let socket = root
            .join(crabitty_brand::DIR_NAME)
            .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(socket.parent().expect("the socket's folder"))
            .expect("a private folder for the socket");
        let mut limits = DaemonLimits::from_config(
            &startup.config.sessiond.limits,
            startup.config.sessiond.output_ring.as_bytes(),
        );
        if let Some(f) = o.limits {
            f(&mut limits);
        }
        let cfg = ActorConfig {
            limits,
            policy: SizePolicy::Smallest,
            exit_when_idle: None,
            tick: Duration::from_secs(5),
            folder_check: crate::actor::FOLDER_CHECK,
            rules: crabitty_core::session_layout::LayoutRules::default(),
            on_exit: startup.config.shell.on_exit,
            resurrect: startup.config.sessiond.resurrect,
            tmux: crate::tmux::adopt::TmuxSettings::default(),
            control: crate::control::ControlSettings::default(),
            owner: "alex".into(),
            root: false,
            status_commands: std::collections::BTreeMap::new(),
            socket: socket.clone(),
            info: DaemonInfo {
                epoch: crate::actor::random_epoch(),
                app_version: env!("CARGO_PKG_VERSION").into(),
                host_label: "test-host".into(),
                key_id: crate::relay::cached_key_id(&state.join(crate::persist::SESSIOND_DIR)),
                limits: limits.summary(),
            },
        };
        let dirs = crabitty_config::dirs::AppDirs {
            data: root.join("data"),
            state: state.clone(),
            cache: root.join("cache"),
            config: root.clone(),
            bundled: None,
            runtime: None,
        };
        let key_store: Arc<dyn crabitty_crypto::KeyStore> =
            Arc::new(crabitty_crypto::MemoryKeyStore::default());
        let late = Arc::new(std::sync::OnceLock::new());
        let (ports, services) = crate::actor::daemon_ports(
            &dirs,
            &startup.config,
            &cfg,
            Some(key_store),
            &late,
            &crate::actor::PortOptions {
                test_channels: Some(true),
                sources: Some(sources),
                ..crate::actor::PortOptions::default()
            },
        )
        .expect("the daemon's services");
        let log_dir = ports
            .files
            .as_ref()
            .expect("the daemon's files")
            .access_log_dir()
            .to_path_buf();
        let adopted = Adoptions::default();
        let factory = Box::new(UpgradeFactory::new(
            startup.clone(),
            Arc::new(Registry::default()),
            Arc::clone(&adopted),
        ));
        let server: Arc<dyn crate::actor::ConnServer> = Arc::new({
            let mut s = crate::actor::conn_server(&cfg, &startup.config, ports.plugins.clone());
            s.dial = ports.dial.clone();
            s
        });
        let running = crate::actor::start(cfg, ports, factory, None, server).expect("the actor");
        let handle = running.handle.clone();
        let _ = late.set(handle.clone());
        let gate = Arc::new(Mutex::new(()));
        let path = super::super::adopt_path(&Endpoint { path: socket });
        let deps = Deps {
            handle: handle.clone(),
            adopted: Arc::clone(&adopted),
            startup: startup.clone(),
            gate: Arc::clone(&gate),
        };
        let me = rustix::process::geteuid().as_raw();
        let uid = if o.other_user { me.wrapping_add(1) } else { me };
        let server = Server::start_for(path.clone(), deps, uid).expect("the adopt endpoint");
        Self {
            root,
            path,
            handle,
            adopted,
            gate,
            startup,
            limits,
            log_dir,
            server: Some(server),
            running: Some(running),
            services: Some(services),
        }
    }

    /// Stops the endpoint, the actor and the services (the access log is
    /// complete afterwards).
    fn stop(&mut self) {
        drop(self.server.take());
        if let Some(r) = self.running.take() {
            let _ = r.stop();
        }
        if let Some(s) = self.services.take() {
            s.stop_relay(true);
            s.shutdown();
        }
    }

    /// An in-process connection, as a client that passed its hello.
    fn conn(&self) -> Conn {
        self.conn_from(PeerKind::Local, Some(std::process::id()))
    }

    /// As [`Self::conn`], from a peer of `kind` whose process is `pid`.
    fn conn_from(&self, kind: PeerKind, pid: Option<u32>) -> Conn {
        let (tx, rx) = channel();
        let id = self.handle.next_conn_id();
        let registered = self.handle.register(
            id,
            ConnInfo {
                port: Arc::new(Port(Mutex::new(tx))),
                kind: ClientKind::Test,
                features: features::OFFERED,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: PeerInfo {
                    kind,
                    admin: true,
                    pid,
                    uid: crate::hardening::current_euid(),
                    bridge_addr: None,
                    device: None,
                    role_ceiling: Role::ReadWrite,
                    scope: crabitty_session_transport::Scope::All,
                    account: None,
                    account_id: crate::hardening::current_euid()
                        .map(crabitty_session_transport::AccountId::Uid),
                    integrity: None,
                },
                exporter: None,
            },
        );
        assert!(registered, "the actor runs");
        Conn {
            id,
            h: self.handle.clone(),
            rx,
        }
    }

    /// Running and saved sessions.
    fn sessions(&self) -> Vec<SessionInfo> {
        let c = self.conn();
        c.send(ControlMsg::ListSessions { dormant: true });
        match c.expect("SessionList", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        }) {
            ControlMsg::SessionList { sessions } => sessions,
            _ => unreachable!(),
        }
    }

    /// Asks the actor for a hold as the endpoint does, and gives it back.
    fn probe(&self, name: &str) -> Result<AdoptHold, AdoptRefusal> {
        let (tx, rx) = channel();
        assert!(self.handle.post(ActorMsg::AdoptReserve {
            name: name.into(),
            tabs: 1,
            panes: 1,
            parked: 0,
            free_name: false,
            reply: tx,
        }));
        let r = rx.recv_timeout(WAIT).expect("the actor answers");
        if let Ok(h) = &r {
            self.handle.post(ActorMsg::AdoptRelease(h.session));
        }
        r
    }

    /// Nothing of a hand-over is left in the daemon: no hold in the actor,
    /// no pane waiting in the factory's table, the gate free.
    fn holds_nothing(&self) {
        eventually("the hold is released", || {
            !matches!(self.probe("probe"), Err(AdoptRefusal::Busy(_)))
        });
        assert!(lock(&self.adopted).is_empty(), "panes are still held");
        eventually("the gate is free", || self.gate.try_lock().is_ok());
    }

    /// Whether `name` can be reserved (nobody holds or uses it).
    fn name_free(&self, name: &str) -> bool {
        self.probe(name).is_ok()
    }

    fn has_session(&self, name: &str) -> bool {
        self.sessions().iter().any(|s| s.name == name)
    }

    /// The digest and the text (history and screen) of a pane the daemon
    /// runs.
    fn view(&self, pane: u64) -> (u64, String) {
        let h = self
            .handle
            .panes()
            .get(PaneId(pane))
            .expect("the daemon runs the pane");
        let p = h.pane();
        let t = p.lock();
        (t.digest(), text(&t))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Port(Mutex<Sender<ControlMsg>>);

impl ConnPort for Port {
    fn send(&self, m: Message) -> bool {
        if let Message::Control(c) = m {
            let _ = lock(&self.0).send(c);
        }
        true
    }
    fn stream(&self, _: StreamCmd) {}
    fn close(&self) {}
}

struct Conn {
    id: ConnId,
    h: ActorHandle,
    rx: Receiver<ControlMsg>,
}

impl Conn {
    fn send(&self, c: ControlMsg) {
        assert!(self.h.post(ActorMsg::Control(self.id, c)), "the actor runs");
    }

    /// The first message matching `f` within [`WAIT`].
    fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let until = Instant::now() + WAIT;
        let mut seen = Vec::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(c) if f(&c) => return c,
                Ok(c) => seen.push(format!("{c:?}")),
                Err(_) => panic!("no {what} within {WAIT:?}; saw {seen:#?}"),
            }
        }
    }

    /// Whether nothing matching `f` comes within `wait`.
    fn none_within(&self, wait: Duration, f: impl Fn(&ControlMsg) -> bool) -> bool {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(c) if f(&c) => return false,
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }

    fn subscribe(&self, filter: &[&str]) {
        self.send(ControlMsg::EventsSubscribe {
            filter: filter.iter().map(|s| (*s).to_owned()).collect(),
        });
        self.expect("Done", |m| matches!(m, ControlMsg::Done));
    }

    /// Waits for an event of `kind` and returns its JSON.
    fn event(&self, kind: &str) -> String {
        match self.expect(kind, |m| notice(m, kind)) {
            ControlMsg::EventNotice { json } => json,
            _ => unreachable!(),
        }
    }

    fn new_session(&self, name: &str) -> ControlMsg {
        self.send(ControlMsg::NewSession {
            name: Some(name.into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        });
        self.expect("an answer to NewSession", |m| {
            matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
        })
    }
}

fn notice(m: &ControlMsg, kind: &str) -> bool {
    matches!(m, ControlMsg::EventNotice { json } if json.contains(&format!("\"{kind}\"")))
}

// ------------------------------------------------------------- the window

fn text(t: &Terminal) -> String {
    let g = t.grid();
    let mut s = String::new();
    for i in 0..g.history_len() {
        if let Some(r) = g.history_row(i) {
            s.push_str(r.text().trim_end());
            s.push('\n');
        }
    }
    for r in 0..t.size().rows {
        if let Some(row) = g.active_row(r) {
            s.push_str(row.text().trim_end());
        }
        s.push('\n');
    }
    s
}

/// Whether the process runs (not gone, not a zombie).
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

/// One pane of the test's window: its PTY (unless its program had exited)
/// and its engine.
struct WinPane {
    pty: Option<crabitty_pty::Pty>,
    term: Terminal,
    pid: u32,
    size: (u16, u16),
    pending: Vec<u8>,
    exited: Option<(Option<i32>, Option<i32>)>,
}

impl WinPane {
    fn engine(d: &Daemon, size: (u16, u16)) -> Terminal {
        let (_, config, _) = d
            .startup
            .launch_config(&crabitty_core::LaunchOptions::default());
        let mut c = crabitty_core::apply::engine_config(
            &config,
            crabitty_vt_core::Size::new(size.0, size.1),
        );
        c.role = crabitty_vt_core::config::EngineRole::Owner;
        Terminal::new(c)
    }

    /// A pane running `sh -c script` on a PTY of its own.
    fn run(d: &Daemon, script: &str, size: (u16, u16)) -> Self {
        let pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
            command: crabitty_pty::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                login: false,
                cwd: None,
                inherit_env: true,
                env: Vec::new(),
            },
            size: crabitty_pty::WinSize {
                cols: size.0,
                rows: size.1,
                pixel_width: 0,
                pixel_height: 0,
            },
            conpty: crabitty_pty::ConptySource::Auto,
        })
        .expect("a PTY");
        let pid = pty.child.id();
        Self {
            pty: Some(pty),
            term: Self::engine(d, size),
            pid,
            size,
            pending: Vec::new(),
            exited: None,
        }
    }

    /// A pane whose program exited with `code` before the hand-over.
    fn dead(d: &Daemon, size: (u16, u16), code: i32) -> Self {
        Self {
            pty: None,
            term: Self::engine(d, size),
            pid: 0,
            size,
            pending: Vec::new(),
            exited: Some((Some(code), None)),
        }
    }

    /// Rows of output the window has already shown (more than a screen).
    fn history(&mut self, tag: &str, lines: usize) {
        for i in 0..lines {
            self.term.advance(format!("{tag} line {i}\r\n").as_bytes());
        }
    }

    /// Reads the program's output into the engine until it showed `needle`.
    fn read_until(&mut self, needle: &str) {
        let pty = self.pty.as_mut().expect("a running pane");
        let mut buf = [0u8; 1024];
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains(needle) {
            let n = pty.reader.read(&mut buf).expect("the pane's output");
            assert!(n > 0, "the pane's output ended before {needle:?}");
            self.term.advance(&buf[..n]);
            seen.extend_from_slice(&buf[..n]);
        }
    }

    fn msg(&self, session: u64, pane: u64) -> PaneMsg {
        let snapshot = crabitty_session_proto::snapshot::encode(
            &self.term.save_state(&FULL),
            &self.term.engine_params(),
            &crabitty_session_proto::snapshot::EncodeOptions {
                history_rows: None,
                inline_images: true,
                seq: 0,
                input_ack: 0,
            },
        )
        .expect("a snapshot")
        .bytes;
        let live = self.pty.is_some();
        PaneMsg {
            session,
            pane,
            size: [self.size.0, self.size.1, 0, 0],
            launch: LaunchMsg {
                program: "sh".into(),
                ..Default::default()
            },
            pid: if live { self.pid } else { 0 },
            live,
            exited: self.exited,
            pending_input: self.pending.clone(),
            snapshot,
        }
    }

    fn send(&self, c: &mut Client, session: u64, pane: u64) -> Result<(), ClientError> {
        let m = self.msg(session, pane);
        match &self.pty {
            Some(pty) => {
                let h = pty.control.handover().expect("the pane's descriptors");
                c.send_pane(&m, Some((h.master.as_fd(), h.fds()[1])))
            }
            None => c.send_pane(&m, None),
        }
    }

    /// The daemon runs the pane: the window closes its copies, without a
    /// signal.
    fn let_go(&mut self) {
        if let Some(p) = self.pty.take() {
            p.control.release();
        }
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).expect("a small count")
}

fn reserve(name: &str, size: (u16, u16), tabs: &[usize], parked: usize) -> Reserve {
    Reserve {
        name: name.into(),
        cols: size.0,
        rows: size.1,
        tabs: count(tabs.len()),
        panes: count(tabs.iter().sum()),
        parked: count(parked),
    }
}

/// A layout over reserved ids: `tabs[i]` panes in tab `i`, split one
/// beside the other, then the parked panes.
fn doc(name: &str, size: (u16, u16), tabs: &[usize], r: &Reserved) -> LayoutDoc {
    fn tree(ids: &[u64]) -> Node {
        match ids {
            [first, rest @ ..] if !rest.is_empty() => Node::Split {
                axis: Axis::Horizontal,
                ratio_bits: 0.5f32.to_bits(),
                first: Box::new(Node::Leaf(PaneId(*first))),
                second: Box::new(tree(rest)),
            },
            _ => Node::Leaf(PaneId(ids[0])),
        }
    }
    let mut at = 0;
    let mut out = Vec::new();
    for (i, n) in tabs.iter().enumerate() {
        let ids = &r.pane_ids[at..at + n];
        at += n;
        out.push(TabDoc {
            id: TabId(r.tab_ids[i]),
            name: None,
            root: tree(ids),
            focused: PaneId(ids[0]),
            zoomed: None,
            history: Vec::new(),
            bell: false,
            activity: false,
            progress: Progress::None,
        });
    }
    let tray = r.pane_ids[at..]
        .iter()
        .map(|p| TrayDoc {
            pane: PaneId(*p),
            from_tab: TabId(r.tab_ids[0]),
            parked_ms: 0,
            started_ms: 0,
            state: TaskStateDoc::Running,
            bell: false,
            activity: false,
            unseen: false,
            title: "parked".into(),
        })
        .collect();
    LayoutDoc {
        rev: 1,
        daemon_now_ms: 0,
        session: SessionId(r.session),
        name: name.into(),
        cols: size.0,
        rows: size.1,
        policy: SizePolicy::Smallest,
        tabs: out,
        active_tab: TabId(r.tab_ids[0]),
        tray,
        panes: r
            .pane_ids
            .iter()
            .map(|p| wire::samples::facts(*p))
            .collect(),
    }
}

/// The size of every pane's place in `doc`, as the daemon works it out.
fn places(d: &Daemon, doc: &LayoutDoc) -> BTreeMap<u64, (u16, u16)> {
    let mut layout = crate::persist::SavedSession::new(0, 0, doc.clone(), &[])
        .validate()
        .expect("a layout that validates");
    layout.set_rules(
        d.limits
            .layout_rules(crabitty_core::session_layout::LayoutRules::default()),
    );
    let mut m: BTreeMap<u64, (u16, u16)> = doc
        .panes
        .iter()
        .map(|f| (f.pane.0, (doc.cols, doc.rows)))
        .collect();
    for (p, s) in layout.pane_sizes(doc.cols, doc.rows) {
        m.insert(crate::actor::wire_pane(p).0, s);
    }
    m
}

/// The test's window: panes in tabs, then parked ones.
struct Window {
    name: String,
    tabs: Vec<usize>,
    parked: usize,
    panes: Vec<WinPane>,
}

impl Window {
    /// A window whose pane `i` runs `script(i)` (`None`: its program had
    /// exited), each at the size of its place and with rows of history.
    fn build(
        d: &Daemon,
        name: &str,
        tabs: &[usize],
        parked: usize,
        script: impl Fn(usize) -> Option<&'static str>,
    ) -> Self {
        let n = tabs.iter().sum::<usize>() + parked;
        // The sizes depend on the shape only: any ids do.
        let ids = Reserved {
            session: 1,
            tab_ids: (1..=tabs.len() as u64).collect(),
            pane_ids: (1..=n as u64).collect(),
        };
        let at = places(d, &doc(name, SIZE, tabs, &ids));
        let panes = ids
            .pane_ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let mut p = match script(i) {
                    Some(s) => WinPane::run(d, s, at[id]),
                    None => WinPane::dead(d, at[id], 3),
                };
                p.history(&format!("pane{i}"), 40);
                p
            })
            .collect();
        Self {
            name: name.into(),
            tabs: tabs.to_vec(),
            parked,
            panes,
        }
    }

    fn sleeping(d: &Daemon, name: &str, tabs: &[usize], parked: usize) -> Self {
        Self::build(d, name, tabs, parked, |_| Some(SLEEP))
    }

    fn reserve(&self) -> Reserve {
        reserve(&self.name, SIZE, &self.tabs, self.parked)
    }

    fn doc(&self, r: &Reserved) -> LayoutDoc {
        let mut doc = doc(&self.name, SIZE, &self.tabs, r);
        for (f, p) in doc.panes.iter_mut().zip(&self.panes) {
            f.exited = p.exited.map(|(code, signal)| ExitDoc { code, signal });
        }
        doc
    }

    fn facts(r: &Reserved) -> Vec<PaneStart> {
        r.pane_ids
            .iter()
            .map(|p| PaneStart {
                pane: *p,
                profile: None,
                argv: vec!["/bin/sh".into()],
                cwd: None,
                title: format!("pane {p}"),
            })
            .collect()
    }

    /// The steps before the end: hello, reserve, the layout, every pane.
    fn offer(&self, d: &Daemon) -> Result<(Client, Reserved), ClientError> {
        let mut c = Client::connect(&d.path, APP, WAIT)?;
        let r = c.reserve(self.reserve())?;
        c.send_session(self.doc(&r), Self::facts(&r))?;
        for (p, id) in self.panes.iter().zip(&r.pane_ids) {
            p.send(&mut c, r.session, *id)?;
        }
        Ok((c, r))
    }

    /// The whole hand-over; the window lets go of what the daemon runs.
    fn hand_over(&mut self, d: &Daemon) -> Result<(Reserved, Bound), ClientError> {
        let (c, r) = self.offer(d)?;
        let b = c.end()?;
        for (p, id) in self.panes.iter_mut().zip(&r.pane_ids) {
            if !b.not_started.contains(id) {
                p.let_go();
            }
        }
        Ok((r, b))
    }

    /// Whether every program of the window still runs.
    fn all_alive(&self) -> bool {
        self.panes
            .iter()
            .filter(|p| p.exited.is_none())
            .all(|p| alive(p.pid))
    }

    /// Whether every program still runs a moment later (a hangup would
    /// have ended it by then).
    fn nobody_was_signalled(&self) -> bool {
        std::thread::sleep(Duration::from_millis(150));
        self.all_alive()
    }

    /// The daemon shows every pane as the window had it.
    fn assert_same_in(&self, d: &Daemon, r: &Reserved) {
        for (p, id) in self.panes.iter().zip(&r.pane_ids) {
            let (digest, shown) = d.view(*id);
            assert_eq!(shown, text(&p.term), "pane {id}: history and screen");
            assert_eq!(digest, p.term.digest(), "pane {id}: state digest");
        }
    }
}

// --------------------------------------------------------- a scripted peer

fn hello() -> Hello {
    Hello {
        magic: wire::MAGIC,
        version: wire::VERSION,
        pid: std::process::id(),
        app_version: APP.into(),
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
    }
}

/// A peer that sends whatever the test says.
struct Peer {
    ch: Channel,
}

impl Peer {
    fn connect(d: &Daemon) -> Self {
        let s = UnixStream::connect(&d.path).expect("the adopt socket");
        let ch = Channel::new(s);
        ch.set_deadline(Some(WAIT)).expect("a deadline");
        Self { ch }
    }

    /// Connected and welcomed.
    fn greeted(d: &Daemon) -> Self {
        let p = Self::connect(d);
        p.send(&Msg::Hello(hello()));
        match p.recv() {
            Msg::Welcome(_) => p,
            m => panic!("no welcome: {m:?}"),
        }
    }

    /// With a reservation for such a window.
    fn reserved(d: &Daemon, name: &str, tabs: &[usize], parked: usize) -> (Self, Reserved) {
        let p = Self::greeted(d);
        p.send(&Msg::Reserve(reserve(name, SIZE, tabs, parked)));
        match p.recv() {
            Msg::Reserved(r) => (p, r),
            m => panic!("no reservation: {m:?}"),
        }
    }

    /// With the layout sent: panes are expected next.
    fn at_panes(d: &Daemon, name: &str, tabs: &[usize], parked: usize) -> (Self, Reserved) {
        let (p, r) = Self::reserved(d, name, tabs, parked);
        p.send(&session(doc(name, SIZE, tabs, &r)));
        (p, r)
    }

    fn send(&self, m: &Msg) {
        wire::send(&self.ch, m, &[]).expect("sent");
    }

    fn send_with(&self, m: &Msg, fds: &[BorrowedFd<'_>]) {
        wire::send(&self.ch, m, fds).expect("sent");
    }

    /// Sends `m` with descriptors it must not carry.
    fn send_wrong(&self, m: &Msg, fds: &[BorrowedFd<'_>]) {
        assert_ne!(m.fds(), fds.len());
        let f = wire::encode(m).expect("a frame");
        self.ch.send_frame(&f, fds).expect("sent");
    }

    fn recv(&self) -> Msg {
        wire::recv(&self.ch, Some(Instant::now() + WAIT))
            .expect("an answer")
            .0
    }

    /// The daemon's `Failed`, after which it closed.
    fn failed(&self) -> String {
        match self.recv() {
            Msg::Failed(t) => {
                assert!(self.closed(), "the daemon closes after Failed");
                t
            }
            m => panic!("not Failed: {m:?}"),
        }
    }

    fn refused(&self) -> (RefuseReason, String) {
        match self.recv() {
            Msg::Refused { reason, text } => (reason, text),
            m => panic!("not Refused: {m:?}"),
        }
    }

    /// Whether the daemon closed the connection (nothing more comes).
    fn closed(&self) -> bool {
        wire::recv(&self.ch, Some(Instant::now() + WAIT)).is_err()
    }
}

fn session(doc: LayoutDoc) -> Msg {
    Msg::Session(Box::new(SessionDoc {
        doc,
        facts: Vec::new(),
    }))
}

/// A pane whose program had exited, with a state that restores.
fn gone(d: &Daemon, session: u64, pane: u64) -> Msg {
    Msg::Pane(WinPane::dead(d, SIZE, 0).msg(session, pane))
}

fn dev_null() -> std::fs::File {
    std::fs::File::open("/dev/null").expect("/dev/null")
}

// ------------------------------------------------------------------ tests

/// Broken, this shows a window's pane connected with ssh losing its
/// connection's fact when the window becomes a session (its later
/// commands would carry no label, a respawn would run a shell), a
/// connection taken for a pane that was not sent, or its end soon after
/// the hand-over taken for a host that refused the command marks (the
/// person would be offered a plain connection for nothing).
#[test]
fn a_connected_pane_keeps_its_connection_when_the_window_becomes_a_session() {
    let d = Daemon::start();
    let mut w = Window::build(&d, "far", &[1], 0, |_| Some("echo ready; read a; exit 5"));
    w.panes[0].read_until("ready");
    let remote = |pane: u64| super::super::wire::PaneRemoteMsg {
        session: 0,
        pane,
        remote: crabitty_session_proto::remote::RemoteSpawn {
            alias: "web".into(),
            wsl_distro: None,
            marks: crabitty_session_proto::remote::SshMarks::Posix,
            target: Some("me@web.example:22".into()),
            jump: None,
            group: Some("Clients".into()),
            source: "dev.example.ssh".into(),
        },
        marked: true,
    };
    // A connection of a pane that was not sent: refused, nothing held.
    {
        let mut c = Client::connect(&d.path, APP, WAIT).expect("connected");
        let r = c.reserve(w.reserve()).expect("held");
        c.send_session(w.doc(&r), Window::facts(&r)).expect("sent");
        let stray = super::super::wire::PaneRemoteMsg {
            session: r.session,
            ..remote(r.pane_ids[0])
        };
        let refused = c.send_remote(stray).and_then(|()| c.end());
        assert!(refused.is_err(), "{refused:?}");
        d.holds_nothing();
    }
    let mut c = Client::connect(&d.path, APP, WAIT).expect("connected");
    let r = c.reserve(w.reserve()).expect("held");
    c.send_session(w.doc(&r), Window::facts(&r)).expect("sent");
    let id = r.pane_ids[0];
    w.panes[0].send(&mut c, r.session, id).expect("sent");
    c.send_remote(super::super::wire::PaneRemoteMsg {
        session: r.session,
        ..remote(id)
    })
    .expect("sent");
    let b = c.end().expect("bound");
    assert!(b.not_started.is_empty(), "{b:?}");
    w.panes[0].let_go();

    let launch = d
        .handle
        .panes()
        .get(PaneId(id))
        .expect("the pane runs")
        .pane()
        .launch()
        .clone();
    let fact = launch.remote.expect("the connection's fact");
    assert_eq!(fact.alias, "web");
    assert_eq!(fact.marks, crabitty_core::remote_launch::RemoteMarks::Posix);
    assert_eq!(fact.group.as_deref(), Some("Clients"));

    // Its program ends with a failure at once: not a refusal of marks.
    let viewer = d.conn();
    viewer.send(ControlMsg::Attach {
        target: SessionTarget::Name("far".into()),
        params: attach_params(SIZE.0, SIZE.1),
    });
    viewer.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    d.handle
        .panes()
        .get(PaneId(id))
        .expect("the pane runs")
        .write(b"\n".to_vec());
    let refused = crabitty_core::instance::marks_refused_banner();
    assert!(viewer.none_within(Duration::from_millis(600), |m| matches!(
        m,
        ControlMsg::PaneMeta { meta, .. } if meta.hold_text.as_deref() == Some(refused.as_str())
    )));
}

#[test]
fn a_window_becomes_a_session_with_its_programs_untouched() {
    let mut d = Daemon::start();
    let events = d.conn();
    events.subscribe(&["session.*", "pane.*"]);

    // Two tabs (the first one split) and a parked pane. The first pane
    // waits for input the window had not written yet.
    let mut w = Window::build(&d, "desk", &[2, 1], 1, |i| {
        Some(if i == 0 {
            "stty -echo; echo ready; read a; echo \"got<$a>\"; read b; echo \"more<$b>\"; \
             exec sleep 600"
        } else {
            SLEEP
        })
    });
    w.panes[0].read_until("ready");
    w.panes[0].pending = b"hello\n".to_vec();
    let pids: Vec<u32> = w.panes.iter().map(|p| p.pid).collect();

    let (r, b) = w.hand_over(&d).expect("the window is bound");
    assert_eq!(b.session, r.session);
    assert!(b.not_started.is_empty(), "{b:?}");
    assert_eq!(r.tab_ids.len(), 2);
    assert_eq!(r.pane_ids.len(), 4);

    // The same processes, none hung up, now read by the daemon.
    for (id, pid) in r.pane_ids.iter().zip(&pids) {
        let h = d.handle.panes().get(PaneId(*id)).expect("the pane runs");
        assert_eq!(h.pid(), Some(*pid), "pane {id}");
    }
    assert!(w.nobody_was_signalled());

    // History and screen as the window had them (the sleeping panes say
    // nothing more).
    for (p, id) in w.panes.iter().zip(&r.pane_ids).skip(1) {
        let (digest, shown) = d.view(*id);
        assert_eq!(shown, text(&p.term), "pane {id}");
        assert_eq!(digest, p.term.digest(), "pane {id}");
    }
    // The unwritten input reached the program, once.
    let first = r.pane_ids[0];
    eventually("the pending input is answered", || {
        d.view(first).1.contains("got<hello>")
    });
    std::thread::sleep(Duration::from_millis(300));
    let shown = d.view(first).1;
    assert_eq!(shown.matches("got<hello>").count(), 1, "{shown}");
    assert!(!shown.contains("more<"), "{shown}");
    assert!(shown.contains("pane0 line 39"), "{shown}");
    // And the daemon writes to it from now on.
    d.handle
        .panes()
        .get(PaneId(first))
        .expect("the pane runs")
        .write(b"again\n".to_vec());
    eventually("later input is answered", || {
        d.view(first).1.contains("more<again>")
    });

    // A new session: announced, listed, attachable.
    let json = events.event("session.created");
    assert!(json.contains("\"desk\""), "{json}");
    let listed = d.sessions();
    let s = listed.iter().find(|s| s.name == "desk").expect("listed");
    assert_eq!((s.id.0, s.tabs, s.dormant), (r.session, 2, false));
    assert_eq!((s.cols, s.rows), SIZE);
    let c = d.conn();
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("desk".into()),
        params: attach_params(SIZE.0, SIZE.1),
    });
    match c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
        ControlMsg::Attached {
            session, layout, ..
        } => {
            assert_eq!(session.0, r.session);
            assert_eq!(layout.tabs.len(), 2);
            assert_eq!(layout.tray.len(), 1);
            assert_eq!(layout.panes.len(), 4);
            assert!(layout.panes.iter().all(|f| f.exited.is_none()));
        }
        _ => unreachable!(),
    }
    // No pane was reported as exited.
    assert!(events.none_within(Duration::from_millis(300), |m| notice(m, "pane.exited")));

    // The window can ask what became of it.
    assert_eq!(
        query(&d.path, APP, r.session, WAIT).expect("an answer"),
        QueryAnswer::Bound(b.clone())
    );
    assert_eq!(
        query(&d.path, APP, r.session + 1_000_000, WAIT).expect("an answer"),
        QueryAnswer::Unknown
    );
    d.holds_nothing();
    assert!(!d.name_free("desk"));

    // One record of it, in a log that verifies.
    c.send(ControlMsg::VerifyLog);
    match c.expect("LogVerdict", |m| matches!(m, ControlMsg::LogVerdict(_))) {
        ControlMsg::LogVerdict(v) => assert!(v.ok, "{v:?}"),
        _ => unreachable!(),
    }
    d.stop();
    let log = std::fs::read_to_string(d.log_dir.join(crate::access_log::LOG_NAME))
        .expect("the access log");
    let records: Vec<&str> = log.lines().filter(|l| l.contains("\"promote\"")).collect();
    assert_eq!(records.len(), 1, "{log}");
    assert!(records[0].contains("panes=4 not_started=0"), "{log}");
    assert!(
        records[0].contains(&format!("\"pid\":{}", std::process::id())),
        "{log}"
    );
    let v = crate::access_log::verify_log(&d.log_dir, None);
    assert!(v.ok, "{v:?}");
}

#[test]
fn frames_out_of_order_fail_and_leave_nothing() {
    let d = Daemon::start();
    let check = |p: &Peer, name: &str, needle: &str| {
        let t = p.failed();
        assert!(t.contains(needle), "{name}: {t}");
        d.holds_nothing();
        assert!(d.name_free(name), "{name}: the name is still held");
        assert!(!d.has_session(name));
    };

    // Before the hello.
    let p = Peer::connect(&d);
    p.send(&Msg::End);
    check(&p, "o0", "no hello");

    // After the welcome: only a reservation or a question.
    for m in [
        Msg::Hello(hello()),
        session(doc(
            "o1",
            SIZE,
            &[1],
            &Reserved {
                session: 1,
                tab_ids: vec![1],
                pane_ids: vec![1],
            },
        )),
        gone(&d, 1, 1),
        Msg::End,
    ] {
        let p = Peer::greeted(&d);
        p.send(&m);
        check(&p, "o1", "a reservation or a question was expected");
    }

    // After the reservation: only the layout.
    let sent: [fn(&Daemon, &Reserved) -> Msg; 4] = [
        |_, _| Msg::Reserve(reserve("o2", SIZE, &[1], 0)),
        |d, r| gone(d, r.session, r.pane_ids[0]),
        |_, _| Msg::End,
        |_, r| Msg::Query { session: r.session },
    ];
    for f in sent {
        let (p, r) = Peer::reserved(&d, "o2", &[1], 0);
        p.send(&f(&d, &r));
        check(&p, "o2", "the layout was expected");
    }

    // After the layout: only panes and the end.
    let sent: [fn(&Reserved) -> Msg; 3] = [
        |r| session(doc("o3", SIZE, &[2], r)),
        |_| Msg::Reserve(reserve("o3", SIZE, &[2], 0)),
        |r| Msg::Query { session: r.session },
    ];
    for f in sent {
        let (p, r) = Peer::at_panes(&d, "o3", &[2], 0);
        p.send(&f(&r));
        check(&p, "o3", "a pane or the end was expected");
    }

    // The end before every pane came.
    let (p, r) = Peer::at_panes(&d, "o4", &[2], 0);
    p.send(&gone(&d, r.session, r.pane_ids[0]));
    p.send(&Msg::End);
    check(&p, "o4", "a pane of the layout was not sent");

    // Nothing after the end is looked at; the session is made once.
    assert!(d.sessions().is_empty());
}

#[test]
fn a_wrong_descriptor_count_fails_and_leaves_nothing() {
    let d = Daemon::start();
    let w = Window::sleeping(&d, "fds", &[1], 0);
    let null = dev_null();
    let h = w.panes[0]
        .pty
        .as_ref()
        .expect("a running pane")
        .control
        .handover()
        .expect("the pane's descriptors");
    let after = |p: &Peer| {
        let t = p.failed();
        assert!(t.contains("descriptor count"), "{t}");
        d.holds_nothing();
        assert!(d.name_free("fds"));
        assert!(!d.has_session("fds"));
    };

    // A running pane without its descriptors, and with one only.
    for fds in [&[][..], &[h.master.as_fd()][..]] {
        let (p, r) = Peer::at_panes(&d, "fds", &[1], 0);
        p.send_wrong(&Msg::Pane(w.panes[0].msg(r.session, r.pane_ids[0])), fds);
        after(&p);
    }
    // With one too many.
    let (p, r) = Peer::at_panes(&d, "fds", &[1], 0);
    p.send_wrong(
        &Msg::Pane(w.panes[0].msg(r.session, r.pane_ids[0])),
        &[h.master.as_fd(), h.fds()[1], null.as_fd()],
    );
    after(&p);
    // An exited pane with descriptors.
    let (p, r) = Peer::at_panes(&d, "fds", &[1], 0);
    p.send_wrong(
        &gone(&d, r.session, r.pane_ids[0]),
        &[h.master.as_fd(), h.fds()[1]],
    );
    after(&p);
    // Descriptors where none belong: the reservation, the layout, the end.
    let p = Peer::greeted(&d);
    p.send_wrong(
        &Msg::Reserve(reserve("fds", SIZE, &[1], 0)),
        &[null.as_fd()],
    );
    after(&p);
    let (p, r) = Peer::reserved(&d, "fds", &[1], 0);
    p.send_wrong(&session(doc("fds", SIZE, &[1], &r)), &[null.as_fd()]);
    after(&p);
    let (p, r) = Peer::at_panes(&d, "fds", &[1], 0);
    let pane = Msg::Pane(w.panes[0].msg(r.session, r.pane_ids[0]));
    p.send_with(&pane, &[h.master.as_fd(), h.fds()[1]]);
    p.send_wrong(&Msg::End, &[null.as_fd()]);
    after(&p);

    assert!(w.nobody_was_signalled());
}

#[test]
fn descriptors_that_are_not_the_pane_fail_and_leave_nothing() {
    let d = Daemon::start();
    let w = Window::sleeping(&d, "odd", &[2], 0);
    let null = dev_null();
    let (sock, _other) = UnixStream::pair().expect("a socket pair");
    let hand = |i: usize| {
        w.panes[i]
            .pty
            .as_ref()
            .expect("a running pane")
            .control
            .handover()
            .expect("the pane's descriptors")
    };
    let (a, b) = (hand(0), hand(1));
    let cases: [(BorrowedFd<'_>, BorrowedFd<'_>, &str); 5] = [
        // The pidfd of another process than the frame's pid.
        (a.master.as_fd(), b.fds()[1], "names another process"),
        // A master that is no terminal.
        (null.as_fd(), a.fds()[1], "not a terminal"),
        (sock.as_fd(), a.fds()[1], "not a terminal"),
        // A pidfd that is none.
        (a.master.as_fd(), null.as_fd(), "not a pidfd"),
        // The two the wrong way round.
        (a.fds()[1], a.master.as_fd(), "not a terminal"),
    ];
    for (master, pidfd, needle) in cases {
        let (p, r) = Peer::at_panes(&d, "odd", &[2], 0);
        // The second pane is fine and held when the first one is refused.
        p.send_with(
            &Msg::Pane(w.panes[1].msg(r.session, r.pane_ids[1])),
            &[b.master.as_fd(), b.fds()[1]],
        );
        p.send_with(
            &Msg::Pane(w.panes[0].msg(r.session, r.pane_ids[0])),
            &[master, pidfd],
        );
        let t = p.failed();
        assert!(t.contains(needle), "{needle}: {t}");
        d.holds_nothing();
        assert!(d.name_free("odd"));
        assert!(!d.has_session("odd"));
        assert!(w.nobody_was_signalled(), "{needle}");
    }

    // A pid that is not the pidfd's process (the frame lies).
    let (p, r) = Peer::at_panes(&d, "odd", &[2], 0);
    let mut m = w.panes[0].msg(r.session, r.pane_ids[0]);
    m.pid = w.panes[1].pid;
    p.send_with(&Msg::Pane(m), &[a.master.as_fd(), a.fds()[1]]);
    let t = p.failed();
    assert!(t.contains("names another process"), "{t}");
    d.holds_nothing();
    assert!(w.nobody_was_signalled());

    // A state that does not restore.
    let (p, r) = Peer::at_panes(&d, "odd", &[2], 0);
    let mut m = w.panes[0].msg(r.session, r.pane_ids[0]);
    m.snapshot = vec![1, 2, 3];
    p.send_with(&Msg::Pane(m), &[a.master.as_fd(), a.fds()[1]]);
    let t = p.failed();
    assert!(t.starts_with(&format!("pane {}:", r.pane_ids[0])), "{t}");
    d.holds_nothing();
    assert!(w.nobody_was_signalled());
}

#[test]
fn panes_and_layouts_outside_the_reservation_fail() {
    let d = Daemon::start();
    let after = |p: &Peer, needle: &str| {
        let t = p.failed();
        assert!(t.contains(needle), "{needle}: {t}");
        d.holds_nothing();
        assert!(d.name_free("res"));
        assert!(!d.has_session("res"));
    };

    // A pane the layout does not have, one of another session, one twice.
    let (p, r) = Peer::at_panes(&d, "res", &[2], 0);
    p.send(&gone(&d, r.session, r.pane_ids[1] + 1_000_000));
    after(&p, "not a pane of the layout");
    let (p, r) = Peer::at_panes(&d, "res", &[2], 0);
    p.send(&gone(&d, r.session + 1, r.pane_ids[0]));
    after(&p, "not a pane of the layout");
    let (p, r) = Peer::at_panes(&d, "res", &[2], 0);
    p.send(&gone(&d, r.session, r.pane_ids[0]));
    p.send(&gone(&d, r.session, r.pane_ids[0]));
    after(&p, "sent twice");

    // A layout that is not the reserved one.
    type Change = fn(&mut LayoutDoc);
    let cases: [(Change, &str); 4] = [
        (|doc| doc.session.0 += 1, "not the reserved session"),
        (|doc| doc.name = "other".into(), "not the reserved session"),
        (|doc| doc.cols += 1, "another size"),
        (
            |doc| {
                // One pane parked instead of shown.
                let moved = doc.panes[1].pane;
                let tab = doc.tabs[0].id;
                doc.tabs[0].root = Node::Leaf(doc.panes[0].pane);
                doc.tray.push(TrayDoc {
                    pane: moved,
                    from_tab: tab,
                    parked_ms: 0,
                    started_ms: 0,
                    state: TaskStateDoc::Running,
                    bell: false,
                    activity: false,
                    unseen: false,
                    title: String::new(),
                });
            },
            "other counts",
        ),
    ];
    for (change, needle) in cases {
        let (p, r) = Peer::reserved(&d, "res", &[2], 0);
        let mut sent = doc("res", SIZE, &[2], &r);
        change(&mut sent);
        p.send(&session(sent));
        after(&p, needle);
    }

    // A layout over ids that were not handed out.
    let ids: [fn(&mut Reserved); 2] = [
        |r| r.pane_ids[1] += 1_000_000,
        |r| r.tab_ids[0] += 1_000_000,
    ];
    for change in ids {
        let (p, mut r) = Peer::reserved(&d, "res", &[2], 0);
        change(&mut r);
        p.send(&session(doc("res", SIZE, &[2], &r)));
        after(&p, "an id that was not reserved");
    }

    // Fewer panes than were reserved.
    let (p, mut r) = Peer::reserved(&d, "res", &[2], 0);
    r.pane_ids.pop();
    p.send(&session(doc("res", SIZE, &[1], &r)));
    after(&p, "other counts");
}

#[test]
fn a_window_that_asks_for_a_free_name_gets_the_next_one_and_is_bound_under_it() {
    let d = Daemon::start();
    let c = d.conn();
    assert!(matches!(c.new_session("work"), ControlMsg::Created { .. }));
    assert!(matches!(
        c.new_session("work-2"),
        ControlMsg::Created { .. }
    ));
    let p = Peer::greeted(&d);
    p.send(&Msg::ReserveFree(reserve("work", SIZE, &[1], 0)));
    let (name, r) = match p.recv() {
        Msg::ReservedAs { name, reserved } => (name, reserved),
        m => panic!("no reservation: {m:?}"),
    };
    assert_eq!(name, "work-3");
    // Held for everybody else from now on.
    assert!(matches!(c.new_session("work-3"), ControlMsg::Error { .. }));
    // The layout names the session as the daemon held it; the name the
    // window asked for is not the one held.
    p.send(&session(doc("work", SIZE, &[1], &r)));
    let _ = p.failed();
    d.holds_nothing();
    let p = Peer::greeted(&d);
    p.send(&Msg::ReserveFree(reserve("work", SIZE, &[1], 0)));
    let r = match p.recv() {
        Msg::ReservedAs { name, reserved } if name == "work-3" => reserved,
        m => panic!("no reservation: {m:?}"),
    };
    p.send(&session(doc("work-3", SIZE, &[1], &r)));
    // A free name is taken as it is.
    drop(p);
    d.holds_nothing();
    let p = Peer::greeted(&d);
    p.send(&Msg::ReserveFree(reserve("fresh", SIZE, &[1], 0)));
    assert!(matches!(p.recv(), Msg::ReservedAs { name, .. } if name == "fresh"));
    drop(p);
    d.holds_nothing();
}

#[test]
fn a_name_in_use_or_held_is_refused() {
    let d = Daemon::start();
    let c = d.conn();
    assert!(matches!(c.new_session("taken"), ControlMsg::Created { .. }));

    // A running session has the name.
    let mut client = Client::connect(&d.path, APP, WAIT).expect("welcomed");
    match client.reserve(reserve("taken", SIZE, &[1], 0)) {
        Err(ClientError::Refused {
            reason: RefuseReason::NameTaken,
            text,
        }) => assert!(text.contains("taken"), "{text}"),
        other => panic!("not refused: {other:?}"),
    }
    d.holds_nothing();
    // The daemon closed: the next name goes on a new connection.
    assert!(client.reserve(reserve("free", SIZE, &[1], 0)).is_err());
    d.holds_nothing();

    // A held name is taken for everybody else, and free again afterwards.
    let (p, _r) = Peer::reserved(&d, "held", &[1], 0);
    assert!(matches!(c.new_session("held"), ControlMsg::Error { .. }));
    assert!(!d.has_session("held"));
    drop(p);
    d.holds_nothing();
    assert!(matches!(c.new_session("held"), ControlMsg::Created { .. }));

    // A window that became a session has its name.
    let mut w = Window::sleeping(&d, "mine", &[1], 0);
    w.hand_over(&d).expect("bound");
    let again = Window::sleeping(&d, "mine", &[1], 0);
    match again.offer(&d) {
        Err(ClientError::Refused {
            reason: RefuseReason::NameTaken,
            ..
        }) => {}
        other => panic!("not refused: {:?}", other.map(|(_, r)| r)),
    }
    d.holds_nothing();
    assert!(again.nobody_was_signalled());
    assert_eq!(d.sessions().len(), 3);
}

#[test]
fn limits_are_checked_when_reserving() {
    // One session at most.
    let d = Daemon::start_with(&Options {
        limits: Some(|l| l.sessions = 1),
        ..Options::default()
    });
    let c = d.conn();
    assert!(matches!(c.new_session("only"), ControlMsg::Created { .. }));
    let p = Peer::greeted(&d);
    p.send(&Msg::Reserve(reserve("second", SIZE, &[1], 0)));
    let (reason, text) = p.refused();
    assert_eq!(reason, RefuseReason::Limits, "{text}");
    assert!(p.closed());
    d.holds_nothing();
    assert_eq!(d.sessions().len(), 1);

    // Two panes a session at most: parked ones count. A held window
    // counts against the limits of a session made meanwhile.
    let d = Daemon::start_with(&Options {
        limits: Some(|l| {
            l.panes_per_session = 2;
            l.sessions = 2;
        }),
        ..Options::default()
    });
    let p = Peer::greeted(&d);
    p.send(&Msg::Reserve(reserve("wide", SIZE, &[2], 1)));
    let (reason, text) = p.refused();
    assert_eq!(reason, RefuseReason::Limits, "{text}");
    d.holds_nothing();
    let (p, _r) = Peer::reserved(&d, "fits", &[1], 1);
    let c = d.conn();
    assert!(matches!(c.new_session("one"), ControlMsg::Created { .. }));
    assert!(matches!(c.new_session("two"), ControlMsg::Error { .. }));
    drop(p);
    d.holds_nothing();
    assert!(matches!(c.new_session("two"), ControlMsg::Created { .. }));

    // More tabs than a session may have.
    let d = Daemon::start_with(&Options {
        limits: Some(|l| l.tabs_per_session = 2),
        ..Options::default()
    });
    let p = Peer::greeted(&d);
    p.send(&Msg::Reserve(reserve("tabs", SIZE, &[1, 1, 1], 0)));
    let (reason, text) = p.refused();
    assert_eq!(reason, RefuseReason::Limits, "{text}");
    d.holds_nothing();
    assert!(d.sessions().is_empty());
}

#[test]
fn a_peer_of_another_user_is_closed_unanswered() {
    let d = Daemon::start_with(&Options {
        other_user: true,
        ..Options::default()
    });
    let p = Peer::connect(&d);
    // Whatever it sends is not read: no welcome, no refusal, just closed.
    let _ = wire::send(&p.ch, &Msg::Hello(hello()), &[]);
    assert!(p.closed());
    assert!(matches!(
        Client::connect(&d.path, APP, WAIT),
        Err(ClientError::Channel(_))
    ));
    d.holds_nothing();
    assert!(d.sessions().is_empty());
}

#[test]
fn a_connection_dropped_at_any_step_leaves_nothing() {
    let d = Daemon::start();
    let mut w = Window::sleeping(&d, "drops", &[2], 1);
    for step in 0..6 {
        match step {
            0 => drop(UnixStream::connect(&d.path).expect("the adopt socket")),
            1 => drop(Client::connect(&d.path, APP, WAIT).expect("welcomed")),
            _ => {
                let mut c = Client::connect(&d.path, APP, WAIT).expect("welcomed");
                let r = c.reserve(w.reserve()).expect("reserved");
                if step >= 3 {
                    c.send_session(w.doc(&r), Window::facts(&r))
                        .expect("the layout is sent");
                }
                let sent = match step {
                    4 => 1,
                    5 => w.panes.len(),
                    _ => 0,
                };
                for (p, id) in w.panes.iter().zip(&r.pane_ids).take(sent) {
                    p.send(&mut c, r.session, *id).expect("the pane is sent");
                }
                drop(c);
            }
        }
        d.holds_nothing();
        assert!(d.name_free("drops"), "step {step}: the name is held");
        assert!(d.sessions().is_empty(), "step {step}");
        assert!(w.nobody_was_signalled(), "step {step}");
    }

    // Given up with a word for the log: the same.
    let (c, _r) = w.offer(&d).expect("offered");
    c.abandon("the window changed its mind");
    d.holds_nothing();
    assert!(d.name_free("drops"));
    assert!(w.nobody_was_signalled());

    // Nothing was read or used up: the same window is handed over whole.
    let (r, b) = w.hand_over(&d).expect("bound");
    assert!(b.not_started.is_empty());
    w.assert_same_in(&d, &r);
    assert!(w.nobody_was_signalled());
}

#[test]
fn a_refusal_of_the_actor_at_the_end_lets_every_pane_go() {
    let d = Daemon::start();
    let mut w = Window::sleeping(&d, "late", &[2], 1);
    let (c, r) = w.offer(&d).expect("offered");
    // The hold is gone by the time the end arrives.
    assert!(d.handle.post(ActorMsg::AdoptRelease(SessionId(r.session))));
    match c.end() {
        Err(ClientError::Failed(t)) => assert!(t.contains("nothing is held"), "{t}"),
        other => panic!("not failed: {other:?}"),
    }
    d.holds_nothing();
    assert!(d.sessions().is_empty());
    for id in &r.pane_ids {
        assert!(d.handle.panes().get(PaneId(*id)).is_none());
    }
    assert_eq!(
        query(&d.path, APP, r.session, WAIT).expect("an answer"),
        QueryAnswer::Unknown
    );
    assert!(w.nobody_was_signalled());

    // The window still has everything.
    let (r, b) = w.hand_over(&d).expect("bound");
    assert!(b.not_started.is_empty());
    w.assert_same_in(&d, &r);
}

#[test]
fn a_question_is_answered_after_the_hand_over_before_it() {
    let d = Daemon::start();
    let (p, r) = Peer::reserved(&d, "slow", &[1], 0);
    let path = d.path.clone();
    let session = r.session;
    let asked = std::thread::spawn(move || query(&path, APP, session, WAIT));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!asked.is_finished(), "answered while the hand-over ran");
    drop(p);
    let answer = asked.join().expect("the asking thread").expect("an answer");
    assert_eq!(answer, QueryAnswer::Unknown);
    d.holds_nothing();
}

#[test]
fn more_waiting_connections_than_allowed_are_refused() {
    let d = Daemon::start();
    let (first, _r) = Peer::reserved(&d, "first", &[1], 0);
    let waiting: Vec<UnixStream> = (0..WAITING)
        .map(|_| UnixStream::connect(&d.path).expect("the adopt socket"))
        .collect();
    let extra = Peer::connect(&d);
    extra.send(&Msg::Hello(hello()));
    let (reason, text) = extra.refused();
    assert_eq!(reason, RefuseReason::Busy, "{text}");
    assert!(extra.closed());
    // The served one is not disturbed, the waiting ones get their turn.
    assert!(!d.name_free("first"));
    drop(first);
    drop(waiting);
    // Once the queue has drained there is room again.
    eventually("a later connection is served", || {
        matches!(query(&d.path, APP, 1, WAIT), Ok(QueryAnswer::Unknown))
    });
    d.holds_nothing();
}

#[test]
fn another_version_is_refused_before_anything_is_held() {
    let d = Daemon::start();
    let p = Peer::connect(&d);
    let mut h = hello();
    h.version += 1;
    p.send(&Msg::Hello(h));
    let (reason, text) = p.refused();
    assert_eq!(reason, RefuseReason::Version, "{text}");
    assert!(p.closed());
    // A saved state newer than the daemon's.
    let p = Peer::connect(&d);
    let mut h = hello();
    h.saved_state_version += 1;
    p.send(&Msg::Hello(h));
    assert_eq!(p.refused().0, RefuseReason::Version);
    // Another protocol altogether.
    let p = Peer::connect(&d);
    let mut h = hello();
    h.magic = super::super::wire::MAGIC;
    let f = wire::encode(&Msg::Hello(h)).expect("a frame");
    p.ch.send_frame(&f, &[]).expect("sent");
    assert!(p.failed().contains("invalid frame"));
    d.holds_nothing();
}

#[test]
fn no_hand_over_while_the_daemon_is_upgraded_and_none_the_other_way() {
    let d = Daemon::start();
    // An upgrade holds the gate.
    let upgrade = lock(&d.gate);
    let p = Peer::greeted(&d);
    p.send(&Msg::Reserve(reserve("gated", SIZE, &[1], 0)));
    let (reason, text) = p.refused();
    assert_eq!(reason, RefuseReason::Busy, "{text}");
    assert!(d.name_free("gated"));
    drop(upgrade);
    // A hand-over holds it from the reservation on.
    let (p, _r) = Peer::reserved(&d, "gated", &[1], 0);
    assert!(d.gate.try_lock().is_err());
    assert!(matches!(d.probe("other"), Err(AdoptRefusal::Busy(_))));
    drop(p);
    d.holds_nothing();
}

#[test]
fn a_pane_of_another_size_is_brought_to_its_place() {
    let d = Daemon::start();
    let mut w = Window::sleeping(&d, "sized", &[2], 0);
    let place = w.panes[0].size;
    let mut odd = WinPane::run(&d, SLEEP, (place.0 + 7, place.1 + 3));
    odd.history("odd", 5);
    w.panes[0] = odd;
    let (r, b) = w.hand_over(&d).expect("bound");
    assert!(b.not_started.is_empty());
    let h = d
        .handle
        .panes()
        .get(PaneId(r.pane_ids[0]))
        .expect("the pane runs");
    assert_eq!(h.size(), place);
    let now = h.pane().lock().size();
    assert_eq!((now.cols, now.rows), place);
    assert!(d.view(r.pane_ids[0]).1.contains("odd line 4"));
    assert!(w.nobody_was_signalled());
}

#[test]
fn a_pane_that_had_exited_is_kept_without_a_second_report() {
    let d = Daemon::start_with(&Options {
        toml: "shell.on_exit = \"hold\"",
        ..Options::default()
    });
    let events = d.conn();
    events.subscribe(&["pane.*", "session.*"]);
    let mut w = Window::build(&d, "ended", &[2], 0, |i| (i == 0).then_some(SLEEP));
    let (r, b) = w.hand_over(&d).expect("bound");
    assert!(b.not_started.is_empty(), "{b:?}");
    events.event("session.created");
    assert!(events.none_within(Duration::from_millis(500), |m| notice(m, "pane.exited")));
    // Its last screen is there, and the session has both panes.
    assert!(d.view(r.pane_ids[1]).1.contains("pane1 line 39"));
    let c = d.conn();
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("ended".into()),
        params: attach_params(SIZE.0, SIZE.1),
    });
    match c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
        ControlMsg::Attached { layout, .. } => {
            assert_eq!(layout.panes.len(), 2);
            let dead = layout
                .panes
                .iter()
                .find(|f| f.pane.0 == r.pane_ids[1])
                .expect("the exited pane");
            assert_eq!(dead.exited.and_then(|e| e.code), Some(3));
        }
        _ => unreachable!(),
    }
    assert!(w.nobody_was_signalled());
}

#[test]
fn a_program_that_ends_after_the_hand_over_reports_its_exit_code() {
    fn find<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
        match v {
            serde_json::Value::Object(m) => {
                m.get(key).or_else(|| m.values().find_map(|x| find(x, key)))
            }
            serde_json::Value::Array(a) => a.iter().find_map(|x| find(x, key)),
            _ => None,
        }
    }
    let d = Daemon::start_with(&Options {
        toml: "shell.on_exit = \"hold\"",
        ..Options::default()
    });
    let events = d.conn();
    events.subscribe(&["pane.*"]);
    let mut w = Window::build(&d, "exits", &[2], 0, |i| {
        Some(if i == 0 { SLEEP } else { "read l; exit 7" })
    });
    let (r, b) = w.hand_over(&d).expect("bound");
    assert!(b.not_started.is_empty(), "{b:?}");
    assert!(events.none_within(Duration::from_millis(300), |m| notice(m, "pane.exited")));
    d.handle
        .panes()
        .get(PaneId(r.pane_ids[1]))
        .expect("the pane runs")
        .write(b"\n".to_vec());
    let json = events.event("pane.exited");
    let v: serde_json::Value = serde_json::from_str(&json).expect("an event in JSON");
    match find(&v, "exit_code").and_then(serde_json::Value::as_i64) {
        Some(code) => assert_eq!(code, 7, "{json}"),
        // The exit status of a process that is not the daemon's child is
        // read from its pidfd, which Linux before 6.15 does not offer.
        None => skip(
            "a_program_that_ends_after_the_hand_over_reports_its_exit_code",
            "the kernel does not report exit codes through a pidfd",
        ),
    }
    assert!(alive(w.panes[0].pid));
}

#[test]
fn a_silent_peer_is_dropped_after_the_hello_wait() {
    let d = Daemon::start();
    let p = Peer::connect(&d);
    let start = Instant::now();
    let said = wire::recv(&p.ch, Some(start + HELLO_WAIT + Duration::from_secs(5)));
    assert!(start.elapsed() >= HELLO_WAIT - Duration::from_millis(100));
    match said {
        Ok((Msg::Failed(_), _)) | Err(_) => {}
        Ok((m, _)) => panic!("answered a silent peer: {m:?}"),
    }
    // The next one is served.
    assert_eq!(
        query(&d.path, APP, 1, WAIT).expect("an answer"),
        QueryAnswer::Unknown
    );
}

/// A shell handed over at its prompt sends no mark before its next
/// command, so the daemon reads the newest mark the window's screen had
/// (session-control 2.8). No record and no event come from an old mark.
#[test]
fn an_adopted_pane_is_seeded_from_the_marks_on_its_screen() {
    use crabitty_session_proto::command::MarkLevel;
    let mut d = Daemon::start();
    let quiet = d.conn();
    quiet.subscribe(&["shell.*"]);
    let mut w = Window::sleeping(&d, "desk", &[2, 1], 0);
    // The first pane sits at a prompt after one command, the second is in
    // the middle of one, the third never had a mark.
    w.panes[0].term.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07done\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07",
    );
    w.panes[1]
        .term
        .advance(b"\x1b]133;A\x07$ \x1b]133;B\x07sleep 600\r\n\x1b]133;C\x07");
    let (r, b) = w.hand_over(&d).expect("the window is bound");
    assert!(b.not_started.is_empty(), "{b:?}");

    let c = d.conn();
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("desk".into()),
        params: attach_params(SIZE.0, SIZE.1),
    });
    c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let want = [
        (MarkLevel::Prompt, true),
        (MarkLevel::Full, false),
        (MarkLevel::None, false),
    ];
    for (i, (id, (level, prompt))) in r.pane_ids.iter().zip(want).enumerate() {
        c.send(ControlMsg::CommandsRequest {
            call: 40 + i as u32,
            pane: PaneId(*id),
            after: 0,
            max: 128,
        });
        let ControlMsg::CommandsReply {
            marks,
            at_prompt,
            running,
            oldest,
            newest,
            records,
            ..
        } = c.expect("CommandsReply", |m| {
            matches!(m, ControlMsg::CommandsReply { .. })
        })
        else {
            unreachable!()
        };
        assert_eq!((marks, at_prompt), (level, prompt), "pane {i}");
        assert!(records.is_empty(), "pane {i}: {records:?}");
        assert_eq!((running, oldest, newest), (None, 0, 0), "pane {i}");
    }
    assert!(quiet.none_within(
        Duration::from_millis(300),
        |m| matches!(m, ControlMsg::EventNotice { json } if json.contains("\"shell."))
    ));
    assert!(w.all_alive());
    d.stop();
}
