//! The daemon adopts tmux sessions on its own host (spec 11.1 placement 2):
//! it runs `tmux -C attach` locally, shows the tmux session as a daemon
//! session named `tmux:<name>` and its panes as daemon panes, whose engines
//! are fed from `%output` (ADR 0107 amended: scrollback owned from the
//! capture on).
//!
//! An [`Adoption`] owns one `tmux -C` process (or any [`TmuxIo`]), a reader
//! thread and a worker thread running the shared [`Engine`]. The worker
//! builds the panes (`Pane::from_source_streamed` over a [`TmuxSource`],
//! engine role `Mirror`: tmux answers its programs' queries, so our engine
//! never writes replies back, threat model checklist 21) and hands the
//! actor [`AdoptEvent`]s through a sink. Client input reaches tmux as
//! `send-keys -H` only (fact 10), never as text in a command.
//!
//! In the actor (`actor.rs`, `ActorMsg::Tmux`): it answers `TmuxAdopt`
//! (and `[tmux] adopt` at start) with [`Adoption::start`], keeps the
//! adoption with the session, routes the session's intents to
//! [`Adoption::intent`] instead of `SessionLayout::apply`, sends its size
//! with [`Adoption::resize`], and applies the events (insert pane handles,
//! replace the layout from the document with `IdentityIds`, publish, end
//! the session on [`AdoptEvent::Ended`]), and answers `TmuxPane`
//! (`hook-env`) with [`Adoption::pane_of_tmux`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hermitty_core::env::SessionEnv;
use hermitty_core::stream::RingConfig;
use hermitty_core::{Pane, PaneInput, PaneSource, Waker};
use hermitty_pty::WinSize;
use hermitty_session_proto::ids::{PaneId, SessionId};
use hermitty_session_proto::intent::{Intent, IntentOutcome};
use hermitty_session_proto::layout::LayoutDoc;
use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::{Config, Size, Terminal};

use super::engine::{Engine, Event, MODE_TEXT, Options, Target};
use crate::panes::PaneHandle;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How long the attach may take before the adoption gives up (fact 1: a
/// tmux that never sends its startup block would otherwise hang it).
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// What the actor applies, in order.
pub enum AdoptEvent {
    /// A pane is ready: insert it into the pane table before the layout
    /// that places it.
    PaneAdded {
        /// Its id (a core id, as every daemon pane's).
        pane: PaneId,
        /// The started pane.
        handle: PaneHandle,
    },
    /// The session's new layout (validated; ids are core ids; read it
    /// with `SessionLayout::from_doc(&doc, &mut IdentityIds)`).
    Layout(LayoutDoc),
    /// A pane left the session (after the layout without it).
    PaneGone {
        /// Its id.
        pane: PaneId,
    },
    /// A pane entered or left a tmux mode: `Some(text)` is the hold text to
    /// show (`PaneMeta.hold_text`), `None` clears it.
    Hold {
        /// The pane.
        pane: PaneId,
        /// The text.
        text: Option<String>,
    },
    /// The answer to [`Adoption::intent`].
    IntentDone {
        /// The actor's id.
        id: u64,
        /// Outcome.
        outcome: IntentOutcome,
    },
    /// Text for the session's clients (cleaned, clipped).
    Notice(String),
    /// The session is attached and listed.
    Ready,
    /// The tmux session ended, tmux exited, or the control stream broke:
    /// the daemon session ends.
    Ended {
        /// Why (cleaned).
        reason: String,
    },
}

impl std::fmt::Debug for AdoptEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PaneAdded { pane, .. } => write!(f, "PaneAdded({})", pane.0),
            Self::Layout(d) => write!(f, "Layout(rev {})", d.rev),
            Self::PaneGone { pane } => write!(f, "PaneGone({})", pane.0),
            Self::Hold { pane, text } => write!(f, "Hold({}, {text:?})", pane.0),
            Self::IntentDone { id, outcome } => write!(f, "IntentDone({id}, {outcome:?})"),
            Self::Notice(t) => write!(f, "Notice({t:?})"),
            Self::Ready => f.write_str("Ready"),
            Self::Ended { reason } => write!(f, "Ended({reason:?})"),
        }
    }
}

