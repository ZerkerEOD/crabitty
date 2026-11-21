//! Search over scrollback and screen (`docs/specs/daily-driver.md`
//! section 5; ADR 0126).
//!
//! A search runs on its own thread per pane. It reads rows in batches under
//! the pane's terminal lock (at most [`BATCH_ROWS`] rows per lock, so the
//! IO thread and the UI never wait more than about a millisecond), copies
//! their text with `RowRef::text_mapped` (the vt-core addition), joins
//! soft-wrapped rows into logical lines, matches outside the lock and
//! streams [`Match`]es back to the UI thread through the waker. Matches are
//! addressed by `RowId` and column, so new output and scrolling do not move
//! them; rows that leave the scrollback drop their matches, and a reflow
//! (new geometry epoch) restarts the search.
//!
//! # How the thread works
//!
//! Rows below the first active row are immutable within a geometry epoch
//! (vt-core: ids are never reused, history rows only leave by eviction), so
//! a logical line that ends in the scrollback is matched once and its
//! matches are final. Everything from the start of the line that reaches
//! into the active area to the bottom is the *live region*: it is matched
//! again on every pass, and its matches replace the previous live ones.
//!
//! - **Start:** the live region is matched first (newest output, so results
//!   near the viewport appear at once), then the scrollback backwards, one
//!   batch per lock, newest first, until the oldest row or
//!   `search.max_matches` is reached.
//! - **New output** ([`Searcher::refresh`], called by the window when the
//!   pane produced output): lines that moved into the scrollback are matched
//!   forwards and become final, then the live region is matched again.
//! - **Eviction:** matches whose first row was evicted are dropped.
//! - **Restart:** a new geometry epoch (resize), a switch between the
//!   primary and alternate screen, or row ids going backwards (a new
//!   alternate screen) clear the results and start again.
//!
//! # Matching rules
//!
//! - Plain queries match literally. Ignoring case, both query and text are
//!   lower-cased per character with Unicode simple lower-case mappings
//!   ([`crate::action::simple_lowercase`]; spec section 5.1).
//! - Regular expressions use the `regex` crate (linear time on any input),
//!   compiled with [`REGEX_SIZE_LIMIT`] for both the program and the lazy
//!   DFA. Ignoring case uses the crate's own case-insensitive mode, which is
//!   Unicode *simple case folding*; it differs from simple lower-casing for
//!   a handful of characters (final sigma, for one). Empty matches are
//!   skipped.
//! - Text is matched per logical line: soft-wrapped rows are joined (a
//!   wide character's wrap padding cell adds nothing), trailing blanks of a
//!   line's last row are not part of it (our choice), and a match never
//!   crosses a hard line break.
//! - A logical line of up to [`MAX_LOGICAL_ROWS`] rows is matched as one
//!   text. A longer line is matched in windows of [`MAX_LOGICAL_ROWS`] rows
//!   that start every [`MAX_LOGICAL_ROWS`]` / 2` rows, aligned to row ids
//!   (so the result does not depend on the scan direction); each window
//!   keeps only matches that start in its first half (the last window of
//!   the line keeps every match it finds there). A match from a window that
//!   overlaps a match of the previous window is dropped (leftmost wins).
//!   Consequences, our choice: in such long lines a match longer than half a
//!   window can be cut short, and `^` / `\A` also match at window starts.
//! - Matches report cells: a wide character's bytes map to its first
//!   column, a match that ends inside a cluster extends to the cluster's
//!   end.
//!
//! Lock work is bounded by rows *and* cells: a batch is at most
//! [`BATCH_ROWS`] rows and at most [`BATCH_CELLS`] cells (our addition, so
//! a 4096-column pane does not hold the lock 50 times longer than an
//! 80-column one).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_config::model::{Search as SearchConfig, SearchCase};
use crabitty_render::{ChromeIcon, ChromeItem, Highlight, HighlightKind, Span, TextAlign};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{CellFlags, Grid, RowId, RowRef};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
use crabitty_vt_core::{Screen, Size};

use crate::action::simple_lowercase;
use crate::palette::{OverlayMetrics, OverlayStyle};

/// Rows read per lock acquisition.
pub const BATCH_ROWS: usize = 1024;

/// Cells read per lock acquisition, at most (see the module docs). 64 Ki
/// cells (800 rows of 80 columns): with 128 Ki the UI's longest wait for
/// the pane lock during a flood reached 2.2 ms in the integration
/// measurement (`ui_lock_wait_while_searching_a_flood`), over the spec's
/// 2 ms (section 5.3).
pub const BATCH_CELLS: usize = 64 * 1024;

/// Longest logical line matched across soft wraps, in rows; longer lines
/// are matched in overlapping windows of this many rows.
pub const MAX_LOGICAL_ROWS: usize = 64;

/// Longest query, in bytes.
pub const MAX_QUERY_BYTES: usize = 1024;

/// Compiled-program size limit for regular expressions (the `regex`
/// crate's `size_limit` and `dfa_size_limit`).
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Incremental-search debounce after the last edit (spec section 5.1; our
/// choice).
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(50);

const WIN: u64 = MAX_LOGICAL_ROWS as u64;
const HALF: u64 = WIN / 2;

/// What the user typed and how to match it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    /// The text.
    pub text: String,
    /// Case rule (`search.case`).
    pub case: SearchCase,
    /// Regular expression (`search.regex`, or the toggle in the bar).
    pub regex: bool,
}

/// A point in a pane's history: a row that keeps its id while it scrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextPoint {
    /// Row.
    pub row: RowId,
    /// Column.
    pub col: u16,
}

/// One match, `start` inclusive to `end` exclusive (may span rows of one
/// logical line).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Match {
    /// First cell.
    pub start: TextPoint,
    /// One past the last cell.
    pub end: TextPoint,
}

/// Progress of a running search.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchStatus {
    /// Matches found so far.
    pub found: u32,
    /// The count stopped at `search.max_matches`.
    pub capped: bool,
    /// Every row has been scanned once.
    pub complete: bool,
}

/// Why a query cannot run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
    /// Empty or longer than [`MAX_QUERY_BYTES`].
    BadQuery,
    /// The regular expression does not compile (message for the bar).
    Regex(String),
    /// Skeleton: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadQuery => f.write_str("empty or too long"),
            Self::Regex(m) => write!(f, "invalid regular expression: {m}"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for SearchError {}

/// A compiled query.
#[derive(Clone, Debug)]
struct Matcher {
    re: regex::Regex,
    /// Lower-case the text before matching (plain query, ignoring case).
    fold: bool,
}

/// One line of a `regex` error, for the bar.
fn regex_message(e: &regex::Error) -> String {
    let full = e.to_string();
    let line = full
        .lines()
        .find_map(|l| l.trim().strip_prefix("error: "))
        .or_else(|| full.lines().next())
        .unwrap_or("invalid");
    line.chars().take(120).collect()
}

impl Query {
    /// Whether matching ignores case: `Smart` ignores it unless the text has
    /// an upper-case letter.
    pub fn ignores_case(&self) -> bool {
        match self.case {
            SearchCase::Sensitive => false,
            SearchCase::Insensitive => true,
            SearchCase::Smart => !self.text.chars().any(char::is_uppercase),
        }
    }

    /// Checks the query (length; with `regex`, that it compiles within
    /// [`REGEX_SIZE_LIMIT`]).
    pub fn compile(&self) -> Result<(), SearchError> {
        self.matcher().map(|_| ())
    }

    fn matcher(&self) -> Result<Matcher, SearchError> {
        if self.text.is_empty() || self.text.len() > MAX_QUERY_BYTES {
            return Err(SearchError::BadQuery);
        }
        let ignore = self.ignores_case();
        let (pattern, fold, ci) = if self.regex {
            (self.text.clone(), false, ignore)
        } else if ignore {
            let lowered: String = self.text.chars().map(simple_lowercase).collect();
            (regex::escape(&lowered), true, false)
        } else {
            (regex::escape(&self.text), false, false)
        };
        let re = regex::RegexBuilder::new(&pattern)
            .case_insensitive(ci)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| SearchError::Regex(regex_message(&e)))?;
        Ok(Matcher { re, fold })
    }
}

