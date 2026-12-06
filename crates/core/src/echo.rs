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
//! # What is certain
//!
//! Each write (at most 256 bytes: the writer cuts a paste into pieces)
//! becomes one expectation: the pieces of echo the terminal will write for
//! it (the model in `echo/model.rs`), tied to the output position from
//! which they can appear. Typed text must match exactly; formatting (`^X`,
//! newlines, rubs, tabs) is dropped where it appears and skipped where it
//! does not. The echo of a write comes after its position and after the
//! echo of the writes before it, in order, but it can be cut anywhere: a
//! terminal whose input is full echoes a paste a few bytes at a time as
//! the program reads, and the program's output falls between the pieces,
//! even inside a line. macOS also loses echo when output is not read as
//! fast as it comes: the stream then lacks runs of it. Every decision is
//! made on the chunk in hand (its bytes go to the recording at once), so
//! a decision near a chunk's end can be taken on fewer bytes and undone by
//! the next chunk. Matching is greedy: a wrong match drops output equal to
//! what was typed.
//!
//! # How echo is found
//!
//! Expectations are matched in order, from the first one (the head).
//!
//! - **Starting.** An expectation starts only where the bytes that follow
//!   (16 of them, or to its own end) match it, so program output that
//!   merely begins like the typed text is kept. Cut short by the chunk's
//!   end, the start is taken on what there is and must be confirmed by the
//!   next bytes; if, while it waits, the bytes match the expectation as a
//!   start again, the first start was wrong and is given up (the bytes
//!   already dropped stay dropped).
//! - **Going on.** A byte that continues the match directly is echo. After
//!   other output, the match goes on where the next bytes continue it in
//!   place: one byte of typed text is enough, and so are formatting bytes
//!   that complete the formatting before the next typed text (a newline's
//!   echo can come alone between two lines of a program's output). A place
//!   further on is taken instead where the bytes stop matching in place at
//!   once and match there for sure, or where the chunk ends after fewer
//!   than 4 of them and more match there (a byte of echo that was lost can
//!   equal the byte that comes next). An expectation whose text is all
//!   found waits for its formatting the same way.
//! - **In a row.** When an expectation is complete, the next one goes on
//!   from it as if they were one (its echo follows straight on) if it was
//!   told within 4 KiB of output and a second of that end and the flags
//!   read for it had echo on.
//! - **Picking up the place again.** When the next bytes do not continue
//!   in place, the expected echo is searched, forward from there (from up
//!   to 16 bytes back over typed text when the bytes just taken may have
//!   been program output) and on into the later expectations, at most
//!   1024 places, for where the stream goes on. Such a jump starts at
//!   typed text (a program's newline looks like the echo's) and needs 16
//!   matching bytes, 8 where they reach the end of what is expected. A
//!   place further on is taken only where it matches further than every
//!   nearer place that was not enough, the place the echo was due at
//!   among them: lines that begin alike match as far wherever they stand
//!   (a run showed the first eight bytes of a line, cut off by a program's
//!   output, taken as the same eight bytes of a later line that happened
//!   to end what had been told so far). The
//!   typed text among the bytes just before (kept, or taken on trust,
//!   since the last byte taken for sure) counts toward them where those
//!   bytes are the echo expected just before the place, so echo that comes
//!   a byte or two per chunk is found again. Cut short by the chunk's end,
//!   4 are taken on trust and must be confirmed as a start is. A jump past
//!   an expectation gives that one up: the echo of a later write comes
//!   after the echo of the earlier ones, so the earlier echo is over.
//!   This search runs on the pane's reader path for every byte that does
//!   not continue the match, so its cost is bounded: a place in typed
//!   text whose byte differs from the output byte costs one comparison, a
//!   place in formatting none, and at most 2048 bytes are compared past
//!   the first at the places looked at (echo that repeats itself, such as
//!   a line of `=`, matches a few bytes at many places; past that bound a
//!   farther place is not found, and the echo there is kept until the
//!   match is found again).
//! - **One that may never come.** An expectation is "sure" when the flags
//!   read before its write had echo on, and so did the reading after it
//!   where there is one. One that is not may never come (the program
//!   turned echo off in the instant of the write); a later expectation
//!   that starts retires it, as does one after an expectation whose typed
//!   text is all found.
//! - **Limits.** Echo must start within 1 s and 16 KiB of output after its
//!   position; each later byte must follow within 1 s and 4 KiB; at most
//!   64 KiB of echo is expected per pane at a time (the rest is counted,
//!   not hidden). An expectation that runs out is abandoned: its echo, if
//!   it comes, is kept.
//! - A signal character (`^C`) makes the terminal throw away output not
//!   read yet, echo included: what came before it may or may not appear.
//!
//! # What is promised
//!
//! - **No stall.** Every expectation ends within its limits (1 s, and 4
//!   KiB or 16 KiB of output); one whose echo was lost is passed over as
//!   soon as later echo is found.
//! - **Echo that all arrives** (Linux, and macOS while it loses nothing),
//!   cut anywhere and read in chunks cut anywhere, with program output
//!   between its pieces: once an expectation has started, or goes on from
//!   the one before it, every byte of its echo is left out. Where program
//!   output's first byte equals the next typed byte, that byte is taken
//!   instead and the echo still found (up to 16 bytes back). A newline's
//!   echo and a program's newline side by side may change places: one of
//!   the two is left out.
//! - **Echo the system lost** (a run showed macOS losing part of a long
//!   paste's echo when output is not read as fast as it comes; the writer
//!   there now paces a paste so that its echo is read as it comes, below,
//!   and what follows is for where that wait ran out): the echo
//!   after each place where it resumes is left out again once 4 of its
//!   bytes have come with nothing between them (or 8, where fewer than 16
//!   of the expected bytes are left); until then its bytes are kept:
//!   usually at most three at each place, and a stretch of fewer than 16
//!   bytes between two losses can be kept whole. Where many parts were
//!   lost and the lines of a paste begin alike, a jump on so few bytes can
//!   pick the wrong line, and more is kept until the place is found again.
//!   A newline there may be kept or taken from program output.
//! - **Program output lost.** Program output is left out only where it
//!   equals what was typed: at most the bytes a start or a jump took on
//!   trust at a chunk's end, a byte or a few that continue a match in place
//!   after other output (or that follow the end of one write's echo when
//!   the next goes on from it), and the bytes taken before a match is
//!   found again up to 16 bytes back.
//!
//! The pane tells the ledger about a write before the bytes reach the
//! terminal (the echo can come microseconds after the write), with the
//! flags read before it. When those had echo off, it may read the flags
//! again after the write and, if echo is on then, tell the same bytes a
//! second time with both readings: the second telling replaces the first.
//! It must be the same bytes at the same anchor, also after a write that
//! took only part of them (the writer then writes the rest of them alone
//! before it tells anything else); other bytes are a new telling, and the
//! line the terminal holds would then have the first bytes in it twice.
//!
//! [`EchoLedger::written`] numbers the expectation it adds, and
//! [`EchoLedger::echoed`] says when its echo was read: on macOS the
//! writer waits for that before it writes the next piece of a paste
//! (`pane/gated.rs`).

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
/// How many following bytes must match for an expectation to start, or
/// for matching to pick up its place again.
const LOOKAHEAD: usize = 16;
/// The fewest bytes a jump cut short by the chunk's end is taken on (it
/// must then be confirmed).
const JUMP_TAIL: usize = 4;
/// The fewest bytes a jump that reaches the end of what is expected needs.
const JUMP_END: usize = 8;
/// How far back over typed text a broken match may be taken again.
const BACK: usize = 16;
/// How many places in the expected echo a jump looks at.
const WINDOW: usize = 1024;
/// How many bytes a jump compares at the places it looks at, past their
/// first byte: echo that repeats itself (a line of `=`, indentation)
/// matches a few bytes at many places, and must not cost much more than
/// other echo on the pane's reader path.
const DEPTH: usize = 2 * WINDOW;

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
    /// out, or later echo was found first. Their echo, if it came later,
    /// was kept.
    pub abandoned: u64,
    /// Times matching picked up its place again: a jump in the expected
    /// echo, or a match taken at a chunk's end and found wrong.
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

