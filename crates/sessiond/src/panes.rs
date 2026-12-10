//! Daemon panes: streamed `core::Pane`s, pane events, failure isolation (spec 4.3), the pane environment (spec 5.11).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! - Every pane is a [`crabitty_core::Pane`] started through the core's
//!   streamed-pane API ([`crabitty_core::Pane::spawn_streamed`]), so every
//!   engine change is a record in its ring. Nothing here changes an engine
//!   except through the recorded methods (`resize_recorded`,
//!   `append_digest`); focus reports and clipboard answers only read the
//!   engine or produce reply bytes for the program.
//! - A [`PaneHandle`] is the shared handle the actor, the event pump and
//!   the connection threads (WP-STREAM: rings, snapshots, input) use. The
//!   [`PaneTable`] maps pane ids to handles; it is what input routing reads
//!   without asking the actor.
//! - The pump thread turns a pane's wake-ups into `ActorMsg::Pane` events
//!   (the core delivers events by polling `Pane::try_event` after a wake).
//! - Failure isolation (spec 4.3): the core's pane threads catch a panic
//!   in the engine and post `PaneEvent::Failed`; the actor then marks the
//!   pane failed, ends its process and keeps every other pane running.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};

use crabitty_core::env::SessionEnv;
use crabitty_core::stream::{RingConfig, StreamTap};
use crabitty_core::{
    LaunchOptions, Pane, PaneInputHandle, PaneLaunch, PaneOptions, Startup, Waker,
};
use crabitty_pty::WinSize;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_vt_core::EngineParams;
use crabitty_vt_core::snapshot::{SaveOptions, SavedState};

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::plugins::{OutputSink, RecordSink};

use crate::msg::ActorMsg;
use crate::stream::{CorePane, InputSink, StreamPane};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Instances never repeat within a daemon's life (a respawned pane gets a
/// new one, spec 6.4).
static NEXT_INSTANCE: AtomicU32 = AtomicU32::new(1);

/// A new pane instance.
#[must_use]
pub fn next_instance() -> Instance {
    Instance(NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed))
}

struct Cell {
    id: PaneId,
    instance: Instance,
    pane: Mutex<Pane>,
    stream: Option<Arc<StreamTap>>,
    source: Option<Arc<dyn StreamPane>>,
    input: Arc<dyn InputSink>,
    pid: Option<u32>,
    /// A process id learnt after the start (an adopted tmux pane's
    /// `pane_pid`); 0 while unknown.
    live_pid: Option<Arc<AtomicU32>>,
    size: Mutex<WinSize>,
    output: AtomicBool,
    preview: AtomicBool,
    /// Output since the last scrollback save (true for a new pane).
    unsaved: AtomicBool,
    on_output: OnceLock<Box<dyn Fn() + Send + Sync>>,
    taps: Mutex<Taps>,
    /// Counts the passes of the pump that found output (control calls
    /// that wait look again only when it moved).
    changes: AtomicU64,
    /// When output last arrived, in milliseconds of [`mono_ms`].
    last_output: AtomicU64,
    /// When input was last written, in milliseconds of [`mono_ms`]; 0
    /// never.
    last_input: Arc<AtomicU64>,
    /// The last changes of size and the last reset, for read cursors.
    reads: Mutex<crate::control::calls::Track>,
}

/// Milliseconds since the first call in this process, by a clock that does
/// not jump.
#[must_use]
pub fn mono_ms() -> u64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    let base = *BASE.get_or_init(std::time::Instant::now);
    u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Who subscribed a pane's completed lines: the event bus (triggers,
/// spec 13.3) and the plugin host (`output` events, spec 16.1) share the
/// core's one line tap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineTap {
    /// The bus's trigger engine (`Events::line_sink`).
    Events,
    /// The plugin host (`PaneAccess::subscribe_output`).
    Plugins,
}

/// The output taps a pane's subscribers asked for.
#[derive(Default)]
struct Taps {
    events: Option<Arc<dyn OutputSink>>,
    plugins: Option<Arc<dyn OutputSink>>,
    record: Option<Arc<dyn RecordSink>>,
}

/// Completed lines to every subscriber of a pane.
struct Fanout(Vec<Arc<dyn OutputSink>>);

impl OutputSink for Fanout {
    fn lines(&self, pane: CorePaneId, lines: &[String]) {
        for s in &self.0 {
            s.lines(pane, lines);
        }
    }
    fn lost(&self, pane: CorePaneId, count: u64) {
        for s in &self.0 {
            s.lost(pane, count);
        }
    }
}

/// [`InputSink`] over the core pane's input path (`Pane::input_handle`):
/// writes and the queued count, without the pane's lock. Every write
/// stamps the pane's last input ([`mono_ms`]).
struct CoreInput(PaneInputHandle, Arc<AtomicU64>);

impl InputSink for CoreInput {
    fn write(&self, bytes: Vec<u8>) {
        self.1.store(mono_ms(), Ordering::Release);
        self.0.write(bytes);
    }
    fn queued(&self) -> usize {
        self.0.queued()
    }
}

/// A daemon pane, shared by the actor, the event pump and the connection
/// threads. Cloning is cheap.
#[derive(Clone)]
pub struct PaneHandle(Arc<Cell>);

impl std::fmt::Debug for PaneHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneHandle")
            .field("id", &self.0.id)
            .field("instance", &self.0.instance)
            .finish_non_exhaustive()
    }
}

impl PaneHandle {
    /// Wraps a started pane of `size` (its instance is new).
    #[must_use]
    pub fn new(id: PaneId, pane: Pane, size: WinSize) -> Self {
        Self::build(id, pane, size, None)
    }

    /// As [`PaneHandle::new`], for a pane whose process id is learnt later
    /// and may change (an adopted tmux pane, spec 11.1): [`PaneHandle::pid`]
    /// reads `pid` (0: unknown).
    #[must_use]
    pub fn with_live_pid(id: PaneId, pane: Pane, size: WinSize, pid: Arc<AtomicU32>) -> Self {
        Self::build(id, pane, size, Some(pid))
    }

