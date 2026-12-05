//! What the windows feed (`docs/specs/window-restore.md` 2.4, 2.6): each
//! window hands over a snapshot of itself when something worth recording
//! changed, and the recorder writes the process's record one second after
//! the first such mark.
//!
//! - While recording is off nothing here opens a file, lists a folder,
//!   starts a thread or keeps a snapshot. Off is the state of a new
//!   recorder; the caller turns it on from the user's setting.
//! - A `cd` raises no event, so input arms a 60 s timer; the pass it
//!   starts reads every pane's folder again. A recorder nothing marks and
//!   no one types into never wakes.
//! - Every pass reads the folders again and compares the encoded record
//!   with the last one written; equal bytes are not written.
//! - A window the user closes leaves the record. After [`Recorder::quitting`]
//!   the record is kept as it was at that moment, with the mark of a quit.
//!   Any other end of the process (a crash, a signal, a lost display) runs
//!   no code here and leaves the record as last written, without the mark.
//!
//! The work is done on one thread, started with the first mark, that
//! sleeps without a time limit while nothing is due.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, PaneFacts, Progress};
use crabitty_session_proto::{ids as wire, text};

use super::{
    Desktop, Document, InstanceId, MAX_ADOPTED, MAX_PROFILE_BYTES, MAX_WINDOWS, MonitorRecord,
    PaneRecord, Refusal, WindowKind, WindowRecord, WindowState, WorkspaceRecord, check_window,
    encode, folder_ok, now_ms,
};
use crate::launch::LaunchOptions;
use crate::layout::WindowId;

/// The record is written this long after the first mark.
pub const DEBOUNCE: Duration = Duration::from_secs(1);
/// Input starts a pass this much later, for a `cd` that raised no event.
pub const INPUT_TIMER: Duration = Duration::from_secs(60);
/// An unchanged record is written again when its last write is older than
/// this, so that a process that ran for weeks does not leave a record
/// that looks a month old.
const REFRESH_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether this process records its windows (the user's setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Recording {
    /// No record: no file is opened and no folder is listed.
    #[default]
    Off,
    /// The windows are recorded.
    On,
}

/// How a window's report is to be taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Something worth a write happened.
    Dirty,
    /// A write is due only if the window's shape differs from the last
    /// report: its kind, name, tabs, splits, panes, size, state or place.
    /// The active tab, the focused pane, a zoom and a reported folder
    /// alone are remembered for the next write and cause none.
    IfChanged,
}

/// Reads the folder a pane's program is in, at the moment of a write.
#[derive(Clone, Default)]
pub struct FolderProbe(Option<Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>>);

impl FolderProbe {
    /// A probe that calls `read` at every write.
    pub fn new(read: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(read)))
    }

    /// A probe that never knows a folder.
    #[must_use]
    pub fn none() -> Self {
        Self(None)
    }

    /// The folder now; `None` when the probe knows none.
    #[must_use]
    pub fn read(&self) -> Option<PathBuf> {
        self.0.as_ref().and_then(|f| f())
    }
}

impl fmt::Debug for FolderProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "FolderProbe(set)"
        } else {
            "FolderProbe(none)"
        })
    }
}

/// One pane of a plain window, as the window reports it.
#[derive(Clone, Debug)]
pub struct PaneSnapshot {
    /// The pane's id in the window's layout document.
    pub pane: u64,
    /// It was started with an explicit command.
    pub custom_program: bool,
    /// Reads the folder of its program.
    pub probe: FolderProbe,
    /// The folder its program last reported, already checked to be on
    /// this machine; used when the probe knows none.
    pub reported: Option<String>,
}

