//! SGR, DECSCA, DECSCUSR, SPA/EPA (WP-term-b).

mod term_support;

use hermitty_vt_core::grid::CellFlags;
use hermitty_vt_core::{Color, Style, Underline};
use term_support::*;

/// Style of the cell printed after `seq`.
fn style_after(seq: &str) -> Style {
    let t = with(10, 2, &format!("{seq}x"));
    *t.grid().active_row(0).unwrap().cell(0).unwrap().style()
}

fn with_fg(c: Color) -> Style {
    Style {
        fg: c,
        ..Style::DEFAULT
    }
}

fn with_bg(c: Color) -> Style {
    Style {
        bg: c,
        ..Style::DEFAULT
    }
}

#[test]
fn attributes_set_and_reset() {
    // ECMA-48 8.3.117 SGR; xterm ctlseqs "Character Attributes".
    type F = fn(&Style) -> bool;
    let cases: &[(&str, &str, F)] = &[
        ("1", "22", |s| s.attributes.bold),
        ("2", "22", |s| s.attributes.faint),
        ("3", "23", |s| s.attributes.italic),
        ("5", "25", |s| s.attributes.blink),
        ("6", "25", |s| s.attributes.blink),
        ("7", "27", |s| s.attributes.inverse),
        ("8", "28", |s| s.attributes.invisible),
        ("9", "29", |s| s.attributes.strikethrough),
        ("53", "55", |s| s.attributes.overline),
        ("4", "24", |s| s.underline != Underline::None),
        ("21", "24", |s| s.underline == Underline::Double),
    ];
    for (on, off, f) in cases {
        assert!(f(&style_after(&format!("\x1b[{on}m"))), "{on}");
        assert!(
            !f(&style_after(&format!("\x1b[{on}m\x1b[{off}m"))),
            "{on}/{off}"
        );
        assert!(!f(&style_after(&format!("\x1b[{on}m\x1b[0m"))), "{on}/0");
        assert!(!f(&style_after(&format!("\x1b[{on}m\x1b[m"))), "{on}/empty");
    }
}

#[test]
fn sgr_22_clears_bold_and_faint() {
    let s = style_after("\x1b[1;2;22m");
    assert!(!s.attributes.bold && !s.attributes.faint);
}

#[test]
fn sixteen_colours() {
    // ECMA-48 30-37/40-47; aixterm 90-97/100-107 (xterm ctlseqs).
    for i in 0..8u8 {
        assert_eq!(
            style_after(&format!("\x1b[{}m", 30 + i)),
            with_fg(Color::Palette(i))
        );
        assert_eq!(
            style_after(&format!("\x1b[{}m", 40 + i)),
            with_bg(Color::Palette(i))
        );
        assert_eq!(
            style_after(&format!("\x1b[{}m", 90 + i)),
            with_fg(Color::Palette(8 + i))
        );
        assert_eq!(
            style_after(&format!("\x1b[{}m", 100 + i)),
            with_bg(Color::Palette(8 + i))
        );
    }
    assert_eq!(style_after("\x1b[31;39m"), Style::DEFAULT);
    assert_eq!(style_after("\x1b[41;49m"), Style::DEFAULT);
}

