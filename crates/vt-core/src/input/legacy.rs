//! Legacy xterm key encoding and xterm `modifyOtherKeys`.
//!
//! Sources (clean room, documents only):
//! - xterm ctlseqs, "PC-Style Function Keys": cursor keys under DECCKM, the
//!   keypad under DECKPAM/DECKPNM, F1..F12, and the modifier parameter codes
//!   2..16 appended before the final character.
//! - xterm ctlseqs, "VT220-Style Function Keys": F13..F20 and the keypad's
//!   application-mode digits (`SS3 p` .. `SS3 y`, `SS3 n`).
//! - xterm ctlseqs, "Non-Function Keys": Menu sends `CSI 29 ~`.
//! - xterm ctlseqs, "Alt and Meta Keys": `metaSendsEscape` (ESC prefix) and
//!   `modifyOtherKeys` (`CSI 27 ; mod ; code ~`).
//! - Kitty keyboard protocol, "Legacy ctrl mapping of ASCII keys" (a superset
//!   of VT100 User Guide table 3-5) and "C0 controls", which tabulate the same
//!   legacy behaviour precisely.

use super::write::{ESC, csi, num, ss3, text_without_controls, utf8};
use super::{InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};

pub(crate) const SHIFT: u8 = Modifiers::SHIFT.0;
pub(crate) const ALT: u8 = Modifiers::ALT.0;
pub(crate) const CTRL: u8 = Modifiers::CTRL.0;
pub(crate) const SUPER: u8 = Modifiers::SUPER.0;
pub(crate) const HYPER: u8 = Modifiers::HYPER.0;
pub(crate) const META: u8 = Modifiers::META.0;
/// Every modifier bit except the two locks.
pub(crate) const NON_LOCK: u8 = 0x3f;

/// The legacy escape-sequence shapes of functional keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// Cursor key: `CSI x`, `SS3 x` under DECCKM, `CSI 1 ; m x` with modifiers.
    Cursor(u8),
    /// F1..F4: `SS3 x`, `CSI 1 ; m x` with modifiers.
    Pf(u8),
    /// `CSI x`, `CSI 1 ; m x` with modifiers (keypad Begin, "5 (Begin)").
    Letter(u8),
    /// `CSI n ~`, `CSI n ; m ~`.
    Tilde(u16),
}

/// The legacy form of a functional key, if it has one.
pub(crate) fn legacy_form(key: NamedKey) -> Option<Form> {
    use KeypadKey as K;
    use NamedKey as N;
    Some(match key {
        // "PC-Style Function Keys": cursor keys; Home and End are cursor keys
        // too ("their mode is also controlled by the DECCKM").
        N::Up | N::Keypad(K::Up) => Form::Cursor(b'A'),
        N::Down | N::Keypad(K::Down) => Form::Cursor(b'B'),
        N::Right | N::Keypad(K::Right) => Form::Cursor(b'C'),
        N::Left | N::Keypad(K::Left) => Form::Cursor(b'D'),
        N::Home | N::Keypad(K::Home) => Form::Cursor(b'H'),
        N::End | N::Keypad(K::End) => Form::Cursor(b'F'),
        // "VT220-Style Function Keys", 6-key editing keypad.
        N::Insert | N::Keypad(K::Insert) => Form::Tilde(2),
        N::Delete | N::Keypad(K::Delete) => Form::Tilde(3),
        N::PageUp | N::Keypad(K::PageUp) => Form::Tilde(5),
        N::PageDown | N::Keypad(K::PageDown) => Form::Tilde(6),
        // "PC-Style Function Keys" keypad table: "5 (Begin)" sends CSI E.
        N::Keypad(K::Begin) => Form::Letter(b'E'),
        // "PC-Style Function Keys": F1..F4 are SS3 P..S, F5..F12 CSI n ~.
        N::F(n @ 1..=4) => Form::Pf(b'P' + n - 1),
        N::F(n @ 5..=12) => Form::Tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        // "VT220-Style Function Keys": F13..F20.
        N::F(n @ 13..=20) => Form::Tilde([25, 26, 28, 29, 31, 32, 33, 34][usize::from(n - 13)]),
        // "Non-Function Keys": Menu is CSI 29 ~ (the VT220 Do key, as F16).
        N::Menu => Form::Tilde(29),
        _ => return None,
    })
}

