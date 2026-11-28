//! One segment of a pane's output (a command's, or a slice of an unmarked
//! pane): its head, its tail ring and the cut between them
//! (`docs/specs/plugins.md` section 26.3).
//!
//! Offsets: `raw` offsets count every byte of the pane's stream since
//! capture was switched on (the scanner's); `kept` offsets count the bytes
//! this segment keeps (in `marker` mode the bytes of a full-screen program
//! are not kept). The head is kept `[0, head_end)`, the tail
//! `[tail_start, kept)`.
//!
//! The head may be taken by the pump while the segment runs, but only up
//! to its last ground position and never into the last
//! [`NEWLINE_WINDOW`] below its limit, so the head can still end at a
//! newline there. Head and tail each begin and end at ground positions:
//! valid terminal input on their own.

use std::collections::VecDeque;
use std::time::Instant;

use super::scan::{Find, Found, Scanner};
use super::{Hub, MAX_DATA_BYTES};

/// The head ends at a newline when one is in this many bytes below its
/// limit.
pub(crate) const NEWLINE_WINDOW: u64 = 4 * 1024;
/// Most markers (resizes, full-screen spans) kept a part (head or tail);
/// the oldest are dropped beyond.
pub(crate) const MAX_MARKERS: usize = 256;
/// Saved scanner states in the tail ring: one every `tail / 32` bytes, at
/// least [`MIN_CHECKPOINT_GAP`] apart.
pub(crate) const CHECKPOINTS: u64 = 32;
/// The closest two saved states in the ring are.
pub(crate) const MIN_CHECKPOINT_GAP: u64 = 1024;

/// What a segment keeps, fixed when it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) head: u64,
    pub(crate) tail: u64,
    pub(crate) keep_fullscreen: bool,
}

/// Something in the kept stream between bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    Resize(u16, u16),
    Fullscreen { ms: u64, bytes: u64 },
}

/// What a segment gives the pump, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Out {
    Data(Vec<u8>),
    Cut { skipped: u64, sgr: Vec<u8> },
    Marker(Marker),
    Lost(u64),
}

/// The tail as found when the segment closed.
#[derive(Debug, Default)]
struct Tail {
    cut: Option<(u64, Vec<u8>)>,
    /// The size in force where the tail starts, when it differs from the
    /// one at the head's end.
    resize: Option<(u16, u16)>,
    /// The ring the tail is read from (kept offsets `pos` to its end).
    ring: Ring,
    /// The next kept offset to give.
    pos: u64,
    markers: VecDeque<(u64, Marker)>,
}

/// The tail ring: the newest `cap` kept bytes after the head. The buffer
/// grows as bytes come until it holds `cap`, then wraps.
#[derive(Debug, Default)]
struct Ring {
    buf: Vec<u8>,
    cap: usize,
    /// Kept offset of the next byte written (equal to the segment's
    /// `kept` while in tail mode).
    end: u64,
    /// Kept offset where the ring began (the head's end).
    begin: u64,
    /// The oldest kept offset still held.
    low: u64,
}

impl Ring {
    /// A ring of `cap` bytes from kept offset `at`, in `buf` (a buffer
    /// of an earlier segment, or a new one) when it is large enough.
    fn new(cap: usize, at: u64, mut buf: Vec<u8>) -> Self {
        buf.clear();
        if buf.capacity() < cap {
            // Reserved, not touched: pages come as bytes are written.
            buf = Vec::with_capacity(cap);
        }
        Self {
            buf,
            cap,
            end: at,
            begin: at,
            low: at,
        }
    }

    fn valid_from(&self) -> u64 {
        self.low.min(self.end)
    }

    fn index(&self, off: u64) -> usize {
        ((off - self.begin) % self.cap as u64) as usize
    }

