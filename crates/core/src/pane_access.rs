//! The core's [`PaneAccess`] (`docs/specs/plugins.md` sections 6.4, 9.2):
//! what plugin threads may know about panes and read from them.
//!
//! - [`PaneAccess::panes`] reads a snapshot the UI thread publishes when a
//!   window's panes, titles, directories, sizes or focus change (an `Arc`
//!   swap per window), so plugin threads never touch a `TerminalWindow`.
//!   The foreground program's name is looked up on the calling (plugin)
//!   thread.
//! - [`PaneAccess::read_rows`] takes the pane's terminal lock in the same
//!   bounded batches as search (daily-driver spec 5.2: at most
//!   [`BATCH_ROWS`](crate::search::BATCH_ROWS) rows and
//!   [`BATCH_CELLS`](crate::search::BATCH_CELLS) cells per hold), at most
//!   [`MAX_READ_ROWS`] rows and [`MAX_READ_BYTES`] per call.
//! - [`PaneAccess::subscribe_output`], [`PaneAccess::record_output`] and
//!   [`PaneAccess::capture_output`] switch the pane's IO-thread taps
//!   (`crate::tap`); capture refuses a session window's panes.
//!
//! Every text a plugin receives here is program output: untrusted, passed
//! as data.
//!
//! **Session panes** (remote-sessions spec 10.1, 16.2). A session window's
//! panes are mirrors (`Pane::from_source` over the link's remote source):
//! the same terminal and taps as a local pane, fed by the link's thread
//! instead of a PTY reader, so `read_rows`, output lines and recording
//! read the mirror exactly as they read a local engine (rows the mirror
//! does not hold are not fetched for a plugin). The registry also keeps:
//! - the **sessions** the process's windows show ([`PaneAccess::sessions`]:
//!   one per session window, its id the window's id, its host the daemon's
//!   label, its panes in tab order with parked panes last), from which the
//!   plugin host derives `pane-info2`'s `session` and `host`;
//! - the **routes of plugin channels** a GUI plugin opened into a session
//!   (spec 6.12): which window's link carries each, so requests drained by
//!   any window reach the window holding the link ([`PaneRegistry::route_remote`]).
//!
//! Recording ([`PaneAccess::record_output`]) wraps the plugin's sink so
//! that a size change of the recorded engine is reported with
//! [`RecordSink::resized`] before the first bytes parsed at the new size
//! (asciicast `r` events in order with the output; a resize followed by no
//! output is reported with the next output).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::RowId;

use crate::Waker;
use crate::layout::{PaneId, WindowId};
use crate::plugins::windows::WindowSnapshot;
use crate::plugins::{
    OutputSink, PaneAccess, PaneAccessError, PaneSnapshot, RecordSink, RemoteRequest,
    SessionSnapshot, clip_to,
};
use crate::session::ChannelId;
use crate::tap::Tap;

/// Most remote requests waiting for one window (our choice, as the
/// window's plugin request inbox); further channel data is dropped and
/// counted, opens and closes are always kept.
pub const MAX_REMOTE_INBOX: usize = 1024;

/// Most rows one [`PaneAccess::read_rows`] call reads (spec 6.4).
pub const MAX_READ_ROWS: u32 = 1000;
/// Most bytes one call returns (spec 6.4).
pub const MAX_READ_BYTES: usize = 1 << 20;

/// What the registry keeps of a pane for plugin threads.
#[derive(Clone)]
pub(crate) struct PaneHandle {
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) tap: Arc<Tap>,
    pub(crate) pid: Option<u32>,
}

/// The panes of every window of the process, as plugin threads see them.
#[derive(Default)]
pub struct PaneRegistry {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    windows: HashMap<WindowId, Arc<Vec<PaneSnapshot>>>,
    handles: HashMap<PaneId, (WindowId, PaneHandle)>,
    /// Session windows: what plugins see of their sessions.
    sessions: HashMap<WindowId, SessionEntry>,
    /// Session windows: where their panes run in the service
    /// (`sessions3.pane-place`).
    places: HashMap<WindowId, WindowPlace>,
    /// Recordings plugins asked for, by pane (the sink before its size
    /// wrapper), so a recording follows the pane when its engine is
    /// replaced.
    records: HashMap<PaneId, Arc<dyn RecordSink>>,
    /// What plugins see of each window (plugin API 1.2).
    shown: HashMap<WindowId, WindowSnapshot>,
    /// Windows' wakers (a window is woken for remote requests filed for it).
    wakers: HashMap<WindowId, Arc<dyn Waker>>,
    remote: Remote,
}

