//! SM/RM, DECSET/DECRST side effects, alternate screens, XTSAVE/XTRESTORE,
//! DECSCL (WP-term-b).

mod term_support;

use crabitty_vt_core::grid::Screen;
use crabitty_vt_core::input::{MouseEncoding, MouseTracking};
use crabitty_vt_core::term::ModeState;
use crabitty_vt_core::{Event, Mode, Size};
use term_support::*;

fn events(t: &mut crabitty_vt_core::Terminal) -> Vec<Event> {
    t.drain_events().collect()
}

#[test]
fn simple_dec_modes_set_and_reset() {
    // xterm ctlseqs "DEC Private Mode Set (DECSET)": each mode is stored and
    // reported by DECRQM.
    for m in [
        1u16, 4, 5, 7, 8, 9, 12, 25, 40, 45, 66, 67, 69, 95, 1000, 1002, 1003, 1004, 1005, 1006,
        1007, 1015, 1016, 1045, 2004, 2026,
    ] {
        let mut t = term(10, 4);
        let before = t.mode(Mode::Dec(m)).as_bool().unwrap();
        t.advance(format!("\x1b[?{m}{}", if before { 'l' } else { 'h' }).as_bytes());
        assert_eq!(t.mode(Mode::Dec(m)).as_bool(), Some(!before), "?{m}");
        t.advance(format!("\x1b[?{m}{}", if before { 'h' } else { 'l' }).as_bytes());
        assert_eq!(t.mode(Mode::Dec(m)).as_bool(), Some(before), "?{m}");
    }
}

#[test]
fn several_modes_in_one_sequence_and_unknown_ignored() {
    // ECMA-48 8.3.125 SM takes a list; unknown values are ignored.
    let mut t = term(10, 4);
    t.advance(b"\x1b[?1;9999;2004h");
    assert!(t.mode(Mode::Dec(1)).as_bool().unwrap());
    assert!(t.mode(Mode::Dec(2004)).as_bool().unwrap());
    assert_eq!(t.mode(Mode::Dec(9999)), ModeState::NotRecognized);
    // SM with no parameter does nothing.
    t.advance(b"\x1b[?h\x1b[h");
    assert_eq!(cur(&t), (0, 0, false));
}

#[test]
fn ansi_modes() {
    // ECMA-48 7.2: IRM (4), LNM (20); SRM (12) is permanently set (spec 4).
    let mut t = term(10, 4);
    t.advance(b"\x1b[4;20h");
    assert_eq!(t.mode(Mode::Ansi(4)), ModeState::Set);
    assert_eq!(t.mode(Mode::Ansi(20)), ModeState::Set);
    assert!(t.input_modes().newline);
    t.advance(b"\x1b[12l\x1b[4;20l");
    assert_eq!(t.mode(Mode::Ansi(12)), ModeState::PermanentlySet);
    assert_eq!(t.mode(Mode::Ansi(4)), ModeState::Reset);
    // DEC private numbers are not ANSI modes.
    t.advance(b"\x1b[25l");
    assert_eq!(t.mode(Mode::Dec(25)), ModeState::Set);
    // 2027 is permanently set.
    t.advance(b"\x1b[?2027l");
    assert_eq!(t.mode(Mode::Dec(2027)), ModeState::PermanentlySet);
}

#[test]
fn irm_via_sm_inserts() {
    let t = with(6, 1, "abcd\x1b[1;2H\x1b[4hX");
    assert_eq!(line(&t, 0), "aXbcd");
    let t = with(6, 1, "abcd\x1b[1;2H\x1b[4h\x1b[4lX");
    assert_eq!(line(&t, 0), "aXcd");
}

#[test]
fn lnm_line_feed_returns() {
    // ECMA-48 LNM set: LF also moves to the home position of the line.
    let t = with(6, 3, "\x1b[20hab\ncd");
    assert_eq!(screen(&t), "ab|cd|");
}