    /// Writes `b`; returns how many more bytes the buffer holds now.
    fn write(&mut self, b: &[u8]) -> usize {
        let before = self.buf.len();
        if self.cap == 0 {
            return 0;
        }
        let mut rest = b;
        while !rest.is_empty() {
            let n = if self.buf.len() < self.cap {
                let n = rest.len().min(self.cap - self.buf.len());
                self.buf.extend_from_slice(&rest[..n]);
                n
            } else {
                let i = self.index(self.end);
                let n = rest.len().min(self.cap - i);
                self.buf[i..i + n].copy_from_slice(&rest[..n]);
                n
            };
            rest = &rest[n..];
            self.end += n as u64;
        }
        self.low = self.low.max(self.end.saturating_sub(self.cap as u64));
        self.buf.len() - before
    }

    /// The bytes from kept offset `from` (at or after `valid_from`) to the
    /// end, in order, as at most two pieces.
    fn slices(&self, from: u64) -> (&[u8], &[u8]) {
        let from = from.max(self.valid_from());
        if from >= self.end || self.cap == 0 {
            return (&[], &[]);
        }
        let i = self.index(from);
        let n = (self.end - from) as usize;
        if i + n <= self.cap {
            (&self.buf[i..i + n], &[])
        } else {
            (&self.buf[i..], &self.buf[..n - (self.cap - i)])
        }
    }

    /// Forgets the newest `n` bytes (the closing mark's own).
    fn unwrite(&mut self, n: u64) {
        self.end = self.end.saturating_sub(n).max(self.begin);
        if self.buf.len() < self.cap {
            // Not wrapped yet: the buffer holds exactly [begin, end).
            self.buf.truncate((self.end - self.begin) as usize);
        }
    }
}

/// Which part a [`Seg::take`] is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Head,
    Tail,
    Trailer,
    Done,
}

/// One segment.
#[derive(Debug)]
pub(crate) struct Seg {
    lim: Limits,
    pub(crate) opened: Instant,
    pub(crate) closed: Option<Instant>,
    pub(crate) last_output: Instant,
    pub(crate) start_raw: u64,
    end_raw: Option<u64>,
    /// The kept offset of the next byte.
    kept: u64,
    /// The current contiguous kept run: raw `run_raw` is kept `run_k`.
    run_raw: u64,
    run_k: u64,
    /// A full-screen span not kept (`marker` mode): since when, from which
    /// raw offset.
    excluded: Option<(Instant, u64)>,
    /// The alternate screen is active (also in `keep` mode).
    alt: bool,
    head: Vec<u8>,
    head_base: u64,
    head_ok: u64,
    head_end: Option<u64>,
    pre_cut: Option<Box<Scanner>>,
    head_markers: VecDeque<(u64, Marker)>,
    size_open: (u16, u16),
    size_now: (u16, u16),
    ring: Ring,
    checkpoints: VecDeque<(u64, Box<Scanner>)>,
    next_cp: u64,
    ring_markers: VecDeque<(u64, Marker)>,
    /// The size in force before the oldest ring marker.
    ring_floor_size: (u16, u16),
    /// The memory cap was reached at this raw offset: nothing after it
    /// is kept.
    capped_at: Option<u64>,
    tail: Option<Tail>,
    trailer: VecDeque<Out>,
    phase: Phase,
    /// Bytes this segment holds in the hub's count.
    held: usize,
    /// A buffer of an earlier segment for the ring.
    spare_ring: Vec<u8>,
}

impl Seg {
    /// A segment whose first byte is raw offset `raw`.
    pub(crate) fn new(lim: Limits, raw: u64, now: Instant, size: (u16, u16), alt: bool) -> Self {
        let mut s = Self {
            lim,
            opened: now,
            closed: None,
            last_output: now,
            start_raw: raw,
            end_raw: None,
            kept: 0,
            run_raw: raw,
            run_k: 0,
            excluded: None,
            alt,
            head: Vec::new(),
            head_base: 0,
            head_ok: 0,
            head_end: None,
            pre_cut: None,
            head_markers: VecDeque::new(),
            size_open: size,
            size_now: size,
            ring: Ring::default(),
            checkpoints: VecDeque::new(),
            next_cp: 0,
            ring_markers: VecDeque::new(),
            ring_floor_size: size,
            capped_at: None,
            tail: None,
            trailer: VecDeque::new(),
            phase: Phase::Head,
            held: 0,
            spare_ring: Vec::new(),
        };
        if alt && !lim.keep_fullscreen {
            s.excluded = Some((now, raw));
        }
        s
    }

