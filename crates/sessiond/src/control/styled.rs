//! The part of `PaneCapture2` that only looks at a terminal: the rows a
//! capture takes, each with its colours when asked, the rows of history
//! above the screen, the cursor counted from the top of the screen, and the
//! modes the pane's program set.
//!
//! The rows are chosen as `PaneCapture` chooses them ([`super::capture`]);
//! this adds the colours of each row ([`crabitty_core::restore::styled_row`],
//! SGR only) and keeps `text` and `ansi` together within the caller's byte
//! limit and [`PART_TEXT_MAX`]. A cut drops the rows that a cut of
//! `PaneCapture` drops: the screen, a tail and a command's output keep
//! their newest rows, rows by id their oldest.

use crabitty_session_proto::automation::{
    MouseMode, PART_ROWS_MAX, PART_TEXT_MAX, PaneModes, ScreenPart, StyledRow,
};
use crabitty_session_proto::command::Refusal;
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{Grid, RowId};
use crabitty_vt_core::input::MouseTracking;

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
/// and whether the cursor shows.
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

/// Row `id` of `g` as text, with its colours when `styled`; `None` when
/// the grid no longer holds it.
fn styled_row(g: &Grid, id: u64, styled: bool) -> Option<StyledRow> {
    let r = g.row_by_id(RowId(id))?;
    let t = row_text(&r);
    Some(StyledRow {
        text: t.text,
        wrapped: t.wrapped,
        ansi: styled.then(|| crabitty_core::restore::styled_row(&r)),
    })
}

fn size_of(r: &StyledRow) -> usize {
    r.text.len() + r.ansi.as_ref().map_or(0, String::len)
}

/// Reads the rows `what` names from `t`, with their colours when `styled`
/// and, for the screen, up to `history` rows of the primary grid's
/// scrollback just above it (none while the alternate screen shows).
///
/// At most [`PART_ROWS_MAX`] rows over the rows and the history, and at
/// most [`PART_TEXT_MAX`] bytes of `text` and `ansi`; `max_rows` and
/// `max_bytes` can only lower these (0: the limit itself). History takes
/// what the rows left, newest first.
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
    let c = capture(t, what, max_rows, max_bytes)?;
    let g = match what {
        Selection::Screen => t.grid(),
        _ => t.primary_grid(),
    };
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
    // The history: the primary grid's rows above its screen, newest last.
    let mut past: Vec<StyledRow> = Vec::new();
    if history > 0 && matches!(what, Selection::Screen) && !c.alt_screen {
        let p = t.primary_grid();
        let top = p.active_row_id(0).0;
        let oldest = p.oldest_row_id().0;
        let room = row_limit.saturating_sub(rows.len());
        let want = usize::try_from(history).unwrap_or(usize::MAX);
        let mut id = top;
        while id > oldest && past.len() < want {
            if past.len() == room {
                truncated = true;
                break;
            }
            let Some(r) = styled_row(p, id - 1, styled) else {
                break;
            };
            if bytes + size_of(&r) > byte_limit {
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
    Ok(Captured2 {
        epoch: c.epoch,
        first,
        cursor_row: c.cursor.0,
        part: ScreenPart {
            rows,
            history: past,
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
