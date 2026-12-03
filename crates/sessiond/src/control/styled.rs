//! A pane's screen as `PaneCapture2` and the screen stream carry it, built
//! in one place: the rows a capture takes, each with its colours when
//! asked, the rows of history above the screen, the cursor counted from the
//! top of the screen, and the modes the pane's program set.
//!
//! [`screen_part`] reads the screen for both: `capture --json --screen`
//! (through [`capture2`]) and every frame of a stream
//! (`actor/screen_watch.rs`). Each row is made by [`part_row`] (its text
//! as [`super::capture`] gives it, its colours from
//! [`crabitty_core::restore::styled_row`], SGR only), so a row of a capture
//! and the same row of a frame are the same bytes. The two readers differ
//! only in their caps and in what a cut gives up first ([`Fit`]).
//!
//! The other selections of a capture (a tail, rows by id, a command's
//! output) are chosen as `PaneCapture` chooses them ([`super::capture`]);
//! this adds the colours of each row and keeps `text` and `ansi` together
//! within the caller's byte limit and [`PART_TEXT_MAX`]. A cut drops the
//! rows that a cut of `PaneCapture` drops: a tail and a command's output
//! keep their newest rows, rows by id their oldest.

use crabitty_session_proto::automation::{
    MouseMode, PART_ROWS_MAX, PART_TEXT_MAX, PaneModes, ScreenPart, StyledRow,
};
use crabitty_session_proto::command::Refusal;
use crabitty_vt_core::grid::{RowId, RowRef};
use crabitty_vt_core::input::MouseTracking;
use crabitty_vt_core::{Screen, Terminal};

use super::{Selection, capture, lower, row_text};

/// What a `PaneCapture2` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captured2 {
    /// The geometry epoch of the grid that was read.
    pub epoch: u64,
    /// The id of the first row of `part.rows`.
    pub first: u64,
    /// The id of the cursor's row in the grid of the active screen.
    pub cursor_row: u64,
    /// The rows, the history, the cursor, the size and the modes.
    pub part: ScreenPart,
    /// A limit cut the answer, or rows are no longer kept.
    pub truncated: bool,
    /// The geometry epoch `next` belongs to: the primary grid's.
    pub next_epoch: u64,
    /// Where a later read of the primary grid goes on.
    pub next: u64,
    /// Bytes of `text` and `ansi` over the rows and the history.
    pub bytes: usize,
}

/// The modes of `t`'s program that change what keys and the mouse send,
/// and whether the cursor shows. modifyOtherKeys is told as 0, 1 or 2.
#[must_use]
pub fn modes(t: &Terminal) -> PaneModes {
    let m = t.input_modes();
    PaneModes {
        app_cursor: m.cursor_keys_application,
        app_keypad: m.keypad_application,
        bracketed_paste: m.bracketed_paste,
        cursor_visible: t.cursor().visible,
        kitty_flags: m.kitty.0,
        modify_other_keys: m.modify_other_keys.min(2),
        mouse: match m.mouse_tracking {
            MouseTracking::Off => MouseMode::Off,
            MouseTracking::X10 => MouseMode::X10,
            MouseTracking::Normal => MouseMode::Normal,
            MouseTracking::ButtonEvent => MouseMode::Button,
            MouseTracking::AnyEvent => MouseMode::Any,
        },
        focus_reporting: m.focus_reporting,
    }
}

/// One row as a part carries it: its text with the trailing blanks of a
/// row that ends its line removed, whether its line goes on in the next
/// row, and its colours when `styled`.
#[must_use]
pub fn part_row(r: &RowRef<'_>, styled: bool) -> StyledRow {
    let t = row_text(r);
    StyledRow {
        text: t.text,
        wrapped: t.wrapped,
        ansi: styled.then(|| crabitty_core::restore::styled_row(r)),
    }
}

fn size_of(r: &StyledRow) -> usize {
    r.text.len() + r.ansi.as_ref().map_or(0, String::len)
}

/// What a screen part gives up first when it is over its caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// A capture: the newest screen rows stay. Rows go from the top, for
    /// their text and then for their colours; the last row left stays,
    /// without its colours when they alone are over, and with its text cut
    /// when the text alone is over the hard limit. History takes the room
    /// the screen left, newest first.
    Newest,
    /// A frame of a stream: a screen over the caps loses all its colours,
    /// then the rows below those that fit, and gets no history. The rows
    /// kept are listed ([`ScreenRead::kept`]).
    Top,
}