/// Writes a legacy functional-key form. `param` is the modifier parameter
/// (1 means none); `event` is a Kitty event-type sub-parameter. Either one
/// forces the parameterised CSI form ("the SS3 sent before F1 through F4 is
/// altered to CSI when sending a function key modifier as a parameter").
pub(crate) fn write_form(
    form: Form,
    param: u32,
    event: Option<u8>,
    app_cursor: bool,
    out: &mut Vec<u8>,
) {
    let plain = param <= 1 && event.is_none();
    let tail = |out: &mut Vec<u8>| {
        out.push(b';');
        num(out, param.max(1));
        if let Some(e) = event {
            out.push(b':');
            num(out, u32::from(e));
        }
    };
    match form {
        Form::Cursor(f) | Form::Pf(f) | Form::Letter(f) if plain => {
            let ss3_form = match form {
                Form::Cursor(_) => app_cursor,
                Form::Pf(_) => true,
                _ => false,
            };
            if ss3_form {
                ss3(out)
            } else {
                csi(out)
            }
            out.push(f);
        }
        Form::Cursor(f) | Form::Pf(f) | Form::Letter(f) => {
            csi(out);
            out.push(b'1');
            tail(out);
            out.push(f);
        }
        Form::Tilde(n) => {
            csi(out);
            num(out, u32::from(n));
            if !plain {
                tail(out);
            }
            out.push(b'~');
        }
    }
}

/// xterm's modifier parameter ("PC-Style Function Keys"): 1 + Shift (1) +
/// Alt (2) + Control (4) + Meta (8). Super, Hyper and Meta all take the one
/// Meta slot, since the table stops at 16; locks are not reported.
pub(crate) fn xterm_param(mods: Modifiers) -> u32 {
    let mut bits = mods.0 & (SHIFT | ALT | CTRL);
    if mods.0 & (SUPER | HYPER | META) != 0 {
        bits |= 8;
    }
    1 + u32::from(bits)
}

/// Kitty "Legacy ctrl mapping of ASCII keys": the C0 byte Ctrl turns a key
/// into. `None` means "left untouched by ctrl".
pub(crate) fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        ' ' | '2' | '@' => 0,
        // `c` is within 'a'..='z', so the subtraction stays in 1..=26.
        'a'..='z' => c as u8 - b'a' + 1,
        '3' | '[' => 27,
        '4' | '\\' => 28,
        '5' | ']' => 29,
        '6' | '^' | '~' => 30,
        '7' | '/' | '_' => 31,
        '8' | '?' => 127,
        _ => return None,
    })
}

/// The keys with special C0 encodings (Kitty "C0 controls" table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum C0Key {
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
}

/// Writes a C0 key in its legacy form. The Kitty "C0 controls" table gives
/// seven modifier columns; this is the rule that produces all of them (and
/// that xterm follows): Alt prefixes ESC; Shift turns Tab into CBT (`CSI Z`);
/// Ctrl swaps Backspace between DEL and BS and turns Space into NUL; Enter
/// sends CR, or CR LF under LNM (ECMA-48 8.3.82 / DEC STD 070).
pub(crate) fn write_c0_key(
    key: C0Key,
    shift: bool,
    alt: bool,
    ctrl: bool,
    modes: &InputModes,
    out: &mut Vec<u8>,
) {
    if alt {
        out.push(ESC);
    }
    match key {
        C0Key::Enter => {
            out.push(b'\r');
            if modes.newline {
                out.push(b'\n');
            }
        }
        C0Key::Tab if shift => {
            csi(out);
            out.push(b'Z');
        }
        C0Key::Tab => out.push(b'\t'),
        C0Key::Backspace => {
            // DECBKM (mode 67) set: Backarrow sends BS. Reset: DEL, unless the
            // configuration chose BS. Ctrl sends the other one.
            let del = !modes.backarrow_sends_bs && modes.backspace_sends_del;
            out.push(if del != ctrl { 0x7f } else { 0x08 });
        }
        C0Key::Escape => out.push(ESC),
        C0Key::Space => out.push(if ctrl { 0 } else { b' ' }),
    }
}

/// Where the bytes of an unmodified text key come from.
pub(crate) enum Plain<'a> {
    /// The platform's text (filtered of control characters).
    Text(&'a str),
    /// A fixed character (keypad keys).
    Char(char),
}

impl Plain<'_> {
    fn write(&self, out: &mut Vec<u8>) -> bool {
        match *self {
            Plain::Text(t) => text_without_controls(out, t),
            Plain::Char(c) => {
                utf8(out, c);
                true
            }
        }
    }
}

/// The shifted form of `c` when the platform did not say: ASCII upper case.
pub(crate) fn shifted_char(shifted: Option<char>, c: char) -> char {
    shifted.unwrap_or_else(|| c.to_ascii_uppercase())
}

