//! Capture of command output (`docs/specs/plugins.md` section 26): what a
//! pane's reader thread keeps of its stream while a plugin asked for it,
//! cut into a head and a tail per command, and handed to the plugin host's
//! pump in order.
//!
//! - [`CaptureHub`]: one per host (the window process's plugin host, the
//!   session daemon's): the options in force, the memory cap shared by all
//!   panes, and the [`CaptureSink`] told when bytes are ready.
//! - [`PaneCapture`]: one per pane, behind one small lock that the reader
//!   thread takes once per chunk ([`PaneCapture::feed`]) and the pump when
//!   it drains ([`PaneCapture::take`]). Never the terminal lock, never held
//!   across anything that can block.
//! - The scanner (`scan`) finds marks, the alternate screen and ground
//!   positions; a segment (`cut`) keeps head and tail.
//!
//! Joining output to commands: the scanner opens a segment at each C mark
//! it sees; the reader pairs it, in the same chunk, with the engine's C
//! event and so learns the mark's row. The engine side, when it makes the
//! capture id for that mark, binds the segment by its row
//! ([`PaneCapture::bind`]). A mark one side saw and the other did not
//! attaches nothing: that segment becomes a loss and the command's end
//! says it wrote nothing that was kept.

pub(crate) mod cut;
pub(crate) mod scan;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crabitty_vt_core::Terminal;
/// The engine's mark kinds and row ids, as [`PaneCapture::feed`] and
/// [`PaneCapture::bind`] take them.
pub use crabitty_vt_core::grid::{PromptKind, RowId};

use crate::layout::PaneId;
use crate::plugins::{CaptureEvent, CaptureSink};

use cut::{Limits, Marker, Out, Seg};
use scan::{Find, Found, ScanConfig, Scanner};

/// Most bytes of one `data` event (`capture-guest.output-data`).
pub const MAX_DATA_BYTES: usize = 64 * 1024;
/// Most bytes of the colour state of a cut.
pub const MAX_SGR_BYTES: usize = 256;
/// Bytes kept and not yet taken by the pump, for all panes of a host.
pub const MEMORY_CAP: usize = 64 << 20;
/// Fewest and most bytes of a head or a tail.
pub const MIN_PART: u32 = 4 * 1024;
/// See [`MIN_PART`].
pub const MAX_PART: u32 = 8 << 20;
/// Most segments of a pane that wait for their command (unbound).
pub const MAX_UNBOUND: usize = 64;
/// Most segments of a pane waiting for the pump; older ones become one
/// loss.
pub const MAX_WAITING: usize = 1024;
/// Most buffers a pane keeps from delivered segments for the next ones.
pub const MAX_SPARES: usize = 2;
/// How long a closed segment waits for its command, or a bound one for
/// its `begin`.
pub const WAIT: Duration = Duration::from_secs(2);
/// A slice closes after this long without output once it is
/// [`SLICE_MIN_AGE`] old.
pub const SLICE_IDLE: Duration = Duration::from_secs(2);
/// See [`SLICE_IDLE`].
pub const SLICE_MIN_AGE: Duration = Duration::from_secs(60);
/// A slice closes at this age.
pub const SLICE_MAX_AGE: Duration = Duration::from_secs(15 * 60);

pub(crate) type Hub = CaptureHub;

/// What is captured (`capture.capture-options`, clamped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureOptions {
    /// Bytes kept from the start of each command's output.
    pub head_bytes: u32,
    /// Bytes kept from its end.
    pub tail_bytes: u32,
    /// Keep the bytes of full-screen programs (else a marker).
    pub keep_fullscreen: bool,
    /// Capture panes without shell integration as slices.
    pub unmarked: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            head_bytes: 512 * 1024,
            tail_bytes: 512 * 1024,
            keep_fullscreen: false,
            unmarked: true,
        }
    }
}

impl CaptureOptions {
    /// Head and tail each within [`MIN_PART`] and [`MAX_PART`].
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            head_bytes: self.head_bytes.clamp(MIN_PART, MAX_PART),
            tail_bytes: self.tail_bytes.clamp(MIN_PART, MAX_PART),
            ..self
        }
    }

    fn limits(self) -> Limits {
        let o = self.clamped();
        Limits {
            head: u64::from(o.head_bytes),
            tail: u64::from(o.tail_bytes),
            keep_fullscreen: o.keep_fullscreen,
        }
    }
}

/// One host's capture: options, the shared memory cap, the pump's sink.
pub struct CaptureHub {
    options: Mutex<CaptureOptions>,
    kept: AtomicUsize,
    cap: usize,
    sink: Arc<dyn CaptureSink>,
}

