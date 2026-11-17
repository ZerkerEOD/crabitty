//! The GUI's tmux sessions over SSH pipes (spec 11.1 placement 1;
//! WP-TMUXI): a [`SessionLink`] over `ssh -T … -- tmux -C attach [-t S]`,
//! so a tmux session shows as a session window with native tabs and splits.
//!
//! - The remote words are `tmux -C attach`, plus `-t NAME` when the name
//!   fits `[A-Za-z0-9._-]{1,64}` (spec 11.1); any other name is never put
//!   on the ssh command line: the link attaches without `-t` and switches
//!   by id (`switch-client -t '$ID'`) through tmux's own command parser.
//! - The control-mode logic is the daemon's adoption engine
//!   ([`engine`], shared source), so both placements map tmux alike:
//!   windows are tabs, panes are panes (core ids), layouts are split
//!   trees with tmux's exact cell sizes, intents become commands built by
//!   `tmux_cc::Commands` only, unsupported features are refused with the
//!   reason of [`engine::unsupported`] (spec 11.3), input is
//!   `send-keys -H`.
//! - Panes are core panes over a [`TmuxPaneSource`] (engine role
//!   `Mirror`: tmux answers its programs' queries, so nothing a pane
//!   prints is ever written back to tmux; tmux decides sizes). A read-only
//!   link drops input and refuses intents (`Forbidden`).
//!
//! Untrusted input (threat model B10): everything tmux sends goes through
//! the strict control-mode parser and the engine's checks; text reaches
//! the window only as engine cells and sanitised names.
//!
//! TEMPORARY SHIM: this crate does not depend on `hermitty-tmux-cc` yet
//! (its `Cargo.toml` is not WP-TMUXI's). Until the integration owner adds
//! `hermitty-tmux-cc = { version = "0.0.0", path = "../tmux-cc" }`, the
//! control-mode modules are compiled in from their sources below (`cc`):
//! `parser.rs` and `layout.rs` unchanged, `commands.rs` and `model.rs` as
//! copies in `crates/sessiond/src/tmux/cc_shim/` that differ only by
//! `crate::` written `super::` (a sessiond test keeps them identical).
//! With the dependency, `mod cc { … }` becomes `use hermitty_tmux_cc as
//! cc;` and the copies go.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use hermitty_core::layout::PaneId as CorePane;
use hermitty_core::session::{
    ChannelId, ClientAnswer, ConnectionState, IntentId, LayoutView, Presence, SessionInfoView,
    SessionLink, SessionUpdate,
};
use hermitty_core::session_layout::{IdentityIds, SessionLayout};
use hermitty_core::{Pane, PaneInput, PaneSource, Waker};
use hermitty_session_proto::ids::{PaneId, SessionId};
use hermitty_session_proto::intent::{Intent, IntentOutcome};
use hermitty_session_proto::layout::PaneMetaDoc;
use hermitty_session_proto::msg::{GoneReason, Notification, Role, ViewMode};
use hermitty_session_transport::{SshOptions, SshTarget, Transport};
use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::{Config, Size, Terminal};

// ---------------------------------------------------------------- TEMPORARY SHIM
// The control-mode crate's modules, compiled from their sources until
// this crate depends on `hermitty-tmux-cc` (see the module comment). They
// sit side by side here because the two copies refer to each other as
// `super::parser` and `super::layout`.
#[doc(hidden)]
#[allow(dead_code, missing_docs)]
#[path = "../../tmux-cc/src/parser.rs"]
pub mod parser;

#[doc(hidden)]
#[allow(dead_code, missing_docs)]
#[path = "../../tmux-cc/src/layout.rs"]
pub mod layout;

#[doc(hidden)]
#[allow(dead_code, missing_docs)]
#[path = "../../sessiond/src/tmux/cc_shim/commands.rs"]
pub mod commands;

#[doc(hidden)]
#[allow(dead_code, missing_docs)]
#[path = "../../sessiond/src/tmux/cc_shim/model.rs"]
pub mod model;

/// The control-mode crate as the shared engine names it (`super::cc`).
#[doc(hidden)]
pub mod cc {
    pub use super::{commands, layout, model, parser};
    pub use commands::{Command, CommandError, Commands, TmuxVersion};
    pub use layout::{Layout, LayoutParseError, TreeSpec, Unrepresentable, layout_to_tree};
    pub use model::{Change, ServerModel};
    pub use parser::{ControlParser, Expect, Limits, MAX_LINE, Notification, ParseError};
}
// ---------------------------------------------------------------- end of shim

