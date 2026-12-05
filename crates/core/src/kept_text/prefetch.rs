//! The kept text of a restore, read ahead: worker threads do the read,
//! the decode and the rows of each pane's file while the main thread
//! builds the windows, so that [`KeptText::take`](super::KeptText::take)
//! waits at most for the one pane it asks for.
//!
//! - The workers do exactly what the take did on the main thread (the
//!   same functions: no second reader with other checks) and never remove
//!   a file; the take still does that.
//! - A pane is queued, held by a worker, or done. A take waits only for a
//!   pane a worker holds; a queued pane is taken out of the queue and read
//!   by the take itself. A worker ends the pane it holds by finishing it
//!   or, when it panics, through a guard that marks the pane lost: no take
//!   waits for ever.
//! - The threads are detached. They hold only the shared state below and
//!   end when the queue is empty or the read-ahead is dropped.
//! - Results not yet taken hold at most [`READY_MAX`] bytes (one pane
//!   more at most): a worker waits for room before it starts a pane.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use super::{AVAILABLE, InstanceId, lock, source_of, sources};
use crate::window_registry::{Document, WindowKind, WindowRecord};

/// Worker threads of one read-ahead, at most.
pub const WORKERS: usize = 4;
/// Bytes of rows read ahead and not yet taken, at most (a worker that
/// finds this much waiting starts no new pane).
pub const READY_MAX: usize = 64 << 20;
/// The workers' name.
const THREAD_NAME: &str = "window-text-read";

/// A pane's file: the record id that wrote it and the old pane id.
pub(super) type Key = (InstanceId, u64);

/// What a worker found for one pane.
#[derive(Debug, Default)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(super) enum Fetched {
    /// The file was read: its identity, and the rows to show (empty when
    /// it did not decode).
    Read { ident: Ident, text: Vec<u8> },
    /// Nothing to show: the file was missing or refused, or the worker
    /// panicked.
    #[default]
    Nothing,
}

impl Fetched {
    fn len(&self) -> usize {
        match self {
            Self::Read { text, .. } => text.len(),
            Self::Nothing => 0,
        }
    }
}

/// The identity of a file as it was read: a take uses the worker's rows
/// only while the same file is at the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(super) struct Ident {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

enum Entry {
    /// In the queue; no worker has it.
    Queued,
    /// A worker reads it.
    Working,
    /// Read, not taken yet.
    Ready(Fetched),
    /// Withdrawn: a take gives nothing, a worker's result is thrown away.
    Withdrawn,
}

#[derive(Default)]
struct FetchState {
    entries: BTreeMap<Key, Entry>,
    queue: VecDeque<Key>,
    /// Bytes of the results not yet taken.
    ready_bytes: usize,
    /// A worker starts no pane while `ready_bytes` is this or more.
    room: usize,
    /// The read-ahead was dropped.
    cancelled: bool,
    /// Takes waiting for a worker now, for tests.
    #[cfg(all(test, target_os = "linux"))]
    waiting: usize,
}

#[derive(Default)]
pub(super) struct Shared {
    state: Mutex<FetchState>,
    cond: Condvar,
}

/// What a take finds for its pane.
#[derive(Debug)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(super) enum Claim {
    /// The worker's result.
    Ready(Fetched),
    /// The read-ahead does not hold the pane (any more): the take reads
    /// the file itself.
    NotHere,
    /// The read-ahead was dropped or the pane withdrawn: nothing.
    Nothing,
}

/// Reads one pane's file without removing it.
pub(super) type Fetcher = fn(&Path, Key) -> Fetched;

/// The kept text of a restore's panes, read ahead on worker threads
/// (section 25 of the window-restore spec). Dropping it stops the
/// workers and drops their results.
pub struct Prefetch {
    shared: Arc<Shared>,
    state_dir: PathBuf,
}

impl fmt::Debug for Prefetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prefetch")
            .field("panes", &lock(&self.shared.state).entries.len())
            .finish_non_exhaustive()
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        lock(&self.shared.state).cancelled = true;
        self.shared.cond.notify_all();
    }
}