/// What a window shows, as the window reports it.
#[derive(Clone, Debug)]
pub enum SnapshotKind {
    /// A plain window.
    Plain {
        /// The window's name.
        name: String,
        /// Its tabs and splits. Anything in it about a program, a title
        /// or a parked pane is removed before a write.
        layout: LayoutDoc,
        /// Its panes.
        panes: Vec<PaneSnapshot>,
    },
    /// A window on a session of the local daemon.
    Session {
        /// The session's name.
        name: String,
        /// Attached without the right to type.
        read_only: bool,
        /// With its own active tab and focus.
        independent: bool,
    },
    /// A window on a session of another host.
    Remote {
        /// The host as the user names it.
        host: String,
        /// The session's name.
        name: String,
    },
    /// A window on a tmux session.
    Tmux {
        /// The tmux session's name.
        name: String,
    },
    /// A window that is a session of the local daemon only because new
    /// windows are kept running: the session's name and the window as a
    /// plain window reports itself.
    DefaultSession {
        /// The session's name.
        session: String,
        /// The session's id and time of making, once the window knows
        /// them.
        stamp: Option<super::SessionStamp>,
        /// The window's name.
        name: String,
        /// Its tabs and splits, as for [`SnapshotKind::Plain`].
        layout: LayoutDoc,
        /// Its panes.
        panes: Vec<PaneSnapshot>,
    },
}

/// A window as it reports itself.
#[derive(Clone, Debug)]
pub struct WindowSnapshot {
    /// What it shows.
    pub kind: SnapshotKind,
    /// Width in cells.
    pub cols: u16,
    /// Height in cells.
    pub rows: u16,
    /// Normal, maximised or full screen.
    pub state: WindowState,
    /// The monitor, when known.
    pub monitor: Option<MonitorRecord>,
    /// The workspace, when the desktop tells.
    pub workspace: Option<WorkspaceRecord>,
    /// Floating, when the desktop tells.
    pub floating: Option<bool>,
    /// Position, when the desktop tells.
    pub position: Option<(i32, i32)>,
    /// Size in pixels, when the desktop tells.
    pub pixel_size: Option<(u32, u32)>,
    /// The desktop that told.
    pub desktop: Option<Desktop>,
}

impl WindowSnapshot {
    /// A snapshot with the given content and size, in the normal state
    /// and with no placement.
    #[must_use]
    pub fn new(kind: SnapshotKind, cols: u16, rows: u16) -> Self {
        Self {
            kind,
            cols,
            rows,
            state: WindowState::Normal,
            monitor: None,
            workspace: None,
            floating: None,
            position: None,
            pixel_size: None,
            desktop: None,
        }
    }
}

fn layout_shape_eq(a: &LayoutDoc, b: &LayoutDoc) -> bool {
    a.tabs.len() == b.tabs.len()
        && a.tabs
            .iter()
            .zip(&b.tabs)
            .all(|(x, y)| x.id == y.id && x.name == y.name && x.root == y.root)
}

fn kind_shape_eq(a: &SnapshotKind, b: &SnapshotKind) -> bool {
    use SnapshotKind::{DefaultSession, Plain, Remote, Session, Tmux};
    match (a, b) {
        (
            Plain {
                name: an,
                layout: al,
                panes: ap,
            },
            Plain {
                name: bn,
                layout: bl,
                panes: bp,
            },
        ) => {
            an == bn
                && ap.len() == bp.len()
                && ap
                    .iter()
                    .zip(bp)
                    .all(|(x, y)| x.pane == y.pane && x.custom_program == y.custom_program)
                && layout_shape_eq(al, bl)
        }
        (
            Session {
                name: an,
                read_only: ar,
                independent: ai,
            },
            Session {
                name: bn,
                read_only: br,
                independent: bi,
            },
        ) => an == bn && ar == br && ai == bi,
        (Remote { host: ah, name: an }, Remote { host: bh, name: bn }) => ah == bh && an == bn,
        (Tmux { name: an }, Tmux { name: bn }) => an == bn,
        (
            DefaultSession {
                session: a_s,
                stamp: a_t,
                name: an,
                layout: al,
                panes: ap,
            },
            DefaultSession {
                session: b_s,
                stamp: b_t,
                name: bn,
                layout: bl,
                panes: bp,
            },
        ) => {
            a_s == b_s
                && a_t == b_t
                && an == bn
                && ap.len() == bp.len()
                && ap
                    .iter()
                    .zip(bp)
                    .all(|(x, y)| x.pane == y.pane && x.custom_program == y.custom_program)
                && layout_shape_eq(al, bl)
        }
        _ => false,
    }
}

