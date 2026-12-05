//! The terminal's echo of typed keys, kept out of what plugins record
//! (recordings and stored command output). The screen still shows it.
//!
//! On Linux and macOS the terminal echoes a key when it arrives, not when
//! a program reads it, so keys typed ahead of a password prompt are
//! echoed while echo is still on. The pane's writer tells an
//! [`EchoLedger`] what it wrote, with the terminal's echo settings before
//! and after the write and the output position from which its echo can
//! appear ([`EchoLedger::written`]); the reader tells it how much output
//! it read ([`EchoLedger::read`]); and before a chunk of output reaches
//! the recording and capture taps, [`EchoLedger::holes`] names the byte
//! ranges of that chunk that are the echo, which are left out. A line a
//! shell reads with echo on (between the prompt marks that frame a
//! command line) is kept ([`keeps_echo`]). Windows echoes only inside a
//! line-mode read, so nothing is marked there.
//!
//! The switch is process-wide ([`set_hidden`], the setting
//! `[plugins] hide_typed_echo`), so that no plugin can turn it off for
//! itself.
//!
//! # How echo is found
//!
//! Each write becomes one expectation: the pieces of echo the terminal
//! will write for it (the model in `echo/model.rs`), tied to the output
//! position from which they can appear. Typed text must match exactly;
//! formatting (`^X`, newlines, rubs, tabs) is dropped where it appears and
//! skipped where it does not. Expectations are matched in the order they
//! were written. Matching is greedy: a wrong match drops output equal to
//! what was typed, so what is stored stays the same or loses more, never
//! less.
//!
//! - An expectation starts only where the bytes that follow (up to 16, or
//!   to the end of the chunk, or to its own end) match it, so program
//!   output that merely begins like the typed text is kept.
//! - Once started, other output may come between its pieces (a terminal
//!   writes long echo in batches, and a program's output can fall between
//!   them). If a partial match breaks and the start of the expected text
//!   shows up again within its first 256 bytes, matching starts over from
//!   the beginning; the bytes already dropped stay dropped.
//! - Limits: echo must start within 1 s and 16 KiB of output after its
//!   position; each later byte must follow within 1 s and 4 KiB; at most
//!   64 KiB of echo is expected per pane at a time (the rest is counted,
//!   not hidden). An expectation that runs out is abandoned: its echo, if
//!   it comes, is kept.
//! - An expectation is "sure" when the flags read before its write had
//!   echo on, and so did the reading after it where there is one. One that is not may never come (the program
//!   turned echo off in the instant of the write); a later expectation
//!   that matches retires it. A sure one is waited for until its limits
//!   run out.
//! - A signal character (`^C`) makes the terminal throw away output not
//!   read yet, echo included: what came before it may or may not appear.
//!
//! The pane tells the ledger about a write before the bytes reach the
//! terminal (the echo can come microseconds after the write), with the
//! flags read before it. When those had echo off, it may read the flags
//! again after the write and, if echo is on then, tell the same bytes a
//! second time with both readings: the second telling replaces the first.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_pty::EchoModes;

mod model;

use model::{Accept, LineModel, Out, Piece, Shape};

/// The setting, on by default as `[plugins] hide_typed_echo` is.
static HIDDEN: AtomicBool = AtomicBool::new(true);

/// Turns leaving the echo out on or off for every pane of this process
/// (the setting `[plugins] hide_typed_echo`). Takes effect at the next
/// write and the next chunk.
pub fn set_hidden(on: bool) {
    HIDDEN.store(on, Ordering::Release);
}

/// Whether the echo is left out ([`set_hidden`]).
#[must_use]
pub fn hidden() -> bool {
    HIDDEN.load(Ordering::Acquire)
}

/// How long echo may take to start, and the most time between two of its
/// bytes.
const SLACK_TIME: Duration = Duration::from_secs(1);
/// The most output between an expectation's position and its first byte.
const START_SLACK: u64 = 16 * 1024;
/// The most output between two bytes of one expectation.
const PIECE_SLACK: u64 = 4 * 1024;
/// The most expected echo a pane holds at a time, in bytes.
const MAX_EXPECTED: usize = 64 * 1024;
/// The most expectations a pane holds at a time.
const MAX_PENDING: usize = 4096;
/// A broken match starts over only within this many matched bytes.
const RESTART_MAX: usize = 256;
/// How many following bytes must match for an expectation to start (or
/// to go on after other output).
const LOOKAHEAD: usize = 16;