/// A session window as plugins see it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionEntry {
    snapshot: SessionSnapshot,
    read_only: bool,
}

/// Where a session window's panes run, as the window published it.
#[derive(Clone)]
pub(crate) struct WindowPlace {
    /// The link's resolver of the service's ids; `None`: it cannot tell.
    pub(crate) ids: Option<Arc<dyn crate::plugins::ServicePlace>>,
    /// The session mirrors tmux.
    pub(crate) tmux: bool,
}

/// Remote requests waiting for their windows, and channel routes.
#[derive(Default)]
struct Remote {
    /// The plugin host's epoch the routes belong to: a new host starts
    /// with new channel ids.
    epoch: u64,
    inbox: HashMap<WindowId, VecDeque<RemoteRequest>>,
    chans: HashMap<u64, ChanRoute>,
    /// Channel messages dropped (read-only attachment, unknown or not yet
    /// open channel, oversize, full inbox).
    dropped: u64,
}

/// A plugin channel a GUI plugin opened into a session (spec 6.12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChanRoute {
    /// The session window whose link carries it.
    pub(crate) window: WindowId,
    /// The link's id for it, once the link took the open.
    pub(crate) link: Option<ChannelId>,
    /// The daemon accepted it.
    pub(crate) opened: bool,
    /// The daemon plugin serving it.
    pub(crate) plugin: String,
    /// Its declared name.
    pub(crate) name: String,
}

/// What [`PaneRegistry::route_remote`] found.
#[derive(Default)]
pub(crate) struct Routed {
    /// The caller's own requests (when it asked for them), oldest first.
    pub(crate) mine: Vec<RemoteRequest>,
    /// Channels refused at once (no such session): the host is told
    /// they closed.
    pub(crate) refused: Vec<u64>,
    /// Requests were filed for the caller and left in its inbox.
    pub(crate) left_for_me: bool,
}

impl std::fmt::Debug for PaneRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let i = self.lock();
        f.debug_struct("PaneRegistry")
            .field("windows", &i.windows.len())
            .field("panes", &i.handles.len())
            .field("sessions", &i.sessions.len())
            .field("channels", &i.remote.chans.len())
            .finish()
    }
}