/// Kitty "Legacy text keys" algorithm, which is also xterm's with
/// `metaSendsEscape`: (1) Alt sends ESC first; (2) Ctrl maps the key through
/// the Ctrl table, or leaves it untouched; (3) otherwise Shift sends the
/// shifted key; (4) otherwise the key itself.
pub(crate) fn write_text_key(
    c: char,
    shifted: Option<char>,
    shift: bool,
    alt: bool,
    ctrl: bool,
    out: &mut Vec<u8>,
) {
    if alt {
        out.push(ESC);
    }
    if ctrl {
        match ctrl_byte(c) {
            Some(b) => out.push(b),
            None => utf8(out, c),
        }
    } else if shift {
        utf8(out, shifted_char(shifted, c));
    } else {
        utf8(out, c);
    }
}

/// Legacy encoding entry point (Kitty flags zero).
pub(crate) fn encode(event: &KeyEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    // Legacy encodings have no release events (Kitty "Legacy key event
    // encoding": "only key press and repeat events are sent").
    if event.kind == KeyEventKind::Release {
        return false;
    }
    if modes.modify_other_keys > 0 && modify_other_keys(event, modes, out) {
        return true;
    }
    match event.key {
        Key::Char(c) => char_key(
            c,
            event.shifted,
            Plain::Text(&event.text),
            event.mods,
            modes,
            out,
        ),
        Key::Named(k) => named_key(k, event.mods, modes, out),
    }
}

fn alt_prefix(mods: Modifiers, modes: &InputModes) -> bool {
    // "Alt and Meta Keys": metaSendsEscape. Without it the Alt bit is ignored
    // (the 8-bit "shift by 128" form is not produced: in UTF-8 it would
    // send a different character).
    mods.0 & (ALT | META) != 0 && modes.alt_sends_escape
}

fn char_key(
    c: char,
    shifted: Option<char>,
    plain: Plain<'_>,
    mods: Modifiers,
    modes: &InputModes,
    out: &mut Vec<u8>,
) -> bool {
    let alt = alt_prefix(mods, modes);
    let ctrl = mods.contains(Modifiers::CTRL);
    let shift = mods.contains(Modifiers::SHIFT);
    if !alt && !ctrl {
        // Plain and Shift: the platform's text. Super and Hyper have no
        // legacy encoding and are ignored.
        return plain.write(out);
    }
    if c == ' ' {
        write_c0_key(C0Key::Space, shift, alt, ctrl, modes, out);
    } else {
        write_text_key(c, shifted, shift, alt, ctrl, out);
    }
    true
}

fn named_key(key: NamedKey, mods: Modifiers, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    let c0 = match key {
        NamedKey::Enter => Some(C0Key::Enter),
        NamedKey::Tab => Some(C0Key::Tab),
        NamedKey::Backspace => Some(C0Key::Backspace),
        NamedKey::Escape => Some(C0Key::Escape),
        _ => None,
    };
    if let Some(k) = c0 {
        let shift = mods.contains(Modifiers::SHIFT);
        let ctrl = mods.contains(Modifiers::CTRL);
        write_c0_key(k, shift, alt_prefix(mods, modes), ctrl, modes, out);
        return true;
    }
    if let NamedKey::Keypad(kp) = key
        && let Some(done) = keypad_key(kp, mods, modes, out)
    {
        return done;
    }
    match legacy_form(key) {
        Some(form) => {
            write_form(
                form,
                xterm_param(mods),
                None,
                modes.cursor_keys_application,
                out,
            );
            true
        }
        // F21..F35, media, lock, modifier keys, Pause, PrintScreen and
        // ScrollLock have no documented xterm encoding. The Kitty
        // specification ("Legacy functional keys") lets a terminal ignore
        // such keys in legacy mode; this encoder does.
        None => false,
    }
}

/// The character a text-producing keypad key sends in numeric mode
/// ("PC-Style Function Keys" keypad table, "Numeric" column).
pub(crate) fn keypad_char(kp: KeypadKey) -> Option<char> {
    Some(match kp {
        KeypadKey::Digit(d @ 0..=9) => char::from(b'0' + d),
        KeypadKey::Decimal => '.',
        KeypadKey::Divide => '/',
        KeypadKey::Multiply => '*',
        KeypadKey::Subtract => '-',
        KeypadKey::Add => '+',
        KeypadKey::Equal => '=',
        KeypadKey::Separator => ',',
        _ => return None,
    })
}