/// Where the shell's prompt marks (OSC 133) say the output stream is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// No mark seen yet, or the pane has no shell integration.
    #[default]
    Unknown,
    /// After the prompt started (`A`) and before the command line (`B`).
    Prompt,
    /// The command line (after `B`, before `C`): echo here is kept.
    CommandLine,
    /// A command's output (after `C`, before `D`).
    Output,
    /// After a command ended (`D`) and before the next prompt.
    Ended,
}

impl Phase {
    /// Where the stream is after `marks` (in order).
    #[must_use]
    pub fn after(self, marks: &[PromptMark]) -> Self {
        marks.last().map_or(self, |m| match m {
            PromptMark::PromptStart => Self::Prompt,
            PromptMark::CommandStart => Self::CommandLine,
            PromptMark::OutputStart => Self::Output,
            PromptMark::CommandEnd => Self::Ended,
        })
    }
}

/// One prompt mark (OSC 133) in a chunk of output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptMark {
    /// `A`: the prompt starts.
    PromptStart,
    /// `B`: the command line starts.
    CommandStart,
    /// `C`: the command's output starts.
    OutputStart,
    /// `D`: the command ended.
    CommandEnd,
}

/// Whether echo in a chunk is kept: the stream was on a command line
/// (between `B` and `C`) at the chunk's start, and the chunk holds no
/// `A`, `C` or `D` mark. A shell without a line editor reads its command
/// line with echo on; that echo is the command line. Everywhere else
/// (after `D`, in a command's output, in a pane without marks) echo is
/// left out.
#[must_use]
pub fn keeps_echo(phase: Phase, marks: &[PromptMark]) -> bool {
    phase == Phase::CommandLine
        && !marks.iter().any(|m| {
            matches!(
                m,
                PromptMark::PromptStart | PromptMark::OutputStart | PromptMark::CommandEnd
            )
        })
}

/// What a ledger did, for tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EchoCounts {
    /// Expectations whose typed text was all found (and left out unless
    /// it was on a command line).
    pub matched: u64,
    /// Expectations given up with typed text not found: their limits ran
    /// out, or a later expectation matched first. Their echo, if it came
    /// later, was kept.
    pub abandoned: u64,
    /// Broken partial matches that started over.
    pub restarted: u64,
    /// Bytes of expected echo not held because the pane already expected
    /// 64 KiB: their echo is kept.
    pub over_budget: u64,
}

/// What one byte does to an expectation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// It is echo; the expectation goes on at this piece and offset.
    Hole(usize, usize),
    /// Nothing the expectation still needs: it is complete.
    Done,
    /// Not this expectation's echo.
    Miss,
}

/// The echo one write should produce.
struct Expect {
    pieces: Vec<Piece>,
    /// The piece matching is at, and the offset into it.
    at: usize,
    off: usize,
    /// The earliest output position of its echo.
    anchor: u64,
    /// When it was written.
    written: Instant,
    /// Both flag readings had echo on.
    sure: bool,
    /// Bytes matched since it (re)started; 0: not started.
    matched: usize,
    /// Other output came since its last match.
    gap: bool,
    /// Where and when it last matched.
    last_pos: u64,
    last_time: Instant,
    /// Its share of the budget.
    size: usize,
}

impl Expect {
    fn started(&self) -> bool {
        self.matched > 0
    }

    /// Output byte `b` from piece `at`, offset `off`.
    fn step(&self, mut at: usize, mut off: usize, b: u8) -> Step {
        loop {
            let Some(p) = self.pieces.get(at) else {
                return Step::Done;
            };
            match p.accept(off, b) {
                Accept::More(n) => return Step::Hole(at, n),
                Accept::Complete => return Step::Hole(at + 1, 0),
                Accept::Reject if p.skippable(off) => {
                    at += 1;
                    off = 0;
                }
                Accept::Reject => return Step::Miss,
            }
        }
    }

    /// The state after `chunk[i]` when it is echo of this expectation from
    /// piece `at`, offset `off`, and the bytes after it go on matching (up
    /// to [`LOOKAHEAD`] of them, the end of the chunk, or the end of the
    /// expectation).
    fn fits(&self, at: usize, off: usize, chunk: &[u8], i: usize) -> Option<(usize, usize)> {
        let Step::Hole(a0, o0) = self.step(at, off, chunk[i]) else {
            return None;
        };
        let (mut a, mut o) = (a0, o0);
        for &b in chunk.iter().skip(i + 1).take(LOOKAHEAD - 1) {
            if a >= self.pieces.len() {
                break;
            }
            match self.step(a, o, b) {
                Step::Hole(na, no) => (a, o) = (na, no),
                Step::Done => break,
                Step::Miss => return None,
            }
        }
        Some((a0, o0))
    }

