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
//! - Nothing parses the bytes again: the engine, which parses them anyway,
//!   reports where in the chunk it completed each prompt mark and screen
//!   switch, and whether it ends the chunk in its ground state
//!   ([`Terminal::capture_marks`]); a segment (`cut`) keeps head and tail
//!   between those offsets.
//!
//! Joining output to commands: a segment opens at each C mark the engine
//! reports, with the mark's row. The engine side, when it makes the
//! capture id for that mark, binds the segment by its row
//! ([`PaneCapture::bind`]). When the engine reported more than it keeps
//! for one chunk, the rest of that chunk attaches nothing: the segment then
//! open ends as a loss.
//!
//! **A pane the terminal connected with ssh** (one with a connection's
//! fact, [`PaneCapture::set_via`]): its host's marks are the main record,
//! and a host can forge them. So what lies outside commands keeps being
//! kept as slices after marks were seen (prompt and echo between an end
//! and the next start; a forged end followed by output is still kept), and
//! command output stays in its command's segment only, never twice. While
//! no marks come, an Enter typed while the primary screen shows cuts the
//! slice there ([`PaneCapture::enter_typed`]; the boundary only, the input
//! is never kept). More than [`MAX_MARKS_PER_SECOND`] command starts in a
//! second: the marks are not followed for the rest of that second and the
//! bytes go to slices ([`MarkFlood`]). Panes without the fact take none
//! of these paths: the reader thread's work for them is what it was.
//!
//! **Entries under a running command** ([`MarkNest`]): in a pane whose
//! shell signs its marks, marks without the secret that come while a
//! command the shell signed runs open and close entries under it. Each
//! entry's output is a segment of its own, from its start mark, bound to
//! the entry as a command's is; the running command's segment ends at the
//! first entry, so no byte is kept twice; what lies between entries, and
//! after the last until the command ends, is kept as slices, as in a pane
//! with a connection's fact (a program that forges entry marks cannot hide
//! bytes). A pane whose shell never signed takes none of these paths.

pub(crate) mod cut;
mod nest;
#[cfg(test)]
mod tests;

pub use nest::{MarkNest, MarkRoute};

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crabitty_vt_core::Terminal;
/// What the engine reports per chunk, and the mark kinds and row ids that
/// [`PaneCapture::bind`] takes.
pub use crabitty_vt_core::grid::{PromptKind, RowId};
pub use crabitty_vt_core::term::CaptureMark;

use crate::layout::PaneId;
use crate::plugins::{CaptureEvent, CaptureSink};

use cut::{Limits, Marker, Out, Seg};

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
/// Most command starts a second in a pane with a connection's fact; more
/// and the marks are not followed for the rest of that second.
pub const MAX_MARKS_PER_SECOND: u32 = 20;
/// The second of [`MAX_MARKS_PER_SECOND`].
pub const FLOOD_SECOND: Duration = Duration::from_secs(1);

/// The rule against a flood of command starts in a pane with a
/// connection's fact: more than [`MAX_MARKS_PER_SECOND`] in a second and
/// marks are not followed until that second ends. The capture, the window
/// and the session daemon each keep one per such pane and apply the same
/// rule to the same marks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MarkFlood {
    /// The start of the second being counted.
    since: Option<Instant>,
    /// Command starts in it.
    count: u32,
    /// Marks are not followed before this.
    until: Option<Instant>,
    /// Command starts not followed since the flood was last told.
    skipped: u64,
}

impl MarkFlood {
    /// A command start (OSC 133 C) at `now`: whether it is followed.
    pub fn start(&mut self, now: Instant) -> bool {
        if self.flooding(now) {
            self.skipped += 1;
            return false;
        }
        self.until = None;
        let since = match self.since {
            Some(s) if now.saturating_duration_since(s) < FLOOD_SECOND => s,
            _ => {
                self.count = 0;
                now
            }
        };
        self.since = Some(since);
        self.count += 1;
        if self.count > MAX_MARKS_PER_SECOND {
            self.until = Some(since + FLOOD_SECOND);
            self.skipped += 1;
            return false;
        }
        true
    }

