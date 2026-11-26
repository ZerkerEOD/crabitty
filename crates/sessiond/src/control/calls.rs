//! The parts of the calls that wait (`PaneRead`, `PaneWait`, `PaneRun`)
//! that only look at a terminal or at numbers: the table of calls that wait
//! for their answer, where a read cursor stands now, the rows a read
//! returns, the search for a text, the checks before a command is typed,
//! the bytes typed, the output of a command and whether its end was
//! confirmed.
//!
//! Nothing here touches a connection or a pane's program, and nothing here
//! keeps anything that grows with a pane's output: a read keeps a cursor, a
//! search keeps a row id and at most the length of what it looks for, and
//! the output of a command is read once, bounded by what the caller asked
//! for. The actor (`actor/control/calls.rs`) keeps the order of the checks.

use std::collections::{BTreeMap, VecDeque};

use crabitty_session_proto::command::{MarkLevel, Refusal};
use crabitty_session_proto::control::{
    CALLS_MAX, CAPTURE_ROWS_MAX, CAPTURE_TEXT_MAX, Gap, OutputPartial, READ_TAIL_MAX,
    RUN_COMMAND_MAX, RUN_OUTPUT_DEFAULT, RUN_OUTPUT_MAX, ReadCursor, ReadStart, Rights, RowText,
    WAITS_MAX,
};
use crabitty_session_proto::ids::Instance;
use crabitty_vt_core::grid::{Grid, RowId, RowRef};
use crabitty_vt_core::{Screen, Terminal};

use super::{cut_to, lower, row_text};

/// Changes of size a pane remembers for read cursors.
pub const RESIZES_KEPT: usize = 4;
/// How long a `PaneRun` waits for the shell to report that the command
/// started.
pub const RUN_START_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a `PaneRun` waits, after the end mark, for the next prompt that
/// can confirm the end.
pub const RUN_CONFIRM_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
/// How often waiting calls look at their panes: the output debounce.
pub const POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// How long the unfinished row of a waiting read must stay quiet, once it
/// changed, before the read answers with it.
pub const TAIL_QUIET: std::time::Duration = std::time::Duration::from_millis(100);
/// Rows one search for a text looks at in one go; the rest waits for the
/// next look.
pub const SEEK_ROWS: usize = CAPTURE_ROWS_MAX;

// ------------------------------------------------------------ the table

/// Why a call cannot wait for its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// A call with the same number is waiting.
    Taken,
    /// The table, or its share of waits, is full.
    Full,
}

impl Admit {
    /// The refusal and the sentence for the caller.
    #[must_use]
    pub const fn refusal(self) -> (Refusal, &'static str) {
        match self {
            Self::Taken => (
                Refusal::Invalid,
                "a call with this number is still waiting for its answer",
            ),
            Self::Full => (Refusal::Limit, "too many calls are waiting for an answer"),
        }
    }
}

/// The calls of one connection that wait for their answer: at most
/// [`CALLS_MAX`], of which at most [`WAITS_MAX`] wait for something in a
/// pane.
#[derive(Debug)]
pub struct Table<T> {
    calls: BTreeMap<u32, (bool, T)>,
    waits: usize,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self {
            calls: BTreeMap::new(),
            waits: 0,
        }
    }
}

impl<T> Table<T> {
    /// Whether `call` could wait now, as a wait or not, without taking a
    /// place.
    ///
    /// # Errors
    /// [`Admit`].
    pub fn check(&self, call: u32, wait: bool) -> Result<(), Admit> {
        if self.calls.contains_key(&call) {
            return Err(Admit::Taken);
        }
        if self.calls.len() >= CALLS_MAX || (wait && self.waits >= WAITS_MAX) {
            return Err(Admit::Full);
        }
        Ok(())
    }

    /// Puts `item` in as call `call`.
    ///
    /// # Errors
    /// [`Admit`]; the table is unchanged then.
    pub fn insert(&mut self, call: u32, wait: bool, item: T) -> Result<(), Admit> {
        self.check(call, wait)?;
        self.calls.insert(call, (wait, item));
        self.waits += usize::from(wait);
        Ok(())
    }

    /// Takes call `call` out.
    pub fn remove(&mut self, call: u32) -> Option<T> {
        let (wait, item) = self.calls.remove(&call)?;
        self.waits -= usize::from(wait);
        Some(item)
    }

    /// Call `call`.
    #[must_use]
    pub fn get(&self, call: u32) -> Option<&T> {
        self.calls.get(&call).map(|(_, t)| t)
    }

    /// Call `call`, to change.
    pub fn get_mut(&mut self, call: u32) -> Option<&mut T> {
        self.calls.get_mut(&call).map(|(_, t)| t)
    }

    /// The numbers of the calls, lowest first.
    #[must_use]
    pub fn ids(&self) -> Vec<u32> {
        self.calls.keys().copied().collect()
    }