    /// Every byte of the segment so far (or in all, once closed).
    pub(crate) fn total(&self, raw_now: u64) -> u64 {
        self.end_raw
            .unwrap_or(raw_now)
            .saturating_sub(self.start_raw)
    }

    /// The kept offset of raw offset `r` in the current run.
    fn kept_of(&self, r: u64) -> u64 {
        if self.excluded.is_some() {
            return self.kept;
        }
        if r >= self.run_raw {
            (self.run_k + (r - self.run_raw)).min(self.kept)
        } else {
            self.run_k
        }
    }

    /// How many raw bytes may be pushed before the next point where the
    /// segment needs the scanner's state (`None`: no such point).
    pub(crate) fn next_split(&self) -> Option<usize> {
        if self.closed.is_some() || self.capped_at.is_some() || self.excluded.is_some() {
            return None;
        }
        let target = match self.head_end {
            None => {
                let pre = self.lim.head.saturating_sub(NEWLINE_WINDOW);
                if self.pre_cut.is_none() && self.kept <= pre {
                    pre
                } else {
                    self.lim.head
                }
            }
            Some(_) => self.next_cp,
        };
        let n = target.saturating_sub(self.kept);
        Some(usize::try_from(n).unwrap_or(usize::MAX).max(1))
    }

    /// Bytes of the stream at raw offsets `[raw0, raw0 + b.len())`, after
    /// which the scanner `scan` stands.
    pub(crate) fn push(&mut self, b: &[u8], raw0: u64, scan: &Scanner, hub: &Hub, now: Instant) {
        if b.is_empty() || self.closed.is_some() {
            return;
        }
        self.last_output = now;
        if self.capped_at.is_some() || self.excluded.is_some() {
            return;
        }
        // The memory cap: what does not fit is counted, not kept.
        let grow = match self.head_end {
            None => b.len(),
            Some(_) => b.len().min(self.ring.cap - self.ring.buf.len()),
        };
        if grow > 0 && !hub.reserve(grow) {
            self.capped_at = Some(raw0);
            return;
        }
        self.held += grow;
        match self.head_end {
            None => {
                // Small first; the whole head once it grows past that, so
                // a long command's head is never copied by a regrowth.
                let need = self.head.len() + b.len();
                if need > self.head.capacity() {
                    let small = 64 * 1024;
                    let want = if need <= small {
                        small
                    } else {
                        self.lim.head as usize
                    };
                    self.head.reserve_exact(want.max(need) - self.head.len());
                }
                self.head.extend_from_slice(b);
                self.kept += b.len() as u64;
            }
            Some(_) => {
                let added = self.ring.write(b);
                if added < grow {
                    hub.release(grow - added);
                    self.held -= grow - added;
                }
                self.kept = self.ring.end;
                self.drop_old_ring_state();
            }
        }
        if self.head_end.is_none() {
            let ground = self.kept_of(scan.last_ground());
            let cap = self.lim.head.saturating_sub(NEWLINE_WINDOW);
            self.head_ok = self.head_ok.max(ground.min(cap));
        }
    }

    /// The segment reached a split point (see [`Seg::next_split`]); `scan`
    /// stands at it.
    pub(crate) fn at_split(&mut self, scan: &Scanner, hub: &Hub) {
        if self.closed.is_some() || self.capped_at.is_some() || self.excluded.is_some() {
            return;
        }
        match self.head_end {
            None => {
                let pre = self.lim.head.saturating_sub(NEWLINE_WINDOW);
                if self.pre_cut.is_none() && self.kept >= pre && self.kept < self.lim.head {
                    let mut s = scan.clone();
                    s.rebase(self.kept);
                    self.pre_cut = Some(Box::new(s));
                }
                if self.kept >= self.lim.head {
                    self.end_head(scan, hub);
                }
            }
            Some(_) => {
                if self.kept >= self.next_cp {
                    self.checkpoint(scan);
                }
            }
        }
    }

