//! `reflow` target: random content plus resize sequences, checking the
//! testable rules of spec section 6 through the public read API.
//!
//! Checked after every resize:
//! - size is the clamped request; cursor inside; pending wrap cleared; full
//!   damage; the primary grid's geometry epoch went up by one (spec 6,
//!   "It always");
//! - with the primary screen active and no scrollback eviction possible, the
//!   text of every logical line up to and including the cursor's line is
//!   unchanged (rules 1-3 and 5: rewrap and height changes move rows, they
//!   never change logical-line text), and the cursor stays on the same
//!   logical line;
//! - after widening and narrowing back to the original width, the cursor's
//!   offset within its logical line is unchanged (round-trip property). This
//!   is checked only when the grid holds no wide characters, because removed
//!   wrap spacers change the meaning of an offset (rule 2).

use hermitty_vt_core::grid::{CellFlags, Grid, RowRef};
use hermitty_vt_core::{Config, Screen, Size, Terminal};

use crate::check::{self, Origin};
use crate::grid_ops::CLUSTERS;
use crate::reader::Reader;

/// Logical lines of a primary grid (scrollback included) as text, and the
/// cursor's `(line index, offset)` (spec 6 rule 1 and rule 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lines {
    /// Text per logical line, spacers skipped, empty cells as spaces,
    /// trailing spaces trimmed.
    pub text: Vec<String>,
    /// Cursor line index and offset `row_in_line * cols + col`.
    pub cursor: (usize, usize),
    /// Any wide character or wrap spacer present.
    pub has_wide: bool,
    /// The cursor's logical line ends on the last row of the grid.
    pub cursor_line_at_bottom: bool,
}

fn row_text(row: RowRef<'_>, out: &mut String, has_wide: &mut bool) {
    for cell in row.cells() {
        let f = cell.flags();
        // A wrap spacer can outlive its wide character (the character is
        // overwritten); rule 2 removes it all the same.
        if f.contains(CellFlags::WIDE) || f.contains(CellFlags::WRAP_SPACER) {
            *has_wide = true;
        }
        if f.contains(CellFlags::SPACER) || f.contains(CellFlags::WRAP_SPACER) {
            continue;
        }
        if cell.cell().ch().is_none() {
            out.push(' ');
        } else {
            cell.write_text(out);
        }
    }
}

/// Collects the logical lines of `g` with the cursor at active `(row, col)`.
pub fn lines(g: &Grid, cursor_row: u16, cursor_col: u16) -> Lines {
    let cols = usize::from(g.size().cols);
    let h = g.history_len();
    let total = h + usize::from(g.size().rows);
    let cursor_abs = h + usize::from(cursor_row);
    let mut text = Vec::new();
    let mut cur = String::new();
    let mut row_in_line = 0usize;
    let mut cursor = (0, 0);
    let mut has_wide = false;
    let mut cursor_line_at_bottom = false;
    for i in 0..total {
        let row = if i < h {
            g.history_row(i)
        } else {
            u16::try_from(i - h).ok().and_then(|r| g.active_row(r))
        };
        let Some(row) = row else { break };
        if i == cursor_abs {
            cursor = (text.len(), row_in_line * cols + usize::from(cursor_col));
        }
        row_text(row, &mut cur, &mut has_wide);
        if row.wrapped() && i + 1 < total {
            row_in_line += 1;
        } else {
            if text.len() == cursor.0 && i >= cursor_abs && i + 1 == total {
                cursor_line_at_bottom = true;
            }
            text.push(cur.trim_end_matches(' ').to_string());
            cur.clear();
            row_in_line = 0;
        }
    }
    Lines {
        text,
        cursor,
        has_wide,
        cursor_line_at_bottom,
    }
}

fn snapshot(t: &Terminal) -> Lines {
    let c = t.cursor();
    lines(t.primary_grid(), c.row, c.col)
}