// ------------------------------------------------------------ row copies

/// One row's text as copied under the lock.
#[derive(Clone, Debug, Default)]
struct RowText {
    id: u64,
    text: String,
    /// Column of every byte of `text`.
    cols: Vec<u16>,
    /// One past the last cell of the text (after trimming).
    end_col: u16,
    wrapped: bool,
}

fn copy_row(row: RowRef<'_>, id: u64, out: &mut RowText) {
    out.id = id;
    out.text.clear();
    out.cols.clear();
    out.wrapped = row.wrapped();
    row.text_mapped(&mut out.text, &mut out.cols);
    let ncols = row.cols();
    if out.wrapped {
        // A wide character that did not fit leaves a padding cell at the
        // end of the row; it is not part of the logical line.
        let last = ncols.saturating_sub(1);
        if ncols > 0
            && row
                .cell(last)
                .is_some_and(|c| c.flags().contains(CellFlags::WRAP_SPACER))
        {
            while out.cols.last() == Some(&last) && out.text.ends_with(' ') {
                out.text.pop();
                out.cols.pop();
            }
        }
    } else {
        let keep = out.text.trim_end_matches(' ').len();
        out.text.truncate(keep);
        out.cols.truncate(keep);
    }
    out.end_col = match out.cols.last() {
        Some(&c) => c.saturating_add(if row.cell(c).is_some_and(|c| c.is_wide()) {
            2
        } else {
            1
        }),
        None => 0,
    };
}

/// Recycles row buffers so steady-state scanning does not allocate.
#[derive(Debug, Default)]
struct Pool(Vec<RowText>);

impl Pool {
    fn get(&mut self) -> RowText {
        self.0.pop().unwrap_or_default()
    }

    fn put(&mut self, r: RowText) {
        if self.0.len() < 4 * BATCH_ROWS {
            self.0.push(r);
        }
    }
}

// --------------------------------------------------------------- matching

#[derive(Debug, Default)]
struct Scratch {
    text: String,
    cols: Vec<u16>,
    /// Byte offset where each window row starts, plus the end.
    starts: Vec<usize>,
    ids: Vec<u64>,
    ends: Vec<u16>,
}

/// Matches one window of rows (consecutive rows of one logical line) and
/// appends matches whose start row is in `own` (row ids, end exclusive).
fn match_window<'a>(
    m: &Matcher,
    rows: impl Iterator<Item = &'a RowText>,
    own: (u64, u64),
    s: &mut Scratch,
    out: &mut Vec<Match>,
) {
    s.text.clear();
    s.cols.clear();
    s.starts.clear();
    s.ids.clear();
    s.ends.clear();
    for r in rows {
        s.starts.push(s.text.len());
        s.ids.push(r.id);
        s.ends.push(r.end_col);
        if m.fold {
            if r.text.is_ascii() {
                s.text
                    .extend(r.text.chars().map(|c| c.to_ascii_lowercase()));
                s.cols.extend_from_slice(&r.cols);
            } else {
                for (i, c) in r.text.char_indices() {
                    let l = simple_lowercase(c);
                    s.text.push(l);
                    let col = r.cols[i];
                    s.cols.extend(std::iter::repeat_n(col, l.len_utf8()));
                }
            }
        } else {
            s.text.push_str(&r.text);
            s.cols.extend_from_slice(&r.cols);
        }
    }
    s.starts.push(s.text.len());
    if s.ids.is_empty() {
        return;
    }
    for mt in m.re.find_iter(&s.text) {
        let (a, b) = (mt.start(), mt.end());
        if a == b {
            continue;
        }
        let ri = s.starts.partition_point(|&x| x <= a) - 1;
        let start_row = s.ids[ri];
        if start_row < own.0 || start_row >= own.1 {
            continue;
        }
        let rj = s.starts.partition_point(|&x| x < b) - 1;
        let row_end = s.starts[rj + 1];
        // The end column: the next cell after the cluster holding byte b-1.
        let last_col = s.cols[b - 1];
        let mut k = b;
        while k < row_end && s.cols[k] == last_col {
            k += 1;
        }
        let end_col = if k < row_end { s.cols[k] } else { s.ends[rj] };
        out.push(Match {
            start: TextPoint {
                row: RowId(start_row),
                col: s.cols[a],
            },
            end: TextPoint {
                row: RowId(s.ids[rj]),
                col: end_col,
            },
        });
    }
}

/// Matches rows in ascending order, line by line.
#[derive(Debug, Default)]
struct Forward {
    buf: VecDeque<RowText>,
    line_start: u64,
    long: bool,
    next_own: u64,
    /// Largest end among the previous window's matches (long lines).
    prev_end: Option<TextPoint>,
}

impl Forward {
    /// Positioned at a line start.
    fn at(start: u64) -> Self {
        Self {
            line_start: start,
            next_own: start,
            ..Self::default()
        }
    }

    /// First row the live region must include: the start of the line in
    /// progress, or of its first unmatched window; `next` when no line is
    /// in progress.
    fn pending_start(&self, next: u64) -> u64 {
        if self.long {
            self.next_own
        } else if let Some(r) = self.buf.front() {
            r.id
        } else {
            next
        }
    }

    /// A copy of the line state without the buffered rows, for a live pass
    /// that re-reads them.
    fn continuation(&self) -> Self {
        Self {
            buf: VecDeque::new(),
            line_start: self.line_start,
            long: self.long,
            next_own: self.next_own,
            prev_end: self.prev_end,
        }
    }

    fn push(&mut self, row: RowText, cx: &mut Cx<'_>, out: &mut Vec<Match>) {
        if self.buf.is_empty() && !self.long {
            self.line_start = row.id;
            self.next_own = row.id;
            self.prev_end = None;
        }
        let (id, wrapped) = (row.id, row.wrapped);
        self.buf.push_back(row);
        if !self.long && id + 1 - self.line_start > WIN {
            self.long = true;
        }
        if !wrapped {
            self.finish(cx, out);
        } else if self.long {
            self.windows(cx, out, false);
        }
    }

