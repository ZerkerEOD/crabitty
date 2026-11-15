//! End to end: program output sets modes through `Terminal::advance`, then
//! keys, mouse, paste and focus are encoded through `Terminal` (spec 9).
//!
//! Sources: xterm ctlseqs (DECCKM "CSI ? 1 h", DECKPAM "ESC =", "Bracketed
//! Paste Mode" 2004, "FocusIn/FocusOut" 1004, "Mouse Tracking", "Button-event
//! tracking": "Motion events are reported only if the mouse pointer has
//! moved to a different character cell", XTMODKEYS); Kitty keyboard
//! protocol "Progressive enhancement" and "Disambiguate escape codes".
//!
//! Tests marked `#[ignore = "WP-term-b ..."]` set their modes with DECSET /
//! DECKPAM, whose handlers are stubs in this branch. They are written with
//! the real sequences so they only need the `ignore` removed after the
//! WP-term-b merge; the same behaviour is covered now by the unit tests in
//! `term/keyboard.rs`, which set the mode state directly.

use hermitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEvent, MouseEventKind,
    NamedKey,
};
use hermitty_vt_core::{Config, Size, Terminal};

const S: u8 = 1;
const A: u8 = 2;
const C: u8 = 4;

fn named(k: NamedKey, mods: u8) -> KeyEvent {
    KeyEvent {
        key: Key::Named(k),
        mods: Modifiers(mods),
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

fn ch(c: char, mods: u8, text: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Char(c),
        mods: Modifiers(mods),
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: text.to_owned(),
    }
}

fn key(t: &Terminal, e: &KeyEvent) -> String {
    let mut out = Vec::new();
    let wrote = t.encode_key(e, &mut out);
    assert_eq!(wrote, !out.is_empty());
    String::from_utf8_lossy(&out).into_owned()
}

fn paste(t: &Terminal, s: &str) -> String {
    let mut out = Vec::new();
    t.encode_paste(s, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn focus(t: &Terminal, f: bool) -> String {
    let mut out = Vec::new();
    let wrote = t.encode_focus(f, &mut out);
    assert_eq!(wrote, !out.is_empty());
    String::from_utf8_lossy(&out).into_owned()
}

fn mouse(t: &mut Terminal, kind: MouseEventKind, b: Option<MouseButton>, col: u16) -> String {
    mouse_px(t, kind, b, col, 0, (0, 0))
}

fn mouse_px(
    t: &mut Terminal,
    kind: MouseEventKind,
    button: Option<MouseButton>,
    col: u16,
    row: u16,
    pixel: (u32, u32),
) -> String {
    let e = MouseEvent {
        kind,
        button,
        col,
        row,
        pixel,
        mods: Modifiers(0),
    };
    let mut out = Vec::new();
    let wrote = t.encode_mouse(&e, &mut out);
    assert_eq!(wrote, !out.is_empty());
    String::from_utf8_lossy(&out).into_owned()
}

fn term80() -> Terminal {
    Terminal::new(Config {
        size: Size::new(80, 24),
        ..Config::default()
    })
}

// --- Power-on defaults (no mode handlers needed) ---------------------------

#[test]
fn power_on_encodes_legacy_forms() {
    let mut t = term80();
    assert_eq!(key(&t, &named(NamedKey::Up, 0)), "\x1b[A");
    assert_eq!(key(&t, &named(NamedKey::Escape, 0)), "\x1b");
    assert_eq!(key(&t, &ch('a', C, "")), "\x01");
    // Spec 9 "Paste": without 2004, LF becomes CR and nothing is wrapped.
    assert_eq!(paste(&t, "a\nb"), "a\rb");
    // Spec 9 "Focus": nothing without 1004.
    assert_eq!(focus(&t, true), "");
    // No tracking: no mouse report.
    assert_eq!(
        mouse(&mut t, MouseEventKind::Press, Some(MouseButton::Left), 0),
        ""
    );
}

// --- Kitty flags through CSI u (keyboard.rs, live now) ----------------------

#[test]
fn kitty_push_and_pop_change_key_encoding() {
    // Kitty "Disambiguate escape codes" (flag 1): Esc is CSI 27 u, Ctrl+a is
    // CSI 97 ; 5 u; popping restores the legacy bytes.
    let mut t = term80();
    t.advance(b"\x1b[>1u");
    assert_eq!(key(&t, &named(NamedKey::Escape, 0)), "\x1b[27u");
    assert_eq!(key(&t, &ch('a', C, "")), "\x1b[97;5u");
    t.advance(b"\x1b[<u");
    assert_eq!(key(&t, &named(NamedKey::Escape, 0)), "\x1b");
    assert_eq!(key(&t, &ch('a', C, "")), "\x01");
}

#[test]
fn kitty_report_all_keys_after_set() {
    // Flag 8 "Report all keys as escape codes": plain text keys too.
    let mut t = term80();
    t.advance(b"\x1b[=8u");
    assert_eq!(key(&t, &ch('a', 0, "a")), "\x1b[97u");
    t.advance(b"\x1b[=8;3u");
    assert_eq!(key(&t, &ch('a', 0, "a")), "a");
}

#[test]
fn kitty_overrides_modify_other_keys() {
    // Spec 9 "Keys": Kitty first, then modifyOtherKeys, then legacy.
    let mut t = term80();
    t.advance(b"\x1b[>4;2m");
    assert_eq!(key(&t, &ch('a', C, "")), "\x1b[27;5;97~");
    t.advance(b"\x1b[>1u");
    assert_eq!(key(&t, &ch('a', C, "")), "\x1b[97;5u");
    t.advance(b"\x1b[<u");
    assert_eq!(key(&t, &ch('a', C, "")), "\x1b[27;5;97~");
}

#[test]
fn modify_other_keys_levels_through_xtmodkeys() {
    // ctlseqs "Alt and Meta Keys": alt-Tab at level 1 is CSI 27;3;9~; at
    // level 2 shift-Tab is CSI 27;2;9~.
    let mut t = term80();
    t.advance(b"\x1b[>4;1m");
    assert_eq!(key(&t, &named(NamedKey::Tab, A)), "\x1b[27;3;9~");
    assert_eq!(key(&t, &named(NamedKey::Tab, S)), "\x1b[Z");
    t.advance(b"\x1b[>4;2m");
    assert_eq!(key(&t, &named(NamedKey::Tab, S)), "\x1b[27;2;9~");
    t.advance(b"\x1b[>4m");
    assert_eq!(key(&t, &named(NamedKey::Tab, A)), "\x1b\t");
}

// --- Modes owned by WP-term-b (DECSET / DECKPAM stubs here) --------------

#[test]
#[ignore = "WP-term-b: DECSET 1 is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn application_cursor_keys() {
    let mut t = term80();
    t.advance(b"\x1b[?1h");
    assert_eq!(key(&t, &named(NamedKey::Up, 0)), "\x1bOA");
    t.advance(b"\x1b[?1l");
    assert_eq!(key(&t, &named(NamedKey::Up, 0)), "\x1b[A");
}

#[test]
#[ignore = "WP-term-b: DECKPAM is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn keypad_application() {
    let mut t = term80();
    let k5 = named(NamedKey::Keypad(KeypadKey::Digit(5)), 0);
    t.advance(b"\x1b=");
    assert_eq!(key(&t, &k5), "\x1bOu");
    t.advance(b"\x1b>");
    assert_eq!(key(&t, &k5), "5");
}

#[test]
#[ignore = "WP-term-b: DECSET 2004 is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn bracketed_paste() {
    let mut t = term80();
    t.advance(b"\x1b[?2004h");
    assert_eq!(paste(&t, "a\nb"), "\x1b[200~a\nb\x1b[201~");
    // Spec 7: injection of the end marker is filtered.
    assert_eq!(paste(&t, "x\x1b[201~y"), "\x1b[200~x[201~y\x1b[201~");
    t.advance(b"\x1b[?2004l");
    assert_eq!(paste(&t, "a\nb"), "a\rb");
}