/// Content operations: text of several kinds, line breaks, background
/// colour (styled blanks survive trimming), erases and cursor moves.
fn content(r: &mut Reader<'_>, out: &mut Vec<u8>) {
    let a = r.u8();
    match a % 10 {
        0..=2 => {
            let len = usize::from(r.u8() % 100);
            out.extend(r.take(len).iter().map(|&x| 0x21 + x % 0x5E));
        }
        3 => {
            for i in 0..=(r.u8() % 12) {
                let c = char::from_u32(0x4E00 + u32::from(i) * 7).unwrap_or('?');
                out.extend_from_slice(c.to_string().as_bytes());
            }
        }
        4 => out.extend_from_slice(CLUSTERS[usize::from(r.u8() % 8)].as_bytes()),
        5 | 6 => out.extend_from_slice(b"\r\n"),
        7 => out.extend_from_slice(format!("\x1b[48;5;{}m  \x1b[K\x1b[0m", r.u8()).as_bytes()),
        8 => out.extend_from_slice(format!("\x1b[{}G", 1 + r.u8() % 64).as_bytes()),
        _ => out.extend_from_slice(b" "),
    }
}

fn check_resize(t: &Terminal, want: Size, epoch_before: u64) {
    let want = hermitty_vt_core::config::clamp_size(want);
    assert_eq!(t.size(), want, "resize did not apply the clamped size");
    assert!(!t.cursor().pending_wrap, "resize kept pending wrap");
    assert!(t.damage().is_full(), "resize did not set full damage");
    assert_eq!(
        t.primary_grid().geometry_epoch(),
        epoch_before + 1,
        "resize must increment the geometry epoch once"
    );
    check::terminal(t, Origin::Stream);
}

fn same_prefix(before: &Lines, after: &Lines, what: &str) {
    let n = before.cursor.0;
    assert_eq!(
        after.cursor.0, n,
        "{what}: cursor moved to another logical line"
    );
    assert_eq!(
        before.text.get(..n),
        after.text.get(..n),
        "{what}: logical-line text changed"
    );
    let (b, a) = (&before.text[n], &after.text[n]);
    if after.cursor_line_at_bottom {
        // Spec 6 rule 5: the cursor row stays in the active area, so rows of
        // the cursor's line that would fall below the new bottom are
        // dropped. What is left must be the start of the old text.
        assert!(
            b.starts_with(a.as_str()),
            "{what}: cursor line is not a prefix of its old text\n  before: {b:?}\n  after: {a:?}"
        );
    } else {
        assert_eq!(b, a, "{what}: logical-line text changed");
    }
}

fn resize(t: &mut Terminal, size: Size) {
    let epoch = t.primary_grid().geometry_epoch();
    let primary = t.active_screen() == Screen::Primary;
    let before = primary.then(|| snapshot(t));
    t.resize(size);
    check_resize(t, size, epoch);
    if let Some(before) = before {
        same_prefix(&before, &snapshot(t), "resize");
    }
}

/// Target body: header (columns, rows), then a mix of content operations and
/// resize operations. Opcode byte below 0x30 is a resize, 0x30..0x38 a
/// width round trip, anything else content.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let size = Size::new(1 + u16::from(r.u8() % 64), 1 + u16::from(r.u8() % 24));
    let mut config = Config {
        size,
        ..Config::default()
    };
    // Large enough that no input of libFuzzer's default length can evict.
    config.limits.scrollback_rows = 200_000;
    let mut t = Terminal::new(config);
    let mut buf = Vec::new();
    let mut steps = 0;
    while !r.is_empty() && steps < 256 {
        steps += 1;
        let op = r.u8();
        if op < 0x30 {
            let s = Size::new(u16::from(r.u8() % 80), u16::from(r.u8() % 30));
            resize(&mut t, s);
        } else if op < 0x38 {
            let original = t.size();
            let wider = Size::new(original.cols + 1 + u16::from(r.u8() % 40), original.rows);
            let before = snapshot(&t);
            resize(&mut t, wider);
            resize(&mut t, original);
            let after = snapshot(&t);
            if t.active_screen() == Screen::Primary {
                same_prefix(&before, &after, "round trip");
                if !before.has_wide && !after.has_wide {
                    assert_eq!(
                        before.cursor, after.cursor,
                        "round trip changed the cursor offset"
                    );
                }
            }
        } else {
            buf.clear();
            content(&mut r, &mut buf);
            t.advance(&buf);
            let _ = check::drain(&mut t);
        }
    }
    check::terminal(&t, Origin::Stream);
}
