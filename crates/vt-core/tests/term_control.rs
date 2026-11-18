//! C0 controls, resets, reports and resize integration (WP-term-a).

mod term_support;

use hermitty_vt_core::config::{C1Policy, Identity};
use hermitty_vt_core::event::Event;
use hermitty_vt_core::{Config, Mode, Size, Terminal};
use term_support::*;

#[test]
fn bel_emits_one_coalesced_event() {
    let mut t = with(5, 2, "\x07\x07");
    let ev: Vec<_> = t.drain_events().collect();
    assert_eq!(ev, [Event::Bell]);
}

#[test]
fn ris_resets_screen_cursor_and_tabs() {
    // VT510 RIS: everything back to power-on; emits Event::Reset.
    let mut t = with(10, 3, "abc\r\nd\x1b[1;3H\x1bH\x1b7\x1bc");
    assert_eq!(screen(&t), "||");
    assert_eq!(cur(&t), (0, 0, false));
    assert!(t.drain_events().any(|e| e == Event::Reset));
    t.advance(b"\t");
    assert_eq!(cur(&t).1, 8, "custom tab stop cleared");
    t.advance(b"\x1b8");
    assert_eq!(cur(&t), (0, 0, false), "saved cursor cleared");
    assert_eq!(t.primary_grid().history_len(), 0);
}

#[test]
fn ris_keeps_queued_replies() {
    let mut t = with(10, 3, "\x1b[6n\x1bc");
    assert_eq!(replies(&mut t), "\x1b[1;1R");
}

#[test]
fn out_of_band_reset_clears_everything() {
    let mut t = with(10, 3, "abc\x1b[6n\x07");
    t.reset();
    assert_eq!(screen(&t), "||");
    assert_eq!(replies(&mut t), "");
    assert_eq!(t.drain_events().count(), 0);
}

#[test]
fn decstr_soft_reset() {
    // VT510 DECSTR table: modes reset, cursor not moved, content kept.
    let mut t = with(10, 3, "keep\x1b[2;3H\x1b[!p");
    assert_eq!(screen(&t), "keep||");
    assert_eq!(cur(&t), (1, 2, false));
    assert_eq!(
        t.mode(Mode::Dec(7)).as_bool(),
        Some(false),
        "DECAWM: no autowrap"
    );
    assert_eq!(t.mode(Mode::Dec(25)).as_bool(), Some(true));
    // The saved cursor is reset to home.
    t.advance(b"\x1b8");
    assert_eq!(cur(&t), (0, 0, false));
}

#[test]
fn default_identity_is_a_vt5xx_with_the_features_it_has() {
    // DA1 class 65 (xterm ctlseqs Primary DA: "VT510" to "VT525"), matching
    // the power-on conformance level 65; attributes 1 (132 columns), 6
    // (selective erase), 22 (ANSI colour), 28 (rectangular editing) only.
    // DA2 Pp 61 = VT510 (VT510 Programmer Reference, DA2; xterm ctlseqs
    // Secondary DA), Pv the conformance revision, Pc 0. DECXCPR then
    // reports page 1 (VT510 DECXCPR "CSI Pl ; Pc ; Pp R").
    let mut t = Terminal::new(Config {
        size: Size::new(10, 4),
        ..Config::default()
    });
    t.advance(b"\x1b[c");
    assert_eq!(replies(&mut t), "\x1b[?65;1;6;22;28c");
    t.advance(b"\x1b[>c");
    assert_eq!(
        replies(&mut t),
        format!("\x1b[>61;{};0c", hermitty_vt_core::CONFORMANCE_REV)
    );
    t.advance(b"\x1b[2;3H\x1b[?6n");
    assert_eq!(replies(&mut t), "\x1b[?2;3;1R");
}

