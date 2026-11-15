//! WP-term-a milestone 1: CUP/HVP, print, ED, EL, DSR, CPR, DECXCPR and
//! DECRQCRA (the sequences esctest2 reads the screen through).

mod term_support;

use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::grid::CellFlags;
use hermitty_vt_core::{Config, Size, Terminal};
use term_support::*;

#[test]
fn cup_and_hvp_table() {
    // ECMA-48 8.3.21 CUP / 8.3.63 HVP: 1-based, 0 and empty mean 1,
    // clamped to the screen (DEC STD 070: no wrap past the edges).
    let cases: &[(&str, (u16, u16))] = &[
        ("\x1b[H", (0, 0)),
        ("\x1b[;H", (0, 0)),
        ("\x1b[0;0H", (0, 0)),
        ("\x1b[3;5H", (2, 4)),
        ("\x1b[3H", (2, 0)),
        ("\x1b[;5H", (0, 4)),
        ("\x1b[99;99H", (9, 19)),
        ("\x1b[65535;65535H", (9, 19)),
        ("\x1b[4;7f", (3, 6)),
        ("\x1b[f", (0, 0)),
    ];
    for (seq, (r, c)) in cases {
        let t = with(20, 10, &format!("\x1b[5;5Habc{seq}"));
        assert_eq!(cur(&t), (*r, *c, false), "{seq:?}");
    }
}

#[test]
fn cup_clears_pending_wrap() {
    // DEC STD 070 5.5: cursor positioning resets the last-column flag.
    let mut t = with(5, 3, "abcde");
    assert_eq!(cur(&t), (0, 4, true));
    t.advance(b"\x1b[1;5H");
    assert_eq!(cur(&t), (0, 4, false));
    t.advance(b"X");
    assert_eq!(line(&t, 0), "abcdX");
    assert_eq!(cur(&t), (0, 4, true));
}

#[test]
fn print_ascii_wraps_and_marks_rows() {
    // DEC STD 070 5.5 (last column flag) and spec 5 (soft-wrap flag).
    let t = with(5, 3, "abcdefgh");
    assert_eq!(screen(&t), "abcde|fgh|");
    assert_eq!(cur(&t), (1, 3, false));
    assert!(t.grid().active_row(0).unwrap().wrapped());
    assert!(!t.grid().active_row(1).unwrap().wrapped());
}

#[test]
fn print_scrolls_at_bottom() {
    let t = with(3, 2, "abcdefg");
    assert_eq!(screen(&t), "def|g");
    assert_eq!(t.primary_grid().history_len(), 1);
}

#[test]
fn print_utf8_and_wide() {
    // UAX #11: U+4E2D is wide; spec 5 "Wide characters".
    let t = with(6, 2, "a\u{4e2d}b");
    assert_eq!(cell(&t, 0, 1), "\u{4e2d}");
    assert!(flags(&t, 0, 1).contains(CellFlags::WIDE));
    assert!(flags(&t, 0, 2).contains(CellFlags::SPACER));
    assert_eq!(cell(&t, 0, 3), "b");
    assert_eq!(cur(&t), (0, 4, false));
}

#[test]
fn wide_char_at_last_column_wraps_with_spacer() {
    // Spec 5: the skipped column becomes WRAP_SPACER, the row is wrapped.
    let t = with(5, 2, "abcd\u{4e00}");
    assert_eq!(line(&t, 0), "abcd");
    assert!(flags(&t, 0, 4).contains(CellFlags::WRAP_SPACER));
    assert!(t.grid().active_row(0).unwrap().wrapped());
    assert_eq!(cell(&t, 1, 0), "\u{4e00}");
    assert_eq!(cur(&t), (1, 2, false));
}

#[test]
fn wide_char_filling_last_two_columns_sets_pending_wrap() {
    let t = with(5, 2, "abc\u{4e00}");
    assert_eq!(cur(&t), (0, 4, true));
    assert_pairs(&t);
}