/// The actor's side: where events go and how panes wake the daemon's pump.
pub trait AdoptSink: Send + Sync {
    /// One event (called on the adoption's worker thread; must not block
    /// for long: the actor posts it to its queue).
    fn event(&self, session: SessionId, e: AdoptEvent);
    /// The waker for a new pane (the daemon's `WakeQueue::waker`).
    fn waker(&self, pane: PaneId) -> Arc<dyn Waker>;
}

/// The two pipes of a `tmux -C` client and how to stop it.
pub struct TmuxIo {
    /// tmux's standard output.
    pub reader: Box<dyn Read + Send>,
    /// tmux's standard input.
    pub writer: Box<dyn Write + Send>,
    /// Ends the process (or the fake); idempotent.
    pub stop: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for TmuxIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TmuxIo")
    }
}

/// The argv after the tmux program for adopting: `[-S SOCKET] -C attach`.
/// No session name is ever put on the command line: the engine finds the
/// session with `list-sessions` and switches to it by id (spec 11.1), so
/// a name tmux would parse as a target (`:`, `.`, a prefix of another
/// name) cannot pick the wrong session.
#[must_use]
pub fn tmux_args(socket: Option<&Path>) -> Vec<OsString> {
    let mut v: Vec<OsString> = Vec::new();
    if let Some(s) = socket {
        v.push("-S".into());
        v.push(s.as_os_str().to_owned());
    }
    v.push("-C".into());
    v.push("attach".into());
    v
}

/// Resolves `[tmux] path` (spec 21: an absolute path, or a bare name looked
/// up on `PATH` at daemon start).
#[must_use]
pub fn resolve_tmux(path: &str, search: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    if path.contains('/') || path.is_empty() {
        return None;
    }
    std::env::split_paths(search?)
        .map(|d| d.join(path))
        .find(|c| c.is_absolute() && c.is_file())
}

struct ChildStop(Mutex<Option<Child>>);

impl ChildStop {
    fn stop(&self) {
        if let Some(mut c) = lock(&self.0).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Starts `tmux [-S socket] -C attach` with pipes (the user's tmux server;
/// `TMUX` removed so tmux does not see a nested client).
pub fn spawn_tmux(tmux: &Path, socket: Option<&Path>) -> Result<TmuxIo, String> {
    let mut child = Command::new(tmux)
        .args(tmux_args(socket))
        .env_remove("TMUX")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start tmux: {e}"))?;
    let reader = child.stdout.take().ok_or("tmux has no output pipe")?;
    let writer = child.stdin.take().ok_or("tmux has no input pipe")?;
    let stop = Arc::new(ChildStop(Mutex::new(Some(child))));
    Ok(TmuxIo {
        reader: Box::new(reader),
        writer: Box::new(writer),
        stop: Box::new(move || stop.stop()),
    })
}

/// Starts a `tmux -C` client for an adoption (tests hand in the fake).
pub type Spawner = Arc<dyn Fn() -> Result<TmuxIo, String> + Send + Sync>;

/// Lists the tmux server's session names for `[tmux] adopt` at start
/// (tests hand in the fake's names).
pub type Lister = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;

/// How long `list-sessions` may take at daemon start before it is killed
/// (a wedged tmux server must not hold the daemon's start).
pub const LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// Output read from `list-sessions` at most (4096 names of 64 bytes and
/// their newlines; the rest is ignored).
const LIST_MAX_BYTES: u64 = 4096 * 65;

/// The daemon's `[tmux]` settings as the actor uses them (spec 21).
#[derive(Clone, Default)]
pub struct TmuxSettings {
    /// `tmux.path` resolved at daemon start (`None`: no tmux found;
    /// adoption is then refused with a message).
    pub path: Option<PathBuf>,
    /// A private server socket (`-S`; tests), else the user's default
    /// server.
    pub socket: Option<PathBuf>,
    /// `tmux.pause_after` in whole seconds (1 to 3600).
    pub pause_after_s: u32,
    /// `tmux.adopt`: names, or `["*"]`.
    pub adopt: Vec<String>,
    /// Replaces [`spawn_tmux`] (tests).
    pub spawn: Option<Spawner>,
    /// Replaces running `tmux list-sessions` (tests).
    pub list: Option<Lister>,
}

impl std::fmt::Debug for TmuxSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxSettings")
            .field("path", &self.path)
            .field("socket", &self.socket)
            .field("pause_after_s", &self.pause_after_s)
            .field("adopt", &self.adopt)
            .finish_non_exhaustive()
    }
}

impl TmuxSettings {
    /// From `[tmux]`, resolving `path` against `search` (the daemon's
    /// `PATH`).
    #[must_use]
    pub fn from_config(
        t: &hermitty_config::remote::Tmux,
        search: Option<&std::ffi::OsStr>,
    ) -> Self {
        Self {
            path: resolve_tmux(&t.path, search),
            socket: None,
            pause_after_s: u32::try_from(t.pause_after.as_secs())
                .unwrap_or(3600)
                .clamp(1, 3600),
            adopt: t.adopt.clone(),
            spawn: None,
            list: None,
        }
    }