    /// Ends the line in progress at the last pushed row.
    fn finish(&mut self, cx: &mut Cx<'_>, out: &mut Vec<Match>) {
        if self.long {
            self.windows(cx, out, true);
        } else if let Some(first) = self.buf.front() {
            let end = self.buf.back().map_or(first.id, |r| r.id) + 1;
            match_window(cx.m, self.buf.iter(), (first.id, end), cx.s, out);
        }
        for r in self.buf.drain(..) {
            cx.pool.put(r);
        }
        self.long = false;
        self.prev_end = None;
    }

    fn windows(&mut self, cx: &mut Cx<'_>, out: &mut Vec<Match>, last: bool) {
        while let Some(back) = self.buf.back() {
            let avail = back.id + 1;
            if self.next_own >= avail {
                break;
            }
            let k = self.next_own / HALF;
            let own_end = ((k + 1) * HALF).min(avail);
            let win_end = k * HALF + WIN;
            if !last && win_end > avail {
                break;
            }
            let from = self.next_own;
            let mut found = Vec::new();
            match_window(
                cx.m,
                self.buf.iter().filter(|r| r.id >= from && r.id < win_end),
                (from, own_end),
                cx.s,
                &mut found,
            );
            let prev = self.prev_end;
            self.prev_end = found.iter().map(|m| m.end).max();
            out.extend(
                found
                    .into_iter()
                    .filter(|m| prev.is_none_or(|e| m.start >= e)),
            );
            self.next_own = own_end;
            while self.buf.front().is_some_and(|r| r.id < self.next_own) {
                if let Some(r) = self.buf.pop_front() {
                    cx.pool.put(r);
                }
            }
        }
    }
}

/// Matches rows in descending order (the initial scrollback scan).
#[derive(Debug, Default)]
struct Backward {
    buf: VecDeque<RowText>,
    has_line: bool,
    line_end: u64,
    long: bool,
    own_hi: u64,
    /// Matches of the window above, held until the window below is matched
    /// (it may hold an earlier, overlapping match that wins).
    pending: Vec<Match>,
}

impl Backward {
    fn lo(&self) -> u64 {
        self.buf.front().map_or(self.line_end, |r| r.id)
    }

    fn push(&mut self, row: RowText, cx: &mut Cx<'_>, out: &mut Vec<Match>) {
        if !row.wrapped || !self.has_line || row.id + 1 != self.lo() {
            self.finish(cx, out);
            self.has_line = true;
            self.line_end = row.id + 1;
            self.own_hi = self.line_end;
            self.long = false;
        }
        self.buf.push_front(row);
        if !self.long && self.line_end - self.lo() > WIN {
            self.long = true;
        }
        if self.long {
            self.windows(cx, out, false);
        }
    }

    /// Ends the line in progress: its start is the lowest pushed row.
    fn finish(&mut self, cx: &mut Cx<'_>, out: &mut Vec<Match>) {
        if !self.has_line {
            return;
        }
        if self.long {
            self.windows(cx, out, true);
            out.append(&mut self.pending);
        } else if !self.buf.is_empty() {
            let lo = self.lo();
            match_window(cx.m, self.buf.iter(), (lo, self.line_end), cx.s, out);
        }
        for r in self.buf.drain(..) {
            cx.pool.put(r);
        }
        self.has_line = false;
        self.long = false;
    }

    fn windows(&mut self, cx: &mut Cx<'_>, out: &mut Vec<Match>, last: bool) {
        loop {
            let lo = self.lo();
            if self.own_hi <= lo {
                break;
            }
            let start = (self.own_hi - 1) / HALF * HALF;
            if !last && start < lo {
                break;
            }
            let from = start.max(lo);
            let to = (start + WIN).min(self.line_end);
            let mut found = Vec::new();
            match_window(
                cx.m,
                self.buf.iter().filter(|r| r.id >= from && r.id < to),
                (from, self.own_hi),
                cx.s,
                &mut found,
            );
            if let Some(e) = found.iter().map(|m| m.end).max() {
                self.pending.retain(|p| p.start >= e);
            }
            out.append(&mut self.pending);
            self.pending = found;
            self.own_hi = from;
            let keep_below = self.own_hi + HALF;
            while self.buf.back().is_some_and(|r| r.id >= keep_below) {
                if let Some(r) = self.buf.pop_back() {
                    cx.pool.put(r);
                }
            }
        }
    }
}

struct Cx<'a> {
    m: &'a Matcher,
    s: &'a mut Scratch,
    pool: &'a mut Pool,
}

/// Rows per lock for a grid of `cols` columns.
fn batch_rows(cols: u16) -> u64 {
    (BATCH_CELLS / usize::from(cols.max(1))).clamp(1, BATCH_ROWS) as u64
}

/// Searches the active grid of `term` synchronously, in one pass, with the
/// same rules as the search thread: the reference the thread is tested
/// against, and usable for small terminals in tests. Returns matches oldest
/// first, at most `max_matches` (the newest).
pub fn find_all(
    term: &Terminal,
    query: &Query,
    max_matches: u32,
) -> Result<Vec<Match>, SearchError> {
    let m = query.matcher()?;
    let grid = term.grid();
    let (mut s, mut pool) = (Scratch::default(), Pool::default());
    let mut cx = Cx {
        m: &m,
        s: &mut s,
        pool: &mut pool,
    };
    let oldest = grid.oldest_row_id().0;
    let end = grid.active_row_id(grid.size().rows).0;
    let mut fwd = Forward::at(oldest);
    let mut out = Vec::new();
    for id in oldest..end {
        if let Some(row) = grid.row_by_id(RowId(id)) {
            let mut r = cx.pool.get();
            copy_row(row, id, &mut r);
            fwd.push(r, &mut cx, &mut out);
        }
    }
    fwd.finish(&mut cx, &mut out);
    out.sort_unstable();
    let max = max_matches.max(1) as usize;
    if out.len() > max {
        out.drain(..out.len() - max);
    }
    Ok(out)
}

// ----------------------------------------------------------------- thread

#[derive(Debug)]
enum Op {
    Reset { screen: Screen, epoch: u64 },
    Older(Vec<Match>),
    Newer(Vec<Match>),
    Live(Vec<Match>),
    Evict(u64),
}

#[derive(Debug, Default)]
struct Inbox {
    ops: Vec<Op>,
    complete: bool,
    capped: bool,
    hold: LockStats,
}

#[derive(Debug, Default)]
struct Signal {
    kick: bool,
    idle: bool,
}

#[derive(Debug, Default)]
struct Shared {
    inbox: Mutex<Inbox>,
    signal: Mutex<Signal>,
    cv: Condvar,
    cancel: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How the search thread used the pane lock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockStats {
    /// Longest hold of one batch.
    pub max: Duration,
    /// Sum of all holds.
    pub total: Duration,
    /// Lock acquisitions.
    pub batches: u64,
}

/// What one lock saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Info {
    screen: Screen,
    epoch: u64,
    oldest: u64,
    /// Id of the first active row.
    active: u64,
    /// One past the last active row.
    end: u64,
    cols: u16,
}

fn info(term: &Terminal) -> Info {
    let g: &Grid = term.grid();
    let Size { rows, cols } = g.size();
    Info {
        screen: term.active_screen(),
        epoch: g.geometry_epoch(),
        oldest: g.oldest_row_id().0,
        active: g.active_row_id(0).0,
        end: g.active_row_id(rows).0,
        cols,
    }
}