#[test]
fn overwriting_half_of_wide_blanks_the_other_half() {
    // Spec 5: any write that hits half of a wide character blanks the other.
    let t = with(6, 2, "\u{4e00}\u{4e01}\x1b[1;2HX");
    assert_eq!(cell(&t, 0, 0), "");
    assert_eq!(cell(&t, 0, 1), "X");
    assert_eq!(cell(&t, 0, 2), "\u{4e01}");
    assert_pairs(&t);
    let t = with(6, 2, "\u{4e00}\u{4e01}\x1b[1;3HY");
    assert_eq!(cell(&t, 0, 0), "\u{4e00}");
    assert_eq!(cell(&t, 0, 2), "Y");
    assert_eq!(cell(&t, 0, 3), "");
    assert_pairs(&t);
}

#[test]
fn combining_mark_joins_previous_cluster() {
    // UAX #29 GB9: Extend does not break.
    let t = with(6, 2, "e\u{301}x");
    assert_eq!(cell(&t, 0, 0), "e\u{301}");
    assert_eq!(cell(&t, 0, 1), "x");
    assert_eq!(cur(&t), (0, 2, false));
}

#[test]
fn combining_mark_joins_while_wrap_pending() {
    // Spec 4 "Grapheme clusters": joins on the cluster under the cursor with
    // pending wrap.
    let t = with(3, 2, "abc\u{301}");
    assert_eq!(cell(&t, 0, 2), "c\u{301}");
    assert_eq!(cur(&t), (0, 2, true));
}

#[test]
fn combining_mark_after_cursor_motion_does_not_join() {
    let t = with(6, 2, "e\x1b[1;4H\u{301}");
    assert_eq!(cell(&t, 0, 0), "e");
    assert_eq!(cell(&t, 0, 3), "\u{301}");
    assert_eq!(cur(&t), (0, 4, false));
}

#[test]
fn zwj_emoji_sequence_is_one_cluster() {
    // UAX #29 GB11.
    let t = with(8, 2, "\u{1f469}\u{200d}\u{1f4bb}z");
    assert_eq!(cell(&t, 0, 0), "\u{1f469}\u{200d}\u{1f4bb}");
    assert!(flags(&t, 0, 0).contains(CellFlags::WIDE));
    assert_eq!(cell(&t, 0, 2), "z");
}

#[test]
fn regional_indicator_pairs() {
    // UAX #29 GB12/GB13: pairs, the third starts a new cluster.
    let t = with(8, 2, "\u{1f1ec}\u{1f1e7}\u{1f1ec}");
    assert_eq!(cell(&t, 0, 0), "\u{1f1ec}\u{1f1e7}");
    assert_eq!(cell(&t, 0, 2), "\u{1f1ec}");
}

#[test]
fn vs16_widens_text_emoji() {
    // UTS #51 section 4: VS16 gives emoji presentation, two columns.
    let t = with(6, 2, "\u{2764}\u{fe0f}x");
    assert!(flags(&t, 0, 0).contains(CellFlags::WIDE));
    assert_eq!(cell(&t, 0, 0), "\u{2764}\u{fe0f}");
    assert_eq!(cell(&t, 0, 2), "x");
    assert_pairs(&t);
}

#[test]
fn vs16_at_last_column_moves_cluster_to_next_row() {
    // Spec 4: if the widened cluster no longer fits and DECAWM is set, it
    // moves to the next row and leaves a wrap spacer.
    let t = with(4, 2, "abc\u{2764}\u{fe0f}x");
    assert_eq!(line(&t, 0), "abc");
    assert!(flags(&t, 0, 3).contains(CellFlags::WRAP_SPACER));
    assert_eq!(cell(&t, 1, 0), "\u{2764}\u{fe0f}");
    assert!(flags(&t, 1, 0).contains(CellFlags::WIDE));
    assert_eq!(cell(&t, 1, 2), "x");
    assert_pairs(&t);
}

