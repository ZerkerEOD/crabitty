//! Character set designation and invocation (WP-term-b). ECMA-35 as used by
//! DEC: VT510 programmer reference, "Character Sets"; xterm ctlseqs
//! "Controls beginning with ESC".

mod term_support;

use term_support::*;

#[test]
fn designation_into_each_g_set() {
    // SCS: ( ) * + designate 94-character sets into G0..G3.
    let cases: &[(&str, &str)] = &[
        ("\x1b(0lqk\x1b(Blqk", "\u{250c}\u{2500}\u{2510}lqk"),
        ("\x1b)0\x0elqk\x0flqk", "\u{250c}\u{2500}\u{2510}lqk"),
        ("\x1b*0\x1bnq\x0fq", "\u{2500}q"),
        ("\x1b+A\x1bo#\x0f#", "\u{a3}#"),
        ("\x1b(A#", "\u{a3}"),
        // DEC Supplemental (`<` and `%5`) in GL: 0x41 is U+00C1.
        ("\x1b(<A", "\u{c1}"),
        ("\x1b(%5A", "\u{c1}"),
        // A 96-character set (`-A`, Latin-1 supplemental) into G1.
        ("\x1b-A\x0eA", "\u{c1}"),
        // Unknown final: designation unchanged.
        ("\x1b(0\x1b(Zq", "\u{2500}"),
        // DEC Technical has no mapping table yet: ASCII passes through.
        ("\x1b(>q", "q"),
    ];
    for (seq, want) in cases {
        let t = with(10, 1, seq);
        assert_eq!(line(&t, 0), *want, "{seq:?}");
    }
}

#[test]
fn single_shifts_affect_one_character() {
    // ECMA-35 SS2 (ESC N) / SS3 (ESC O): the next graphic character only.
    let t = with(10, 1, "\x1b*0\x1b+A\x1bNqq\x1bO#q");
    assert_eq!(line(&t, 0), "\u{2500}q\u{a3}q");
}

#[test]
fn gr_invocation_never_remaps_decoded_text() {
    // The input is UTF-8: U+00A0 and up arrive as decoded characters, not
    // as 8-bit GR bytes, so ECMA-35 GR invocation (LS1R `ESC ~`, LS2R
    // `ESC }`, LS3R `ESC |`) does not apply to them.
    for seq in ["\x1b)0\x1b~", "\x1b*0\x1b}", "\x1b+0\x1b|"] {
        let t = with(10, 1, &format!("{seq}\u{f1}"));
        assert_eq!(line(&t, 0), "\u{f1}", "{seq:?}");
    }
    // Latin-1 text printed while line drawing is designated into G0 (GR
    // is G0 at power-on) stays text; only GL codes are mapped.
    let t = with(10, 1, "\x1b(0q\u{e9}q");
    assert_eq!(line(&t, 0), "\u{2500}\u{e9}\u{2500}");
    // GL is untouched by a GR invocation.
    let t = with(10, 1, "\x1b)0\x1b~q");
    assert_eq!(line(&t, 0), "q");
}

#[test]
fn so_si_switch_gl() {
    // ECMA-48 8.3.126 SO (LS1), 8.3.128 SI (LS0).
    let t = with(10, 1, "\x1b)0a\x0ea\x0fa");
    assert_eq!(line(&t, 0), "a\u{2592}a");
}

#[test]
fn decsc_decrc_keep_charsets_and_ris_resets() {
    let t = with(10, 1, "\x1b(0\x1b7\x1b(B\x1b8q");
    assert_eq!(line(&t, 0), "\u{2500}");
    let t = with(10, 1, "\x1b(0\x1bcq");
    assert_eq!(line(&t, 0), "q");
}

#[test]
fn odd_designations_do_not_panic() {
    let t = with(
        10,
        1,
        "\x1b(\x1b((\x1b-0\x1b/B\x1b.\"?\x1b(%6q\x1b$B\x1b%Gq",
    );
    assert!(cur(&t).1 <= 9);
}

/// ECMA-35 6.3.1: a 94-character set invoked into GR has no code at 15/15,
/// so U+00FF must not map to DEL (found by the `split` fuzz target).
#[test]
fn ninety_four_set_in_gr_never_yields_del() {
    let mut t = hermitty_vt_core::Terminal::new(hermitty_vt_core::Config::default());
    t.advance("\x1b(0\u{ff}\u{a0}".as_bytes());
    let row = t.grid().active_row(0).map(|r| r.text()).unwrap_or_default();
    assert!(!row.contains('\u{7f}'), "DEL stored in a cell: {row:?}");
}
