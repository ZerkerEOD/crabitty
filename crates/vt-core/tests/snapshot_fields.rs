//! Per-field round trip of `save_state` / `restore_state` (spec 8: "Each
//! field has a round-trip test"; ADR 0115 checklist).
//!
//! Each test sets a field through real escape sequences, saves, restores,
//! checks `restore(save(t))` saves to the same state with the same digest,
//! then feeds a probe that depends on the field to the original and to the
//! restored terminal and checks that both end in the same state, plus a
//! direct assertion of the expected behaviour.

use hermitty_vt_core::config::C1Policy;
use hermitty_vt_core::grid::{CellFlags, Color, HyperlinkId, LineAttr, PromptKind, Rgb};
use hermitty_vt_core::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use hermitty_vt_core::parser::ParserMode;
use hermitty_vt_core::snapshot::{SaveOptions, SavedState};
use hermitty_vt_core::term::CursorShape;
use hermitty_vt_core::{Config, Mode, Screen, Size, Terminal};

fn config(cols: u16, rows: u16) -> Config {
    Config {
        size: Size::new(cols, rows),
        ..Config::default()
    }
}

fn term(cols: u16, rows: u16, bytes: impl AsRef<[u8]>) -> Terminal {
    let mut t = Terminal::new(config(cols, rows));
    t.advance(bytes.as_ref());
    t
}

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

/// Saves, restores with the same configuration, and checks the round trip.
fn round_trip(t: &Terminal) -> Terminal {
    let s = save(t);
    let r = Terminal::restore_state(&s, t.config().clone()).expect("restore of a fresh save");
    assert_eq!(save(&r), s, "restore(save(t)) != t");
    assert_eq!(r.digest(), t.digest(), "digest changed by the round trip");
    assert!(r.damage().is_full(), "restore must set full damage");
    r
}

/// Feeds `probe` to `t` and to a restored copy; both must agree. Returns
/// the restored copy after the probe.
fn probe(t: &mut Terminal, probe: impl AsRef<[u8]>) -> Terminal {
    let probe = probe.as_ref();
    let mut r = round_trip(t);
    t.advance(probe);
    r.advance(probe);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    t.take_replies(&mut a);
    r.take_replies(&mut b);
    assert_eq!(a, b, "replies differ after {probe:?}");
    assert_eq!(save(&r), save(t), "state differs after {probe:?}");
    assert_eq!(r.digest(), t.digest(), "digest differs after {probe:?}");
    r
}