impl PaneRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The UI thread publishes one window's panes (its whole set: panes
    /// missing from `panes` are gone, and their taps end).
    pub(crate) fn publish(
        &self,
        window: WindowId,
        snapshot: Vec<PaneSnapshot>,
        handles: Vec<(PaneId, PaneHandle)>,
    ) {
        // Subscriptions of a pane whose engine was replaced move to the
        // new one (a session pane's mirror replacing its placeholder).
        let mut moved = Vec::new();
        let gone: Vec<Arc<Tap>> = {
            let mut i = self.lock();
            for (p, h) in &handles {
                if let Some((_, old)) = i.handles.get(p)
                    && !Arc::ptr_eq(&old.tap, &h.tap)
                {
                    moved.push((*p, old.tap.clone(), h.clone(), i.records.get(p).cloned()));
                }
            }
            let keep: std::collections::HashSet<PaneId> = handles.iter().map(|(p, _)| *p).collect();
            let gone_ids: Vec<PaneId> = i
                .handles
                .iter()
                .filter(|(p, (w, _))| *w == window && !keep.contains(p))
                .map(|(p, _)| *p)
                .collect();
            let gone = gone_ids
                .iter()
                .filter_map(|p| i.handles.remove(p).map(|(_, h)| h.tap))
                .collect();
            for (p, h) in handles {
                i.handles.insert(p, (window, h));
            }
            i.windows.insert(window, Arc::new(snapshot));
            for p in &gone_ids {
                i.records.remove(p);
            }
            gone
        };
        for t in gone {
            t.close();
        }
        for (pane, old, new, record) in moved {
            let taken = old.take_over();
            if taken.lines.is_some() || taken.core_lines.is_some() {
                let t = new
                    .terminal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if taken.lines.is_some() {
                    new.tap.set_lines(pane, taken.lines, &t);
                }
                if taken.core_lines.is_some() {
                    new.tap.set_core_lines(pane, taken.core_lines, &t);
                }
            }
            if taken.recording
                && let Some(r) = record
            {
                let sink = SizedRecord::wrap(r, new.terminal.clone());
                new.tap.continue_record(pane, sink, taken.offset);
            }
        }
    }

    /// A window closed: its panes are gone, and with them its session, its
    /// waiting remote requests and its channel routes (the window told the
    /// host about its channels before, `TerminalWindow::plugins_shutdown`).
    pub(crate) fn remove_window(&self, window: WindowId) {
        self.publish(window, Vec::new(), Vec::new());
        let mut i = self.lock();
        i.windows.remove(&window);
        i.sessions.remove(&window);
        i.places.remove(&window);
        i.shown.remove(&window);
        i.wakers.remove(&window);
        i.remote.inbox.remove(&window);
        i.remote.chans.retain(|_, r| r.window != window);
    }

    /// A window publishes what plugins see of it. Answers what changed
    /// since it last did.
    pub(crate) fn publish_window(&self, snapshot: WindowSnapshot) -> WindowChange {
        let mut i = self.lock();
        let change = match i.shown.get(&snapshot.id) {
            None => WindowChange::New,
            Some(old) if *old == snapshot => return WindowChange::Same,
            Some(old) => {
                let focus = snapshot.focused && !old.focused;
                let mut rest = old.clone();
                rest.focused = snapshot.focused;
                match (rest == snapshot, focus) {
                    (true, true) => WindowChange::Focused,
                    (false, true) => WindowChange::ChangedAndFocused,
                    _ => WindowChange::Changed,
                }
            }
        };
        i.shown.insert(snapshot.id, snapshot);
        change
    }

    /// The window's waker, so requests filed for it by another window's
    /// drain wake it.
    pub(crate) fn set_waker(&self, window: WindowId, waker: Arc<dyn Waker>) {
        self.lock().wakers.insert(window, waker);
    }

    /// A session window publishes what plugins see of its session (`None`:
    /// it is no session window, or no longer). Returns whether anything
    /// changed.
    pub(crate) fn publish_session(
        &self,
        window: WindowId,
        session: Option<(SessionSnapshot, bool)>,
    ) -> bool {
        let mut i = self.lock();
        match session {
            Some((snapshot, read_only)) => {
                let e = SessionEntry {
                    snapshot,
                    read_only,
                };
                i.sessions.insert(window, e.clone()) != Some(e)
            }
            None => i.sessions.remove(&window).is_some(),
        }
    }

    /// A session window publishes where its panes run (`None`: it is no
    /// session window, or no longer).
    pub(crate) fn publish_place(&self, window: WindowId, place: Option<WindowPlace>) {
        let mut i = self.lock();
        match place {
            Some(p) => {
                i.places.insert(window, p);
            }
            None => {
                i.places.remove(&window);
            }
        }
    }

    /// Whether `pane` is a pane of a session window.
    pub fn is_session_pane(&self, pane: PaneId) -> bool {
        let i = self.lock();
        i.handles
            .get(&pane)
            .is_some_and(|(w, _)| i.sessions.contains_key(w))
    }

    // ------------------------------------------------- remote requests

    /// Files the requests the host returned (`take_remote_requests`) under
    /// the window each is for, wakes the other windows that got some, and
    /// with `take_mine` hands `me` its own. `OpenRemoteChannel` goes to the
    /// session window whose session it names (a session id is its window's
    /// id) and starts that channel's route; channel data and closes follow
    /// their channel's route; a channel naming no session is refused at
    /// once; anything else (`Emit`, and `ChannelOpened`, which only a
    /// daemon's host sends) is not for a window and is dropped here.
    pub(crate) fn route_remote(
        &self,
        epoch: u64,
        drained: Vec<RemoteRequest>,
        me: WindowId,
        take_mine: bool,
    ) -> Routed {
        let mut out = Routed::default();
        let mut wake: Vec<Arc<dyn Waker>> = Vec::new();
        {
            let mut i = self.lock();
            let i = &mut *i;
            if i.remote.epoch != epoch {
                // Another host: the old one's channel ids mean nothing now.
                i.remote.epoch = epoch;
                i.remote.chans.clear();
                i.remote.inbox.clear();
            }
            let mut targets = Vec::new();
            for r in drained {
                let target = match &r {
                    RemoteRequest::OpenRemoteChannel {
                        chan,
                        session,
                        plugin,
                        name,
                        ..
                    } => {
                        let w = WindowId(*session);
                        if !i.sessions.contains_key(&w) || i.remote.chans.contains_key(chan) {
                            out.refused.push(*chan);
                            continue;
                        }
                        i.remote.chans.insert(
                            *chan,
                            ChanRoute {
                                window: w,
                                link: None,
                                opened: false,
                                plugin: plugin.clone(),
                                name: name.clone(),
                            },
                        );
                        w
                    }
                    RemoteRequest::ChannelData { chan, .. }
                    | RemoteRequest::ChannelClosed { chan, .. } => match i.remote.chans.get(chan) {
                        Some(route) => route.window,
                        None => {
                            if matches!(r, RemoteRequest::ChannelData { .. }) {
                                i.remote.dropped += 1;
                            }
                            continue;
                        }
                    },
                    RemoteRequest::ChannelOpened { .. }
                    | RemoteRequest::OpenHostChannel { .. }
                    | RemoteRequest::Emit { .. } => continue,
                };
                let inbox = i.remote.inbox.entry(target).or_default();
                if inbox.len() >= MAX_REMOTE_INBOX && matches!(r, RemoteRequest::ChannelData { .. })
                {
                    i.remote.dropped += 1;
                    continue;
                }
                inbox.push_back(r);
                targets.push(target);
            }
            for t in targets {
                if t == me {
                    out.left_for_me = true;
                } else if let Some(w) = i.wakers.get(&t)
                    && !wake.iter().any(|x| Arc::ptr_eq(x, w))
                {
                    wake.push(w.clone());
                }
            }
            if take_mine {
                out.mine = i
                    .remote
                    .inbox
                    .remove(&me)
                    .map(Vec::from)
                    .unwrap_or_default();
                out.left_for_me = false;
            }
        }
        for w in wake {
            w.wake();
        }
        out
    }

    /// The route of a channel.
    pub(crate) fn chan_route(&self, chan: u64) -> Option<ChanRoute> {
        self.lock().remote.chans.get(&chan).cloned()
    }

    /// The link took the open of `chan` as `link`.
    pub(crate) fn set_chan_link(&self, chan: u64, link: ChannelId) {
        if let Some(r) = self.lock().remote.chans.get_mut(&chan) {
            r.link = Some(link);
        }
    }

    /// The host's channel for `window`'s link channel `link`.
    pub(crate) fn chan_of_link(&self, window: WindowId, link: ChannelId) -> Option<u64> {
        self.lock()
            .remote
            .chans
            .iter()
            .find(|(_, r)| r.window == window && r.link == Some(link))
            .map(|(c, _)| *c)
    }

    /// The daemon accepted `chan`.
    pub(crate) fn chan_opened(&self, chan: u64) -> Option<ChanRoute> {
        let mut i = self.lock();
        let r = i.remote.chans.get_mut(&chan)?;
        r.opened = true;
        Some(r.clone())
    }

    /// Forgets a channel's route.
    pub(crate) fn remove_chan(&self, chan: u64) -> Option<ChanRoute> {
        self.lock().remote.chans.remove(&chan)
    }

    /// Forgets every channel of `window` (its session ended or the window
    /// closes), and its waiting requests; returns the channels.
    pub(crate) fn take_window_chans(&self, window: WindowId) -> Vec<u64> {
        let mut i = self.lock();
        i.remote.inbox.remove(&window);
        let chans: Vec<u64> = i
            .remote
            .chans
            .iter()
            .filter(|(_, r)| r.window == window)
            .map(|(c, _)| *c)
            .collect();
        for c in &chans {
            i.remote.chans.remove(c);
        }
        chans
    }

    /// Counts a channel message dropped.
    pub(crate) fn channel_dropped(&self) {
        self.lock().remote.dropped += 1;
    }

    /// Channel messages dropped so far (read-only attachment, unknown or
    /// unopened channel, oversize, full inbox).
    pub fn channel_messages_dropped(&self) -> u64 {
        self.lock().remote.dropped
    }

    /// The window a pane belongs to now.
    pub(crate) fn window_of(&self, pane: PaneId) -> Option<WindowId> {
        self.lock().handles.get(&pane).map(|(w, _)| *w)
    }

    fn handle(&self, pane: PaneId) -> Option<PaneHandle> {
        self.lock().handles.get(&pane).map(|(_, h)| h.clone())
    }
}

