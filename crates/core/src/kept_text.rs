//! The kept text of plain windows (`restore.persist_scrollback`,
//! `docs/specs/window-restore.md` section 22): each pane's screen and
//! scrollback in a file of its own, so that a restored window shows them
//! above the new prompt.
//!
//! - Off is the state of a new store and the default of the setting. While
//!   off nothing is written, no thread runs and no file is opened, except
//!   that turning it off (or a start with it off) removes every file once.
//! - The files sit beside the window registry, never inside it: the folder
//!   `windows-text` of the state folder, one file per pane, named from the
//!   registry's id of the process and the pane's id. Nothing a program
//!   controls goes into a name.
//! - The format is the session daemon's saved scrollback
//!   (`session_proto::scrollback_file`). The text is not encrypted.
//! - A window reports its plain panes whenever it reports to the registry.
//!   A pane is saved when it changed: its window took its dirty mark
//!   ([`Pane::take_dirty`](crate::Pane::take_dirty)) since its last save.
//!   One thread does the snapshot (under the pane's own engine lock), the
//!   encoding, the compression and the write, at most one pane every
//!   [`SPREAD`] and each pane at most once every [`SAVE_INTERVAL`]. It
//!   sleeps while nothing changed.
//! - What is read back is untrusted: it is checked, bounded, and shown only
//!   as rows of text and SGR ([`crate::restore::restored_prefix`]).
//! - A restore reads its panes' files ahead on worker threads
//!   ([`Prefetch`]); the take uses a worker's rows while the same file is
//!   still at the name, and removes the file as before.
//!
//! The files exist on Linux, macOS and Windows only, and only in a build
//! with the feature `kept-text` (the GTK, macOS and Windows shells turn it
//! on): elsewhere [`AVAILABLE`] is `false` and every call returns at once.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crabitty_vt_core::Terminal;

use crate::layout::WindowId;
use crate::window_registry::{Document, InstanceId, WindowKind, WindowRecord};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod files;
mod prefetch;

pub use prefetch::{Prefetch, READY_MAX, WORKERS};

/// The folder's name under the state folder.
pub const FOLDER: &str = "windows-text";
/// A pane is saved at most this often.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(60);
/// Saves of different panes are at least this far apart (outside a quit).
pub const SPREAD: Duration = Duration::from_millis(500);
/// All files of the folder together, at most.
pub const MAX_TOTAL_BYTES: u64 = 128 << 20;
/// Files in the folder, at most.
pub const MAX_FILES: usize = 1024;
/// How long the end of the process waits for the saves a quit asked for.
pub const QUIT_WAIT: Duration = Duration::from_secs(3);
/// A file of a process whose record exists but does not name its pane yet
/// is kept this long (the record is written a moment after the file).
pub const YOUNG: Duration = Duration::from_secs(120);

/// Whether this build keeps text at all: Linux, macOS or Windows, with the
/// codec.
pub const AVAILABLE: bool = cfg!(any(target_os = "linux", target_os = "macos", windows))
    && cfg!(any(feature = "kept-text", all(test, target_os = "linux")));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A pane's "changed since its last save" flag. The pane holds it for its
/// whole life and sets it when its window takes its dirty mark; the store
/// clears it when it saves the pane.
pub struct ChangeMark {
    set: AtomicBool,
    store: Weak<Inner>,
}

impl fmt::Debug for ChangeMark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChangeMark")
            .field("set", &self.set.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ChangeMark {
    /// The pane changed. The first mark after a save wakes the store's
    /// thread; the others cost one atomic swap.
    pub fn mark(&self) {
        if !self.set.swap(true, Ordering::AcqRel)
            && let Some(inner) = self.store.upgrade()
        {
            inner.wake.notify_all();
        }
    }

    fn take(&self) -> bool {
        self.set.swap(false, Ordering::AcqRel)
    }

    fn is_set(&self) -> bool {
        self.set.load(Ordering::Acquire)
    }
}

/// One plain pane as its window reports it.
#[derive(Clone, Debug)]
pub struct KeptPane {
    /// The pane's id in the window's layout document.
    pub pane: u64,
    /// Its engine, not kept alive by the store.
    pub terminal: Weak<Mutex<Terminal>>,
    /// Its change flag ([`KeptText::mark`]).
    pub mark: Arc<ChangeMark>,
}

/// File work for the thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    /// Remove every file no record names.
    Sweep,
    /// Remove every file.
    RemoveAll,
    /// Remove every file of this process id.
    RemoveInstance(InstanceId),
    /// Remove one pane's file.
    Remove(InstanceId, u64),
}