/// The grid changed under the search: start again.
struct Restart;

struct Worker {
    term: Arc<Mutex<Terminal>>,
    m: Matcher,
    max: usize,
    shared: Arc<Shared>,
    waker: Arc<dyn crate::Waker>,
    s: Scratch,
    pool: Pool,
    rows: Vec<RowText>,
    // Scan state.
    key: Option<(Screen, u64)>,
    last_active: u64,
    last_oldest: u64,
    fwd: Forward,
    /// Next row the forward scan reads.
    next: u64,
    back: Backward,
    /// Next row the backward scan reads is `cursor - 1`.
    cursor: u64,
    back_done: bool,
    capped: bool,
    finals: u64,
    live: u64,
    hold: LockStats,
    last_wake: Option<Instant>,
}

impl Worker {
    fn new(
        term: Arc<Mutex<Terminal>>,
        m: Matcher,
        max: usize,
        shared: Arc<Shared>,
        waker: Arc<dyn crate::Waker>,
    ) -> Self {
        Self {
            term,
            m,
            max,
            shared,
            waker,
            s: Scratch::default(),
            pool: Pool::default(),
            rows: Vec::new(),
            key: None,
            last_active: 0,
            last_oldest: 0,
            fwd: Forward::default(),
            next: 0,
            back: Backward::default(),
            cursor: 0,
            back_done: false,
            capped: false,
            finals: 0,
            live: 0,
            hold: LockStats::default(),
            last_wake: None,
        }
    }

    /// Runs `f` under the terminal lock and records how long it held it.
    fn locked<R>(&mut self, f: impl FnOnce(&Terminal, &mut Vec<RowText>, &mut Pool) -> R) -> R {
        let term = Arc::clone(&self.term);
        let guard = lock(&term);
        let t = Instant::now();
        let r = f(&guard, &mut self.rows, &mut self.pool);
        let held = t.elapsed();
        drop(guard);
        self.hold.max = self.hold.max.max(held);
        self.hold.total += held;
        self.hold.batches += 1;
        r
    }

    fn check(&self, i: &Info) -> Result<(), Restart> {
        if self.key != Some((i.screen, i.epoch)) || i.active < self.last_active {
            return Err(Restart);
        }
        Ok(())
    }

    fn push_ops(&mut self, ops: Vec<Op>, force_wake: bool) {
        {
            let mut inbox = lock(&self.shared.inbox);
            inbox.ops.extend(ops);
            inbox.complete = self.back_done;
            inbox.capped = self.capped;
            inbox.hold = self.hold;
        }
        let now = Instant::now();
        if force_wake
            || self
                .last_wake
                .is_none_or(|w| now.duration_since(w) >= Duration::from_millis(8))
        {
            self.last_wake = Some(now);
            self.waker.wake();
        }
    }

    /// Starts over on the grid as it is now.
    fn init(&mut self) -> Vec<Op> {
        for r in self.back.buf.drain(..).chain(self.fwd.buf.drain(..)) {
            self.pool.put(r);
        }
        let (i, boundary, long) = self.locked(|t, rows, pool| {
            let i = info(t);
            let g = t.grid();
            // Find the start of the line that reaches the active area.
            let mut r = i.active;
            let mut n = 0;
            while r > i.oldest
                && n <= WIN
                && g.row_by_id(RowId(r - 1)).is_some_and(|row| row.wrapped())
            {
                r -= 1;
                n += 1;
            }
            if n <= WIN {
                return (i, r, false);
            }
            // A line longer than a window crosses into the active area: the
            // scrollback part is matched backwards from the first window
            // boundary whose window ends in the active area, with the next
            // half window read as context.
            let b = ((i.active - WIN) / HALF + 1) * HALF;
            for id in b.saturating_sub(HALF).max(i.oldest)..b + HALF {
                if let Some(row) = g.row_by_id(RowId(id)) {
                    let mut rt = pool.get();
                    copy_row(row, id, &mut rt);
                    rows.push(rt);
                }
            }
            (i, b, true)
        });
        self.key = Some((i.screen, i.epoch));
        self.last_active = i.active;
        self.last_oldest = i.oldest;
        self.fwd = Forward::at(boundary);
        self.fwd.long = long;
        self.next = boundary;
        self.back = Backward::default();
        if long {
            // The window below the boundary decides which matches of the
            // first window above it overlap (leftmost wins): give the
            // forward scan its largest end, as a forward scan of the whole
            // line would have.
            let mut below = Vec::new();
            // Rows of an earlier line may precede the line's start.
            let first = self
                .rows
                .iter()
                .rposition(|r| r.id < boundary && !r.wrapped)
                .map_or(0, |p| p + 1);
            let from = self.rows.get(first).map_or(boundary, |r| r.id);
            match_window(
                &self.m,
                self.rows[first..].iter(),
                (from, boundary),
                &mut self.s,
                &mut below,
            );
            self.fwd.prev_end = below.iter().map(|m| m.end).max();
            self.back.has_line = true;
            self.back.long = true;
            self.back.line_end = boundary + HALF;
            self.back.own_hi = boundary;
            self.back
                .buf
                .extend(self.rows.drain(..).filter(|r| r.id >= boundary));
        }
        self.cursor = boundary;
        self.back_done = false;
        self.capped = false;
        self.finals = 0;
        self.live = 0;
        vec![Op::Reset {
            screen: i.screen,
            epoch: i.epoch,
        }]
    }