/// What [`PaneRegistry::publish_window`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowChange {
    /// Nothing changed.
    Same,
    /// The window was not known.
    New,
    /// Something changed.
    Changed,
    /// Only the focus came.
    Focused,
    /// Something changed and the focus came.
    ChangedAndFocused,
}

impl PaneAccess for PaneRegistry {
    fn windows(&self) -> Vec<WindowSnapshot> {
        let mut out: Vec<WindowSnapshot> = self.lock().shown.values().cloned().collect();
        out.sort_by_key(|w| w.id);
        out
    }

    fn panes(&self) -> Vec<PaneSnapshot> {
        let (lists, pids) = {
            let i = self.lock();
            let lists: Vec<Arc<Vec<PaneSnapshot>>> = i.windows.values().cloned().collect();
            let pids: HashMap<PaneId, Option<u32>> =
                i.handles.iter().map(|(p, (_, h))| (*p, h.pid)).collect();
            (lists, pids)
        };
        let mut out: Vec<PaneSnapshot> = lists.iter().flat_map(|l| l.iter().cloned()).collect();
        out.sort_by_key(|p| (p.window, p.pane));
        for p in &mut out {
            if p.foreground.is_none()
                && let Some(Some(pid)) = pids.get(&p.pane)
            {
                p.foreground = crate::pane::proc_info::foreground_name(*pid);
            }
        }
        out
    }

