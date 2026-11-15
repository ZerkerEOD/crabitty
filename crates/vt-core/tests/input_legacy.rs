//! Legacy (xterm) key encoding and xterm `modifyOtherKeys`, table-driven.
//!
//! Sources: xterm ctlseqs "PC-Style Function Keys" (cursor keys, keypad,
//! function keys, modifier codes 2..16), "VT220-Style Function Keys" (F13..F20,
//! keypad application digits), "Alt and Meta Keys" (`metaSendsEscape`,
//! `modifyOtherKeys`); the Kitty keyboard protocol "Legacy ctrl mapping of
//! ASCII keys" and "C0 controls" tables, which describe the same legacy
//! behaviour; DEC STD 070 / VT100 User Guide table 3-5 for the Ctrl mapping.

use hermitty_vt_core::input::{
    InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey, encode_key,
};

const S: u8 = 1;
const A: u8 = 2;
const C: u8 = 4;
const SUPER: u8 = 8;
const META: u8 = 32;
const CAPS: u8 = 64;
const NUM: u8 = 128;

fn modes() -> InputModes {
    InputModes {
        alt_sends_escape: true,
        backspace_sends_del: true,
        ..InputModes::default()
    }
}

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

/// A character key with the text the platform reports for it.
fn ch(c: char, mods: u8, shifted: Option<char>, text: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Char(c),
        mods: Modifiers(mods),
        kind: KeyEventKind::Press,
        shifted,
        base_layout: None,
        text: text.to_owned(),
    }
}

fn enc(e: &KeyEvent, m: &InputModes) -> Option<String> {
    let mut out = Vec::new();
    let wrote = encode_key(e, m, &mut out);
    assert_eq!(
        wrote,
        !out.is_empty(),
        "return value must say whether bytes were written"
    );
    wrote.then(|| out.escape_ascii().to_string())
}

fn check(e: &KeyEvent, m: &InputModes, expected: &str) {
    assert_eq!(
        enc(e, m),
        Some(expected.as_bytes().escape_ascii().to_string()),
        "{e:?}"
    );
}

fn check_none(e: &KeyEvent, m: &InputModes) {
    assert_eq!(enc(e, m), None, "{e:?}");
}

// ctlseqs "PC-Style Function Keys": cursor keys, normal and application (DECCKM).
#[test]
fn cursor_keys_normal_and_application() {
    let table = [
        (NamedKey::Up, "\x1b[A", "\x1bOA"),
        (NamedKey::Down, "\x1b[B", "\x1bOB"),
        (NamedKey::Right, "\x1b[C", "\x1bOC"),
        (NamedKey::Left, "\x1b[D", "\x1bOD"),
        (NamedKey::Home, "\x1b[H", "\x1bOH"),
        (NamedKey::End, "\x1b[F", "\x1bOF"),
    ];
    let mut app = modes();
    app.cursor_keys_application = true;
    for (k, normal, application) in table {
        check(&named(k, 0), &modes(), normal);
        check(&named(k, 0), &app, application);
        // Lock keys are never encoded in legacy mode.
        check(&named(k, NUM | CAPS), &app, application);
    }
}

/// ctlseqs "PC-Style Function Keys": the modifier code table, 2..16.
const XTERM_MOD_CODES: [(u8, u32); 15] = [
    (S, 2),
    (A, 3),
    (S | A, 4),
    (C, 5),
    (S | C, 6),
    (A | C, 7),
    (S | A | C, 8),
    (META, 9),
    (META | S, 10),
    (META | A, 11),
    (META | A | S, 12),
    (META | C, 13),
    (META | C | S, 14),
    (META | C | A, 15),
    (META | C | A | S, 16),
];

