//! Saved screens written back as terminal output (remote-sessions spec
//! 5.10: a resurrected pane shows its saved scrollback above the new
//! shell's prompt).
//!
//! [`styled_rows`] turns the rows of an engine (normally one restored from
//! a saved state) into bytes that reproduce their text and renditions when
//! parsed: printable text and SGR sequences only, every row reset to the
//! default rendition before its line end. A daemon feeds them into a new
//! pane before the program's first output with
//! [`PaneInput::feed_prelude`](crate::PaneInput::feed_prelude) (or
//! [`Pane::spawn_streamed_with_prelude`](crate::Pane::spawn_streamed_with_prelude)),
//! so they are recorded in the pane's stream like any output and every
//! mirror shows them.
//!
//! What is kept: characters (grapheme clusters, wide characters), colours
//! (default, indexed, direct; foreground, background, underline),
//! attributes (bold, faint, italic, blink, inverse, invisible, strike,
//! overline) and underline styles, and soft wraps (a wrapped row
//! continues on the next, so the text reflows at the new width). What is
//! not: hyperlinks (their targets are untrusted and not re-armed), images,
//! prompt marks, line attributes. Control characters never pass: the rows
//! are untrusted.
//!
//! [`restored_prefix`] is the whole output above such a pane's prompt: the
//! rows of a saved state, a dim separator that says how old they are, and
//! a dim banner. The session daemon uses it for resurrected panes and the
//! GUI for the kept text of restored windows (`crate::kept_text`).

use std::fmt::Write as _;

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{Color, RowId, Style, Underline};
use crabitty_vt_core::snapshot::SavedState;

/// Rows of a saved state written above a new prompt at most.
pub const RESTORED_ROWS_MAX: usize = 10_000;

/// The output written above a restored pane's prompt: the rows of `saved`
/// (a state and its save time in ms) with their colours and attributes
/// (oldest first, at most [`RESTORED_ROWS_MAX`]; [`styled_rows`] of an
/// engine restored from the state), a dim separator line with the age in
/// minutes, and `banner` as a dim line. Only text and SGR: nothing else of
/// the state (titles, hyperlinks, modes, the parser's unfinished sequence,
/// images) becomes output, and control characters of the banner are
/// dropped. A state that does not restore gives no rows and no separator.
#[must_use]
pub fn restored_prefix(
    saved: Option<(&SavedState, u64)>,
    banner: Option<&str>,
    now_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some((state, saved_ms)) = saved
        && let Ok(t) = Terminal::restore_state(state, Default::default())
    {
        out = styled_rows(&t, RESTORED_ROWS_MAX);
        let age_min = now_ms.saturating_sub(saved_ms) / 60_000;
        out.extend_from_slice(
            format!("\x1b[2m--- restored scrollback, saved {age_min} min ago ---\x1b[m\r\n")
                .as_bytes(),
        );
    }
    if let Some(b) = banner {
        let clean: String = b.chars().filter(|c| !c.is_control()).collect();
        out.extend_from_slice(format!("\x1b[2m{clean}\x1b[m\r\n").as_bytes());
    }
    out
}

/// The rows from the oldest kept one (at most `max_rows` above the bottom
/// of the screen) to the screen's bottom, trailing blank rows left out, as
/// text and SGR (see the module documentation). Each row ends with
/// `\r\n` unless it soft-wraps into the next.
#[must_use]
pub fn styled_rows(t: &Terminal, max_rows: usize) -> Vec<u8> {
    let g = t.grid();
    let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
    let first = g
        .oldest_row_id()
        .0
        .max(bottom.saturating_sub((max_rows as u64).saturating_sub(1)));
    if max_rows == 0 {
        return Vec::new();
    }
    let mut rows: Vec<String> = Vec::new();
    let mut wrapped: Vec<bool> = Vec::new();
    for id in first..=bottom {
        let Some(r) = g.row_by_id(RowId(id)) else {
            continue;
        };
        let wraps = r.wrapped() && id < bottom;
        let cells: Vec<_> = r.cells().filter(|c| !c.is_spacer()).collect();
        // A row that ends here drops its trailing blanks that show nothing
        // (no background, not inverse); a wrapped row keeps every cell so
        // the next row continues at the right column.
        let keep = if wraps {
            cells.len()
        } else {
            cells
                .iter()
                .rposition(|c| !c.cell().is_empty() || shows_blank(c.style()))
                .map_or(0, |i| i + 1)
        };
        let mut out = String::new();
        let mut cur = Style::DEFAULT;
        for c in &cells[..keep] {
            let st = *c.style();
            if st != cur {
                push_sgr(&mut out, &st);
                cur = st;
            }
            if c.cell().is_empty() {
                out.push(' ');
            } else {
                let before = out.len();
                c.write_text(&mut out);
                if out[before..].chars().any(char::is_control) {
                    out.truncate(before);
                    out.push(' ');
                }
            }
        }
        if cur != Style::DEFAULT {
            out.push_str("\x1b[m");
        }
        rows.push(out);
        wrapped.push(wraps);
    }
    // Trailing blank rows (the empty bottom of the screen) are left out.
    while rows.last().is_some_and(String::is_empty) && wrapped.last() == Some(&false) {
        rows.pop();
        wrapped.pop();
    }
    if let Some(w) = wrapped.last_mut() {
        *w = false;
    }
    let mut bytes = Vec::new();
    for (r, w) in rows.iter().zip(&wrapped) {
        bytes.extend_from_slice(r.as_bytes());
        if !w {
            bytes.extend_from_slice(b"\r\n");
        }
    }
    bytes
}