#[test]
fn indexed_and_direct_colours_semicolon_and_colon() {
    // xterm ctlseqs SGR 38/48/58; ITU T.416 colon forms with the colour
    // space slot (`38:2::r:g:b`) and xterm's form without it (`38:2:r:g:b`).
    let cases: &[(&str, Style)] = &[
        ("38;5;196", with_fg(Color::Palette(196))),
        ("38:5:196", with_fg(Color::Palette(196))),
        ("48;5;17", with_bg(Color::Palette(17))),
        ("48:5:17", with_bg(Color::Palette(17))),
        ("38;2;1;2;3", with_fg(Color::Rgb(1, 2, 3))),
        ("38:2::1:2:3", with_fg(Color::Rgb(1, 2, 3))),
        ("38:2:0:1:2:3", with_fg(Color::Rgb(1, 2, 3))),
        ("38:2:1:2:3", with_fg(Color::Rgb(1, 2, 3))),
        ("48;2;250;251;252", with_bg(Color::Rgb(250, 251, 252))),
        ("48:2::250:251:252", with_bg(Color::Rgb(250, 251, 252))),
        (
            "58;5;9",
            Style {
                underline_color: Color::Palette(9),
                ..Style::DEFAULT
            },
        ),
        (
            "58:2::9:8:7",
            Style {
                underline_color: Color::Rgb(9, 8, 7),
                ..Style::DEFAULT
            },
        ),
        ("58:5:9;59", Style::DEFAULT),
    ];
    for (p, want) in cases {
        assert_eq!(style_after(&format!("\x1b[{p}m")), *want, "{p}");
    }
}

#[test]
fn colours_combine_with_following_attributes() {
    // The semicolon form consumes its arguments; what follows still applies.
    let s = style_after("\x1b[38;5;1;1;48;2;1;2;3;4m");
    assert_eq!(s.fg, Color::Palette(1));
    assert_eq!(s.bg, Color::Rgb(1, 2, 3));
    assert!(s.attributes.bold);
    assert_eq!(s.underline, Underline::Single);
    // The colon form is one parameter.
    let s = style_after("\x1b[38:5:1;1m");
    assert_eq!(s.fg, Color::Palette(1));
    assert!(s.attributes.bold);
}

#[test]
fn invalid_colours_are_ignored_without_aborting() {
    let cases: &[(&str, Style)] = &[
        // Out-of-range index or component.
        ("38;5;256;1", {
            let mut s = Style::DEFAULT;
            s.attributes.bold = true;
            s
        }),
        ("38;2;1;2;300;1", {
            let mut s = Style::DEFAULT;
            s.attributes.bold = true;
            s
        }),
        // Truncated forms at the end.
        ("38;5", Style::DEFAULT),
        ("38;2;1;2", Style::DEFAULT),
        ("38:2", Style::DEFAULT),
        ("38", Style::DEFAULT),
        // Unknown colour space (CMY) and unknown codes are skipped.
        ("38:3:1:2:3;3", {
            let mut s = Style::DEFAULT;
            s.attributes.italic = true;
            s
        }),
        ("1000;3", {
            let mut s = Style::DEFAULT;
            s.attributes.italic = true;
            s
        }),
    ];
    for (p, want) in cases {
        assert_eq!(style_after(&format!("\x1b[{p}m")), *want, "{p}");
    }
}

#[test]
fn underline_styles() {
    // Kitty / VTE `4:n` sub-parameters: 0 none, 1 single, 2 double,
    // 3 curly, 4 dotted, 5 dashed. Other values change nothing.
    let cases = [
        ("4:0", Underline::None),
        ("4:1", Underline::Single),
        ("4:2", Underline::Double),
        ("4:3", Underline::Curly),
        ("4:4", Underline::Dotted),
        ("4:5", Underline::Dashed),
        ("4:3;4:9", Underline::Curly),
        ("4:3;24", Underline::None),
        ("4:3;4", Underline::Single),
    ];
    for (p, want) in cases {
        assert_eq!(style_after(&format!("\x1b[{p}m")).underline, want, "{p}");
    }
}

#[test]
fn sgr_0_inside_a_list_resets_what_came_before() {
    let s = style_after("\x1b[1;31;0;3m");
    assert!(!s.attributes.bold);
    assert_eq!(s.fg, Color::Default);
    assert!(s.attributes.italic);
}

#[test]
fn sgr_is_not_affected_by_truncation() {
    // Spec 7: excess parameters are dropped, the rest applies.
    let mut p = String::from("\x1b[");
    for _ in 0..40 {
        p.push_str("1;");
    }
    p.push_str("3m");
    let s = style_after(&p);
    assert!(s.attributes.bold);
    assert!(!s.attributes.italic);
}