#[test]
fn function_and_editing_keys_with_every_modifier_code() {
    // (key, unmodified, form with modifier code `{m}`)
    let table: Vec<(NamedKey, &str, String)> = vec![
        (NamedKey::Up, "\x1b[A", "\x1b[1;{m}A".into()),
        (NamedKey::Down, "\x1b[B", "\x1b[1;{m}B".into()),
        (NamedKey::Right, "\x1b[C", "\x1b[1;{m}C".into()),
        (NamedKey::Left, "\x1b[D", "\x1b[1;{m}D".into()),
        (NamedKey::Home, "\x1b[H", "\x1b[1;{m}H".into()),
        (NamedKey::End, "\x1b[F", "\x1b[1;{m}F".into()),
        (NamedKey::Insert, "\x1b[2~", "\x1b[2;{m}~".into()),
        (NamedKey::Delete, "\x1b[3~", "\x1b[3;{m}~".into()),
        (NamedKey::PageUp, "\x1b[5~", "\x1b[5;{m}~".into()),
        (NamedKey::PageDown, "\x1b[6~", "\x1b[6;{m}~".into()),
        (NamedKey::F(1), "\x1bOP", "\x1b[1;{m}P".into()),
        (NamedKey::F(2), "\x1bOQ", "\x1b[1;{m}Q".into()),
        (NamedKey::F(3), "\x1bOR", "\x1b[1;{m}R".into()),
        (NamedKey::F(4), "\x1bOS", "\x1b[1;{m}S".into()),
        (NamedKey::F(5), "\x1b[15~", "\x1b[15;{m}~".into()),
        (NamedKey::F(6), "\x1b[17~", "\x1b[17;{m}~".into()),
        (NamedKey::F(7), "\x1b[18~", "\x1b[18;{m}~".into()),
        (NamedKey::F(8), "\x1b[19~", "\x1b[19;{m}~".into()),
        (NamedKey::F(9), "\x1b[20~", "\x1b[20;{m}~".into()),
        (NamedKey::F(10), "\x1b[21~", "\x1b[21;{m}~".into()),
        (NamedKey::F(11), "\x1b[23~", "\x1b[23;{m}~".into()),
        (NamedKey::F(12), "\x1b[24~", "\x1b[24;{m}~".into()),
        // ctlseqs "VT220-Style Function Keys": F13..F20.
        (NamedKey::F(13), "\x1b[25~", "\x1b[25;{m}~".into()),
        (NamedKey::F(14), "\x1b[26~", "\x1b[26;{m}~".into()),
        (NamedKey::F(15), "\x1b[28~", "\x1b[28;{m}~".into()),
        (NamedKey::F(16), "\x1b[29~", "\x1b[29;{m}~".into()),
        (NamedKey::F(17), "\x1b[31~", "\x1b[31;{m}~".into()),
        (NamedKey::F(18), "\x1b[32~", "\x1b[32;{m}~".into()),
        (NamedKey::F(19), "\x1b[33~", "\x1b[33;{m}~".into()),
        (NamedKey::F(20), "\x1b[34~", "\x1b[34;{m}~".into()),
        // ctlseqs "Non-Function Keys": Menu sends CSI 29 ~ (as F16).
        (NamedKey::Menu, "\x1b[29~", "\x1b[29;{m}~".into()),
        (
            NamedKey::Keypad(KeypadKey::Begin),
            "\x1b[E",
            "\x1b[1;{m}E".into(),
        ),
    ];
    let mut app = modes();
    app.cursor_keys_application = true;
    for (k, plain, form) in &table {
        check(&named(*k, 0), &modes(), plain);
        for (bits, code) in XTERM_MOD_CODES {
            let exp = form.replace("{m}", &code.to_string());
            check(&named(*k, bits), &modes(), &exp);
            // With a modifier DECCKM no longer matters: always the CSI form.
            check(&named(*k, bits), &app, &exp);
            // Super is reported in the Meta slot (8); locks are dropped.
            if bits & META != 0 {
                check(&named(*k, (bits & !META) | SUPER | NUM), &modes(), &exp);
            }
        }
    }
}

#[test]
fn keys_without_a_legacy_encoding_send_nothing() {
    for k in [
        NamedKey::F(0),
        NamedKey::F(21),
        NamedKey::F(35),
        NamedKey::F(36),
        NamedKey::F(255),
        NamedKey::CapsLock,
        NamedKey::ScrollLock,
        NamedKey::NumLock,
        NamedKey::PrintScreen,
        NamedKey::Pause,
        NamedKey::MediaPlay,
        NamedKey::MuteVolume,
        NamedKey::LeftShift,
        NamedKey::RightMeta,
        NamedKey::IsoLevel3Shift,
    ] {
        check_none(&named(k, 0), &modes());
        check_none(&named(k, C), &modes());
    }
}