    fn read_rows(
        &self,
        pane: PaneId,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        if count > MAX_READ_ROWS {
            return Err(PaneAccessError::TooLarge);
        }
        let h = self.handle(pane).ok_or(PaneAccessError::Gone)?;
        Ok(read_rows_of(
            &h.terminal,
            start,
            count,
            max_bytes.min(MAX_READ_BYTES),
        ))
    }

    fn subscribe_output(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                let t = h
                    .terminal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                h.tap.set_lines(pane, sink, &t);
                true
            }
            None => false,
        }
    }

    fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                {
                    let mut i = self.lock();
                    match &sink {
                        Some(s) => i.records.insert(pane, s.clone()),
                        None => i.records.remove(&pane),
                    };
                }
                let sink = sink.map(|s| SizedRecord::wrap(s, h.terminal.clone()));
                h.tap.set_record(pane, sink);
                true
            }
            None => false,
        }
    }

    fn capture_output(
        &self,
        pane: PaneId,
        hub: Option<&Arc<crate::capture::CaptureHub>>,
    ) -> Option<Arc<crate::capture::PaneCapture>> {
        let h = self.handle(pane)?;
        // A session window's panes are the daemon's to capture (ADR 0130).
        let hub = hub.filter(|_| !self.is_session_pane(pane));
        let mut t = h
            .terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        h.tap.set_capture(pane, hub, &mut t)
    }

    fn sessions(&self) -> Vec<SessionSnapshot> {
        let mut out: Vec<SessionSnapshot> = self
            .lock()
            .sessions
            .values()
            .map(|e| e.snapshot.clone())
            .collect();
        out.sort_by_key(|s| s.id);
        out
    }

    fn pane_pid(&self, pane: PaneId) -> Option<u32> {
        // A session pane's program runs on the daemon's host: its source
        // reports no process id, and none is made up here.
        self.handle(pane).and_then(|h| h.pid)
    }

    /// A pane of an ordinary window runs here; a session window's pane
    /// runs in the service its link reaches, in the ids the link knows (the
    /// resolver is called after the registry's lock is let go).
    fn pane_place(&self, pane: PaneId) -> Option<crate::plugins::PanePlace> {
        use crate::plugins::{PanePlace, ServicePane};
        let (read_only, place) = {
            let i = self.lock();
            let (w, _) = i.handles.get(&pane)?;
            let Some(e) = i.sessions.get(w) else {
                return Some(PanePlace::Here);
            };
            (e.read_only, i.places.get(w).cloned())
        };
        let Some(place) = place else {
            return Some(PanePlace::Unknown);
        };
        let Some((link, session, wire)) = place.ids.as_ref().and_then(|ids| ids.place(pane)) else {
            return Some(PanePlace::Unknown);
        };
        Some(PanePlace::Session(ServicePane {
            session,
            pane: wire,
            link,
            read_only,
            tmux: place.tmux,
        }))
    }

    /// The folder is read from the pane's engine with the host part of the
    /// report, and used only when that names this computer and the pane
    /// runs here or in this account's own session daemon.
    fn pane_folder(&self, pane: PaneId) -> Option<crate::plugins::PaneFolder> {
        use crate::plugins::{PaneFolder, PanePlace, ServiceLink};
        match self.pane_place(pane)? {
            PanePlace::Here => {}
            PanePlace::Session(s) if s.link == ServiceLink::ThisService => {}
            PanePlace::Session(_) => return Some(PaneFolder::Elsewhere),
            PanePlace::Unknown => return Some(PaneFolder::Unknown),
        }
        let h = self.handle(pane)?;
        let reported = h
            .terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .working_directory()
            .cloned();
        let Some(reported) = reported else {
            return Some(PaneFolder::Unknown);
        };
        let ours = crate::TerminalWindow::computer_name().unwrap_or_default();
        Some(
            crate::integration::validated_cwd(&reported, &ours)
                .map_or(PaneFolder::Elsewhere, PaneFolder::Here),
        )
    }

    fn writable(&self, pane: PaneId) -> bool {
        let i = self.lock();
        i.handles
            .get(&pane)
            .and_then(|(w, _)| i.sessions.get(w))
            .is_none_or(|e| !e.read_only)
    }
}