    /// The calls.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &T)> {
        self.calls.iter().map(|(k, (_, t))| (*k, t))
    }

    /// Takes every call out, lowest number first.
    pub fn drain(&mut self) -> Vec<(u32, T)> {
        self.waits = 0;
        std::mem::take(&mut self.calls)
            .into_iter()
            .map(|(k, (_, t))| (k, t))
            .collect()
    }

    /// How many calls wait.
    #[must_use]
    pub fn len(&self) -> usize {
        self.calls.len()
    }

    /// No call waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// How many of them wait for something in a pane.
    #[must_use]
    pub fn waits(&self) -> usize {
        self.waits
    }
}

// ----------------------------------------------------- where rows went

/// One change of a pane's size, as read cursors need it: the row the
/// terminal cursor was on before, and where that row's text went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resize {
    /// The geometry epoch before.
    pub old_epoch: u64,
    /// The row id before.
    pub old_row: u64,
    /// The geometry epoch after.
    pub new_epoch: u64,
    /// The row id after.
    pub new_row: u64,
}

/// What a pane remembers for read cursors: its last changes of size and
/// its last reset. Small and fixed in size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    resizes: VecDeque<Resize>,
    /// The geometry epoch and the first row id after the last reset.
    reset: Option<(u64, u64)>,
}

impl Track {
    /// Notes a change of size; the oldest is forgotten past
    /// [`RESIZES_KEPT`].
    pub fn resized(&mut self, r: Resize) {
        if self.resizes.len() == RESIZES_KEPT {
            self.resizes.pop_front();
        }
        self.resizes.push_back(r);
    }

    /// Notes a reset: rows before `row` of `epoch` are gone, and no cursor
    /// from before is carried through a change of size any more.
    pub fn reset(&mut self, epoch: u64, row: u64) {
        self.resizes.clear();
        self.reset = Some((epoch, row));
    }

    /// The changes of size remembered, oldest first.
    pub fn resizes(&self) -> impl Iterator<Item = &Resize> {
        self.resizes.iter()
    }

    /// Where row `row` of epoch `epoch` is in epoch `now`: `Ok` with its
    /// row id, or why it cannot be said. A row at or after the row the
    /// terminal cursor was on at a change of size goes on where that row
    /// went; a row before it, or an epoch not remembered, cannot be
    /// carried.
    ///
    /// # Errors
    /// [`Gap::Resized`] or [`Gap::Reset`].
    pub fn carry(&self, epoch: u64, row: u64, now: u64) -> Result<u64, Gap> {
        let (mut e, mut r) = (epoch, row);
        // Each step moves to a later epoch, so the walk ends within the
        // table's length.
        for _ in 0..=self.resizes.len() {
            if e == now {
                return match self.reset {
                    Some((re, rr)) if re == now && r < rr => Err(Gap::Reset),
                    _ => Ok(r),
                };
            }
            let Some(step) = self.resizes.iter().find(|s| s.old_epoch == e) else {
                break;
            };
            if r < step.old_row {
                return Err(Gap::Resized);
            }
            e = step.new_epoch;
            r = step.new_row;
        }
        match self.reset {
            Some((re, _)) if re >= epoch => Err(Gap::Reset),
            _ => Err(Gap::Resized),
        }
    }
}

// --------------------------------------------------------------- reads

/// The row id of the primary grid's top active row and of the row the
/// terminal cursor is on (the end of what is finished). While the
/// alternate screen is shown nothing is finished: the end is then the top.
fn ends(t: &Terminal) -> (u64, u64) {
    let g = t.primary_grid();
    let top = g.active_row_id(0).0;
    if t.active_screen() == Screen::Alternate {
        return (top, top);
    }
    let rows = g.size().rows.max(1);
    let cur = g.active_row_id(t.cursor().row.min(rows - 1)).0;
    (top, cur)
}

/// A read cursor at the end of what is finished now.
#[must_use]
pub fn cursor_now(t: &Terminal, instance: Instance) -> ReadCursor {
    ReadCursor {
        instance,
        epoch: t.primary_grid().geometry_epoch(),
        row: ends(t).1,
    }
}

/// The first row a connection without the right to read history may read:
/// the top of the screen when it first read the pane, carried like a
/// cursor. It is never moved back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Floor {
    instance: Instance,
    epoch: u64,
    row: u64,
}

impl Floor {
    /// The floor of a first read now.
    #[must_use]
    pub fn now(t: &Terminal, instance: Instance) -> Self {
        let g = t.primary_grid();
        Self {
            instance,
            epoch: g.geometry_epoch(),
            row: g.active_row_id(0).0,
        }
    }

    /// The floor in the terminal's epoch now. One that cannot be carried
    /// is moved up to the top of the screen, which only hides more.
    #[must_use]
    pub fn carried(self, t: &Terminal, instance: Instance, track: &Track) -> Self {
        let g = t.primary_grid();
        let epoch = g.geometry_epoch();
        let top = g.active_row_id(0).0;
        if self.instance != instance {
            return Self::now(t, instance);
        }
        match track.carry(self.epoch, self.row, epoch) {
            Ok(row) => Self {
                instance,
                epoch,
                row,
            },
            Err(_) => Self {
                instance,
                epoch,
                row: top,
            },
        }
    }

