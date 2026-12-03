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
//! [`styled_row`] is one row in the same form for a program that reads a
//! pane (`capture --styled`, the screen stream): its colours and styles as
//! SGR sequences and a reset at its end, and nothing else a terminal acts
//! on. Control characters are written out as `\xNN` or `\u{...}`. Every
//! other character is kept as it is, also the invisible ones: an emoji's
//! joiner and a variation selector are part of the text, and a reader gets
//! the row as the pane holds it. The row is untrusted text all the same;
//! the command line writes it into JSON with such characters as `\u`
//! escapes, which a JSON reader turns back into the same text.
//!
//! [`restored_prefix`] is the whole output above such a pane's prompt: the
//! rows of a saved state, a dim separator that says how old they are, and
//! a dim banner. The session daemon uses it for resurrected panes and the
//! GUI for the kept text of restored windows (`crate::kept_text`).

use std::fmt::Write as _;

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{Color, RowId, RowRef, Style, Underline};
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

/// One row as text with SGR sequences rebuilt from its cells: colours
/// (default, 16, 256 and direct) and styles only, the trailing cells that
/// show nothing left out, and a reset (`ESC [ m`) at the end, always.
/// Nothing else that a terminal acts on is written: hyperlinks, images and
/// marks are left out, and control characters come out as `\xNN` or
/// `\u{...}` (a backslash is written as it is). Invisible characters and
/// those that turn the direction of text around are kept: they belong to
/// the text (the joiner inside an emoji, a variation selector), and who
/// prints the row must treat it as untrusted. Wide characters take their
/// one cell; their spacer adds nothing.
#[must_use]
pub fn styled_row(row: &RowRef<'_>) -> String {
    let cells: Vec<_> = row.cells().filter(|c| !c.is_spacer()).collect();
    let keep = cells
        .iter()
        .rposition(|c| !c.cell().is_empty() || shows_blank(c.style()))
        .map_or(0, |i| i + 1);
    let mut out = String::new();
    let mut cur = Style::DEFAULT;
    let mut text = String::new();
    for c in &cells[..keep] {
        let st = *c.style();
        if st != cur {
            push_sgr(&mut out, &st);
            cur = st;
        }
        if c.cell().is_empty() {
            out.push(' ');
        } else {
            text.clear();
            c.write_text(&mut text);
            push_shown(&mut out, &text);
        }
    }
    out.push_str("\x1b[m");
    out
}

/// Appends `s` with every control character as `\xNN` (C0, DEL) or
/// `\u{NN}` (C1). Everything else is written as it is.
fn push_shown(out: &mut String, s: &str) {
    for c in s.chars() {
        let n = c as u32;
        if n < 0x20 || n == 0x7F {
            let _ = write!(out, "\\x{n:02x}");
        } else if (0x80..0xA0).contains(&n) {
            let _ = write!(out, "\\u{{{n:x}}}");
        } else {
            out.push(c);
        }
    }
}

/// Fuzz bodies (`fuzz/fuzz_targets/styled_row.rs` and the stable replay
/// test).
pub mod fuzz {
    use crabitty_vt_core::grid::RowId;
    use crabitty_vt_core::{Config, Size, Terminal};

