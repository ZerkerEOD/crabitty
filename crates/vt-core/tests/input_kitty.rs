//! Kitty keyboard protocol, table-driven from the specification
//! (sw.kovidgoyal.net/kitty/keyboard-protocol): "Functional key definitions",
//! "Legacy functional keys", "C0 controls", "Legacy text keys", "Modifiers",
//! "Event types", "Key codes" (alternate keys), "Text as code points" and
//! each "Progressive enhancement" flag.

use crabitty_vt_core::input::{
    InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, KittyKeyboardFlags, Modifiers, NamedKey,
    encode_key,
};

const S: u8 = 1;
const A: u8 = 2;
const C: u8 = 4;
const SUPER: u8 = 8;
const HYPER: u8 = 16;
const META: u8 = 32;
const CAPS: u8 = 64;
const NUM: u8 = 128;

const DISAMBIGUATE: u8 = 1;
const EVENTS: u8 = 2;
const ALTERNATES: u8 = 4;
const ALL: u8 = 8;
const TEXT: u8 = 16;

fn kitty(flags: u8) -> InputModes {
    InputModes {
        kitty: KittyKeyboardFlags(flags),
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

fn with_kind(mut e: KeyEvent, kind: KeyEventKind) -> KeyEvent {
    e.kind = kind;
    e
}

fn enc(e: &KeyEvent, m: &InputModes) -> Option<String> {
    let mut out = Vec::new();
    let wrote = encode_key(e, m, &mut out);
    assert_eq!(wrote, !out.is_empty());
    wrote.then(|| out.escape_ascii().to_string())
}

fn check(e: &KeyEvent, m: &InputModes, expected: &str) {
    assert_eq!(
        enc(e, m),
        Some(expected.as_bytes().escape_ascii().to_string()),
        "{e:?} flags={:?}",
        m.kitty
    );
}

fn check_none(e: &KeyEvent, m: &InputModes) {
    assert_eq!(enc(e, m), None, "{e:?} flags={:?}", m.kitty);
}

/// "Functional key definitions": every key, in the form used with
/// "Report all keys as escape codes", unmodified. Letter forms omit the 1.
fn functional_table() -> Vec<(NamedKey, &'static str)> {
    use KeypadKey as K;
    use NamedKey as N;
    vec![
        (N::Escape, "27u"),
        (N::Enter, "13u"),
        (N::Tab, "9u"),
        (N::Backspace, "127u"),
        (N::Insert, "2~"),
        (N::Delete, "3~"),
        (N::Left, "D"),
        (N::Right, "C"),
        (N::Up, "A"),
        (N::Down, "B"),
        (N::PageUp, "5~"),
        (N::PageDown, "6~"),
        (N::Home, "H"),
        (N::End, "F"),
        (N::CapsLock, "57358u"),
        (N::ScrollLock, "57359u"),
        (N::NumLock, "57360u"),
        (N::PrintScreen, "57361u"),
        (N::Pause, "57362u"),
        (N::Menu, "57363u"),
        (N::F(1), "P"),
        (N::F(2), "Q"),
        (N::F(3), "13~"),
        (N::F(4), "S"),
        (N::F(5), "15~"),
        (N::F(6), "17~"),
        (N::F(7), "18~"),
        (N::F(8), "19~"),
        (N::F(9), "20~"),
        (N::F(10), "21~"),
        (N::F(11), "23~"),
        (N::F(12), "24~"),
        (N::F(13), "57376u"),
        (N::F(14), "57377u"),
        (N::F(15), "57378u"),
        (N::F(16), "57379u"),
        (N::F(17), "57380u"),
        (N::F(18), "57381u"),
        (N::F(19), "57382u"),
        (N::F(20), "57383u"),
        (N::F(21), "57384u"),
        (N::F(22), "57385u"),
        (N::F(23), "57386u"),
        (N::F(24), "57387u"),
        (N::F(25), "57388u"),
        (N::F(26), "57389u"),
        (N::F(27), "57390u"),
        (N::F(28), "57391u"),
        (N::F(29), "57392u"),
        (N::F(30), "57393u"),
        (N::F(31), "57394u"),
        (N::F(32), "57395u"),
        (N::F(33), "57396u"),
        (N::F(34), "57397u"),
        (N::F(35), "57398u"),
        (N::Keypad(K::Digit(0)), "57399u"),
        (N::Keypad(K::Digit(1)), "57400u"),
        (N::Keypad(K::Digit(2)), "57401u"),
        (N::Keypad(K::Digit(3)), "57402u"),
        (N::Keypad(K::Digit(4)), "57403u"),
        (N::Keypad(K::Digit(5)), "57404u"),
        (N::Keypad(K::Digit(6)), "57405u"),
        (N::Keypad(K::Digit(7)), "57406u"),
        (N::Keypad(K::Digit(8)), "57407u"),
        (N::Keypad(K::Digit(9)), "57408u"),
        (N::Keypad(K::Decimal), "57409u"),
        (N::Keypad(K::Divide), "57410u"),
        (N::Keypad(K::Multiply), "57411u"),
        (N::Keypad(K::Subtract), "57412u"),
        (N::Keypad(K::Add), "57413u"),
        (N::Keypad(K::Enter), "57414u"),
        (N::Keypad(K::Equal), "57415u"),
        (N::Keypad(K::Separator), "57416u"),
        (N::Keypad(K::Left), "57417u"),
        (N::Keypad(K::Right), "57418u"),
        (N::Keypad(K::Up), "57419u"),
        (N::Keypad(K::Down), "57420u"),
        (N::Keypad(K::PageUp), "57421u"),
        (N::Keypad(K::PageDown), "57422u"),
        (N::Keypad(K::Home), "57423u"),
        (N::Keypad(K::End), "57424u"),
        (N::Keypad(K::Insert), "57425u"),
        (N::Keypad(K::Delete), "57426u"),
        (N::Keypad(K::Begin), "E"),
        (N::MediaPlay, "57428u"),
        (N::MediaPause, "57429u"),
        (N::MediaPlayPause, "57430u"),
        (N::MediaReverse, "57431u"),
        (N::MediaStop, "57432u"),
        (N::MediaFastForward, "57433u"),
        (N::MediaRewind, "57434u"),
        (N::MediaTrackNext, "57435u"),
        (N::MediaTrackPrevious, "57436u"),
        (N::MediaRecord, "57437u"),
        (N::LowerVolume, "57438u"),
        (N::RaiseVolume, "57439u"),
        (N::MuteVolume, "57440u"),
        (N::LeftShift, "57441u"),
        (N::LeftControl, "57442u"),
        (N::LeftAlt, "57443u"),
        (N::LeftSuper, "57444u"),
        (N::LeftHyper, "57445u"),
        (N::LeftMeta, "57446u"),
        (N::RightShift, "57447u"),
        (N::RightControl, "57448u"),
        (N::RightAlt, "57449u"),
        (N::RightSuper, "57450u"),
        (N::RightHyper, "57451u"),
        (N::RightMeta, "57452u"),
        (N::IsoLevel3Shift, "57453u"),
        (N::IsoLevel5Shift, "57454u"),
    ]
}

/// The modifier bit a modifier key sets when pressed ("Modifiers": the bit
/// must include the effect of the current event).
fn own_bit(k: NamedKey) -> u8 {
    use NamedKey as N;
    match k {
        N::LeftShift | N::RightShift => S,
        N::LeftControl | N::RightControl => C,
        N::LeftAlt | N::RightAlt => A,
        N::LeftSuper | N::RightSuper => SUPER,
        N::LeftHyper | N::RightHyper => HYPER,
        N::LeftMeta | N::RightMeta => META,
        _ => 0,
    }
}

/// Splits "57358u" into ("57358", 'u') and "D" into ("1", 'D').
fn split(form: &str) -> (String, char) {
    let last = form.chars().last().unwrap();
    let num = &form[..form.len() - 1];
    (
        if num.is_empty() {
            "1".into()
        } else {
            num.into()
        },
        last,
    )
}

#[test]
fn functional_key_table_report_all_keys() {
    for (k, form) in functional_table() {
        let bit = own_bit(k);
        let (num, fin) = split(form);
        // Unmodified press. A modifier key reports its own bit.
        let exp = if bit == 0 {
            format!("\x1b[{form}")
        } else {
            format!("\x1b[{num};{}{fin}", 1 + u32::from(bit))
        };
        check(&named(k, 0), &kitty(ALL), &exp);
        // With Ctrl+Alt and Num Lock: modifier value 1 + 0b10000110 = 135.
        let mods = C | A | NUM | bit;
        let exp = format!("\x1b[{num};{}{fin}", 1 + u32::from(mods));
        check(&named(k, C | A | NUM), &kitty(ALL), &exp);
        // Release with event types: the modifier key's own bit is whatever
        // the platform reports (state after the event).
        let exp = format!("\x1b[{num};1:3{fin}");
        check(
            &with_kind(named(k, 0), KeyEventKind::Release),
            &kitty(ALL | EVENTS),
            &exp,
        );
        let exp = format!("\x1b[{num};{}:2{fin}", 1 + u32::from(C | bit));
        check(
            &with_kind(named(k, C), KeyEventKind::Repeat),
            &kitty(ALL | EVENTS),
            &exp,
        );
    }
}

#[test]
fn functional_key_table_disambiguate() {
    use NamedKey as N;
    for (k, form) in functional_table() {
        let (num, fin) = split(form);
        let modifier_key = own_bit(k) != 0
            || matches!(
                k,
                N::CapsLock | N::NumLock | N::IsoLevel3Shift | N::IsoLevel5Shift
            );
        let text_keypad = matches!(
            k,
            N::Keypad(
                KeypadKey::Digit(_)
                    | KeypadKey::Decimal
                    | KeypadKey::Divide
                    | KeypadKey::Multiply
                    | KeypadKey::Subtract
                    | KeypadKey::Add
                    | KeypadKey::Equal
                    | KeypadKey::Separator
            )
        );
        let modded = format!("\x1b[{num};5{fin}");
        if modifier_key {
            // Modifier keys are reported only with "report all keys".
            check_none(&named(k, 0), &kitty(DISAMBIGUATE));
            check_none(&named(k, C), &kitty(DISAMBIGUATE));
        } else if matches!(k, N::Enter | N::Tab | N::Backspace) {
            // Unmodified Enter, Tab and Backspace keep their legacy bytes.
            let legacy = match k {
                N::Enter => "\r",
                N::Tab => "\t",
                _ => "\x7f",
            };
            check(&named(k, 0), &kitty(DISAMBIGUATE), legacy);
            check(&named(k, C), &kitty(DISAMBIGUATE), &modded);
        } else if text_keypad {
            // Text-producing keypad keys send their text when unmodified.
            check(&named(k, C), &kitty(DISAMBIGUATE), &modded);
        } else {
            check(&named(k, 0), &kitty(DISAMBIGUATE), &format!("\x1b[{form}"));
            check(&named(k, C), &kitty(DISAMBIGUATE), &modded);
        }
    }
}

#[test]
fn disambiguate_never_uses_ss3() {
    let mut m = kitty(DISAMBIGUATE);
    m.cursor_keys_application = true;
    m.keypad_application = true;
    check(&named(NamedKey::Up, 0), &m, "\x1b[A");
    check(&named(NamedKey::Home, 0), &m, "\x1b[H");
    check(&named(NamedKey::F(1), 0), &m, "\x1b[P");
    check(&named(NamedKey::F(1), S), &m, "\x1b[1;2P");
    check(&named(NamedKey::F(3), S), &m, "\x1b[13;2~");
    check(&named(NamedKey::Keypad(KeypadKey::Digit(5)), NUM), &m, "5");
    check(&named(NamedKey::Keypad(KeypadKey::Add), 0), &m, "+");
}

#[test]
fn modifier_encoding_all_bits() {
    // "Modifiers": the value is 1 + the bit field, every combination.
    for bits in 0..=255u8 {
        let e = ch('a', bits, Some('A'), "");
        let exp = if bits == 0 {
            "\x1b[97u".to_string()
        } else {
            format!("\x1b[97;{}u", 1 + u32::from(bits))
        };
        check(&e, &kitty(ALL), &exp);
    }
}

#[test]
fn disambiguate_text_keys() {
    let m = kitty(DISAMBIGUATE);
    // "Esc, alt+key, ctrl+key, ctrl+alt+key, shift+alt+key" become CSI u.
    check(&named(NamedKey::Escape, 0), &m, "\x1b[27u");
    check(&named(NamedKey::Escape, A), &m, "\x1b[27;3u");
    check(&ch('a', A, None, "a"), &m, "\x1b[97;3u");
    check(&ch('a', C, None, ""), &m, "\x1b[97;5u");
    check(&ch('a', C | A, None, ""), &m, "\x1b[97;7u");
    check(&ch('a', S | A, Some('A'), "A"), &m, "\x1b[97;4u");
    check(&ch('a', C | S, Some('A'), ""), &m, "\x1b[97;6u");
    check(&ch('a', SUPER, None, "a"), &m, "\x1b[97;9u");
    check(&ch(' ', C, None, ""), &m, "\x1b[32;5u");
    // The key code is the unshifted key: never CSI 65 for ctrl+shift+a.
    check(&ch('A', C | S, Some('A'), ""), &m, "\x1b[97;6u");
    // Text-producing presses stay plain text.
    check(&ch('a', 0, None, "a"), &m, "a");
    check(&ch('a', S, Some('A'), "A"), &m, "A");
    check(&ch('1', S, Some('!'), "!"), &m, "!");
    // "Lock modifiers are not reported for text producing keys."
    check(&ch('a', CAPS, None, "A"), &m, "A");
    check(&ch('a', C | CAPS | NUM, None, ""), &m, "\x1b[97;5u");
    // Functional keys do report locks.
    check(&named(NamedKey::Up, NUM), &m, "\x1b[1;129A");
    // Shift+Tab is Tab with Shift (fixterms errata).
    check(&named(NamedKey::Tab, S), &m, "\x1b[9;2u");
    check(&named(NamedKey::Tab, C | S), &m, "\x1b[9;6u");
    check(&named(NamedKey::Enter, S), &m, "\x1b[13;2u");
    check(&named(NamedKey::Backspace, A), &m, "\x1b[127;3u");
    // Unmodified Enter keeps the legacy byte, including LNM and DECBKM.
    let mut lnm = m;
    lnm.newline = true;
    lnm.backarrow_sends_bs = true;
    check(&named(NamedKey::Enter, 0), &lnm, "\r\n");
    check(&named(NamedKey::Backspace, 0), &lnm, "\x08");
    // A key with no text and no modifier sends nothing (dead key, IME).
    check_none(&ch('a', 0, None, ""), &m);
}

#[test]
fn event_types() {
    use KeyEventKind::{Release, Repeat};
    let m = kitty(DISAMBIGUATE | EVENTS);
    check(&with_kind(ch('a', C, None, ""), Repeat), &m, "\x1b[97;5:2u");
    check(
        &with_kind(ch('a', C, None, ""), Release),
        &m,
        "\x1b[97;5:3u",
    );
    check(
        &with_kind(named(NamedKey::Escape, 0), Release),
        &m,
        "\x1b[27;1:3u",
    );
    check(
        &with_kind(named(NamedKey::Up, 0), Release),
        &m,
        "\x1b[1;1:3A",
    );
    check(
        &with_kind(named(NamedKey::F(5), 0), Repeat),
        &m,
        "\x1b[15;1:2~",
    );
    check(
        &with_kind(named(NamedKey::F(3), S), Release),
        &m,
        "\x1b[13;2:3~",
    );
    // Text keys are plain text: no release events, repeat is the text.
    check_none(&with_kind(ch('a', 0, None, "a"), Release), &m);
    check(&with_kind(ch('a', 0, None, "a"), Repeat), &m, "a");
    // Enter, Tab and Backspace have no release events without "all keys".
    check_none(&with_kind(named(NamedKey::Enter, 0), Release), &m);
    check_none(&with_kind(named(NamedKey::Tab, C), Release), &m);
    check(
        &with_kind(named(NamedKey::Tab, C), Repeat),
        &m,
        "\x1b[9;5:2u",
    );
    let all = kitty(ALL | EVENTS);
    check(
        &with_kind(named(NamedKey::Enter, 0), Release),
        &all,
        "\x1b[13;1:3u",
    );
    check(
        &with_kind(ch('a', 0, None, ""), Release),
        &all,
        "\x1b[97;1:3u",
    );
    // Without the flag, release is dropped and repeat is a press.
    let m = kitty(DISAMBIGUATE);
    check_none(&with_kind(ch('a', C, None, ""), Release), &m);
    check(&with_kind(ch('a', C, None, ""), Repeat), &m, "\x1b[97;5u");
    // Event types alone (no disambiguate): legacy forms, but escape codes get
    // their event type, and SS3 forms switch to CSI to carry it.
    let mut ev = kitty(EVENTS);
    ev.cursor_keys_application = true;
    check(&named(NamedKey::Up, 0), &ev, "\x1bOA");
    check(
        &with_kind(named(NamedKey::Up, 0), Release),
        &ev,
        "\x1b[1;1:3A",
    );
    check(
        &with_kind(named(NamedKey::F(1), 0), Repeat),
        &ev,
        "\x1b[1;1:2P",
    );
    check_none(&with_kind(ch('a', C, None, ""), Release), &ev);
    check(&with_kind(ch('a', C, None, ""), Repeat), &ev, "\x01");
}

#[test]
fn alternate_keys() {
    let m = kitty(DISAMBIGUATE | ALTERNATES);
    // Shifted key only when Shift is present.
    check(&ch('a', C | S, Some('A'), ""), &m, "\x1b[97:65;6u");
    check(&ch('a', C, Some('A'), ""), &m, "\x1b[97;5u");
    // Base layout key: Cyrillic es with Ctrl reports the US 'c'.
    let mut e = ch('\u{441}', C, Some('\u{421}'), "");
    e.base_layout = Some('c');
    check(&e, &m, "\x1b[1089::99;5u");
    e.mods = Modifiers(C | S);
    check(&e, &m, "\x1b[1089:1057:99;6u");
    // Base equal to the key is not repeated.
    let mut e = ch('a', C, None, "");
    e.base_layout = Some('a');
    check(&e, &m, "\x1b[97;5u");
    // "Only key events already represented as escape codes are affected."
    check(&ch('a', S, Some('A'), "A"), &m, "A");
    check(&ch('a', S, Some('A'), "A"), &kitty(ALTERNATES), "A");
    check(&named(NamedKey::Up, S), &m, "\x1b[1;2A");
    // With "all keys", plain presses carry them too.
    check(
        &ch('a', S, Some('A'), "A"),
        &kitty(ALL | ALTERNATES),
        "\x1b[97:65;2u",
    );
}

#[test]
fn report_all_keys() {
    let m = kitty(ALL);
    check(&ch('a', 0, None, "a"), &m, "\x1b[97u");
    check(&ch('a', S, Some('A'), "A"), &m, "\x1b[97;2u");
    check(&ch('a', CAPS, None, "A"), &m, "\x1b[97;65u");
    check(&ch('a', 0, None, ""), &m, "\x1b[97u");
    check(&named(NamedKey::Enter, 0), &m, "\x1b[13u");
    check(&named(NamedKey::Tab, S), &m, "\x1b[9;2u");
    check(&named(NamedKey::Backspace, 0), &m, "\x1b[127u");
    check(&named(NamedKey::Escape, 0), &m, "\x1b[27u");
    check(
        &named(NamedKey::Keypad(KeypadKey::Digit(1)), NUM),
        &m,
        "\x1b[57400;129u",
    );
    // Modifier keys: press sets the key's own bit, release reports the
    // platform's state after the event.
    let e = named(NamedKey::LeftControl, 0);
    check(&e, &kitty(ALL | EVENTS), "\x1b[57442;5u");
    check(
        &with_kind(e.clone(), KeyEventKind::Release),
        &kitty(ALL | EVENTS),
        "\x1b[57442;1:3u",
    );
    // Both Controls held, one released: the platform still reports Ctrl.
    check(
        &with_kind(named(NamedKey::RightControl, C), KeyEventKind::Release),
        &kitty(ALL | EVENTS),
        "\x1b[57448;5:3u",
    );
    check(&named(NamedKey::CapsLock, CAPS), &m, "\x1b[57358;65u");
}

#[test]
fn associated_text() {
    let m = kitty(ALL | TEXT);
    // The specification's example: shift+a -> CSI 97 ; 2 ; 65 u.
    check(&ch('a', S, Some('A'), "A"), &m, "\x1b[97;2;65u");
    check(&ch('a', 0, None, "a"), &m, "\x1b[97;;97u");
    check(&ch('a', 0, None, "ab"), &m, "\x1b[97;;97:98u");
    check(&ch('e', 0, None, "é"), &m, "\x1b[101;;233u");
    // No text: no field.
    check(&ch('a', C, None, ""), &m, "\x1b[97;5u");
    // "The associated text must not contain control codes."
    check(&ch('a', C, None, "\x01"), &m, "\x1b[97;5u");
    check(&ch('a', 0, None, "a\x1b\u{85}b"), &m, "\x1b[97;;97:98u");
    // Release events carry no text.
    check(
        &with_kind(ch('a', 0, None, "a"), KeyEventKind::Release),
        &kitty(ALL | TEXT | EVENTS),
        "\x1b[97;1:3u",
    );
    check(
        &with_kind(ch('a', 0, None, "a"), KeyEventKind::Repeat),
        &kitty(ALL | TEXT | EVENTS),
        "\x1b[97;1:2;97u",
    );
    // With alternates and text together.
    check(
        &ch('a', S, Some('A'), "A"),
        &kitty(ALL | TEXT | ALTERNATES),
        "\x1b[97:65;2;65u",
    );
    // "Undefined if used without report all keys": ignored.
    check(&ch('a', 0, None, "a"), &kitty(TEXT), "a");
    check(
        &ch('a', C, None, ""),
        &kitty(TEXT | DISAMBIGUATE),
        "\x1b[97;5u",
    );
}

// Kitty "Legacy key event encoding": flags without disambiguate or
// all-keys (for example only event types) keep these legacy forms.
#[test]
fn kitty_legacy_functional_table() {
    let mut app = kitty(EVENTS);
    app.cursor_keys_application = true;
    let table = [
        (NamedKey::Insert, "\x1b[2~", "\x1b[2~"),
        (NamedKey::Delete, "\x1b[3~", "\x1b[3~"),
        (NamedKey::PageUp, "\x1b[5~", "\x1b[5~"),
        (NamedKey::PageDown, "\x1b[6~", "\x1b[6~"),
        (NamedKey::Up, "\x1b[A", "\x1bOA"),
        (NamedKey::Down, "\x1b[B", "\x1bOB"),
        (NamedKey::Right, "\x1b[C", "\x1bOC"),
        (NamedKey::Left, "\x1b[D", "\x1bOD"),
        (NamedKey::Home, "\x1b[H", "\x1bOH"),
        (NamedKey::End, "\x1b[F", "\x1bOF"),
        (NamedKey::F(1), "\x1bOP", "\x1bOP"),
        (NamedKey::F(2), "\x1bOQ", "\x1bOQ"),
        (NamedKey::F(3), "\x1bOR", "\x1bOR"),
        (NamedKey::F(4), "\x1bOS", "\x1bOS"),
        (NamedKey::F(5), "\x1b[15~", "\x1b[15~"),
        (NamedKey::F(6), "\x1b[17~", "\x1b[17~"),
        (NamedKey::F(7), "\x1b[18~", "\x1b[18~"),
        (NamedKey::F(8), "\x1b[19~", "\x1b[19~"),
        (NamedKey::F(9), "\x1b[20~", "\x1b[20~"),
        (NamedKey::F(10), "\x1b[21~", "\x1b[21~"),
        (NamedKey::F(11), "\x1b[23~", "\x1b[23~"),
        (NamedKey::F(12), "\x1b[24~", "\x1b[24~"),
        (NamedKey::Menu, "\x1b[29~", "\x1b[29~"),
    ];
    for (k, normal, application) in table {
        check(&named(k, 0), &kitty(EVENTS), normal);
        check(&named(k, 0), &app, application);
        // "lock keys are not encoded as the legacy mode has no encoding".
        check(&named(k, CAPS | NUM), &app, application);
    }
    // Modifiers use the kitty bit values, and F3 avoids CSI R (CPR).
    check(&named(NamedKey::Up, SUPER), &app, "\x1b[1;9A");
    check(&named(NamedKey::Up, HYPER | C), &app, "\x1b[1;21A");
    check(&named(NamedKey::F(3), S), &app, "\x1b[13;2~");
    check(&named(NamedKey::F(1), S), &app, "\x1b[1;2P");
    // Keys with no legacy encoding use CSI u (the kitty choice).
    check(&named(NamedKey::F(13), 0), &app, "\x1b[57376u");
    check(&named(NamedKey::MediaPlay, C), &app, "\x1b[57428;5u");
    check_none(&named(NamedKey::LeftShift, S), &app);
    // "All keypad keys are reported as their equivalent non-keypad keys."
    check(&named(NamedKey::Keypad(KeypadKey::Up), 0), &app, "\x1bOA");
    check(
        &named(NamedKey::Keypad(KeypadKey::Digit(7)), NUM),
        &app,
        "7",
    );
    check(&named(NamedKey::Keypad(KeypadKey::Enter), 0), &app, "\r");
    check(
        &named(NamedKey::Keypad(KeypadKey::Begin), 0),
        &app,
        "\x1b[E",
    );
}

// Kitty "C0 controls" table, under kitty legacy encoding.
#[test]
fn kitty_legacy_c0_table() {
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
                text: if mods & (C | A) == 0 {
                    " ".into()
                } else {
                    String::new()
                },
            };
            check(&e, &kitty(EVENTS), exp);
        }
        // Combinations outside the table use CSI u.
        let e = KeyEvent {
            key,
            mods: Modifiers(C | A | S),
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        };
        let code = match key {
            Key::Named(NamedKey::Enter) => 13,
            Key::Named(NamedKey::Escape) => 27,
            Key::Named(NamedKey::Backspace) => 127,
            Key::Named(NamedKey::Tab) => 9,
            _ => 32,
        };
        check(&e, &kitty(EVENTS), &format!("\x1b[{code};8u"));
    }
}