#[test]
fn decckm_and_keypad_change_input_modes_with_event() {
    let mut t = term(10, 4);
    events(&mut t);
    t.advance(b"\x1b[?1h");
    assert!(t.input_modes().cursor_keys_application);
    assert!(events(&mut t).contains(&Event::InputModesChanged));
    t.advance(b"\x1b=");
    assert!(t.input_modes().keypad_application);
    assert_eq!(t.mode(Mode::Dec(66)), ModeState::Set);
    t.advance(b"\x1b>");
    assert!(!t.input_modes().keypad_application);
    t.advance(b"\x1b[?66h\x1b[?67h\x1b[?2004h\x1b[?1004h\x1b[?1007h");
    let m = t.input_modes();
    assert!(m.keypad_application && m.backarrow_sends_bs && m.bracketed_paste);
    assert!(m.focus_reporting && m.alternate_scroll);
}

#[test]
fn mouse_modes_track_the_winner() {
    // xterm ctlseqs "Mouse Tracking": the last tracking/encoding set wins.
    let mut t = term(10, 4);
    t.advance(b"\x1b[?1000h\x1b[?1006h");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::Normal);
    assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::Sgr);
    t.advance(b"\x1b[?1003h\x1b[?1003l");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::Normal);
    t.advance(b"\x1b[?9h\x1b[?1015h");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::X10);
    assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::Urxvt);
    t.advance(b"\x1b[?9;1000;1015;1006l");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::Off);
    assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::Default);
    t.advance(b"\x1b[?1002;1016h");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::ButtonEvent);
    assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::SgrPixels);
}

#[test]
fn synchronized_output_emits_on_change() {
    // terminal-wg synchronized output: mode 2026 begin/end.
    let mut t = term(10, 4);
    events(&mut t);
    t.advance(b"\x1b[?2026h");
    assert!(t.synchronized_output());
    assert_eq!(events(&mut t), [Event::SynchronizedOutput(true)]);
    t.advance(b"\x1b[?2026h");
    assert!(events(&mut t).is_empty(), "no event without a change");
    t.advance(b"\x1b[?2026l");
    assert!(!t.synchronized_output());
    assert_eq!(events(&mut t), [Event::SynchronizedOutput(false)]);
}

#[test]
fn dectcem_and_blink() {
    let mut t = term(10, 4);
    t.advance(b"\x1b[?25l");
    assert!(!t.cursor().visible);
    t.advance(b"\x1b[?25h\x1b[?12h");
    assert!(t.cursor().visible);
    assert!(t.cursor().blinking);
    t.advance(b"\x1b[?12l");
    assert!(!t.cursor().blinking);
}

#[test]
fn decom_homes_the_cursor() {
    // DEC STD 070 DECOM: setting or resetting moves the cursor to home
    // (the top-left of the region when set).
    let mut t = term(10, 6);
    t.advance(b"\x1b[3;5r\x1b[4;4H\x1b[?6h");
    assert_eq!(cur(&t), (2, 0, false));
    t.advance(b"\x1b[2;2H\x1b[?6l");
    assert_eq!(cur(&t), (0, 0, false));
    // With DECLRMM margins the home column is the left margin.
    t.advance(b"\x1b[?69h\x1b[3;6s\x1b[?6h");
    assert_eq!(cur(&t), (2, 2, false));
}

#[test]
fn decawm_reset_stops_wrapping() {
    let t = with(4, 2, "\x1b[?7labcdef");
    assert_eq!(screen(&t), "abcf|");
    let t = with(4, 2, "\x1b[?7l\x1b[?7habcdef");
    assert_eq!(screen(&t), "abcd|ef");
}

#[test]
fn reverse_wrap_mode_45() {
    // xterm ctlseqs mode 45: BS at the left margin goes to the end of the
    // previous line (with DECAWM).
    let t = with(5, 3, "\x1b[?45h\x1b[2;1H\x08");
    assert_eq!(cur(&t), (0, 4, false));
}

#[test]
fn declrmm_reset_clears_left_right_margins() {
    // VT510 DECLRMM: resetting the mode resets the left/right margins to the
    // page edges.
    let mut t = term(10, 3);
    t.advance(b"\x1b[?69h\x1b[3;5s\x1b[?69l\x1b[?69h\x1b[1;1Habcdefghij");
    assert_eq!(line(&t, 0), "abcdefghij");
    // While DECLRMM is reset, CSI s is SCOSC, not DECSLRM; with parameters
    // it is neither (xterm ctlseqs lists SCOSC without parameters).
    t.advance(b"\x1b[?69l\x1b[2;3H\x1b[s\x1b[1;1H\x1b[3;5s\x1b[3;3H\x1b[u");
    assert_eq!(cur(&t), (1, 2, false));
    t.advance(b"\x1b[3;1Habcdefghij");
    assert_eq!(line(&t, 2), "abcdefghij");
}