/// The tmux behaviour relied on but not verified (shared with the
/// daemon).
#[path = "../../sessiond/src/tmux/facts.rs"]
pub mod facts;

/// The control-mode session engine (shared with the daemon's adoption).
#[path = "../../sessiond/src/tmux/engine.rs"]
pub mod engine;

/// The scripted fake tmux (shared with the daemon's tests).
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../sessiond/src/tmux/fake.rs"]
mod fake;

use engine::{Engine, Event, MODE_TEXT, Options, Target};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The remote program (resolved by the remote login shell's `PATH`).
pub const REMOTE_TMUX: &str = "tmux";

/// The remote words for `session` and how the engine finds it (spec
/// 11.1): `tmux -C attach -t NAME` for an ssh-safe name, else
/// `tmux -C attach` and a switch by id.
#[must_use]
pub fn remote_words(session: Option<&str>) -> (Vec<String>, Target) {
    let mut w: Vec<String> = vec![REMOTE_TMUX.into(), "-C".into(), "attach".into()];
    match session {
        None => (w, Target::Attached),
        Some(s) if cc::commands::ssh_safe_session_name(s) => {
            w.push("-t".into());
            w.push(s.into());
            (w, Target::Attached)
        }
        Some(s) => (w, Target::Switch(s.to_owned())),
    }
}

/// How a link starts (everything but the transport).
#[derive(Clone)]
pub struct TmuxLinkOptions {
    /// `ReadOnly` drops input and refuses intents.
    pub role: Role,
    /// Reported in [`SessionLink::info`].
    pub view: ViewMode,
    /// Woken whenever updates are queued.
    pub waker: Arc<dyn Waker>,
    /// The panes' engine configuration (role forced to `Mirror`).
    pub engine: Config,
    /// `pause-after` in seconds (ADR 0107).
    pub pause_after_s: u32,
    /// How `ssh` runs.
    pub ssh: SshOptions,
}

impl std::fmt::Debug for TmuxLinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxLinkOptions")
            .field("role", &self.role)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

impl Default for TmuxLinkOptions {
    fn default() -> Self {
        Self {
            role: Role::ReadWrite,
            view: ViewMode::Follow,
            waker: Arc::new(NoWake),
            engine: Config::default(),
            pause_after_s: 5,
            ssh: SshOptions::default(),
        }
    }
}

/// Attaches a tmux session over SSH as a session link (no waker: the
/// caller polls [`SessionLink::take_updates`]; see [`attach_tmux_with`]).
pub fn attach_tmux(
    target: &SshTarget,
    session: Option<&str>,
) -> Result<Box<dyn SessionLink>, String> {
    attach_tmux_with(target, session, TmuxLinkOptions::default())
}

/// Attaches a tmux session over SSH: `target` with its remote words
/// replaced by [`remote_words`] (`SshTarget.extra`, spec 7.2).
pub fn attach_tmux_with(
    target: &SshTarget,
    session: Option<&str>,
    o: TmuxLinkOptions,
) -> Result<Box<dyn SessionLink>, String> {
    let (words, t) = remote_words(session);
    let mut ssh = target.clone();
    ssh.extra = words;
    let transport = hermitty_session_transport::connect_ssh_with(&ssh, &o.ssh)
        .map_err(|e| format!("cannot reach {}: {e}", ssh.alias))?;
    let link = TmuxLink::over(transport, t, Some(ssh.alias.clone()), o)?;
    Ok(Box::new(link))
}

enum Msg {
    Bytes(Vec<u8>),
    Eof,
    Intent(u64, Intent),
    Input(PaneId, Vec<u8>),
    Area(u16, u16),
    Detach,
    Timeout,
}

/// How long `ssh` login and the attach may take before the link gives up
/// (long enough for a password or key prompt; fact 1: a tmux that never
/// sends its startup block would otherwise leave the window connecting).
pub const ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// A tmux pane's source in the window: input to tmux as `send-keys -H`
/// (dropped on a read-only link); tmux decides sizes; closing is an intent.
pub struct TmuxPaneSource {
    pane: PaneId,
    tx: Mutex<Sender<Msg>>,
    read_only: bool,
}

impl std::fmt::Debug for TmuxPaneSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxPaneSource")
            .field("pane", &self.pane)
            .finish_non_exhaustive()
    }
}

impl PaneSource for TmuxPaneSource {
    fn write(&self, bytes: Vec<u8>) {
        if !self.read_only && !bytes.is_empty() {
            let _ = lock(&self.tx).send(Msg::Input(self.pane, bytes));
        }
    }

    fn resize(&self, _: hermitty_pty::WinSize) {}