    /// The row id.
    #[must_use]
    pub const fn row(self) -> u64 {
        self.row
    }
}

/// What a read asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadAsk {
    /// Where the last answer ended.
    pub cursor: Option<ReadCursor>,
    /// Where to start without one.
    pub start: ReadStart,
    /// The caller's limit on rows (0: the daemon's).
    pub max_rows: u16,
    /// The caller's limit on bytes (0: the daemon's).
    pub max_bytes: u32,
}

/// What a read found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOut {
    /// Why the rows do not go on from the cursor.
    pub gap: Option<Gap>,
    /// The finished rows.
    pub rows: Vec<RowText>,
    /// The unfinished row, when the main screen is shown and it holds text.
    pub tail: Option<String>,
    /// Where the next read goes on.
    pub cursor: ReadCursor,
    /// The alternate screen is shown.
    pub alt_screen: bool,
    /// Bytes of text in `rows`.
    pub bytes: usize,
}

/// The text of the row the terminal cursor is on, cut to
/// [`READ_TAIL_MAX`]; `None` while the alternate screen is shown or when
/// the row is empty.
#[must_use]
pub fn tail(t: &Terminal) -> Option<String> {
    if t.active_screen() == Screen::Alternate {
        return None;
    }
    let g = t.primary_grid();
    let (_, cur) = ends(t);
    let mut text = row_text(&g.row_by_id(RowId(cur))?).text;
    text.truncate(text.trim_end_matches(' ').len());
    cut_to(&mut text, READ_TAIL_MAX);
    (!text.is_empty()).then_some(text)
}

/// The first row a read returns, and the gap before it.
fn start_of(
    t: &Terminal,
    instance: Instance,
    track: &Track,
    ask: &ReadAsk,
    floor: Option<u64>,
) -> (u64, Option<Gap>) {
    let g = t.primary_grid();
    let epoch = g.geometry_epoch();
    let oldest = g.oldest_row_id().0;
    let (top, end) = ends(t);
    let (mut start, mut gap) = match ask.cursor {
        None => (
            match ask.start {
                ReadStart::Now => end,
                ReadStart::Screen => top,
                ReadStart::Oldest => oldest,
            },
            None,
        ),
        Some(c) if c.instance != instance => (top, Some(Gap::Respawned)),
        Some(c) => match track.carry(c.epoch, c.row, epoch) {
            Ok(row) => (row, None),
            Err(Gap::Reset) => {
                let after = track.reset.map_or(top, |(_, r)| r);
                (after, Some(Gap::Reset))
            }
            Err(g) => (top, Some(g)),
        },
    };
    if start < oldest {
        if gap.is_none() && ask.cursor.is_some() {
            gap = Some(Gap::Evicted {
                skipped: oldest - start,
            });
        }
        start = oldest;
    }
    if let Some(f) = floor
        && start < f
    {
        // Rows from before the floor count as gone for this reader.
        if gap.is_none() && ask.cursor.is_some() {
            gap = Some(Gap::Evicted { skipped: f - start });
        }
        start = f;
    }
    // A cursor ahead of what is written (none the daemon gave) goes on at
    // the end. While the alternate screen is shown the cursor is left as
    // it is: nothing is finished then.
    if t.active_screen() == Screen::Primary {
        start = start.min(end);
    }
    (start, gap)
}

/// The finished rows from the cursor (or the start) on, within the limits:
/// at most [`CAPTURE_ROWS_MAX`] rows and [`CAPTURE_TEXT_MAX`] bytes, which
/// `max_rows` and `max_bytes` can only lower. A first row longer than the
/// byte limit is returned cut, so that a reader always gets on. `floor`:
/// rows before it are not returned (they count as gone).
#[must_use]
pub fn read(
    t: &Terminal,
    instance: Instance,
    track: &Track,
    ask: &ReadAsk,
    floor: Option<u64>,
) -> ReadOut {
    let g = t.primary_grid();
    let epoch = g.geometry_epoch();
    let alt_screen = t.active_screen() == Screen::Alternate;
    let (_, end) = ends(t);
    let (start, gap) = start_of(t, instance, track, ask, floor);
    // While the alternate screen is shown no row is finished, not even
    // the rows of the main screen's history.
    let end = if alt_screen { start } else { end };
    let row_limit = lower(usize::from(ask.max_rows), CAPTURE_ROWS_MAX);
    let byte_limit = lower(
        usize::try_from(ask.max_bytes).unwrap_or(usize::MAX),
        CAPTURE_TEXT_MAX,
    );
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    let mut next = start;
    while next < end && rows.len() < row_limit {
        let Some(r) = g.row_by_id(RowId(next)) else {
            break;
        };
        let mut row = row_text(&r);
        if bytes + row.text.len() > byte_limit {
            if !rows.is_empty() {
                break;
            }
            cut_to(&mut row.text, byte_limit);
        }
        bytes += row.text.len();
        rows.push(row);
        next += 1;
    }
    ReadOut {
        gap,
        rows,
        tail: tail(t),
        cursor: ReadCursor {
            instance,
            epoch,
            row: next,
        },
        alt_screen,
        bytes,
    }
}

