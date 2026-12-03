use crabitty_session_proto::automation::{InputItem, Key, KeyMods, KeyPress};
use crabitty_vt_core::input::{InputModes, KittyKeyboardFlags};
use crabitty_vt_core::{Config, Size, Terminal};

use super::{BuiltWith, encode_input, encode_press};
use crate::control::SendError;

const S: u8 = KeyMods::SHIFT;
const M: u8 = KeyMods::ALT;
const C: u8 = KeyMods::CTRL;

fn k(key: Key, mods: u8) -> KeyPress {
    KeyPress {
        key,
        mods: KeyMods(mods),
    }
}

fn legacy() -> InputModes {
    InputModes {
        alt_sends_escape: true,
        backspace_sends_del: true,
        ..InputModes::default()
    }
}

fn press(key: Key, mods: u8, modes: &InputModes) -> (Vec<u8>, bool) {
    encode_press(k(key, mods), modes)
}

#[test]
fn plain_keys_are_the_bytes_a_terminal_sends_and_never_lossy() {
    let m = legacy();
    assert_eq!(press(Key::Enter, 0, &m), (b"\r".to_vec(), false));
    assert_eq!(press(Key::Escape, 0, &m), (b"\x1b".to_vec(), false));
    assert_eq!(press(Key::Tab, 0, &m), (b"\t".to_vec(), false));
    assert_eq!(press(Key::Space, 0, &m), (b" ".to_vec(), false));
    assert_eq!(press(Key::Backspace, 0, &m), (b"\x7f".to_vec(), false));
    assert_eq!(press(Key::Char('x'), 0, &m), (b"x".to_vec(), false));
    assert_eq!(
        press(Key::Char('é'), 0, &m),
        ("é".as_bytes().to_vec(), false)
    );
    // An upper-case letter is the letter's key with Shift.
    assert_eq!(press(Key::Char('X'), 0, &m), (b"X".to_vec(), false));
    assert_eq!(press(Key::F(1), 0, &m), (b"\x1bOP".to_vec(), false));
    assert_eq!(press(Key::F(5), 0, &m), (b"\x1b[15~".to_vec(), false));
    assert_eq!(press(Key::Delete, 0, &m), (b"\x1b[3~".to_vec(), false));
    assert_eq!(press(Key::PageUp, 0, &m), (b"\x1b[5~".to_vec(), false));
}

#[test]
fn ctrl_c_is_the_interrupt_byte() {
    assert_eq!(press(Key::Char('c'), C, &legacy()), (vec![3], false));
    // Ctrl+Shift+c is the same byte: the Shift is lost.
    assert_eq!(press(Key::Char('c'), C | S, &legacy()), (vec![3], true));
}

#[test]
fn arrows_follow_the_cursor_key_mode() {
    let mut m = legacy();
    assert_eq!(press(Key::Up, 0, &m), (b"\x1b[A".to_vec(), false));
    m.cursor_keys_application = true;
    assert_eq!(press(Key::Up, 0, &m), (b"\x1bOA".to_vec(), false));
    // A modified arrow has its own form in both modes.
    assert_eq!(press(Key::Up, C, &m), (b"\x1b[1;5A".to_vec(), false));
}

#[test]
fn shift_enter_in_the_three_keyboard_modes() {
    // No keyboard protocol: the carriage return of Enter, lossy.
    let m = legacy();
    assert_eq!(press(Key::Enter, S, &m), (b"\r".to_vec(), true));
    // xterm's modifyOtherKeys, level 2.
    let mok = InputModes {
        modify_other_keys: 2,
        ..legacy()
    };
    assert_eq!(
        press(Key::Enter, S, &mok),
        (b"\x1b[27;2;13~".to_vec(), false)
    );
    // The kitty keyboard protocol, disambiguate.
    let kitty = InputModes {
        kitty: KittyKeyboardFlags::DISAMBIGUATE,
        ..legacy()
    };
    assert_eq!(
        press(Key::Enter, S, &kitty),
        (b"\x1b[13;2u".to_vec(), false)
    );
    // Plain Enter keeps its byte under both.
    assert_eq!(press(Key::Enter, 0, &mok), (b"\r".to_vec(), false));
    assert_eq!(press(Key::Enter, 0, &kitty), (b"\r".to_vec(), false));
}

#[test]
fn alt_is_lost_when_the_engine_sends_no_escape_for_it() {
    assert_eq!(
        press(Key::Char('x'), M, &legacy()),
        (b"\x1bx".to_vec(), false)
    );
    let no_esc = InputModes {
        alt_sends_escape: false,
        ..legacy()
    };
    assert_eq!(press(Key::Char('x'), M, &no_esc), (b"x".to_vec(), true));
}

#[test]
fn shift_tab_is_back_tab() {
    assert_eq!(press(Key::Tab, S, &legacy()), (b"\x1b[Z".to_vec(), false));
}

fn terminal(setup: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(40, 5),
        ..Config::default()
    });
    t.advance(setup);
    t
}

#[test]
fn an_input_is_its_items_in_order_with_one_flag_each() {
    let t = terminal(b"");
    let (out, lossy, _) = encode_input(
        &t,
        &[
            InputItem::Text("ls".into()),
            InputItem::Key(k(Key::Enter, 0)),
            InputItem::Key(k(Key::Enter, S)),
            InputItem::Paste("a\nb".into()),
        ],
    )
    .unwrap();
    // Without bracketed paste a paste's line feed is a carriage return.
    assert_eq!(out, b"ls\r\ra\rb");
    assert_eq!(lossy, [false, false, true, false]);
}

#[test]
fn a_paste_is_bracketed_when_the_program_asked() {
    let t = terminal(b"\x1b[?2004h");
    let (out, lossy, with) = encode_input(&t, &[InputItem::Paste("a\x1b[201~b".into())]).unwrap();
    // Bracketed, and the end marker inside the text is filtered out.
    assert_eq!(out, b"\x1b[200~a[201~b\x1b[201~");
    assert_eq!(lossy, [false]);
    assert_eq!(with, BuiltWith::of(&t.input_modes()));
    assert_ne!(with, BuiltWith::of(&terminal(b"").input_modes()));
}

#[test]
fn the_terminal_modes_choose_the_bytes() {
    let t = terminal(b"\x1b[?1h\x1b[>4;2m");
    let (out, lossy, _) = encode_input(
        &t,
        &[
            InputItem::Key(k(Key::Up, 0)),
            InputItem::Key(k(Key::Enter, S)),
        ],
    )
    .unwrap();
    assert_eq!(out, b"\x1bOA\x1b[27;2;13~");
    assert_eq!(lossy, [false, false]);
    let t = terminal(b"\x1b[>1u");
    let (out, _, _) = encode_input(&t, &[InputItem::Key(k(Key::Enter, S))]).unwrap();
    assert_eq!(out, b"\x1b[13;2u");
}

#[test]
fn nothing_to_write_is_refused() {
    let t = terminal(b"");
    assert_eq!(
        encode_input(&t, &[InputItem::Text(String::new())]),
        Err(SendError::Empty)
    );
    // A paste with nothing left after the filter adds nothing.
    assert_eq!(
        encode_input(&t, &[InputItem::Paste("\x07".into())]),
        Err(SendError::Empty)
    );
}
