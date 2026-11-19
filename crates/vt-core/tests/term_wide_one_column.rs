//! Wide characters where only one column is available, and the resets and
//! resizes around them (spec 5 "Wide characters", spec 6 rules 3 and 5).
//! Each test pins a class of defect found by the `reflow` and `terminal`
//! fuzz targets; the minimised inputs are in `fuzz/regressions/`.

mod term_support;

use crabitty_vt_core::grid::CellFlags;
use crabitty_vt_core::snapshot::SaveOptions;
use crabitty_vt_core::{Config, Size, Terminal};
use term_support::*;

/// Logical lines of the primary grid, scrollback included: wrap spacers
/// skipped, trailing spaces trimmed, trailing empty lines dropped.
fn logical_lines(t: &Terminal) -> Vec<String> {
    let g = t.primary_grid();
    let h = g.history_len();
    let mut out = Vec::new();
    let mut cur = String::new();
    for i in 0..h + usize::from(g.size().rows) {
        let row = if i < h {
            g.history_row(i)
        } else {
            g.active_row(u16::try_from(i - h).unwrap())
        }
        .unwrap();
        for c in row.cells() {
            let f = c.flags();
            if f.contains(CellFlags::SPACER) || f.contains(CellFlags::WRAP_SPACER) {
                continue;
            }
            if c.cell().is_empty() {
                cur.push(' ');
            } else {
                c.write_text(&mut cur);
            }
        }
        if !row.wrapped() {
            out.push(cur.trim_end().to_owned());
            cur.clear();
        }
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// No cell of the primary grid (scrollback included) has `flag`.
fn none_has(t: &Terminal, flag: CellFlags) -> bool {
    let g = t.primary_grid();
    let h = g.history_len();
    (0..h)
        .filter_map(|i| g.history_row(i))
        .chain((0..g.size().rows).filter_map(|r| g.active_row(r)))
        .all(|r| r.cells().all(|c| !c.flags().contains(flag)))
}

/// `restore(save(t))` succeeds and reproduces the state.
fn assert_restores(t: &Terminal) {
    let saved = t.save_state(&SaveOptions::default());
    let back = Terminal::restore_state(&saved, t.config().clone())
        .unwrap_or_else(|e| panic!("restore of a fresh save failed: {e}"));
    assert_eq!(back.save_state(&SaveOptions::default()), saved);
}

// ----- reflow to one column (fuzz class `reflow-text-changed`) -----

#[test]
fn reflow_to_one_column_keeps_wide_clusters() {
    for cluster in [
        "\u{1F44D}\u{1F3FD}",
        "\u{4E00}",
        "\u{2764}\u{FE0F}",
        "\u{1100}\u{1161}\u{11A8}",
    ] {
        let mut t = with(40, 10, &format!("{cluster}       BBBBBB"));
        let before = logical_lines(&t);
        t.resize(Size::new(1, 1));
        assert_eq!(logical_lines(&t), before, "{cluster:?} lost at one column");
        assert!(
            none_has(&t, CellFlags::WIDE),
            "no wide cell fits one column"
        );
        assert_restores(&t);
        // Back to 40 columns: the text is still there, one column wide.
        t.resize(Size::new(40, 10));
        assert_eq!(logical_lines(&t), before);
        assert_restores(&t);
    }
}

#[test]
fn reflow_to_one_column_keeps_the_hyperlink_of_a_wide_character() {
    let mut t = with(
        10,
        3,
        "\x1b]8;;https://example.org/\x1b\\\u{4E00}\x1b]8;;\x1b\\x",
    );
    t.resize(Size::new(1, 4));
    assert_eq!(logical_lines(&t), ["\u{4E00}x"]);
    let g = t.primary_grid();
    let h = g.history_len();
    let linked = (0..h)
        .filter_map(|i| g.history_row(i))
        .chain((0..g.size().rows).filter_map(|r| g.active_row(r)))
        .flat_map(|r| {
            r.cells()
                .map(|c| c.hyperlink().is_some())
                .collect::<Vec<_>>()
        })
        .filter(|&l| l)
        .count();
    assert_eq!(linked, 1, "one linked cell, spans valid");
    assert_restores(&t);
}

// ----- printing into one column (fuzz class `reflow-cursor-offset`) -----

#[test]
fn wide_character_in_one_column_screen_is_stored_narrow_without_wrap_spacer() {
    // U+1100 U+1161 U+11A8 is one cluster led by a wide jamo.
    let t = with(1, 3, "\u{1100}\u{1161}\u{11A8}");
    assert_eq!(cell(&t, 0, 0), "\u{1100}\u{1161}\u{11A8}");
    assert!(!flags(&t, 0, 0).contains(CellFlags::WIDE));
    assert!(none_has(&t, CellFlags::WRAP_SPACER), "no stray wrap spacer");
    assert_eq!(
        cur(&t),
        (0, 0, true),
        "pending wrap as after any last-column print"
    );
    let t = with(1, 3, "\u{4E00}\u{4E01}");
    assert_eq!(screen(&t), "\u{4E00}|\u{4E01}|");
    assert!(none_has(&t, CellFlags::WRAP_SPACER));
}

#[test]
fn margins_never_make_a_one_column_region() {
    // DECSLRM needs left < right, so 3;3 is ignored and the character
    // keeps two columns; only a 1-column screen is a one-column region.
    let t = with(6, 3, "\x1b[?69h\x1b[3;3s\x1b[1;3H\u{4E00}");
    assert!(flags(&t, 0, 2).contains(CellFlags::WIDE));
    // The smallest region, 3;4, still takes a wide character whole.
    let t = with(6, 3, "\x1b[?69h\x1b[3;4s\x1b[1;3Hx\u{4E00}");
    assert_eq!(screen(&t), "  x|  \u{4E00}|");
    assert!(flags(&t, 0, 3).contains(CellFlags::WRAP_SPACER));
    assert_pairs(&t);
}

#[test]
fn wide_character_without_autowrap_in_one_column_is_stored_narrow() {
    let t = with(1, 2, "\x1b[?7l\u{4E00}\u{4E01}");
    assert_eq!(
        screen(&t),
        "\u{4E01}|",
        "overwrites the last column, like any character"
    );
}

#[test]
fn round_trip_from_one_column_keeps_the_cursor_offset() {
    let mut t = with(1, 1, "  \u{1100}\u{1161}\u{11A8}");
    let before = (logical_lines(&t), cur(&t));
    t.resize(Size::new(22, 1));
    t.resize(Size::new(1, 1));
    assert_eq!((logical_lines(&t), cur(&t)), (before.0, (0, 0, false)));
    // Offset 2 of the line: two blanks, then the cluster under the cursor.
    assert_eq!(cell(&t, 0, 0), "\u{1100}\u{1161}\u{11A8}");
}

// ----- reset in VT52 mode (fuzz class `terminal-restore-value`) -----

#[test]
fn reset_in_vt52_mode_returns_the_parser_to_ansi() {
    let mut t = with(10, 3, "\x1b[?2l");
    assert!(
        t.save_state(&SaveOptions::default()).parser_mode
            == crabitty_vt_core::parser::ParserMode::Vt52
    );
    t.reset();
    assert_restores(&t);
    // ANSI sequences work again: CUF 5 then print.
    t.advance(b"\x1b[5Ca");
    assert_eq!(line(&t, 0), "     a");
}

// ----- height: rows below the cursor that cannot be kept (spec 6 rule 5) -----

#[test]
fn shrink_drops_cursor_line_rows_below_the_new_bottom() {
    let mut config = Config {
        size: Size::new(20, 5),
        ..Config::default()
    };
    config.limits.scrollback_rows = 1000;
    let mut t = Terminal::new(config);
    t.advance(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMN\x1b[1;1H");
    t.resize(Size::new(1, 10));
    // The cursor row stays in the active area, at the top; rows 10.. of
    // its line cannot go anywhere and are dropped.
    assert_eq!(cur(&t), (0, 0, false));
    assert_eq!(t.primary_grid().history_len(), 0);
    assert_eq!(logical_lines(&t), ["abcdefghij"]);
    assert_restores(&t);
}