#[test]
fn decscnm_sets_full_damage() {
    // Spec 5 "Damage": reverse-video changes set full damage.
    let mut t = term(10, 3);
    t.clear_damage();
    t.advance(b"\x1b[?5h");
    assert!(t.damage().is_full());
    assert_eq!(t.mode(Mode::Dec(5)), ModeState::Set);
}

#[test]
fn deccolm_requires_mode_40() {
    // xterm ctlseqs DECCOLM: only when 80/132 switching is allowed (40).
    let mut t = with(80, 4, "abc\x1b[2;3r\x1b[3;3H");
    t.drain_events().for_each(drop);
    t.advance(b"\x1b[?3h");
    assert_eq!(t.size(), Size::new(80, 4));
    assert_eq!(t.mode(Mode::Dec(3)), ModeState::Reset);
    assert_eq!(line(&t, 0), "abc");
    assert!(t.drain_events().next().is_none());
}

#[test]
fn deccolm_with_mode_40_resizes_clears_resets_margins_homes() {
    // VT510 DECCOLM: 132 (set) or 80 (reset) columns; clears the screen,
    // resets the margins and homes the cursor. Spec: Event::SizeChanged.
    let mut t = with(80, 4, "abc\x1b[2;3r\x1b[3;3H");
    t.drain_events().for_each(drop);
    t.advance(b"\x1b[?40h\x1b[?3h");
    assert_eq!(t.size(), Size::new(132, 4));
    assert_eq!(t.mode(Mode::Dec(3)), ModeState::Set);
    assert_eq!(screen(&t), "|||");
    assert_eq!(cur(&t), (0, 0, false));
    let ev: Vec<_> = t.drain_events().collect();
    assert!(ev.contains(&Event::SizeChanged { cols: 132, rows: 4 }));
    // Margins were reset: a line feed at the bottom row scrolls the screen.
    t.advance(b"\x1b[4;1Hx\n");
    assert_eq!(line(&t, 2), "x");
    t.advance(b"\x1b[?3l");
    assert_eq!(t.size(), Size::new(80, 4));
    // DECNCSM (95) keeps the screen.
    t.advance(b"\x1b[?95hkeep\x1b[?3h");
    assert_eq!(line(&t, 0), "keep");
}

#[test]
fn decanm_reset_enters_vt52() {
    // VT100 User Guide: DECANM reset selects VT52 mode; ESC < returns.
    let mut t = term(10, 4);
    t.advance(b"\x1b[?2l\x1bY%%X");
    // Line 5 does not exist on 4 rows: the line stays, the column moves
    // (vttest menu 7 relies on it; see `vt52_cup`).
    assert_eq!(cur(&t), (0, 6, false), "an out-of-range line is kept");
    assert_eq!(t.mode(Mode::Dec(2)), ModeState::Reset);
    t.advance(b"\x1b<\x1b[1;1HZ");
    assert_eq!(t.mode(Mode::Dec(2)), ModeState::Set);
    assert_eq!(line(&t, 0), "Z    X");
}

#[test]
fn mode_47_switches_without_clearing() {
    // xterm ctlseqs 47: alternate screen buffer; the cursor stays.
    let mut t = with(6, 3, "main\x1b[2;3H");
    t.drain_events().for_each(drop);
    t.advance(b"\x1b[?47h");
    assert_eq!(t.active_screen(), Screen::Alternate);
    assert_eq!(cur(&t), (1, 2, false));
    let ev: Vec<_> = t.drain_events().collect();
    assert!(ev.contains(&Event::ScreenChanged));
    assert!(t.input_modes().alternate_screen);
    t.advance(b"ALT\x1b[?47l");
    assert_eq!(t.active_screen(), Screen::Primary);
    assert_eq!(line(&t, 0), "main");
    // Not cleared on the way out or in.
    t.advance(b"\x1b[?47h");
    assert_eq!(line(&t, 1), "  ALT");
}