    fn build(id: PaneId, pane: Pane, size: WinSize, live_pid: Option<Arc<AtomicU32>>) -> Self {
        let stream = pane.stream().cloned();
        let instance = next_instance();
        let source = CorePane::of(&pane, instance).map(|c| Arc::new(c) as Arc<dyn StreamPane>);
        let last_input = Arc::new(AtomicU64::new(0));
        let input: Arc<dyn InputSink> =
            Arc::new(CoreInput(pane.input_handle(), Arc::clone(&last_input)));
        let pid = pane.process_id();
        Self(Arc::new(Cell {
            id,
            instance,
            pane: Mutex::new(pane),
            stream,
            source,
            input,
            pid,
            live_pid,
            size: Mutex::new(size),
            output: AtomicBool::new(false),
            preview: AtomicBool::new(true),
            unsaved: AtomicBool::new(true),
            on_output: OnceLock::new(),
            taps: Mutex::new(Taps::default()),
            changes: AtomicU64::new(0),
            last_output: AtomicU64::new(mono_ms()),
            last_input,
            reads: Mutex::new(crate::control::calls::Track::default()),
        }))
    }

    /// The pane as a connection's scheduler streams it (`None` for a pane
    /// without a ring).
    #[must_use]
    pub fn stream_source(&self) -> Option<Arc<dyn StreamPane>> {
        self.0.source.clone()
    }

    /// The pane's input path (lock-free; connection readers write client
    /// input to it, spec 3.3).
    #[must_use]
    pub fn input_sink(&self) -> Arc<dyn InputSink> {
        Arc::clone(&self.0.input)
    }

    /// The process id of the pane's program (`None` for scripted and
    /// message panes).
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        match &self.0.live_pid {
            Some(p) => Some(p.load(Ordering::Acquire)).filter(|&v| v > 1),
            None => self.0.pid,
        }
    }

    /// Called by the event pump whenever the pane produced output (the
    /// bus's output clock, spec 12.2). Set once.
    pub fn set_on_output(&self, f: Box<dyn Fn() + Send + Sync>) {
        let _ = self.0.on_output.set(f);
    }

    /// Pane id.
    #[must_use]
    pub fn id(&self) -> PaneId {
        self.0.id
    }

    /// Instance.
    #[must_use]
    pub fn instance(&self) -> Instance {
        self.0.instance
    }

    /// The record ring (every daemon pane has one; panes built for tests
    /// without one return `None`).
    #[must_use]
    pub fn stream(&self) -> Option<&Arc<StreamTap>> {
        self.0.stream.as_ref()
    }

    /// The pane itself, locked (keep it short: input from every client
    /// passes here).
    pub fn pane(&self) -> MutexGuard<'_, Pane> {
        lock(&self.0.pane)
    }

    /// Queues input for the program (client input, engine replies, the
    /// fixed job commands; never program output, threat model item 21).
    pub fn write(&self, bytes: Vec<u8>) {
        self.0.input.write(bytes);
    }

    /// The engine's state, parameters and stream position under one lock
    /// hold (spec 6.5).
    #[must_use]
    pub fn snapshot(&self, o: &SaveOptions) -> (SavedState, EngineParams, u64) {
        self.pane().snapshot(o)
    }

    /// Appends a `Digest` record (spec 6.6).
    pub fn append_digest(&self) {
        self.pane().append_digest();
    }

    /// The grid size in cells.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let s = lock(&self.0.size);
        (s.cols, s.rows)
    }

    /// Resizes with `Resized` and `Digest` records (spec 6.5); nothing
    /// when unchanged. `cell_px` is the cell size in pixels, `(0, 0)`
    /// unknown.
    pub fn resize(&self, cols: u16, rows: u16, cell_px: (u16, u16)) -> bool {
        let size = WinSize {
            cols: cols.max(1),
            rows: rows.max(1),
            pixel_width: cols.max(1).saturating_mul(cell_px.0),
            pixel_height: rows.max(1).saturating_mul(cell_px.1),
        };
        {
            let mut s = lock(&self.0.size);
            if *s == size {
                return false;
            }
            *s = size;
        }
        self.resize_tracked(size);
        let record = lock(&self.0.taps).record.clone();
        if let Some(r) = record {
            r.resized(self.core_id(), size.rows, size.cols);
        }
        true
    }

    /// `Pane::resize_recorded`, noted for read cursors: the row the
    /// terminal cursor is on (the top row while the alternate screen is
    /// shown) is pinned before and read after, so a reader that had read
    /// up to it goes on where its text went.
    pub fn resize_tracked(&self, size: WinSize) {
        let before = {
            let p = self.pane();
            let mut t = p.lock();
            let g = t.primary_grid();
            let rows = g.size().rows.max(1);
            let at = if t.active_screen() == crabitty_vt_core::Screen::Primary {
                t.cursor().row.min(rows - 1)
            } else {
                0
            };
            let (epoch, row) = (g.geometry_epoch(), g.active_row_id(at));
            t.pin(row, 0).map(|pin| (epoch, row.0, pin))
        };
        self.pane().resize_recorded(size);
        let Some((old_epoch, old_row, pin)) = before else {
            return;
        };
        let p = self.pane();
        let mut t = p.lock();
        let now = t.pin_position(pin);
        t.unpin(pin);
        let new_epoch = t.primary_grid().geometry_epoch();
        drop(t);
        drop(p);
        if let Some((row, _)) = now
            && new_epoch != old_epoch
        {
            lock(&self.0.reads).resized(crate::control::calls::Resize {
                old_epoch,
                old_row,
                new_epoch,
                new_row: row.0,
            });
        }
    }

    /// What the pane remembers for read cursors.
    #[must_use]
    pub fn read_track(&self) -> crate::control::calls::Track {
        lock(&self.0.reads).clone()
    }

    /// The terminal was reset: rows before `row` of `epoch` are gone.
    pub fn note_reset(&self, epoch: u64, row: u64) {
        lock(&self.0.reads).reset(epoch, row);
    }

    /// How many passes of the pump found output so far.
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.0.changes.load(Ordering::Acquire)
    }

    /// Tests only: the pump counts output now, as it does after the engine
    /// parsed it (the actor is not told: [`crate::actor::ActorHandle::nudge`]).
    #[cfg(test)]
    pub(crate) fn test_count_output(&self) {
        self.0.changes.fetch_add(1, Ordering::AcqRel);
    }

    /// When output last arrived ([`mono_ms`]).
    #[must_use]
    pub fn last_output_ms(&self) -> u64 {
        self.0.last_output.load(Ordering::Acquire)
    }

    /// The pane's last activity ([`mono_ms`]): the later of its last
    /// output and its last input (idle time, remote-sessions spec 27.1).
    #[must_use]
    pub fn last_active_ms(&self) -> u64 {
        self.last_output_ms()
            .max(self.0.last_input.load(Ordering::Acquire))
    }

    fn core_id(&self) -> CorePaneId {
        CorePaneId(self.0.id.0)
    }

    /// Starts (or with `None` stops) completed-line delivery to one
    /// subscriber; the core's line tap carries every subscriber's sink
    /// (lines start at the cursor's row when the set changes).
    pub fn set_lines(&self, who: LineTap, sink: Option<Arc<dyn OutputSink>>) {
        let mut taps = lock(&self.0.taps);
        let slot = match who {
            LineTap::Events => &mut taps.events,
            LineTap::Plugins => &mut taps.plugins,
        };
        let same = match (&*slot, &sink) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if same {
            return;
        }
        *slot = sink;
        let all: Vec<Arc<dyn OutputSink>> = taps
            .events
            .iter()
            .chain(taps.plugins.iter())
            .cloned()
            .collect();
        let combined: Option<Arc<dyn OutputSink>> = match all.len() {
            0 => None,
            1 => all.into_iter().next(),
            _ => Some(Arc::new(Fanout(all))),
        };
        self.pane().set_output_lines(self.core_id(), combined);
    }

    /// Whether `who` receives this pane's completed lines.
    #[must_use]
    pub fn has_lines(&self, who: LineTap) -> bool {
        let taps = lock(&self.0.taps);
        match who {
            LineTap::Events => taps.events.is_some(),
            LineTap::Plugins => taps.plugins.is_some(),
        }
    }

    /// Starts (or with `None` stops) raw output recording (a plugin's
    /// recording, plugins spec 9.5); the sink also learns every resize.
    pub fn set_record(&self, sink: Option<Arc<dyn RecordSink>>) {
        let mut taps = lock(&self.0.taps);
        taps.record.clone_from(&sink);
        self.pane().set_record_output(self.core_id(), sink);
    }

    /// Whether a program other than the shell runs in the foreground.
    #[must_use]
    pub fn program_running(&self) -> Option<bool> {
        self.pane().program_running()
    }

    /// The command name of the program in the pane's foreground
    /// ([`crabitty_core::Pane::foreground_name`]); untrusted.
    #[must_use]
    pub fn foreground_name(&self) -> Option<String> {
        self.pane().foreground_name()
    }

    /// The program's working directory.
    #[must_use]
    pub fn process_cwd(&self) -> Option<PathBuf> {
        self.pane().process_cwd()
    }

    /// Ends the pane's program (SIGHUP to its process group, then the
    /// Phase 2 terminate rule).
    pub fn terminate(&self) {
        self.pane().terminate();
    }

    /// Clears and returns whether output arrived since the last call
    /// (activity markers).
    pub fn take_output(&self) -> bool {
        self.0.output.swap(false, Ordering::AcqRel)
    }

    /// Clears and returns whether output arrived since the last tray
    /// preview (spec 5.7; true for a new pane).
    pub fn take_preview(&self) -> bool {
        self.0.preview.swap(false, Ordering::AcqRel)
    }

    /// Whether a tray preview is owed (output since the last one), without
    /// clearing it.
    #[must_use]
    pub fn preview_pending(&self) -> bool {
        self.0.preview.load(Ordering::Acquire)
    }

    /// Clears and returns whether output arrived since the last scrollback
    /// save (true for a new pane).
    pub fn take_unsaved(&self) -> bool {
        self.0.unsaved.swap(false, Ordering::AcqRel)
    }
}