    /// Final matches for lines that moved into the scrollback, then the
    /// live region again.
    fn pass(&mut self) -> Result<Vec<Op>, Restart> {
        let mut ops = Vec::new();
        let mut newer = Vec::new();
        // Forward over immutable rows, a bounded number of batches per
        // pass so a flood cannot starve the live region and backward scan.
        for _ in 0..64 {
            let next = self.next;
            let (i, to) = self.locked(|t, rows, pool| {
                let i = info(t);
                let g = t.grid();
                let from = next.max(i.oldest);
                let to = i.active.min(from + batch_rows(i.cols)).max(from);
                for id in from..to {
                    if let Some(row) = g.row_by_id(RowId(id)) {
                        let mut rt = pool.get();
                        copy_row(row, id, &mut rt);
                        rows.push(rt);
                    }
                }
                (i, to)
            });
            if let Err(r) = self.check(&i) {
                self.recycle();
                return Err(r);
            }
            self.last_active = i.active;
            self.saw_oldest(i.oldest, &mut ops);
            if self.next < i.oldest {
                // Rows we had not read yet were evicted: the line in
                // progress lost its start; start a new one at the oldest row.
                for r in self.fwd.buf.drain(..) {
                    self.pool.put(r);
                }
                self.fwd = Forward::at(i.oldest);
                self.next = i.oldest;
            }
            let mut rows = std::mem::take(&mut self.rows);
            let read = !rows.is_empty();
            let mut cx = Cx {
                m: &self.m,
                s: &mut self.s,
                pool: &mut self.pool,
            };
            for r in rows.drain(..) {
                self.fwd.push(r, &mut cx, &mut newer);
            }
            self.rows = rows;
            self.next = self.next.max(to);
            if self.next >= i.active || !read {
                break;
            }
        }
        self.finals += newer.len() as u64;
        newer.sort_unstable();
        // The live region.
        let mut live = Vec::new();
        let mut lf = self.fwd.continuation();
        let mut from = self.fwd.pending_start(self.next);
        let mut end = None;
        loop {
            let (i, to, done) = self.locked(|t, rows, pool| {
                let i = info(t);
                let g = t.grid();
                let start = from.max(i.oldest);
                let stop = end.unwrap_or(i.end).min(i.end);
                let to = stop.min(start + batch_rows(i.cols));
                for id in start..to {
                    if let Some(row) = g.row_by_id(RowId(id)) {
                        let mut rt = pool.get();
                        copy_row(row, id, &mut rt);
                        rows.push(rt);
                    }
                }
                (i, to, to >= stop)
            });
            if let Err(r) = self.check(&i) {
                self.recycle();
                return Err(r);
            }
            self.saw_oldest(i.oldest, &mut ops);
            if end.is_none() {
                end = Some(i.end);
                if from < i.oldest {
                    lf = Forward::at(i.oldest);
                }
            }
            let mut rows = std::mem::take(&mut self.rows);
            from = from.max(to);
            let mut cx = Cx {
                m: &self.m,
                s: &mut self.s,
                pool: &mut self.pool,
            };
            for r in rows.drain(..) {
                lf.push(r, &mut cx, &mut live);
            }
            self.rows = rows;
            if done {
                lf.finish(&mut cx, &mut live);
                break;
            }
        }
        live.sort_unstable();
        // Rows copied in an earlier batch may have been evicted since.
        let oldest = self.last_oldest;
        newer.retain(|m| m.start.row.0 >= oldest);
        live.retain(|m| m.start.row.0 >= oldest);
        self.live = live.len() as u64;
        ops.push(Op::Newer(newer));
        ops.push(Op::Live(live));
        Ok(ops)
    }

    /// One batch of the backward scrollback scan.
    fn back_batch(&mut self) -> Result<Vec<Op>, Restart> {
        let cursor = self.cursor;
        let i = self.locked(|t, rows, pool| {
            let i = info(t);
            let g = t.grid();
            let to = cursor.min(i.end);
            let from = to.saturating_sub(batch_rows(i.cols)).max(i.oldest);
            for id in (from..to).rev() {
                if let Some(row) = g.row_by_id(RowId(id)) {
                    let mut rt = pool.get();
                    copy_row(row, id, &mut rt);
                    rows.push(rt);
                }
            }
            i
        });
        if let Err(r) = self.check(&i) {
            self.recycle();
            return Err(r);
        }
        let mut ops = Vec::new();
        self.saw_oldest(i.oldest, &mut ops);
        let mut older = Vec::new();
        let mut rows = std::mem::take(&mut self.rows);
        let lowest = rows.last().map(|r| r.id);
        let mut cx = Cx {
            m: &self.m,
            s: &mut self.s,
            pool: &mut self.pool,
        };
        for r in rows.drain(..) {
            self.back.push(r, &mut cx, &mut older);
        }
        self.rows = rows;
        match lowest {
            Some(l) if l > i.oldest => self.cursor = l,
            _ => {
                self.back.finish(&mut cx, &mut older);
                self.back_done = true;
            }
        }
        // Lines finished now may hold rows copied in an earlier batch and
        // evicted since.
        older.retain(|m| m.start.row.0 >= i.oldest);
        self.finals += older.len() as u64;
        if self.finals + self.live >= self.max as u64 {
            self.back_done = true;
            self.capped = true;
        }
        older.sort_unstable();
        ops.push(Op::Older(older));
        Ok(ops)
    }

    /// Records the oldest row a lock saw; an increase becomes an eviction.
    fn saw_oldest(&mut self, oldest: u64, ops: &mut Vec<Op>) {
        if oldest > self.last_oldest {
            self.last_oldest = oldest;
            ops.push(Op::Evict(oldest));
        }
    }

    fn recycle(&mut self) {
        for r in self.rows.drain(..) {
            self.pool.put(r);
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::Relaxed)
    }

    fn run(mut self) {
        let ops = self.init();
        self.push_ops(ops, false);
        let mut need_pass = true;
        loop {
            if self.cancelled() {
                return;
            }
            if !need_pass {
                let mut sig = lock(&self.shared.signal);
                if sig.kick {
                    sig.kick = false;
                    need_pass = true;
                } else if self.back_done {
                    sig.idle = true;
                    while !sig.kick && !self.cancelled() {
                        sig = self
                            .shared
                            .cv
                            .wait(sig)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    continue;
                }
            }
            let result = if need_pass {
                need_pass = false;
                self.pass()
            } else {
                self.back_batch()
            };
            match result {
                Ok(ops) => {
                    let done = self.back_done;
                    self.push_ops(ops, done);
                }
                Err(Restart) => {
                    let ops = self.init();
                    self.push_ops(ops, true);
                    need_pass = true;
                }
            }
        }
    }
}

// --------------------------------------------------------------- searcher

/// The rows a view shows, to place highlights ([`Searcher::highlights`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewRows {
    /// The screen the view shows (`Terminal::active_screen`).
    pub screen: Screen,
    /// The grid's geometry epoch (`Grid::geometry_epoch`).
    pub epoch: u64,
    /// Id of the row at the top of the view (scrolled back or not).
    pub top: RowId,
    /// Rows in the view.
    pub rows: u16,
    /// Columns in the view.
    pub cols: u16,
}

impl ViewRows {
    /// The view of `term` scrolled back by `scrolled` rows (0 = the active
    /// area), read under the pane lock.
    pub fn of(term: &Terminal, scrolled: usize) -> Self {
        let g = term.grid();
        let size = g.size();
        let top = g
            .active_row_id(0)
            .0
            .saturating_sub(scrolled as u64)
            .max(g.oldest_row_id().0);
        Self {
            screen: term.active_screen(),
            epoch: g.geometry_epoch(),
            top: RowId(top),
            rows: size.rows,
            cols: size.cols,
        }
    }
}

/// A running search of one pane.
#[derive(Debug, Default)]
pub struct Searcher {
    matches: Vec<Match>,
    status: SearchStatus,
    current: Option<usize>,
    /// Index of the first live match in `matches`.
    live_start: usize,
    max_matches: u32,
    view: Option<(Screen, u64)>,
    shared: Option<Arc<Shared>>,
    hold: LockStats,
}

impl Drop for Searcher {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.cancel.store(true, Ordering::Relaxed);
            let _sig = lock(&s.signal);
            s.cv.notify_all();
        }
    }
}

impl Searcher {
    /// Starts searching the pane's terminal for `query`, newest rows first,
    /// on a new thread. Dropping the searcher stops the thread (within one
    /// batch); start a new searcher when the query changes.
    pub fn start(
        terminal: std::sync::Arc<std::sync::Mutex<crabitty_vt_core::Terminal>>,
        query: Query,
        max_matches: u32,
        waker: std::sync::Arc<dyn crate::Waker>,
    ) -> Result<Self, SearchError> {
        let m = query.matcher()?;
        let max = max_matches.max(1);
        let shared = Arc::new(Shared::default());
        let worker = Worker::new(terminal, m, max as usize, Arc::clone(&shared), waker);
        std::thread::Builder::new()
            .name("search".into())
            .spawn(move || worker.run())
            .map_err(|_| SearchError::Regex("cannot start the search thread".into()))?;
        let mut s = Self::default();
        s.max_matches = max;
        s.shared = Some(shared);
        Ok(s)
    }