fn line(t: &Terminal, row: u16) -> String {
    t.grid()
        .active_row(row)
        .map(|r| r.text())
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

fn replies(t: &mut Terminal) -> String {
    let mut out = Vec::new();
    t.take_replies(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn power_on_state() {
    let mut t = term(80, 24, "");
    let r = probe(&mut t, "hello\r\n");
    assert_eq!(line(&r, 0), "hello");
}

#[test]
fn size_and_deccolm() {
    let mut t = term(80, 4, "\x1b[?40h\x1b[?3h");
    assert_eq!(t.size(), Size::new(132, 4));
    let r = probe(&mut t, "");
    assert_eq!(r.size(), Size::new(132, 4));
    assert_eq!(r.mode(Mode::Dec(3)).as_bool(), Some(true));
    let r = probe(&mut t, "\x1b[?3l");
    assert_eq!(r.size(), Size::new(80, 4));
}

#[test]
fn resize_after_restore_matches() {
    let mut t = term(10, 4, "0123456789abcdef\r\nline two\r\nx");
    let mut r = round_trip(&t);
    t.resize(Size::new(7, 3));
    r.resize(Size::new(7, 3));
    assert_eq!(save(&r), save(&t));
    t.advance(b"more text");
    r.advance(b"more text");
    assert_eq!(save(&r), save(&t));
    assert_eq!(r.digest(), t.digest());
}

#[test]
fn history_row_ids_and_epoch() {
    let mut s = String::new();
    for i in 0..30 {
        s.push_str(&format!("line {i}\r\n"));
    }
    let mut t = term(10, 5, &s);
    t.resize(Size::new(12, 5));
    let r = probe(&mut t, "");
    let (a, b) = (t.primary_grid(), r.primary_grid());
    assert_eq!(b.history_len(), a.history_len());
    assert_eq!(b.oldest_row_id(), a.oldest_row_id());
    assert_eq!(b.active_row_id(0), a.active_row_id(0));
    assert_eq!(b.geometry_epoch(), a.geometry_epoch());
    let r = probe(&mut t, "\x1b[3J\r\nmore\r\n\r\n\r\n\r\n\r\n");
    assert!(r.primary_grid().history_len() < 30);
}

#[test]
fn styles_and_pen_continue() {
    let mut t = term(20, 3, "\x1b[1;31;48;5;200;4:3mAB\x1b[38;2;1;2;3mC");
    let r = probe(&mut t, "D\x1b[mE");
    let g = r.grid();
    let row = g.active_row(0).expect("row");
    let d = row.cell(3).expect("cell");
    assert_eq!(d.style().fg, Color::Rgb(1, 2, 3));
    assert_eq!(d.style().bg, Color::Palette(200));
    assert!(d.style().attributes.bold);
    assert_eq!(row.cell(4).expect("cell").style().fg, Color::Default);
}

#[test]
fn background_colour_erase_uses_the_restored_pen() {
    let mut t = term(10, 3, "\x1b[44m");
    let r = probe(&mut t, "\x1b[2K");
    let c = r
        .grid()
        .active_row(0)
        .and_then(|row| row.cell(5))
        .expect("cell");
    assert_eq!(c.style().bg, Color::Palette(4));
}

#[test]
fn wide_characters_and_graphemes() {
    let mut t = term(10, 3, "a\u{4e2d}e\u{301}\u{1F468}\u{200D}\u{1F469}");
    let r = probe(&mut t, "z");
    let row = r.grid().active_row(0).expect("row");
    assert!(row.cell(1).expect("cell").is_wide());
    assert!(row.cell(2).expect("cell").is_spacer());
    assert_eq!(row.cell(3).expect("cell").text(), "e\u{301}");
}

#[test]
fn grapheme_join_continues_across_a_snapshot() {
    // The combining mark arrives after the restore and must join the `e`.
    let mut t = term(10, 3, "xe");
    let r = probe(&mut t, "\u{301}");
    let row = r.grid().active_row(0).expect("row");
    assert_eq!(row.cell(1).expect("cell").text(), "e\u{301}");
    assert_eq!(line(&r, 0), "xe\u{301}");
    // A regional-indicator pair split by the snapshot forms one flag.
    let mut t = term(10, 3, "\u{1F1E9}");
    let r = probe(&mut t, "\u{1F1EA}");
    let row = r.grid().active_row(0).expect("row");
    assert_eq!(row.cell(0).expect("cell").text(), "\u{1F1E9}\u{1F1EA}");
    // VS16 widening of a text-presentation emoji.
    let mut t = term(10, 3, "\u{2764}");
    let r = probe(&mut t, "\u{FE0F}");
    assert!(
        r.grid()
            .active_row(0)
            .expect("row")
            .cell(0)
            .expect("cell")
            .is_wide()
    );
}

#[test]
fn rep_repeats_the_last_character() {
    let mut t = term(10, 3, "ab");
    let r = probe(&mut t, "\x1b[3b");
    assert_eq!(line(&r, 0), "abbbb");
}

#[test]
fn hyperlink_continues_on_the_next_cell() {
    let mut t = term(
        20,
        3,
        "\x1b]8;id=x;https://example.com/a\x1b\\ab\x1b]8;;https://example.com/b\x07cd",
    );
    let r = probe(&mut t, "e\x1b]8;;\x1b\\f");
    let row = r.grid().active_row(0).expect("row");
    let link = |c: u16| row.cell(c).and_then(|c| c.hyperlink());
    assert_eq!(link(4), link(3), "new cell joins the open link");
    assert_ne!(link(0), link(3));
    assert_eq!(link(5), None);
    let id: HyperlinkId = link(4).expect("link");
    assert_eq!(
        r.hyperlink_by_id(id).map(|l| l.uri().to_owned()).as_deref(),
        Some("https://example.com/b")
    );
    // Opening the same id= again after the restore shares the old link.
    let r = probe(&mut t, "\x1b]8;id=x;https://example.com/a\x1b\\g");
    let row = r.grid().active_row(0).expect("row");
    assert_eq!(
        row.cell(6).and_then(|c| c.hyperlink()),
        row.cell(0).and_then(|c| c.hyperlink())
    );
}

#[test]
fn saved_cursor_keeps_its_link() {
    let mut t = term(
        20,
        3,
        "\x1b]8;;https://example.com/\x1b\\a\x1b7\x1b]8;;\x1b\\b",
    );
    let r = probe(&mut t, "\x1b8c");
    let row = r.grid().active_row(0).expect("row");
    assert!(row.cell(1).and_then(|c| c.hyperlink()).is_some());
}

#[test]
fn prompt_marks_line_attributes_and_wrap_flags() {
    let mut t = term(
        6,
        4,
        "\x1b]133;A\x07$ \x1b]133;B\x07\x1b#6\r\nabcdefgh\x1b]133;D;3\x07",
    );
    let r = probe(&mut t, "");
    let g = r.grid();
    let row0 = g.active_row(0).expect("row");
    assert_eq!(row0.row().line_attr(), LineAttr::DoubleWidth);
    assert_eq!(row0.row().prompt_marks()[0].kind, PromptKind::PromptStart);
    assert!(g.active_row(1).expect("row").wrapped());
    let row2 = g.active_row(2).expect("row");
    assert_eq!(row2.row().prompt_marks()[0].exit_code, Some(3));
}

#[test]
fn pending_wrap() {
    let mut t = term(5, 3, "abcde");
    assert!(t.cursor().pending_wrap);
    let r = probe(&mut t, "f");
    assert_eq!(line(&r, 1), "f");
}

#[test]
fn charsets_and_shifts() {
    // G0 = DEC Special Graphics.
    let mut t = term(10, 3, "\x1b(0");
    let r = probe(&mut t, "q");
    assert_eq!(line(&r, 0), "\u{2500}");
    // G1 = UK invoked into GL by SO.
    let mut t = term(10, 3, "\x1b)A\x0e");
    let r = probe(&mut t, "#\x0f#");
    assert_eq!(line(&r, 0), "\u{a3}#");
    // Single shift pending across the snapshot.
    let mut t = term(10, 3, "\x1b*0\x1bN");
    let r = probe(&mut t, "qq");
    assert_eq!(line(&r, 0), "\u{2500}q");
}

#[test]
fn decsc_slots_per_screen() {
    let mut t = term(
        20,
        6,
        "\x1b[3;4H\x1b[31m\x1b(0\x1b7\x1b[m\x1b(B\x1b[?1049h\x1b[5;6H\x1b7\x1b[H",
    );
    let r = probe(&mut t, "\x1b8");
    assert_eq!((r.cursor().row, r.cursor().col), (4, 5));
    let r = probe(&mut t, "\x1b[?1049l");
    assert_eq!(r.active_screen(), Screen::Primary);
    assert_eq!((r.cursor().row, r.cursor().col), (2, 3));
    // 1049 set saved the primary slot again (pen and charsets reset by
    // then), so DECRC on leaving restores those.
    let r = probe(&mut t, "q");
    let c = r
        .grid()
        .active_row(2)
        .and_then(|row| row.cell(3))
        .expect("cell");
    assert_eq!(c.text(), "q");
    assert_eq!(c.style().fg, Color::Default);
    // A plain DECSC slot with charsets and pen.
    let mut t = term(20, 6, "\x1b[3;4H\x1b[31m\x1b(0\x1b7\x1b[m\x1b(B\x1b[H");
    let r = probe(&mut t, "\x1b8q");
    let c = r
        .grid()
        .active_row(2)
        .and_then(|row| row.cell(3))
        .expect("cell");
    assert_eq!(c.text(), "\u{2500}");
    assert_eq!(c.style().fg, Color::Palette(1));
}

#[test]
fn scosc_slot_and_origin() {
    let mut t = term(20, 6, "\x1b[2;5r\x1b[?6h\x1b[2;3H\x1b[s\x1b[H");
    let r = probe(&mut t, "\x1b[u");
    // Origin mode: the saved position is relative to the region.
    assert_eq!((r.cursor().row, r.cursor().col), (2, 2));
}

#[test]
fn alternate_screen_mode_bits() {
    for (enter, leave) in [
        ("\x1b[?47h", "\x1b[?47l"),
        ("\x1b[?1047h", "\x1b[?1047l"),
        ("\x1b[?1049h", "\x1b[?1049l"),
    ] {
        let mut t = term(10, 3, format!("primary{enter}alt"));
        let r = probe(&mut t, "");
        assert_eq!(r.active_screen(), Screen::Alternate);
        let r = probe(&mut t, leave);
        assert_eq!(r.active_screen(), Screen::Primary);
        assert_eq!(line(&r, 0), "primary");
    }
    // Alternate allocated but not active.
    let mut t = term(10, 3, "\x1b[?1049hx\x1b[?1049l");
    let r = probe(&mut t, "\x1b[?47h");
    assert_eq!(line(&r, 0), "x");
}

#[test]
fn modes_and_xtsave() {
    let mut t = term(5, 3, "\x1b[?7l\x1b[4h\x1b[?25l\x1b[?2004h\x1b[?5h");
    let r = probe(&mut t, "abcdefg");
    assert_eq!(line(&r, 0), "abcdg");
    assert!(!r.cursor().visible);
    let mut t = term(5, 3, "\x1b[?7s\x1b[?7l");
    let r = probe(&mut t, "\x1b[?7r");
    assert_eq!(r.mode(Mode::Dec(7)).as_bool(), Some(true));
    let mut t = term(5, 3, "xy\x1b[H\x1b[4h");
    let r = probe(&mut t, "a");
    assert_eq!(line(&r, 0), "axy");
}

#[test]
fn margins_and_scroll_region() {
    let mut t = term(10, 6, "1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[2;4r\x1b[4;1H");
    let r = probe(&mut t, "\n");
    assert_eq!(line(&r, 0), "1");
    assert_eq!(line(&r, 1), "3");
    assert_eq!(line(&r, 3), "");
    assert_eq!(line(&r, 4), "5");
    let mut t = term(10, 3, "\x1b[?69h\x1b[3;6s\x1b[1;6Habcdef");
    let r = probe(&mut t, "gh");
    assert!(r.mode(Mode::Dec(69)).as_bool() == Some(true));
}

#[test]
fn tab_stops() {
    let mut t = term(30, 3, "\x1b[3g\x1b[5G\x1bH\x1b[13G\x1bH\x1b[H");
    let r = probe(&mut t, "\tx\ty");
    assert_eq!(line(&r, 0), "    x       y");
}

#[test]
fn cursor_shape_and_blink() {
    let mut t = term(10, 3, "\x1b[5 q");
    let r = probe(&mut t, "");
    assert_eq!(r.cursor().shape, CursorShape::Bar);
    assert!(r.cursor().blinking);
    let mut t = term(10, 3, "\x1b[?12h\x1b[4 q");
    let r = probe(&mut t, "");
    assert_eq!(r.cursor().shape, CursorShape::Underline);
    assert!(r.cursor().shape_chosen);
}

/// Whether the program chose the cursor style (renderer spec 7.2): DECSCUSR
/// 1 to 6 set it, 0 and RIS clear it, mode 12 and DECSTR leave it, and it
/// survives save and restore.
#[test]
fn cursor_shape_chosen() {
    let chosen = |bytes: &str| {
        let mut t = term(10, 3, bytes);
        let r = probe(&mut t, "");
        assert_eq!(r.cursor(), t.cursor(), "{bytes:?}");
        r.cursor().shape_chosen
    };
    assert!(!chosen(""));
    assert!(!chosen("\x1b[?12h"));
    assert!(!chosen("\x1b[?12h\x1b[?12l"));
    for ps in 1..=6 {
        assert!(chosen(&format!("\x1b[{ps} q")), "DECSCUSR {ps}");
        assert!(!chosen(&format!("\x1b[{ps} q\x1b[0 q")), "{ps} then 0");
        assert!(!chosen(&format!("\x1b[{ps} q\x1b[ q")), "{ps} then default");
        assert!(!chosen(&format!("\x1b[{ps} q\x1bc")), "{ps} then RIS");
        assert!(chosen(&format!("\x1b[{ps} q\x1b[!p")), "{ps} then DECSTR");
        assert!(
            chosen(&format!("\x1b[{ps} q\x1b[?12l")),
            "{ps} then mode 12"
        );
        assert!(chosen(&format!("\x1b[{ps} q\x1b[7 q")), "{ps} then 7");
    }
    // 0 and 1 store the same shape and blink; only the flag differs.
    let mut a = term(10, 3, "\x1b[0 q");
    let mut b = term(10, 3, "\x1b[1 q");
    let (ca, cb) = (a.cursor(), b.cursor());
    assert_eq!((ca.shape, ca.blinking), (cb.shape, cb.blinking));
    assert_ne!(ca.shape_chosen, cb.shape_chosen);
    // DECRQSS reports the same for both (observable behaviour unchanged).
    a.advance(b"\x1bP$q q\x1b\\");
    b.advance(b"\x1bP$q q\x1b\\");
    let (mut ra, mut rb) = (Vec::new(), Vec::new());
    a.take_replies(&mut ra);
    b.take_replies(&mut rb);
    assert_eq!(ra, rb);
    assert!(!ra.is_empty());
}

#[test]
fn mouse_winners_are_the_last_set() {
    // 1003 then 1000: Normal wins although 1003 is the higher mode.
    let mut t = term(10, 3, "\x1b[?1003h\x1b[?1000h\x1b[?1006h\x1b[?1005h");
    let r = probe(&mut t, "");
    assert_eq!(r.input_modes().mouse_tracking, MouseTracking::Normal);
    assert_eq!(r.input_modes().mouse_encoding, MouseEncoding::Utf8);
    let r = probe(&mut t, "\x1b[?1000l\x1b[?1005l");
    assert_eq!(r.input_modes().mouse_tracking, MouseTracking::AnyEvent);
    assert_eq!(r.input_modes().mouse_encoding, MouseEncoding::Sgr);
}

#[test]
fn eight_bit_replies() {
    let mut c = config(10, 3);
    c.c1 = C1Policy::Execute;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b G");
    let mut r = probe(&mut t, "");
    r.advance(b"\x1b[6n");
    assert_eq!(replies(&mut r), "\u{9b}1;1R");
    // A configuration that forbids 8-bit controls clamps the flag.
    let s = save(&t);
    let mut r = Terminal::restore_state(&s, config(10, 3)).expect("restore");
    r.advance(b"\x1b[6n");
    assert_eq!(replies(&mut r), "\x1b[1;1R");
}

#[test]
fn conformance_level() {
    let mut t = term(10, 3, "\x1b[62;1\"p");
    let mut r = probe(&mut t, "");
    r.advance(b"\x1bP$q\"p\x1b\\");
    assert!(replies(&mut r).contains("62;1\"p"));
    // Level 62 cannot set DECSLRM margins.
    let _ = probe(&mut t, "\x1b[?69h\x1b[2;4s");
}

#[test]
fn protection_models() {
    // DEC protection survives DECSED, not ED.
    let mut t = term(10, 3, "\x1b[1\"qP\x1b[0\"qu");
    let r = probe(&mut t, "\x1b[?2J");
    assert_eq!(line(&r, 0), "P");
    // ISO protection survives ED.
    let mut t = term(10, 3, "\x1bVP\x1bWu");
    let r = probe(&mut t, "\x1b[2J");
    assert_eq!(line(&r, 0), "P");
    let r = probe(&mut t, "\x1b[H\x1b[K");
    assert_eq!(line(&r, 0), "P");
}

#[test]
fn decsace_rectangle_extent() {
    let mut t = term(10, 4, "aaaaaaaaaa\r\nbbbbbbbbbb\r\ncccccccccc\x1b[2*x");
    let r = probe(&mut t, "\x1b[1;5;3;6;1$r");
    let c = r
        .grid()
        .active_row(1)
        .and_then(|row| row.cell(0))
        .expect("cell");
    assert!(
        !c.style().attributes.bold,
        "rectangle extent: column 1 untouched"
    );
}

#[test]
fn titles_and_title_stack() {
    let mut t = term(10, 3, "\x1b]0;one\x07\x1b[22t\x1b]2;two\x07\x1b]1;icon\x07");
    let r = probe(&mut t, "");
    assert_eq!(r.title(), "two");
    assert_eq!(r.icon_title(), "icon");
    let r = probe(&mut t, "\x1b[23t");
    assert_eq!(r.title(), "one");
    assert_eq!(r.icon_title(), "one");
}

#[test]
fn colour_overrides() {
    let mut t = term(
        10,
        3,
        "\x1b]4;1;rgb:11/22/33\x07\x1b]10;rgb:01/02/03\x07\x1b]11;rgb:04/05/06\x07\x1b]12;rgb:07/08/09\x07",
    );
    let r = probe(&mut t, "");
    assert_eq!(r.palette_color(1), Rgb::new(0x11, 0x22, 0x33));
    assert_eq!(r.foreground_color(), Rgb::new(1, 2, 3));
    assert_eq!(r.background_color(), Rgb::new(4, 5, 6));
    assert_eq!(r.cursor_color(), Some(Rgb::new(7, 8, 9)));
    let r = probe(&mut t, "\x1b]104;1\x07\x1b]110\x07");
    assert_eq!(r.palette_color(1), Config::default().colors.palette[1]);
}

#[test]
fn special_colour_overrides() {
    // OSC 5 (and OSC 4 with 256 + n) special colours survive the round trip;
    // the query probe must answer alike on both sides.
    let mut t = term(
        10,
        3,
        "\x1b]5;0;rgb:11/22/33\x07\x1b]4;260;#445566\x07\x1b]5;9;rgb:1/2/3\x07",
    );
    let mut r = probe(&mut t, "");
    assert_eq!(
        save(&r).special_color_overrides,
        [
            Some(Rgb::new(0x11, 0x22, 0x33)),
            None,
            None,
            None,
            Some(Rgb::new(0x44, 0x55, 0x66))
        ]
    );
    r.advance(b"\x1b]5;0;?;4;?\x07");
    assert_eq!(
        replies(&mut r),
        "\x1b]5;0;rgb:1111/2222/3333\x07\x1b]5;4;rgb:4444/5555/6666\x07"
    );
    let r = probe(&mut t, "\x1b]105;0\x07");
    assert_eq!(save(&r).special_color_overrides[0], None);
    assert!(save(&r).special_color_overrides[4].is_some());
    let r = probe(&mut t, "\x1b]105\x07");
    assert_eq!(save(&r).special_color_overrides, [None; 5]);
}

#[test]
fn working_directory() {
    let mut t = term(10, 3, "\x1b]7;file://host/tmp/a%20b\x07");
    let r = probe(&mut t, "");
    let wd = r.working_directory().expect("cwd");
    assert_eq!(wd.host.as_deref(), Some("host"));
    assert_eq!(wd.path, "/tmp/a b");
}

#[test]
fn kitty_keyboard_stacks_per_screen() {
    let mut t = term(10, 3, "\x1b[>1u\x1b[>5u\x1b[?1049h\x1b[>8u");
    let r = probe(&mut t, "");
    assert_eq!(r.input_modes().kitty, KittyKeyboardFlags(8));
    let r = probe(&mut t, "\x1b[?1049l");
    assert_eq!(r.input_modes().kitty, KittyKeyboardFlags(5));
    let r = probe(&mut t, "\x1b[<u");
    assert_eq!(r.input_modes().kitty, KittyKeyboardFlags(1));
}

#[test]
fn modify_other_keys() {
    let mut t = term(10, 3, "\x1b[>4;2m");
    let r = probe(&mut t, "");
    assert_eq!(r.input_modes().modify_other_keys, 2);
}

#[test]
fn parser_tail_mid_sequence() {
    let mut t = term(10, 3, "\x1b[3");
    let r = probe(&mut t, "1mX");
    let c = r
        .grid()
        .active_row(0)
        .and_then(|row| row.cell(0))
        .expect("cell");
    assert_eq!(c.style().fg, Color::Palette(1));
    // Mid UTF-8 character, mid OSC, mid DCS.
    let mut t = term(10, 3, b"\xc3\xa9\xc3");
    let _ = probe(&mut t, b"\xa9");
    let mut t = term(10, 3, "\x1b]2;par");
    let r = probe(&mut t, "tial\x07");
    assert_eq!(r.title(), "partial");
    let mut t = term(10, 3, "\x1bP$q\"");
    let mut r = probe(&mut t, "");
    r.advance(b"p\x1b\\");
    assert!(replies(&mut r).contains("\"p"));
}

#[test]
fn vt52_mode() {
    let mut t = term(20, 5, "\x1b[?2l");
    let s = save(&t);
    assert_eq!(s.parser_mode, ParserMode::Vt52);
    let r = probe(&mut t, "\x1bY#%x");
    assert_eq!((r.cursor().row, r.cursor().col), (3, 6));
    let r = probe(&mut t, "\x1b<\x1b[2;2Hy");
    assert_eq!(r.mode(Mode::Dec(2)).as_bool(), Some(true));
    // Snapshot taken between ESC Y and its operands.
    let mut t = term(20, 5, "\x1b[?2l\x1bY");
    let _ = probe(&mut t, "!!z");
}

#[test]
fn protected_pen_and_spa() {
    let mut t = term(10, 3, "\x1b[1\"q");
    let r = probe(&mut t, "A\x1b[0\"qB");
    let row = r.grid().active_row(0).expect("row");
    assert!(
        row.cell(0)
            .expect("cell")
            .flags()
            .contains(CellFlags::PROTECTED)
    );
    assert!(
        !row.cell(1)
            .expect("cell")
            .flags()
            .contains(CellFlags::PROTECTED)
    );
}