/// Whether a waiting read has something to answer now: a gap, or a
/// finished row after its start.
#[must_use]
pub fn read_has_news(
    t: &Terminal,
    instance: Instance,
    track: &Track,
    ask: &ReadAsk,
    floor: Option<u64>,
) -> bool {
    let (start, gap) = start_of(t, instance, track, ask, floor);
    gap.is_some() || (t.active_screen() == Screen::Primary && start < ends(t).1)
}

// ------------------------------------------------------- text searches

/// The largest index at or below `at` that is a character boundary of `s`.
fn floor_boundary(s: &str, at: usize) -> usize {
    let mut i = at.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Looks for `needle` in the rows `from..to` of `g`, a wrapped line read
/// whole: each row is searched with the end of the row before it when that
/// row wrapped into it, so the work is one substring search per row and
/// nothing longer than the needle is kept between rows. `skip` bytes of the
/// first row are left out. Returns the row id where a match starts.
fn seek_rows(g: &Grid, needle: &str, from: u64, to: u64, skip: usize) -> Option<u64> {
    let keep = needle.len().saturating_sub(1);
    // The end of the row before, when it wrapped, and the row it began on.
    let mut carry = String::new();
    let mut carry_row = from;
    for id in from..to {
        let r = g.row_by_id(RowId(id))?;
        let row = row_text(&r);
        let text = if id == from {
            &row.text[floor_boundary(&row.text, skip)..]
        } else {
            row.text.as_str()
        };
        let mut hay = std::mem::take(&mut carry);
        let carried = hay.len();
        hay.push_str(text);
        if let Some(i) = hay.find(needle) {
            return Some(if i < carried { carry_row } else { id });
        }
        if row.wrapped && keep > 0 {
            let cut = floor_boundary(&hay, hay.len().saturating_sub(keep));
            carry_row = if cut < carried { carry_row } else { id };
            carry = hay[cut..].to_owned();
        } else {
            carry_row = id + 1;
        }
    }
    None
}

/// What a search for a text found in one look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    /// Found, starting on this row.
    Found(u64),
    /// Not found in what is there.
    No,
    /// Not found yet, and rows are left that this look did not reach.
    Behind,
}

/// A search for a text in what a pane writes after the call arrived
/// (`TextScope::New`). It keeps where it got to and how much of the first
/// row was there before; nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeekNew {
    needle: String,
    instance: Instance,
    epoch: u64,
    /// The first row not searched to its end: the start of the line that
    /// was not finished at the last look.
    row: u64,
    /// Bytes of `row` that were there when the call arrived.
    skip: usize,
}

impl SeekNew {
    /// A search that starts at the row the cursor is on, after what that
    /// row holds now.
    #[must_use]
    pub fn new(t: &Terminal, instance: Instance, needle: String) -> Self {
        let g = t.primary_grid();
        let (_, cur) = ends(t);
        let skip = g
            .row_by_id(RowId(cur))
            .map_or(0, |r| row_text(&r).text.len());
        Self {
            needle,
            instance,
            epoch: g.geometry_epoch(),
            row: cur,
            skip,
        }
    }

    /// One look, over at most [`SEEK_ROWS`] rows of the primary grid: the
    /// finished rows from where the last look stopped, and the row the
    /// cursor is on. A start that cannot be carried through a change of
    /// size or a reset goes on at the cursor, after what its row holds:
    /// text can be missed then, never found where it was before.
    pub fn look(&mut self, t: &Terminal, instance: Instance, track: &Track) -> Seek {
        let g = t.primary_grid();
        let epoch = g.geometry_epoch();
        let (_, cur) = ends(t);
        let carried = if instance == self.instance {
            track.carry(self.epoch, self.row, epoch).ok()
        } else {
            None
        };
        match carried {
            Some(row) => self.row = row,
            None => {
                let fresh = Self::new(t, instance, std::mem::take(&mut self.needle));
                *self = fresh;
            }
        }
        self.epoch = epoch;
        self.instance = instance;
        let oldest = g.oldest_row_id().0;
        if self.row < oldest {
            self.row = oldest;
            self.skip = 0;
        }
        // The rows of this look, the cursor's own row included while the
        // main screen is shown.
        let shown = t.active_screen() == Screen::Primary;
        let last = if shown { cur + 1 } else { cur };
        let to = last.min(self.row.saturating_add(SEEK_ROWS as u64));
        if let Some(row) = seek_rows(g, &self.needle, self.row, to, self.skip) {
            return Seek::Found(row);
        }
        // Go on next time at the start of the line that is not finished:
        // the row after the last row of this look that ended a line.
        let mut next = self.row;
        for id in self.row..to.min(cur) {
            if g.row_by_id(RowId(id)).is_some_and(|r| !r.wrapped()) {
                next = id + 1;
            }
        }
        // One line longer than a look goes on near the end of what was
        // searched: as many rows back as the text has bytes, so a match
        // across the two looks still lies whole in the next one.
        if to < last && next == self.row {
            next = to
                .saturating_sub(self.needle.len() as u64)
                .max(self.row + 1);
        }
        if next != self.row {
            self.skip = 0;
        }
        self.row = next;
        if to < last { Seek::Behind } else { Seek::No }
    }
}