#[test]
fn mode_1047_clears_alternate_when_leaving() {
    // xterm ctlseqs 1047 reset: "Clear the screen first if in the
    // Alternate Screen".
    let mut t = with(6, 3, "main");
    t.advance(b"\x1b[?1047hALT\x1b[?1047l");
    assert_eq!(line(&t, 0), "main");
    t.advance(b"\x1b[?1047h");
    assert_eq!(screen(&t), "||");
}

#[test]
fn mode_1048_saves_and_restores_cursor() {
    let mut t = term(6, 3);
    t.advance(b"\x1b[2;3H\x1b[?1048h\x1b[H\x1b[?1048l");
    assert_eq!(cur(&t), (1, 2, false));
    assert_eq!(t.active_screen(), Screen::Primary);
}

#[test]
fn mode_1049_saves_switches_clears_and_restores() {
    // xterm ctlseqs 1049: save cursor as DECSC, switch to the alternate
    // screen, clear it; reset: back to normal and restore as DECRC.
    let mut t = with(6, 3, "main\x1b[2;3H\x1b[1m");
    t.advance(b"\x1b[?1049h");
    assert_eq!(t.active_screen(), Screen::Alternate);
    assert_eq!(cur(&t), (1, 2, false));
    t.advance(b"junk\x1b[H\x1b[0m\x1b[?1049l");
    assert_eq!(t.active_screen(), Screen::Primary);
    assert_eq!(cur(&t), (1, 2, false));
    assert_eq!(line(&t, 0), "main");
    // The saved rendition came back.
    t.advance(b"B");
    assert!(
        t.grid()
            .active_row(1)
            .unwrap()
            .cell(2)
            .unwrap()
            .style()
            .attributes
            .bold
    );
    // Entering again shows a cleared alternate screen.
    t.advance(b"\x1b[?1049h");
    assert_eq!(screen(&t), "||");
    // Resetting while already on the normal screen still restores as DECRC
    // (ctlseqs gives no exception; the recorded dialog session relies on it).
    t.advance(b"\x1b[?1049l\x1b[3;4H\x1b[?1049l");
    assert_eq!(cur(&t), (1, 3, false));
    assert_eq!(t.active_screen(), Screen::Primary);
}

#[test]
fn switching_screens_does_not_join_graphemes_across() {
    // Spec "Grapheme clusters": screen switches clear the join position.
    let t = with(6, 3, "e\x1b[?1049h\x1b[1;2H\u{301}");
    assert_eq!(cell(&t, 0, 1), "\u{301}");
}

#[test]
fn alternate_screen_has_no_scrollback() {
    let t = with(4, 2, "\x1b[?1049ha\r\nb\r\nc\r\nd");
    assert_eq!(t.primary_grid().history_len(), 0);
    assert_eq!(screen(&t), "c|d");
}

#[test]
fn xtsave_xtrestore() {
    // xterm ctlseqs XTSAVE (CSI ? Pm s) and XTRESTORE (CSI ? Pm r).
    let mut t = term(10, 4);
    t.advance(b"\x1b[?2004;7s\x1b[?2004h\x1b[?7l");
    assert_eq!(t.mode(Mode::Dec(2004)), ModeState::Set);
    t.advance(b"\x1b[?2004;7r");
    assert_eq!(t.mode(Mode::Dec(2004)), ModeState::Reset);
    assert_eq!(t.mode(Mode::Dec(7)), ModeState::Set);
    // Restoring a mode never saved does nothing.
    t.advance(b"\x1b[?1h\x1b[?1r");
    assert_eq!(t.mode(Mode::Dec(1)), ModeState::Set);
    // Restore applies side effects (mouse winner).
    t.advance(b"\x1b[?1000s\x1b[?1000h\x1b[?1000r");
    assert_eq!(t.input_modes().mouse_tracking, MouseTracking::Off);
    // Saving again replaces the slot.
    t.advance(b"\x1b[?1;1s\x1b[?1l\x1b[?1r");
    assert_eq!(t.mode(Mode::Dec(1)), ModeState::Set);
}