/// Whether two reports of a window differ in nothing a write is due for.
fn shape_eq(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.cols == b.cols
        && a.rows == b.rows
        && a.state == b.state
        && a.monitor == b.monitor
        && a.workspace == b.workspace
        && a.floating == b.floating
        && a.position == b.position
        && a.pixel_size == b.pixel_size
        && a.desktop == b.desktop
        && kind_shape_eq(&a.kind, &b.kind)
}

/// The folder recorded for a pane: where its program is, else the folder
/// it last reported; either only when it passes the record's rule.
fn folder_of(p: &PaneSnapshot) -> Option<String> {
    p.probe
        .read()
        .and_then(|path| path.into_os_string().into_string().ok())
        .filter(|s| folder_ok(s))
        .or_else(|| p.reported.clone().filter(|s| folder_ok(s)))
}

/// Makes a window's layout document fit for a record: the parts a daemon
/// fills are fixed, parked panes and every passing state are removed, and
/// of each pane only its id, its incarnation and its profile stay.
fn strip_layout(layout: &mut LayoutDoc, name: &str, cols: u16, rows: u16) {
    layout.rev = 0;
    layout.daemon_now_ms = 0;
    layout.session = wire::SessionId(0);
    layout.name = name.to_owned();
    layout.cols = cols;
    layout.rows = rows;
    layout.policy = SizePolicy::default();
    let parked: Vec<wire::PaneId> = layout.tray.iter().map(|t| t.pane).collect();
    layout.tray.clear();
    layout.panes.retain(|f| !parked.contains(&f.pane));
    for t in &mut layout.tabs {
        t.history.clear();
        t.bell = false;
        t.activity = false;
        t.progress = Progress::None;
    }
    for f in &mut layout.panes {
        let profile = f
            .profile
            .take()
            .filter(|s| !s.is_empty() && text::is_clean(s, MAX_PROFILE_BYTES));
        *f = PaneFacts {
            pane: f.pane,
            instance: f.instance,
            profile,
            program: String::new(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        };
    }
}

/// A plain window's layout made fit for a record, and one record per pane
/// with its folder read now.
fn plain_records(
    layout: &mut LayoutDoc,
    name: &str,
    panes: &[PaneSnapshot],
    cols: u16,
    rows: u16,
) -> Vec<PaneRecord> {
    strip_layout(layout, name, cols, rows);
    layout
        .panes
        .iter()
        .map(|f| {
            let known = panes.iter().find(|p| p.pane == f.pane.0);
            PaneRecord {
                pane: f.pane.0,
                profile: f.profile.clone(),
                folder: known.and_then(folder_of),
                custom_program: known.is_some_and(|p| p.custom_program),
            }
        })
        .collect()
}

struct DraftWindow {
    snap: WindowSnapshot,
    order: u64,
    focused: bool,
}

/// The record of one window, with its folders read now; `None` when the
/// window cannot be recorded (a name or a layout outside the rules).
fn record_of(w: DraftWindow) -> Option<WindowRecord> {
    let DraftWindow {
        snap,
        order,
        focused,
    } = w;
    let kind = match snap.kind {
        SnapshotKind::Plain {
            name,
            mut layout,
            panes,
        } => {
            let records = plain_records(&mut layout, &name, &panes, snap.cols, snap.rows);
            WindowKind::Plain {
                name,
                layout,
                panes: records,
            }
        }
        SnapshotKind::DefaultSession {
            session,
            stamp,
            name,
            mut layout,
            panes,
        } => {
            let records = plain_records(&mut layout, &name, &panes, snap.cols, snap.rows);
            WindowKind::DefaultSession {
                session,
                stamp,
                name,
                layout,
                panes: records,
            }
        }
        SnapshotKind::Session {
            name,
            read_only,
            independent,
        } => WindowKind::Session {
            name,
            read_only,
            independent,
        },
        SnapshotKind::Remote { host, name } => WindowKind::Remote { host, name },
        SnapshotKind::Tmux { name } => WindowKind::Tmux { name },
    };
    let rec = WindowRecord {
        order,
        focused,
        kind,
        cols: snap.cols,
        rows: snap.rows,
        state: snap.state,
        monitor: snap.monitor,
        workspace: snap.workspace,
        floating: snap.floating,
        position: snap.position,
        pixel_size: snap.pixel_size,
        desktop: snap.desktop,
    };
    check_window(&rec).ok().map(|()| rec)
}

/// Encodes `doc`, leaving out the windows longest out of focus until it
/// fits the record's bounds.
fn encode_fitting(doc: &mut Document) -> Result<Vec<u8>, Refusal> {
    let drop_oldest = |doc: &mut Document| {
        let oldest = doc
            .windows
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| w.order)
            .map(|(i, _)| i);
        if let Some(i) = oldest {
            doc.windows.remove(i);
        }
    };
    while doc.windows.len() > MAX_WINDOWS {
        drop_oldest(doc);
    }
    loop {
        match encode(doc) {
            Ok(bytes) => return Ok(bytes),
            Err(why) if doc.windows.is_empty() => return Err(why),
            Err(_) => drop_oldest(doc),
        }
    }
}