    /// Tells the thread that the pane produced output (or was cleared or
    /// resized): it matches the rows that moved into the scrollback and the
    /// live region again. Cheap; call it on every pane wake while searching.
    pub fn refresh(&self) {
        if let Some(s) = &self.shared {
            let mut sig = lock(&s.signal);
            sig.kick = true;
            sig.idle = false;
            s.cv.notify_all();
        }
    }

    /// Whether the thread has nothing left to do: the first scan is
    /// complete and every refresh has been handled. Results it produced
    /// before becoming idle are taken by the next [`poll`](Self::poll).
    pub fn is_settled(&self) -> bool {
        let Some(s) = &self.shared else {
            return true;
        };
        let sig = lock(&s.signal);
        sig.idle && !sig.kick && lock(&s.inbox).complete
    }

    /// The longest the thread has held the pane lock in one batch.
    pub fn max_lock_hold(&self) -> Duration {
        self.hold.max
    }

    /// Lock statistics of the search thread so far.
    pub fn lock_stats(&self) -> LockStats {
        self.hold
    }

    fn trim_to_cap(&mut self) {
        let max = self.max_matches as usize;
        if self.matches.len() > max {
            let excess = self.matches.len() - max;
            self.matches.drain(..excess);
            self.live_start = self.live_start.saturating_sub(excess);
            self.status.capped = true;
            self.shift_current(excess);
        }
    }

    fn shift_current(&mut self, removed_front: usize) {
        if let Some(c) = self.current {
            self.current = c.checked_sub(removed_front);
        }
    }

    fn apply(&mut self, op: Op) {
        let cur = self.current();
        match op {
            Op::Reset { screen, epoch } => {
                self.matches.clear();
                self.live_start = 0;
                self.current = None;
                self.status = SearchStatus::default();
                self.view = Some((screen, epoch));
                return;
            }
            Op::Older(mut v) => {
                let room = (self.max_matches as usize).saturating_sub(self.matches.len());
                if v.len() > room {
                    v.drain(..v.len() - room);
                    self.status.capped = true;
                }
                let n = v.len();
                self.matches.splice(0..0, v);
                self.live_start += n;
            }
            Op::Newer(v) => {
                self.matches.truncate(self.live_start);
                self.matches.extend(v);
                self.live_start = self.matches.len();
                self.trim_to_cap();
            }
            Op::Live(v) => {
                self.matches.truncate(self.live_start);
                self.matches.extend(v);
                self.trim_to_cap();
            }
            Op::Evict(oldest) => {
                let n = self.matches.partition_point(|m| m.start.row.0 < oldest);
                self.matches.drain(..n);
                self.live_start = self.live_start.saturating_sub(n);
            }
        }
        // Keep the current match by value; if it is gone, the nearest one.
        self.current = cur.and_then(|c| {
            if self.matches.is_empty() {
                return None;
            }
            let i = self.matches.partition_point(|m| *m < c);
            Some(i.min(self.matches.len() - 1))
        });
    }

    /// Takes results the thread produced since the last call (UI thread, on
    /// wake). Returns whether anything changed. The current match is kept
    /// while it exists; if its row was evicted or the live region changed
    /// under it, the nearest match becomes current.
    pub fn poll(&mut self) -> bool {
        let Some(shared) = self.shared.clone() else {
            return false;
        };
        let (ops, complete, capped, hold) = {
            let mut inbox = lock(&shared.inbox);
            (
                std::mem::take(&mut inbox.ops),
                inbox.complete,
                inbox.capped,
                inbox.hold,
            )
        };
        self.hold = hold;
        let before = (self.status, self.matches.len(), self.current());
        for op in ops {
            self.apply(op);
        }
        self.status.complete = complete;
        self.status.capped |= capped;
        self.status.found = u32::try_from(self.matches.len()).unwrap_or(u32::MAX);
        let after = (self.status, self.matches.len(), self.current());
        before != after
    }

    /// Progress.
    pub fn status(&self) -> SearchStatus {
        self.status
    }

    /// Matches found so far, oldest first.
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// The current match.
    pub fn current(&self) -> Option<Match> {
        self.current.and_then(|i| self.matches.get(i).copied())
    }

    /// 1-based position of the current match among [`matches`](Self::matches).
    pub fn current_index(&self) -> Option<usize> {
        self.current
            .filter(|&i| i < self.matches.len())
            .map(|i| i + 1)
    }

    /// Moves to the next (`forward`, towards newer output) or previous
    /// match, wrapping when `wrap`; returns the new current match, which the
    /// window scrolls into view and selects. With no current match either
    /// direction selects the newest match. `None` when there is no match or
    /// the end was reached without `wrap` (the current match stays).
    pub fn step(&mut self, forward: bool, wrap: bool) -> Option<Match> {
        let n = self.matches.len();
        if n == 0 {
            return None;
        }
        let next = match self.current.filter(|&i| i < n) {
            None => n - 1,
            Some(i) if forward && i + 1 < n => i + 1,
            Some(i) if !forward && i > 0 => i - 1,
            Some(_) if !wrap => return None,
            Some(_) if forward => 0,
            Some(_) => n - 1,
        };
        self.current = Some(next);
        self.current()
    }

    /// Appends highlights for the matches visible in `view`, in viewport
    /// coordinates, sorted by row then column; the current match is
    /// [`HighlightKind::SearchCurrent`]. Nothing when `view` shows another
    /// screen or epoch than the results (they are about to be replaced).
    pub fn highlights(&self, view: &ViewRows, out: &mut Vec<Highlight>) {
        if self.view != Some((view.screen, view.epoch)) || view.rows == 0 {
            return;
        }
        let top = view.top.0;
        let bottom = top + u64::from(view.rows);
        let first = self
            .matches
            .partition_point(|m| m.start.row.0.saturating_add(WIN) < top);
        let start_len = out.len();
        let current = self.current();
        for m in &self.matches[first..] {
            if m.start.row.0 >= bottom {
                break;
            }
            if m.end.row.0 < top {
                continue;
            }
            let kind = if Some(*m) == current {
                HighlightKind::SearchCurrent
            } else {
                HighlightKind::SearchMatch
            };
            for r in m.start.row.0.max(top)..=m.end.row.0.min(bottom - 1) {
                let s = if r == m.start.row.0 { m.start.col } else { 0 };
                let e = if r == m.end.row.0 {
                    m.end.col
                } else {
                    view.cols
                };
                let (s, e) = (s.min(view.cols), e.min(view.cols));
                if s < e {
                    out.push(Highlight {
                        span: Span {
                            row: (r - top) as u16,
                            start: s,
                            end: e,
                        },
                        kind,
                    });
                }
            }
        }
        out[start_len..].sort_by_key(|h| (h.span.row, h.span.start));
    }
}

// ------------------------------------------------------------- search bar

