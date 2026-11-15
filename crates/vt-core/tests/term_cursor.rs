//! Cursor motion, tabulation and save/restore (WP-term-a). Margin and
//! origin-mode cases are unit tests in `src/term/cursor.rs` (their setters
//! belong to WP-term-b).

mod term_support;

use term_support::*;

#[test]
fn relative_motion_table() {
    // ECMA-48 8.3.18-8.3.22, 8.3.59 HPR, 8.3.160 VPR: 0 and default mean 1;
    // clamped at the screen edges (no scroll, no wrap).
    let cases: &[(&str, (u16, u16))] = &[
        ("\x1b[A", (3, 5)),
        ("\x1b[0A", (3, 5)),
        ("\x1b[3A", (1, 5)),
        ("\x1b[99A", (0, 5)),
        ("\x1b[B", (5, 5)),
        ("\x1b[99B", (9, 5)),
        ("\x1b[C", (4, 6)),
        ("\x1b[99C", (4, 19)),
        ("\x1b[D", (4, 4)),
        ("\x1b[99D", (4, 0)),
        ("\x1b[2E", (6, 0)),
        ("\x1b[99E", (9, 0)),
        ("\x1b[2F", (2, 0)),
        ("\x1b[99F", (0, 0)),
        ("\x1b[3a", (4, 8)),
        ("\x1b[3e", (7, 5)),
        ("\x1b[65535e", (9, 5)),
    ];
    for (seq, want) in cases {
        let t = with(20, 10, &format!("\x1b[5;6H{seq}"));
        let (r, c, _) = cur(&t);
        assert_eq!((r, c), *want, "{seq:?}");
    }
}

#[test]
fn absolute_motion_table() {
    // CHA 8.3.9, HPA 8.3.57, VPA 8.3.158: 1-based, clamped.
    let cases: &[(&str, (u16, u16))] = &[
        ("\x1b[G", (4, 0)),
        ("\x1b[7G", (4, 6)),
        ("\x1b[99G", (4, 19)),
        ("\x1b[7`", (4, 6)),
        ("\x1b[d", (0, 5)),
        ("\x1b[3d", (2, 5)),
        ("\x1b[99d", (9, 5)),
    ];
    for (seq, want) in cases {
        let t = with(20, 10, &format!("\x1b[5;6H{seq}"));
        let (r, c, _) = cur(&t);
        assert_eq!((r, c), *want, "{seq:?}");
    }
}

#[test]
fn motions_clear_pending_wrap() {
    // DEC STD 070 5.5: every cursor motion resets the last-column flag.
    for seq in [
        "\x1b[A", "\x1b[B", "\x1b[C", "\x1b[D", "\x1b[G", "\x1b[d", "\x1b[H", "\r", "\x08", "\n",
        "\x1bD", "\x1bE", "\x1bM",
    ] {
        let t = with(5, 3, &format!("\x1b[2;1Habcde{seq}"));
        assert!(!cur(&t).2, "{seq:?} kept the flag");
    }
}

#[test]
fn bs_from_pending_wrap_moves_left_of_last_column() {
    // DEC STD 070: BS clears the flag and moves one column left.
    let t = with(5, 2, "abcde\x08X");
    assert_eq!(line(&t, 0), "abcXe");
}

#[test]
fn bs_and_cr_stop_at_column_zero() {
    let t = with(5, 2, "\x08\x08\rX");
    assert_eq!(cur(&t), (0, 1, false));
    assert_eq!(line(&t, 0), "X");
}

#[test]
fn horizontal_tabs() {
    // ECMA-48 8.3.60 HT, default stops every 8 columns (VT100).
    let t = with(20, 2, "\tA\tB\tC");
    assert_eq!(line(&t, 0), "        A       B  C");
    assert_eq!(cur(&t), (0, 19, true));
    // HT at the last column stays there.
    let t = with(20, 2, "\x1b[1;20H\t");
    assert_eq!(cur(&t), (0, 19, false));
}