// ------------------------------------------------------------------- files

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
type Files = super::store::Claim;

/// The record's files exist on Linux, macOS and Windows only; elsewhere
/// there are never any.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[derive(Debug)]
enum Files {}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl Files {
    fn write(&self, _bytes: &[u8]) -> io::Result<()> {
        match *self {}
    }

    fn remove(self) -> io::Result<()> {
        match self {}
    }
}

// ---------------------------------------------------------------- recorder

struct Entry {
    id: WindowId,
    snap: WindowSnapshot,
    order: u64,
}

struct Draft {
    generation: u64,
    windows: Vec<DraftWindow>,
    adopted: Vec<InstanceId>,
    /// The owner chose Quit.
    quit: bool,
}

#[derive(Default)]
struct Core {
    /// The windows in opening order.
    entries: Vec<Entry>,
    focus_seq: u64,
    focused: Option<WindowId>,
    adopted: Vec<InstanceId>,
    /// When the write for the first mark is due.
    dirty_at: Option<Instant>,
    /// When the pass for input is due.
    input_at: Option<Instant>,
    /// The owner chose Quit: the record is kept as it is, with the mark.
    frozen: bool,
    /// The windows that closed since the application began to quit. They
    /// leave the record if the quit does not finish.
    closed: Vec<WindowId>,
    generation: u64,
    thread: bool,
    stop: bool,
}

impl Core {
    fn next_deadline(&self) -> Option<Instant> {
        match (self.dirty_at, self.input_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn draft(&mut self) -> Draft {
        self.generation += 1;
        Draft {
            generation: self.generation,
            windows: self
                .entries
                .iter()
                .map(|e| DraftWindow {
                    snap: e.snap.clone(),
                    order: e.order,
                    focused: self.focused == Some(e.id),
                })
                .collect(),
            adopted: self.adopted.clone(),
            quit: self.frozen,
        }
    }

    fn entry(&mut self, id: WindowId) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.id == id)
    }
}

#[derive(Default)]
struct Writer {
    files: Option<Files>,
    id: Option<InstanceId>,
    /// The bytes of the last write.
    last: Option<Vec<u8>>,
    last_ms: u64,
    generation: u64,
    writes: u64,
    failures: u64,
}