struct Slot {
    window: WindowId,
    terminal: Weak<Mutex<Terminal>>,
    mark: Arc<ChangeMark>,
    saved_at: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// The state folder, once the setting was seen.
    state_dir: Option<PathBuf>,
    /// The setting was applied at least once (the start's clean-up ran).
    started: bool,
    /// The registry's id of this process, as the windows last reported.
    instance: Option<InstanceId>,
    /// Reported panes, by pane id.
    panes: BTreeMap<u64, Slot>,
    /// The application quits: reports and closes are ignored and every
    /// changed pane is saved at once.
    frozen: bool,
    /// Windows closed while frozen.
    closed: Vec<WindowId>,
    /// Engines held alive while frozen, so their panes can be saved after
    /// their windows closed.
    held: Vec<Arc<Mutex<Terminal>>>,
    /// Plain window records of a restore under way, with the id of the
    /// one record each came from (`None`: equal records in two records).
    sources: Vec<(WindowRecord, Option<InstanceId>)>,
    /// The kept text of the restore under way, read ahead.
    prefetch: Option<Prefetch>,
    jobs: VecDeque<Job>,
    /// A save is under way on the thread.
    saving: bool,
    /// A file job is under way on the thread.
    working: bool,
    /// The next save may start at this time (spreading).
    not_before: Option<Instant>,
    thread: bool,
    stop: bool,
}

#[derive(Default)]
struct Inner {
    on: AtomicBool,
    state: Mutex<State>,
    wake: Condvar,
}

/// The kept text of this process's plain windows. One per process; off
/// until [`set_on`](Self::set_on) turns it on.
#[derive(Default)]
pub struct KeptText {
    inner: Arc<Inner>,
}

impl fmt::Debug for KeptText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeptText")
            .field("on", &self.is_on())
            .finish_non_exhaustive()
    }
}

impl Drop for KeptText {
    fn drop(&mut self) {
        lock(&self.inner.state).stop = true;
        self.inner.wake.notify_all();
    }
}

impl KeptText {
    /// A store that is off.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether text is kept: the setting is on and this build can. One
    /// atomic read.
    #[must_use]
    pub fn is_on(&self) -> bool {
        AVAILABLE && self.inner.on.load(Ordering::Relaxed)
    }

    /// Applies the setting (`restore.persist_scrollback`) of a process that
    /// records its windows. The first call is the start's: with the
    /// setting off every file is removed, with it on every file no record
    /// names. Later calls act on a change only: off removes every file,
    /// on starts keeping (the windows report themselves afterwards). The
    /// file work runs on the store's thread, never here.
    pub fn set_on(&self, on: bool, state_dir: &Path) {
        if !AVAILABLE {
            return;
        }
        let was = self.inner.on.swap(on, Ordering::Relaxed);
        let mut st = lock(&self.inner.state);
        st.state_dir = Some(state_dir.to_path_buf());
        let first = !std::mem::replace(&mut st.started, true);
        if on && first {
            st.jobs.push_back(Job::Sweep);
        } else if !on && (first || was) {
            st.panes.clear();
            st.sources.clear();
            // Before the removal is queued: nothing read ahead is shown.
            st.prefetch = None;
            st.held.clear();
            st.jobs.clear();
            st.jobs.push_back(Job::RemoveAll);
        } else {
            return;
        }
        self.arm(&mut st);
    }

    /// A new change flag for a pane, set (a pane not yet saved is saved
    /// soon). The pane keeps it for its life.
    #[must_use]
    pub fn new_mark(&self) -> Arc<ChangeMark> {
        Arc::new(ChangeMark {
            set: AtomicBool::new(true),
            store: Arc::downgrade(&self.inner),
        })
    }