#[test]
fn device_attributes() {
    // DA1 from Identity (spec 4 "Reports"); DECID answers like DA1.
    let c = Config {
        identity: Identity {
            da1: "64;1;22".into(),
            da2: "41;100;0".into(),
            da3_unit_id: "7E7E7E7E".into(),
            xtversion: "engine(1.0)".into(),
            terminal_name: String::new(),
        },
        ..Config::default()
    };
    let mut t = Terminal::new(c);
    for (seq, want) in [
        ("\x1b[c", "\x1b[?64;1;22c"),
        ("\x1b[0c", "\x1b[?64;1;22c"),
        ("\x1b[1c", ""),
        ("\x1bZ", "\x1b[?64;1;22c"),
        ("\x1b[>c", "\x1b[>41;100;0c"),
        ("\x1b[>0c", "\x1b[>41;100;0c"),
        ("\x1b[=c", "\x1bP!|7E7E7E7E\x1b\\"),
        ("\x1b[>q", "\x1bP>|engine(1.0)\x1b\\"),
        ("\x1b[>1q", ""),
    ] {
        t.advance(seq.as_bytes());
        assert_eq!(replies(&mut t), want, "{seq:?}");
    }
    // XTVERSION with no configured text: no reply.
    let mut t = Terminal::new(Config::default());
    t.advance(b"\x1b[>q");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn dec_dsr_variants() {
    // VT510 DSR and xterm ctlseqs.
    let mut t = term(10, 3);
    for (seq, want) in [
        ("\x1b[?15n", "\x1b[?13n"),
        ("\x1b[?25n", "\x1b[?21n"),
        ("\x1b[?26n", "\x1b[?27;1;0;0n"),
        ("\x1b[?55n", "\x1b[?53n"),
        ("\x1b[?56n", "\x1b[?57;0n"),
        ("\x1b[?62n", "\x1b[0*{"),
        ("\x1b[?63;9n", "\x1bP9!~0000\x1b\\"),
        ("\x1b[?75n", "\x1b[?70n"),
        ("\x1b[?85n", "\x1b[?83n"),
        ("\x1b[?1n", ""),
    ] {
        t.advance(seq.as_bytes());
        assert_eq!(replies(&mut t), want, "{seq:?}");
    }
}

#[test]
fn decrqm_reports_known_unknown_and_permanent() {
    // DEC STD 070 DECRQM; spec 4 "Modes".
    let mut t = term(10, 3);
    for (seq, want) in [
        ("\x1b[?7$p", "\x1b[?7;1$y"),
        ("\x1b[?6$p", "\x1b[?6;2$y"),
        ("\x1b[?9999$p", "\x1b[?9999;0$y"),
        ("\x1b[?2027$p", "\x1b[?2027;3$y"),
        ("\x1b[4$p", "\x1b[4;2$y"),
        ("\x1b[12$p", "\x1b[12;3$y"),
        ("\x1b[99$p", "\x1b[99;0$y"),
    ] {
        t.advance(seq.as_bytes());
        assert_eq!(replies(&mut t), want, "{seq:?}");
    }
}

#[test]
fn eight_bit_replies_only_when_c1_executes() {
    // S8C1T: replies use C1 (UTF-8 encoded) only when the engine executes
    // C1 on input; otherwise it is ignored.
    let mut t = with(10, 3, "\x1b G\x1b[6n");
    assert_eq!(replies(&mut t), "\x1b[1;1R");
    let mut t = Terminal::new(Config {
        c1: C1Policy::Execute,
        ..Config::default()
    });
    t.advance(b"\x1b G\x1b[6n\x1b[=c\x1b F\x1b[5n");
    assert_eq!(replies(&mut t), "\u{9b}1;1R\u{90}!|00000000\u{9c}\x1b[0n");
}

#[test]
fn c1_controls_execute_under_policy() {
    // ECMA-48 5.3: C1 IND, NEL, RI, HTS.
    let mut t = Terminal::new(Config {
        c1: C1Policy::Execute,
        size: Size::new(10, 4),
        ..Config::default()
    });
    t.advance("a\u{84}b\u{85}c\u{8d}\u{8d}d".as_bytes());
    assert_eq!(screen(&t), "ad| b|c|");
    t.advance("\x1b[1;5H\u{88}\r\t".as_bytes());
    assert_eq!(cur(&t).1, 4);
}

#[test]
fn lnm_and_line_feeds() {
    // VT, FF act like LF (ECMA-48 8.3.161, 8.3.51).
    let t = with(10, 4, "ab\x0bc\x0cd");
    assert_eq!(screen(&t), "ab|  c|   d|");
}

#[test]
fn resize_moves_cursor_and_saved_cursor_with_reflow() {
    // Spec 6 rule 4: anchors keep their logical-line offset.
    let mut t = with(10, 3, "abcdefgh\x1b7");
    assert_eq!(cur(&t), (0, 8, false));
    t.resize(Size::new(4, 3));
    assert_eq!(screen(&t), "abcd|efgh|");
    assert_eq!(cur(&t), (2, 0, false), "offset 8 at width 4: row 2, col 0");
    t.advance(b"\x1b[H\x1b8");
    assert_eq!(cur(&t), (2, 0, false), "DECSC slot followed the reflow");
    t.resize(Size::new(10, 3));
    assert_eq!(cur(&t), (0, 8, false));
}

#[test]
fn resize_resets_pending_wrap_and_applies_history_cap() {
    let mut c = Config {
        size: Size::new(3, 2),
        ..Config::default()
    };
    c.limits.scrollback_rows = 2;
    let mut t = Terminal::new(c);
    t.advance(b"1\r\n2\r\n3\r\n4\r\n5\r\nabc");
    assert_eq!(t.primary_grid().history_len(), 2);
    assert!(cur(&t).2);
    t.resize(Size::new(3, 1));
    assert!(!cur(&t).2);
    assert!(t.primary_grid().history_len() <= 2);
    assert_eq!(t.primary_grid().history_limits().0, 2);
}

/// A terminal with no line limit and a small memory limit keeps as many
/// rows as fit the memory limit; one with a small line limit and no memory
/// limit keeps that many rows; a line limit above 1 000 000 is kept.
#[test]
fn scrollback_limits_by_lines_by_memory_and_unlimited() {
    use hermitty_vt_core::config::{UNLIMITED_SCROLLBACK_BYTES, UNLIMITED_SCROLLBACK_ROWS};
    let feed = |t: &mut Terminal| {
        for i in 0..400 {
            t.advance(format!("line {i:04} xxxxxxxxxxxxxxxxxxxx\r\n").as_bytes());
        }
    };
    let make = |rows: u32, bytes: u64| {
        let mut c = Config {
            size: Size::new(40, 5),
            ..Config::default()
        };
        c.limits.scrollback_rows = rows;
        c.limits.scrollback_max_bytes = bytes;
        Terminal::new(c)
    };
    // By memory: no line limit, about 16 KiB of history.
    let mut t = make(UNLIMITED_SCROLLBACK_ROWS, 16 << 10);
    feed(&mut t);
    let kept = t.primary_grid().history_len();
    assert!(kept > 0 && kept < 396, "{kept} rows kept under 16 KiB");
    assert_eq!(
        t.primary_grid().history_limits(),
        (UNLIMITED_SCROLLBACK_ROWS, 16 << 10)
    );
    // By lines: no memory limit, 25 lines.
    let mut t = make(25, UNLIMITED_SCROLLBACK_BYTES);
    feed(&mut t);
    assert_eq!(t.primary_grid().history_len(), 25);
    // Above the former maximum: honoured, and every row is kept.
    let mut t = make(1_500_000, UNLIMITED_SCROLLBACK_BYTES);
    feed(&mut t);
    assert_eq!(t.primary_grid().history_len(), 396);
    assert_eq!(t.config().limits.scrollback_rows, 1_500_000);
    t.resize(Size::new(30, 5));
    assert_eq!(t.primary_grid().history_limits().0, 1_500_000);
}

#[test]
fn input_modes_default_mouse_off() {
    let t = term(10, 3);
    let m = t.input_modes();
    assert_eq!(
        m.mouse_tracking,
        hermitty_vt_core::input::MouseTracking::Off
    );
    assert_eq!(
        m.mouse_encoding,
        hermitty_vt_core::input::MouseEncoding::Default
    );
}