    /// A new `tmux -C attach` client.
    pub fn open(&self) -> Result<TmuxIo, String> {
        if let Some(s) = &self.spawn {
            return s();
        }
        let path = self
            .path
            .as_deref()
            .ok_or("tmux was not found (tmux.path; spec 21)")?;
        spawn_tmux(path, self.socket.as_deref())
    }

    /// The tmux server's session names (`tmux list-sessions -F
    /// '#{session_name}'` as a separate process with a fixed argv, no
    /// shell), for `[tmux] adopt` at start. An absent server is no
    /// sessions.
    pub fn list_sessions(&self) -> Result<Vec<String>, String> {
        if let Some(l) = &self.list {
            return l();
        }
        let path = self.path.as_deref().ok_or("tmux was not found")?;
        let mut c = Command::new(path);
        if let Some(s) = &self.socket {
            c.arg("-S").arg(s);
        }
        let mut child = c
            .args(["list-sessions", "-F", "#{session_name}"])
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run tmux: {e}"))?;
        let stdout = child.stdout.take().ok_or("tmux has no output pipe")?;
        // Read on a thread, bounded in bytes and time: a tmux that does
        // not answer in `LIST_TIMEOUT` is killed (its pipe then closes and
        // the reader ends).
        let deadline = std::time::Instant::now() + LIST_TIMEOUT;
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("sessiond-tmux-list".into())
            .spawn(move || {
                let mut out = Vec::new();
                let _ = stdout.take(LIST_MAX_BYTES).read_to_end(&mut out);
                let _ = tx.send(out);
            })
            .map_err(|e| format!("cannot start the tmux listing: {e}"))?;
        let out = rx.recv_timeout(LIST_TIMEOUT).ok();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) if out.is_some() => break Some(st),
                Ok(None) if out.is_some() && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let Some(out) = out else {
            return Err("tmux did not list its sessions in time".into());
        };
        if !status.is_some_and(|s| s.success()) {
            return Ok(Vec::new());
        }
        Ok(parse_session_names(&out))
    }
}

/// Session names from `list-sessions -F '#{session_name}'`: one per line,
/// at most 4096, each at most 64 bytes and free of control characters
/// (others are skipped: they could not have been configured, spec 21).
#[must_use]
pub fn parse_session_names(out: &[u8]) -> Vec<String> {
    out.split(|&b| b == b'\n')
        .take(4096)
        .filter_map(|l| std::str::from_utf8(l.strip_suffix(b"\r").unwrap_or(l)).ok())
        .filter(|l| !l.is_empty() && l.len() <= 64 && !l.chars().any(char::is_control))
        .map(str::to_owned)
        .collect()
}