    /// A window reports its plain panes (none for a session window). Its
    /// earlier panes that are not in the list lose their files, unless
    /// another window reported them since (a moved tab). `instance` is
    /// the registry's id of this process now; when it changed, the files
    /// written under the old one go and every pane is saved again.
    pub fn window_panes(&self, window: WindowId, instance: InstanceId, panes: Vec<KeptPane>) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        if st.frozen {
            return;
        }
        if st.instance != Some(instance) {
            if let Some(old) = st.instance.replace(instance) {
                st.jobs.push_back(Job::RemoveInstance(old));
            }
            // Nothing is on disk under the new id yet: every pane is saved
            // again, without waiting for its interval.
            for s in st.panes.values_mut() {
                s.mark.set.store(true, Ordering::Release);
                s.saved_at = None;
            }
        }
        let gone: Vec<u64> = st
            .panes
            .iter()
            .filter(|(id, s)| s.window == window && !panes.iter().any(|p| p.pane == **id))
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            st.panes.remove(&id);
            st.jobs.push_back(Job::Remove(instance, id));
        }
        for p in panes {
            match st.panes.get_mut(&p.pane) {
                Some(s) => {
                    s.window = window;
                    s.terminal = p.terminal;
                    s.mark = p.mark;
                }
                None => {
                    st.panes.insert(
                        p.pane,
                        Slot {
                            window,
                            terminal: p.terminal,
                            mark: p.mark,
                            saved_at: None,
                        },
                    );
                }
            }
        }
        self.arm(&mut st);
    }

    /// A window was closed by hand, or handed its programs to a session:
    /// its panes' files go. While the application quits this waits for
    /// [`quit_stopped`](Self::quit_stopped).
    pub fn window_closed(&self, window: WindowId) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        if st.frozen {
            if !st.closed.contains(&window) {
                st.closed.push(window);
            }
            return;
        }
        if Self::drop_window(&mut st, window) {
            self.arm(&mut st);
        }
    }

    fn drop_window(st: &mut State, window: WindowId) -> bool {
        let Some(instance) = st.instance else {
            return false;
        };
        let gone: Vec<u64> = st
            .panes
            .iter()
            .filter(|(_, s)| s.window == window)
            .map(|(id, _)| *id)
            .collect();
        for id in &gone {
            st.panes.remove(id);
            st.jobs.push_back(Job::Remove(instance, *id));
        }
        !gone.is_empty()
    }

    /// The application quits: the panes reported now are kept as they
    /// are, every changed one is saved at once, and nothing reported or
    /// closed after this removes a file. Call it before any window closes;
    /// each window marks its own panes with output not yet taken first.
    pub fn quitting(&self) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        if st.frozen {
            return;
        }
        st.frozen = true;
        st.not_before = None;
        let held: Vec<_> = st
            .panes
            .values()
            .filter_map(|s| s.terminal.upgrade())
            .collect();
        st.held = held;
        self.arm(&mut st);
    }

    /// The application did not quit after all: the windows closed in
    /// between lose their files, as windows closed on their own do.
    pub fn quit_stopped(&self) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        if !st.frozen {
            return;
        }
        st.frozen = false;
        st.held.clear();
        for w in std::mem::take(&mut st.closed) {
            Self::drop_window(&mut st, w);
        }
        self.arm(&mut st);
    }

    /// This process stopped recording its windows (the setting, or a
    /// restore that records again at its end): its files go.
    pub fn recording_stopped(&self) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        st.panes.clear();
        st.held.clear();
        st.frozen = false;
        st.closed.clear();
        if let Some(old) = st.instance.take() {
            if let Some(p) = &st.prefetch {
                p.withdraw(old);
            }
            st.jobs.push_back(Job::RemoveInstance(old));
            self.arm(&mut st);
        }
    }

    /// A restore of `records` begins. `on` and `state_dir` are the
    /// setting and the state folder: this may come before the setting was
    /// applied (a window restored in place of the first one). A plain
    /// window record equal in two records gets no text. `prefetch`: the
    /// restore's kept text, read ahead ([`Prefetch::start`] with the same
    /// records); dropped when the setting is off or it reads another
    /// folder.
    pub fn restoring(
        &self,
        on: bool,
        state_dir: &Path,
        records: &[&Document],
        prefetch: Option<Prefetch>,
    ) {
        if !AVAILABLE {
            return;
        }
        self.inner.on.store(on, Ordering::Relaxed);
        let mut st = lock(&self.inner.state);
        st.state_dir = Some(state_dir.to_path_buf());
        st.sources.clear();
        st.prefetch = None;
        if !on {
            return;
        }
        st.sources = sources(records);
        st.prefetch = prefetch.filter(|p| p.state_dir() == state_dir);
    }

    /// The bytes to show above the prompt of pane `pane` of the restored
    /// window `record`: its kept rows and the dim line, or nothing. The
    /// file is removed whatever the outcome. A file that fails a check
    /// gives nothing and no message.
    ///
    /// When the restore's read-ahead holds the pane, its worker's rows are
    /// used (after a wait while the worker reads it) as long as the same
    /// file is still at the name; otherwise the file is read, checked and
    /// decoded here, on the caller's thread.
    #[must_use]
    pub fn take(&self, record: &WindowRecord, pane: u64) -> Vec<u8> {
        if !self.is_on() {
            return Vec::new();
        }
        let (instance, state_dir, ahead) = {
            let st = lock(&self.inner.state);
            match (source_of(&st.sources, record), st.state_dir.clone()) {
                (Some(i), Some(d)) => (i, d, st.prefetch.as_ref().map(Prefetch::shared)),
                _ => return Vec::new(),
            }
        };
        // Waited for without the store's lock.
        let claim = ahead.map_or(prefetch::Claim::NotHere, |a| a.claim((instance, pane)));
        // The setting may have been turned off meanwhile.
        if !self.is_on() {
            return Vec::new();
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let now = crate::window_registry::now_ms();
            match claim {
                prefetch::Claim::Ready(f) => {
                    files::take_fetched(&state_dir, instance, pane, now, f)
                }
                prefetch::Claim::NotHere => files::take(&state_dir, instance, pane, now),
                prefetch::Claim::Nothing => Vec::new(),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (instance, state_dir, pane, claim);
            Vec::new()
        }
    }

    /// Whether the restored plain window `record` has kept text for any of
    /// its panes: a file is there for it in the restore under way. Reads
    /// names only (no file is opened) and takes nothing. `false` while the
    /// setting is off, for a record of another kind and outside a restore.
    /// A plain window's record and one of a window that was a session
    /// only because new windows were kept running both have kept text.
    #[must_use]
    pub fn holds(&self, record: &WindowRecord) -> bool {
        if !self.is_on() {
            return false;
        }
        let (WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. }) =
            &record.kind
        else {
            return false;
        };
        let (instance, state_dir) = {
            let st = lock(&self.inner.state);
            match (source_of(&st.sources, record), st.state_dir.clone()) {
                (Some(i), Some(d)) => (i, d),
                _ => return false,
            }
        };
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            panes
                .iter()
                .any(|p| files::exists(&state_dir, instance, p.pane))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (instance, state_dir, panes);
            false
        }
    }

    /// The restore ended, or the records were forgotten: every file no
    /// record names goes.
    pub fn sweep(&self) {
        if !self.is_on() {
            return;
        }
        let mut st = lock(&self.inner.state);
        st.sources.clear();
        // Before the sweep is queued: nothing read ahead is shown after it.
        st.prefetch = None;
        st.jobs.push_back(Job::Sweep);
        self.arm(&mut st);
    }

    /// The process ends: after a quit, waits at most [`QUIT_WAIT`] for the
    /// changed panes to be saved; then the thread stops.
    pub fn shutdown(&self) {
        let deadline = Instant::now() + QUIT_WAIT;
        let mut st = lock(&self.inner.state);
        while st.thread && st.frozen && (st.saving || Self::due(&st, Instant::now()).is_some()) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            st = self
                .inner
                .wake
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        st.stop = true;
        st.held.clear();
        self.inner.wake.notify_all();
    }

    fn arm(&self, st: &mut State) {
        if !st.thread {
            let inner = Arc::clone(&self.inner);
            st.stop = false;
            st.thread = std::thread::Builder::new()
                .name("window-text".into())
                .spawn(move || run(&inner))
                .is_ok();
        }
        self.inner.wake.notify_all();
    }

    /// The pane to save at `now`: changed, and (outside a quit) not saved
    /// in the last [`SAVE_INTERVAL`]; the least recently saved first.
    fn due(st: &State, now: Instant) -> Option<u64> {
        st.panes
            .iter()
            .filter(|(_, s)| s.mark.is_set())
            .filter(|(_, s)| {
                st.frozen
                    || s.saved_at
                        .is_none_or(|t| now.duration_since(t) >= SAVE_INTERVAL)
            })
            .min_by_key(|(_, s)| s.saved_at)
            .map(|(id, _)| *id)
    }

    /// When a changed pane becomes due, if one is waiting.
    fn next_due(st: &State) -> Option<Instant> {
        st.panes
            .values()
            .filter(|s| s.mark.is_set())
            .filter_map(|s| s.saved_at.map(|t| t + SAVE_INTERVAL))
            .min()
    }

    /// The store's state, for tests.
    #[cfg(all(test, target_os = "linux"))]
    fn with_state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&lock(&self.inner.state))
    }

    /// The store's state, changed by a test.
    #[cfg(all(test, target_os = "linux"))]
    fn with_state_mut<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut lock(&self.inner.state))
    }
}