    fn terminate(&self) {}

    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }

    fn owns_geometry(&self) -> bool {
        false
    }
}

struct State {
    updates: Vec<SessionUpdate>,
    info: SessionInfoView,
    next_intent: u64,
}

struct Shared {
    st: Mutex<State>,
    waker: Arc<dyn Waker>,
}

impl Shared {
    fn push(&self, u: Vec<SessionUpdate>) {
        if u.is_empty() {
            return;
        }
        lock(&self.st).updates.extend(u);
        self.waker.wake();
    }
}

/// A tmux session shown as a session window.
pub struct TmuxLink {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    role: Role,
    stop: hermitty_session_transport::ShutdownHandle,
}

impl std::fmt::Debug for TmuxLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxLink")
            .field("info", &lock(&self.shared.st).info)
            .finish_non_exhaustive()
    }
}

impl Drop for TmuxLink {
    /// Detaches (tmux answers `%exit` and the worker closes the
    /// transport); a tmux that does not answer loses the transport after
    /// a short grace, so a dropped window never leaves `ssh` running.
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Detach);
        let stop = self.stop.clone();
        let _ = std::thread::Builder::new()
            .name("tmux-link-close".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                stop.shutdown();
            });
    }
}

impl TmuxLink {
    /// A link over a transport already running `tmux -C attach …` at the
    /// other end (the ssh pipe; tests use an in-process fake).
    pub fn over(
        transport: Box<dyn Transport>,
        target: Target,
        alias: Option<String>,
        o: TmuxLinkOptions,
    ) -> Result<Self, String> {
        let stop = transport.shutdown_handle();
        let writer = transport
            .split_writer()
            .map_err(|e| format!("cannot write to tmux: {e}"))?;
        let (tx, rx) = channel::<Msg>();
        let shared = Arc::new(Shared {
            st: Mutex::new(State {
                updates: vec![SessionUpdate::Connection(ConnectionState::Connecting)],
                info: SessionInfoView {
                    name: "tmux".into(),
                    host: alias.clone().unwrap_or_default(),
                    alias,
                    role: o.role,
                    view: o.view,
                    state: ConnectionState::Connecting,
                    tmux: true,
                },
                next_intent: 1,
            }),
            waker: Arc::clone(&o.waker),
        });
        {
            let tx = tx.clone();
            let mut transport = transport;
            std::thread::Builder::new()
                .name("tmux-link-read".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 64 << 10];
                    loop {
                        match std::io::Read::read(&mut transport, &mut buf) {
                            Ok(0) | Err(_) => {
                                let _ = tx.send(Msg::Eof);
                                return;
                            }
                            Ok(n) => {
                                if tx.send(Msg::Bytes(buf[..n].to_vec())).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                })
                .map_err(|e| format!("cannot start the tmux reader: {e}"))?;
        }
        {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("tmux-link-timer".into())
                .spawn(move || {
                    std::thread::sleep(ATTACH_TIMEOUT);
                    let _ = tx.send(Msg::Timeout);
                })
                .map_err(|e| format!("cannot start the tmux timer: {e}"))?;
        }
        let mut worker = Worker {
            engine: Engine::new(Options {
                pause_after_s: o.pause_after_s,
                ..Options::new(target, SessionId(0))
            }),
            writer,
            shared: Arc::clone(&shared),
            tx: tx.clone(),
            panes: BTreeMap::new(),
            config: o.engine,
            read_only: o.role == Role::ReadOnly,
            stop: stop.clone(),
        };
        std::thread::Builder::new()
            .name("tmux-link".into())
            .spawn(move || worker.run(&rx))
            .map_err(|e| format!("cannot start the tmux link: {e}"))?;
        Ok(Self {
            shared,
            tx,
            role: o.role,
            stop,
        })
    }
}

impl SessionLink for TmuxLink {
    fn info(&self) -> SessionInfoView {
        lock(&self.shared.st).info.clone()
    }

    fn send_intent(&self, i: Intent) -> IntentId {
        let id = {
            let mut st = lock(&self.shared.st);
            let id = st.next_intent;
            st.next_intent += 1;
            id
        };
        if self.role == Role::ReadOnly {
            self.shared.push(vec![SessionUpdate::IntentResult {
                id: IntentId(id),
                outcome: IntentOutcome::Forbidden,
            }]);
        } else {
            let _ = self.tx.send(Msg::Intent(id, i));
        }
        IntentId(id)
    }

    fn take_updates(&self) -> Vec<SessionUpdate> {
        std::mem::take(&mut lock(&self.shared.st).updates)
    }