    /// Whether marks are not followed at `now`.
    pub fn flooding(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| now < u)
    }

    /// When the flood that lasts ends, while some start was not followed
    /// and not told yet.
    pub fn ends(&self) -> Option<Instant> {
        self.until.filter(|_| self.skipped > 0)
    }

    /// The command starts not followed in a flood that is over at `now`,
    /// once; `None` while it lasts or when there was none.
    pub fn take_ended(&mut self, now: Instant) -> Option<u64> {
        (self.skipped > 0 && !self.flooding(now)).then(|| std::mem::take(&mut self.skipped))
    }
}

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
        /// The engine's record of its chunk overflowed: it can never be
        /// bound.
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
    /// Raw offset of the next byte (bytes seen since capture was switched
    /// on).
    pos: u64,
    /// The last ground position the engine reported.
    last_ground: u64,
    /// The engine was in ground state at the end of the last chunk.
    at_ground: bool,
    /// The alternate screen is active.
    alt: bool,
    /// Segments are numbered as they open.
    next_local: u64,
    /// The open segment and its number.
    cur: Option<(u64, Entry)>,
    /// Closed segments waiting for the pump, oldest first.
    queue: VecDeque<(u64, Entry)>,
    /// A C mark was seen: no more slices (in a pane with a connection's
    /// fact, slices go on between commands).
    marked: bool,
    /// The pane has a connection's fact.
    via: bool,
    /// The flood rule (panes with the fact only).
    flood: MarkFlood,
    /// Entries under a running command (panes without the fact).
    nest: MarkNest,
    /// An entry came under the running command: from then until that
    /// command ends, what lies outside entries goes to slices.
    nested: bool,
    /// The open segment is an entry's.
    entry: bool,
    size: (u16, u16),
    /// Capture ended for this pane (closed, or its engine replaced).
    ended: bool,
    /// Chunks whose record from the engine overflowed.
    overflows: u64,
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
#[derive(Clone, Debug)]
pub struct EngineView {
    /// The alternate screen is active.
    pub alt: bool,
    /// The parser is in its ground state.
    pub at_ground: bool,
    /// The size (columns, rows).
    pub size: (u16, u16),
}

impl Default for EngineView {
    fn default() -> Self {
        Self {
            alt: false,
            at_ground: true,
            size: (80, 24),
        }
    }
}

impl EngineView {
    /// Reads it from `t` (the caller holds the terminal lock).
    pub fn of(t: &Terminal) -> Self {
        let size = t.size();
        Self {
            alt: t.active_screen() == crabitty_vt_core::Screen::Alternate,
            at_ground: t.at_ground(),
            size: (size.cols, size.rows),
        }
    }
}

/// What the engine said about one chunk it parsed (read under the chunk's
/// own lock hold, after parsing).
#[derive(Clone, Copy, Debug)]
pub struct Chunk<'a> {
    /// The size it was parsed at (read before parsing).
    pub size: (u16, u16),
    /// Prompt marks and screen switches, with offsets into the chunk.
    pub marks: &'a [CaptureMark],
    /// More happened than `marks` holds.
    pub overflow: bool,
    /// The last offset in the chunk at which the parser was in its ground
    /// state.
    pub last_ground: Option<usize>,
    /// The parser is in its ground state after the chunk: with the pen's
    /// rendition and whether line drawing is in GL there.
    pub ground: Option<(crabitty_vt_core::Style, bool)>,
}

impl Chunk<'_> {
    /// What the engine reports for `t`'s last `advance` (the caller holds
    /// its lock), the chunk parsed at `size`.
    pub fn of(t: &Terminal, size: (u16, u16)) -> Chunk<'_> {
        let (marks, overflow) = t.capture_marks();
        Chunk {
            size,
            marks,
            overflow,
            last_ground: t.capture_last_ground(),
            ground: t.at_ground().then(|| {
                (
                    t.pen_style(),
                    t.gl_charset() == crabitty_vt_core::term::Charset::DecSpecialGraphics,
                )
            }),
        }
    }
}

/// The colour state at a checkpoint: a reset with the pen's rendition, and
/// line drawing into G0 when it is in force. At most [`MAX_SGR_BYTES`].
fn pen_bytes(style: &crabitty_vt_core::Style, line_drawing: bool) -> Vec<u8> {
    let mut s = String::new();
    crate::restore::push_sgr(&mut s, style);
    let mut out = s.into_bytes();
    out.truncate(MAX_SGR_BYTES - 3);
    if line_drawing {
        out.extend_from_slice(b"\x1b(0");
    }
    out
}