/// The plain window records of `records`, each with the id of the one
/// record it came from; `None` for a window equal in two records.
fn sources(records: &[&Document]) -> Vec<(WindowRecord, Option<InstanceId>)> {
    let mut out: Vec<(WindowRecord, Option<InstanceId>)> = Vec::new();
    for doc in records {
        for w in &doc.windows {
            if !matches!(
                w.kind,
                WindowKind::Plain { .. } | WindowKind::DefaultSession { .. }
            ) {
                continue;
            }
            match out.iter_mut().find(|(r, _)| r == w) {
                Some((_, from)) if *from != Some(doc.instance) => *from = None,
                Some(_) => {}
                None => out.push((w.clone(), Some(doc.instance))),
            }
        }
    }
    out
}

/// The id of the one record `record` came from, if there is one.
fn source_of(
    sources: &[(WindowRecord, Option<InstanceId>)],
    record: &WindowRecord,
) -> Option<InstanceId> {
    sources
        .iter()
        .find(|(r, _)| r == record)
        .and_then(|(_, from)| *from)
}

/// One pane's save, prepared under the lock.
struct Save {
    pane: u64,
    instance: InstanceId,
    state_dir: PathBuf,
    terminal: Arc<Mutex<Terminal>>,
}

/// The thread: file jobs first, then one changed pane at a time.
fn run(inner: &Inner) {
    let mut st = lock(&inner.state);
    loop {
        if st.stop {
            st.thread = false;
            inner.wake.notify_all();
            return;
        }
        if let Some(job) = st.jobs.pop_front() {
            let dir = st.state_dir.clone();
            let mine = st.instance;
            st.working = true;
            drop(st);
            if let Some(dir) = dir {
                run_job(&dir, job, mine);
            }
            st = lock(&inner.state);
            st.working = false;
            inner.wake.notify_all();
            continue;
        }
        let now = Instant::now();
        let spread_ok = st.frozen || st.not_before.is_none_or(|t| t <= now);
        let pick = if spread_ok {
            KeptText::due(&st, now)
        } else {
            None
        };
        if let Some(pane) = pick {
            let Some(save) = prepare(&mut st, pane) else {
                continue;
            };
            st.saving = true;
            drop(st);
            // A failed write is not retried until the pane changes again.
            let _ = save_one(&save);
            st = lock(&inner.state);
            st.saving = false;
            if let Some(s) = st.panes.get_mut(&pane) {
                s.saved_at = Some(Instant::now());
            }
            if !st.frozen {
                st.not_before = Some(Instant::now() + SPREAD);
            }
            inner.wake.notify_all();
            continue;
        }
        if !inner.on.load(Ordering::Relaxed) {
            st.thread = false;
            inner.wake.notify_all();
            return;
        }
        // A pane that is due waits only for the spreading; otherwise the
        // thread sleeps until a changed pane's interval ends, or until a
        // mark, a report or a job wakes it.
        let at = if KeptText::due(&st, now).is_some() {
            st.not_before
        } else {
            KeptText::next_due(&st)
        };
        st = match at {
            Some(at) if at > now => {
                inner
                    .wake
                    .wait_timeout(st, at - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            Some(_) => st,
            None => inner.wake.wait(st).unwrap_or_else(PoisonError::into_inner),
        };
    }
}

/// Takes what a save of `pane` needs and clears its flag (a change during
/// the save sets it again). `None`: nothing to save (the pane is gone and
/// not held, or no id or folder is known); its flag is cleared too.
fn prepare(st: &mut State, pane: u64) -> Option<Save> {
    let slot = st.panes.get_mut(&pane)?;
    slot.mark.take();
    let terminal = slot.terminal.upgrade();
    let (Some(terminal), Some(instance), Some(state_dir)) =
        (terminal, st.instance, st.state_dir.clone())
    else {
        slot.saved_at = Some(Instant::now());
        return None;
    };
    Some(Save {
        pane,
        instance,
        state_dir,
        terminal,
    })
}

/// Snapshot under the engine's lock, then encode, compress and write;
/// `true` when a file was written.
fn save_one(save: &Save) -> bool {
    let (state, params) = {
        let t = lock(&save.terminal);
        (
            t.save_state(&crabitty_vt_core::snapshot::SaveOptions {
                history_rows: Some(crate::restore::RESTORED_ROWS_MAX),
            }),
            t.engine_params(),
        )
    };
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        files::save(
            &save.state_dir,
            save.instance,
            save.pane,
            crate::window_registry::now_ms(),
            &state,
            &params,
        )
        .is_ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (&save.state_dir, save.instance, save.pane, state, params);
        false
    }
}

fn run_job(state_dir: &Path, job: Job, mine: Option<InstanceId>) {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let _ = match job {
            Job::Sweep => files::sweep(state_dir, mine),
            Job::RemoveAll => files::remove_all(state_dir),
            Job::RemoveInstance(id) => files::remove_instance(state_dir, id),
            Job::Remove(id, pane) => files::remove_one(state_dir, id, pane),
        };
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (state_dir, job, mine);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