// Kitty "Legacy text keys", example encodings table, all seven columns.
#[test]
fn kitty_legacy_text_key_examples() {
    // (key, shifted, plain, shift, alt, ctrl, shift+alt, alt+ctrl, ctrl+shift)
    let rows = [
        (
            'i',
            'I',
            "i",
            "I",
            "\x1bi",
            "\x09",
            "\x1bI",
            "\x1b\x09",
            "\x1b[105;6u",
        ),
        (
            '3',
            '#',
            "3",
            "#",
            "\x1b3",
            "\x1b",
            "\x1b#",
            "\x1b\x1b",
            "\x1b[51;6u",
        ),
        (
            ';',
            ':',
            ";",
            ":",
            "\x1b;",
            ";",
            "\x1b:",
            "\x1b;",
            "\x1b[59;6u",
        ),
    ];
    let m = kitty(EVENTS);
    for (k, sh, plain, shift, alt, ctrl, shift_alt, alt_ctrl, ctrl_shift) in rows {
        let ks = k.to_string();
        let ss = sh.to_string();
        check(&ch(k, 0, Some(sh), &ks), &m, plain);
        check(&ch(k, S, Some(sh), &ss), &m, shift);
        check(&ch(k, A, Some(sh), &ks), &m, alt);
        check(&ch(k, C, Some(sh), ""), &m, ctrl);
        check(&ch(k, S | A, Some(sh), &ss), &m, shift_alt);
        check(&ch(k, A | C, Some(sh), ""), &m, alt_ctrl);
        check(&ch(k, C | S, Some(sh), ""), &m, ctrl_shift);
    }
    // "Any other combination of modifiers with these keys is output as the
    // appropriate CSI u escape code", and keys outside the legacy set too.
    check(&ch('i', SUPER, None, "i"), &m, "\x1b[105;9u");
    check(&ch('i', C | A | S, None, ""), &m, "\x1b[105;8u");
    check(&ch('é', A, None, "é"), &m, "\x1b[233;3u");
    // Locks are not modifiers for this choice.
    check(&ch('i', C | NUM, None, ""), &m, "\x09");
}

#[test]
fn flag_bits_above_the_defined_set_are_ignored() {
    // 0b100000 and above are not defined: flags 32 behave as 0 (xterm legacy).
    check(&ch('a', C | S, Some('A'), ""), &kitty(32), "\x01");
    check(
        &ch('a', C, None, ""),
        &kitty(32 | DISAMBIGUATE),
        "\x1b[97;5u",
    );
}