impl Prefetch {
    /// Starts reading the kept text of every pane of every plain window of
    /// `windows`, from the files of the records `records` (a window equal
    /// in two records gets nothing, as in
    /// [`KeptText::restoring`](super::KeptText::restoring)). Nothing, and
    /// no thread, when `on` is false, in a build without kept text, when
    /// no pane has a file, or when no thread can be started.
    #[must_use]
    pub fn start(
        on: bool,
        state_dir: &Path,
        records: &[&Document],
        windows: &[WindowRecord],
    ) -> Option<Self> {
        if !AVAILABLE || !on {
            return None;
        }
        let keys: Vec<Key> = keys(records, windows)
            .into_iter()
            .filter(|(i, p)| exists(state_dir, *i, *p))
            .collect();
        Self::spawn(state_dir, keys, fetch, READY_MAX)
    }

    /// The panes of plain windows of `windows`, with their source record's
    /// id, in order, once each.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn keys_of(records: &[&Document], windows: &[WindowRecord]) -> Vec<Key> {
        keys(records, windows)
    }

    /// Starts workers that read `keys` with `fetcher`, holding at most
    /// `room` bytes of results not yet taken (one pane more at most).
    pub(super) fn spawn(
        state_dir: &Path,
        keys: Vec<Key>,
        fetcher: Fetcher,
        room: usize,
    ) -> Option<Self> {
        if keys.is_empty() {
            return None;
        }
        let shared = Arc::new(Shared::default());
        {
            let mut st = lock(&shared.state);
            for k in &keys {
                st.entries.insert(*k, Entry::Queued);
            }
            st.queue = keys.iter().copied().collect();
            st.room = room;
        }
        let mut started = 0;
        for _ in 0..WORKERS.min(keys.len()) {
            let shared = Arc::clone(&shared);
            let dir = state_dir.to_path_buf();
            let spawned = std::thread::Builder::new()
                .name(THREAD_NAME.into())
                .spawn(move || work(&shared, &dir, fetcher));
            if spawned.is_ok() {
                started += 1;
            }
        }
        if started == 0 {
            return None;
        }
        Some(Self {
            shared,
            state_dir: state_dir.to_path_buf(),
        })
    }

    /// The state folder the files are read from.
    pub(super) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The shared state, for a take that waits without the store's lock.
    pub(super) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Withdraws every pane of record id `instance`: a take of one gives
    /// nothing and a worker's result for one is thrown away.
    pub(super) fn withdraw(&self, instance: InstanceId) {
        let mut st = lock(&self.shared.state);
        let st = &mut *st;
        st.queue.retain(|(i, _)| *i != instance);
        let mut freed = 0;
        for ((i, _), e) in &mut st.entries {
            if *i == instance {
                if let Entry::Ready(f) = e {
                    freed += f.len();
                }
                *e = Entry::Withdrawn;
            }
        }
        st.ready_bytes = st.ready_bytes.saturating_sub(freed);
        self.shared.cond.notify_all();
    }

    /// Whether the read-ahead holds no pane in the queue or with a worker
    /// any more, for tests.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn idle(&self) -> bool {
        let (queued, working, _) = self.counts();
        queued == 0 && working == 0
    }

    /// The panes queued, held by a worker, and read but not taken, for
    /// tests.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn counts(&self) -> (usize, usize, usize) {
        let st = lock(&self.shared.state);
        let count = |f: fn(&Entry) -> bool| st.entries.values().filter(|e| f(e)).count();
        (
            count(|e| matches!(e, Entry::Queued)),
            count(|e| matches!(e, Entry::Working)),
            count(|e| matches!(e, Entry::Ready(_))),
        )
    }
}