#[test]
fn release_sends_nothing_and_repeat_equals_press() {
    let mut e = ch('a', 0, None, "a");
    e.kind = KeyEventKind::Release;
    check_none(&e, &modes());
    e.kind = KeyEventKind::Repeat;
    check(&e, &modes(), "a");
    let mut up = named(NamedKey::Up, 0);
    up.kind = KeyEventKind::Release;
    check_none(&up, &modes());
}

// Kitty "Legacy ctrl mapping of ASCII keys" (a superset of VT100 table 3-5).
#[test]
fn ctrl_mapping_table() {
    let table: [(char, u8); 46] = [
        (' ', 0),
        ('/', 31),
        ('0', 48),
        ('1', 49),
        ('2', 0),
        ('3', 27),
        ('4', 28),
        ('5', 29),
        ('6', 30),
        ('7', 31),
        ('8', 127),
        ('9', 57),
        ('?', 127),
        ('@', 0),
        ('[', 27),
        ('\\', 28),
        (']', 29),
        ('^', 30),
        ('_', 31),
        ('a', 1),
        ('b', 2),
        ('c', 3),
        ('d', 4),
        ('e', 5),
        ('f', 6),
        ('g', 7),
        ('h', 8),
        ('i', 9),
        ('j', 10),
        ('k', 11),
        ('l', 12),
        ('m', 13),
        ('n', 14),
        ('o', 15),
        ('p', 16),
        ('q', 17),
        ('r', 18),
        ('s', 19),
        ('t', 20),
        ('u', 21),
        ('v', 22),
        ('w', 23),
        ('x', 24),
        ('y', 25),
        ('z', 26),
        ('~', 30),
    ];
    for (c, byte) in table {
        let exp = [byte];
        let exp = std::str::from_utf8(&exp).unwrap();
        check(&ch(c, C, None, ""), &modes(), exp);
        // Ctrl+Shift sends the same byte in legacy xterm encoding.
        check(&ch(c, C | S, None, ""), &modes(), exp);
        // Alt adds the ESC prefix (metaSendsEscape).
        check(&ch(c, C | A, None, ""), &modes(), &format!("\x1b{exp}"));
    }
    // "Any ASCII keys not in the table must be left untouched by ctrl."
    for c in ['=', ';', '\'', ',', '.', '-', '`'] {
        check(&ch(c, C, None, ""), &modes(), &c.to_string());
    }
    // Non-ASCII keys are untouched too.
    check(&ch('é', C, None, ""), &modes(), "é");
}

// Kitty "Legacy text keys", example table, legacy columns (identical in xterm
// with metaSendsEscape). Ctrl+Shift differs: xterm sends the Ctrl byte.
#[test]
fn legacy_text_key_examples() {
    // (key, shifted, plain, shift, alt, ctrl, shift+alt, alt+ctrl, ctrl+shift)
    let rows = [
        (
            'i', 'I', "i", "I", "\x1bi", "\x09", "\x1bI", "\x1b\x09", "\x09",
        ),
        (
            '3', '#', "3", "#", "\x1b3", "\x1b", "\x1b#", "\x1b\x1b", "\x1b",
        ),
        (';', ':', ";", ":", "\x1b;", ";", "\x1b:", "\x1b;", ";"),
    ];
    for (k, sh, plain, shift, alt, ctrl, shift_alt, alt_ctrl, ctrl_shift) in rows {
        let ks = k.to_string();
        let ss = sh.to_string();
        check(&ch(k, 0, Some(sh), &ks), &modes(), plain);
        check(&ch(k, S, Some(sh), &ss), &modes(), shift);
        check(&ch(k, A, Some(sh), &ks), &modes(), alt);
        check(&ch(k, C, Some(sh), ""), &modes(), ctrl);
        check(&ch(k, S | A, Some(sh), &ss), &modes(), shift_alt);
        check(&ch(k, A | C, Some(sh), ""), &modes(), alt_ctrl);
        check(&ch(k, C | S, Some(sh), ""), &modes(), ctrl_shift);
    }
}