/// What one byte does to the queue, from an expectation on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QStep {
    /// It is echo of expectation `.0`, which goes on at piece `.1`, offset
    /// `.2`; `.3`: it is typed text (not formatting).
    Hole(usize, usize, usize, bool),
    /// Nothing more is expected from there.
    End,
    /// Not the echo expected there.
    Miss,
}

/// Why a run of matching bytes stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunEnd {
    /// It reached [`LOOKAHEAD`] bytes.
    Cap,
    /// The chunk ended.
    Chunk,
    /// Nothing more is expected from there.
    End,
    /// A byte that is not the echo expected there.
    Miss,
}

/// How far the bytes from one of a chunk go on matching from a place in
/// the expected echo (at most [`LOOKAHEAD`] of them).
#[derive(Clone, Copy, Debug)]
struct Run {
    len: usize,
    /// Of them, typed text.
    text: usize,
    /// The first is typed text.
    text_first: bool,
    end: RunEnd,
    /// It stopped at a piece's start (formatting completed).
    boundary: bool,
    /// It reached the end of the expectation it started in.
    own_end: bool,
    /// Where it stopped: expectation, piece, offset, and the output
    /// position of the next byte.
    stop: (usize, usize, usize, u64),
}

impl Run {
    /// What a start on this run still needs to be sure: `Some(0)` sure,
    /// `Some(n)` taken on trust (cut by the chunk's end), `None` no start.
    fn start_need(&self) -> Option<usize> {
        if self.len >= LOOKAHEAD || (self.len > 0 && self.own_end) {
            Some(0)
        } else if self.len > 0 && self.end == RunEnd::Chunk {
            Some(LOOKAHEAD - self.len)
        } else {
            None
        }
    }
}