    fn checkpoint(&mut self, scan: &Scanner) {
        let mut s = scan.clone();
        s.rebase(self.kept);
        self.checkpoints.push_back((self.kept, Box::new(s)));
        let gap = (self.lim.tail / CHECKPOINTS).max(MIN_CHECKPOINT_GAP);
        self.next_cp = self.kept + gap;
        self.drop_old_ring_state();
    }

    /// Forgets saved states and markers older than the ring holds.
    fn drop_old_ring_state(&mut self) {
        let from = self.ring.valid_from();
        while self.checkpoints.len() > 1 && self.checkpoints.get(1).is_some_and(|c| c.0 <= from) {
            self.checkpoints.pop_front();
        }
        while self.checkpoints.front().is_some_and(|c| c.0 < from) {
            self.checkpoints.pop_front();
        }
        while self.ring_markers.front().is_some_and(|m| m.0 < from) {
            if let Some((_, Marker::Resize(c, r))) = self.ring_markers.pop_front() {
                self.ring_floor_size = (c, r);
            }
        }
    }

    /// The head reached its limit: it ends at the last ground newline in
    /// the last [`NEWLINE_WINDOW`] below it, else at its last ground
    /// position (never before what the pump may already have taken); the
    /// rest moves to the tail ring.
    fn end_head(&mut self, scan: &Scanner, hub: &Hub) {
        let limit = self.kept;
        let mut end = self.head_ok;
        if let Some(pre) = self.pre_cut.take() {
            let from = pre.pos();
            let mut s = *pre;
            let mut out = Vec::new();
            let lo = (from - self.head_base) as usize;
            let bytes = &self.head[lo.min(self.head.len())..];
            let mut at = 0;
            let mut newline = None;
            while let Some(p) = s.scan_find(&bytes[at..], &mut out, Find::GroundNewline) {
                at += p;
                newline = Some(from + at as u64);
                out.clear();
            }
            let ground = s.last_ground();
            end = match newline {
                Some(n) => n,
                None if ground >= from && ground <= limit => ground,
                None => end,
            };
            end = end.max(self.head_ok);
        }
        self.head_end = Some(end);
        self.head_ok = end;
        // The ring takes the bytes after the head's end.
        let cap = usize::try_from(self.lim.tail).unwrap_or(usize::MAX);
        let buf = std::mem::take(&mut self.spare_ring);
        self.ring = Ring::new(cap, end, buf);
        let cut = ((end - self.head_base) as usize).min(self.head.len());
        let moved: Vec<u8> = self.head.split_off(cut);
        self.held -= moved.len();
        hub.release(moved.len());
        let added = self.ring.write(&moved);
        if hub.reserve(added) {
            self.held += added;
        } else {
            self.ring = Ring::new(cap, end, Vec::new());
            self.capped_at = Some(scan.pos());
        }
        self.kept = self.ring.end.max(end);
        while self.head_markers.back().is_some_and(|m| m.0 > end) {
            if let Some(m) = self.head_markers.pop_back() {
                self.ring_markers.push_front(m);
            }
        }
        self.ring_floor_size = self.size_at_head_end();
        self.next_cp = self.kept;
        self.checkpoint(scan);
    }

    fn size_at_head_end(&self) -> (u16, u16) {
        self.head_markers
            .iter()
            .rev()
            .find_map(|(_, m)| match m {
                Marker::Resize(c, r) => Some((*c, *r)),
                Marker::Fullscreen { .. } => None,
            })
            .unwrap_or(self.size_open)
    }

    fn marker(&mut self, m: Marker) {
        let list = if self.head_end.is_none() {
            &mut self.head_markers
        } else {
            &mut self.ring_markers
        };
        if list.len() >= MAX_MARKERS
            && let Some((_, Marker::Resize(c, r))) = list.pop_front()
            && self.head_end.is_some()
        {
            self.ring_floor_size = (c, r);
        }
        let list = if self.head_end.is_none() {
            &mut self.head_markers
        } else {
            &mut self.ring_markers
        };
        list.push_back((self.kept, m));
    }