/// Pane ids to handles, shared with the connection threads.
#[derive(Debug, Default)]
pub struct PaneTable {
    map: RwLock<HashMap<PaneId, PaneHandle>>,
}

impl PaneTable {
    /// The handle of a pane.
    #[must_use]
    pub fn get(&self, id: PaneId) -> Option<PaneHandle> {
        self.map
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Adds or replaces a pane.
    pub fn insert(&self, h: PaneHandle) {
        self.map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(h.id(), h);
    }

    /// Removes a pane.
    pub fn remove(&self, id: PaneId) -> Option<PaneHandle> {
        self.map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
    }

    /// How many panes there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// No panes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every handle.
    #[must_use]
    pub fn all(&self) -> Vec<PaneHandle> {
        self.map
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
}

// ------------------------------------------------------------------ spawning

/// What the actor asks a [`PaneFactory`] to start.
#[derive(Clone, Debug)]
pub struct SpawnRequest {
    /// The new pane's id.
    pub pane: PaneId,
    /// Its session.
    pub session: SessionId,
    /// Profile, directory and argv asked for.
    pub launch: Launch,
    /// The directory to start in (the launch's, else inherited).
    pub cwd: Option<PathBuf>,
    /// Grid size.
    pub size: (u16, u16),
    /// Cell size in pixels, `(0, 0)` unknown.
    pub cell_px: (u16, u16),
    /// `<P>_SESSION` (spec 5.11).
    pub session_env: SessionEnv,
    /// The output ring.
    pub ring: RingConfig,
    /// Output parsed and recorded before the program's own (a resurrected
    /// pane's saved scrollback, spec 5.10; empty for a new pane).
    pub prelude: Vec<u8>,
    /// The environment of the window that asked for the pane, in place of
    /// the service's own ([`pane_command_as`]); `None`: the service's.
    pub env: Option<Arc<ClientEnv>>,
    /// A connection a window of this computer asked for (`IntentSsh`,
    /// feature `REMOTE_MARKS`), checked on receipt: the program is ssh,
    /// built here with this daemon's own copy of the command that carries
    /// the marks, and the pane keeps the facts. `launch.argv` is then not
    /// used.
    pub remote: Option<Box<crabitty_core::remote_launch::RemoteLaunch>>,
}

/// A window's environment (`ClientEnv`), without the variables the service
/// never takes from a client
/// ([`crabitty_session_proto::window_session::service_owned`]). Held in
/// memory only; its `Debug` shows how many variables it holds, never a
/// name or a value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ClientEnv {
    vars: Vec<(OsString, OsString)>,
}

impl std::fmt::Debug for ClientEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClientEnv({} variables)", self.vars.len())
    }
}