#[test]
fn decscl_soft_resets_and_selects_controls() {
    // VT510 DECSCL: valid levels 61..65 perform a soft reset (DECSTR).
    let mut t = term(10, 4);
    t.advance(b"\x1b[?6h\x1b[4h\x1b[1;31m\x1b[2;3H");
    t.advance(b"\x1b[64;1\"p");
    assert_eq!(t.mode(Mode::Dec(6)), ModeState::Reset);
    assert_eq!(t.mode(Mode::Ansi(4)), ModeState::Reset);
    t.advance(b"x");
    let st = *t.grid().active_row(1).unwrap().cell(2).unwrap().style();
    assert_eq!(st, crabitty_vt_core::grid::Style::DEFAULT);
    // An invalid level is ignored.
    t.advance(b"\x1b[?6h\x1b[42\"p");
    assert_eq!(t.mode(Mode::Dec(6)), ModeState::Set);
}

#[test]
fn ris_resets_screens_and_modes() {
    let mut t = with(6, 3, "x\x1b[?1049h\x1b[?2004h");
    t.advance(b"\x1bc");
    assert_eq!(t.active_screen(), Screen::Primary);
    assert_eq!(t.mode(Mode::Dec(2004)), ModeState::Reset);
}

#[test]
fn modes_survive_huge_and_odd_parameter_lists() {
    let mut s = String::from("\x1b[?");
    for i in 0..40 {
        s.push_str(&format!("{};", 1000 + i));
    }
    s.push('h');
    let mut t = term(5, 2);
    t.advance(s.as_bytes());
    t.advance(b"\x1b[?65535h\x1b[?1049:1h\x1b[?;;h\x1b[?47;47;1047;1049h\x1b[?1049;47l");
    assert!(cur(&t).0 < 2);
}

#[test]
fn decscl_level_gates_decslrm_and_decncsm() {
    // VT510 DECSCL: DECSLRM is a level-4 (VT420) function, DECNCSM level 5.
    let mut t = term(10, 3);
    t.advance(b"\x1b[63\"p\x1b[?69h\x1b[3;5s\x1b[?95h");
    t.advance(b"\x1b[1;1Habcdefghij");
    assert_eq!(line(&t, 0), "abcdefghij");
    assert_eq!(t.mode(Mode::Dec(95)), ModeState::Reset);
    t.advance(b"\x1b[65\"p\x1b[?95h");
    assert_eq!(t.mode(Mode::Dec(95)), ModeState::Set);
}

#[test]
fn decstr_resets_declrmm() {
    let mut t = term(10, 3);
    t.advance(b"\x1b[?69h\x1b[!p");
    assert_eq!(t.mode(Mode::Dec(69)), ModeState::Reset);
}

#[test]
fn decstr_mode_table() {
    // (mode, state after DECSTR, source). VT510 DECSTR Table 5-9:
    // "Autowrap DECAWM: No autowrap", "National replacement character set
    // DECNRCM: Multinational set"; xterm(1) "Do Soft Reset" (DECSTR): "Set
    // autowrap and reverse wrapping according to the resource values
    // autoWrap and reverseWrap" (reverseWrap defaults to false).
    for (m, src) in [
        (7, "VT510 DECSTR: no autowrap"),
        (42, "VT510 DECSTR: DECNRCM multinational"),
        (45, "xterm(1) soft reset: reverseWrap"),
        (1045, "xterm(1) soft reset: reverseWrap"),
        (69, "xterm DECSTR resets DECLRMM"),
    ] {
        let mut t = term(10, 3);
        t.advance(format!("\x1b[?{m}h\x1b[!p").as_bytes());
        assert_eq!(t.mode(Mode::Dec(m)), ModeState::Reset, "{m}: {src}");
    }
    // Reverse wraparound no longer acts once DECAWM is set again.
    let mut t = term(10, 3);
    t.advance(b"\x1b[?45h\x1b[!p\x1b[?7h\x1b[3;1H\x08");
    assert_eq!(cur(&t), (2, 0, false));
}