impl PaneCapture {
    /// Capture of pane `pane` from now, the engine showing `view`.
    pub fn new(pane: PaneId, hub: Arc<CaptureHub>, view: &EngineView) -> Arc<Self> {
        Arc::new(Self {
            pane,
            hub,
            inner: Mutex::new(PaneState {
                pos: 0,
                last_ground: 0,
                at_ground: view.at_ground,
                alt: view.alt,
                next_local: 0,
                cur: None,
                queue: VecDeque::new(),
                marked: false,
                via: false,
                flood: MarkFlood::default(),
                nest: MarkNest::default(),
                nested: false,
                entry: false,
                size: view.size,
                ended: false,
                overflows: 0,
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

    /// Whether the pane has a connection's fact (module comment): from
    /// the next chunk on, its slices follow that rule.
    pub fn set_via(&self, via: bool) {
        lock(&self.inner).via = via;
    }

    /// An Enter was typed into the pane: in a pane with a connection's
    /// fact where no marks came, while the primary screen shows, the open
    /// slice closes where the output stands now, so the next output starts
    /// the next slice. Only the boundary: nothing typed is kept.
    pub fn enter_typed(&self) {
        let now = Instant::now();
        let closed = {
            let mut st = lock(&self.inner);
            let slice = st
                .cur
                .as_ref()
                .is_some_and(|(_, e)| matches!(e.kind, Kind::Slice { .. }));
            if st.ended || !st.via || st.marked || st.alt || !slice {
                false
            } else {
                let end = st.last_ground;
                st.close_cur(&self.hub, end, now);
                true
            }
        };
        if closed {
            self.hub.sink.ready();
        }
    }

    /// The hub it belongs to.
    pub fn hub(&self) -> &Arc<CaptureHub> {
        &self.hub
    }

    /// One chunk of the pane's output and what the engine reported about
    /// it. On the reader thread; never waits for anyone.
    pub fn feed(&self, chunk: &[u8], engine: &Chunk<'_>) {
        if chunk.is_empty() {
            return;
        }
        let now = Instant::now();
        let ready = {
            let mut st = lock(&self.inner);
            if st.ended {
                return;
            }
            st.feed(&self.hub, chunk, engine, now)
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
            let end = st.last_ground;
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
        let pos = st.pos;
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
            let end = st.last_ground;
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
            let end = st.last_ground;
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
            let pos = st.pos;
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

    /// Chunks whose record from the engine overflowed.
    pub fn overflows(&self) -> u64 {
        lock(&self.inner).overflows
    }
}

impl PaneState {
    fn limits(hub: &Hub) -> Limits {
        hub.options().limits()
    }

    fn open(&mut self, hub: &Hub, kind: Kind, raw: u64, now: Instant) {
        let mut seg = Seg::new(Self::limits(hub), raw, now, self.size, self.alt);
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
                let pos = self.pos;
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

    fn feed(&mut self, hub: &Hub, chunk: &[u8], engine: &Chunk<'_>, now: Instant) -> bool {
        if engine.size != self.size {
            self.size = engine.size;
            if let Some((_, e)) = self.cur.as_mut() {
                e.seg.resize(engine.size.0, engine.size.1);
            }
        }
        let unmarked = hub.options().unmarked;
        let base = self.pos;
        let mut i = 0usize;
        for m in engine.marks {
            let after = match *m {
                CaptureMark::Prompt { after, .. } | CaptureMark::Screen { after, .. } => after,
            };
            let after = after.min(chunk.len()).max(i);
            self.push(hub, chunk, base, i, after, unmarked, now);
            i = after;
            self.handle(hub, base, m, now);
        }
        if engine.overflow {
            // The rest of this chunk is not followed: the open segment ends
            // as a loss here, and nothing opens before the next chunk.
            self.overflows += 1;
            let at = base + i as u64;
            if let Some((_, e)) = self.cur.as_mut() {
                e.seg.stop_keeping(hub, at, false);
            }
            let end = self.last_ground;
            self.close_cur(hub, end, now);
            self.at_ground = false;
            self.pos = base + chunk.len() as u64;
        } else {
            self.push(hub, chunk, base, i, chunk.len(), unmarked, now);
            self.pos = base + chunk.len() as u64;
            self.at_ground = engine.ground.is_some();
            if engine.ground.is_none()
                && let Some(g) = engine.last_ground
                && base + g as u64 > self.last_ground
            {
                self.last_ground = base + g as u64;
                if let Some((_, e)) = self.cur.as_mut() {
                    e.seg.ground(self.last_ground, None);
                }
            }
            if let Some((style, line)) = engine.ground {
                self.last_ground = self.pos;
                if let Some((_, e)) = self.cur.as_mut() {
                    let pen = || pen_bytes(&style, line);
                    e.seg.ground(self.pos, Some(&pen));
                }
            }
        }
        self.bound_unbound(hub);
        // Something the pump can take: bytes, or a segment closed.
        !self.queue.is_empty() || self.cur.is_some()
    }

    /// Bytes `chunk[from..to]` (raw offset `base` is `chunk[0]`) into the
    /// open segment, a slice opening first when one is due; cut at the
    /// head's limit.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        hub: &Hub,
        chunk: &[u8],
        base: u64,
        from: usize,
        to: usize,
        unmarked: bool,
        now: Instant,
    ) {
        if from >= to {
            return;
        }
        // Slices: a pane without marks when asked for; a pane with a
        // connection's fact also between commands once marks came; any
        // pane between the entries under a running command.
        let slicing = if self.via {
            unmarked || self.marked
        } else {
            (unmarked && !self.marked) || self.nested
        };
        if slicing && self.cur.is_none() && self.at_ground {
            self.open(
                hub,
                Kind::Slice {
                    id: None,
                    started: SystemTime::now(),
                    size: self.size,
                },
                base + from as u64,
                now,
            );
        }
        let Some((_, e)) = self.cur.as_mut() else {
            return;
        };
        e.seg.push(&chunk[from..to], base + from as u64, hub, now);
    }

    /// One mark or screen switch the engine reported (offsets into the
    /// chunk at raw `base`).
    fn handle(&mut self, hub: &Hub, base: u64, m: &CaptureMark, now: Instant) {
        let at = |o: Option<usize>, last: u64| o.map_or(last, |o| base + o as u64);
        match *m {
            CaptureMark::Prompt {
                kind,
                row,
                signed,
                before,
                after,
                ..
            } => {
                let before = at(before, self.last_ground);
                let after = base + after as u64;
                // After the terminator the parser is in ground again.
                self.last_ground = after;
                self.at_ground = true;
                // Entries under a running command (module comment); a pane
                // with a connection's fact has no shell of its own.
                if !self.via {
                    match self.nest.route(kind, signed, now) {
                        MarkRoute::Own => {
                            // A mark of the shell ends what was kept between
                            // the entries of the command that ran.
                            if self.nested && kind != PromptKind::CommandStart {
                                self.close_cur(hub, before, now);
                                self.nested = false;
                                self.entry = false;
                            }
                        }
                        MarkRoute::Skip => return,
                        MarkRoute::Inner => {
                            self.entry_mark(hub, kind, row, (before, after), now);
                            return;
                        }
                        MarkRoute::Flooded => {
                            // Not followed: an entry open when the flood
                            // began ends at its start, the bytes go on into
                            // a slice.
                            if kind == PromptKind::OutputStart {
                                self.start_entries(hub, before, now);
                                if self.entry {
                                    self.close_cur(hub, before, now);
                                    self.entry = false;
                                }
                            }
                            return;
                        }
                    }
                }
                // A flood in a pane with a connection's fact: the marks
                // are not followed, the bytes go on into the slice. A
                // command open when it began ends at its start.
                if self.via
                    && (if kind == PromptKind::OutputStart {
                        !self.flood.start(now)
                    } else {
                        self.flood.flooding(now)
                    })
                {
                    if kind == PromptKind::OutputStart
                        && self
                            .cur
                            .as_ref()
                            .is_some_and(|(_, e)| matches!(e.kind, Kind::Command { .. }))
                    {
                        self.close_cur(hub, before, now);
                    }
                    self.marked = true;
                    return;
                }
                match kind {
                    PromptKind::OutputStart => {
                        self.close_cur(hub, before, now);
                        self.marked = true;
                        self.open(
                            hub,
                            Kind::Command {
                                row: Some(row),
                                capture: None,
                                unpaired: false,
                                bound_at: None,
                            },
                            after,
                            now,
                        );
                    }
                    PromptKind::PromptStart | PromptKind::CommandEnd => {
                        if self
                            .cur
                            .as_ref()
                            .is_some_and(|(_, e)| matches!(e.kind, Kind::Command { .. }))
                        {
                            self.close_cur(hub, before, now);
                        }
                    }
                    PromptKind::CommandStart => {
                        if let Some((_, e)) = self.cur.as_mut() {
                            e.seg.ground(before, None);
                        }
                    }
                }
            }
            CaptureMark::Screen {
                alternate,
                before,
                after,
            } => {
                let before = at(before, self.last_ground);
                let after = base + after as u64;
                self.alt = alternate;
                self.last_ground = after;
                self.at_ground = true;
                if let Some((_, e)) = self.cur.as_mut() {
                    e.seg.ground(before, None);
                    e.seg.alt(alternate, before, after, now, hub);
                }
            }
        }
    }

    /// The first mark of an entry under the running command: that
    /// command's own segment ends at `before`, and from now on what lies
    /// between entries goes to slices.
    fn start_entries(&mut self, hub: &Hub, before: u64, now: Instant) {
        if !self.nested {
            self.close_cur(hub, before, now);
            self.nested = true;
            self.entry = false;
        }
    }

    /// A mark of an entry under the running command ([`MarkRoute::Inner`]):
    /// a start opens the entry's segment (bound by its row as a command's
    /// is), a prompt start or an end closes it.
    fn entry_mark(
        &mut self,
        hub: &Hub,
        kind: PromptKind,
        row: RowId,
        (before, after): (u64, u64),
        now: Instant,
    ) {
        self.start_entries(hub, before, now);
        match kind {
            PromptKind::OutputStart => {
                self.close_cur(hub, before, now);
                self.open(
                    hub,
                    Kind::Command {
                        row: Some(row),
                        capture: None,
                        unpaired: false,
                        bound_at: None,
                    },
                    after,
                    now,
                );
                self.entry = true;
            }
            PromptKind::PromptStart | PromptKind::CommandEnd => {
                if self.entry {
                    self.close_cur(hub, before, now);
                    self.entry = false;
                }
            }
            PromptKind::CommandStart => {
                if let Some((_, e)) = self.cur.as_mut() {
                    e.seg.ground(before, None);
                }
            }
        }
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

    /// At most [`MAX_UNBOUND`] segments wait for their command.
    fn bound_unbound(&mut self, hub: &Hub) {
        let mut n = self.queue.iter().filter(|(_, e)| e.unbound()).count()
            + usize::from(self.cur.as_ref().is_some_and(|(_, e)| e.unbound()));
        while n > MAX_UNBOUND {
            let Some(i) = self.queue.iter().position(|(_, e)| e.unbound()) else {
                break;
            };
            if let Some((_, mut e)) = self.queue.remove(i) {
                self.dropped += e.seg.total(self.pos);
                e.seg.release(hub);
            }
            n -= 1;
        }
    }

    fn bind(&mut self, hub: &Hub, row: RowId, capture: u64, now: Instant) -> bool {
        let pos = self.pos;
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
        let pos = self.pos;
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

/// The body of the cargo-fuzz target `capture_scan` (`crates/core/fuzz`),
/// also replayed over its seeds by `tests/fuzz_replay.rs`.
pub mod fuzz {
    use std::sync::Arc;

    use crabitty_vt_core::{Config, Size, Terminal};

    use super::{
        Budget, CaptureHub, CaptureMark, CaptureOptions, Chunk, EngineView, MAX_DATA_BYTES,
        MAX_SGR_BYTES, MIN_PART, PaneCapture, PromptKind, RowId,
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

    /// The engine's record of `bytes` fed in pieces of `step`: marks as
    /// (kind, row, exit, offset after) and screen switches as (alternate,
    /// offset after), offsets from the start of `bytes`; `None` when a
    /// piece overflowed.
    #[allow(clippy::type_complexity)]
    fn recorded(
        t: &mut Terminal,
        bytes: &[u8],
        step: usize,
    ) -> Option<(
        Vec<(PromptKind, RowId, Option<i32>, usize)>,
        Vec<(bool, usize)>,
    )> {
        t.set_capture(true);
        let (mut marks, mut screens) = (Vec::new(), Vec::new());
        let mut base = 0;
        for c in bytes.chunks(step.max(1)) {
            t.advance(c);
            let (list, overflow) = t.capture_marks();
            if overflow {
                return None;
            }
            for m in list {
                match *m {
                    CaptureMark::Prompt {
                        kind,
                        row,
                        exit_code,
                        before,
                        after,
                        ..
                    } => {
                        assert!(after <= c.len() && before.is_none_or(|b| b < after));
                        marks.push((kind, row, exit_code, base + after));
                    }
                    CaptureMark::Screen {
                        alternate,
                        before,
                        after,
                    } => {
                        assert!(after <= c.len() && before.is_none_or(|b| b < after));
                        screens.push((alternate, base + after));
                    }
                }
            }
            base += c.len();
        }
        Some((marks, screens))
    }

    /// What a pane's capture gives for `bytes` fed in pieces of `step`
    /// bytes, every command bound in order and everything closed.
    fn captured(execute: bool, osc_max: usize, bytes: &[u8], step: usize) -> Vec<CaptureEvent> {
        let options = CaptureOptions {
            head_bytes: MIN_PART,
            tail_bytes: MIN_PART,
            keep_fullscreen: false,
            unmarked: true,
        };
        let hub = CaptureHub::new(options, Arc::new(NoSink));
        let mut t = terminal(execute, osc_max);
        let pc = PaneCapture::new(PaneId(1), hub.clone(), &EngineView::of(&t));
        t.set_capture(true);
        let mut rows: Vec<RowId> = Vec::new();
        for c in bytes.chunks(step.max(1)) {
            let s = t.size();
            t.advance(c);
            for m in t.capture_marks().0 {
                if let CaptureMark::Prompt {
                    kind: PromptKind::OutputStart,
                    row,
                    ..
                } = m
                {
                    rows.push(*row);
                }
            }
            pc.feed(c, &Chunk::of(&t, (s.cols, s.rows)));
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
        out
    }

    /// Checks one capture's output: each part (head, tail) valid terminal
    /// input on its own, within its limits.
    fn check(events: &[CaptureEvent], execute: bool) {
        // capture → (head, tail, cut seen)
        let mut parts: std::collections::BTreeMap<u64, (Vec<u8>, Vec<u8>, bool)> =
            Default::default();
        for e in events {
            match e {
                CaptureEvent::Data { capture, bytes, .. } => {
                    assert!(bytes.len() <= MAX_DATA_BYTES);
                    let p = parts.entry(*capture).or_default();
                    if p.2 {
                        p.1.extend_from_slice(bytes);
                    } else {
                        p.0.extend_from_slice(bytes);
                    }
                }
                CaptureEvent::Cut { capture, sgr, .. } => {
                    assert!(sgr.len() <= MAX_SGR_BYTES);
                    parts.entry(*capture).or_default().2 = true;
                }
                _ => {}
            }
        }
        let limit = MIN_PART as usize;
        for (head, tail, cut) in parts.values() {
            if *cut {
                assert!(head.len() <= limit && tail.len() <= limit);
            } else {
                assert!(head.len() + tail.len() <= 2 * limit);
            }
            // A part is cut where the engine's grammar was between
            // sequences, so it is replayed in the grammar it began in: ANSI,
            // or VT52 when the stream had switched to it (DECANM reset).
            for part in [head, tail] {
                let ok = [&b""[..], b"\x1b[?2l"].iter().any(|mode| {
                    let mut t = terminal(execute, 1 << 20);
                    t.advance(mode);
                    t.advance(part);
                    t.at_ground()
                });
                assert!(ok, "a part ends inside a sequence or a character");
            }
        }
    }

    /// `capture_scan`: the first two bytes choose the C1 policy, the OSC
    /// cap and the chunking; the rest is the stream. The engine's record
    /// of marks and screen switches is the same however the stream is
    /// split and matches its events; a pane's capture keeps head and tail
    /// that are valid terminal input on their own, within their limits,
    /// for any chunking.
    pub fn capture_scan(data: &[u8]) {
        let Some((ctl, bytes)) = data.split_first_chunk::<2>() else {
            return;
        };
        let [a, b] = *ctl;
        let bytes = &bytes[..bytes.len().min(1 << 16)];
        let execute = a & 1 != 0;
        let osc_max = 256 + usize::from(a >> 1) * 4;
        let step = 1 + usize::from(b % 64);
        // The record, whole and split, against the engine's events.
        let mut t = terminal(execute, osc_max);
        let Some(whole) = recorded(&mut t, bytes, bytes.len()) else {
            return;
        };
        let events: Vec<(PromptKind, RowId, Option<i32>)> = t
            .drain_events()
            .filter_map(|e| match e {
                crabitty_vt_core::Event::PromptMark {
                    kind,
                    row,
                    exit_code,
                    ..
                } => Some((kind, row, exit_code)),
                _ => None,
            })
            .collect();
        let marks: Vec<_> = whole.0.iter().map(|m| (m.0, m.1, m.2)).collect();
        assert_eq!(marks, events, "the record and the events disagree");
        let mut t = terminal(execute, osc_max);
        if let Some(split) = recorded(&mut t, bytes, step) {
            assert_eq!(split, whole, "split at {step}");
        }
        // Capture: whole and split.
        for s in [bytes.len(), step] {
            check(&captured(execute, osc_max, bytes, s), execute);
        }
    }
}