    /// Whether `s` holds no escape sequence but SGR (`ESC [` digits, `;`
    /// and `:`, then `m`) and no other control character.
    #[must_use]
    pub fn only_sgr(s: &str) -> bool {
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                0x1B => {
                    if b.get(i + 1) != Some(&b'[') {
                        return false;
                    }
                    let mut j = i + 2;
                    while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';' || b[j] == b':') {
                        j += 1;
                    }
                    if b.get(j) != Some(&b'm') {
                        return false;
                    }
                    i = j + 1;
                    continue;
                }
                x if x < 0x20 || x == 0x7F => return false,
                _ => {}
            }
            i += 1;
        }
        // No C1 control character either.
        !s.chars().any(|c| (0x80..0xA0).contains(&(c as u32)))
    }

    /// Whatever a program writes, every row of the screen and of the
    /// scrollback comes out as text and SGR only, and ends with a reset.
    pub fn styled_row(data: &[u8]) {
        let (cols, data) = match data.split_first() {
            Some((c, rest)) => (u16::from(c % 40) + 1, rest),
            None => return,
        };
        let mut t = Terminal::new(Config {
            size: Size::new(cols, 4),
            ..Config::default()
        });
        t.advance(data);
        let g = t.grid();
        let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
        for id in g.oldest_row_id().0..=bottom {
            if let Some(r) = g.row_by_id(RowId(id)) {
                let out = super::styled_row(&r);
                assert!(only_sgr(&out), "{out:?}");
                assert!(out.ends_with("\x1b[m"), "{out:?}");
            }
        }
    }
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

    /// The rows of `t` from the oldest to the bottom of the screen, each as
    /// [`styled_row`] writes it.
    fn styled(t: &Terminal) -> Vec<String> {
        let g = t.grid();
        let bottom = g.active_row_id(t.size().rows - 1).0;
        (g.oldest_row_id().0..=bottom)
            .filter_map(|id| g.row_by_id(RowId(id)))
            .map(|r| styled_row(&r))
            .collect()
    }

    #[test]
    fn a_styled_row_rebuilds_colours_and_styles_and_ends_with_a_reset() {
        let mut a = term(40, 6);
        a.advance(
            b"\x1b[31mred\x1b[m \x1b[92;104mbright\x1b[m\r\n\
              \x1b[38;5;200mext\x1b[48;2;1;2;3mrgb\x1b[m\r\n\
              \x1b[1;2;3;5;7;8;9;53mall\x1b[m \x1b[4:3;58;2;9;8;7mcurly\x1b[m\r\n\
              plain\r\n",
        );
        let rows = styled(&a);
        assert_eq!(rows[0], "\x1b[0;31mred\x1b[0m \x1b[0;92;104mbright\x1b[m");
        assert_eq!(
            rows[1],
            "\x1b[0;38;5;200mext\x1b[0;38;5;200;48;2;1;2;3mrgb\x1b[m"
        );
        assert_eq!(
            rows[2],
            "\x1b[0;1;2;3;5;7;8;9;53mall\x1b[0m \x1b[0;4:3;58;2;9;8;7mcurly\x1b[m"
        );
        assert_eq!(rows[3], "plain\x1b[m");
        // An empty row is the reset alone; every row passes the check.
        assert_eq!(rows[4], "\x1b[m");
        for r in &rows {
            assert!(fuzz::only_sgr(r), "{r:?}");
        }
        // Written back into a terminal, the rows have their renditions.
        let mut b = term(40, 6);
        b.advance(rows.join("\r\n").as_bytes());
        assert_eq!(cells(&a), cells(&b));
    }

    #[test]
    fn wide_characters_and_combining_marks_keep_their_cells() {
        let mut a = term(20, 3);
        a.advance("\x1b[33m中文\x1b[m e\u{301}x".as_bytes());
        let rows = styled(&a);
        assert_eq!(rows[0], "\x1b[0;33m中文\x1b[0m e\u{301}x\x1b[m");
    }

    #[test]
    fn what_a_hostile_program_writes_never_becomes_an_escape_sequence() {
        let mut a = term(60, 4);
        // A title, a hyperlink, a bell, a cursor move, a C1 control,
        // invisible and direction-changing characters, a backslash.
        // The invisible characters are text and stay as the pane holds
        // them; nothing of it becomes a sequence.
        a.advance(
            "\x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ a\u{202e}b\u{200b}c\x07\
             \x1b[2C\u{9b}31mz\\"
                .as_bytes(),
        );
        let rows = styled(&a);
        for r in &rows {
            assert!(fuzz::only_sgr(r), "{r:?}");
            assert!(!r.contains("http") && !r.contains("title"), "{r:?}");
        }
        let all = rows.concat();
        assert!(all.contains("link") && all.contains("z\\"), "{all:?}");
    }

    /// A joiner inside an emoji, a variation selector and a character that
    /// turns the direction of text are part of the text: the row comes out
    /// as the pane holds it, never spelled out as `\u{...}`.
    #[test]
    fn invisible_characters_of_the_text_are_kept_as_the_pane_holds_them() {
        let mut a = term(40, 2);
        a.advance("ok \u{2764}\u{fe0f} \u{1f468}\u{200d}\u{1f469} a\u{202e}b e\u{301}".as_bytes());
        let g = a.grid();
        let row = g.row_by_id(g.active_row_id(0)).unwrap();
        let mut held = String::new();
        for c in row.cells().filter(|c| !c.is_spacer()) {
            if c.cell().is_empty() {
                held.push(' ');
            } else {
                c.write_text(&mut held);
            }
        }
        let out = styled_row(&row);
        assert_eq!(out, format!("{}\x1b[m", held.trim_end()));
        assert!(!out.contains("\\u{") && !out.contains("\\x"), "{out:?}");
        assert!(out.starts_with("ok \u{2764}"), "{out:?}");
        assert!(fuzz::only_sgr(&out), "{out:?}");
    }

    #[test]
    fn the_scan_finds_any_escape_that_is_not_sgr() {
        assert!(fuzz::only_sgr("\x1b[0;1;38:5:1mx\x1b[m"));
        for bad in [
            "\x1b[2J",
            "\x1b]0;t\x07",
            "\x1bc",
            "\x1b[1",
            "a\x07",
            "a\u{9b}31m",
            "\x1b[?25l",
            "\x7f",
        ] {
            assert!(!fuzz::only_sgr(bad), "{bad:?}");
        }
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