/// A recording sink that reports the recorded engine's size changes
/// ([`RecordSink::resized`]) before the bytes parsed at the new size. The
/// size is read with the terminal lock on the pane's feeding thread just
/// before the chunk's own lock hold (`PaneInput::feed` hands the chunk to
/// the recording first), so a resize made between the two is reported with
/// the following chunk.
struct SizedRecord {
    inner: Arc<dyn RecordSink>,
    terminal: Arc<Mutex<Terminal>>,
    /// (rows, cols) last reported or found at the start.
    last: Mutex<(u16, u16)>,
}

impl SizedRecord {
    fn wrap(inner: Arc<dyn RecordSink>, terminal: Arc<Mutex<Terminal>>) -> Arc<dyn RecordSink> {
        let size = Self::size_of(&terminal);
        Arc::new(Self {
            inner,
            terminal,
            last: Mutex::new(size),
        })
    }

    fn size_of(t: &Mutex<Terminal>) -> (u16, u16) {
        let s = t
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .size();
        (s.rows, s.cols)
    }
}

impl RecordSink for SizedRecord {
    fn bytes(&self, pane: PaneId, offset: u64, data: &[u8]) {
        let now = Self::size_of(&self.terminal);
        let changed = {
            let mut last = self
                .last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *last, now) != now
        };
        if changed {
            self.inner.resized(pane, now.0, now.1);
        }
        self.inner.bytes(pane, offset, data);
    }

    fn ended(&self, pane: PaneId, total: u64) {
        self.inner.ended(pane, total);
    }

    fn resized(&self, pane: PaneId, rows: u16, cols: u16) {
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (rows, cols);
        self.inner.resized(pane, rows, cols);
    }
}