impl ClientEnv {
    /// From what a client sent (already checked against the limits of
    /// [`crabitty_session_proto::window_session::check_env`]). A name sent
    /// twice keeps its last value, as an environment applied in order
    /// does.
    #[must_use]
    pub fn new(vars: Vec<(String, String)>) -> Self {
        use crabitty_session_proto::window_session::service_owned;
        let mut out: Vec<(OsString, OsString)> = Vec::with_capacity(vars.len());
        for (k, v) in vars {
            if service_owned(&k) {
                continue;
            }
            out.retain(|(n, _)| n.as_os_str() != k.as_str());
            out.push((k.into(), v.into()));
        }
        Self { vars: out }
    }

    /// A variable's value.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<OsString> {
        self.vars
            .iter()
            .find(|(k, _)| k.as_os_str() == name)
            .map(|(_, v)| v.clone())
    }

    /// The number of variables.
    #[must_use]
    pub fn len(&self) -> usize {
        self.vars.len()
    }

    /// No variables.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }
}

impl SpawnRequest {
    /// The PTY size of the request.
    #[must_use]
    pub fn win_size(&self) -> WinSize {
        let (cols, rows) = (self.size.0.max(1), self.size.1.max(1));
        WinSize {
            cols,
            rows,
            pixel_width: cols.saturating_mul(self.cell_px.0),
            pixel_height: rows.saturating_mul(self.cell_px.1),
        }
    }
}

/// Starts panes. The daemon's own factory is [`ConfigFactory`]; tests use
/// scripted panes (`testing::ScriptFactory`).
pub trait PaneFactory: Send {
    /// Starts a streamed pane for `r` that wakes `waker`; its
    /// [`PaneLaunch`] says how it was started.
    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String>;

    /// Whether `pane` is a pane a live upgrade handed over after its
    /// program had exited, asked once when its exit arrives (the old
    /// daemon raised `pane.exited` already). Default: none.
    fn handed_exit(&mut self, pane: PaneId) -> bool {
        let _ = pane;
        false
    }

    /// Whether `pane`, just started, is a pane handed over running with a
    /// connection (a live upgrade, a window that became a session), and
    /// then whether a command mark had come on it; asked once. Default:
    /// none.
    fn handed_via(&mut self, pane: PaneId) -> Option<bool> {
        let _ = pane;
        None
    }

    /// The engine configuration for a pane of `profile` (for the message
    /// pane shown when a spawn fails).
    fn engine(&self, profile: Option<&str>, size: (u16, u16)) -> crabitty_vt_core::Config;

    /// The profiles of the daemon's host (`ListProfiles`).
    fn profiles(&self) -> Vec<crabitty_session_proto::msg::ProfileInfo> {
        Vec::new()
    }

    /// A profile's `monitor` table (spec 12.2, 21): activity monitoring
    /// and the silence period in seconds (0 off) for the panes it opens.
    /// Default: none.
    fn monitor(&self, profile: Option<&str>) -> (bool, u32) {
        let _ = profile;
        (false, 0)
    }

    /// The daemon applied a reloaded configuration (the daemon's own
    /// reload; nothing a client sends): panes started from now on, the
    /// profiles and [`engine`](Self::engine) follow it, except what only a
    /// restart changes ([`keep_restart_keys`]). Panes already running keep
    /// what they started with. Default: nothing (scripted panes).
    fn reconfigure(&mut self, config: &crabitty_config::Config) {
        let _ = config;
    }

    /// Whether the configuration the factory started with came from the
    /// files (`false`: they could not be read and it runs with the
    /// defaults). Default: `true`.
    fn config_ok(&self) -> bool {
        true
    }
}

/// `new` with the keys that only a restart of the daemon changes taken
/// from `start`: `[sessiond.limits]` (the image budget that caps a pane's
/// engine among them), `sessiond.resurrect` and `tmux.path`. What the
/// pane factories run with after a reload.
#[must_use]
pub fn keep_restart_keys(
    new: &crabitty_config::Config,
    start: &crabitty_config::Config,
) -> crabitty_config::Config {
    let mut c = new.clone();
    c.sessiond.limits = start.sessiond.limits.clone();
    c.sessiond.resurrect = start.sessiond.resurrect;
    c.tmux.path = start.tmux.path.clone();
    c
}

/// What a new pane is started with ([`ConfigFactory::prepare`]): the
/// command, its size, the engine, and what the pane says of its start.
pub struct Prepared {
    /// The program, its arguments and environment.
    pub command: crabitty_pty::Command,
    /// The PTY size.
    pub size: WinSize,
    /// The engine configuration.
    pub engine: crabitty_vt_core::Config,
    /// The profile, integration and program facts.
    pub launch: PaneLaunch,
}

/// A daemon pane's engine configuration: the user's (`core::apply`), with
/// the image memory one engine may hold capped at the daemon's
/// `sessiond.limits.image_budget` (spec 4.5), so a pane evicts by the
/// engine's own rule (inline-images spec 9) before its images alone could
/// exceed the daemon's decoded-image budget. The cap is an engine
/// parameter, so mirrors adopt it from the snapshot (spec 6.5).
#[must_use]
pub fn daemon_engine_config(
    config: &crabitty_config::Config,
    size: crabitty_vt_core::Size,
) -> crabitty_vt_core::Config {
    let mut e = crabitty_core::apply::engine_config(config, size);
    let budget = crate::limits::DaemonLimits::from_config(
        &config.sessiond.limits,
        config.sessiond.output_ring.as_bytes(),
    )
    .image_budget;
    cap_images(&mut e, budget);
    e
}

