//! VT400 rectangular area operations (WP-term-b): VT510 programmer
//! reference DECCRA, DECFRA, DECERA, DECSERA, DECCARA, DECRARA, DECSACE,
//! DECIC, DECDC; xterm ctlseqs for the parameter forms.

mod term_support;

use crabitty_vt_core::grid::CellFlags;
use crabitty_vt_core::{Color, Underline};
use term_support::*;

const FILL: &str = "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx";

fn t(seq: &str) -> crabitty_vt_core::Terminal {
    with(6, 4, &format!("{FILL}{seq}"))
}

#[test]
fn decfra_table() {
    // DECFRA: CSI Pch ; Pt ; Pl ; Pb ; Pr $ x. Pch must be 32..126 or
    // 160..255; out-of-page coordinates are clamped; an empty rectangle
    // does nothing.
    let cases: &[(&str, &str)] = &[
        ("\x1b[42;2;2;3;4$x", "abcdef|g***kl|m***qr|stuvwx"),
        ("\x1b[42$x", "******|******|******|******"),
        ("\x1b[42;3;5;99;99$x", "abcdef|ghijkl|mnop**|stuv**"),
        ("\x1b[42;3;3;2;2$x", "abcdef|ghijkl|mnopqr|stuvwx"),
        // Coordinates beyond the page are treated as the last line/column.
        ("\x1b[42;9;9;9;9$x", "abcdef|ghijkl|mnopqr|stuvw*"),
        ("\x1b[31;1;1;1;1$x", "abcdef|ghijkl|mnopqr|stuvwx"),
        ("\x1b[127;1;1;1;1$x", "abcdef|ghijkl|mnopqr|stuvwx"),
        (
            "\x1b[233;1;1;1;2$x",
            "\u{e9}\u{e9}cdef|ghijkl|mnopqr|stuvwx",
        ),
        ("\x1b[;1;1;1;1$x", "abcdef|ghijkl|mnopqr|stuvwx"),
    ];
    for (seq, want) in cases {
        assert_eq!(screen(&t(seq)), *want, "{seq:?}");
    }
}

#[test]
fn decfra_uses_the_pen_rendition() {
    let t = t("\x1b[1;31m\x1b[88;1;1;1;1$x");
    let st = *t.grid().active_row(0).unwrap().cell(0).unwrap().style();
    assert!(st.attributes.bold);
    assert_eq!(st.fg, Color::Palette(1));
}

#[test]
fn decera_table() {
    // DECERA: CSI Pt ; Pl ; Pb ; Pr $ z.
    let cases: &[(&str, &str)] = &[
        ("\x1b[2;2;3;4$z", "abcdef|g   kl|m   qr|stuvwx"),
        ("\x1b[$z", "|||"),
        ("\x1b[4;6$z", "abcdef|ghijkl|mnopqr|stuvw"),
        ("\x1b[3;3;1;1$z", "abcdef|ghijkl|mnopqr|stuvwx"),
    ];
    for (seq, want) in cases {
        assert_eq!(screen(&t(seq)), *want, "{seq:?}");
    }
}

#[test]
fn decsera_keeps_decsca_protected() {
    // DECSERA honours DECSCA; DECERA does not.
    let s = "\x1b[1;1H\x1b[1\"qab\x1b[0\"q";
    assert_eq!(
        screen(&t(&format!("{s}\x1b[1;1;2;6${{"))),
        "ab||mnopqr|stuvwx"
    );
    assert_eq!(screen(&t(&format!("{s}\x1b[1;1;2;6$z"))), "||mnopqr|stuvwx");
}

#[test]
fn deccra_copies() {
    // DECCRA: CSI Pts;Pls;Pbs;Prs;Pps;Ptd;Pld;Ppd $ v (pages ignored).
    let cases: &[(&str, &str)] = &[
        ("\x1b[1;1;2;2;1;3;3;1$v", "abcdef|ghijkl|mnabqr|stghwx"),
        // Overlapping, down and right: as if through a buffer.
        ("\x1b[1;1;2;3;1;2;2;1$v", "abcdef|gabckl|mghiqr|stuvwx"),
        // Overlapping, up and left.
        ("\x1b[2;2;3;4;1;1;1;1$v", "hijdef|nopjkl|mnopqr|stuvwx"),
        // Destination clipped at the page edge.
        ("\x1b[1;1;2;3;1;4;5;1$v", "abcdef|ghijkl|mnopqr|stuvab"),
        // Defaults: whole page onto itself.
        ("\x1b[$v", "abcdef|ghijkl|mnopqr|stuvwx"),
        // Invalid source rectangle.
        ("\x1b[3;3;1;1;1;1;1;1$v", "abcdef|ghijkl|mnopqr|stuvwx"),
    ];
    for (seq, want) in cases {
        let tt = t(seq);
        assert_eq!(screen(&tt), *want, "{seq:?}");
        assert_pairs(&tt);
    }
}

#[test]
fn deccra_copies_rendition_and_keeps_wide_pairs() {
    let tt = with(
        6,
        3,
        "\x1b[1ma\x1b[0m\u{4e00}b\x1b[1;1;1;2;1;2;1;1$v\x1b[1;2;1;3;1;3;5;1$v",
    );
    assert!(
        tt.grid()
            .active_row(1)
            .unwrap()
            .cell(0)
            .unwrap()
            .style()
            .attributes
            .bold
    );
    assert_pairs(&tt);
}

#[test]
fn rectangles_are_relative_to_origin_under_decom() {
    // VT510: the coordinates of rectangular operations follow DECOM.
    let tt = t("\x1b[2;3r\x1b[?6h\x1b[42;1;1;1;2$x");
    assert_eq!(screen(&tt), "abcdef|**ijkl|mnopqr|stuvwx");
    // And are clipped to the region's bottom.
    let tt = t("\x1b[2;3r\x1b[?6h\x1b[42;2;6;9;6$x");
    assert_eq!(screen(&tt), "abcdef|ghijkl|mnopq*|stuvwx");
}