#[derive(Default)]
struct Inner {
    on: AtomicBool,
    /// Input was seen since the input timer last ran.
    input: AtomicBool,
    /// No thread: a test runs the passes itself.
    manual: bool,
    core: Mutex<Core>,
    wake: Condvar,
    writer: Mutex<Writer>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    /// Takes what is due at `now`, if anything, and runs the pass.
    fn run_due(&self, now: Instant, wall_ms: u64) -> io::Result<bool> {
        let draft = {
            let mut core = lock(&self.core);
            let dirty = core.dirty_at.is_some_and(|t| t <= now);
            let input = core.input_at.is_some_and(|t| t <= now);
            if !dirty && !input {
                return Ok(false);
            }
            if dirty {
                core.dirty_at = None;
            }
            if input {
                core.input_at = None;
                self.input.store(false, Ordering::Relaxed);
            }
            core.draft()
        };
        self.write(draft, wall_ms, false)
    }

    /// One pass: reads the folders, builds the record and writes it
    /// unless its bytes equal the last write. `Ok(true)`: a file was
    /// written.
    fn write(&self, draft: Draft, wall_ms: u64, force: bool) -> io::Result<bool> {
        let mut w = lock(&self.writer);
        let r = Self::write_locked(&mut w, draft, wall_ms, force);
        if r.is_err() {
            w.failures += 1;
        }
        r
    }

    fn write_locked(w: &mut Writer, draft: Draft, wall_ms: u64, force: bool) -> io::Result<bool> {
        // A pass that started earlier than one already written is stale.
        if draft.generation <= w.generation {
            return Ok(false);
        }
        let (Some(files), Some(id)) = (&w.files, w.id) else {
            return Ok(false);
        };
        let mut doc = Document {
            instance: id,
            written_ms: w.last_ms,
            adopted: draft.adopted,
            attempts: 0,
            windows: draft.windows.into_iter().filter_map(record_of).collect(),
            quit: draft.quit,
        };
        let invalid = |_| io::Error::new(io::ErrorKind::InvalidData, "not encodable");
        let bytes = encode_fitting(&mut doc).map_err(invalid)?;
        let unchanged = match &w.last {
            Some(last) => *last == bytes && wall_ms.saturating_sub(w.last_ms) < REFRESH_MS,
            // Nothing was written yet and there is nothing to say.
            None => doc.windows.is_empty() && doc.adopted.is_empty(),
        };
        if unchanged && !force {
            w.generation = draft.generation;
            return Ok(false);
        }
        doc.written_ms = wall_ms;
        let bytes = encode(&doc).map_err(invalid)?;
        files.write(&bytes)?;
        w.last = Some(bytes);
        w.last_ms = wall_ms;
        w.generation = draft.generation;
        w.writes += 1;
        Ok(true)
    }

    fn run(&self) {
        let mut core = lock(&self.core);
        loop {
            if core.stop {
                core.thread = false;
                return;
            }
            let now = Instant::now();
            match core.next_deadline() {
                None => core = self.wake.wait(core).unwrap_or_else(PoisonError::into_inner),
                Some(at) if at > now => {
                    core = self
                        .wake
                        .wait_timeout(core, at - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                Some(_) => {
                    drop(core);
                    // A failed write is counted; the next mark tries again.
                    let _ = self.run_due(now, now_ms());
                    core = lock(&self.core);
                }
            }
        }
    }
}

/// Records this process's windows. One per process, shared by its
/// windows; off until [`enable`](Self::enable) is called.
#[derive(Default)]
pub struct Recorder {
    inner: Arc<Inner>,
}

impl fmt::Debug for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorder")
            .field("on", &self.is_on())
            .finish_non_exhaustive()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let mut core = lock(&self.inner.core);
        core.stop = true;
        self.inner.wake.notify_all();
    }
}