/// Caps an engine's image memory at the daemon's image budget (see
/// [`daemon_engine_config`]).
pub fn cap_images(e: &mut crabitty_vt_core::Config, budget: u64) {
    let images = &mut e.limits.images;
    images.max_memory_bytes = images.max_memory_bytes.min(budget);
}

/// What a root service puts in its new panes instead of the inherited
/// values: `HOME`, `USER`, `LOGNAME` and `SHELL` from the account
/// database, and the shell-integration scripts under root's own folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootPanes {
    account: crabitty_config::account::Account,
    scripts: Option<PathBuf>,
}

impl RootPanes {
    /// From an account entry; `scripts` is the shell-integration folder
    /// (`None`: the core's default).
    #[must_use]
    pub fn new(account: crabitty_config::account::Account, scripts: Option<PathBuf>) -> Self {
        Self { account, scripts }
    }

    /// This process's, when it runs as root and uid 0 has an entry: the
    /// scripts go under root's runtime folder, else root's cache folder.
    #[must_use]
    pub fn this() -> Option<Self> {
        use crabitty_config::account::Host as _;
        if !crate::root::is_root() {
            return None;
        }
        let account = crabitty_config::account::ThisHost.account(0)?;
        let scripts = crabitty_config::dirs::AppDirs::from_env()
            .map(|d| d.runtime.unwrap_or(d.cache).join("shell-integration"));
        Some(Self::new(account, scripts))
    }

    /// The four values: `SHELL` is the entry's login shell, else `/bin/sh`.
    fn value(&self, k: &str) -> Option<OsString> {
        let a = &self.account;
        match k {
            "HOME" => Some(a.home.clone().into_os_string()),
            "USER" | "LOGNAME" => Some(OsString::from(&a.name)),
            "SHELL" => Some(
                a.shell
                    .clone()
                    .map_or_else(|| OsString::from("/bin/sh"), PathBuf::into_os_string),
            ),
            _ => None,
        }
    }
}

/// The variables [`RootPanes`] sets.
const ROOT_PANE_VARS: [&str; 4] = ["HOME", "USER", "LOGNAME", "SHELL"];

/// A new pane's command: [`crabitty_core::env::pane_command_with`] over
/// `parent` (the service's environment). With `root`, the four account
/// values replace the inherited ones: the default shell, the default
/// folder and shell integration see them, and they are the first changes
/// of the child's environment, so `[shell] env` of the configuration
/// still wins.
///
/// With `client` (and no `root`: a root service never takes a window's
/// environment), the window's environment replaces the service's as the
/// base: the child starts from an empty environment whose first changes
/// are the window's variables, and the command's own lookups (`SHELL`,
/// `HOME`, the terminfo folders) read them. Everything the service sets
/// for a pane is applied on top exactly as without it. The service's own
/// socket variable is the service's value when it has one, never the
/// window's; the session and pane variables are added last by the caller
/// ([`crabitty_core::env::add_session_env`]).
#[must_use]
pub fn pane_command_as(
    config: &crabitty_config::Config,
    launch: &LaunchOptions,
    root: Option<&RootPanes>,
    parent: &dyn Fn(&str) -> Option<OsString>,
    client: Option<&ClientEnv>,
) -> crabitty_core::env::PaneCommand {
    use crabitty_core::env::{SpawnEnv, pane_command_with};
    if root.is_none()
        && let Some(env) = client
    {
        return client_pane_command(config, launch, parent, env);
    }
    let Some(r) = root else {
        return pane_command_with(
            config,
            launch,
            &[],
            &SpawnEnv {
                windows: cfg!(windows),
                var: parent,
                scripts_dir: None,
            },
        );
    };
    let var = |k: &str| r.value(k).or_else(|| parent(k));
    let mut pc = pane_command_with(
        config,
        launch,
        &[],
        &SpawnEnv {
            windows: cfg!(windows),
            var: &var,
            scripts_dir: r.scripts.clone(),
        },
    );
    let first: Vec<(OsString, Option<OsString>)> = ROOT_PANE_VARS
        .iter()
        .map(|k| (OsString::from(*k), r.value(k)))
        .collect();
    pc.command.env.splice(0..0, first);
    pc
}

/// [`pane_command_as`] over a window's environment.
fn client_pane_command(
    config: &crabitty_config::Config,
    launch: &LaunchOptions,
    parent: &dyn Fn(&str) -> Option<OsString>,
    env: &ClientEnv,
) -> crabitty_core::env::PaneCommand {
    use crabitty_core::env::{SpawnEnv, pane_command_with};
    let socket = format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX);
    let own_socket = parent(&socket);
    let var = |k: &str| -> Option<OsString> {
        if k == socket {
            own_socket.clone()
        } else {
            env.get(k)
        }
    };
    let mut pc = pane_command_with(
        config,
        launch,
        &[],
        &SpawnEnv {
            windows: cfg!(windows),
            var: &var,
            scripts_dir: None,
        },
    );
    let mut base: Vec<(OsString, Option<OsString>)> = env
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect();
    if let Some(v) = own_socket {
        base.push((socket.into(), Some(v)));
    }
    pc.command.inherit_env = false;
    pc.command.env.splice(0..0, base);
    pc
}

/// The daemon's factory: the configuration's profiles, shell integration
/// and environment (spec 5.11), started with
/// [`Pane::spawn_streamed`].
pub struct ConfigFactory {
    startup: Startup,
    /// Set when the service runs as root ([`RootPanes::this`]).
    root: Option<RootPanes>,
}

impl ConfigFactory {
    /// Over a loaded configuration.
    #[must_use]
    pub fn new(startup: Startup) -> Self {
        Self {
            startup,
            root: RootPanes::this(),
        }
    }

    /// A new pane's command ([`pane_command_as`] with this process's
    /// environment and, as root, root's values; with `client`, a window's
    /// environment in place of this process's).
    #[must_use]
    pub fn command(
        &self,
        config: &crabitty_config::Config,
        launch: &LaunchOptions,
        client: Option<&ClientEnv>,
    ) -> crabitty_core::env::PaneCommand {
        pane_command_as(
            config,
            launch,
            self.root.as_ref(),
            &|k| std::env::var_os(k),
            client,
        )
    }