#[test]
fn deccara_rectangle_and_stream() {
    // DECCARA: CSI Pt;Pl;Pb;Pr;Ps.. $ r with SGR 0, 1, 4, 5, 7, 22, 24,
    // 25, 27. DECSACE 2: exact rectangle; 0/1 (default): stream.
    let tt = t("\x1b[2*x\x1b[2;2;3;3;1;4$r");
    let bold = |tt: &crabitty_vt_core::Terminal, r: u16, c: u16| {
        tt.grid()
            .active_row(r)
            .unwrap()
            .cell(c)
            .unwrap()
            .style()
            .attributes
            .bold
    };
    assert!(bold(&tt, 1, 1) && bold(&tt, 2, 2));
    assert!(!bold(&tt, 1, 3) && !bold(&tt, 2, 0) && !bold(&tt, 0, 1));
    assert_eq!(
        tt.grid()
            .active_row(1)
            .unwrap()
            .cell(1)
            .unwrap()
            .style()
            .underline,
        Underline::Single
    );
    // Stream: from (2,2) to (3,3) includes the rest of row 2 and the start
    // of row 3.
    let tt = t("\x1b[2;2;3;3;1$r");
    assert!(bold(&tt, 1, 1) && bold(&tt, 1, 5) && bold(&tt, 2, 0) && bold(&tt, 2, 2));
    assert!(!bold(&tt, 1, 0) && !bold(&tt, 2, 3));
    let tt = t("\x1b[0*x\x1b[2;2;3;3;1$r\x1b[2;2;3;3;22$r");
    assert!(!bold(&tt, 1, 5));
    // Colour is not changed by DECCARA, SGR 0 clears the attributes.
    let tt = t("\x1b[1;4;7m\x1b[1;1Hz\x1b[2*x\x1b[1;1;1;1;0$r");
    let s = *tt.grid().active_row(0).unwrap().cell(0).unwrap().style();
    assert!(!s.attributes.bold && !s.attributes.inverse);
    assert_eq!(s.underline, Underline::None);
}

#[test]
fn decrara_toggles() {
    let tt = t("\x1b[2*x\x1b[1;1Hz\x1b[1m\x1b[1;2Hy\x1b[0m\x1b[1;1;1;2;1;7$t");
    let row = tt.grid().active_row(0).unwrap();
    let a = row.cell(0).unwrap().style().attributes;
    let b = row.cell(1).unwrap().style().attributes;
    assert!(a.bold && a.inverse);
    assert!(!b.bold && b.inverse);
    // 0 toggles all of bold, underline, blink, inverse.
    let tt = t("\x1b[2*x\x1b[1;1;1;1;0$t");
    let s = *tt.grid().active_row(0).unwrap().cell(0).unwrap().style();
    assert!(s.attributes.bold && s.attributes.blink && s.attributes.inverse);
    assert_eq!(s.underline, Underline::Single);
}

#[test]
fn decic_decdc() {
    // DECIC / DECDC: insert or delete columns at the cursor column inside
    // the scrolling region; no effect when the cursor is outside it.
    let cases: &[(&str, &str)] = &[
        ("\x1b[1;2H\x1b['}", "a bcde|g hijk|m nopq|s tuvw"),
        ("\x1b[1;2H\x1b[2'}", "a  bcd|g  hij|m  nop|s  tuv"),
        ("\x1b[1;2H\x1b['~", "acdef|gijkl|mopqr|suvwx"),
        ("\x1b[1;2H\x1b[99'~", "a|g|m|s"),
        ("\x1b[2;3r\x1b[2;2H\x1b['}", "abcdef|g hijk|m nopq|stuvwx"),
        ("\x1b[2;3r\x1b[1;2H\x1b['}", "abcdef|ghijkl|mnopqr|stuvwx"),
        (
            "\x1b[?69h\x1b[2;4s\x1b[1;3H\x1b['~",
            "abd ef|ghj kl|mnp qr|stv wx",
        ),
        (
            "\x1b[?69h\x1b[2;4s\x1b[1;6H\x1b['~",
            "abcdef|ghijkl|mnopqr|stuvwx",
        ),
    ];
    for (seq, want) in cases {
        assert_eq!(screen(&t(seq)), *want, "{seq:?}");
    }
}

#[test]
fn rect_ops_survive_extreme_parameters() {
    for seq in [
        "\x1b[65535;65535;65535;65535$z",
        "\x1b[65535;65535;65535;65535;65535$x",
        "\x1b[1;1;65535;65535;1;65535;65535;65535$v",
        "\x1b[1;1;65535;65535;1;2;2;1$v",
        "\x1b[0;0;0;0;0;0;0;0$v",
        "\x1b[1;1;65535;65535;1;4;5;7;0;22$r",
        "\x1b[65535'}\x1b[65535'~",
        "\x1b[5*x\x1b[;;;;1$t",
    ] {
        let tt = with(6, 4, &format!("a\u{4e00}b\u{4e01}{seq}"));
        assert_pairs(&tt);
    }
}

#[test]
fn decfra_and_decera_respect_iso_protection_like_ed() {
    // Guarded positions (SPA) survive DECERA as they survive ED; DECSCA
    // protection does not stop DECERA.
    let tt = t("\x1b[1;1H\x1bVab\x1bW\x1b[$z");
    assert!(flags(&tt, 0, 0).contains(CellFlags::PROTECTED));
    assert_eq!(screen(&tt), "ab|||");
}