/// Looks for `needle` on the screen that is shown, a wrapped line read
/// whole. Returns the row id (of that screen's grid) where it starts.
#[must_use]
pub fn seek_screen(t: &Terminal, needle: &str) -> Option<u64> {
    let g = t.grid();
    let rows = g.size().rows.max(1);
    let top = g.active_row_id(0).0;
    let end = g.active_row_id(rows - 1).0 + 1;
    seek_rows(g, needle, top, end, 0)
}

// ----------------------------------------------------------------- runs

/// Why a command line cannot be typed, whatever the pane.
///
/// # Errors
/// `Invalid` for an empty line or one of blanks only, a line break or a
/// control character other than a tab; `TooLarge` over [`RUN_COMMAND_MAX`]
/// bytes.
pub fn check_command(command: &str) -> Result<(), (Refusal, &'static str)> {
    // A line of blanks starts nothing: the shell would only print its
    // prompt again and the caller would wait for a start that never comes.
    if command.trim().is_empty() {
        return Err((Refusal::Invalid, "there is no command to run"));
    }
    if command.len() > RUN_COMMAND_MAX {
        return Err((Refusal::TooLarge, "a command line is at most 4096 bytes"));
    }
    if command.chars().any(|c| c != '\t' && c.is_control()) {
        return Err((
            Refusal::Invalid,
            "a command is one line, with no control character but a tab",
        ));
    }
    Ok(())
}

/// The bytes of output a run returns at most for `max_output`.
#[must_use]
pub fn output_limit(max_output: u32) -> usize {
    if max_output == u32::MAX {
        RUN_OUTPUT_DEFAULT
    } else {
        usize::try_from(max_output)
            .unwrap_or(usize::MAX)
            .min(RUN_OUTPUT_MAX)
    }
}

/// The bytes a run types: the command as a paste when the program asked
/// for bracketed paste, else as it is, and one carriage return.
///
/// # Errors
/// `Invalid` when the program did not ask for bracketed paste and the
/// command holds a tab (it would start completion), or when nothing is
/// left of the command after the paste filter.
pub fn run_bytes(t: &Terminal, command: &str) -> Result<Vec<u8>, (Refusal, &'static str)> {
    let mut out = Vec::with_capacity(command.len() + 16);
    if t.input_modes().bracketed_paste {
        t.encode_paste(command, &mut out);
        if out.is_empty() {
            return Err((
                Refusal::Invalid,
                "nothing of the command is left after the paste filter",
            ));
        }
    } else {
        if command.contains('\t') {
            return Err((
                Refusal::Invalid,
                "this shell did not ask for bracketed paste, so a tab cannot be typed",
            ));
        }
        out.extend_from_slice(command.as_bytes());
    }
    out.push(b'\r');
    Ok(out)
}

/// What decides whether a run may type now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptFacts {
    /// The pane's program has ended.
    pub exited: bool,
    /// The alternate screen is shown.
    pub alt_screen: bool,
    /// How much the shell reported.
    pub level: MarkLevel,
    /// The pane was started with the bundled integration of a shell that
    /// sends start marks.
    pub integrated: bool,
    /// The last mark was a prompt (jobs state).
    pub at_prompt: bool,
    /// Where the command line starts (jobs state).
    pub input_at: Option<(u64, u16)>,
    /// The terminal cursor: row id and column.
    pub cursor: (u64, u16),
    /// The pane has a jobs secret.
    pub secret: bool,
    /// A jobs report came after the last start mark.
    pub fresh: bool,
    /// Another run is in progress on the pane.
    pub busy: bool,
}

/// The seven conditions of a prompt a run may type at, in their order.
///
/// # Errors
/// The refusal of the first that fails, with its sentence.
pub fn may_type(f: &PromptFacts) -> Result<(), (Refusal, &'static str)> {
    if f.exited {
        return Err((Refusal::PaneExited, "the program in this pane has ended"));
    }
    if f.alt_screen {
        return Err((Refusal::AltScreen, "a full-screen program is open"));
    }
    if f.level != MarkLevel::Full && !f.integrated {
        return Err((
            Refusal::NoIntegration,
            "the shell in this pane does not report when a command starts",
        ));
    }
    if !f.at_prompt || f.input_at.is_none() {
        return Err((Refusal::NotAtPrompt, "the shell is not at a prompt"));
    }
    if f.input_at != Some(f.cursor) {
        return Err((Refusal::LineNotEmpty, "there is text on the command line"));
    }
    if f.secret && !f.fresh {
        return Err((
            Refusal::NotAtPrompt,
            "the shell has not confirmed this prompt yet",
        ));
    }
    if f.busy {
        return Err((Refusal::Busy, "another command is running in this pane"));
    }
    Ok(())
}

/// Whether the end of a run rests on more than marks: counts the marks
/// after the run's start and decides at the first prompt after an end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Confirm {
    ends: u32,
    starts: u32,
    decided: Option<bool>,
}