/// Where a byte is taken: expectation `k`, piece `at`, offset `off`, with
/// `need` more bytes to confirm it; `jump`: a jump in the expected echo;
/// `weak`: in place after other output, on as little as one byte.
#[derive(Clone, Copy, Debug)]
struct Take {
    k: usize,
    at: usize,
    off: usize,
    need: usize,
    jump: bool,
    weak: bool,
}

/// The echo one write should produce.
#[derive(Clone)]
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
    /// Bytes matched.
    taken: usize,
    /// It goes on from the expectation before it (whose echo it follows
    /// straight on).
    chained: bool,
    /// Counted as matched (its typed text is all found).
    counted: bool,
    /// Other output came since its last match.
    gap: bool,
    /// Where and when it last matched (or the one before it ended).
    last_pos: u64,
    last_time: Instant,
    /// Where its latest stretch of directly following bytes started, and
    /// whether it holds typed text.
    run_from: (usize, usize),
    run_text: bool,
    /// Its share of the budget.
    size: usize,
    /// Its number, as [`EchoLedger::written`] returned it.
    seq: u64,
}

impl Expect {
    fn started(&self) -> bool {
        self.taken > 0 || self.chained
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

    /// Whether the byte that left matching at `(at, off)` was typed text:
    /// the piece that took it is the one before a piece's start.
    fn took_text(&self, at: usize, off: usize) -> bool {
        let piece = if off == 0 {
            at.checked_sub(1)
        } else {
            Some(at)
        };
        let Some(p) = piece.and_then(|p| self.pieces.get(p)) else {
            return false;
        };
        !p.optional
    }

    /// Whether typed text is still to come.
    fn wants_text(&self) -> bool {
        self.pieces.iter().skip(self.at).any(|p| !p.optional)
    }

    fn complete(&self) -> bool {
        self.at >= self.pieces.len()
    }

    /// Expected bytes from `(at, off)` to its end.
    fn left_from(&self, at: usize, off: usize) -> usize {
        let rest: usize = self.pieces.iter().skip(at).map(Piece::size).sum();
        if at < self.pieces.len() {
            rest.saturating_sub(off)
        } else {
            rest
        }
    }

    /// Where matching was up to [`BACK`] bytes ago, over typed text only
    /// and not before the start of its latest stretch.
    fn back(&self) -> (usize, usize) {
        let (mut at, mut off) = (self.at, self.off);
        let mut n = BACK;
        while n > 0 && (at, off) > self.run_from {
            if off > 0 {
                if self.pieces.get(at).is_none_or(|p| p.optional) {
                    break;
                }
                let step = off.min(n);
                off -= step;
                n -= step;
            } else {
                let Some(prev) = at.checked_sub(1) else {
                    break;
                };
                let Some(p) = self.pieces.get(prev) else {
                    break;
                };
                if p.optional {
                    break;
                }
                at = prev;
                off = p.size();
            }
        }
        if (at, off) < self.run_from {
            self.run_from
        } else {
            (at, off)
        }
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

/// Counts an expectation that leaves the ledger.
fn count(counts: &mut EchoCounts, e: &Expect) {
    if e.counted {
        return;
    }
    if e.wants_text() {
        counts.abandoned += 1;
    } else if e.taken > 0 {
        counts.matched += 1;
    }
}

/// A match taken on trust at a chunk's end, until the next bytes confirm
/// it: what the front of the queue was before it, to go back to.
struct Undo {
    /// Bytes that must still go on matching for it to stand.
    need: usize,
    /// The other state's front of the queue: before the match, the
    /// expectations it passed over (not counted yet) and the one it was
    /// taken in, as they were.
    front: Vec<Expect>,
    /// How many expectations at the queue's front belong to the state in
    /// the queue.
    cur: usize,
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
    /// A match taken on trust at a chunk's end.
    undo: Option<Undo>,
    /// Where and when the last complete expectation ended (the next one
    /// may go on from there).
    last_done: Option<(u64, Instant)>,
    /// The bytes just before the byte being judged since one was taken
    /// for sure (the last `recent_len` of them), and the output position
    /// after them.
    recent: [u8; LOOKAHEAD - 1],
    recent_len: usize,
    recent_end: u64,
    /// The byte just judged was taken in place on as little as one byte,
    /// or is one of the few right after such a byte: it does not end the
    /// bytes in a row ([`EchoLedger::behind`]).
    weak: bool,
    /// How many more bytes in a row after one taken in place on as little
    /// as one byte count as weak.
    shaky: usize,
    /// The number the next expectation gets.
    next_seq: u64,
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
    ///
    /// Returns the number of the expectation the telling added, if it
    /// added one, for [`EchoLedger::echoed`].
    pub fn written(
        &mut self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) -> Option<u64> {
        self.written_with(hidden(), bytes, before, after, anchor, now)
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
    ) -> Option<u64> {
        if !on || bytes.is_empty() {
            return None;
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
                    .is_some_and(|e| e.taken == 0 && e.anchor == anchor)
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
        let seq = self.feed_and_expect(bytes, before, after, anchor, now);
        told.pushed = seq.is_some();
        self.told = Some(told);
        seq
    }

    /// Whether the echo of the expectation numbered `seq` (as
    /// [`EchoLedger::written`] returned it) no longer waits to be read:
    /// its typed text was all found, or it left the ledger (matched,
    /// given up, passed over, replaced, or every expectation dropped
    /// because the switch went off). A match taken on trust at a chunk's
    /// end counts once the next bytes confirm it.
    #[must_use]
    pub fn echoed(&self, seq: u64) -> bool {
        let held_back = self.undo.iter().flat_map(|u| u.front.iter());
        !self
            .queue
            .iter()
            .chain(held_back)
            .any(|e| e.seq == seq && e.wants_text())
    }

    /// Feeds `bytes` to the line model and adds their expectation, if
    /// they expect echo: its number.
    fn feed_and_expect(
        &mut self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) -> Option<u64> {
        // Told before the write, the reading before it is all there is.
        let sure = before.is_some_and(|m| m.echo) && after.is_none_or(|m| m.echo);
        let b = before.or(self.last);
        let a = after.or(b);
        if a.is_some() {
            self.last = a;
        }
        let (Some(b), Some(a)) = (b, a) else {
            // The flags were never read: nothing can be told.
            return None;
        };
        // The flags the terminal most likely handled the bytes with.
        let m = if a.echo || !b.echo { a } else { b };
        let mut out = Out::default();
        for &c in bytes {
            self.model.feed(c, &m, &mut out);
        }
        if out.flushed {
            // A match taken on trust stands: what it would go back to may
            // have been thrown away too.
            self.commit();
            for e in &mut self.queue {
                e.relax();
            }
        }
        if !(a.echo || b.echo) || out.pieces.is_empty() {
            return None;
        }
        let mut pieces = out.pieces;
        if self.held() >= MAX_PENDING {
            self.counts.over_budget += pieces.iter().map(Piece::size).sum::<usize>() as u64;
            return None;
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
            return None;
        }
        self.expected += size;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.queue.push_back(Expect {
            pieces,
            at: 0,
            off: 0,
            anchor,
            written: now,
            sure,
            taken: 0,
            chained: false,
            counted: false,
            gap: false,
            last_pos: anchor,
            last_time: now,
            run_from: (0, 0),
            run_text: false,
            size,
            seq,
        });
        // The first in line, told soon after the one before it ended: it
        // may go on from there.
        if self.queue.len() == 1
            && self.undo.is_none()
            && let Some((p, t)) = self.last_done
            && now.saturating_duration_since(t) <= SLACK_TIME
        {
            self.chain(p, now);
        }
        Some(seq)
    }

    /// Expectations held, those a match taken on trust passed over
    /// included.
    fn held(&self) -> usize {
        let passed = self.undo.as_ref().map_or(0, |u| u.front.len());
        self.queue.len() + passed.saturating_sub(1)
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
    /// between bytes, ran out, or later echo was found first). A non-zero
    /// abandoned count in a test means echo that came late, was lost, or
    /// came in a shape the model did not expect.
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
            self.undo = None;
            self.last_done = None;
            self.expected = 0;
            return;
        }
        self.expire(now);
        let keep = keeps_echo(phase, marks);
        let first = out.len();
        if pos != self.recent_end {
            self.recent_len = 0;
        }
        for (i, &b) in chunk.iter().enumerate() {
            if self.queue.is_empty() {
                break;
            }
            let p = pos.saturating_add(i as u64);
            let hole = self.advance(chunk, i, p, now);
            self.remember(b, hole);
            self.recent_end = p.saturating_add(1);
            if !hole || keep {
                continue;
            }
            let joins = out.len() > first && out.last().is_some_and(|r| r.end == i);
            match out.last_mut() {
                Some(r) if joins => r.end = i + 1,
                _ => out.push(i..i + 1),
            }
        }
    }

    /// Keeps the last bytes in a row since one was taken for sure
    /// ([`EchoLedger::behind`]).
    fn remember(&mut self, b: u8, hole: bool) {
        if hole && self.undo.is_none() && !self.weak {
            self.recent_len = 0;
        } else if self.recent_len < self.recent.len() {
            self.recent[self.recent_len] = b;
            self.recent_len += 1;
        } else {
            self.recent.copy_within(1.., 0);
            if let Some(last) = self.recent.last_mut() {
                *last = b;
            }
        }
    }

    /// Whether `chunk[i]`, at output position `p`, is echo.
    fn advance(&mut self, chunk: &[u8], i: usize, p: u64, now: Instant) -> bool {
        let b = chunk[i];
        self.weak = false;
        loop {
            let Some(h) = self.queue.front() else {
                return false;
            };
            if p < h.anchor {
                return false;
            }
            if h.too_far(p) {
                self.retire();
                continue;
            }
            let (at, off) = (h.at, h.off);
            if h.started() && !h.gap {
                if let QStep::Hole(..) = self.step_q(0, at, off, b, p) {
                    if self.shaky > 0 {
                        self.shaky -= 1;
                        self.weak = true;
                    }
                    return self.take(0, at, off, chunk, i, p, now, 0, false);
                }
                // Other output: from here on the match goes on only where
                // the bytes show it.
                if let Some(h) = self.queue.front_mut() {
                    h.gap = true;
                }
            }
            let Some(h) = self.queue.front() else {
                return false;
            };
            // Not started and nothing it still needs (formatting only):
            // it is done.
            if !h.started() && h.step(h.at, h.off, b) == Step::Done {
                self.retire();
                continue;
            }
            if let Some(t) = self.decide(chunk, i, p) {
                if t.jump {
                    self.counts.restarted += 1;
                }
                self.weak = t.weak;
                self.shaky = if t.weak { JUMP_TAIL - 1 } else { 0 };
                return self.take(t.k, t.at, t.off, chunk, i, p, now, t.need, true);
            }
            if self.undo.is_some() {
                // A match taken on trust: where this byte fits the state
                // before it, that match was wrong.
                self.swap();
                if let Some(t) = self.decide(chunk, i, p) {
                    self.undo = None;
                    self.counts.restarted += 1;
                    self.weak = t.weak;
                    self.shaky = if t.weak { JUMP_TAIL - 1 } else { 0 };
                    return self.take(t.k, t.at, t.off, chunk, i, p, now, t.need, true);
                }
                self.swap();
            }
            return false;
        }
    }

    /// Where `chunk[i]` (after other output, or with the head not
    /// started) is taken, if anywhere. Changes nothing.
    fn decide(&self, chunk: &[u8], i: usize, p: u64) -> Option<Take> {
        let h = self.queue.front()?;
        if h.started() {
            // In place: one byte of typed text, or formatting completed.
            let r = self.run(0, h.at, h.off, chunk, i, p);
            let fits = r.text > 0 || matches!(r.end, RunEnd::Chunk | RunEnd::Cap) || r.boundary;
            if r.len > 0 && fits {
                // Cut short by a byte that does not go on: where the bytes
                // match for sure further on, and on more bytes than here,
                // the place was lost and these bytes only happen to be the
                // next ones expected. Cut short by the chunk's end on fewer
                // bytes than a jump needs: a jump on more bytes is the
                // better guess. Either way the bytes before count on both
                // sides, and a place further on that matches no further
                // than this one never wins: lines that begin alike match
                // as far wherever they stand, and this is where the echo
                // was due.
                let here = r.len + self.behind(0, h.at, h.off);
                let jump = match r.end {
                    RunEnd::Miss => self.jump(chunk, i, p, true, here),
                    RunEnd::Chunk if r.len < JUMP_TAIL => self.jump(chunk, i, p, false, here),
                    _ => None,
                };
                if jump.is_some() {
                    return jump;
                }
                return Some(Take {
                    k: 0,
                    at: h.at,
                    off: h.off,
                    need: 0,
                    jump: false,
                    weak: true,
                });
            }
        } else if p >= h.anchor
            && let Some(need) = self.run(0, 0, 0, chunk, i, p).start_need()
        {
            return Some(Take {
                k: 0,
                at: 0,
                off: 0,
                need,
                jump: false,
                weak: false,
            });
        }
        if let Some(t) = self.jump(chunk, i, p, false, 0) {
            return Some(t);
        }
        // One that may never come, or whose typed text is all found: a
        // later one that starts retires it (and every one before it that
        // may never come either), within the places a jump looks at.
        if (!h.started() && !h.sure) || (h.started() && !h.wants_text()) {
            let mut places = 0;
            for (k, x) in self.queue.iter().enumerate().skip(1) {
                if places >= WINDOW {
                    break;
                }
                places += x.size;
                if p >= x.anchor
                    && !x.too_far(p)
                    && let Some(need) = self.run(k, 0, 0, chunk, i, p).start_need()
                {
                    return Some(Take {
                        k,
                        at: 0,
                        off: 0,
                        need,
                        jump: false,
                        weak: false,
                    });
                }
                if x.sure {
                    break;
                }
            }
        }
        None
    }

    /// Where matching picks up its place again for `chunk[i]`: the
    /// nearest place, from the head's (or up to [`BACK`] bytes back) on
    /// through the later expectations, at most [`WINDOW`] of them, where
    /// enough bytes match. `sure_only`: no place taken on trust; `beat`:
    /// only a place with more matching bytes than this.
    ///
    /// What it costs is bounded: a place in typed text whose byte is not
    /// `chunk[i]` costs one comparison, a place in formatting none (it
    /// still counts toward the window), and at most [`DEPTH`] bytes are
    /// compared past the first at the places that are looked at.
    fn jump(&self, chunk: &[u8], i: usize, p: u64, sure_only: bool, beat: usize) -> Option<Take> {
        // A place that matched without being enough raises what a place
        // further on must beat (below).
        let mut beat = beat;
        let h = self.queue.front()?;
        let b = *chunk.get(i)?;
        let (mut from_at, mut from_off) = match (h.started(), h.run_text) {
            (true, true) => h.back(),
            (true, false) => (h.at, h.off),
            (false, _) => (0, 0),
        };
        let mut budget = WINDOW;
        let mut depth = DEPTH;
        for (k, x) in self.queue.iter().enumerate() {
            if k > 0 {
                if p < x.anchor || x.too_far(p) {
                    break;
                }
                (from_at, from_off) = (0, 0);
            }
            for (a, piece) in x.pieces.iter().enumerate().skip(from_at) {
                // A place inside a piece other than exact bytes is its
                // start only.
                let size = match &piece.shape {
                    Shape::Exact(v) => v.len(),
                    _ => 1,
                };
                let mut o = if a == from_at { from_off } else { 0 };
                while o < size {
                    if budget == 0 {
                        return None;
                    }
                    // The head over again is looked at as a start, whatever
                    // its first piece is.
                    if piece.optional && !(k == 0 && a == 0 && o == 0 && h.started()) {
                        // A jump starts at typed text. From a place in
                        // formatting the bytes could only go on matching
                        // from the typed text after it, which is looked at
                        // in its turn, with the bytes before it counted.
                        let n = (size - o).min(budget);
                        budget -= n;
                        o += n;
                        continue;
                    }
                    if let Shape::Exact(v) = &piece.shape
                        && !piece.optional
                    {
                        // In typed text a match starts only where the byte
                        // is this one.
                        let end = size.min(o + budget);
                        let Some(q) = v[o..end].iter().position(|&e| e == b) else {
                            budget -= end - o;
                            o = end;
                            continue;
                        };
                        budget -= q;
                        o += q;
                        if budget == 0 {
                            return None;
                        }
                    }
                    let here = o;
                    budget -= 1;
                    o += 1;
                    // In place is not a jump.
                    if k == 0 && h.started() && (a, here) == (h.at, h.off) {
                        continue;
                    }
                    if depth == 0 {
                        return None;
                    }
                    let r = self.run(k, a, here, chunk, i, p);
                    depth = depth.saturating_sub(r.len + 1);
                    if r.len == 0 {
                        continue;
                    }
                    let take = |need| Take {
                        k,
                        at: a,
                        off: here,
                        need,
                        jump: true,
                        weak: false,
                    };
                    if k == 0 && a == 0 && here == 0 && h.started() {
                        // The head over again: as a start.
                        if r.len <= beat {
                            continue;
                        }
                        if let Some(need) = r.start_need()
                            && (need == 0 || !sure_only)
                        {
                            return Some(take(need));
                        }
                        continue;
                    }
                    // A jump starts at typed text: a newline of the
                    // program's output looks like the echo's.
                    if !r.text_first {
                        continue;
                    }
                    let before = self.behind(k, a, here);
                    depth = depth.saturating_sub(before + 1);
                    let e = r.len + before;
                    if e <= beat {
                        continue;
                    }
                    if e >= LOOKAHEAD || (r.end == RunEnd::End && e >= JUMP_END) {
                        return Some(take(0));
                    }
                    if r.end == RunEnd::Chunk && !sure_only {
                        // On trust only where the bytes still to come can
                        // show it wrong before what it took ends.
                        let need = LOOKAHEAD - e;
                        let left = self.left(r.stop);
                        if e >= JUMP_TAIL && left >= need {
                            return Some(take(need));
                        }
                        if e >= JUMP_END && left > 0 && left < need {
                            return Some(take(left));
                        }
                    }
                    // Not enough here: a place further on must match
                    // further. Without this, eight bytes that a later line
                    // shares with this one were taken as that line's when
                    // it stood at the end of what was expected so far (a
                    // run showed a paste's echo kept from there on for
                    // seven lines).
                    beat = e;
                }
            }
        }
        None
    }

    /// How many bytes of typed text the bytes just before this one (kept,
    /// or taken on trust) are, where they are the echo expected just
    /// before piece `at`, offset `off` of expectation `k`, which is typed
    /// text. Formatting there must match too but does not count: a
    /// program's newline looks like the echo's.
    fn behind(&self, k: usize, at: usize, off: usize) -> usize {
        let Some(mut x) = self.queue.get(k) else {
            return 0;
        };
        if x.pieces.get(at).is_none_or(|p| p.optional) {
            return 0;
        }
        let recent = &self.recent[..self.recent_len];
        let (mut k, mut a, mut o) = (k, at, off);
        let (mut m, mut text) = (0, 0);
        while m < recent.len() {
            if o == 0 {
                if let Some(prev) = a.checked_sub(1) {
                    a = prev;
                    o = x.pieces.get(a).map_or(0, Piece::size);
                } else {
                    // On from the end of the expectation before it.
                    let Some(prev) = k.checked_sub(1).and_then(|j| self.queue.get(j)) else {
                        break;
                    };
                    k -= 1;
                    x = prev;
                    a = x.pieces.len();
                }
                continue;
            }
            let Some(piece) = x.pieces.get(a) else {
                break;
            };
            let Shape::Exact(v) = &piece.shape else {
                break;
            };
            if v.get(o - 1) != Some(&recent[recent.len() - 1 - m]) {
                break;
            }
            m += 1;
            if !piece.optional {
                text += 1;
            }
            o -= 1;
        }
        text
    }

    /// Whether expectation `k` goes on from the end of the one before it,
    /// whose echo ended at `p`: it is sure, not started, and its position
    /// is within [`PIECE_SLACK`] of there.
    fn chains(&self, k: usize, p: u64) -> bool {
        let Some(x) = self.queue.get(k) else {
            return false;
        };
        x.sure && !x.started() && x.anchor.saturating_sub(p) <= PIECE_SLACK
    }

    /// Output byte `b` (at output position `p`) from expectation `k`,
    /// piece `at`, offset `off`, going on into the expectations that go on
    /// from it.
    fn step_q(&self, mut k: usize, mut at: usize, mut off: usize, b: u8, p: u64) -> QStep {
        loop {
            let Some(x) = self.queue.get(k) else {
                return QStep::End;
            };
            match x.step(at, off, b) {
                Step::Hole(na, no) => return QStep::Hole(k, na, no, x.took_text(na, no)),
                Step::Miss => return QStep::Miss,
                Step::Done if self.chains(k + 1, p) => {
                    k += 1;
                    at = 0;
                    off = 0;
                }
                Step::Done => return QStep::End,
            }
        }
    }

    /// How far the bytes from `chunk[i]` (at output position `p`) go on
    /// matching from expectation `k`, piece `at`, offset `off`.
    fn run(&self, k: usize, at: usize, off: usize, chunk: &[u8], i: usize, p: u64) -> Run {
        let k0 = k;
        let (mut k, mut at, mut off) = (k, at, off);
        let mut r = Run {
            len: 0,
            text: 0,
            text_first: false,
            end: RunEnd::Cap,
            boundary: false,
            own_end: false,
            stop: (k, at, off, p),
        };
        while r.len < LOOKAHEAD {
            let Some(&b) = chunk.get(i + r.len) else {
                r.end = RunEnd::Chunk;
                break;
            };
            match self.step_q(k, at, off, b, p.saturating_add(r.len as u64)) {
                QStep::Hole(nk, na, no, text) => {
                    if r.len == 0 {
                        r.text_first = text;
                    }
                    r.len += 1;
                    if text {
                        r.text += 1;
                    }
                    (k, at, off) = (nk, na, no);
                }
                QStep::End => {
                    r.end = RunEnd::End;
                    break;
                }
                QStep::Miss => {
                    r.end = RunEnd::Miss;
                    break;
                }
            }
        }
        let next = p.saturating_add(r.len as u64);
        let done = self.queue.get(k).is_none_or(|x| at >= x.pieces.len());
        if matches!(r.end, RunEnd::Chunk | RunEnd::Cap) && done && !self.chains(k + 1, next) {
            r.end = RunEnd::End;
        }
        r.own_end = k > k0 || done || r.end == RunEnd::End;
        r.boundary = off == 0;
        r.stop = (k, at, off, next);
        r
    }

    /// Expected bytes from where a run stopped to the end of its
    /// expectation and of the expectations that go on from it, counted up
    /// to [`LOOKAHEAD`].
    fn left(&self, (mut k, at, off, p): (usize, usize, usize, u64)) -> usize {
        let mut n = self.queue.get(k).map_or(0, |x| x.left_from(at, off));
        while n < LOOKAHEAD && self.chains(k + 1, p) {
            k += 1;
            n += self.queue.get(k).map_or(0, |x| x.size);
        }
        n
    }

    /// Takes `chunk[i]` (at output position `p`) as the echo expected at
    /// expectation `k`, piece `at`, offset `off`; `need`: bytes still to
    /// confirm it (it is taken on trust); `fresh`: it starts a new stretch
    /// (after other output, a start or a jump).
    #[allow(clippy::too_many_arguments)]
    fn take(
        &mut self,
        k: usize,
        at: usize,
        off: usize,
        chunk: &[u8],
        i: usize,
        p: u64,
        now: Instant,
        need: usize,
        fresh: bool,
    ) -> bool {
        let QStep::Hole(k2, a2, o2, text) = self.step_q(k, at, off, chunk[i], p) else {
            return false;
        };
        if need > 0 {
            // On trust: the front as it was, to go back to.
            self.commit();
            let front: Vec<Expect> = self.queue.iter().take(k2 + 1).cloned().collect();
            for _ in 0..k2 {
                self.queue.pop_front();
            }
            self.undo = Some(Undo {
                need,
                front,
                cur: 1,
            });
        } else {
            let commit = match self.undo.as_mut() {
                Some(u) if k2 == 0 => {
                    u.need = u.need.saturating_sub(1);
                    u.need == 0
                }
                Some(_) => true,
                None => false,
            };
            if commit {
                self.commit();
            }
            for _ in 0..k2 {
                self.retire();
            }
        }
        let Some(h) = self.queue.front_mut() else {
            return false;
        };
        if fresh {
            h.run_from = if k2 == k { (at, off) } else { (0, 0) };
            h.run_text = false;
        }
        h.at = a2;
        h.off = o2;
        h.taken += 1;
        h.gap = false;
        h.last_pos = p;
        h.last_time = now;
        h.run_text |= text;
        if h.complete() {
            self.finish(p, now);
        } else {
            self.text_done();
        }
        true
    }

    /// The head is complete: it leaves, and the next one may go on from
    /// where it ended.
    fn finish(&mut self, p: u64, now: Instant) {
        self.retire();
        self.last_done = Some((p, now));
        self.chain(p, now);
    }

    /// The head goes on from where the expectation before it ended (at
    /// `p`), when its echo can follow straight on.
    fn chain(&mut self, p: u64, now: Instant) {
        if !self.chains(0, p) {
            return;
        }
        if let Some(x) = self.queue.front_mut() {
            x.chained = true;
            x.gap = false;
            x.last_pos = p;
            x.last_time = now;
            x.run_from = (0, 0);
            x.run_text = false;
        }
    }

    /// Counts the head as matched once all of its typed text is found and
    /// nothing is taken on trust.
    fn text_done(&mut self) {
        if self.undo.is_some() {
            return;
        }
        if let Some(h) = self.queue.front_mut()
            && h.taken > 0
            && !h.counted
            && !h.wants_text()
        {
            h.counted = true;
            self.counts.matched += 1;
        }
    }

    /// A match taken on trust stands: what it passed over leaves, counted.
    fn commit(&mut self) {
        let Some(u) = self.undo.take() else {
            return;
        };
        let passed = u.front.len().saturating_sub(1);
        for e in &u.front[..passed] {
            self.expected = self.expected.saturating_sub(e.size);
            count(&mut self.counts, e);
        }
        self.text_done();
    }

    /// Exchanges the state in the queue and the one a match taken on trust
    /// keeps to go back to.
    fn swap(&mut self) {
        let Some(u) = self.undo.as_mut() else {
            return;
        };
        let n = u.cur.min(self.queue.len());
        let cur: Vec<Expect> = self.queue.drain(..n).collect();
        u.cur = u.front.len();
        for e in u.front.drain(..).rev() {
            self.queue.push_front(e);
        }
        u.front = cur;
    }

    /// Drops the first expectation, counting it.
    fn retire(&mut self) {
        self.last_done = None;
        self.commit();
        let Some(e) = self.queue.pop_front() else {
            return;
        };
        self.expected = self.expected.saturating_sub(e.size);
        count(&mut self.counts, &e);
    }

    /// Drops the expectations at the front that waited too long.
    fn expire(&mut self, now: Instant) {
        while self.queue.front().is_some_and(|e| e.expired(now)) {
            self.retire();
        }
    }
}

#[cfg(test)]
mod bench;
#[cfg(test)]
mod tests;