/// Which tmux sessions `[tmux] adopt` names among those that exist:
/// `["*"]` is every one, otherwise the listed names that exist, in the
/// configuration's order, each once.
#[must_use]
pub fn adopt_targets(adopt: &[String], existing: &[String]) -> Vec<String> {
    if adopt.iter().any(|a| a == "*") {
        return existing.to_vec();
    }
    let mut out: Vec<String> = Vec::new();
    for a in adopt {
        if existing.contains(a) && !out.contains(a) {
            out.push(a.clone());
        }
    }
    out
}

/// A daemon session name for an adopted tmux session that is not already
/// taken: [`super::engine::session_name`], then `-2`, `-3`, … appended
/// (within the 64-character cap) while `used` says the name exists.
#[must_use]
pub fn unique_session_name(tmux_name: &str, used: &dyn Fn(&str) -> bool) -> String {
    let base = super::engine::session_name(tmux_name);
    if !used(&base) {
        return base;
    }
    let plain = &base["tmux:".len()..];
    for n in 2u32.. {
        let suffix = format!("-{n}");
        let keep = hermitty_session_proto::text::NAME_MAX.saturating_sub(suffix.len());
        let cut: String = plain.chars().take(keep).collect();
        let name = format!("tmux:{cut}{suffix}");
        if !used(&name) {
            return name;
        }
    }
    base
}

/// The lines `hook-env` prints inside a tmux pane (spec 17.6): POSIX shell
/// assignments of `<P>_SESSION` and `<P>_PANE` for the daemon pane that
/// shows the tmux pane, so hook commands name it. Values are single-quoted
/// (a quote inside is written `'\''`), so a socket path cannot inject
/// shell syntax.
#[must_use]
pub fn hook_env_lines(session: &SessionEnv, pane: PaneId) -> String {
    fn quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
    let value = session.value().to_string_lossy().into_owned();
    let s = hermitty_core::env::session_variable();
    let p = hermitty_core::env::pane_variable();
    format!(
        "{s}={}; export {s}\n{p}={}; export {p}\n",
        quote(&value),
        quote(&pane.0.to_string())
    )
}

/// tmux's pane id from the `TMUX_PANE` variable tmux sets in its panes
/// (`%N`; tmux manual, ENVIRONMENT; unverified like the facts of
/// `facts.rs`).
#[must_use]
pub fn tmux_pane_from_env(v: &str) -> Option<u32> {
    let d = v.strip_prefix('%')?;
    if d.is_empty() || d.len() > 10 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    d.parse().ok()
}

/// How an adoption starts.
#[derive(Clone, Debug)]
pub struct AdoptOptions {
    /// The tmux session's name (found by `list-sessions`; never on a
    /// command line).
    pub tmux_session: String,
    /// The daemon session id the documents carry.
    pub session: SessionId,
    /// `[tmux] pause_after` in seconds.
    pub pause_after_s: u32,
    /// The panes' engine configuration (its role is forced to `Mirror`).
    pub engine: Config,
    /// The panes' output rings.
    pub ring: RingConfig,
    /// The session size to ask tmux for, if known.
    pub size: Option<(u16, u16)>,
}

enum Msg {
    Bytes(Vec<u8>),
    Eof,
    Intent(u64, Intent),
    Input(PaneId, Vec<u8>),
    Resize(u16, u16),
    Detach,
    Timeout,
}

/// A daemon pane's source: input goes to tmux as `send-keys -H` through
/// the adoption's worker; tmux decides sizes; closing is an intent. Its
/// process id is tmux's `pane_pid` (the tmux server runs on this host), so
/// hooks from the pane can be verified (spec 16.3, 17.6).
pub struct TmuxSource {
    pane: PaneId,
    tx: Mutex<SyncSender<Msg>>,
    /// `pane_pid` from the last listing; 0 while unknown.
    pid: Arc<AtomicU32>,
}

impl std::fmt::Debug for TmuxSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxSource")
            .field("pane", &self.pane)
            .finish()
    }
}

