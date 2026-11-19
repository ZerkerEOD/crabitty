//! DECSTBM, DECSLRM / SCOSC, TBC, DECALN, line attributes (WP-term-b).

mod term_support;

use crabitty_vt_core::grid::LineAttr;
use term_support::*;

const FILL: &str = "a\r\nb\r\nc\r\nd\r\ne";

#[test]
fn decstbm_sets_region_and_homes() {
    // VT510 DECSTBM: Pt;Pb 1-based; the cursor goes to home.
    let mut t = with(4, 5, FILL);
    t.advance(b"\x1b[2;4r");
    assert_eq!(cur(&t), (0, 0, false));
    t.advance(b"\x1b[4;1H\n");
    assert_eq!(screen(&t), "a|c|d||e");
}

#[test]
fn decstbm_parameter_table() {
    // VT510 DECSTBM: invalid regions (Pt >= Pb, Pt beyond the screen) are
    // ignored; Pb beyond the screen is clamped; empty and 0 mean the screen
    // edges. Observed by line-feeding from the home row until the bottom
    // margin has scrolled the region empty.
    let cases: &[(&str, &str)] = &[
        ("\x1b[2;4r", "a||||e"),
        ("\x1b[2;99r", "a||||"),
        ("\x1b[r", "||||"),
        ("\x1b[0;0r", "||||"),
        ("\x1b[;4r", "||||e"),
        ("\x1b[3;3r", "||||"),
        ("\x1b[4;2r", "||||"),
        ("\x1b[9;12r", "||||"),
    ];
    for (seq, want) in cases {
        let mut t = with(4, 5, FILL);
        t.advance(seq.as_bytes());
        t.advance(b"\x1b[1;1H\n\n\n\n\n\n\n\n\n\n");
        assert_eq!(screen(&t), *want, "{seq:?}");
    }
}

#[test]
fn decstbm_invalid_is_ignored_and_does_not_home() {
    let mut t = with(4, 5, FILL);
    t.advance(b"\x1b[2;4r\x1b[3;3H\x1b[4;2r");
    assert_eq!(cur(&t), (2, 2, false));
    // The earlier region is still in force.
    t.advance(b"\x1b[4;1H\n");
    assert_eq!(screen(&t), "a|c|d||e");
}

#[test]
fn decstbm_homes_to_region_under_decom() {
    let mut t = term(4, 5);
    t.advance(b"\x1b[?6h\x1b[2;4r");
    assert_eq!(cur(&t), (1, 0, false));
}

#[test]
fn decslrm_only_with_declrmm() {
    // VT510 DECSLRM (CSI Pl ; Pr s) needs DECLRMM; otherwise CSI s is
    // SCOSC (xterm ctlseqs).
    let mut t = term(8, 3);
    t.advance(b"\x1b[?69h\x1b[2;4r\x1b[3;5s");
    assert_eq!(cur(&t), (0, 0, false));
    t.advance(b"\x1b[2;3Habcdef");
    assert_eq!(screen(&t), "|  abc|  def");
}

#[test]
fn decslrm_invalid_and_clamped() {
    // VT510 DECSLRM: Pl >= Pr is ignored; Pr beyond the screen is clamped;
    // defaults are the screen edges. Observed by where a wrap from column 7
    // resumes.
    let cases: &[(&str, &str)] = &[
        ("\x1b[5;5s", "c"),
        ("\x1b[6;2s", "c"),
        ("\x1b[7;99s", "      c"),
        ("\x1b[s", "c"),
        ("\x1b[2;7s", " bc"),
    ];
    for (seq, want) in cases {
        let mut t = term(8, 2);
        t.advance(b"\x1b[?69h");
        t.advance(seq.as_bytes());
        t.advance(b"\x1b[1;7Habc");
        assert_eq!(line(&t, 1), *want, "{seq:?}");
    }
}

#[test]
fn scosc_saves_without_declrmm() {
    let t = with(8, 3, "\x1b[2;3H\x1b[s\x1b[H\x1b[u");
    assert_eq!(cur(&t), (1, 2, false));
}

#[test]
fn tbc_table() {
    // ECMA-48 8.3.154 TBC: 0 clears the stop at the cursor, 3 clears all.
    let mut t = term(20, 1);
    t.advance(b"\x1b[1;9H\x1b[g\x1b[1;1H\t");
    assert_eq!(cur(&t).1, 16);
    t.advance(b"\x1b[1;1H\x1b[0g\x1b[3g\x1b[1;1H\t");
    assert_eq!(cur(&t).1, 19);
    // Unknown values do nothing.
    let mut t = term(20, 1);
    t.advance(b"\x1b[1;9H\x1b[2g\x1b[1;1H\t");
    assert_eq!(cur(&t).1, 8);
}

#[test]
fn decaln_fills_resets_margins_homes() {
    // VT510 DECALN: screen filled with E, margins reset, cursor home.
    let mut t = term(4, 3);
    t.advance(b"\x1b[1;31m\x1b[2;3r\x1b[?69h\x1b[2;3s\x1b[3;3H\x1b#8");
    assert_eq!(screen(&t), "EEEE|EEEE|EEEE");
    assert_eq!(cur(&t), (0, 0, false));
    let s = *t.grid().active_row(0).unwrap().cell(0).unwrap().style();
    assert_eq!(s, crabitty_vt_core::Style::DEFAULT);
    // Margins are the whole screen again.
    t.advance(b"\x1b[3;1H\n");
    assert_eq!(screen(&t), "EEEE|EEEE|");
    t.advance(b"\x1b[1;1Habcdef");
    assert_eq!(line(&t, 1), "efEE");
}

#[test]
fn decaln_replaces_wide_characters() {
    let t = with(4, 1, "\u{4e00}\u{4e01}\x1b#8");
    assert_eq!(screen(&t), "EEEE");
    assert_pairs(&t);
}

#[test]
fn line_attributes() {
    // DEC STD 070: DECDHL (ESC # 3 / 4), DECSWL (ESC # 5), DECDWL (ESC # 6)
    // apply to the cursor row.
    let cases = [
        ("3", LineAttr::DoubleHeightTop),
        ("4", LineAttr::DoubleHeightBottom),
        ("5", LineAttr::Single),
        ("6", LineAttr::DoubleWidth),
    ];
    for (f, want) in cases {
        let t = with(8, 3, &format!("\x1b[2;1H\x1b#6\x1b#{f}"));
        assert_eq!(t.grid().active_row(1).unwrap().row().line_attr(), want);
        assert_eq!(
            t.grid().active_row(0).unwrap().row().line_attr(),
            LineAttr::Single
        );
    }
}