#[test]
#[ignore = "WP-term-b: DECSET 1004 is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn focus_reports() {
    let mut t = term80();
    t.advance(b"\x1b[?1004h");
    assert_eq!(focus(&t, true), "\x1b[I");
    assert_eq!(focus(&t, false), "\x1b[O");
    t.advance(b"\x1b[?1004l");
    assert_eq!(focus(&t, true), "");
}

#[test]
#[ignore = "WP-term-b: DECSET 1049 is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn kitty_flags_follow_the_active_screen() {
    let mut t = term80();
    t.advance(b"\x1b[>1u\x1b[?1049h");
    assert_eq!(
        key(&t, &named(NamedKey::Escape, 0)),
        "\x1b",
        "alt stack empty"
    );
    t.advance(b"\x1b[>1u");
    assert_eq!(key(&t, &named(NamedKey::Escape, 0)), "\x1b[27u");
    t.advance(b"\x1b[<u\x1b[?1049l");
    assert_eq!(
        key(&t, &named(NamedKey::Escape, 0)),
        "\x1b[27u",
        "primary keeps its own entry"
    );
    t.advance(b"\x1b[<u");
    assert_eq!(key(&t, &named(NamedKey::Escape, 0)), "\x1b");
}

#[test]
#[ignore = "WP-term-b: DECSET 1002/1006 are stubs in this branch; covered by term/keyboard.rs unit tests"]
fn motion_in_the_same_cell_is_reported_once() {
    // ctlseqs "Button-event tracking": "Motion events are reported only if
    // the mouse pointer has moved to a different character cell."
    use MouseEventKind::{Motion, Press};
    let mut t = term80();
    t.advance(b"\x1b[?1002h\x1b[?1006h");
    let l = Some(MouseButton::Left);
    assert_eq!(mouse(&mut t, Press, l, 3), "\x1b[<0;4;1M");
    assert_eq!(mouse(&mut t, Motion, l, 3), "", "same cell as the press");
    assert_eq!(mouse(&mut t, Motion, l, 4), "\x1b[<32;5;1M");
    assert_eq!(mouse(&mut t, Motion, l, 4), "");
    // Presses are never suppressed.
    assert_eq!(mouse(&mut t, Press, l, 4), "\x1b[<0;5;1M");
    // Changing the tracking mode forgets the last cell.
    t.advance(b"\x1b[?1003h");
    assert_eq!(mouse(&mut t, Motion, None, 4), "\x1b[<35;5;1M");
}

#[test]
#[ignore = "WP-term-b: DECSET 1003/1016 are stubs in this branch; covered by term/keyboard.rs unit tests"]
fn sgr_pixels_reports_every_pixel_change() {
    use MouseEventKind::Motion;
    let mut t = term80();
    t.advance(b"\x1b[?1003h\x1b[?1016h");
    assert_eq!(
        mouse_px(&mut t, Motion, None, 0, 0, (5, 7)),
        "\x1b[<35;6;8M"
    );
    assert_eq!(mouse_px(&mut t, Motion, None, 0, 0, (5, 7)), "");
    assert_eq!(
        mouse_px(&mut t, Motion, None, 0, 0, (6, 7)),
        "\x1b[<35;7;8M",
        "same cell, new pixel"
    );
}