impl PaneSource for TmuxSource {
    fn write(&self, bytes: Vec<u8>) {
        // Never blocks the caller: input past a full queue is dropped (a
        // tmux that stopped reading cannot hold the daemon's memory).
        if !bytes.is_empty()
            && let Err(TrySendError::Full(_)) =
                lock(&self.tx).try_send(Msg::Input(self.pane, bytes))
        {
            log_full("input");
        }
    }

    fn resize(&self, _: WinSize) {}

    fn terminate(&self) {}

    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }

    fn owns_geometry(&self) -> bool {
        false
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::Acquire)).filter(|&p| p > 1)
    }
}

#[derive(Default)]
struct Shared {
    panes: BTreeMap<u32, PaneId>,
    name: Option<String>,
}

/// One adopted tmux session.
pub struct Adoption {
    session: SessionId,
    tx: SyncSender<Msg>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for Adoption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adoption")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Drop for Adoption {
    fn drop(&mut self) {
        // A full queue: end the tmux client instead (the worker then ends
        // on the reader's end of file).
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Msg::Detach) {
            (self.stop)();
        }
    }
}

/// Messages queued for an adoption's worker: tmux's output (the reader
/// waits when it is full, so tmux is read no faster than it is handled)
/// and the daemon's requests (refused or dropped when it is full, never
/// waited for).
pub const QUEUE: usize = 1024;

/// Logs the first drop of a daemon's life (a flood would repeat it).
fn log_full(what: &str) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "{}: tmux: the adoption's queue is full; {what} dropped",
        hermitty_brand::SESSION_BINARY_NAME
    );
}

impl Adoption {
    /// Starts adopting over `io` (a `tmux -C attach` from [`spawn_tmux`],
    /// or the fake in tests). Events go to `sink` from the worker thread.
    pub fn start(o: AdoptOptions, io: TmuxIo, sink: Arc<dyn AdoptSink>) -> Result<Self, String> {
        let (tx, rx) = sync_channel::<Msg>(QUEUE);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let TmuxIo {
            mut reader,
            writer,
            stop,
        } = io;
        let stop: Arc<dyn Fn() + Send + Sync> = Arc::from(stop);
        {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("sessiond-tmux-read".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 64 << 10];
                    loop {
                        match reader.read(&mut buf) {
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
                .name("sessiond-tmux-timer".into())
                .spawn(move || {
                    std::thread::sleep(ATTACH_TIMEOUT);
                    let _ = tx.send(Msg::Timeout);
                })
                .map_err(|e| format!("cannot start the tmux timer: {e}"))?;
        }
        let worker = Worker {
            session: o.session,
            engine: Engine::new(Options {
                pause_after_s: o.pause_after_s,
                ..Options::new(Target::Switch(o.tmux_session.clone()), o.session)
            }),
            writer,
            panes: BTreeMap::new(),
            sink,
            tx: tx.clone(),
            config: o.engine,
            ring: o.ring,
            shared: Arc::clone(&shared),
            stop: Arc::clone(&stop),
            ready: false,
        };
        let mut worker = worker;
        if let Some((c, r)) = o.size {
            worker.engine.resize(c, r);
        }
        std::thread::Builder::new()
            .name("sessiond-tmux".into())
            .spawn(move || worker.run(&rx))
            .map_err(|e| format!("cannot start the tmux worker: {e}"))?;
        Ok(Self {
            session: o.session,
            tx,
            shared,
            stop,
        })
    }

    /// The daemon session this adoption shows.
    #[must_use]
    pub fn session(&self) -> SessionId {
        self.session
    }

    /// Maps an intent of the session to tmux commands; the outcome comes
    /// back as [`AdoptEvent::IntentDone`] with `id`.
    /// `false` when the queue is full (the intent was not taken).
    #[must_use]
    pub fn intent(&self, id: u64, i: Intent) -> bool {
        !matches!(
            self.tx.try_send(Msg::Intent(id, i)),
            Err(TrySendError::Full(_))
        )
    }

    /// The session's size (the size policy's result): `refresh-client -C`.
    pub fn resize(&self, cols: u16, rows: u16) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Msg::Resize(cols, rows)) {
            log_full("a resize");
        }
    }