#[test]
fn text_keys() {
    // Plain keys send the platform text, including IME and dead-key results.
    check(&ch('a', 0, None, "a"), &modes(), "a");
    check(&ch('e', 0, None, "é"), &modes(), "é");
    check(&ch('a', S, Some('A'), "A"), &modes(), "A");
    check(&ch('a', CAPS, None, "A"), &modes(), "A");
    // Super and Hyper have no legacy encoding and are ignored.
    check(&ch('a', SUPER, None, "a"), &modes(), "a");
    // No text (for example a dead key) and no Ctrl/Alt: nothing to send.
    check_none(&ch('a', 0, None, ""), &modes());
    // Control characters in platform text are never forwarded.
    check_none(&ch('a', 0, None, "\x1b\u{9b}\x7f\x00"), &modes());
    check(&ch('a', 0, None, "\x1b[201~\u{9b}"), &modes(), "[201~");
    check(&ch('a', 0, None, "\x1bx"), &modes(), "x");
    // Alt with a shifted key and no `shifted` field: ASCII letters upper-case.
    check(&ch('a', S | A, None, ""), &modes(), "\x1bA");
    // Meta is treated like Alt for the ESC prefix.
    check(&ch('x', META, None, "x"), &modes(), "\x1bx");
    // Non-ASCII key with Alt.
    check(&ch('é', A, None, "é"), &modes(), "\x1bé");
}

#[test]
fn alt_without_escape_prefix() {
    let mut m = modes();
    m.alt_sends_escape = false;
    check(&ch('a', A, None, "a"), &m, "a");
    check(&ch('a', A | C, None, ""), &m, "\x01");
    check(&named(NamedKey::Enter, A), &m, "\r");
    // Function keys still carry Alt as a parameter.
    check(&named(NamedKey::Up, A), &m, "\x1b[1;3A");
}

// Kitty "C0 controls" table (legacy columns), which matches xterm.
#[test]
fn c0_keys_table() {
    // (key, plain, ctrl, alt, shift, ctrl+shift, alt+shift, ctrl+alt)
    let rows: [(Key, [&str; 7]); 5] = [
        (
            Key::Named(NamedKey::Enter),
            ["\r", "\r", "\x1b\r", "\r", "\r", "\x1b\r", "\x1b\r"],
        ),
        (
            Key::Named(NamedKey::Escape),
            [
                "\x1b", "\x1b", "\x1b\x1b", "\x1b", "\x1b", "\x1b\x1b", "\x1b\x1b",
            ],
        ),
        (
            Key::Named(NamedKey::Backspace),
            [
                "\x7f", "\x08", "\x1b\x7f", "\x7f", "\x08", "\x1b\x7f", "\x1b\x08",
            ],
        ),
        (
            Key::Named(NamedKey::Tab),
            [
                "\t",
                "\t",
                "\x1b\t",
                "\x1b[Z",
                "\x1b[Z",
                "\x1b\x1b[Z",
                "\x1b\t",
            ],
        ),
        (
            Key::Char(' '),
            [" ", "\0", "\x1b ", " ", "\0", "\x1b ", "\x1b\0"],
        ),
    ];
    let cols = [0, C, A, S, C | S, A | S, C | A];
    for (key, exps) in rows {
        for (mods, exp) in cols.iter().zip(exps) {
            let e = KeyEvent {
                key,
                mods: Modifiers(*mods),
                kind: KeyEventKind::Press,
                shifted: None,
                base_layout: None,
                text: if key == Key::Char(' ') && mods & (C | A) == 0 {
                    " ".into()
                } else {
                    String::new()
                },
            };
            check(&e, &modes(), exp);
        }
    }
}