    fn report_area(&self, cols: u16, rows: u16, _cell_px: (u16, u16)) {
        if self.role == Role::ReadWrite {
            let _ = self.tx.send(Msg::Area(cols, rows));
        }
    }

    fn presence(&self, _: Presence) {}

    fn answer(&self, _: ClientAnswer) {}

    fn set_view(&self, v: ViewMode) {
        lock(&self.shared.st).info.view = v;
    }

    fn open_channel(&self, _plugin: &str, _name: &str) -> Result<ChannelId, String> {
        Err("plugin channels are not available in tmux sessions".into())
    }

    fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}

    fn detach(&self) {
        let _ = self.tx.send(Msg::Detach);
    }
}

struct Worker {
    engine: Engine,
    writer: Box<dyn std::io::Write + Send>,
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    panes: BTreeMap<u64, (PaneInput, Arc<Mutex<Terminal>>)>,
    config: Config,
    read_only: bool,
    stop: hermitty_session_transport::ShutdownHandle,
}

impl Worker {
    fn run(&mut self, rx: &Receiver<Msg>) {
        while let Ok(m) = rx.recv() {
            match m {
                Msg::Bytes(b) => self.engine.feed(&b),
                Msg::Eof => {
                    if !self.engine.is_over() {
                        self.closed("the connection to tmux closed".into(), None);
                    }
                    return;
                }
                Msg::Intent(id, i) => self.engine.intent(id, &i),
                Msg::Input(p, b) => {
                    if !self.read_only {
                        let _ = self.engine.input(p, &b);
                    }
                }
                Msg::Area(c, r) => self.engine.resize(c, r),
                Msg::Detach => {
                    if self.engine.is_over() {
                        self.stop.shutdown();
                        return;
                    }
                    self.engine.detach();
                }
                Msg::Timeout => {
                    if !self.engine.is_live() && !self.engine.is_over() {
                        self.closed(
                            facts::broken(
                                facts::STARTUP_BLOCK,
                                "the attach did not finish in time",
                            ),
                            None,
                        );
                        return;
                    }
                }
            }
            let out = self.engine.take_commands();
            if !out.is_empty()
                && self
                    .writer
                    .write_all(&out)
                    .and_then(|()| self.writer.flush())
                    .is_err()
            {
                self.closed("cannot write to tmux".into(), None);
                return;
            }
            let mut updates = Vec::new();
            let mut over = false;
            for e in self.engine.take_events() {
                over |= self.event(e, &mut updates);
            }
            self.shared.push(updates);
            if over {
                self.stop.shutdown();
                return;
            }
        }
    }

    fn set_state(&self, s: ConnectionState, u: &mut Vec<SessionUpdate>) {
        lock(&self.shared.st).info.state = s.clone();
        u.push(SessionUpdate::Connection(s));
    }

    fn closed(&mut self, why: String, ended: Option<Option<i32>>) {
        let mut u = Vec::new();
        for (_, (mut input, _)) in std::mem::take(&mut self.panes) {
            input.end_of_output();
        }
        self.set_state(ConnectionState::Closed(why), &mut u);
        if let Some(code) = ended {
            u.push(SessionUpdate::Ended { code });
        }
        self.shared.push(u);
        self.stop.shutdown();
    }