impl Recorder {
    /// A recorder that is off.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A recorder with no thread of its own: the test runs each pass
    /// with [`run_due_at`](Self::run_due_at).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn manual() -> Self {
        Self {
            inner: Arc::new(Inner {
                manual: true,
                ..Inner::default()
            }),
        }
    }

    /// Whether a process started with these options may record at all: a
    /// process given its own configuration file, a setting on the command
    /// line, a start-up trace or a time to exit shows test or one-off
    /// windows and never records.
    #[must_use]
    pub fn may_record(opts: &LaunchOptions) -> bool {
        opts.config.is_none()
            && opts.overrides.is_empty()
            && opts.startup_trace.is_none()
            && opts.exit_after.is_none()
    }

    /// Whether recording is on. One atomic read: the windows ask before
    /// they build anything.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.inner.on.load(Ordering::Relaxed)
    }

    /// Turns recording on: makes the registry's folder under `state_dir`
    /// if needed, picks this process's id and takes its lock. Nothing is
    /// written until a window reports. The windows that are already open
    /// must each report once afterwards.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn enable(&self, state_dir: &Path) -> io::Result<()> {
        {
            let mut w = lock(&self.inner.writer);
            if w.files.is_none() {
                let store = super::store::Store::open(state_dir)?;
                let id = InstanceId::random()?;
                w.files = Some(store.claim(id)?);
                w.id = Some(id);
                w.last = None;
                w.last_ms = 0;
            }
        }
        let mut core = lock(&self.inner.core);
        core.frozen = false;
        core.closed.clear();
        core.stop = false;
        self.inner.on.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Turns recording on. This platform keeps no record: always fails.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn enable(&self, _state_dir: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Turns recording off and deletes this process's own two files.
    /// Records of other processes are not touched.
    pub fn disable(&self) -> io::Result<()> {
        self.inner.on.store(false, Ordering::Relaxed);
        self.inner.input.store(false, Ordering::Relaxed);
        {
            let mut core = lock(&self.inner.core);
            core.entries.clear();
            core.closed.clear();
            core.adopted.clear();
            core.focused = None;
            core.dirty_at = None;
            core.input_at = None;
        }
        let mut w = lock(&self.inner.writer);
        w.id = None;
        w.last = None;
        w.files.take().map_or(Ok(()), Files::remove)
    }

    /// Follows the user's setting: [`enable`](Self::enable) or
    /// [`disable`](Self::disable).
    pub fn set_recording(&self, recording: Recording, state_dir: &Path) -> io::Result<()> {
        match recording {
            Recording::On => self.enable(state_dir),
            Recording::Off if self.is_on() => self.disable(),
            Recording::Off => Ok(()),
        }
    }

    /// This process's id in the registry, while recording is on.
    #[must_use]
    pub fn instance_id(&self) -> Option<InstanceId> {
        lock(&self.inner.writer).id
    }

    /// How many writes failed since the start. The record is tried again
    /// at the next mark.
    #[must_use]
    pub fn write_failures(&self) -> u64 {
        lock(&self.inner.writer).failures
    }

    fn arm(&self, core: &mut Core) {
        if self.inner.manual {
            return;
        }
        if !core.thread {
            let inner = Arc::clone(&self.inner);
            core.thread = std::thread::Builder::new()
                .name("window-registry".into())
                .spawn(move || inner.run())
                .is_ok();
        }
        self.inner.wake.notify_all();
    }

    fn mark_dirty(&self, core: &mut Core) {
        if core.dirty_at.is_none() {
            core.dirty_at = Some(Instant::now() + DEBOUNCE);
            self.arm(core);
        }
    }

    /// A window reports itself: when it opened, and whenever its tabs,
    /// splits, size, state, place, kind or a pane's reported folder
    /// changed.
    pub fn window_changed(&self, id: WindowId, snap: WindowSnapshot, mark: Mark) {
        if !self.is_on() {
            return;
        }
        let mut core = lock(&self.inner.core);
        if core.frozen {
            return;
        }
        let dirty = match core.entry(id) {
            Some(e) => {
                let dirty = mark == Mark::Dirty || !shape_eq(&e.snap, &snap);
                e.snap = snap;
                dirty
            }
            None => {
                core.focus_seq += 1;
                let order = core.focus_seq;
                core.entries.push(Entry { id, snap, order });
                true
            }
        };
        if dirty {
            self.mark_dirty(&mut core);
        }
    }

    /// Whether the window's recorded size in cells differs from `cols` by
    /// `rows`. `false` for a window that never reported.
    #[must_use]
    pub fn cells_differ(&self, id: WindowId, cols: u16, rows: u16) -> bool {
        self.is_on()
            && lock(&self.inner.core)
                .entry(id)
                .is_some_and(|e| (e.snap.cols, e.snap.rows) != (cols, rows))
    }

    /// A window took the focus. Remembered for the next write; causes
    /// none.
    pub fn note_focus(&self, id: WindowId) {
        if !self.is_on() {
            return;
        }
        let mut core = lock(&self.inner.core);
        if core.frozen {
            return;
        }
        core.focus_seq += 1;
        let order = core.focus_seq;
        core.focused = Some(id);
        if let Some(e) = core.entry(id) {
            e.order = order;
        }
    }

    /// A pane of a plain window received input. The first one since the
    /// timer last ran arms it; the others cost one atomic swap.
    pub fn note_input(&self) {
        if !self.is_on() || self.inner.input.swap(true, Ordering::Relaxed) {
            return;
        }
        let mut core = lock(&self.inner.core);
        if core.frozen {
            return;
        }
        if core.input_at.is_none() {
            core.input_at = Some(Instant::now() + INPUT_TIMER);
            self.arm(&mut core);
        }
    }

    /// The user closed this window on its own, or detached it on its
    /// own: it leaves the record. Once the application is quitting the
    /// window stays in the record, unless the quit does not finish
    /// ([`quit_stopped`](Self::quit_stopped)).
    pub fn window_closed_by_user(&self, id: WindowId) {
        if !self.is_on() {
            return;
        }
        let mut core = lock(&self.inner.core);
        if core.frozen {
            if !core.closed.contains(&id) {
                core.closed.push(id);
            }
            return;
        }
        let before = core.entries.len();
        core.entries.retain(|e| e.id != id);
        if core.focused == Some(id) {
            core.focused = None;
        }
        if core.entries.len() != before {
            self.mark_dirty(&mut core);
        }
    }

    /// A plain window handed its programs to the session `name` of the
    /// local daemon: it is recorded as a window on that session from now
    /// on. While the application is quitting this is written at once, so
    /// that the next start attaches to the session.
    pub fn handed_over(&self, id: WindowId, name: &str) {
        if !self.is_on() {
            return;
        }
        let draft = {
            let mut core = lock(&self.inner.core);
            let Some(e) = core.entry(id) else { return };
            e.snap.kind = SnapshotKind::Session {
                name: name.to_owned(),
                read_only: false,
                independent: false,
            };
            if !core.frozen {
                self.mark_dirty(&mut core);
                return;
            }
            core.draft()
        };
        let _ = self.inner.write(draft, now_ms(), false);
    }

    /// The owner chose Quit: the windows open now are written at once,
    /// on the caller's thread and without waiting for [`DEBOUNCE`], with
    /// the mark of a quit, and stay in the record whatever closes after
    /// this call. Call it before any window is closed or handed over.
    /// Nothing else calls it: a signal or a lost display ends the process
    /// without running any code here, which leaves a record without the
    /// mark.
    pub fn quitting(&self) {
        if !self.is_on() {
            return;
        }
        let draft = {
            let mut core = lock(&self.inner.core);
            if core.frozen {
                return;
            }
            core.frozen = true;
            core.dirty_at = None;
            core.input_at = None;
            core.draft()
        };
        let _ = self.inner.write(draft, now_ms(), false);
    }

    /// A window stayed open although the application was quitting (its
    /// programs could not be moved, or its question was not answered):
    /// the quit is over and recording goes on. The windows that closed in
    /// between leave the record, as windows closed on their own do, and
    /// the record is written at once without the mark of a quit, so that
    /// a crash from now on reads as one. The window that stayed reports
    /// itself afterwards. Nothing happens unless
    /// [`quitting`](Self::quitting) was called before.
    pub fn quit_stopped(&self) {
        if !self.is_on() {
            return;
        }
        let draft = {
            let mut core = lock(&self.inner.core);
            if !core.frozen {
                return;
            }
            core.frozen = false;
            let closed = std::mem::take(&mut core.closed);
            core.entries.retain(|e| !closed.contains(&e.id));
            if core.focused.is_some_and(|id| closed.contains(&id)) {
                core.focused = None;
            }
            core.dirty_at = None;
            core.draft()
        };
        if self.inner.write(draft, now_ms(), false).is_err() {
            // The mark may still be on the disk: the next pass tries again.
            self.mark_dirty(&mut lock(&self.inner.core));
        }
    }

    /// The process is ending in order: what is due is written, the thread
    /// stops and the lock is let go. A record with no window left is
    /// deleted.
    pub fn shutdown(&self) {
        let was_on = self.inner.on.swap(false, Ordering::Relaxed);
        let draft = {
            let mut core = lock(&self.inner.core);
            core.stop = true;
            core.dirty_at = None;
            core.input_at = None;
            self.inner.wake.notify_all();
            (was_on && !core.frozen).then(|| core.draft())
        };
        let empty = draft
            .as_ref()
            .is_some_and(|d| d.windows.is_empty() && d.adopted.is_empty());
        if let Some(draft) = draft {
            let _ = self.inner.write(draft, now_ms(), false);
        }
        let mut w = lock(&self.inner.writer);
        w.id = None;
        w.last = None;
        if let Some(files) = w.files.take()
            && empty
        {
            let _ = files.remove();
        }
    }

    /// First step of bringing an older record back: this process's record
    /// is written, now, with `orphan` among the records it restored. Only
    /// after this returns `Ok` may the orphan's files be deleted.
    pub fn adopt(&self, orphan: InstanceId) -> io::Result<()> {
        if !self.is_on() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (draft, added) = {
            let mut core = lock(&self.inner.core);
            let added = !core.adopted.contains(&orphan);
            if added {
                if core.adopted.len() == MAX_ADOPTED {
                    return Err(io::Error::other("too many restored records"));
                }
                core.adopted.push(orphan);
            }
            (core.draft(), added)
        };
        let r = self.inner.write(draft, now_ms(), true);
        if r.is_err() && added {
            lock(&self.inner.core).adopted.retain(|a| *a != orphan);
        }
        r.map(|_| ())
    }

    /// Last step: the orphan's files are deleted, so this process's
    /// record need not name it any longer.
    pub fn adoption_done(&self, orphan: InstanceId) {
        if !self.is_on() {
            return;
        }
        let mut core = lock(&self.inner.core);
        let before = core.adopted.len();
        core.adopted.retain(|a| *a != orphan);
        if core.adopted.len() != before && !core.frozen {
            self.mark_dirty(&mut core);
        }
    }

    /// Runs what is due at `now` on the caller's thread. `Ok(true)`: a
    /// file was written.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn run_due_at(&self, now: Instant, wall_ms: u64) -> io::Result<bool> {
        self.inner.run_due(now, wall_ms)
    }

    /// When the next pass is due, if one is.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        lock(&self.inner.core).next_deadline()
    }

    /// Files written so far.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn writes(&self) -> u64 {
        lock(&self.inner.writer).writes
    }

    /// Whether the thread was ever started.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn has_thread(&self) -> bool {
        lock(&self.inner.core).thread
    }
}