    /// Whether typed text is still to come.
    fn wants_text(&self) -> bool {
        self.pieces.iter().skip(self.at).any(|p| !p.optional)
    }

    fn take(&mut self, (at, off): (usize, usize), pos: u64, now: Instant) {
        self.at = at;
        self.off = off;
        self.matched += 1;
        self.gap = false;
        self.last_pos = pos;
        self.last_time = now;
    }

    fn complete(&self) -> bool {
        self.at >= self.pieces.len()
    }

    /// Too old at `now`.
    fn expired(&self, now: Instant) -> bool {
        let since = if self.started() {
            self.last_time
        } else {
            self.written
        };
        now.saturating_duration_since(since) > SLACK_TIME
    }

    /// Too far from output position `pos`.
    fn too_far(&self, pos: u64) -> bool {
        if self.started() {
            pos.saturating_sub(self.last_pos) > PIECE_SLACK
        } else {
            pos.saturating_sub(self.anchor) > START_SLACK
        }
    }

    /// A flush may have thrown its echo away: nothing of it is needed.
    fn relax(&mut self) {
        for p in &mut self.pieces {
            p.optional = true;
        }
        self.sure = false;
    }
}

/// The last write told, so that the same bytes told again (with the
/// flags read after the write) replace it instead of doubling it.
#[derive(Default)]
struct Told {
    anchor: u64,
    bytes: Vec<u8>,
    /// The line model before the bytes were fed.
    model: LineModel,
    /// Whether the telling added an expectation (the last in the queue).
    pushed: bool,
    /// Told before the write with echo off: the writer may tell it again
    /// with the reading after the write.
    again: bool,
}

impl Drop for Told {
    // The bytes are what was typed: not left behind in freed memory.
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

/// What one pane expects to come back as echo, and where.
#[derive(Default)]
pub struct EchoLedger {
    queue: VecDeque<Expect>,
    model: LineModel,
    told: Option<Told>,
    /// The last flags read, for a reading that failed.
    last: Option<EchoModes>,
    /// Bytes the reader read so far.
    read: u64,
    /// Bytes of expected echo held.
    expected: usize,
    counts: EchoCounts,
}

impl std::fmt::Debug for EchoLedger {
    // Never the expected bytes: they are what was typed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EchoLedger")
            .field("pending", &self.queue.len())
            .field("read", &self.read)
            .field("counts", &self.counts)
            .finish_non_exhaustive()
    }
}