/// What a key did in the search bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchBarOutcome {
    /// Handled; redraw.
    Open,
    /// Escape: close the bar and remove the highlights (the selection
    /// stays).
    Closed,
    /// Enter or F3: move to the next newer match (`search_next`).
    Next,
    /// Shift+Enter or Shift+F3: the next older match (`search_previous`).
    Previous,
}

/// The search bar of one pane: the query being edited, the case and regex
/// toggles, the debounce, and the [`Searcher`] for the current query.
///
/// Lifecycle (the window drives it):
/// 1. `search` runs: [`SearchBar::new`] from `[search]`.
/// 2. Keys go to [`SearchBar::key`] (IME commits to
///    [`SearchBar::insert_text`]). On [`SearchBarOutcome::Next`] /
///    [`SearchBarOutcome::Previous`] the window calls
///    [`SearchBar::step`], scrolls the returned match to the middle of the
///    view and selects it.
/// 3. After edits the bar asks for a timer: [`SearchBar::deadline`]; at or
///    after it the window calls [`SearchBar::tick`], which starts the new
///    search (dropping the old one stops its thread).
/// 4. On wake the window calls [`SearchBar::poll`]; on pane output,
///    [`SearchBar::refresh`].
/// 5. Each frame: [`SearchBar::overlay`] into the overlay layer and
///    [`Searcher::highlights`] into the pane's `ViewInput::highlights`.
#[derive(Debug)]
pub struct SearchBar {
    /// The query text.
    pub query: String,
    /// Case rule (starts as `search.case`; Alt+C cycles it).
    pub case: SearchCase,
    /// Regular expression (starts as `search.regex`; Alt+R toggles it).
    pub regex: bool,
    /// Wrap around at the ends (`search.wrap`).
    pub wrap: bool,
    /// `search.max_matches`.
    pub max_matches: u32,
    error: Option<String>,
    searcher: Option<Searcher>,
    dirty: Option<Instant>,
}

impl SearchBar {
    /// A closed-query bar configured from `[search]`.
    pub fn new(config: &SearchConfig) -> Self {
        Self {
            query: String::new(),
            case: config.case,
            regex: config.regex,
            wrap: config.wrap,
            max_matches: config.max_matches,
            error: None,
            searcher: None,
            dirty: None,
        }
    }

    fn edited(&mut self, now: Instant) {
        self.dirty = Some(now);
    }

    /// Appends committed text (IME commit, paste) to the query.
    pub fn insert_text(&mut self, text: &str, now: Instant) -> SearchBarOutcome {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if crate::palette::push_capped(&mut self.query, &clean, MAX_QUERY_BYTES) {
            self.edited(now);
        }
        SearchBarOutcome::Open
    }