    fn launch_options(r: &SpawnRequest) -> LaunchOptions {
        LaunchOptions {
            profile: r.launch.profile.clone(),
            working_directory: r.cwd.clone(),
            command: r
                .launch
                .argv
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(OsString::from)
                .collect(),
            remote: r.remote.clone(),
            ..LaunchOptions::default()
        }
    }

    /// What a new pane of `r` is started with, from the configuration in
    /// force (the last reload's, [`PaneFactory::reconfigure`]): its
    /// profile's configuration, the command with shell integration and the
    /// session's variables, and the engine. Both of the daemon's factories
    /// start their new panes from it.
    #[must_use]
    pub fn prepare(&self, r: &SpawnRequest) -> Prepared {
        let mut launch = Self::launch_options(r);
        // A connection's marks are lowered by the daemon's own
        // configuration only, never by a profile's.
        if let Some(remote) = launch.remote.as_deref() {
            launch.remote = Some(Box::new(crabitty_core::env::effective_remote(
                &self.startup.config,
                remote,
            )));
        }
        let (profile, config, warning) = self.startup.launch_config(&launch);
        let mut pc = self.command(&config, &launch, r.env.as_deref());
        crabitty_core::env::add_session_env(&mut pc.command, &r.session_env, r.pane.0);
        let program = PaneLaunch::program_name(&pc.command.program);
        let size = r.win_size();
        let engine =
            daemon_engine_config(&config, crabitty_vt_core::Size::new(size.cols, size.rows));
        Prepared {
            command: pc.command,
            size,
            engine,
            launch: PaneLaunch {
                profile,
                integrated: pc.integrated,
                integration_error: pc.error.map(|e| e.to_string()),
                warning,
                program,
                jobs_token: pc.jobs_token,
                remote: pc.remote,
            },
        }
    }

    /// The configuration in force (the start's, or the last reload's with
    /// the start's [`keep_restart_keys`]).
    #[must_use]
    pub fn config(&self) -> &crabitty_config::Config {
        &self.startup.config
    }
}

impl PaneFactory for ConfigFactory {
    fn monitor(&self, profile: Option<&str>) -> (bool, u32) {
        profile
            .and_then(|p| self.startup.config.profile.get(p))
            .map_or((false, 0), |p| {
                (p.monitor.activity, p.monitor.silence.min(86_400))
            })
    }

    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        let p = self.prepare(r);
        let mut pane = Pane::spawn_streamed_with_prelude(
            PaneOptions {
                command: p.command,
                size: p.size,
                engine: p.engine,
            },
            waker,
            r.ring,
            &r.prelude,
        )
        .map_err(|e| e.to_string())?;
        pane.set_launch(p.launch);
        Ok(pane)
    }

    fn reconfigure(&mut self, config: &crabitty_config::Config) {
        self.startup.config = keep_restart_keys(config, &self.startup.config);
    }

    fn config_ok(&self) -> bool {
        self.startup.load_ok
    }

    fn engine(&self, profile: Option<&str>, size: (u16, u16)) -> crabitty_vt_core::Config {
        let launch = LaunchOptions {
            profile: profile.map(str::to_owned),
            ..LaunchOptions::default()
        };
        let (_, config, _) = self.startup.launch_config(&launch);
        daemon_engine_config(&config, crabitty_vt_core::Size::new(size.0, size.1))
    }

    fn profiles(&self) -> Vec<crabitty_session_proto::msg::ProfileInfo> {
        let c = &self.startup.config;
        c.profile
            .iter()
            .take(256)
            .map(|(name, p)| crabitty_session_proto::msg::ProfileInfo {
                name: crabitty_session_proto::text::sanitize(
                    name,
                    crabitty_session_proto::text::NAME_MAX,
                ),
                default: c.default_profile.as_deref() == Some(name.as_str()),
                persistent: p.persistent,
            })
            .collect()
    }
}

/// A pane that runs nothing and shows why its program could not start (as
/// the local window's failed spawn, renderer spec 8.5), with a ring so it
/// streams like any other pane. The caller marks it exited.
#[must_use]
pub fn message_pane(
    text: &str,
    engine: crabitty_vt_core::Config,
    waker: Arc<dyn Waker>,
    ring: RingConfig,
) -> Pane {
    struct Dead;
    impl crabitty_core::PaneSource for Dead {
        fn write(&self, _: Vec<u8>) {}
        fn resize(&self, _: WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
            crabitty_vt_core::config::EngineRole::Owner
        }
    }
    let clean: String = text
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    let (pane, mut input) = Pane::from_source_streamed(
        crabitty_vt_core::Terminal::new(engine),
        Arc::new(Dead),
        waker,
        ring,
    );
    input.feed(format!("\x1b[1;31m{clean}\x1b[m\r\n").as_bytes());
    input.end_of_output();
    pane
}

// ---------------------------------------------------------------- event pump

#[derive(Default)]
struct Queue {
    ids: Vec<PaneId>,
    stop: bool,
}

/// Collects pane wake-ups for the pump thread.
#[derive(Default)]
pub struct WakeQueue {
    q: Mutex<Queue>,
    cv: Condvar,
}

impl std::fmt::Debug for WakeQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WakeQueue")
    }
}

impl WakeQueue {
    /// Queues a pane for the pump.
    pub fn kick(&self, id: PaneId) {
        let mut q = lock(&self.q);
        if !q.ids.contains(&id) {
            q.ids.push(id);
        }
        self.cv.notify_one();
    }

    /// Stops the pump.
    pub fn stop(&self) {
        lock(&self.q).stop = true;
        self.cv.notify_all();
    }

    /// A waker for `id`.
    #[must_use]
    pub fn waker(self: &Arc<Self>, id: PaneId) -> Arc<dyn Waker> {
        Arc::new(PaneWaker {
            id,
            q: Arc::clone(self),
        })
    }
}

struct PaneWaker {
    id: PaneId,
    q: Arc<WakeQueue>,
}

impl Waker for PaneWaker {
    fn wake(&self) {
        self.q.kick(self.id);
    }
}