#[test]
fn backspace_policies() {
    let bs = |mods| named(NamedKey::Backspace, mods);
    // Default: DECBKM reset, config sends DEL.
    check(&bs(0), &modes(), "\x7f");
    // DECBKM set: Backarrow sends BS; Ctrl swaps to DEL.
    let mut m = modes();
    m.backarrow_sends_bs = true;
    check(&bs(0), &m, "\x08");
    check(&bs(C), &m, "\x7f");
    check(&bs(A), &m, "\x1b\x08");
    // Config says BS even with DECBKM reset.
    let mut m = modes();
    m.backspace_sends_del = false;
    check(&bs(0), &m, "\x08");
    check(&bs(C), &m, "\x7f");
}

#[test]
fn enter_with_newline_mode() {
    let mut m = modes();
    m.newline = true;
    check(&named(NamedKey::Enter, 0), &m, "\r\n");
    check(&named(NamedKey::Enter, A), &m, "\x1b\r\n");
    check(&named(NamedKey::Keypad(KeypadKey::Enter), 0), &m, "\r\n");
}

// ctlseqs "PC-Style Function Keys" keypad table and "VT220-Style Function
// Keys" (application digits); DECKPAM/DECKPNM.
#[test]
fn keypad_numeric_and_application() {
    use KeypadKey as K;
    // (key, numeric, application)
    let table = [
        (K::Digit(0), "0", "\x1bOp"),
        (K::Digit(1), "1", "\x1bOq"),
        (K::Digit(2), "2", "\x1bOr"),
        (K::Digit(3), "3", "\x1bOs"),
        (K::Digit(4), "4", "\x1bOt"),
        (K::Digit(5), "5", "\x1bOu"),
        (K::Digit(6), "6", "\x1bOv"),
        (K::Digit(7), "7", "\x1bOw"),
        (K::Digit(8), "8", "\x1bOx"),
        (K::Digit(9), "9", "\x1bOy"),
        (K::Decimal, ".", "\x1bOn"),
        (K::Multiply, "*", "\x1bOj"),
        (K::Add, "+", "\x1bOk"),
        (K::Separator, ",", "\x1bOl"),
        (K::Subtract, "-", "\x1bOm"),
        (K::Divide, "/", "\x1bOo"),
        (K::Equal, "=", "\x1bOX"),
        (K::Enter, "\r", "\x1bOM"),
    ];
    let mut app = modes();
    app.keypad_application = true;
    for (k, numeric, application) in table {
        check(&named(NamedKey::Keypad(k), 0), &modes(), numeric);
        check(&named(NamedKey::Keypad(k), 0), &app, application);
    }
    // NumLock overrides application mode for the keys it changes (digits and
    // the decimal point): ctlseqs "Use the NumLock key to override".
    check(&named(NamedKey::Keypad(K::Digit(5)), NUM), &app, "5");
    check(&named(NamedKey::Keypad(K::Decimal), NUM), &app, ".");
    check(&named(NamedKey::Keypad(K::Add), NUM), &app, "\x1bOk");
    // With a modifier the keypad sends its character, modified as text.
    check(&named(NamedKey::Keypad(K::Digit(5)), A), &app, "\x1b5");
    check_none(&named(NamedKey::Keypad(K::Digit(10)), 0), &modes());
}

#[test]
fn keypad_navigation_keys_follow_the_main_keys() {
    use KeypadKey as K;
    let mut app = modes();
    app.cursor_keys_application = true;
    app.keypad_application = true;
    let table = [
        (K::Up, "\x1b[A", "\x1bOA"),
        (K::Down, "\x1b[B", "\x1bOB"),
        (K::Right, "\x1b[C", "\x1bOC"),
        (K::Left, "\x1b[D", "\x1bOD"),
        (K::Home, "\x1b[H", "\x1bOH"),
        (K::End, "\x1b[F", "\x1bOF"),
        (K::Insert, "\x1b[2~", "\x1b[2~"),
        (K::Delete, "\x1b[3~", "\x1b[3~"),
        (K::PageUp, "\x1b[5~", "\x1b[5~"),
        (K::PageDown, "\x1b[6~", "\x1b[6~"),
        (K::Begin, "\x1b[E", "\x1b[E"),
    ];
    for (k, normal, application) in table {
        check(&named(NamedKey::Keypad(k), 0), &modes(), normal);
        check(&named(NamedKey::Keypad(k), 0), &app, application);
    }
    check(&named(NamedKey::Keypad(K::Home), C), &app, "\x1b[1;5H");
}