impl Confirm {
    /// An end mark came.
    pub fn end(&mut self) {
        self.ends = self.ends.saturating_add(1);
    }

    /// Another start mark came.
    pub fn start(&mut self) {
        self.starts = self.starts.saturating_add(1);
    }

    /// A command-line mark came. After an end, it decides: confirmed only
    /// with a jobs secret, exactly one end, no other start and a fresh jobs
    /// report.
    pub fn input(&mut self, secret: bool, fresh: bool) {
        if self.decided.is_none() && self.ends > 0 {
            self.decided = Some(secret && self.ends == 1 && self.starts == 0 && fresh);
        }
    }

    /// The verdict, once there is one.
    #[must_use]
    pub const fn decided(&self) -> Option<bool> {
        self.decided
    }
}

/// The text of the cells `from..to` of a row, spacers left out, an empty
/// cell as a space.
fn segment(r: &RowRef<'_>, from: u16, to: u16) -> String {
    let mut seg = String::new();
    for col in from..to.min(r.cols()) {
        if let Some(cell) = r.cell(col) {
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
    seg
}

/// The output of a command from `start` (row id and column of its start
/// mark) to `end` (of its end), rows joined with a line feed and a wrapped
/// row joined to the next without one, a row's trailing blanks removed when
/// it ends a line. At most `max` bytes; when cut, the end is kept and the
/// second value is true. The work is bounded by `max`: the rows are read
/// from the end back until enough was read.
#[must_use]
pub fn output(t: &Terminal, start: (u64, u16), end: (u64, u16), max: usize) -> (String, bool) {
    if max == 0 || end.0 < start.0 {
        return (String::new(), false);
    }
    let g = t.primary_grid();
    // An end in the first column ends with the line break before it.
    let last = if end.1 == 0 && end.0 > start.0 {
        end.0 - 1
    } else {
        end.0
    };
    let mut pieces: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut cut = false;
    let mut id = last + 1;
    while id > start.0 {
        id -= 1;
        let Some(r) = g.row_by_id(RowId(id)) else {
            break;
        };
        let from = if id == start.0 { start.1 } else { 0 };
        let to = if id == end.0 { end.1 } else { r.cols() };
        let mut seg = segment(&r, from, to);
        let wrapped = id < last && r.wrapped();
        if !wrapped {
            seg.truncate(seg.trim_end_matches(' ').len());
            if id < last {
                seg.push('\n');
            }
        }
        total += seg.len();
        pieces.push(seg);
        if total > max {
            cut = true;
            break;
        }
    }
    let mut out = String::with_capacity(total.min(max + 4));
    for p in pieces.iter().rev() {
        out.push_str(p);
    }
    if out.len() > max {
        let mut at = out.len() - max;
        while at < out.len() && !out.is_char_boundary(at) {
            at += 1;
        }
        out.drain(..at);
        cut = true;
    }
    (out, cut)
}

/// The output of a closed command record, at most `max` bytes, its end
/// kept: the text, whether it was cut, and why it may be incomplete. A
/// record whose start or end the daemon cannot place has no output.
#[must_use]
pub fn record_output(
    r: &crate::commands::Record,
    t: &Terminal,
    max: usize,
) -> (String, bool, Option<OutputPartial>) {
    use crabitty_session_proto::command::{CommandRows, RowsLost};
    let alt = r.alt_screen.then_some(OutputPartial::AltScreen);
    let end = match r.end {
        crate::commands::Anchor::Live(p) => t.pin_position(p),
        _ => None,
    };
    let start = match r.start {
        crate::commands::Anchor::Live(p) => t.pin_position(p),
        _ => None,
    };
    match (crate::commands::rows::rows_of(r, t), start, end) {
        (CommandRows::Known { clipped, first, .. }, s, Some((erow, ecol))) => {
            let from = match s {
                Some((row, col)) if !clipped => (row.0, col),
                _ => (first, 0),
            };
            let (text, cut) = output(t, from, (erow.0, ecol), max);
            let partial = alt.or(clipped.then_some(OutputPartial::Evicted));
            (text, cut, partial)
        }
        (CommandRows::Lost(RowsLost::Erased), ..) => {
            (String::new(), false, Some(OutputPartial::Erased))
        }
        (CommandRows::Lost(RowsLost::Evicted), ..) => {
            (String::new(), false, Some(OutputPartial::Evicted))
        }
        _ => (String::new(), false, Some(OutputPartial::Untracked)),
    }
}

/// The rights a run needs to type at all, and whether a person must allow
/// it (`Some(true)`). `None`: it may not write. Typing never happens
/// without [`Rights::WRITE`] in this build: a write a person must allow is
/// refused before it is typed.
#[must_use]
pub const fn write_gate(rights: Rights) -> Option<bool> {
    if rights.has(Rights::WRITE) {
        Some(false)
    } else if rights.has(Rights::WRITE_ASK) {
        Some(true)
    } else {
        None
    }
}

// ----------------------------------------------------------------- fuzz

/// Fuzz body (`control_calls`): random calls of a control connection, as
/// the parts here see them, against a terminal fed random output, changes
/// of size and resets. After every step the table of waiting calls is
/// within its limits, a read stays within its limits and never returns a
/// row past the cursor, and nothing would be typed without the right to
/// write.
#[doc(hidden)]
pub fn fuzz_control_calls(data: &[u8]) {
    use crabitty_vt_core::{Config, Limits, Size};

    let mut it = data.iter().copied();
    let mut byte = || it.next();
    let (Some(cols), Some(rows), Some(back)) = (byte(), byte(), byte()) else {
        return;
    };
    let size = Size::new(u16::from(cols % 60) + 2, u16::from(rows % 20) + 2);
    let mut t = Terminal::new(Config {
        size,
        limits: Limits {
            scrollback_rows: u32::from(back % 64),
            ..Limits::default()
        },
        ..Config::default()
    });
    let instance = Instance(1);
    let mut track = Track::default();
    let mut table: Table<u8> = Table::default();
    let mut cursor: Option<ReadCursor> = None;
    let mut seek: Option<SeekNew> = None;
    let mut floor: Option<Floor> = None;
    let mut asks = AsksModel::default();
    while let Some(op) = byte() {
        let arg = byte().unwrap_or(0);
        if op >= 0xE0 {
            asks.step(op, arg);
            continue;
        }
        match op % 12 {
            0 => {
                let wait = arg & 1 == 1;
                let _ = table.insert(u32::from(arg >> 1), wait, arg);
            }
            1 => {
                let _ = table.remove(u32::from(arg >> 1));
            }
            2 => {
                let n = usize::from(arg % 32);
                let text: Vec<u8> = (0..n).map(|_| byte().unwrap_or(b'\n')).collect();
                t.advance(&text);
                let _ = t.drain_events().count();
            }
            3 => {
                // A change of size, as the daemon makes one.
                let old_epoch = t.primary_grid().geometry_epoch();
                let old_row = ends(&t).1;
                let pin = t.pin(RowId(old_row), 0);
                t.resize(Size::new(u16::from(arg % 60) + 2, u16::from(arg % 17) + 2));
                if let Some(p) = pin {
                    if let Some((row, _)) = t.pin_position(p) {
                        track.resized(Resize {
                            old_epoch,
                            old_row,
                            new_epoch: t.primary_grid().geometry_epoch(),
                            new_row: row.0,
                        });
                    }
                    t.unpin(p);
                }
            }
            4 => {
                t.advance(b"\x1bc");
                let _ = t.drain_events().count();
                let g = t.primary_grid();
                track.reset(g.geometry_epoch(), g.oldest_row_id().0);
            }
            5 | 6 => {
                let ask = ReadAsk {
                    cursor,
                    start: match arg % 3 {
                        0 => ReadStart::Now,
                        1 => ReadStart::Screen,
                        _ => ReadStart::Oldest,
                    },
                    max_rows: u16::from(arg),
                    max_bytes: u32::from(arg) * 7,
                };
                let f = floor.map(|f| {
                    let f = f.carried(&t, instance, &track);
                    floor = Some(f);
                    f.row()
                });
                let out = read(&t, instance, &track, &ask, f);
                let (_, end) = ends(&t);
                assert!(out.rows.len() <= CAPTURE_ROWS_MAX);
                assert!(out.bytes <= CAPTURE_TEXT_MAX);
                assert!(out.alt_screen || out.cursor.row <= end);
                assert!(!out.alt_screen || out.rows.is_empty());
                assert!(out.tail.as_ref().is_none_or(|s| s.len() <= READ_TAIL_MAX));
                if let Some(f) = f {
                    assert!(out.rows.is_empty() || out.cursor.row - out.rows.len() as u64 >= f);
                }
                let _ = read_has_news(&t, instance, &track, &ask, f);
                cursor = Some(if op % 12 == 5 {
                    out.cursor
                } else {
                    ReadCursor {
                        instance: Instance(u32::from(arg % 2) + 1),
                        epoch: u64::from(arg % 4),
                        row: u64::from(arg) * 3,
                    }
                });
            }
            7 => {
                floor = Some(Floor::now(&t, instance));
            }
            8 => {
                let needle: String = (0..(arg % 6) + 1)
                    .map(|_| char::from(b'a' + byte().unwrap_or(0) % 4))
                    .collect();
                match &mut seek {
                    Some(s) => {
                        let _ = s.look(&t, instance, &track);
                    }
                    None => seek = Some(SeekNew::new(&t, instance, needle.clone())),
                }
                let _ = seek_screen(&t, &needle);
            }
            9 => {
                let n = usize::from(arg % 40);
                let cmd: String = (0..n).map(|_| char::from(byte().unwrap_or(b'x'))).collect();
                let rights = Rights(byte().unwrap_or(0));
                let typed = match (check_command(&cmd), write_gate(rights)) {
                    (Ok(()), Some(false)) => run_bytes(&t, &cmd).ok(),
                    _ => None,
                };
                if typed.is_some() {
                    assert!(rights.has(Rights::WRITE));
                }
                if let Some(b) = typed {
                    assert_eq!(b.last(), Some(&b'\r'));
                    assert_eq!(b.iter().filter(|&&c| c == b'\r').count(), 1);
                }
            }
            10 => {
                let g = t.primary_grid();
                let oldest = g.oldest_row_id().0;
                let (_, end) = ends(&t);
                let a = oldest + u64::from(arg) % (end - oldest + 1);
                let b = a + u64::from(byte().unwrap_or(0)) % (end - a + 1);
                let max = usize::from(byte().unwrap_or(0)) * 13;
                let (s, _) = output(&t, (a, u16::from(arg % 7)), (b, u16::from(arg % 5)), max);
                assert!(s.len() <= max);
            }
            _ => {
                let mut c = Confirm::default();
                for k in 0..(arg % 8) {
                    match (arg >> k) & 3 {
                        0 => c.end(),
                        1 => c.start(),
                        _ => c.input(arg & 0x40 != 0, arg & 0x80 != 0),
                    }
                }
                if c.decided() == Some(true) {
                    assert!(arg & 0xC0 == 0xC0);
                }
            }
        }
        assert!(table.len() <= CALLS_MAX);
        assert!(table.waits() <= WAITS_MAX);
        assert!(table.waits() <= table.len());
    }
}

/// The model of the writes that wait for a person, for the fuzz body: a
/// line of requests per session, shown, answered from any connection,
/// timed out, cancelled, ended with their pane or their approver. Each
/// request stands for one write; it is "written" only when an answer that
/// counted allowed it.
#[derive(Default)]
struct AsksModel {
    asks: super::approve::Asks<u32>,
    next_key: u32,
    clock_ms: u64,
    /// Request id to the connection it was shown to.
    shown: std::collections::BTreeMap<u64, u64>,
    /// Ids handed out, for answers to pick from.
    ids: Vec<u64>,
    /// How often each write was written.
    written: std::collections::BTreeMap<u32, u32>,
    start: Option<std::time::Instant>,
}

impl AsksModel {
    fn now(&mut self) -> std::time::Instant {
        *self.start.get_or_insert_with(std::time::Instant::now)
            + std::time::Duration::from_millis(self.clock_ms)
    }

    fn step(&mut self, op: u8, arg: u8) {
        use crabitty_session_proto::control::ApprovalChoice;
        let session = u64::from(arg % 3);
        let now = self.now();
        match op & 7 {
            0 => {
                let key = self.next_key;
                self.next_key += 1;
                let until = now + std::time::Duration::from_millis(u64::from(arg % 8) * 10);
                if let Ok(id) = self.asks.push(session, key, until, arg & 1 == 1) {
                    self.ids.push(id);
                }
            }
            1 => {
                if let Some((id, _)) = self.asks.next_to_show(session) {
                    let conn = u64::from(arg >> 4);
                    if self.asks.show(id, conn, conn + 100) {
                        self.shown.insert(id, conn);
                    }
                }
            }
            2 | 3 => {
                let Some(&id) = self.ids.get(usize::from(arg) % self.ids.len().max(1)) else {
                    return;
                };
                let conn = u64::from(arg >> 4);
                let choice = match op % 3 {
                    0 => ApprovalChoice::Once,
                    1 => ApprovalChoice::Session,
                    _ => ApprovalChoice::Deny,
                };
                if let Some(d) = self.asks.answer(conn, id, choice) {
                    // Only the connection it was shown to decided.
                    assert_eq!(self.shown.get(&d.id), Some(&conn));
                    assert_eq!(d.client, conn + 100);
                    if d.verdict != super::approve::Verdict::Deny {
                        let n = self.written.entry(d.key).or_insert(0);
                        *n += 1;
                        assert_eq!(*n, 1, "a write allowed twice");
                    }
                    // A second answer to it finds nothing.
                    assert!(self.asks.answer(conn, id, choice).is_none());
                }
            }
            4 => {
                self.clock_ms += u64::from(arg);
                let now = self.now();
                for g in self.asks.due(now) {
                    assert!(!self.written.contains_key(&g.key));
                }
            }
            5 => {
                let key = u32::from(arg) % self.next_key.max(1);
                if let Some(g) = self.asks.remove_key(key) {
                    assert!(!self.written.contains_key(&g.key));
                }
            }
            6 => {
                let gone = u64::from(arg >> 4);
                for g in self.asks.approvers_lost(|conn, _| conn != gone) {
                    assert!(!self.written.contains_key(&g.key));
                }
            }
            _ => {
                // A pane ends: the writes for it go.
                for g in self
                    .asks
                    .remove_where(|_, k, _| k % 4 == u32::from(arg % 4))
                {
                    assert!(!self.written.contains_key(&g.key));
                }
            }
        }
        assert!(self.asks.well_formed());
        // A written write has left the table.
        for key in self.written.keys() {
            assert!(self.asks.remove_where(|_, k, _| k == key).is_empty());
        }
    }
}

#[cfg(test)]
mod tests;