/// The command line between the last `OSC 133 ; B` mark on row `b` and
/// the last `; C` mark on row `c` (plugins spec 6.5): the cells from B's
/// column to C's, rows joined (a wrapped row continues the line, other
/// rows add a line break), trailing blanks trimmed, clipped to
/// [`MAX_COMMAND_LINE`](crate::instance::MAX_COMMAND_LINE) bytes. `None`
/// when a mark or row is missing (evicted, a resize renumbered rows) or
/// the span is over 64 rows.
pub fn command_line(t: &Terminal, b: RowId, c: RowId) -> Option<String> {
    use crabitty_vt_core::grid::PromptKind;
    const MAX_ROWS: u64 = 64;
    let max = crate::instance::MAX_COMMAND_LINE;
    if c.0 < b.0 || c.0 - b.0 > MAX_ROWS {
        return None;
    }
    let g = t.grid();
    let col_of = |r: RowId, k: PromptKind| {
        g.row_by_id(r)?
            .row()
            .prompt_marks()
            .iter()
            .rev()
            .find(|m| m.kind == k)
            .map(|m| m.col)
    };
    let b_col = col_of(b, PromptKind::CommandStart)?;
    let c_col = col_of(c, PromptKind::OutputStart)?;
    let mut out = String::new();
    for r in b.0..=c.0 {
        let row = g.row_by_id(RowId(r))?;
        let from = if r == b.0 { b_col } else { 0 };
        let to = if r == c.0 { c_col } else { row.cols() };
        let mut seg = String::new();
        for col in from..to.min(row.cols()) {
            if let Some(cell) = row.cell(col) {
                if cell.is_spacer() {
                    continue;
                }
                if cell.cell().is_empty() {
                    seg.push(' ');
                } else {
                    cell.write_text(&mut seg);
                }
            }
        }
        if r < c.0 && row.wrapped() {
            out.push_str(&seg);
        } else {
            out.push_str(seg.trim_end_matches(' '));
            if r < c.0 {
                out.push('\n');
            }
        }
        if out.len() > max {
            break;
        }
    }
    let line = out.trim_end_matches(['\n', ' ']);
    Some(clip_to(line, max))
}

/// `count` rows ending `start` rows above the screen's last row, oldest
/// first, wrapped rows joined into one line, trailing blanks trimmed, at
/// most `max_bytes` in total (the last line clipped). The lock is taken per
/// batch; rows evicted or renumbered (a resize) between batches end the
/// read early.
pub(crate) fn read_rows_of(
    terminal: &Mutex<Terminal>,
    start: u32,
    count: u32,
    max_bytes: usize,
) -> Vec<String> {
    let lock = || {
        terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let (first, last, epoch, cols) = {
        let t = lock();
        let g = t.grid();
        let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
        let last = bottom.saturating_sub(u64::from(start));
        let first = (last + 1)
            .saturating_sub(u64::from(count))
            .max(g.oldest_row_id().0);
        (
            first,
            last,
            g.geometry_epoch(),
            usize::from(t.size().cols).max(1),
        )
    };
    let mut out = Vec::new();
    if count == 0 || last < first {
        return out;
    }
    let per_batch = (crate::search::BATCH_CELLS / cols).clamp(1, crate::search::BATCH_ROWS) as u64;
    let mut bytes = 0usize;
    let mut line = String::new();
    let mut row = first;
    'batches: while row <= last {
        let t = lock();
        let g = t.grid();
        if g.geometry_epoch() != epoch {
            break;
        }
        let end = (row + per_batch - 1).min(last);
        while row <= end {
            let Some(r) = g.row_by_id(RowId(row)) else {
                break 'batches;
            };
            line.push_str(&r.text());
            row += 1;
            if r.wrapped() && row <= last {
                continue;
            }
            let text = line.trim_end_matches(' ');
            let room = max_bytes.saturating_sub(bytes);
            let clipped = clip_to(text, room);
            bytes += clipped.len();
            let full = clipped.len() < text.len();
            out.push(clipped);
            line.clear();
            if full || bytes >= max_bytes {
                break 'batches;
            }
        }
    }
    out
}