    /// The pane's size changed.
    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        if self.closed.is_some() || (cols, rows) == self.size_now {
            return;
        }
        self.size_now = (cols, rows);
        if self.capped_at.is_none() {
            self.marker(Marker::Resize(cols, rows));
        }
    }

    /// The alternate screen became active or inactive by the sequence
    /// that began after ground position `before` and ended at `at` (raw
    /// offsets).
    pub(crate) fn alt(&mut self, on: bool, before: u64, at: u64, now: Instant, hub: &Hub) {
        if self.closed.is_some() || on == self.alt {
            return;
        }
        self.alt = on;
        if self.lim.keep_fullscreen {
            return;
        }
        if on {
            // The switch itself is not kept either: the kept bytes stay
            // on the primary screen.
            let from = before.max(self.start_raw);
            if self.capped_at.is_none_or(|c| c > from) {
                self.cut_back(from, hub);
            }
            self.excluded = Some((now, from));
        } else if let Some((since, from)) = self.excluded.take() {
            self.run_raw = at;
            self.run_k = self.kept;
            if self.capped_at.is_none() {
                self.marker(Marker::Fullscreen {
                    ms: millis(now.saturating_duration_since(since)),
                    bytes: at.saturating_sub(from),
                });
            }
        }
    }

    /// Forgets the kept bytes after raw offset `raw` (a ground position
    /// of the current run): they were a mark's or a switch to the
    /// alternate screen.
    fn cut_back(&mut self, raw: u64, hub: &Hub) {
        let end_k = self.kept_of(raw);
        let extra = self.kept.saturating_sub(end_k);
        if extra == 0 {
            return;
        }
        match self.head_end {
            None => {
                let keep = (end_k.saturating_sub(self.head_base) as usize).min(self.head.len());
                let n = self.head.len() - keep;
                self.head.truncate(keep);
                self.held -= n;
                hub.release(n);
                self.head_ok = self.head_ok.min(end_k);
            }
            Some(_) => {
                let before = self.ring.end - self.ring.valid_from();
                self.ring.unwrite(extra);
                let after = self.ring.end - self.ring.valid_from();
                let n = usize::try_from(before.saturating_sub(after)).unwrap_or(0);
                let n = n.min(self.held);
                self.held -= n;
                hub.release(n);
            }
        }
        self.kept = end_k;
        self.head_markers.retain(|m| m.0 <= end_k);
        self.ring_markers.retain(|m| m.0 <= end_k);
    }

    /// Closes the segment: its bytes end at raw offset `end_raw` (the last
    /// ground position before the closing mark). Finds the tail.
    pub(crate) fn close(&mut self, end_raw: u64, now: Instant, hub: &Hub) {
        if self.closed.is_some() {
            return;
        }
        let end_raw = end_raw.max(self.start_raw);
        self.closed = Some(now);
        // A full-screen span still open: its marker comes last.
        let open_span = self
            .excluded
            .take()
            .map(|(since, from)| Marker::Fullscreen {
                ms: millis(now.saturating_duration_since(since)),
                bytes: end_raw.saturating_sub(from),
            });
        // Forget kept bytes after the end (the closing mark's own).
        if open_span.is_none() && self.capped_at.is_none_or(|c| c > end_raw) {
            self.cut_back(end_raw, hub);
        }
        self.end_raw = Some(end_raw);
        self.pre_cut = None;
        match self.head_end {
            None => {
                self.head_end = Some(self.kept);
                self.head_ok = self.kept;
            }
            Some(head_end) => self.find_tail(head_end),
        }
        if let Some(m) = open_span {
            self.trailer.push_back(Out::Marker(m));
        }
        if let Some(c) = self.capped_at
            && c < end_raw
        {
            self.trailer.push_back(Out::Lost(end_raw - c));
        }
    }

    /// The tail of a closed segment whose head ended at `head_end`.
    fn find_tail(&mut self, head_end: u64) {
        let from = self.ring.valid_from();
        let mut tail = Tail::default();
        if from <= head_end {
            // The ring never overflowed: no cut.
            tail.pos = head_end;
            tail.markers = std::mem::take(&mut self.ring_markers);
        } else {
            let start = self
                .checkpoints
                .iter()
                .find(|c| c.0 >= from)
                .and_then(|(o, s)| {
                    let (a, b) = self.ring.slices(*o);
                    let mut out: Vec<Found> = Vec::new();
                    for target in [Find::GroundNewline, Find::Ground] {
                        let mut s1 = (**s).clone();
                        if let Some(p) = s1.scan_find(a, &mut out, target) {
                            return Some((o + p as u64, s1));
                        }
                        if let Some(p) = s1.scan_find(b, &mut out, target) {
                            return Some((o + (a.len() + p) as u64, s1));
                        }
                        out.clear();
                    }
                    None
                });
            let (start, sgr) = match start {
                Some((t, s)) => {
                    let mut sgr = Vec::new();
                    s.sgr_prefix(&mut sgr);
                    (t, sgr)
                }
                None => (self.ring.end, Vec::new()),
            };
            tail.pos = start;
            tail.cut = Some((start - head_end, sgr));
            let mut size = self.ring_floor_size;
            while let Some((o, m)) = self.ring_markers.pop_front() {
                if o < start {
                    if let Marker::Resize(c, r) = m {
                        size = (c, r);
                    }
                } else {
                    tail.markers.push_back((o, m));
                    break;
                }
            }
            tail.markers.extend(self.ring_markers.drain(..));
            if size != self.size_at_head_end() {
                tail.resize = Some(size);
            }
        }
        // The ring's bytes now live in the tail.
        tail.ring = std::mem::take(&mut self.ring);
        self.checkpoints.clear();
        self.tail = Some(tail);
    }

    /// Gives what is ready, up to `max_bytes` of data and `max_events`
    /// items, appending to `out`. Returns whether everything was given
    /// (closed and nothing left).
    pub(crate) fn take(
        &mut self,
        max_bytes: &mut usize,
        max_events: &mut usize,
        hub: &Hub,
        out: &mut Vec<Out>,
    ) -> bool {
        loop {
            if *max_events == 0 {
                return false;
            }
            match self.phase {
                Phase::Head => {
                    let limit = if self.closed.is_some() {
                        self.head_end.unwrap_or(self.kept)
                    } else {
                        self.head_ok
                    };
                    let at = self.head_base;
                    if let Some(&(o, m)) = self.head_markers.front()
                        && o <= at
                        && o <= limit
                    {
                        self.head_markers.pop_front();
                        out.push(Out::Marker(m));
                        *max_events -= 1;
                        continue;
                    }
                    let stop = self.head_markers.front().map_or(limit, |m| m.0.min(limit));
                    if at < stop {
                        if *max_bytes == 0 {
                            return false;
                        }
                        let n = ((stop - at) as usize)
                            .min(MAX_DATA_BYTES)
                            .min(*max_bytes)
                            .min(self.head.len());
                        if n == 0 {
                            return false;
                        }
                        let data: Vec<u8> = self.head.drain(..n).collect();
                        self.head_base += n as u64;
                        self.held -= n;
                        hub.release(n);
                        *max_bytes -= n;
                        *max_events -= 1;
                        out.push(Out::Data(data));
                        continue;
                    }
                    if self.closed.is_none() {
                        return false;
                    }
                    self.head.clear();
                    self.phase = Phase::Tail;
                }
                Phase::Tail => {
                    let Some(t) = self.tail.as_mut() else {
                        self.phase = Phase::Trailer;
                        continue;
                    };
                    if let Some((skipped, sgr)) = t.cut.take() {
                        out.push(Out::Cut { skipped, sgr });
                        *max_events -= 1;
                        continue;
                    }
                    if let Some((c, r)) = t.resize.take() {
                        out.push(Out::Marker(Marker::Resize(c, r)));
                        *max_events -= 1;
                        continue;
                    }
                    let at = t.pos;
                    if let Some(&(o, m)) = t.markers.front()
                        && o <= at
                    {
                        t.markers.pop_front();
                        out.push(Out::Marker(m));
                        *max_events -= 1;
                        continue;
                    }
                    let left = (t.ring.end.saturating_sub(t.pos)) as usize;
                    if left > 0 {
                        if *max_bytes == 0 {
                            return false;
                        }
                        let stop = t
                            .markers
                            .front()
                            .map_or(left, |m| ((m.0 - at) as usize).min(left));
                        let piece = t.ring.slices(t.pos).0;
                        let n = stop.min(MAX_DATA_BYTES).min(*max_bytes).min(piece.len());
                        let data = piece[..n].to_vec();
                        t.pos += n as u64;
                        let r = n.min(self.held);
                        self.held -= r;
                        hub.release(r);
                        *max_bytes -= n;
                        *max_events -= 1;
                        out.push(Out::Data(data));
                        continue;
                    }
                    while let Some((_, m)) = t.markers.pop_front() {
                        self.trailer.push_front(Out::Marker(m));
                    }
                    self.tail = None;
                    self.phase = Phase::Trailer;
                }
                Phase::Trailer => match self.trailer.pop_front() {
                    Some(o) => {
                        out.push(o);
                        *max_events -= 1;
                    }
                    None => {
                        self.phase = Phase::Done;
                        hub.release(std::mem::take(&mut self.held));
                        return true;
                    }
                },
                Phase::Done => return true,
            }
        }
    }

    /// Kept bytes not given yet (what is lost when the segment is given
    /// up).
    pub(crate) fn undelivered(&self) -> u64 {
        let head = self.head.len() as u64;
        let ring = if self.tail.is_none() && self.head_end.is_some() {
            self.ring.end - self.ring.valid_from().min(self.ring.end)
        } else {
            0
        };
        let tail = self
            .tail
            .as_ref()
            .map_or(0, |t| t.ring.end.saturating_sub(t.pos));
        head + ring + tail
    }

    /// Keeps nothing from raw offset `raw` on (the bytes after it become
    /// one loss when the segment closes); with `drop_kept` what was kept
    /// goes too.
    pub(crate) fn stop_keeping(&mut self, hub: &Hub, raw: u64, drop_kept: bool) {
        if self.capped_at.is_none_or(|c| c > raw) {
            self.capped_at = Some(raw);
        }
        if drop_kept {
            self.release(hub);
            if let Some(end) = self.end_raw {
                // Closed already: all it holds is one loss.
                self.trailer.clear();
                let lost = end.saturating_sub(raw);
                if lost > 0 {
                    self.trailer.push_back(Out::Lost(lost));
                }
            }
            self.head_base = self.kept;
            self.head_ok = self.kept;
            self.head_markers.clear();
            self.ring_markers.clear();
        }
    }

    /// Buffers of an earlier segment (empty, their capacity kept), so a
    /// busy pane does not allocate new memory for every command.
    pub(crate) fn give_buffers(&mut self, mut head: Vec<u8>, ring: Vec<u8>) {
        head.clear();
        self.head = head;
        self.spare_ring = ring;
    }

    /// This segment's buffers, for the next one (it keeps nothing more).
    pub(crate) fn take_buffers(&mut self) -> [Vec<u8>; 2] {
        let ring = match self.tail.take() {
            Some(t) => t.ring.buf,
            None => std::mem::take(&mut self.ring.buf),
        };
        let ring = if ring.capacity() > 0 {
            ring
        } else {
            std::mem::take(&mut self.spare_ring)
        };
        [std::mem::take(&mut self.head), ring]
    }

    /// Drops everything kept.
    pub(crate) fn release(&mut self, hub: &Hub) {
        hub.release(std::mem::take(&mut self.held));
        self.head = Vec::new();
        self.ring = Ring::default();
        self.tail = None;
        self.checkpoints.clear();
        self.pre_cut = None;
    }
}

fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}