/// Runs the pump until [`WakeQueue::stop`]: for every woken pane, re-arms
/// its wake-up, notes output, and forwards its events to the actor in
/// order.
pub fn spawn_pump(
    q: Arc<WakeQueue>,
    table: Arc<PaneTable>,
    tx: Sender<ActorMsg>,
    on_output: Arc<dyn Fn() + Send + Sync>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("sessiond-pump".into())
        .spawn(move || {
            loop {
                let ids = {
                    let mut g = lock(&q.q);
                    while g.ids.is_empty() && !g.stop {
                        g =
                            q.cv.wait(g)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    if g.stop {
                        return;
                    }
                    std::mem::take(&mut g.ids)
                };
                let mut any_output = false;
                for id in ids {
                    let Some(h) = table.get(id) else { continue };
                    let mut events = Vec::new();
                    let output = {
                        let p = h.pane();
                        p.wake_handled();
                        let dirty = p.take_dirty();
                        while let Some(ev) = p.try_event() {
                            events.push(ev);
                        }
                        dirty
                    };
                    if output {
                        any_output = true;
                        h.0.last_output.store(mono_ms(), Ordering::Release);
                        h.0.changes.fetch_add(1, Ordering::AcqRel);
                        h.0.output.store(true, Ordering::Release);
                        h.0.preview.store(true, Ordering::Release);
                        h.0.unsaved.store(true, Ordering::Release);
                        if let Some(f) = h.0.on_output.get() {
                            f();
                        }
                    }
                    for ev in events {
                        if tx.send(ActorMsg::Pane(id, ev)).is_err() {
                            return;
                        }
                    }
                }
                // New records somewhere: the connection schedulers look at
                // their rings now instead of at their next poll.
                if any_output {
                    on_output();
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_root_services_panes_get_the_accounts_values_not_the_inherited_ones() {
        let parent = |k: &str| match k {
            "HOME" => Some(OsString::from("/home/dana")),
            "USER" | "LOGNAME" => Some(OsString::from("dana")),
            "SHELL" => Some(OsString::from("/home/dana/bin/evil-shell")),
            "PATH" => Some(OsString::from("/usr/bin")),
            _ => None,
        };
        let root = RootPanes::new(
            crabitty_config::account::Account {
                uid: 0,
                name: "root".into(),
                home: "/root".into(),
                shell: Some("/bin/bash".into()),
            },
            Some("/run/user/0/x/shell-integration".into()),
        );
        let mut config = crabitty_config::Config::default();
        config.shell_integration.enabled = false;
        let launch = LaunchOptions::default();
        let pc = pane_command_as(&config, &launch, Some(&root), &parent, None);
        let c = &pc.command;
        // The default shell and folder are the account's.
        assert_eq!(c.program, OsString::from("/bin/bash"));
        assert_eq!(c.cwd.as_deref(), Some(std::path::Path::new("/root")));
        // The four values come first, so `[shell] env` can still set them.
        let first: Vec<(String, Option<String>)> = c.env[..4]
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.as_ref().map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            first,
            [
                ("HOME".to_owned(), Some("/root".to_owned())),
                ("USER".to_owned(), Some("root".to_owned())),
                ("LOGNAME".to_owned(), Some("root".to_owned())),
                ("SHELL".to_owned(), Some("/bin/bash".to_owned())),
            ]
        );
        // Without a shell in the entry: `/bin/sh`, never the inherited one.
        let bare = RootPanes::new(
            crabitty_config::account::Account {
                uid: 0,
                name: "root".into(),
                home: "/root".into(),
                shell: None,
            },
            None,
        );
        let pc = pane_command_as(&config, &launch, Some(&bare), &parent, None);
        assert_eq!(pc.command.program, OsString::from("/bin/sh"));
        // An ordinary service passes the inherited values on.
        let pc = pane_command_as(&config, &launch, None, &parent, None);
        assert_eq!(
            pc.command.program,
            OsString::from("/home/dana/bin/evil-shell")
        );
        assert_eq!(
            pc.command.cwd.as_deref(),
            Some(std::path::Path::new("/home/dana"))
        );
        assert!(!pc.command.env.iter().any(|(k, _)| k == "HOME"));
    }

    /// The last value a command gives `k`, as the child sees it: `None`
    /// when it is removed or never set (the command starts empty).
    fn child_value(c: &crabitty_pty::Command, k: &str) -> Option<String> {
        assert!(!c.inherit_env);
        c.env
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .and_then(|(_, v)| v.as_ref())
            .map(|v| v.to_string_lossy().into_owned())
    }

    fn window_env() -> ClientEnv {
        let p = crabitty_brand::ENV_PREFIX;
        ClientEnv::new(vec![
            ("PATH".into(), "/home/alex/.cargo/bin:/usr/bin".into()),
            ("HOME".into(), "/home/alex".into()),
            ("SHELL".into(), "/usr/bin/zsh".into()),
            // What a window on Windows sends for its shell and home.
            ("COMSPEC".into(), r"C:\Windows\system32\cmd.exe".into()),
            ("USERPROFILE".into(), r"C:\Users\alex".into()),
            ("HYPRLAND_INSTANCE_SIGNATURE".into(), "abc_123".into()),
            ("EDITOR".into(), "first".into()),
            ("EDITOR".into(), "hx".into()),
            ("GSK_RENDERER".into(), "ngl".into()),
            ("GDK_DISABLE".into(), "vulkan".into()),
            ("GDK_DEBUG".into(), "portals".into()),
            (format!("{p}_SESSIOND_SOCKET"), "/tmp/elsewhere".into()),
            (format!("{p}_SESSION"), "/tmp/elsewhere,1,2".into()),
            (format!("{p}_PANE"), "77".into()),
            ("COLUMNS".into(), "80".into()),
            ("TERM".into(), "dumb".into()),
            ("FROM_SHELL_ENV".into(), "window".into()),
        ])
    }

    #[test]
    fn a_window_environment_replaces_the_service_environment_as_the_base() {
        let p = crabitty_brand::ENV_PREFIX;
        let socket = format!("{p}_SESSIOND_SOCKET");
        let service = |k: &str| match k {
            "PATH" => Some(OsString::from("/usr/bin")),
            "HOME" => Some(OsString::from("/home/alex")),
            "SERVICE_ONLY" => Some(OsString::from("x")),
            _ if k == socket => Some(OsString::from("/run/user/1000/own.sock")),
            _ => None,
        };
        let env = window_env();
        // The service's own variables never come from the window.
        assert_eq!(env.get("GSK_RENDERER"), None);
        assert_eq!(env.get("GDK_DISABLE"), None);
        assert_eq!(env.get("GDK_DEBUG"), None);
        assert_eq!(env.get(&socket), None);
        assert_eq!(env.get("EDITOR"), Some("hx".into()));
        assert!(!format!("{env:?}").contains("hx"));
        let mut config = crabitty_config::Config::default();
        config.shell_integration.enabled = false;
        config
            .shell
            .env
            .insert("FROM_SHELL_ENV".into(), "config".into());
        let launch = LaunchOptions::default();
        let pc = pane_command_as(&config, &launch, None, &service, Some(&env));
        let c = &pc.command;
        // The window's shell, folder and variables, unlisted ones too: on
        // Windows its `COMSPEC` (no PowerShell on that `PATH`) and its
        // `USERPROFILE`.
        let (shell, home) = if cfg!(windows) {
            (r"C:\Windows\system32\cmd.exe", r"C:\Users\alex")
        } else {
            ("/usr/bin/zsh", "/home/alex")
        };
        assert_eq!(c.program, OsString::from(shell));
        assert_eq!(c.cwd.as_deref(), Some(std::path::Path::new(home)));
        assert_eq!(
            child_value(c, "PATH").as_deref(),
            Some("/home/alex/.cargo/bin:/usr/bin")
        );
        assert_eq!(
            child_value(c, "HYPRLAND_INSTANCE_SIGNATURE").as_deref(),
            Some("abc_123")
        );
        assert_eq!(child_value(c, "EDITOR").as_deref(), Some("hx"));
        // Nothing of the service's own environment but its socket.
        assert_eq!(child_value(c, "SERVICE_ONLY"), None);
        assert_eq!(
            child_value(c, &socket).as_deref(),
            Some("/run/user/1000/own.sock")
        );
        assert_eq!(child_value(c, "GSK_RENDERER"), None);
        assert_eq!(child_value(c, "GDK_DISABLE"), None);
        assert_eq!(child_value(c, "GDK_DEBUG"), None);
        // What the service sets for every pane still wins.
        assert_eq!(child_value(c, "COLUMNS"), None);
        assert_ne!(child_value(c, "TERM").as_deref(), Some("dumb"));
        assert_eq!(child_value(c, &format!("{p}_SESSION")), None);
        assert_eq!(child_value(c, &format!("{p}_PANE")), None);
        assert_eq!(child_value(c, "FROM_SHELL_ENV").as_deref(), Some("config"));
        // A service without a socket variable gives none.
        let bare = |k: &str| (k == "PATH").then(|| OsString::from("/usr/bin"));
        let pc = pane_command_as(&config, &launch, None, &bare, Some(&env));
        assert_eq!(child_value(&pc.command, &socket), None);
    }

    #[test]
    fn a_root_service_ignores_a_window_environment() {
        let root = RootPanes::new(
            crabitty_config::account::Account {
                uid: 0,
                name: "root".into(),
                home: "/root".into(),
                shell: Some("/bin/bash".into()),
            },
            None,
        );
        let parent = |k: &str| (k == "PATH").then(|| OsString::from("/usr/bin"));
        let mut config = crabitty_config::Config::default();
        config.shell_integration.enabled = false;
        let launch = LaunchOptions::default();
        let env = window_env();
        let with = pane_command_as(&config, &launch, Some(&root), &parent, Some(&env));
        let without = pane_command_as(&config, &launch, Some(&root), &parent, None);
        assert_eq!(with.command, without.command);
        assert!(with.command.inherit_env);
        assert!(!with.command.env.iter().any(|(k, _)| k == "EDITOR"));
    }

    #[test]
    fn instances_are_unique() {
        let a = next_instance();
        let b = next_instance();
        assert_ne!(a, b);
    }

    /// A daemon pane's scrollback limits are the host's configuration (a
    /// client sends none: `SpawnRequest` and the attach protocol carry no
    /// limit), including "unlimited" and values above 1 000 000 lines.
    #[test]
    fn scrollback_limits_come_from_the_hosts_configuration() {
        use crabitty_config::model::{ByteSize, LineLimit, MemoryLimit};
        let mut c = crabitty_config::Config::default();
        c.scrollback.lines = LineLimit::UNLIMITED;
        c.scrollback.max_memory = MemoryLimit::size(ByteSize::mib(2));
        let e = daemon_engine_config(&c, crabitty_vt_core::Size::new(80, 24));
        assert_eq!(
            e.limits.scrollback_rows,
            crabitty_vt_core::config::UNLIMITED_SCROLLBACK_ROWS
        );
        assert_eq!(e.limits.scrollback_max_bytes, 2 << 20);
        c.scrollback.lines = LineLimit::lines(2_000_000);
        c.scrollback.max_memory = MemoryLimit::UNLIMITED;
        let e = daemon_engine_config(&c, crabitty_vt_core::Size::new(80, 24));
        assert_eq!(e.limits.scrollback_rows, 2_000_000);
        assert_eq!(
            e.limits.scrollback_max_bytes,
            crabitty_vt_core::config::UNLIMITED_SCROLLBACK_BYTES
        );
    }

    #[test]
    fn spawn_request_size_and_pixels() {
        let r = SpawnRequest {
            pane: PaneId(1),
            session: SessionId(2),
            launch: Launch::default(),
            cwd: None,
            size: (0, 10),
            cell_px: (9, 18),
            session_env: SessionEnv {
                socket: "/s".into(),
                session: 2,
                epoch: 3,
            },
            ring: RingConfig::default(),
            prelude: Vec::new(),
            env: None,
            remote: None,
        };
        let w = r.win_size();
        assert_eq!(
            (w.cols, w.rows, w.pixel_width, w.pixel_height),
            (1, 10, 9, 180)
        );
    }
}