/// Whether an empty cell of this rendition is visible (a background or
/// inverse video): such cells are written as spaces.
fn shows_blank(s: &Style) -> bool {
    s.bg != Color::Default || s.attributes.inverse
}

/// One SGR sequence setting exactly `s` (from the default rendition).
pub(crate) fn push_sgr(out: &mut String, s: &Style) {
    out.push_str("\x1b[0");
    let a = &s.attributes;
    for (on, code) in [
        (a.bold, "1"),
        (a.faint, "2"),
        (a.italic, "3"),
        (a.blink, "5"),
        (a.inverse, "7"),
        (a.invisible, "8"),
        (a.strikethrough, "9"),
        (a.overline, "53"),
    ] {
        if on {
            out.push(';');
            out.push_str(code);
        }
    }
    match s.underline {
        Underline::None => {}
        Underline::Single => out.push_str(";4"),
        Underline::Double => out.push_str(";4:2"),
        Underline::Curly => out.push_str(";4:3"),
        Underline::Dotted => out.push_str(";4:4"),
        Underline::Dashed => out.push_str(";4:5"),
    }
    push_color(out, s.fg, 30, 90, 38);
    push_color(out, s.bg, 40, 100, 48);
    match s.underline_color {
        Color::Default => {}
        Color::Palette(n) => {
            let _ = write!(out, ";58;5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";58;2;{r};{g};{b}");
        }
    }
    out.push('m');
}

fn push_color(out: &mut String, c: Color, base: u16, bright: u16, ext: u16) {
    match c {
        Color::Default => {}
        Color::Palette(n) if n < 8 => {
            let _ = write!(out, ";{}", base + u16::from(n));
        }
        Color::Palette(n) if n < 16 => {
            let _ = write!(out, ";{}", bright + u16::from(n - 8));
        }
        Color::Palette(n) => {
            let _ = write!(out, ";{ext};5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";{ext};2;{r};{g};{b}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::{Config, Size};

    fn term(cols: u16, rows: u16) -> Terminal {
        Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        })
    }

    /// Text and style of every cell of the rows of `t` holding text.
    fn cells(t: &Terminal) -> Vec<Vec<(String, Style)>> {
        let g = t.grid();
        let bottom = g.active_row_id(t.size().rows - 1).0;
        (g.oldest_row_id().0..=bottom)
            .filter_map(|id| g.row_by_id(RowId(id)))
            .map(|r| {
                r.cells()
                    .filter(|c| !c.is_spacer() && !c.cell().is_empty())
                    .map(|c| (c.text(), *c.style()))
                    .collect::<Vec<_>>()
            })
            .filter(|r| !r.is_empty())
            .collect()
    }

    #[test]
    fn rows_round_trip_with_their_renditions() {
        let mut a = term(20, 5);
        a.advance(
            b"\x1b[1;31mred bold\x1b[m plain\r\n\
              \x1b[38;5;200;48;2;1;2;3mext\x1b[0;4:3;58;2;9;8;7mcurly\x1b[m\r\n\
              \x1b[7minv\x1b[m \xe4\xb8\xad\xe6\x96\x87 e\xcc\x81\r\n\
              \x1b[92;104mbright\x1b[m\r\n\
              0123456789012345678901234\r\nlast",
        );
        let bytes = styled_rows(&a, 100);
        assert!(
            !bytes
                .iter()
                .any(|b| *b < 0x20 && !matches!(b, b'\r' | b'\n' | 0x1b))
        );
        let mut b = term(20, 8);
        b.advance(&bytes);
        assert_eq!(cells(&a), cells(&b));
        // The wrapped row continues: one logical line again.
        let g = b.grid();
        let wrapped = (g.oldest_row_id().0..=g.active_row_id(7).0)
            .filter_map(|id| g.row_by_id(RowId(id)))
            .filter(|r| r.wrapped())
            .count();
        assert_eq!(wrapped, 1);
    }

    #[test]
    fn only_the_newest_rows_and_no_trailing_blank_rows() {
        let mut a = term(10, 4);
        a.advance(b"one\r\ntwo\r\nthree\r\n\x1b[44m \x1b[m");
        let text = String::from_utf8(styled_rows(&a, 2)).unwrap();
        assert_eq!(text, "three\r\n\x1b[0;44m \x1b[m\r\n");
        let mut e = term(10, 4);
        e.advance(b"x\r\n\r\n");
        assert_eq!(styled_rows(&e, 100), b"x\r\n");
        assert!(styled_rows(&term(5, 2), 100).is_empty());
        assert!(styled_rows(&a, 0).is_empty());
    }
}