#[test]
fn decstr_returns_protection_to_power_on() {
    // VT510 DECSTR table: "Select character attribute (DECSCA): Normal".
    // A character guarded by SPA (ISO protection, ECMA-48 8.3.143) survives
    // ED; after DECSTR the protection model is back at power-on and ED
    // erases it (esctest2 runs ECH_respectsISOProtection then ED_0 with a
    // DECSTR between).
    let mut t = term(10, 3);
    t.advance(b"ab\x1bVc\x1bW\x1b[2J");
    assert_eq!(line(&t, 0), "  c");
    t.advance(b"\x1b[!p\x1b[2J");
    assert_eq!(line(&t, 0), "");
    // DEC protection (DECSCA) still binds DECSED after DECSTR.
    let mut t = term(10, 3);
    t.advance(b"\x1b[1\"qa\x1b[0\"q\x1b[!p\x1b[?2J");
    assert_eq!(line(&t, 0), "a");
}

#[test]
fn decrqm_requires_conformance_level_3() {
    // xterm ctlseqs DECRQM: "For VT300 and up"; esctest2
    // `test_DECSCL_Level2DoesntSupportDECRQM`.
    for (level, answered) in [(61, false), (62, false), (63, true), (64, true), (65, true)] {
        let mut t = term(10, 3);
        t.advance(format!("\x1b[{level};1\"p\x1b[4$p\x1b[?7$p").as_bytes());
        let r = replies(&mut t);
        assert_eq!(!r.is_empty(), answered, "level {level}: {r:?}");
    }
}

#[test]
fn printer_keyboard_and_nrc_modes_are_stored() {
    // VT510 DECRQM Table 5-8: DECPFF 18, DECPEX 19, DECHEBM 35, DECNRCM 42
    // are set/reset modes (power-on reset: "No form feed", "Scrolling
    // region", North American mapping, "8-bit characters (default)"). They
    // are stored and reported; nothing else changes.
    for m in [18u16, 19, 35, 42] {
        let mut t = with(10, 3, "ab");
        assert_eq!(t.mode(Mode::Dec(m)), ModeState::Reset, "{m}");
        t.advance(format!("\x1b[?{m}h").as_bytes());
        assert_eq!(t.mode(Mode::Dec(m)), ModeState::Set, "{m}");
        t.advance(format!("\x1b[?{m}$p").as_bytes());
        assert_eq!(replies(&mut t), format!("\x1b[?{m};1$y"));
        assert_eq!((screen(&t).as_str(), cur(&t)), ("ab||", (0, 2, false)));
    }
}

#[test]
fn more_fix_mode_41() {
    // xterm(1) `-cu`/`curses`: work around more(1) losing the leading tab of
    // a line after a line exactly as wide as the window. With mode 41 a tab
    // while the last-column flag is set wraps first (esctest2
    // `test_DECSET_MoreFix`); without it the tab stays on the line.
    let fill = "x".repeat(20);
    let mut t = term(20, 4);
    t.advance(format!("\x1b[?41h{fill}\t1").as_bytes());
    assert_eq!(line(&t, 1), "        1");
    let mut t = term(20, 4);
    t.advance(format!("{fill}\t").as_bytes());
    assert_eq!(cur(&t), (0, 19, true));
    t.advance(b"2");
    assert_eq!(line(&t, 1), "2");
    // Without DECAWM there is no pending wrap and nothing to fix.
    let mut t = term(20, 4);
    t.advance(format!("\x1b[?41h\x1b[?7l{fill}\t").as_bytes());
    assert_eq!(cur(&t), (0, 19, false));
}

#[test]
fn ris_returns_deccolm_to_80_columns() {
    let mut t = term(80, 3);
    t.advance(b"\x1b[?40h\x1b[?3h");
    assert_eq!(t.size(), Size::new(132, 3));
    t.drain_events().for_each(drop);
    t.advance(b"\x1bc");
    assert_eq!(t.size(), Size::new(80, 3));
    assert!(
        t.drain_events()
            .any(|e| e == Event::SizeChanged { cols: 80, rows: 3 })
    );
    // Out-of-band reset keeps the size.
    t.advance(b"\x1b[?40h\x1b[?3h");
    t.reset();
    assert_eq!(t.size(), Size::new(132, 3));
}