    /// Detaches from tmux (the tmux session goes on); the adoption then
    /// reports [`AdoptEvent::Ended`].
    pub fn detach(&self) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Msg::Detach) {
            (self.stop)();
        }
    }

    /// Ends the tmux client process at once.
    pub fn kill(&self) {
        (self.stop)();
    }

    /// The daemon pane that shows tmux pane `%tmux` (`hook-env`, 17.6).
    #[must_use]
    pub fn pane_of_tmux(&self, tmux: u32) -> Option<PaneId> {
        lock(&self.shared).panes.get(&tmux).copied()
    }

    /// The document name (`tmux:…`), once attached.
    #[must_use]
    pub fn name(&self) -> Option<String> {
        lock(&self.shared).name.clone()
    }
}

struct Worker {
    session: SessionId,
    engine: Engine,
    writer: Box<dyn Write + Send>,
    panes: BTreeMap<u64, (PaneHandle, PaneInput, Arc<AtomicU32>)>,
    sink: Arc<dyn AdoptSink>,
    tx: SyncSender<Msg>,
    config: Config,
    ring: RingConfig,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<dyn Fn() + Send + Sync>,
    ready: bool,
}

impl Worker {
    fn run(&mut self, rx: &Receiver<Msg>) {
        while let Ok(m) = rx.recv() {
            match m {
                Msg::Bytes(b) => self.engine.feed(&b),
                Msg::Eof => {
                    if !self.engine.is_over() {
                        self.finish("tmux closed the control connection".into());
                        return;
                    }
                }
                Msg::Intent(id, i) => self.engine.intent(id, &i),
                Msg::Input(p, b) => {
                    let _ = self.engine.input(p, &b);
                }
                Msg::Resize(c, r) => self.engine.resize(c, r),
                Msg::Detach => {
                    if self.engine.is_over() {
                        return;
                    }
                    self.engine.detach();
                }
                Msg::Timeout => {
                    if !self.ready && !self.engine.is_over() {
                        self.finish(super::facts::broken(
                            super::facts::STARTUP_BLOCK,
                            "the attach did not finish in time",
                        ));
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
                self.finish("cannot write to tmux".into());
                return;
            }
            for e in self.engine.take_events() {
                if self.event(e) {
                    return;
                }
            }
            self.update_pids();
        }
    }

    /// Each pane's process id from the engine's last pane listing.
    fn update_pids(&self) {
        for (id, (_, _, pid)) in &self.panes {
            let v = self.engine.process_id(PaneId(*id)).unwrap_or(0);
            pid.store(v, Ordering::Release);
        }
    }

    fn finish(&mut self, reason: String) {
        (self.stop)();
        for (_, (_, mut input, _)) in std::mem::take(&mut self.panes) {
            input.end_of_output();
        }
        self.sink.event(self.session, AdoptEvent::Ended { reason });
    }

    /// Applies one engine event; `true` when the adoption is over.
    fn event(&mut self, e: Event) -> bool {
        let s = self.session;
        match e {
            Event::Ready { .. } => {
                self.ready = true;
                lock(&self.shared).name = self.engine.session_name();
                self.sink.event(s, AdoptEvent::Ready);
            }
            Event::Layout(doc) => {
                lock(&self.shared).name = Some(doc.name.clone());
                self.sink.event(s, AdoptEvent::Layout(doc));
            }
            Event::PaneAdded {
                pane,
                tmux,
                cols,
                rows,
            } => {
                let mut cfg = self.config.clone();
                cfg.role = EngineRole::Mirror;
                cfg.size = Size::new(cols.max(1), rows.max(1));
                let pid = Arc::new(AtomicU32::new(self.engine.process_id(pane).unwrap_or(0)));
                let source = Arc::new(TmuxSource {
                    pane,
                    tx: Mutex::new(self.tx.clone()),
                    pid: Arc::clone(&pid),
                });
                let (p, input) = Pane::from_source_streamed(
                    Terminal::new(cfg),
                    source,
                    self.sink.waker(pane),
                    self.ring,
                );
                let size = WinSize {
                    cols: cols.max(1),
                    rows: rows.max(1),
                    pixel_width: 0,
                    pixel_height: 0,
                };
                let handle = PaneHandle::with_live_pid(pane, p, size, Arc::clone(&pid));
                self.panes.insert(pane.0, (handle.clone(), input, pid));
                lock(&self.shared).panes.insert(tmux, pane);
                self.sink.event(s, AdoptEvent::PaneAdded { pane, handle });
            }
            Event::PaneResized { pane, cols, rows } => {
                if let Some((h, input, _)) = self.panes.get_mut(&pane.0)
                    && h.resize(cols, rows, (0, 0))
                {
                    // The `Resized` records are in the ring: wake the pump
                    // (the connection schedulers do not poll rings).
                    input.engine_changed();
                }
            }
            Event::PaneGone { pane } => {
                if let Some((_, mut input, pid)) = self.panes.remove(&pane.0) {
                    input.end_of_output();
                    pid.store(0, Ordering::Release);
                }
                lock(&self.shared).panes.retain(|_, p| *p != pane);
                self.sink.event(s, AdoptEvent::PaneGone { pane });
            }
            Event::Seed { pane, bytes }
            | Event::Gap { pane, bytes }
            | Event::Output { pane, bytes } => {
                if let Some((_, input, _)) = self.panes.get_mut(&pane.0) {
                    input.feed(&bytes);
                }
            }
            Event::PaneMode { pane, active } => self.sink.event(
                s,
                AdoptEvent::Hold {
                    pane,
                    text: active.then(|| MODE_TEXT.to_owned()),
                },
            ),
            Event::IntentDone { id, outcome } => {
                self.sink.event(s, AdoptEvent::IntentDone { id, outcome });
            }
            Event::Notice(t) => self.sink.event(s, AdoptEvent::Notice(t)),
            Event::Ended { reason } => {
                self.finish(reason.unwrap_or_else(|| "tmux exited".into()));
                return true;
            }
            Event::Failed(why) => {
                self.finish(why);
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod queue_tests {
    //! Threat-model item 31: an adoption's queue is bounded and the daemon
    //! never waits on it. With a worker that takes nothing (a tmux that
    //! stopped reading), the actor's requests are refused or dropped once
    //! [`QUEUE`] wait, client input is dropped, and a detach ends the tmux
    //! client instead; none of them blocks.

    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_full_queue_never_blocks_the_daemon() {
        let (tx, rx) = sync_channel::<Msg>(QUEUE);
        let stops = Arc::new(AtomicUsize::new(0));
        let a = Adoption {
            session: SessionId(1),
            tx: tx.clone(),
            shared: Arc::new(Mutex::new(Shared::default())),
            stop: {
                let s = Arc::clone(&stops);
                Arc::new(move || {
                    s.fetch_add(1, Ordering::SeqCst);
                })
            },
        };
        let source = TmuxSource {
            pane: PaneId(1),
            tx: Mutex::new(tx),
            pid: Arc::new(AtomicU32::new(0)),
        };
        let start = std::time::Instant::now();
        let taken = (0..QUEUE as u64 + 10)
            .filter(|&id| a.intent(id, Intent::NewTab(Default::default())))
            .count();
        assert_eq!(taken, QUEUE, "the queue holds QUEUE requests, then refuses");
        // Input, resizes and a detach past the bound: dropped, not waited
        // for; the detach ends the tmux client.
        source.write(b"typed".to_vec());
        a.resize(100, 30);
        a.detach();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(stops.load(Ordering::SeqCst), 2, "dropping it ends it too");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "nothing waited"
        );
        assert_eq!(rx.try_iter().count(), QUEUE, "never more than the bound");
    }
}
