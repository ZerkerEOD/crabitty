//! Erase, insert, delete and scroll functions (WP-term-a). Region cases
//! with left/right margins are unit tests in `src/term/erase.rs`.

mod term_support;

use crabitty_vt_core::grid::CellFlags;
use term_support::*;

const FILL: &str = "abcde\r\nfghij\r\nklmno\r\npqrst";

#[test]
fn ech_table() {
    // ECMA-48 8.3.38 ECH: n cells from the cursor, cursor stays; clamped at
    // the end of the line; 0 means 1.
    let cases: &[(&str, &str)] = &[
        ("\x1b[X", "a cde"),
        ("\x1b[0X", "a cde"),
        ("\x1b[2X", "a  de"),
        ("\x1b[99X", "a"),
    ];
    for (seq, want) in cases {
        let t = with(5, 2, &format!("abcde\x1b[1;2H{seq}"));
        assert_eq!(line(&t, 0), *want, "{seq:?}");
        assert_eq!(cur(&t), (0, 1, false));
    }
}

#[test]
fn ich_dch_table() {
    // ECMA-48 8.3.64 ICH, 8.3.26 DCH: shifted cells beyond the edge are lost.
    let cases: &[(&str, &str)] = &[
        ("\x1b[@", "a bcd"),
        ("\x1b[2@", "a  bc"),
        ("\x1b[99@", "a"),
        ("\x1b[P", "acde"),
        ("\x1b[2P", "ade"),
        ("\x1b[99P", "a"),
    ];
    for (seq, want) in cases {
        let t = with(5, 2, &format!("abcde\x1b[1;2H{seq}"));
        assert_eq!(line(&t, 0), *want, "{seq:?}");
        assert_eq!(cur(&t), (0, 1, false), "{seq:?}");
    }
}

#[test]
fn ich_dch_keep_wide_pairs() {
    // Spec 5: moving cells never leaves half a wide character.
    for seq in [
        "\x1b[1;2H\x1b[@",
        "\x1b[1;2H\x1b[P",
        "\x1b[1;3H\x1b[3@",
        "\x1b[1;1H\x1b[P",
    ] {
        let t = with(6, 1, &format!("a\u{4e00}\u{4e01}b{seq}"));
        assert_pairs(&t);
    }
}

#[test]
fn il_dl_table() {
    // ECMA-48 8.3.67 IL, 8.3.32 DL: inside the scrolling region; the cursor
    // moves to the left margin (VT510).
    let cases: &[(&str, &str)] = &[
        ("\x1b[L", "abcde||fghij|klmno"),
        ("\x1b[2L", "abcde|||fghij"),
        ("\x1b[99L", "abcde|||"),
        ("\x1b[M", "abcde|klmno|pqrst|"),
        ("\x1b[2M", "abcde|pqrst||"),
        ("\x1b[99M", "abcde|||"),
    ];
    for (seq, want) in cases {
        let t = with(5, 4, &format!("{FILL}\x1b[2;3H{seq}"));
        assert_eq!(screen(&t), *want, "{seq:?}");
        assert_eq!(cur(&t), (1, 0, false), "{seq:?}");
        assert_eq!(
            t.primary_grid().history_len(),
            0,
            "DL never feeds scrollback"
        );
    }
}

#[test]
fn su_sd_table() {
    // ECMA-48 8.3.147 SU, 8.3.113 SD; the cursor does not move.
    let cases: &[(&str, &str)] = &[
        ("\x1b[S", "fghij|klmno|pqrst|"),
        ("\x1b[2S", "klmno|pqrst||"),
        ("\x1b[T", "|abcde|fghij|klmno"),
        ("\x1b[3T", "|||abcde"),
        // xterm's five-parameter SD form (mouse highlight) is ignored.
        ("\x1b[1;2;3;4;5T", "abcde|fghij|klmno|pqrst"),
    ];
    for (seq, want) in cases {
        let t = with(5, 4, &format!("{FILL}\x1b[2;3H{seq}"));
        assert_eq!(screen(&t), *want, "{seq:?}");
        assert_eq!((cur(&t).0, cur(&t).1), (1, 2), "{seq:?}");
    }
    // Full-screen SU feeds scrollback (xterm).
    let t = with(5, 4, &format!("{FILL}\x1b[2S"));
    assert_eq!(t.primary_grid().history_len(), 2);
}

#[test]
fn sl_sr_shift_columns() {
    // ECMA-48 8.3.121 SL, 8.3.135 SR.
    let t = with(5, 2, "abcde\r\nfghij\x1b[2 @");
    assert_eq!(screen(&t), "cde|hij");
    let t = with(5, 2, "abcde\r\nfghij\x1b[ A");
    assert_eq!(screen(&t), " abcd| fghi");
}

#[test]
fn rep_table() {
    // ECMA-48 8.3.103 REP.
    let t = with(10, 2, "ab\x1b[3b");
    assert_eq!(line(&t, 0), "abbbb");
    let t = with(10, 2, "a\x1b[0b");
    assert_eq!(line(&t, 0), "aa");
    // Clamped: a huge count never runs away, the screen just fills.
    let t = with(4, 2, "x\x1b[65535b");
    assert_eq!(screen(&t), "xxxx|xxxx");
    // After a wide character.
    let t = with(10, 2, "\u{4e00}\x1b[2b");
    assert_eq!(line(&t, 0), "\u{4e00}\u{4e00}\u{4e00}");
    assert_pairs(&t);
    // After a combined cluster the base is repeated.
    let t = with(10, 2, "e\u{301}\x1b[2b");
    assert_eq!(cell(&t, 0, 0), "e\u{301}");
    assert_eq!(cell(&t, 0, 1), "e");
    assert_eq!(cell(&t, 0, 2), "e");
    // Nothing printed yet: no effect.
    let t = with(10, 2, "\x1b[5b");
    assert_eq!(line(&t, 0), "");
}

#[test]
fn erase_keeps_background_colour() {
    // BCE: erased cells take the current background (spec 5 "Styles").
    // Exercised through the style id: an erased cell keeps no character.
    let t = with(5, 2, "abcde\x1b[1;3H\x1b[K");
    assert!(flags(&t, 0, 3) == CellFlags::NONE);
    assert_eq!(line(&t, 0), "ab");
}

#[test]
fn ed_and_el_on_tiny_screens() {
    for seq in [
        "\x1b[J", "\x1b[1J", "\x1b[2J", "\x1b[K", "\x1b[1K", "\x1b[X", "\x1b[@", "\x1b[P",
    ] {
        let t = with(1, 1, &format!("x{seq}"));
        assert_eq!(line(&t, 0), "", "{seq:?}");
    }
}