    /// Handles a key press while the bar has focus. Keys (Alt+C and Alt+R
    /// are our choice): Escape closes; Enter / F3 next, Shift+Enter /
    /// Shift+F3 previous; Backspace deletes a character; Alt+C cycles the
    /// case rule (smart, sensitive, insensitive); Alt+R toggles regular
    /// expressions; text is typed into the query.
    pub fn key(&mut self, key: &KeyEvent, now: Instant) -> SearchBarOutcome {
        if key.kind == KeyEventKind::Release {
            return SearchBarOutcome::Open;
        }
        let mods = key.mods.0
            & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SHIFT.0 | Modifiers::SUPER.0);
        let shift = mods == Modifiers::SHIFT.0;
        match key.key {
            Key::Named(NamedKey::Escape) => SearchBarOutcome::Closed,
            Key::Named(NamedKey::Enter | NamedKey::F(3)) if shift => SearchBarOutcome::Previous,
            Key::Named(NamedKey::Enter | NamedKey::F(3)) if mods == 0 => SearchBarOutcome::Next,
            Key::Named(NamedKey::Backspace) => {
                if self.query.pop().is_some() {
                    self.edited(now);
                }
                SearchBarOutcome::Open
            }
            Key::Char(c) if mods == Modifiers::ALT.0 && c.eq_ignore_ascii_case(&'c') => {
                self.case = match self.case {
                    SearchCase::Smart => SearchCase::Sensitive,
                    SearchCase::Sensitive => SearchCase::Insensitive,
                    SearchCase::Insensitive => SearchCase::Smart,
                };
                self.dirty = Some(now.checked_sub(SEARCH_DEBOUNCE).unwrap_or(now));
                SearchBarOutcome::Open
            }
            Key::Char(c) if mods == Modifiers::ALT.0 && c.eq_ignore_ascii_case(&'r') => {
                self.regex = !self.regex;
                self.dirty = Some(now.checked_sub(SEARCH_DEBOUNCE).unwrap_or(now));
                SearchBarOutcome::Open
            }
            _ => {
                if let Some(t) = crate::palette::typed_text(key) {
                    self.insert_text(&t, now)
                } else {
                    SearchBarOutcome::Open
                }
            }
        }
    }

    /// When the window should call [`tick`](Self::tick): the end of the
    /// debounce after the last edit; `None` when nothing is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.dirty.map(|d| d + SEARCH_DEBOUNCE)
    }

    /// Starts the search for the edited query once the debounce has passed.
    /// Returns whether a search was started or stopped (redraw). An empty
    /// query stops searching; an invalid one shows its error.
    pub fn tick(
        &mut self,
        now: Instant,
        terminal: &Arc<Mutex<Terminal>>,
        waker: &Arc<dyn crate::Waker>,
    ) -> bool {
        match self.deadline() {
            Some(d) if now >= d => {}
            _ => return false,
        }
        self.dirty = None;
        self.restart(terminal, waker);
        true
    }

    /// Starts the search for the current query now (no debounce).
    pub fn restart(&mut self, terminal: &Arc<Mutex<Terminal>>, waker: &Arc<dyn crate::Waker>) {
        self.searcher = None;
        self.error = None;
        if self.query.is_empty() {
            return;
        }
        let q = Query {
            text: self.query.clone(),
            case: self.case,
            regex: self.regex,
        };
        match Searcher::start(Arc::clone(terminal), q, self.max_matches, Arc::clone(waker)) {
            Ok(s) => self.searcher = Some(s),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Takes the thread's results (on wake). Returns whether to redraw.
    pub fn poll(&mut self) -> bool {
        self.searcher.as_mut().is_some_and(Searcher::poll)
    }

    /// New pane output (see [`Searcher::refresh`]).
    pub fn refresh(&self) {
        if let Some(s) = &self.searcher {
            s.refresh();
        }
    }

    /// Moves the current match (`search_next` / `search_previous`) with the
    /// configured wrap.
    pub fn step(&mut self, forward: bool) -> Option<Match> {
        let wrap = self.wrap;
        self.searcher.as_mut().and_then(|s| s.step(forward, wrap))
    }

    /// The running search, if the query is valid and not empty.
    pub fn searcher(&self) -> Option<&Searcher> {
        self.searcher.as_ref()
    }

    /// The error for the bar (invalid regular expression), if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The count shown in the bar: "3 of 41", "41 matches", "No matches",
    /// "41+ (searching)", and with the cap reached "100000+"; empty with no
    /// query.
    pub fn count_text(&self) -> String {
        let Some(s) = &self.searcher else {
            return String::new();
        };
        let st = s.status();
        let plus = if st.capped { "+" } else { "" };
        if !st.complete {
            return format!("{}+ (searching)", st.found);
        }
        match (s.current_index(), st.found) {
            (_, 0) => "No matches".into(),
            (Some(i), n) => format!("{i} of {n}{plus}"),
            (None, 1) if plus.is_empty() => "1 match".into(),
            (None, n) => format!("{n}{plus} matches"),
        }
    }

    /// The count in as few columns as possible, for a bar too narrow for
    /// [`count_text`](Self::count_text): "3/41", "41", "0", "41+…".
    pub fn count_text_short(&self) -> String {
        let Some(s) = &self.searcher else {
            return String::new();
        };
        let st = s.status();
        let plus = if st.capped { "+" } else { "" };
        if !st.complete {
            return format!("{}+…", st.found);
        }
        match s.current_index() {
            Some(i) => format!("{i}/{}{plus}", st.found),
            None => format!("{}{plus}", st.found),
        }
    }

    /// The bar's box in `pane` (`x, y, width, height`, physical pixels):
    /// one text row high at the pane's top right, at most 48 cells wide.
    pub fn overlay_rect(pane: [f32; 4], m: &OverlayMetrics) -> [f32; 4] {
        let (cw, ch) = (m.cell_width.max(1.0), m.cell_height.max(1.0));
        let pad = (ch * 0.25).round();
        let w = (48.0 * cw).min(pane[2] - 2.0 * cw).max(12.0 * cw);
        [
            pane[0] + (pane[2] - w - cw).max(0.0),
            pane[1] + pad,
            w,
            ch + 2.0 * pad,
        ]
    }

    /// Overlay items: a bar at the top-right of `pane` (`x, y, width,
    /// height` in physical pixels) with the magnifier, the query (and IME
    /// pre-edit), the count or error, the case (`Aa`) and regex (`.*`)
    /// toggles and a close icon.
    pub fn overlay(
        &self,
        pane: [f32; 4],
        m: &OverlayMetrics,
        style: &OverlayStyle,
        preedit: Option<&str>,
    ) -> Vec<ChromeItem> {
        let mut out = Vec::new();
        let cw = m.cell_width.max(1.0);
        let b = m.scale.max(1.0).round();
        let [x, y, w, h] = Self::overlay_rect(pane, m);
        let rect = |r: [f32; 4], color: [u8; 4], kind| ChromeItem::Rect {
            rect: r,
            color,
            kind,
            border: b,
        };
        out.push(rect(
            [x, y, w, h],
            style.background,
            crabitty_render::RectKind::Solid,
        ));
        out.push(rect(
            [x, y, w, h],
            style.border,
            crabitty_render::RectKind::Hollow,
        ));
        if let Some(edge) = style.edge {
            out.push(rect(
                [x + b, y + b, w - 2.0 * b, b],
                edge,
                crabitty_render::RectKind::Solid,
            ));
        }
        out.push(ChromeItem::Icon {
            icon: ChromeIcon::Search,
            rect: crate::chrome::icon_box([x, y, 2.0 * cw, h], m.scale),
            color: style.dim,
        });
        // Right to left: close, regex toggle, case toggle, count.
        let close_x = x + w - 2.0 * cw;
        out.push(ChromeItem::Icon {
            icon: ChromeIcon::Close,
            rect: crate::chrome::icon_box([close_x, y, 2.0 * cw, h], m.scale),
            color: style.dim,
        });
        let toggle = |out: &mut Vec<ChromeItem>, label: &str, tx: f32, on: bool| {
            if on {
                out.push(rect(
                    [tx, y + b, 3.0 * cw, h - 2.0 * b],
                    style.selected_background,
                    crabitty_render::RectKind::Solid,
                ));
            }
            out.push(ChromeItem::Text(crabitty_render::ChromeText {
                text: label.into(),
                rect: [tx, y, 3.0 * cw, h],
                color: if on { style.foreground } else { style.dim },
                align: TextAlign::Center,
                bold: on,
            }));
        };
        let regex_x = close_x - 3.0 * cw;
        toggle(&mut out, ".*", regex_x, self.regex);
        let case_x = regex_x - 3.0 * cw;
        let case_label = match self.case {
            SearchCase::Smart => "aA",
            SearchCase::Sensitive => "Aa",
            SearchCase::Insensitive => "aa",
        };
        toggle(&mut out, case_label, case_x, self.case != SearchCase::Smart);
        let (mut count, color) = match &self.error {
            Some(e) => (e.clone(), style.error),
            None => (self.count_text(), style.dim),
        };
        // A narrow pane: the short count rather than a cut-off long one.
        if self.error.is_none() && m.text_width(&count) + cw > w / 3.0 {
            count = self.count_text_short();
        }
        let count_w = (m.text_width(&count) + cw).min(w / 3.0);
        let count_x = case_x - count_w;
        out.push(ChromeItem::Text(crabitty_render::ChromeText {
            text: count,
            rect: [count_x, y, count_w, h],
            color,
            align: TextAlign::End,
            bold: false,
        }));
        let fx = x + 2.0 * cw;
        crate::palette::field(
            &mut out,
            [fx, y, (count_x - fx).max(cw), h],
            &self.query,
            preedit,
            style.foreground,
            style,
            m,
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::{Config, Limits};

    struct NoWake;
    impl crate::Waker for NoWake {
        fn wake(&self) {}
    }

    /// A line copied in one batch and finished in the next, after its rows
    /// were evicted, must not produce matches (found by the flood
    /// benchmark; deterministic here by driving the worker by hand).
    #[test]
    fn lines_finished_after_eviction_are_dropped() {
        // 4096 columns: 32 rows per batch. The lowest row of a batch is
        // buffered: its line is known to be complete only when the row
        // below is read.
        let t = Arc::new(Mutex::new(Terminal::new(Config {
            size: Size::new(4096, 2),
            limits: Limits {
                scrollback_rows: 200,
                ..Limits::default()
            },
            ..Config::default()
        })));
        for _ in 0..300 {
            lock(&t).advance(b"needle\r\n");
        }
        let q = Query {
            text: "needle".into(),
            case: SearchCase::Smart,
            regex: false,
        };
        let shared = Arc::new(Shared::default());
        let mut w = Worker::new(
            Arc::clone(&t),
            q.matcher().unwrap(),
            1_000_000,
            shared,
            Arc::new(NoWake),
        );
        let _ = w.init();
        assert!(w.pass().is_ok());
        assert!(w.back_batch().is_ok());
        assert!(!w.back.buf.is_empty(), "a line is buffered across batches");
        // Evict everything below and including the buffered rows.
        for _ in 0..300 {
            lock(&t).advance(b"short\r\n");
        }
        let oldest = lock(&t).grid().oldest_row_id().0;
        assert!(w.back.buf.iter().all(|r| r.id < oldest));
        let Ok(ops) = w.back_batch() else {
            panic!("no restart expected");
        };
        for op in ops {
            if let Op::Older(v) = op {
                assert!(v.iter().all(|m| m.start.row.0 >= oldest), "{v:?}");
            }
        }
        assert!(w.back_done);
    }
}