    /// Maps one engine event; `true` when the link is over.
    fn event(&mut self, e: Event, u: &mut Vec<SessionUpdate>) -> bool {
        match e {
            Event::Ready { .. } => {
                if let Some(n) = self.engine.session_name() {
                    lock(&self.shared.st).info.name = n;
                }
                self.set_state(ConnectionState::Connected { screen_mode: false }, u);
            }
            Event::Layout(doc) => match SessionLayout::from_doc(&doc, &mut IdentityIds) {
                Ok(layout) => {
                    lock(&self.shared.st).info.name.clone_from(&doc.name);
                    u.push(SessionUpdate::Size {
                        cols: doc.cols,
                        rows: doc.rows,
                        policy: doc.policy,
                    });
                    u.push(SessionUpdate::Layout(Box::new(LayoutView {
                        name: doc.name.clone(),
                        layout,
                        rev: doc.rev,
                        facts: doc
                            .panes
                            .iter()
                            .map(|f| (CorePane(f.pane.0), f.clone()))
                            .collect(),
                        daemon_now_ms: 0,
                        received: Instant::now(),
                    })));
                }
                Err(e) => u.push(notice(&format!("tmux's layout cannot be shown: {e}"))),
            },
            Event::PaneAdded {
                pane, cols, rows, ..
            } => {
                let mut cfg = self.config.clone();
                cfg.role = EngineRole::Mirror;
                cfg.size = Size::new(cols.max(1), rows.max(1));
                let source = Arc::new(TmuxPaneSource {
                    pane,
                    tx: Mutex::new(self.tx.clone()),
                    read_only: self.read_only,
                });
                let (p, input) =
                    Pane::from_source(Terminal::new(cfg), source, Arc::clone(&self.shared.waker));
                let term = Arc::clone(p.terminal());
                self.panes.insert(pane.0, (input, term));
                u.push(SessionUpdate::PaneAdded {
                    pane: CorePane(pane.0),
                    handle: Box::new(p),
                });
            }
            Event::PaneResized { pane, cols, rows } => {
                if let Some((input, term)) = self.panes.get_mut(&pane.0) {
                    lock(term).resize(Size::new(cols.max(1), rows.max(1)));
                    input.engine_changed();
                }
            }
            Event::PaneGone { pane } => {
                if let Some((mut input, _)) = self.panes.remove(&pane.0) {
                    input.end_of_output();
                }
                u.push(SessionUpdate::PaneGone {
                    pane: CorePane(pane.0),
                    reason: GoneReason::Closed,
                });
            }
            Event::Seed { pane, bytes }
            | Event::Gap { pane, bytes }
            | Event::Output { pane, bytes } => {
                if let Some((input, _)) = self.panes.get_mut(&pane.0) {
                    input.feed(&bytes);
                }
            }
            Event::PaneMode { pane, active } => u.push(SessionUpdate::Meta {
                pane: CorePane(pane.0),
                meta: PaneMetaDoc {
                    hold_text: active.then(|| MODE_TEXT.to_owned()),
                    jobs: Vec::new(),
                },
            }),
            Event::IntentDone { id, outcome } => u.push(SessionUpdate::IntentResult {
                id: IntentId(id),
                outcome,
            }),
            Event::Notice(t) => u.push(notice(&t)),
            Event::Ended { reason } => {
                let why = match reason {
                    Some(r) => format!("tmux exited ({r})"),
                    None => "tmux exited".into(),
                };
                self.flush_closed(why, Some(None), u);
                return true;
            }
            Event::Failed(why) => {
                self.flush_closed(why, None, u);
                return true;
            }
        }
        false
    }

    fn flush_closed(
        &mut self,
        why: String,
        ended: Option<Option<i32>>,
        u: &mut Vec<SessionUpdate>,
    ) {
        for (_, (mut input, _)) in std::mem::take(&mut self.panes) {
            input.end_of_output();
        }
        self.set_state(ConnectionState::Closed(why), u);
        if let Some(code) = ended {
            u.push(SessionUpdate::Ended { code });
        }
    }
}

fn notice(text: &str) -> SessionUpdate {
    SessionUpdate::Notify(Notification {
        event_id: String::new(),
        title: "tmux".into(),
        body: hermitty_session_proto::text::sanitize(text, 1024),
        urgency: 0,
        session: None,
        pane: None,
        plugin: None,
    })
}

#[cfg(test)]
mod tests {
    //! The link against the scripted fake tmux over an in-process
    //! transport (no ssh, no real tmux: none is installed here).

    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    use hermitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
    use hermitty_session_proto::ids::PaneId;
    use hermitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
    use hermitty_session_proto::msg::Role;
    use hermitty_session_transport::{
        PeerInfo, PeerKind, ShutdownHandle, SshOptions, SshTarget, Transport,
    };

    use super::engine::Target;
    use super::fake::{FakeConn, FakeReader, FakeTmux};
    use super::{TmuxLink, TmuxLinkOptions, remote_words};

    struct FakeTransport {
        r: FakeReader,
        conn: FakeConn,
        peer: PeerInfo,
    }