#[test]
fn cht_and_cbt() {
    // ECMA-48 8.3.10 CHT, 8.3.7 CBT.
    let t = with(40, 2, "\x1b[2I");
    assert_eq!(cur(&t).1, 16);
    let t = with(40, 2, "\x1b[99I");
    assert_eq!(cur(&t).1, 39);
    let t = with(40, 2, "\x1b[1;20H\x1b[Z");
    assert_eq!(cur(&t).1, 16);
    let t = with(40, 2, "\x1b[1;20H\x1b[2Z");
    assert_eq!(cur(&t).1, 8);
    let t = with(40, 2, "\x1b[1;20H\x1b[99Z");
    assert_eq!(cur(&t).1, 0);
}

#[test]
fn hts_sets_a_stop() {
    // ECMA-48 8.3.62 HTS.
    let t = with(40, 2, "\x1b[1;4H\x1bH\r\tX");
    assert_eq!(cur(&t).1, 4);
    assert_eq!(line(&t, 0), "   X");
}

#[test]
fn tab_stops_survive_resize_and_new_columns_get_defaults() {
    // Spec 6: keep stops on existing columns, defaults every 8 on new ones.
    let mut t = with(10, 2, "\x1b[1;4H\x1bH");
    t.resize(hermitty_vt_core::Size::new(30, 2));
    t.advance(b"\r\t");
    assert_eq!(cur(&t).1, 3);
    t.advance(b"\t");
    assert_eq!(cur(&t).1, 8);
    t.advance(b"\t");
    assert_eq!(cur(&t).1, 16);
}

#[test]
fn decsc_decrc_round_trip() {
    // DEC STD 070 DECSC/DECRC: position and the last-column flag.
    let t = with(10, 5, "\x1b[3;4H\x1b7\x1b[H\x1b8X");
    assert_eq!(cell(&t, 2, 3), "X");
    let t = with(5, 3, "abcde\x1b7\x1b[H\x1b8X");
    assert_eq!(screen(&t), "abcde|X|");
}

#[test]
fn decrc_without_save_homes() {
    let t = with(10, 5, "\x1b[3;4H\x1b8");
    assert_eq!(cur(&t), (0, 0, false));
}

#[test]
fn scorc_restores() {
    // xterm ctlseqs SCORC (`CSI u`) restores what DECSC saved.
    let t = with(10, 5, "\x1b[3;4H\x1b7\x1b[H\x1b[u");
    assert_eq!(cur(&t), (2, 3, false));
}

#[test]
fn decbi_and_decfi_at_edges() {
    // VT510 DECBI/DECFI: at the margin the columns scroll.
    let t = with(5, 2, "abcde\x1b[1;1H\x1b6");
    assert_eq!(line(&t, 0), " abcd");
    assert_eq!(cur(&t), (0, 0, false));
    let t = with(5, 2, "abcde\x1b[1;5H\x1b9");
    assert_eq!(line(&t, 0), "bcde");
    assert_eq!(cur(&t), (0, 4, false));
    let t = with(5, 2, "\x1b[1;3H\x1b6");
    assert_eq!(cur(&t).1, 1);
    let t = with(5, 2, "\x1b[1;3H\x1b9");
    assert_eq!(cur(&t).1, 3);
}

#[test]
fn ind_ri_nel_lf() {
    // ECMA-48 8.3.64 IND? (DEC IND), 8.3.104 RI, 8.3.86 NEL.
    let t = with(5, 3, "a\x1bDb");
    assert_eq!(screen(&t), "a| b|");
    let t = with(5, 3, "a\x1bEb");
    assert_eq!(screen(&t), "a|b|");
    let t = with(5, 3, "a\x1bMb");
    assert_eq!(screen(&t), " b|a|");
    let t = with(5, 3, "\x1b[3;1Hx\x1bDy");
    assert_eq!(screen(&t), "|x| y");
    let t = with(5, 3, "a\x0bb\x0cc");
    assert_eq!(screen(&t), "a| b|  c");
}

#[test]
fn vt52_mode_cursor_keys() {
    // VT100 User Guide, VT52 mode: reachable once DECANM is reset (WP-term-b);
    // here only that ANSI mode ignores VT52 finals harmlessly.
    let t = with(10, 5, "\x1b[3;3H\x1bA");
    assert_eq!(cur(&t), (2, 2, false));
}