#[test]
fn lone_zero_width_takes_one_cell() {
    let t = with(6, 2, "\u{200d}x");
    assert_eq!(cell(&t, 0, 0), "\u{200d}");
    assert_eq!(cell(&t, 0, 1), "x");
}

#[test]
fn grapheme_cap_drops_and_counts() {
    // Spec 7: grapheme cluster 32 code points; extra dropped and counted.
    let mut s = String::from("e");
    for _ in 0..40 {
        s.push('\u{301}');
    }
    let t = with(6, 2, &s);
    assert_eq!(cell(&t, 0, 0).chars().count(), 32);
    assert_eq!(t.stats().graphemes_truncated, 9);
    assert_eq!(cur(&t), (0, 1, false));
}

#[test]
fn ed_table() {
    // ECMA-48 8.3.39 ED: 0 cursor to end, 1 start to cursor inclusive, 2 all.
    let fill = "ABCDE\r\nFGHIJ\r\nKLMNO\x1b[2;3H";
    let cases: &[(&str, &str)] = &[
        ("\x1b[J", "ABCDE|FG|"),
        ("\x1b[0J", "ABCDE|FG|"),
        ("\x1b[1J", "|   IJ|KLMNO"),
        ("\x1b[2J", "||"),
        ("\x1b[9J", "ABCDE|FGHIJ|KLMNO"),
    ];
    for (seq, want) in cases {
        let t = with(5, 3, &format!("{fill}{seq}"));
        assert_eq!(screen(&t), *want, "{seq:?}");
        assert_eq!(cur(&t), (1, 2, false), "ED does not move the cursor");
    }
}

#[test]
fn ed3_clears_scrollback_only() {
    // xterm ctlseqs: CSI 3 J erases saved lines.
    let mut t = with(3, 2, "a\r\nb\r\nc");
    assert_eq!(t.primary_grid().history_len(), 1);
    t.advance(b"\x1b[3J");
    assert_eq!(t.primary_grid().history_len(), 0);
    assert_eq!(screen(&t), "b|c");
}

#[test]
fn el_table() {
    // ECMA-48 8.3.41 EL.
    let cases: &[(&str, &str)] = &[
        ("\x1b[K", "AB"),
        ("\x1b[1K", "   DE"),
        ("\x1b[2K", ""),
        ("\x1b[5K", "ABCDE"),
    ];
    for (seq, want) in cases {
        let t = with(5, 2, &format!("ABCDE\x1b[1;3H{seq}"));
        assert_eq!(line(&t, 0), *want, "{seq:?}");
        assert_eq!(cur(&t), (0, 2, false));
    }
}

#[test]
fn el_clears_pending_wrap() {
    // DEC STD 070 5.5: the flag is reset by functions other than graphic
    // characters; the next character prints in the last column again.
    let t = with(5, 2, "abcde\x1b[KX");
    assert_eq!(screen(&t), "abcdX|");
}

#[test]
fn el_splits_wide_char() {
    let t = with(6, 2, "a\u{4e00}b\x1b[1;3H\x1b[1K");
    assert_eq!(line(&t, 0), "   b");
    assert_pairs(&t);
}