    impl Read for FakeTransport {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.r.read(b)
        }
    }

    impl Write for FakeTransport {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.conn.ends().1.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Transport for FakeTransport {
        fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
            Ok(Box::new(self.conn.ends().1))
        }
        fn shutdown(&self) {
            self.conn.close();
        }
        fn shutdown_handle(&self) -> ShutdownHandle {
            let c = self.conn.clone();
            ShutdownHandle::new(move || c.close())
        }
        fn peer(&self) -> &PeerInfo {
            &self.peer
        }
    }

    fn fake() -> FakeTmux {
        let mut t = FakeTmux::new();
        let (s, _, p) = t.add_session("main", 80, 24);
        t.attached = Some(s);
        t.input(format!("split-window -t '%{p}' -h\n").as_bytes());
        t.input(format!("new-window -t '${s}'\n").as_bytes());
        let _ = t.take_out();
        t.received.clear();
        t.attached = None;
        for pane in t.panes.values_mut() {
            pane.lines = vec!["seeded screen".into()];
        }
        t
    }

    fn link(t: FakeTmux, target: Target, role: Role) -> (FakeConn, TmuxLink) {
        let conn = FakeConn::new(t);
        let (r, _) = conn.ends();
        let tr = FakeTransport {
            r,
            conn: conn.clone(),
            peer: PeerInfo {
                kind: PeerKind::Ssh,
                admin: true,
                pid: None,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadWrite,
            },
        };
        let l = TmuxLink::over(
            Box::new(tr),
            target,
            Some("box".into()),
            TmuxLinkOptions {
                role,
                ..TmuxLinkOptions::default()
            },
        )
        .unwrap();
        (conn, l)
    }

    fn wait(l: &TmuxLink, seen: &mut Vec<SessionUpdate>, f: impl Fn(&[SessionUpdate]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            seen.extend(l.take_updates());
            if f(seen) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out: {seen:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn connected(s: &[SessionUpdate]) -> bool {
        s.iter().any(|u| {
            matches!(
                u,
                SessionUpdate::Connection(ConnectionState::Connected { .. })
            )
        })
    }

    fn attached(role: Role) -> (FakeConn, TmuxLink, Vec<SessionUpdate>) {
        let (conn, l) = link(fake(), Target::Attached, role);
        conn.with(|t| t.attach(Some("main")));
        let mut seen = Vec::new();
        wait(&l, &mut seen, connected);
        (conn, l, seen)
    }

    fn panes(seen: &[SessionUpdate]) -> Vec<&hermitty_core::Pane> {
        seen.iter()
            .filter_map(|u| match u {
                SessionUpdate::PaneAdded { handle, .. } => Some(&**handle),
                _ => None,
            })
            .collect()
    }

    fn screen(p: &hermitty_core::Pane) -> String {
        let t = p.lock();
        String::from_utf8_lossy(&hermitty_core::restore::styled_rows(&t, 100)).into_owned()
    }

    fn wait_any_screen(ps: &[&hermitty_core::Pane], needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ps.iter().any(|p| screen(p).contains(needle)) {
            assert!(Instant::now() < deadline, "no pane shows {needle:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn remote_words_put_only_safe_names_on_the_ssh_line() {
        let (w, t) = remote_words(None);
        assert_eq!(w, ["tmux", "-C", "attach"]);
        assert_eq!(t, Target::Attached);
        let (w, t) = remote_words(Some("work-1.a_b"));
        assert_eq!(w, ["tmux", "-C", "attach", "-t", "work-1.a_b"]);
        assert_eq!(t, Target::Attached);
        let long = "x".repeat(65);
        for unsafe_name in ["my work", "-t", "a;b", "$(x)", "é", long.as_str(), "a:b"] {
            let (w, t) = remote_words(Some(unsafe_name));
            assert_eq!(w, ["tmux", "-C", "attach"], "{unsafe_name:?}");
            assert_eq!(t, Target::Switch(unsafe_name.to_owned()));
        }
        // The words pass the transport's own check and follow `--` and
        // the alias on ssh's command line (spec 7.2).
        let (w, _) = remote_words(Some("work"));
        let target = SshTarget {
            alias: "box".into(),
            remote_command: None,
            askpass: None,
            tool: "/bin/true".into(),
            extra: w,
        };
        assert_eq!(
            hermitty_session_transport::remote_words(&target).unwrap(),
            ["tmux", "-C", "attach", "-t", "work"]
        );
        let args =
            hermitty_session_transport::ssh_args(&target, &SshOptions::default(), false).unwrap();
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let dd = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            &args[dd + 1..],
            ["box", "tmux", "-C", "attach", "-t", "work"]
        );
    }

    #[test]
    fn a_tmux_session_shows_as_a_session_window() {
        let (conn, l, seen) = attached(Role::ReadWrite);
        let info = l.info();
        assert!(info.tmux);
        assert_eq!(info.name, "tmux:main");
        assert_eq!(info.alias.as_deref(), Some("box"));
        let layout = seen
            .iter()
            .rev()
            .find_map(|u| match u {
                SessionUpdate::Layout(v) => Some(v),
                _ => None,
            })
            .expect("a layout");
        assert_eq!(layout.layout.tabs().len(), 2);
        assert_eq!(layout.facts.len(), 3);
        let ps = panes(&seen);
        assert_eq!(ps.len(), 3);
        assert!(!ps[0].owns_geometry());
        wait_any_screen(&ps, "seeded screen");
        let p = conn.with(|t| *t.panes.keys().next().unwrap());
        conn.with(|t| t.print(p, b"\r\nlive line"));
        wait_any_screen(&ps, "live line");
    }

    #[test]
    fn typing_reaches_tmux_and_queries_never_do() {
        let (conn, _l, seen) = attached(Role::ReadWrite);
        let ps = panes(&seen);
        ps[0].write(b"echo hi\r".to_vec());
        assert!(conn.wait_for(Duration::from_secs(10), |t| {
            t.keys.iter().any(|k| k.1 == b"echo hi\r")
        }));
        let first = conn.with(|t| *t.panes.keys().next().unwrap());
        conn.with(|t| {
            t.keys.clear();
            t.print(first, b"\x1b[c\x1b[6n\x1b]10;?\x07\x1b[14tdone");
        });
        wait_any_screen(&ps, "done");
        std::thread::sleep(Duration::from_millis(50));
        assert!(conn.with(|t| t.keys.is_empty()));
    }

    #[test]
    fn intents_and_their_results() {
        let (conn, l, mut seen) = attached(Role::ReadWrite);
        let pane = seen
            .iter()
            .find_map(|u| match u {
                SessionUpdate::PaneAdded { pane, .. } => Some(PaneId(pane.0)),
                _ => None,
            })
            .unwrap();
        let id = l.send_intent(Intent::Split {
            pane,
            axis: Axis::Vertical,
            launch: Launch::default(),
        });
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| {
                matches!(u, SessionUpdate::IntentResult { id: i, outcome: IntentOutcome::Applied { .. } } if *i == id)
            }) && s
                .iter()
                .filter(|u| matches!(u, SessionUpdate::PaneAdded { .. }))
                .count()
                == 4
        });
        assert!(conn.with(|t| {
            t.received
                .iter()
                .any(|x| x.starts_with("split-window") && x.ends_with(" -v"))
        }));
        let id = l.send_intent(Intent::ToggleTraySeen);
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| {
                matches!(u, SessionUpdate::IntentResult { id: i, outcome: IntentOutcome::Failed(r) } if *i == id && r.contains("tray"))
            })
        });
        assert!(l.open_channel("p", "c").is_err());
        l.report_area(100, 40, (8, 16));
        assert!(conn.wait_for(Duration::from_secs(10), |t| {
            t.client_sizes.contains(&"100x40".to_owned())
        }));
    }

    #[test]
    fn read_only_links_neither_type_nor_act() {
        let (conn, l, mut seen) = attached(Role::ReadOnly);
        let ps = panes(&seen);
        ps[0].write(b"rm -rf ~\r".to_vec());
        let id = l.send_intent(Intent::NewTab(Launch::default()));
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| {
                matches!(u, SessionUpdate::IntentResult { id: i, outcome: IntentOutcome::Forbidden } if *i == id)
            })
        });
        l.report_area(10, 10, (0, 0));
        std::thread::sleep(Duration::from_millis(50));
        conn.with(|t| {
            assert!(t.keys.is_empty());
            assert!(
                !t.received
                    .iter()
                    .any(|x| x.starts_with("new-window") || x.starts_with("send-keys"))
            );
            assert!(t.client_sizes.is_empty());
        });
    }

    #[test]
    fn the_end_of_tmux_closes_the_window_with_a_reason() {
        let (conn, l, mut seen) = attached(Role::ReadWrite);
        conn.with(|t| t.exit(Some("server exited")));
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| matches!(u, SessionUpdate::Ended { .. }))
                && s.iter().any(|u| {
                    matches!(u, SessionUpdate::Connection(ConnectionState::Closed(m)) if m.contains("server exited"))
                })
        });
        assert!(matches!(l.info().state, ConnectionState::Closed(_)));
    }

    #[test]
    fn a_hostile_server_closes_the_link() {
        let (conn, l, mut seen) = attached(Role::ReadWrite);
        conn.with(|t| t.inject(b"%begin 1 1 1\n%end 1 1 1\n"));
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| {
                matches!(u, SessionUpdate::Connection(ConnectionState::Closed(m)) if m.contains("no command"))
            })
        });
    }

    #[test]
    fn names_from_tmux_reach_the_window_clean() {
        let (conn, l, mut seen) = attached(Role::ReadWrite);
        let w = conn.with(|t| *t.windows.keys().next().unwrap());
        conn.with(|t| {
            t.inject(format!("%window-renamed @{w} \x1b]2;x\x07\x1b[31mred\n").as_bytes())
        });
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| match u {
                SessionUpdate::Layout(v) => v
                    .layout
                    .tabs()
                    .iter()
                    .any(|t| t.name().is_some_and(|n| n.contains("red"))),
                _ => false,
            })
        });
        for u in &seen {
            if let SessionUpdate::Layout(v) = u {
                for t in v.layout.tabs() {
                    if let Some(n) = t.name() {
                        assert!(!n.chars().any(char::is_control), "{n:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn unsafe_names_are_switched_to_by_id() {
        let mut t = fake();
        let (s2, ..) = t.add_session("odd name", 80, 24);
        let (conn, l) = link(t, Target::Switch("odd name".into()), Role::ReadWrite);
        conn.with(|t| t.attach(None));
        let mut seen = Vec::new();
        wait(&l, &mut seen, connected);
        assert_eq!(l.info().name, "tmux:odd_name");
        assert!(conn.with(|t| t.received.contains(&format!("switch-client -t '${s2}'"))));
    }

    // ------------------------------------------------------------ live

    /// A local `tmux -C` child as the link's transport (what `ssh` gives
    /// in production, without the network).
    struct ChildTransport {
        out: std::process::ChildStdout,
        stdin: std::sync::Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>,
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
        peer: PeerInfo,
    }

    struct ChildWriter(std::sync::Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>);

    impl Write for ChildWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            match self.0.lock().unwrap().as_mut() {
                Some(w) => w.write(b),
                None => Err(std::io::ErrorKind::BrokenPipe.into()),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            match self.0.lock().unwrap().as_mut() {
                Some(w) => w.flush(),
                None => Ok(()),
            }
        }
    }

    impl Read for ChildTransport {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.out.read(b)
        }
    }

    impl Write for ChildTransport {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            ChildWriter(self.stdin.clone()).write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Transport for ChildTransport {
        fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
            Ok(Box::new(ChildWriter(self.stdin.clone())))
        }
        fn shutdown(&self) {
            self.shutdown_handle().shutdown();
        }
        fn shutdown_handle(&self) -> ShutdownHandle {
            let (i, c) = (self.stdin.clone(), self.child.clone());
            ShutdownHandle::new(move || {
                i.lock().unwrap().take();
                let mut c = c.lock().unwrap();
                let _ = c.kill();
                let _ = c.wait();
            })
        }
        fn peer(&self) -> &PeerInfo {
            &self.peer
        }
    }

    /// Runs only with tmux 3.2 or later on `PATH` (none on the development
    /// machine or the CI host today: it has never run). A private server
    /// on a socket in a temporary directory, no configuration file.
    #[test]
    fn live_link_against_a_real_tmux() {
        use std::process::{Command, Stdio};
        let ok = Command::new("tmux")
            .arg("-V")
            .output()
            .ok()
            .and_then(|o| {
                let v = String::from_utf8_lossy(&o.stdout).into_owned();
                super::cc::TmuxVersion::parse(v.trim().strip_prefix("tmux ")?)
            })
            .is_some_and(super::cc::TmuxVersion::supported);
        if !ok {
            eprintln!("skipping: no tmux 3.2 or later on PATH (live tmux link test)");
            return;
        }
        let dir = std::env::temp_dir().join(format!("tmux-link-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sock");
        let tmux = |args: &[&str]| {
            Command::new("tmux")
                .arg("-S")
                .arg(&sock)
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        };
        tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "live",
            "-x",
            "80",
            "-y",
            "24",
        ]);
        tmux(&["split-window", "-h", "-t", "live"]);
        let (words, target) = remote_words(Some("live"));
        let mut child = Command::new(&words[0])
            .arg("-S")
            .arg(&sock)
            .args(&words[1..])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let stdin = child.stdin.take();
        let tr = ChildTransport {
            out,
            stdin: std::sync::Arc::new(std::sync::Mutex::new(stdin)),
            child: std::sync::Arc::new(std::sync::Mutex::new(child)),
            peer: PeerInfo {
                kind: PeerKind::Ssh,
                admin: true,
                pid: None,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadWrite,
            },
        };
        let l = TmuxLink::over(Box::new(tr), target, None, TmuxLinkOptions::default()).unwrap();
        let mut seen = Vec::new();
        wait(&l, &mut seen, connected);
        assert_eq!(l.info().name, "tmux:live");
        let ps = panes(&seen);
        assert_eq!(ps.len(), 2);
        ps[0].write(b"echo live-$((40+2))\r".to_vec());
        wait_any_screen(&ps, "live-42");
        l.detach();
        wait(&l, &mut seen, |s| {
            s.iter().any(|u| matches!(u, SessionUpdate::Ended { .. }))
        });
        tmux(&["kill-server"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