// ctlseqs "Alt and Meta Keys": modifyOtherKeys, `CSI 27 ; mod ; code ~`.
#[test]
fn modify_other_keys_level_1() {
    let mut m = modes();
    m.modify_other_keys = 1;
    // The documented example: alt-Tab sends CSI 27;3;9~.
    check(&named(NamedKey::Tab, A), &m, "\x1b[27;3;9~");
    // Shift and Ctrl "work as expected".
    check(&named(NamedKey::Tab, S), &m, "\x1b[Z");
    check(&ch('a', C, None, ""), &m, "\x01");
    check(&ch('a', C | S, Some('A'), ""), &m, "\x01");
    check(&ch('a', S, Some('A'), "A"), &m, "A");
    check(&ch('a', 0, None, "a"), &m, "a");
    check(&ch(' ', C, None, ""), &m, "\0");
    check(&named(NamedKey::Backspace, C), &m, "\x08");
    // Other modifiers turn ordinary keys into function-key-like sequences.
    check(&ch('a', A, None, "a"), &m, "\x1b[27;3;97~");
    check(&ch('a', A | S, Some('A'), "A"), &m, "\x1b[27;4;65~");
    check(&ch('a', SUPER, None, "a"), &m, "\x1b[27;9;97~");
    // Ctrl that the legacy encoding would lose is reported.
    check(&ch(';', C, None, ""), &m, "\x1b[27;5;59~");
    check(&ch('1', C, None, ""), &m, "\x1b[27;5;49~");
    check(&named(NamedKey::Enter, C), &m, "\x1b[27;5;13~");
    check(&named(NamedKey::Tab, C), &m, "\x1b[27;5;9~");
    // Special keys keep their own encodings.
    check(&named(NamedKey::Up, A), &m, "\x1b[1;3A");
    check(&named(NamedKey::Escape, A), &m, "\x1b\x1b");
    check(&named(NamedKey::F(5), C), &m, "\x1b[15;5~");
    // Locks are not modifiers here.
    check(&ch('a', NUM | CAPS, None, "A"), &m, "A");
}

#[test]
fn modify_other_keys_level_2() {
    let mut m = modes();
    m.modify_other_keys = 2;
    // The documented example: shift-Tab sends CSI 27;2;9~ rather than CSI Z.
    check(&named(NamedKey::Tab, S), &m, "\x1b[27;2;9~");
    check(&ch('a', C, None, ""), &m, "\x1b[27;5;97~");
    check(&ch('a', C | S, Some('A'), ""), &m, "\x1b[27;6;65~");
    check(&ch('3', C | S, Some('#'), ""), &m, "\x1b[27;6;35~");
    check(&ch(' ', C, None, ""), &m, "\x1b[27;5;32~");
    check(&named(NamedKey::Enter, S), &m, "\x1b[27;2;13~");
    check(&named(NamedKey::Backspace, C), &m, "\x1b[27;5;8~");
    check(&ch('a', A, None, "a"), &m, "\x1b[27;3;97~");
    // Shift alone on a text key sends the text (see module docs).
    check(&ch('a', S, Some('A'), "A"), &m, "A");
    check(&ch(' ', S, None, " "), &m, " ");
    // Unmodified keys are unchanged.
    check(&ch('a', 0, None, "a"), &m, "a");
    check(&named(NamedKey::Enter, 0), &m, "\r");
    check(&named(NamedKey::Tab, 0), &m, "\t");
    check(&named(NamedKey::Escape, C), &m, "\x1b");
    check(&named(NamedKey::Left, C), &m, "\x1b[1;5D");
    // Levels above 2 behave as 2.
    m.modify_other_keys = 3;
    check(&ch('a', C, None, ""), &m, "\x1b[27;5;97~");
    // Release is never reported.
    let mut r = ch('a', C, None, "");
    r.kind = KeyEventKind::Release;
    check_none(&r, &m);
}