#[test]
fn dsr_status_and_cpr() {
    // ECMA-48 8.3.35 DSR, 8.3.14 CPR.
    let mut t = with(20, 10, "\x1b[5n\x1b[3;7H\x1b[6n");
    assert_eq!(replies(&mut t), "\x1b[0n\x1b[3;7R");
    t.advance(b"\x1b[?6n");
    assert_eq!(replies(&mut t), "\x1b[?3;7;1R");
    // Unknown DSR: no reply.
    t.advance(b"\x1b[7n\x1b[?999n");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn cpr_with_pending_wrap_reports_last_column() {
    let mut t = with(5, 3, "abcde\x1b[6n");
    assert_eq!(replies(&mut t), "\x1b[1;5R");
}

#[test]
fn mirror_computes_but_discards_replies() {
    // ADR 0112: only the PTY owner answers.
    let mut t = Terminal::new(Config {
        role: EngineRole::Mirror,
        ..Config::default()
    });
    t.advance(b"\x1b[6n\x1b[c\x1b[5n");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn reply_buffer_cap_drops_whole_replies() {
    // Spec 7: pending replies capped; a reply that does not fit is dropped.
    let mut c = Config::default();
    c.limits.replies_max_bytes = 256;
    let mut t = Terminal::new(c);
    for _ in 0..100 {
        t.advance(b"\x1b[6n");
    }
    let r = replies(&mut t);
    assert!(r.len() <= 256);
    assert_eq!(r.len() % "\x1b[1;1R".len(), 0);
    assert!(t.stats().replies_dropped > 0);
}

/// DECRQCRA reply for `seq` on terminal `t`.
fn crc(t: &mut Terminal, seq: &str) -> String {
    t.advance(seq.as_bytes());
    replies(t)
}

#[test]
fn decrqcra_off_by_default() {
    // Spec 4 "Reports": DECRQCRA is off unless ReportPolicy enables it.
    let mut t = Terminal::new(Config::default());
    t.advance(b"A\x1b[1;1;1;1;1;1*y");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn decrqcra_checksum() {
    // VT420 DECRQCRA, xterm default checksum: negated 16-bit sum of the
    // cells' code points (8-bit), blanks counted as spaces.
    let mut t = with(10, 4, "A");
    // One cell holding 'A' (0x41): -0x41 = 0xFFBF.
    assert_eq!(crc(&mut t, "\x1b[7;1;1;1;1;1*y"), "\x1bP7!~FFBF\x1b\\");
    // An empty cell counts as a space: -0x20 = 0xFFE0.
    assert_eq!(crc(&mut t, "\x1b[3;1;2;2;2;2*y"), "\x1bP3!~FFE0\x1b\\");
    // Two cells "A" + " ".
    assert_eq!(crc(&mut t, "\x1b[1;1;1;1;1;2*y"), "\x1bP1!~FF9F\x1b\\");
    // Defaults: the whole screen, 40 cells: 39 spaces and 'A'.
    let want = (0u16).wrapping_sub(39 * 0x20 + 0x41);
    assert_eq!(crc(&mut t, "\x1b[*y"), format!("\x1bP0!~{want:04X}\x1b\\"));
    // An empty rectangle (top below bottom) sums to 0.
    assert_eq!(crc(&mut t, "\x1b[2;1;3;1;2;1*y"), "\x1bP2!~0000\x1b\\");
    // Out-of-range coordinates are clamped.
    assert_eq!(
        crc(&mut t, "\x1b[4;1;1;1;65535;65535*y"),
        format!("\x1bP4!~{want:04X}\x1b\\")
    );
}

#[test]
fn decrqcra_wide_counts_once() {
    let mut t = with(4, 1, "\u{4e00}");
    // 0x4E00 & 0xFF = 0; the spacer counts nothing; two blanks.
    let want = 0u16.wrapping_sub(2 * 0x20);
    assert_eq!(
        crc(&mut t, "\x1b[1;1;1;1;1;4*y"),
        format!("\x1bP1!~{want:04X}\x1b\\")
    );
}

#[test]
fn hostile_parameters_never_panic() {
    let mut t = term(1, 1);
    for seq in [
        "\x1b[65535;65535H",
        "\x1b[65535J",
        "\x1b[65535K",
        "\x1b[65535;65535;65535;65535;65535;65535*y",
        "\x1b[0;0;0;0;0;0*y",
        "\x1b[6n",
        "abc\u{4e00}\u{301}\u{fe0f}",
    ] {
        t.advance(seq.as_bytes());
    }
    let _ = replies(&mut t);
    t.resize(Size::new(3, 3));
    t.advance("\u{4e00}\u{4e00}\u{4e00}".as_bytes());
    assert_pairs(&t);
}