impl Shared {
    /// Takes the result for `key`: waits while a worker holds it.
    pub(super) fn claim(&self, key: Key) -> Claim {
        let mut st = lock(&self.state);
        loop {
            if st.cancelled {
                return Claim::Nothing;
            }
            match st.entries.remove(&key) {
                None => return Claim::NotHere,
                Some(Entry::Withdrawn) => {
                    // Stays withdrawn for a second take too.
                    st.entries.insert(key, Entry::Withdrawn);
                    return Claim::Nothing;
                }
                Some(Entry::Queued) => {
                    // No worker reached it: the take reads it itself, at
                    // once, rather than wait behind other panes.
                    st.queue.retain(|k| *k != key);
                    return Claim::NotHere;
                }
                Some(Entry::Working) => {
                    st.entries.insert(key, Entry::Working);
                    #[cfg(all(test, target_os = "linux"))]
                    {
                        st.waiting += 1;
                    }
                    st = self.cond.wait(st).unwrap_or_else(PoisonError::into_inner);
                    #[cfg(all(test, target_os = "linux"))]
                    {
                        st.waiting -= 1;
                    }
                }
                Some(Entry::Ready(f)) => {
                    st.ready_bytes = st.ready_bytes.saturating_sub(f.len());
                    drop(st);
                    // Room for a worker that waits for it.
                    self.cond.notify_all();
                    return Claim::Ready(f);
                }
            }
        }
    }

    /// How many takes wait for a worker now, for tests. The count is
    /// raised under the lock the wait releases: a take counted here is
    /// waiting, or woken and about to look again.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn waiting(&self) -> usize {
        lock(&self.state).waiting
    }

    /// The next pane for a worker; `None`: the worker ends.
    fn next(&self) -> Option<Key> {
        let mut st = lock(&self.state);
        loop {
            if st.cancelled || st.queue.is_empty() {
                return None;
            }
            if st.ready_bytes < st.room {
                let key = st.queue.pop_front()?;
                st.entries.insert(key, Entry::Working);
                return Some(key);
            }
            st = self.cond.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// A worker is done with `key`. A pane withdrawn or a read-ahead
    /// dropped meanwhile throws the result away.
    fn done(&self, key: Key, fetched: Fetched) {
        let mut guard = lock(&self.state);
        let st = &mut *guard;
        if !st.cancelled
            && let Some(e) = st.entries.get_mut(&key)
            && matches!(e, Entry::Working)
        {
            let len = fetched.len();
            *e = Entry::Ready(fetched);
            st.ready_bytes = st.ready_bytes.saturating_add(len);
        }
        drop(guard);
        self.cond.notify_all();
    }
}

/// Marks the worker's pane lost if the worker unwinds before it is done.
struct Holding<'a> {
    shared: &'a Shared,
    key: Key,
    done: bool,
}

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.shared.done(self.key, Fetched::Nothing);
        }
    }
}

fn work(shared: &Shared, state_dir: &Path, fetcher: Fetcher) {
    while let Some(key) = shared.next() {
        let mut holding = Holding {
            shared,
            key,
            done: false,
        };
        let fetched = fetcher(state_dir, key);
        holding.done = true;
        shared.done(key, fetched);
    }
}

/// The panes of the plain windows of `windows` whose window has one source
/// record, in order, once each.
fn keys(records: &[&Document], windows: &[WindowRecord]) -> Vec<Key> {
    let sources = sources(records);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for w in windows {
        let (WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. }) = &w.kind
        else {
            continue;
        };
        let Some(instance) = source_of(&sources, w) else {
            continue;
        };
        for p in panes {
            if seen.insert((instance, p.pane)) {
                out.push((instance, p.pane));
            }
        }
    }
    out
}

/// Whether a pane's file is there (one `lstat`, no read).
fn exists(state_dir: &Path, instance: InstanceId, pane: u64) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        super::files::exists(state_dir, instance, pane)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (state_dir, instance, pane);
        false
    }
}

/// The workers' read: the take's read, decode and rows, no removal.
fn fetch(state_dir: &Path, (instance, pane): Key) -> Fetched {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        super::files::fetch(state_dir, instance, pane, crate::window_registry::now_ms())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (state_dir, instance, pane);
        Fetched::Nothing
    }
}