/// The caps one reader of a screen sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// Most rows, the screen's and the history's together; never more than
    /// [`PART_ROWS_MAX`].
    pub rows: usize,
    /// Most bytes of `text` and `ansi` together; never more than
    /// [`PART_TEXT_MAX`].
    pub bytes: usize,
    /// What a cut gives up first.
    pub fit: Fit,
}

impl Caps {
    /// The hard caps of a part, cut as `fit` says.
    #[must_use]
    pub const fn hard(fit: Fit) -> Self {
        Self {
            rows: PART_ROWS_MAX,
            bytes: PART_TEXT_MAX,
            fit,
        }
    }
}

/// A screen as one reader gets it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenRead {
    /// The rows, the history, the cursor, the size and the modes.
    pub part: ScreenPart,
    /// Screen rows a cut took from the top ([`Fit::Newest`]).
    pub cut_top: usize,
    /// With [`Fit::Top`]: the screen rows kept, when not all of them fit.
    pub kept: Option<Vec<u16>>,
    /// A cap cut the screen or the history.
    pub truncated: bool,
    /// Bytes of `text` and `ansi` over the rows and the history.
    pub bytes: usize,
}

/// `t`'s screen as a part: the rows of the screen that is shown, top to
/// bottom, each with its colours when `styled`; up to `history` rows of
/// the primary screen's scrollback just above it, newest last (none while
/// the alternate screen shows); the cursor counted from the top of the
/// screen; the size and the modes. Within `caps`, cut as its [`Fit`] says.
#[must_use]
pub fn screen_part(t: &Terminal, styled: bool, history: usize, caps: Caps) -> ScreenRead {
    let row_cap = caps.rows.clamp(1, PART_ROWS_MAX);
    let byte_cap = caps.bytes.min(PART_TEXT_MAX);
    let g = t.grid();
    let mut rows: Vec<StyledRow> = (0..g.size().rows)
        .filter_map(|r| g.active_row(r))
        .map(|r| part_row(&r, styled))
        .collect();
    let alt_screen = t.active_screen() == Screen::Alternate;
    let mut truncated = false;
    let mut cut_top = 0;
    let mut kept = None;
    let mut bytes: usize;
    match caps.fit {
        Fit::Newest => {
            // The text first: from the bottom, the rows that fit.
            let mut take = 0;
            let mut text = 0usize;
            for r in rows.iter().rev() {
                if take == row_cap {
                    truncated = true;
                    break;
                }
                if text + r.text.len() > byte_cap {
                    truncated = true;
                    break;
                }
                text += r.text.len();
                take += 1;
            }
            // A single row whose text alone is over the hard limit is
            // given cut, so that a caller walking the rows always gets on;
            // a limit the caller lowered is kept to the byte.
            if take == 0 && byte_cap == PART_TEXT_MAX && !rows.is_empty() {
                take = 1;
                if let Some(r) = rows.last_mut() {
                    r.ansi = None;
                    let mut at = byte_cap;
                    while at > 0 && !r.text.is_char_boundary(at) {
                        at -= 1;
                    }
                    r.text.truncate(at);
                }
            }
            cut_top = rows.len() - take;
            rows.drain(..cut_top);
            // Then the colours: rows go from the top, but the last one
            // stays without its colours.
            bytes = rows.iter().map(size_of).sum();
            while bytes > byte_cap && !rows.is_empty() {
                truncated = true;
                if rows.len() == 1 {
                    bytes -= rows[0].ansi.take().map_or(0, |a| a.len());
                    break;
                }
                bytes -= size_of(&rows.remove(0));
                cut_top += 1;
            }
        }
        Fit::Top => {
            bytes = rows.iter().map(size_of).sum();
            if rows.len() > row_cap || bytes > byte_cap {
                // A screen over the caps on its own: without colours, then
                // the top rows that fit.
                truncated = true;
                for r in &mut rows {
                    r.ansi = None;
                }
                bytes = 0;
                let mut n = 0;
                for r in &rows {
                    if n == row_cap || bytes + r.text.len() > byte_cap {
                        break;
                    }
                    bytes += r.text.len();
                    n += 1;
                }
                rows.truncate(n);
                kept = Some((0..u16::try_from(n).unwrap_or(u16::MAX)).collect());
            }
        }
    }
    // The history: the primary grid's rows above its screen, newest first
    // until a cap is met, then put in order.
    let mut past: Vec<StyledRow> = Vec::new();
    if history > 0 && !alt_screen && kept.is_none() {
        let p = t.primary_grid();
        let oldest = p.oldest_row_id().0;
        let room = row_cap.saturating_sub(rows.len());
        let mut id = p.active_row_id(0).0;
        while id > oldest && past.len() < history {
            if past.len() == room {
                truncated = true;
                break;
            }
            let Some(r) = p.row_by_id(RowId(id - 1)).map(|r| part_row(&r, styled)) else {
                break;
            };
            if bytes + size_of(&r) > byte_cap {
                truncated = true;
                break;
            }
            bytes += size_of(&r);
            past.push(r);
            id -= 1;
        }
        past.reverse();
    }
    let cur = t.cursor();
    let size = t.size();
    ScreenRead {
        part: ScreenPart {
            rows,
            history: past,
            cursor: (cur.row, cur.col),
            size: (size.cols, size.rows),
            alt_screen,
            modes: modes(t),
        },
        cut_top,
        kept,
        truncated,
        bytes,
    }
}

