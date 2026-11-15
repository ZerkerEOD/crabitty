//! Self-tests for the WebAssembly oracle adapter. They prove the module really
//! executes under wasmtime and that our hand-written marshalling reads back
//! what the specifications say the bytes mean.
//!
//! Each test skips (passes with a message on stderr) when the pinned oracle is
//! not in the user cache, so `cargo test` works offline.

use hermitty_vt_conformance::ghostty::{self, GhosttyOracle};
use hermitty_vt_core::{CellWidth, Color, Engine, Mode, Screen, Size};

fn oracle(cols: u16, rows: u16) -> Option<GhosttyOracle> {
    if !ghostty::ready_or_skip() {
        return None;
    }
    Some(
        GhosttyOracle::new(Size::new(cols, rows))
            .expect("oracle present but failed to start")
            .expect("oracle vanished"),
    )
}

#[test]
fn oracle_layouts_match_type_json() {
    let Some(o) = oracle(80, 24) else { return };
    let problems = o.layout_self_check().unwrap();
    assert!(problems.is_empty(), "layout mismatches: {problems:#?}");
}

#[test]
fn oracle_hello_red() {
    let Some(mut o) = oracle(80, 24) else { return };
    o.feed(b"hello\r\n\x1b[31mred");

    let row0: String = (0..5).map(|c| o.cell(0, c).unwrap().text).collect();
    assert_eq!(row0, "hello");
    let h = o.cell(0, 0).unwrap();
    assert_eq!(h.style.fg, Color::Default);
    assert_eq!(h.width, CellWidth::Narrow);
    assert_eq!(o.cell(0, 5).unwrap().text, "", "past the text is empty");

    let row1: String = (0..3).map(|c| o.cell(1, c).unwrap().text).collect();
    assert_eq!(row1, "red");
    for c in 0..3 {
        let cell = o.cell(1, c).unwrap();
        // SGR 31: foreground = palette colour 1 (ECMA-48 8.3.117).
        assert_eq!(cell.style.fg, Color::Palette(1), "cell (1,{c})");
        assert_eq!(cell.style.bg, Color::Default);
    }

    let cur = o.cursor();
    assert_eq!((cur.col, cur.row), (3, 1));
    assert!(!cur.pending_wrap);
    assert!(cur.visible);
    assert!(o.at_ground());
    assert_eq!(o.active_screen(), Screen::Primary);
    assert_eq!(o.cell(24, 0), None);
    eprintln!(
        "oracle `{}`: row0={row0:?} row1={row1:?} fg={:?} cursor=({},{})",
        o.name(),
        o.cell(1, 0).unwrap().style.fg,
        cur.col,
        cur.row
    );
}

#[test]
fn oracle_attributes_and_colours() {
    let Some(mut o) = oracle(20, 3) else { return };
    o.feed(b"\x1b[1;3;4mA\x1b[0m\x1b[38;5;196;48;2;1;2;3mB\x1b[0m\x1b[7;9mC");
    let a = o.cell(0, 0).unwrap();
    assert!(a.style.attributes.bold && a.style.attributes.italic);
    assert_eq!(a.style.underline, hermitty_vt_core::Underline::Single);
    let b = o.cell(0, 1).unwrap();
    assert_eq!(b.style.fg, Color::Palette(196));
    assert_eq!(b.style.bg, Color::Rgb(1, 2, 3));
    let c = o.cell(0, 2).unwrap();
    assert!(c.style.attributes.inverse && c.style.attributes.strikethrough);
}

#[test]
fn oracle_replies_through_write_pty_callback() {
    let Some(mut o) = oracle(20, 5) else { return };
    // CUP to row 2, column 3, then CPR request (DSR 6): reply CSI 2 ; 3 R.
    o.feed(b"\x1b[2;3H\x1b[6n");
    assert_eq!(o.take_replies(), b"\x1b[2;3R");
    assert!(o.take_replies().is_empty(), "replies are drained");
}

#[test]
fn oracle_modes_wrap_resize_alt_screen() {
    let Some(mut o) = oracle(5, 3) else { return };
    assert_eq!(o.mode(Mode::Dec(7)), Some(true), "DECAWM on by default");
    o.feed(b"abcde");
    assert!(o.cursor().pending_wrap);
    o.feed(b"f");
    assert_eq!(o.row_wrapped(0), Some(true));
    assert_eq!(o.cell(1, 0).unwrap().text, "f");
    o.feed(b"\x1b[?25l\x1b[?1049h");
    assert_eq!(o.mode(Mode::Dec(25)), Some(false));
    assert_eq!(o.active_screen(), Screen::Alternate);
    o.resize(Size::new(8, 4));
    assert_eq!(o.size(), Size::new(8, 4));
    assert_eq!(o.cell(3, 7).map(|c| c.text), Some(String::new()));
    o.reset();
    assert_eq!(o.active_screen(), Screen::Primary);
}

#[test]
fn oracle_wide_character() {
    let Some(mut o) = oracle(10, 2) else { return };
    o.feed("a\u{4e2d}b".as_bytes());
    assert_eq!(o.cell(0, 1).unwrap().text, "\u{4e2d}");
    assert_eq!(o.cell(0, 1).unwrap().width, CellWidth::Wide);
    assert_eq!(o.cell(0, 2).unwrap().width, CellWidth::Continuation);
    assert_eq!(o.cell(0, 3).unwrap().text, "b");
    assert_eq!(o.cursor().col, 4);
}