/// A private copy of a pane's visible screens for the overview's preview,
/// never its live terminal: drawing a terminal consumes its record of
/// changed rows, after which the pane's own window may not redraw them.
/// The engine is locked once to save the visible screens (no history row);
/// the saved images are dropped (a preview shows no pictures), and the rest
/// is restored for display as a mirror: it parses nothing, sends no reply,
/// refuses the clipboard and knows no link scheme. No timer here: the
/// caller asks at most twice a second per pane.
pub fn preview_of(terminal: &Mutex<Terminal>) -> Option<Terminal> {
    use crabitty_vt_core::config::{ClipboardAccess, ClipboardPolicy, EngineRole};
    use crabitty_vt_core::snapshot::{RestoreMode, SaveOptions};
    let (mut state, config) = {
        let t = terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            t.save_state(&SaveOptions {
                history_rows: Some(0),
            }),
            t.config().clone(),
        )
    };
    state.images = crabitty_vt_core::snapshot::SavedImages::default();
    let config = crabitty_vt_core::Config {
        role: EngineRole::Mirror,
        clipboard: ClipboardPolicy {
            write: ClipboardAccess::Deny,
            read: ClipboardAccess::Deny,
        },
        hyperlink_schemes: Vec::new(),
        ..config
    };
    Terminal::restore_state_mode(&state, config, RestoreMode::Display).ok()
}

impl PaneRegistry {
    /// A preview of `pane` of any window of this process ([`preview_of`]);
    /// `None` when the registry does not hold it (parked panes are not in
    /// it) or its state does not restore.
    pub fn preview(&self, pane: PaneId) -> Option<Terminal> {
        preview_of(&self.handle(pane)?.terminal)
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use crabitty_vt_core::grid::Color;

    fn rows(t: &Terminal) -> Vec<String> {
        (0..t.size().rows)
            .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
            .collect()
    }

    fn damaged(t: &Terminal) -> Vec<u16> {
        t.damage().rows().collect()
    }

    #[test]
    fn a_preview_does_not_take_the_panes_damage() {
        let live = Mutex::new(Terminal::new(crabitty_vt_core::Config::default()));
        {
            let mut t = live.lock().unwrap();
            t.advance(b"first\r\n");
            t.clear_damage();
            t.advance(b"second\r\nthird");
        }
        let before = damaged(&live.lock().unwrap());
        assert!(!before.is_empty());
        let p = preview_of(&live).unwrap();
        // The live terminal's record of changed rows is as it was.
        assert_eq!(damaged(&live.lock().unwrap()), before);
        assert!(p.is_display_only());
        assert!(rows(&p).iter().any(|r| r.contains("third")));
        // A pane the registry does not hold has no preview.
        assert!(PaneRegistry::default().preview(PaneId(7)).is_none());
    }

    #[test]
    fn a_preview_shows_the_screen_with_colours() {
        let live = Mutex::new(Terminal::new(crabitty_vt_core::Config::default()));
        {
            let mut t = live.lock().unwrap();
            for i in 0..60 {
                t.advance(format!("line {i}\r\n").as_bytes());
            }
            t.advance(b"\x1b[31mred words\x1b[0m and plain");
        }
        let p = preview_of(&live).unwrap();
        let text = rows(&p);
        let at = text
            .iter()
            .position(|r| r.contains("red words"))
            .unwrap_or_else(|| panic!("{text:?}"));
        let row = p.grid().active_row(u16::try_from(at).unwrap()).unwrap();
        let red = row
            .cells()
            .find(|c| !c.cell().is_empty())
            .map(|c| *c.style())
            .unwrap();
        assert_eq!(red.fg, Color::Palette(1));
        // The visible screens only: no history row came along.
        assert!(live.lock().unwrap().grid().history_len() > 0);
        assert_eq!(p.grid().history_len(), 0);
        assert!(!text.iter().any(|r| r.contains("line 0")));
        assert_eq!(p.size(), live.lock().unwrap().size());
        // A mirror: it would answer nobody and takes no clipboard.
        assert_eq!(
            p.config().role,
            crabitty_vt_core::config::EngineRole::Mirror
        );
        assert!(p.config().hyperlink_schemes.is_empty());
    }
}