/// Application-mode final byte after SS3 ("VT220-Style Function Keys"
/// keypad table; Enter from "PC-Style Function Keys").
fn keypad_app_final(kp: KeypadKey) -> Option<u8> {
    Some(match kp {
        KeypadKey::Digit(d @ 0..=9) => b'p' + d,
        KeypadKey::Decimal => b'n',
        KeypadKey::Divide => b'o',
        KeypadKey::Multiply => b'j',
        KeypadKey::Subtract => b'm',
        KeypadKey::Add => b'k',
        KeypadKey::Separator => b'l',
        KeypadKey::Equal => b'X',
        KeypadKey::Enter => b'M',
        _ => return None,
    })
}

/// Keypad keys that differ from the main keys. `None` means "encode like the
/// main key with the same function" (navigation keys, via [`legacy_form`]).
fn keypad_key(
    kp: KeypadKey,
    mods: Modifiers,
    modes: &InputModes,
    out: &mut Vec<u8>,
) -> Option<bool> {
    let modified = mods.0 & NON_LOCK != 0;
    // "Use the NumLock key to override the application mode": with Num Lock
    // on, the keys it changes (digits and the decimal point) are numeric.
    let numlock_override = mods.contains(Modifiers::NUM_LOCK)
        && matches!(kp, KeypadKey::Digit(_) | KeypadKey::Decimal);
    if modes.keypad_application
        && !modified
        && !numlock_override
        && let Some(f) = keypad_app_final(kp)
    {
        ss3(out);
        out.push(f);
        return Some(true);
    }
    if kp == KeypadKey::Enter {
        let shift = mods.contains(Modifiers::SHIFT);
        let ctrl = mods.contains(Modifiers::CTRL);
        write_c0_key(
            C0Key::Enter,
            shift,
            alt_prefix(mods, modes),
            ctrl,
            modes,
            out,
        );
        return Some(true);
    }
    match (kp, keypad_char(kp)) {
        (_, Some(c)) => Some(char_key(c, None, Plain::Char(c), mods, modes, out)),
        (KeypadKey::Digit(_), None) => Some(false),
        _ => None,
    }
}

/// xterm `modifyOtherKeys` ("Alt and Meta Keys"). Returns false when the
/// event keeps its legacy encoding.
///
/// The "other" keys are the ordinary character keys plus Tab, Enter and
/// Backspace, whose X keysyms map to the characters 9, 13 and 8. Escape and
/// the cursor, function and keypad keys keep their own encodings.
///
/// - Level 1: "the usual shift- and control-modifiers work as expected, but
///   other modifiers (such as alt- and meta-modifiers) cause ordinary keys to
///   be encoded". Ctrl on a key it does not change (Ctrl+1, Ctrl+;, Ctrl+Tab,
///   Ctrl+Enter) would otherwise be lost, so it is encoded as well.
/// - Level 2: "all of the modifiers apply", except Shift alone on a key that
///   produces text, which sends that text (the shifted character already
///   carries the Shift). ctlseqs' example Shift+Tab is encoded.
/// - Levels above 2 behave as 2 (spec section 9 defines 1 and 2 only).
///
/// The code is the character the key produces with Shift applied (X11
/// `LookupString` semantics), not the Kitty unshifted code.
fn modify_other_keys(event: &KeyEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    let m = event.mods.0 & NON_LOCK;
    if m == 0 {
        return false;
    }
    let shift = m & SHIFT != 0;
    let (code, ctrl_changes_key, produces_text) = match event.key {
        Key::Char(c) => {
            let code = if shift {
                shifted_char(event.shifted, c)
            } else {
                c
            };
            let text = event.text.chars().any(|t| !super::write::is_control(t));
            (u32::from(code), ctrl_byte(c).is_some(), text)
        }
        Key::Named(NamedKey::Tab) => (9, false, false),
        Key::Named(NamedKey::Enter) => (13, false, false),
        Key::Named(NamedKey::Backspace) => (8, true, false),
        Key::Named(_) => return false,
    };
    let other = m & (ALT | SUPER | HYPER | META) != 0;
    let ctrl = m & CTRL != 0;
    let encode = if modes.modify_other_keys == 1 {
        other || (ctrl && !ctrl_changes_key)
    } else {
        !(m == SHIFT && produces_text)
    };
    if !encode {
        return false;
    }
    csi(out);
    out.extend_from_slice(b"27;");
    num(out, xterm_param(event.mods));
    out.push(b';');
    num(out, code);
    out.push(b'~');
    true
}