/// Reads the rows `what` names from `t`, with their colours when `styled`
/// and, for the screen, up to `history` rows of the primary grid's
/// scrollback just above it (none while the alternate screen shows).
///
/// At most [`PART_ROWS_MAX`] rows over the rows and the history, and at
/// most [`PART_TEXT_MAX`] bytes of `text` and `ansi`; `max_rows` and
/// `max_bytes` can only lower these (0: the limit itself). History takes
/// what the rows left, newest first. The screen is read by
/// [`screen_part`] with [`Fit::Newest`], as a stream reads it.
///
/// # Errors
/// As [`capture`]: `Invalid` for a count of zero, `Gap` for rows by id
/// that are not kept.
pub fn capture2(
    t: &Terminal,
    what: Selection,
    history: u32,
    max_rows: u16,
    max_bytes: u32,
    styled: bool,
) -> Result<Captured2, Refusal> {
    let row_limit = lower(usize::from(max_rows), PART_ROWS_MAX);
    let byte_limit = lower(
        usize::try_from(max_bytes).unwrap_or(usize::MAX),
        PART_TEXT_MAX,
    );
    if matches!(what, Selection::Screen) {
        // The ids (the epoch, the cursor's row, where a later read goes
        // on) do not depend on the rows taken: one row is read for them.
        let c = capture(t, what, 1, 0)?;
        let s = screen_part(
            t,
            styled,
            usize::try_from(history).unwrap_or(usize::MAX),
            Caps {
                rows: row_limit,
                bytes: byte_limit,
                fit: Fit::Newest,
            },
        );
        return Ok(Captured2 {
            epoch: c.epoch,
            first: t.grid().active_row_id(0).0 + s.cut_top as u64,
            cursor_row: c.cursor.0,
            part: s.part,
            truncated: s.truncated,
            next_epoch: c.next_epoch,
            next: c.next,
            bytes: s.bytes,
        });
    }
    let c = capture(t, what, max_rows, max_bytes)?;
    let g = t.primary_grid();
    let keep_newest = !matches!(what, Selection::Rows { .. });
    let mut rows: Vec<StyledRow> = Vec::with_capacity(c.rows.len());
    for (i, r) in c.rows.iter().enumerate() {
        let ansi = if styled {
            g.row_by_id(RowId(c.first + i as u64))
                .map(|row| crabitty_core::restore::styled_row(&row))
        } else {
            None
        };
        rows.push(StyledRow {
            text: r.text.clone(),
            wrapped: r.wrapped,
            ansi,
        });
    }
    let mut first = c.first;
    let mut next = c.next;
    let mut truncated = c.truncated;
    let mut bytes: usize = rows.iter().map(size_of).sum();
    // The colours can take the rows over the byte limit: rows go from the
    // end a cut drops, but the last one stays without its colours, so that
    // a caller walking the rows always gets on.
    while bytes > byte_limit && !rows.is_empty() {
        truncated = true;
        if rows.len() == 1 {
            let r = &mut rows[0];
            bytes -= r.ansi.take().map_or(0, |a| a.len());
            break;
        }
        let gone = if keep_newest {
            first += 1;
            rows.remove(0)
        } else {
            // Rows by id are of the primary grid: a later read goes on
            // after the last one returned.
            let r = rows.pop().unwrap_or_else(|| unreachable!("not empty"));
            next = first + rows.len() as u64;
            r
        };
        bytes -= size_of(&gone);
    }
    let cur = t.cursor();
    Ok(Captured2 {
        epoch: c.epoch,
        first,
        cursor_row: c.cursor.0,
        part: ScreenPart {
            rows,
            history: Vec::new(),
            cursor: (cur.row, cur.col),
            size: c.size,
            alt_screen: c.alt_screen,
            modes: modes(t),
        },
        truncated,
        next_epoch: c.next_epoch,
        next,
        bytes,
    })
}

#[cfg(test)]
mod tests;