#[test]
fn pen_change_reaches_cells_after_cached_id() {
    // The cached pen id must be invalidated by SGR.
    let t = with(10, 1, "a\x1b[1mb\x1b[22mc\x1b[1md");
    let row = t.grid().active_row(0).unwrap();
    let bold: Vec<bool> = (0..4)
        .map(|c| row.cell(c).unwrap().style().attributes.bold)
        .collect();
    assert_eq!(bold, [false, true, false, true]);
}

#[test]
fn decsca_protects_from_selective_erase_only() {
    // DEC STD 070 DECSCA: 1 protects from DECSED/DECSEL; 0 and 2 do not.
    // ED and EL erase protected characters (DEC protection).
    let mut t = with(6, 1, "a\x1b[1\"qbc\x1b[2\"qd\x1b[\"qe");
    assert!(flags(&t, 0, 1).contains(CellFlags::PROTECTED));
    assert!(!flags(&t, 0, 3).contains(CellFlags::PROTECTED));
    t.advance(b"\x1b[?2K");
    assert_eq!(line(&t, 0), " bc");
    t.advance(b"\x1b[2K");
    assert_eq!(line(&t, 0), "");
}

#[test]
fn spa_epa_guard_against_ed_el_ech() {
    // ECMA-48 8.3.143 SPA / 8.3.49 EPA: guarded positions; with ERM in its
    // reset (PROTECT) state, ED, EL and ECH (8.3.39, 8.3.41, 8.3.38) leave
    // protected positions alone.
    let mut t = with(8, 2, "ab\x1bVcd\x1bWef");
    assert!(flags(&t, 0, 2).contains(CellFlags::PROTECTED));
    assert!(!flags(&t, 0, 4).contains(CellFlags::PROTECTED));
    t.advance(b"\x1b[1;1H\x1b[K");
    assert_eq!(line(&t, 0), "  cd");
    t.advance(b"\x1b[1;1H\x1b[8X");
    assert_eq!(line(&t, 0), "  cd");
    t.advance(b"\x1b[2J");
    assert_eq!(line(&t, 0), "  cd");
    // DEC protection again: ED erases everything.
    t.advance(b"\x1b[1\"q\x1b[2;1Hz\x1b[0\"q\x1b[2J");
    assert_eq!(screen(&t), "|");
}

#[test]
fn decscusr_shapes() {
    // xterm ctlseqs DECSCUSR: 0/1 blinking block, 2 steady block,
    // 3/4 underline, 5/6 bar.
    use hermitty_vt_core::term::CursorShape;
    let cases = [
        ("", CursorShape::Block, true),
        ("0", CursorShape::Block, true),
        ("1", CursorShape::Block, true),
        ("2", CursorShape::Block, false),
        ("3", CursorShape::Underline, true),
        ("4", CursorShape::Underline, false),
        ("5", CursorShape::Bar, true),
        ("6", CursorShape::Bar, false),
    ];
    for (p, shape, blink) in cases {
        let t = with(5, 2, &format!("\x1b[6 q\x1b[{p} q"));
        assert_eq!(
            (t.cursor().shape, t.cursor().blinking),
            (shape, blink),
            "{p}"
        );
    }
    // Out of range: unchanged.
    let t = with(5, 2, "\x1b[4 q\x1b[7 q");
    assert_eq!(t.cursor().shape, CursorShape::Underline);
}

#[test]
fn selective_erase_ignores_iso_guard() {
    // Only DEC protection binds DECSED, DECSEL and DECSERA; guarded (SPA)
    // characters are erased by them (xterm ctlseqs keeps the models apart).
    for seq in ["\x1b[?2K", "\x1b[?2J", "\x1b[${"] {
        let t = with(6, 1, &format!("\x1bVab\x1bW{seq}"));
        assert_eq!(line(&t, 0), "", "{seq:?}");
    }
}