impl std::fmt::Debug for CaptureHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureHub")
            .field("kept", &self.kept.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl CaptureHub {
    /// A hub with `options` that tells `sink` when bytes are ready.
    pub fn new(options: CaptureOptions, sink: Arc<dyn CaptureSink>) -> Arc<Self> {
        Self::with_cap(options, sink, MEMORY_CAP)
    }

    /// The same with another memory cap (tests).
    pub fn with_cap(options: CaptureOptions, sink: Arc<dyn CaptureSink>, cap: usize) -> Arc<Self> {
        Arc::new(Self {
            options: Mutex::new(options.clamped()),
            kept: AtomicUsize::new(0),
            cap,
            sink,
        })
    }

    /// Changes the options; segments that are open keep theirs.
    pub fn set_options(&self, options: CaptureOptions) {
        *lock(&self.options) = options.clamped();
    }

    /// The options in force.
    pub fn options(&self) -> CaptureOptions {
        *lock(&self.options)
    }

    /// Bytes kept and not yet taken, for all panes.
    pub fn kept_bytes(&self) -> usize {
        self.kept.load(Ordering::Acquire)
    }

    pub(crate) fn reserve(&self, n: usize) -> bool {
        let mut cur = self.kept.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(n) > self.cap {
                return false;
            }
            match self
                .kept
                .compare_exchange_weak(cur, cur + n, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    pub(crate) fn release(&self, n: usize) {
        if n == 0 {
            return;
        }
        let mut cur = self.kept.load(Ordering::Acquire);
        loop {
            match self.kept.compare_exchange_weak(
                cur,
                cur.saturating_sub(n),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(v) => cur = v,
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a segment is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A command's output, from its C mark.
    Command {
        /// The row of its mark, learned from the engine in the same chunk.
        row: Option<RowId>,
        /// The command's capture id, once the engine side bound it.
        capture: Option<u64>,
        /// The scanner and the engine disagreed in its chunk: it can never
        /// be bound.
        unpaired: bool,
        bound_at: Option<Instant>,
    },
    /// A slice of a pane without shell integration.
    Slice {
        id: Option<u64>,
        started: SystemTime,
        size: (u16, u16),
    },
}

#[derive(Debug)]
struct Entry {
    kind: Kind,
    seg: Seg,
}

impl Entry {
    fn unbound(&self) -> bool {
        matches!(
            self.kind,
            Kind::Command {
                capture: None,
                unpaired: false,
                ..
            }
        )
    }
}

#[derive(Debug)]
struct PaneState {
    scan: Scanner,
    found: Vec<Found>,
    /// The scanner's marks in the chunk being fed.
    kinds: Vec<PromptKind>,
    /// Segments opened by a C mark in the chunk being fed (their index
    /// from the back of `queue` + `cur`, counted by `opened` order).
    opened_c: Vec<u64>,
    /// Segments are numbered as they open.
    next_local: u64,
    /// The open segment and its number.
    cur: Option<(u64, Entry)>,
    /// Closed segments waiting for the pump, oldest first.
    queue: VecDeque<(u64, Entry)>,
    /// A C mark was seen: no more slices.
    marked: bool,
    size: (u16, u16),
    /// Capture ended for this pane (closed, or its engine replaced).
    ended: bool,
    /// Chunks where the scanner and the engine disagreed.
    mismatches: u64,
    /// Bytes of segments dropped before the pump saw them, not yet told.
    dropped: u64,
    /// Capture ids whose segment is gone, with its byte count (for the
    /// command's end).
    finished: VecDeque<(u64, u64)>,
    /// Buffers of delivered segments, for the next ones.
    spares: Vec<Vec<u8>>,
}

/// What [`PaneCapture::take`] gave.
#[derive(Debug, Default)]
pub struct Taken {
    /// The events, in order.
    pub events: Vec<CaptureEvent>,
    /// Commands whose segment is wholly delivered or given up: capture id
    /// and every byte the command wrote.
    pub finished: Vec<(u64, u64)>,
}

/// How much [`PaneCapture::take`] may give.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Bytes of `data` events.
    pub bytes: usize,
    /// Events.
    pub events: usize,
}

/// The capture state of one pane.
pub struct PaneCapture {
    pane: PaneId,
    hub: Arc<CaptureHub>,
    inner: Mutex<PaneState>,
}

impl std::fmt::Debug for PaneCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneCapture")
            .field("pane", &self.pane)
            .finish_non_exhaustive()
    }
}

/// What the engine shows when capture is switched on (read under its
/// lock once).
#[derive(Clone, Debug, Default)]
pub struct EngineView {
    /// The engine's OSC payload cap (`Limits::osc_max_bytes`; 0: the
    /// default).
    pub osc_max: usize,
    /// The engine executes C1 controls.
    pub c1_execute: bool,
    /// The alternate-screen mode in force (47, 1047, 1049; 0: the primary
    /// screen).
    pub alt_mode: u16,
    /// VT52 mode.
    pub vt52: bool,
    /// The parser's pending tail.
    pub tail: Vec<u8>,
    /// The pending OSC already overflowed.
    pub discarding: bool,
    /// The size (columns, rows).
    pub size: (u16, u16),
}

impl EngineView {
    /// Reads it from `t` (the caller holds the terminal lock).
    pub fn of(t: &Terminal) -> Self {
        use crabitty_vt_core::Mode;
        use crabitty_vt_core::term::ModeState;
        let set = |n| t.mode(Mode::Dec(n)) == ModeState::Set;
        let alt = t.active_screen() == crabitty_vt_core::Screen::Alternate;
        let alt_mode = if alt {
            [47, 1047, 1049]
                .into_iter()
                .find(|n| set(*n))
                .unwrap_or(1049)
        } else {
            0
        };
        let tail = t.parser_tail();
        let size = t.size();
        Self {
            osc_max: t.config().limits.osc_max_bytes,
            c1_execute: t.config().c1 == crabitty_vt_core::config::C1Policy::Execute,
            alt_mode,
            vt52: t.mode(Mode::Dec(2)) == ModeState::Reset,
            tail: tail.bytes.to_vec(),
            discarding: tail.discarding,
            size: (size.cols, size.rows),
        }
    }
}

impl PaneCapture {
    /// Capture of pane `pane` from now, the engine showing `view`.
    pub fn new(pane: PaneId, hub: Arc<CaptureHub>, view: &EngineView) -> Arc<Self> {
        let cfg = ScanConfig {
            osc_max: if view.osc_max == 0 {
                ScanConfig::default().osc_max
            } else {
                view.osc_max
            },
            c1_execute: view.c1_execute,
        };
        let mut scan = Scanner::new(cfg, 0);
        scan.sync_with(view.alt_mode, view.vt52, &view.tail, view.discarding);
        Arc::new(Self {
            pane,
            hub,
            inner: Mutex::new(PaneState {
                scan,
                found: Vec::new(),
                kinds: Vec::new(),
                opened_c: Vec::new(),
                next_local: 0,
                cur: None,
                queue: VecDeque::new(),
                marked: false,
                size: view.size,
                ended: false,
                mismatches: 0,
                dropped: 0,
                finished: VecDeque::new(),
                spares: Vec::new(),
            }),
        })
    }

    /// The pane.
    pub fn pane(&self) -> PaneId {
        self.pane
    }

    /// The hub it belongs to.
    pub fn hub(&self) -> &Arc<CaptureHub> {
        &self.hub
    }

    /// One chunk of the pane's output, parsed by the engine at `size`;
    /// `engine` are the engine's prompt marks of the same chunk (kind and
    /// row, in order). On the reader thread; never waits for anyone.
    pub fn feed(&self, chunk: &[u8], size: (u16, u16), engine: &[(PromptKind, RowId)]) {
        if chunk.is_empty() {
            return;
        }
        let now = Instant::now();
        let ready = {
            let mut st = lock(&self.inner);
            if st.ended {
                return;
            }
            st.feed(&self.hub, chunk, size, engine, now)
        };
        if ready {
            self.hub.sink.ready();
        }
    }

    /// The engine side made capture id `capture` for the C mark on `row`:
    /// binds the oldest unbound segment of that mark. `false` when there is
    /// none (the command then wrote nothing that was kept).
    pub fn bind(&self, row: RowId, capture: u64) -> bool {
        let now = Instant::now();
        let mut st = lock(&self.inner);
        st.bind(&self.hub, row, capture, now)
    }

    /// The command `capture` ended (its `end` reached the pump): its
    /// segment closes if it is still open. `false` when it has no segment.
    pub fn finish(&self, capture: u64) -> bool {
        let now = Instant::now();
        let mut st = lock(&self.inner);
        if st.finished.iter().any(|f| f.0 == capture) {
            return true;
        }
        let open = st.cur.as_ref().is_some_and(
            |(_, e)| matches!(e.kind, Kind::Command { capture: Some(c), .. } if c == capture),
        );
        if open {
            let end = st.scan.last_ground().min(st.scan.pos());
            st.close_cur(&self.hub, end, now);
            return true;
        }
        st.queue
            .iter()
            .any(|(_, e)| matches!(e.kind, Kind::Command { capture: Some(c), .. } if c == capture))
    }

    /// The bytes of command `capture` still waiting are given up: its
    /// segment goes. Returns (bytes lost, every byte it wrote), `None` when
    /// it has no segment.
    pub fn give_up(&self, capture: u64) -> Option<(u64, u64)> {
        let mut st = lock(&self.inner);
        if let Some(i) = st.finished.iter().position(|f| f.0 == capture) {
            let (_, total) = st.finished.remove(i)?;
            return Some((0, total));
        }
        let pos = st.scan.pos();
        let is =
            |e: &Entry| matches!(e.kind, Kind::Command { capture: Some(c), .. } if c == capture);
        let mut entry = if st.cur.as_ref().is_some_and(|(_, e)| is(e)) {
            st.cur.take().map(|(_, e)| e)
        } else {
            let i = st.queue.iter().position(|(_, e)| is(e))?;
            st.queue.remove(i).map(|(_, e)| e)
        }?;
        let lost = entry.seg.undelivered();
        let total = entry.seg.total(pos);
        entry.seg.release(&self.hub);
        Some((lost, total))
    }

    /// Whether the pane holds a segment of command `capture` (or its byte
    /// count, the segment being delivered).
    pub fn has(&self, capture: u64) -> bool {
        let st = lock(&self.inner);
        st.finished.iter().any(|f| f.0 == capture) || st.position_of(capture).is_some()
    }

    /// Whether output before command `capture` still waits for the pump
    /// (its `begin` then waits too). Without a segment of its own: whether
    /// any closed segment waits.
    pub fn ahead_of(&self, capture: u64) -> bool {
        let st = lock(&self.inner);
        match st.position_of(capture) {
            Some(i) => i > 0,
            None => !st.queue.is_empty(),
        }
    }

    /// The total of a command whose segment was delivered, taken once.
    pub fn take_total(&self, capture: u64) -> Option<u64> {
        let mut st = lock(&self.inner);
        let i = st.finished.iter().position(|f| f.0 == capture)?;
        st.finished.remove(i).map(|f| f.1)
    }

    /// The pump's tick: closes a slice that is due.
    pub fn tick(&self, now: Instant) {
        let mut st = lock(&self.inner);
        let due = st.cur.as_ref().is_some_and(|(_, e)| {
            matches!(e.kind, Kind::Slice { .. }) && {
                let age = now.saturating_duration_since(e.seg.opened);
                let idle = now.saturating_duration_since(e.seg.last_output);
                age >= SLICE_MAX_AGE || (age >= SLICE_MIN_AGE && idle >= SLICE_IDLE)
            }
        });
        if due {
            let end = st.scan.last_ground().min(st.scan.pos());
            st.close_cur(&self.hub, end, now);
        }
    }

    /// Gives what is ready, in order, within `budget`. `begun` says
    /// whether the pump has given a command's `begin`; `next_id` makes a
    /// slice's id.
    pub fn take(
        &self,
        budget: &mut Budget,
        begun: &dyn Fn(u64) -> bool,
        next_id: &mut dyn FnMut() -> u64,
    ) -> Taken {
        let now = Instant::now();
        let mut st = lock(&self.inner);
        st.take(&self.hub, self.pane, budget, begun, next_id, now)
    }

    /// The pane is gone: the open segment closes with what it has.
    pub fn close(&self) {
        let now = Instant::now();
        let mut st = lock(&self.inner);
        if !st.ended {
            let end = st.scan.last_ground().min(st.scan.pos());
            st.close_cur(&self.hub, end, now);
            st.ended = true;
        }
    }

    /// The pane's engine was replaced (a hand-over): the segment in flight
    /// keeps nothing more and ends as a loss.
    pub fn abandon(&self) {
        let now = Instant::now();
        let mut st = lock(&self.inner);
        if !st.ended {
            let pos = st.scan.pos();
            if let Some((_, e)) = st.cur.as_mut() {
                e.seg.stop_keeping(&self.hub, pos, false);
            }
            st.close_cur(&self.hub, pos, now);
            st.ended = true;
        }
    }

    /// Whether nothing waits for the pump.
    pub fn idle(&self) -> bool {
        let st = lock(&self.inner);
        st.queue.is_empty() && st.cur.is_none() && st.dropped == 0
    }

    /// Whether capture of this pane ended.
    pub fn ended(&self) -> bool {
        lock(&self.inner).ended
    }

    /// Chunks in which the scanner and the engine disagreed about the
    /// marks.
    pub fn mismatches(&self) -> u64 {
        lock(&self.inner).mismatches
    }
}

impl PaneState {
    fn limits(hub: &Hub) -> Limits {
        hub.options().limits()
    }

    fn open(&mut self, hub: &Hub, kind: Kind, raw: u64, now: Instant) {
        let mut seg = Seg::new(Self::limits(hub), raw, now, self.size, self.scan.alt());
        let head = self.spares.pop().unwrap_or_default();
        let ring = self.spares.pop().unwrap_or_default();
        seg.give_buffers(head, ring);
        let local = self.next_local;
        self.next_local += 1;
        self.cur = Some((local, Entry { kind, seg }));
    }

    /// Closes the open segment at raw offset `end` and queues it (an empty
    /// slice is dropped).
    fn close_cur(&mut self, hub: &Hub, end: u64, now: Instant) {
        let Some((local, mut e)) = self.cur.take() else {
            return;
        };
        e.seg.close(end, now, hub);
        if matches!(e.kind, Kind::Slice { .. }) && e.seg.total(end) == 0 {
            e.seg.release(hub);
            return;
        }
        self.queue.push_back((local, e));
        self.bound_queue(hub);
    }

    /// At most [`MAX_WAITING`] segments wait: the oldest become one loss.
    fn bound_queue(&mut self, hub: &Hub) {
        while self.queue.len() > MAX_WAITING {
            if let Some((_, mut e)) = self.queue.pop_front() {
                let pos = self.scan.pos();
                self.dropped += e.seg.total(pos);
                if let Kind::Command {
                    capture: Some(c), ..
                } = e.kind
                {
                    self.remember(c, e.seg.total(pos));
                }
                e.seg.release(hub);
            }
        }
    }

    fn remember(&mut self, capture: u64, total: u64) {
        if self.finished.len() >= MAX_WAITING {
            self.finished.pop_front();
        }
        self.finished.push_back((capture, total));
    }

    fn feed(
        &mut self,
        hub: &Hub,
        chunk: &[u8],
        size: (u16, u16),
        engine: &[(PromptKind, RowId)],
        now: Instant,
    ) -> bool {
        if size != self.size {
            self.size = size;
            if let Some((_, e)) = self.cur.as_mut() {
                e.seg.resize(size.0, size.1);
            }
        }
        self.kinds.clear();
        self.opened_c.clear();
        let unmarked = hub.options().unmarked;
        let mut i = 0;
        while i < chunk.len() {
            let raw = self.scan.pos();
            if unmarked && !self.marked && self.cur.is_none() && self.scan.at_ground() {
                self.open(
                    hub,
                    Kind::Slice {
                        id: None,
                        started: SystemTime::now(),
                        size: self.size,
                    },
                    raw,
                    now,
                );
            }
            let split = self.cur.as_ref().and_then(|(_, e)| e.seg.next_split());
            let max = split.map_or(chunk.len() - i, |n| n.min(chunk.len() - i));
            let piece = &chunk[i..i + max];
            self.found.clear();
            let n = self
                .scan
                .scan_find(piece, &mut self.found, Find::Event)
                .unwrap_or(piece.len());
            if let Some((_, e)) = self.cur.as_mut() {
                e.seg.push(&piece[..n], raw, &self.scan, hub, now);
                if split == Some(n) {
                    e.seg.at_split(&self.scan, hub);
                }
            }
            i += n;
            for k in 0..self.found.len() {
                let f = self.found[k];
                self.handle(hub, f, now);
            }
        }
        // Pair the C marks of this chunk with the engine's.
        let same = self.kinds.len() == engine.len()
            && self.kinds.iter().zip(engine).all(|(a, b)| *a == b.0);
        if !same {
            self.mismatches += 1;
        }
        let opened = std::mem::take(&mut self.opened_c);
        for (n, local) in opened.iter().enumerate() {
            let row = if same {
                engine
                    .iter()
                    .filter(|m| m.0 == PromptKind::OutputStart)
                    .nth(n)
                    .map(|m| m.1)
            } else {
                None
            };
            let pos = self.scan.pos();
            if let Some(e) = self.entry_mut(*local) {
                if let Kind::Command {
                    row: r, unpaired, ..
                } = &mut e.kind
                {
                    *r = row;
                    *unpaired = row.is_none();
                }
                if row.is_none() {
                    let start = e.seg.start_raw.min(pos);
                    e.seg.stop_keeping(hub, start, true);
                }
            }
        }
        self.opened_c = opened;
        self.bound_unbound(hub);
        // Something the pump can take: bytes, or a segment closed.
        !self.queue.is_empty() || self.cur.is_some()
    }

    /// Where command `capture`'s segment is: its index in the queue, the
    /// open one counting last.
    fn position_of(&self, capture: u64) -> Option<usize> {
        let is =
            |e: &Entry| matches!(e.kind, Kind::Command { capture: Some(c), .. } if c == capture);
        if let Some(i) = self.queue.iter().position(|(_, e)| is(e)) {
            return Some(i);
        }
        self.cur
            .as_ref()
            .filter(|(_, e)| is(e))
            .map(|_| self.queue.len())
    }

    fn entry_mut(&mut self, local: u64) -> Option<&mut Entry> {
        if let Some((l, e)) = self.cur.as_mut()
            && *l == local
        {
            return Some(e);
        }
        self.queue
            .iter_mut()
            .find(|(l, _)| *l == local)
            .map(|(_, e)| e)
    }

    fn handle(&mut self, hub: &Hub, f: Found, now: Instant) {
        match f {
            Found::Mark(m) => {
                self.kinds.push(m.kind);
                match m.kind {
                    PromptKind::OutputStart => {
                        self.close_cur(hub, m.before, now);
                        self.marked = true;
                        let local = self.next_local;
                        self.open(
                            hub,
                            Kind::Command {
                                row: None,
                                capture: None,
                                unpaired: false,
                                bound_at: None,
                            },
                            m.after,
                            now,
                        );
                        self.opened_c.push(local);
                    }
                    PromptKind::PromptStart | PromptKind::CommandEnd => {
                        if self
                            .cur
                            .as_ref()
                            .is_some_and(|(_, e)| matches!(e.kind, Kind::Command { .. }))
                        {
                            self.close_cur(hub, m.before, now);
                        }
                    }
                    PromptKind::CommandStart => {}
                }
            }
            Found::Alt { on, before, at } => {
                if let Some((_, e)) = self.cur.as_mut() {
                    e.seg.alt(on, before, at, now, hub);
                }
            }
        }
    }

    /// At most [`MAX_UNBOUND`] segments wait for their command.
    fn bound_unbound(&mut self, hub: &Hub) {
        let mut n = self.queue.iter().filter(|(_, e)| e.unbound()).count()
            + usize::from(self.cur.as_ref().is_some_and(|(_, e)| e.unbound()));
        while n > MAX_UNBOUND {
            let Some(i) = self.queue.iter().position(|(_, e)| e.unbound()) else {
                break;
            };
            if let Some((_, mut e)) = self.queue.remove(i) {
                self.dropped += e.seg.total(self.scan.pos());
                e.seg.release(hub);
            }
            n -= 1;
        }
    }

    fn bind(&mut self, hub: &Hub, row: RowId, capture: u64, now: Instant) -> bool {
        let pos = self.scan.pos();
        let matches = |e: &Entry| matches!(e.kind, Kind::Command { row: Some(r), capture: None, unpaired: false, .. } if r == row);
        let target = self
            .queue
            .iter()
            .find(|(_, e)| matches(e))
            .map(|(l, _)| *l)
            .or_else(|| {
                self.cur
                    .as_ref()
                    .filter(|(_, e)| matches(e))
                    .map(|(l, _)| *l)
            });
        let Some(target) = target else {
            return false;
        };
        // Unbound segments before it lost their command.
        let mut i = 0;
        while i < self.queue.len() {
            let (l, e) = &self.queue[i];
            if *l >= target {
                break;
            }
            if e.unbound() {
                if let Some((_, mut e)) = self.queue.remove(i) {
                    self.dropped += e.seg.total(pos);
                    e.seg.release(hub);
                }
            } else {
                i += 1;
            }
        }
        if let Some(e) = self.entry_mut(target)
            && let Kind::Command {
                capture: c,
                bound_at,
                ..
            } = &mut e.kind
        {
            *c = Some(capture);
            *bound_at = Some(now);
            return true;
        }
        false
    }

    fn take(
        &mut self,
        hub: &Hub,
        pane: PaneId,
        budget: &mut Budget,
        begun: &dyn Fn(u64) -> bool,
        next_id: &mut dyn FnMut() -> u64,
        now: Instant,
    ) -> Taken {
        let mut t = Taken::default();
        if self.dropped > 0 && budget.events > 0 {
            t.events.push(CaptureEvent::Lost {
                pane,
                capture: None,
                bytes: std::mem::take(&mut self.dropped),
            });
            budget.events -= 1;
        }
        let pos = self.scan.pos();
        let mut outs = Vec::new();
        loop {
            if budget.events == 0 {
                break;
            }
            let from_queue = !self.queue.is_empty();
            let Some((_, e)) = (if from_queue {
                self.queue.front_mut()
            } else {
                self.cur.as_mut()
            }) else {
                break;
            };
            let closed_for = e.seg.closed.map(|c| now.saturating_duration_since(c));
            let (capture, slice) = match &mut e.kind {
                Kind::Command { unpaired: true, .. } => {
                    if closed_for.is_none() {
                        break;
                    }
                    (None, false)
                }
                Kind::Command { capture: None, .. } => {
                    if closed_for.is_some_and(|d| d >= WAIT) {
                        // Its command never came.
                        let total = e.seg.total(pos);
                        e.seg.release(hub);
                        self.queue.pop_front();
                        t.events.push(CaptureEvent::Lost {
                            pane,
                            capture: None,
                            bytes: total,
                        });
                        budget.events -= 1;
                        continue;
                    }
                    break;
                }
                Kind::Command {
                    capture: Some(c),
                    bound_at,
                    ..
                } => {
                    let c = *c;
                    if !begun(c) {
                        if closed_for.is_some_and(|d| d >= WAIT) {
                            // Its `begin` never came: nobody can use it.
                            let total = e.seg.total(pos);
                            e.seg.release(hub);
                            self.queue.pop_front();
                            self.remember(c, total);
                            continue;
                        }
                        let _ = bound_at;
                        break;
                    }
                    (Some(c), false)
                }
                Kind::Slice { id, started, size } => {
                    if id.is_none() {
                        let new = next_id();
                        *id = Some(new);
                        t.events.push(CaptureEvent::Slice {
                            capture: new,
                            pane,
                            started: *started,
                            cols: size.0,
                            rows: size.1,
                        });
                        budget.events -= 1;
                        if budget.events == 0 {
                            break;
                        }
                    }
                    (*id, true)
                }
            };
            outs.clear();
            let done = e
                .seg
                .take(&mut budget.bytes, &mut budget.events, hub, &mut outs);
            let ms = u32::try_from(now.saturating_duration_since(e.seg.opened).as_millis())
                .unwrap_or(u32::MAX);
            for o in outs.drain(..) {
                t.events.push(match (o, capture) {
                    (Out::Data(bytes), Some(c)) => CaptureEvent::Data {
                        capture: c,
                        pane,
                        ms,
                        bytes,
                    },
                    (Out::Cut { skipped, sgr }, Some(c)) => CaptureEvent::Cut {
                        capture: c,
                        pane,
                        skipped,
                        sgr,
                    },
                    (Out::Marker(Marker::Resize(cols, rows)), Some(c)) => CaptureEvent::Resize {
                        capture: c,
                        pane,
                        cols,
                        rows,
                    },
                    (Out::Marker(Marker::Fullscreen { ms, bytes }), Some(c)) => {
                        CaptureEvent::Fullscreen {
                            capture: c,
                            pane,
                            ms,
                            bytes,
                        }
                    }
                    (Out::Lost(bytes), c) => CaptureEvent::Lost {
                        pane,
                        capture: c,
                        bytes,
                    },
                    // Nothing is kept without an id.
                    _ => continue,
                });
            }
            if !done {
                break;
            }
            let total = e.seg.total(pos);
            let finished = SystemTime::now();
            let kind = e.kind;
            for b in e.seg.take_buffers() {
                if b.capacity() >= 64 * 1024 && self.spares.len() < MAX_SPARES {
                    self.spares.push(b);
                }
            }
            self.queue.pop_front();
            match kind {
                Kind::Slice { id: Some(c), .. } if slice => {
                    t.events.push(CaptureEvent::SliceEnd {
                        capture: c,
                        pane,
                        finished,
                        total,
                    });
                    budget.events = budget.events.saturating_sub(1);
                }
                Kind::Command {
                    capture: Some(c), ..
                } => t.finished.push((c, total)),
                _ => {}
            }
        }
        t
    }
}

/// The scanner alone over `bytes` (the throughput test's measure of its
/// share): how many marks it found.
#[doc(hidden)]
pub fn scan_only(bytes: &[u8]) -> usize {
    let mut s = Scanner::new(ScanConfig::default(), 0);
    let mut out = Vec::new();
    for c in bytes.chunks(crate::READ_CHUNK) {
        s.scan(c, &mut out);
    }
    out.len()
}

/// The body of the cargo-fuzz target `capture_scan` (`crates/core/fuzz`),
/// also replayed over its seeds by `tests/fuzz_replay.rs`.
pub mod fuzz {
    use std::sync::Arc;

    use crabitty_vt_core::grid::{PromptKind, RowId};
    use crabitty_vt_core::{Config, Size, Terminal};

    use super::scan::{Found, ScanConfig, Scanner};
    use super::{
        Budget, CaptureHub, CaptureOptions, EngineView, MAX_DATA_BYTES, MAX_SGR_BYTES, PaneCapture,
    };
    use crate::layout::PaneId;
    use crate::plugins::{CaptureEvent, CaptureSink};

    struct NoSink;
    impl CaptureSink for NoSink {}

    fn terminal(execute: bool, osc_max: usize) -> Terminal {
        let mut c = Config {
            size: Size::new(40, 8),
            ..Config::default()
        };
        c.limits.osc_max_bytes = osc_max;
        c.c1 = if execute {
            crabitty_vt_core::config::C1Policy::Execute
        } else {
            crabitty_vt_core::config::C1Policy::Ignore
        };
        Terminal::new(c)
    }

    /// The scanner's marks of `bytes` fed in pieces of `step` bytes.
    fn marks(
        view: &EngineView,
        bytes: &[u8],
        step: usize,
    ) -> Vec<(PromptKind, Option<i32>, u64, u64)> {
        let cfg = ScanConfig {
            osc_max: view.osc_max,
            c1_execute: view.c1_execute,
        };
        let mut s = Scanner::new(cfg, 0);
        let mut out = Vec::new();
        for c in bytes.chunks(step.max(1)) {
            s.scan(c, &mut out);
        }
        out.iter()
            .filter_map(|f| match f {
                Found::Mark(m) => Some((m.kind, m.exit, m.before, m.after)),
                Found::Alt { .. } => None,
            })
            .collect()
    }

    /// What a pane's capture gives for `bytes` fed in pieces of `step`
    /// bytes, every command bound in order and everything closed.
    fn captured(execute: bool, osc_max: usize, bytes: &[u8], step: usize) -> Vec<CaptureEvent> {
        let options = CaptureOptions {
            head_bytes: super::MIN_PART,
            tail_bytes: super::MIN_PART,
            keep_fullscreen: false,
            unmarked: true,
        };
        let hub = CaptureHub::new(options, Arc::new(NoSink));
        let mut t = terminal(execute, osc_max);
        let pc = PaneCapture::new(PaneId(1), hub.clone(), &EngineView::of(&t));
        let mut rows: Vec<RowId> = Vec::new();
        for c in bytes.chunks(step.max(1)) {
            t.advance(c);
            let mut m = Vec::new();
            for e in t.drain_events() {
                if let crabitty_vt_core::Event::PromptMark { kind, row, .. } = e {
                    if kind == PromptKind::OutputStart {
                        rows.push(row);
                    }
                    m.push((kind, row));
                }
            }
            let s = t.size();
            pc.feed(c, (s.cols, s.rows), &m);
        }
        for (i, r) in rows.iter().enumerate() {
            pc.bind(*r, i as u64 + 1);
        }
        pc.close();
        let mut out = Vec::new();
        let mut id = 1 << 32;
        loop {
            let mut b = Budget {
                bytes: usize::MAX,
                events: 4096,
            };
            let got = pc.take(&mut b, &|_| true, &mut || {
                id += 1;
                id
            });
            if got.events.is_empty() && got.finished.is_empty() {
                break;
            }
            out.extend(got.events);
        }
        assert_eq!(hub.kept_bytes(), 0, "everything given back");
        // Times differ between runs; nothing else may.
        for e in &mut out {
            match e {
                CaptureEvent::Data { ms, bytes, .. } => {
                    assert!(bytes.len() <= MAX_DATA_BYTES);
                    *ms = 0;
                }
                CaptureEvent::Cut { sgr, .. } => assert!(sgr.len() <= MAX_SGR_BYTES),
                CaptureEvent::Fullscreen { ms, .. } => *ms = 0,
                CaptureEvent::Slice { started, .. } => *started = std::time::UNIX_EPOCH,
                CaptureEvent::SliceEnd { finished, .. } => *finished = std::time::UNIX_EPOCH,
                _ => {}
            }
        }
        out
    }

    /// `capture_scan`: the first two bytes choose the C1 policy, the OSC
    /// cap and the split; the rest is the stream. The scanner finds the
    /// engine's marks, whatever the split; a pane's capture gives the same
    /// events whatever the split, within its limits.
    pub fn capture_scan(data: &[u8]) {
        let Some((ctl, bytes)) = data.split_first_chunk::<2>() else {
            return;
        };
        let [a, b] = *ctl;
        let bytes = &bytes[..bytes.len().min(1 << 16)];
        let execute = a & 1 != 0;
        let osc_max = 256 + usize::from(a >> 1) * 4;
        let step = 1 + usize::from(b % 64);
        let mut t = terminal(execute, osc_max);
        let view = EngineView::of(&t);
        t.advance(bytes);
        let engine: Vec<(PromptKind, Option<i32>)> = t
            .drain_events()
            .filter_map(|e| match e {
                crabitty_vt_core::Event::PromptMark {
                    kind, exit_code, ..
                } => Some((kind, exit_code)),
                _ => None,
            })
            .collect();
        let whole = marks(&view, bytes, bytes.len());
        let found: Vec<(PromptKind, Option<i32>)> = whole.iter().map(|m| (m.0, m.1)).collect();
        assert_eq!(found, engine, "the scanner and the engine disagree");
        assert_eq!(marks(&view, bytes, step), whole, "split at {step}");
        assert_eq!(marks(&view, bytes, 1), whole, "one byte at a time");
        let one = captured(execute, osc_max, bytes, bytes.len());
        let split = captured(execute, osc_max, bytes, step);
        assert_eq!(one, split, "capture split at {step}");
        // Each command's head and tail within their limits.
        let mut parts: std::collections::BTreeMap<u64, (usize, usize, bool)> = Default::default();
        for e in &one {
            match e {
                CaptureEvent::Data { capture, bytes, .. } => {
                    let p = parts.entry(*capture).or_default();
                    if p.2 {
                        p.1 += bytes.len()
                    } else {
                        p.0 += bytes.len()
                    }
                }
                CaptureEvent::Cut { capture, .. } => parts.entry(*capture).or_default().2 = true,
                _ => {}
            }
        }
        let limit = super::MIN_PART as usize;
        for (head, tail, cut) in parts.values() {
            if *cut {
                assert!(*head <= limit && *tail <= limit);
            } else {
                assert!(head + tail <= 2 * limit);
            }
        }
    }
}