impl EchoLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty ledger whose echo is shaped as `flavour`'s driver shapes
    /// it (tests of the other system's shapes).
    #[cfg(test)]
    fn with_flavour(flavour: model::Flavour) -> Self {
        Self {
            model: LineModel::new(flavour),
            ..Self::default()
        }
    }

    /// Whether the writer should read the echo settings and the output
    /// position around its writes: only while the echo is left out
    /// ([`hidden`]) and `taps_active` (a recording or capture is on).
    #[must_use]
    pub fn wanted(&self, taps_active: bool) -> bool {
        self.wanted_with(hidden(), taps_active)
    }

    /// [`EchoLedger::wanted`] with the switch given.
    fn wanted_with(&self, on: bool, taps_active: bool) -> bool {
        taps_active && on
    }

    /// The writer writes (or just wrote) `bytes` to the program; it may
    /// tell this before the bytes reach the terminal. `before` and `after`
    /// are the terminal's echo settings read just before and just after
    /// the write (`after` is `None` when told before the write; either is
    /// `None` where a reading failed, and the last flags read stand in);
    /// `anchor` is the earliest output position at which this write's
    /// echo can appear (the bytes read so far plus the bytes waiting to be
    /// read, read in that order); `now` is when it was told. Bytes written
    /// with echo off in both readings expect nothing, but still change the
    /// line the terminal holds. The same bytes at the same anchor told
    /// again right after (with the reading after the write) replace the
    /// first telling.
    pub fn written(
        &mut self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) {
        self.written_with(hidden(), bytes, before, after, anchor, now);
    }

    /// [`EchoLedger::written`] with the switch given.
    fn written_with(
        &mut self,
        on: bool,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) {
        if !on || bytes.is_empty() {
            return;
        }
        self.expire(now);
        // Told again: undo the first telling.
        let again = after.is_some();
        if let Some(t) = self
            .told
            .take_if(|t| again && t.again && t.anchor == anchor && t.bytes == bytes)
        {
            self.model = t.model.clone();
            if t.pushed
                && self
                    .queue
                    .back()
                    .is_some_and(|e| !e.started() && e.anchor == anchor)
                && let Some(e) = self.queue.pop_back()
            {
                self.expected = self.expected.saturating_sub(e.size);
            }
        }
        let mut told = Told {
            anchor,
            bytes: bytes.to_vec(),
            model: self.model.clone(),
            pushed: false,
            again: after.is_none() && !before.or(self.last).is_some_and(|m| m.echo),
        };
        let pushed_before = self.queue.len();
        self.feed_and_expect(bytes, before, after, anchor, now);
        told.pushed = self.queue.len() > pushed_before;
        self.told = Some(told);
    }

    fn feed_and_expect(
        &mut self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) {
        // Told before the write, the reading before it is all there is.
        let sure = before.is_some_and(|m| m.echo) && after.is_none_or(|m| m.echo);
        let b = before.or(self.last);
        let a = after.or(b);
        if a.is_some() {
            self.last = a;
        }
        let (Some(b), Some(a)) = (b, a) else {
            // The flags were never read: nothing can be told.
            return;
        };
        // The flags the terminal most likely handled the bytes with.
        let m = if a.echo || !b.echo { a } else { b };
        let mut out = Out::default();
        for &c in bytes {
            self.model.feed(c, &m, &mut out);
        }
        if out.flushed {
            for e in &mut self.queue {
                e.relax();
            }
        }
        if !(a.echo || b.echo) || out.pieces.is_empty() {
            return;
        }
        let mut pieces = out.pieces;
        if self.queue.len() >= MAX_PENDING {
            self.counts.over_budget += pieces.iter().map(Piece::size).sum::<usize>() as u64;
            return;
        }
        // Up to the budget: what fits of the first piece that does not
        // fit is kept when it is text, the rest is counted.
        let room = MAX_EXPECTED.saturating_sub(self.expected);
        let mut size = 0;
        let mut keep = pieces.len();
        let mut over = 0;
        for (k, p) in pieces.iter_mut().enumerate() {
            if size + p.size() <= room {
                size += p.size();
                continue;
            }
            keep = k;
            let fit = room - size;
            if let Shape::Exact(v) = &mut p.shape
                && fit > 0
            {
                over += v.len() - fit;
                v.truncate(fit);
                size += fit;
                keep = k + 1;
            }
            break;
        }
        over += pieces[keep..].iter().map(Piece::size).sum::<usize>();
        pieces.truncate(keep);
        self.counts.over_budget += over as u64;
        if pieces.is_empty() {
            return;
        }
        self.expected += size;
        self.queue.push_back(Expect {
            pieces,
            at: 0,
            off: 0,
            anchor,
            written: now,
            sure,
            matched: 0,
            gap: false,
            last_pos: anchor,
            last_time: now,
            size,
        });
    }

    /// The reader read `n` more bytes of output.
    pub fn read(&mut self, n: usize) {
        self.read = self.read.saturating_add(n as u64);
    }

    /// The bytes the reader read so far ([`EchoLedger::read`]): the first
    /// half of a write's anchor.
    #[must_use]
    pub fn read_so_far(&self) -> u64 {
        self.read
    }

    /// Expectations still waiting for their echo.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// What the ledger did so far.
    #[must_use]
    pub fn counts(&self) -> EchoCounts {
        self.counts
    }

    /// `(matched, abandoned)`: expectations whose typed text was all found
    /// (and left out), and expectations given up with typed text not
    /// found (their limits of 1 s and 16 KiB to start, or 1 s and 4 KiB
    /// between bytes, ran out, or a later expectation matched first). A
    /// non-zero abandoned count in a test means echo that came late or in
    /// a shape the model did not expect, which was then kept.
    #[must_use]
    pub fn counters(&self) -> (u64, u64) {
        (self.counts.matched, self.counts.abandoned)
    }

    /// The byte ranges of `chunk` that are echo to leave out, appended to
    /// `out` in order and without overlaps. `pos` is the output position
    /// of the chunk's first byte (counted as [`EchoLedger::read`] counts);
    /// `phase` where the prompt marks said the stream was at the chunk's
    /// start; `marks` the marks inside the chunk, in order; `now` when the
    /// chunk was read. Expectations that waited too long are dropped here.
    /// Echo the prompt-mark rule keeps ([`keeps_echo`]) is matched all the
    /// same, so that it is not looked for again later, but named as no
    /// hole.
    pub fn holes(
        &mut self,
        chunk: &[u8],
        pos: u64,
        phase: Phase,
        marks: &[PromptMark],
        now: Instant,
        out: &mut Vec<Range<usize>>,
    ) {
        self.holes_with(hidden(), chunk, pos, phase, marks, now, out);
    }

    /// [`EchoLedger::holes`] with the switch given.
    #[allow(clippy::too_many_arguments)]
    fn holes_with(
        &mut self,
        on: bool,
        chunk: &[u8],
        pos: u64,
        phase: Phase,
        marks: &[PromptMark],
        now: Instant,
        out: &mut Vec<Range<usize>>,
    ) {
        if self.queue.is_empty() {
            return;
        }
        if !on {
            self.queue.clear();
            self.expected = 0;
            return;
        }
        self.expire(now);
        let keep = keeps_echo(phase, marks);
        let first = out.len();
        for i in 0..chunk.len() {
            if self.queue.is_empty() {
                break;
            }
            if !self.advance(chunk, i, pos.saturating_add(i as u64), now) || keep {
                continue;
            }
            let joins = out.len() > first && out.last().is_some_and(|r| r.end == i);
            match out.last_mut() {
                Some(r) if joins => r.end = i + 1,
                _ => out.push(i..i + 1),
            }
        }
    }

    /// Whether `chunk[i]`, at output position `p`, is echo.
    fn advance(&mut self, chunk: &[u8], i: usize, p: u64, now: Instant) -> bool {
        let b = chunk[i];
        loop {
            let Some(e) = self.queue.front_mut() else {
                return false;
            };
            if p < e.anchor {
                return false;
            }
            if e.too_far(p) {
                self.retire();
                continue;
            }
            if !e.started() || e.gap {
                // Starting, or going on after other output: the bytes
                // after it must match too.
                if let Some(next) = e.fits(e.at, e.off, chunk, i) {
                    e.take(next, p, now);
                    return self.after_take();
                }
                // Nothing it still needs (formatting only): it is done.
                if e.step(e.at, e.off, b) == Step::Done {
                    self.retire();
                    continue;
                }
            } else {
                match e.step(e.at, e.off, b) {
                    Step::Hole(at, off) => {
                        e.take((at, off), p, now);
                        return self.after_take();
                    }
                    Step::Done => {
                        self.retire();
                        continue;
                    }
                    Step::Miss => {}
                }
            }
            if e.started() {
                // A broken match: the start of the expected text again
                // starts it over.
                if e.matched < RESTART_MAX
                    && let Some(next) = e.fits(0, 0, chunk, i)
                {
                    e.matched = 0;
                    e.take(next, p, now);
                    self.counts.restarted += 1;
                    return self.after_take();
                }
                e.gap = true;
                return false;
            }
            if e.sure {
                return false;
            }
            // An expectation that may never come: a later one that takes
            // this byte retires it (and every one before it that may
            // never come either).
            let mut found = None;
            for (k, x) in self.queue.iter().enumerate().skip(1) {
                if p >= x.anchor && !x.too_far(p) && x.fits(x.at, x.off, chunk, i).is_some() {
                    found = Some(k);
                    break;
                }
                if x.sure {
                    break;
                }
            }
            let Some(k) = found else {
                return false;
            };
            for _ in 0..k {
                self.retire();
            }
        }
    }

    /// After a byte was taken by the first expectation: retire it when
    /// complete.
    fn after_take(&mut self) -> bool {
        if self.queue.front().is_some_and(Expect::complete) {
            self.retire();
        }
        true
    }

    /// Drops the first expectation, counting it.
    fn retire(&mut self) {
        let Some(e) = self.queue.pop_front() else {
            return;
        };
        self.expected = self.expected.saturating_sub(e.size);
        if e.wants_text() {
            self.counts.abandoned += 1;
        } else if e.started() {
            self.counts.matched += 1;
        }
    }

    /// Drops the expectations at the front that waited too long.
    fn expire(&mut self, now: Instant) {
        while self.queue.front().is_some_and(|e| e.expired(now)) {
            self.retire();
        }
    }
}

#[cfg(test)]
mod tests;
