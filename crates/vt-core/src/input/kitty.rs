//! Kitty keyboard protocol encoder (sw.kovidgoyal.net/kitty/keyboard-protocol,
//! the protocol document only).
//!
//! Section names below are the specification's headings. Where the document
//! is silent or ambiguous, the choice is stated at the place it is made.

use super::legacy::{
    ALT, C0Key, CTRL, Form, HYPER, META, NON_LOCK, SHIFT, SUPER, ctrl_byte, keypad_char,
    legacy_form, shifted_char, write_c0_key, write_form,
};
use super::write::{csi, is_control, num, text_without_controls, utf8};
use super::{InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, KittyKeyboardFlags, NamedKey};

/// How a functional key is written once it is an escape code
/// ("Functional key definitions" table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KForm {
    /// `CSI code ; mods u`.
    U(u32),
    /// `CSI code ; mods ~`.
    Tilde(u32),
    /// `CSI 1 ; mods x`, the 1 omitted when nothing follows.
    Letter(u8),
}

/// "Functional key definitions". Where the table offers two forms ("1 H or
/// 7 ~", "1 P or 11 ~", "1 E or 57427 ~") the first, which matches the legacy
/// encoding, is used. F3 is `13 ~` only: "CSI R conflicts with the Cursor
/// Position Report, so it was removed".
fn kitty_form(key: NamedKey) -> Option<KForm> {
    use KForm::{Letter, Tilde, U};
    use KeypadKey as K;
    use NamedKey as N;
    Some(match key {
        N::Escape => U(27),
        N::Enter => U(13),
        N::Tab => U(9),
        N::Backspace => U(127),
        N::Insert => Tilde(2),
        N::Delete => Tilde(3),
        N::Left => Letter(b'D'),
        N::Right => Letter(b'C'),
        N::Up => Letter(b'A'),
        N::Down => Letter(b'B'),
        N::PageUp => Tilde(5),
        N::PageDown => Tilde(6),
        N::Home => Letter(b'H'),
        N::End => Letter(b'F'),
        N::CapsLock => U(57358),
        N::ScrollLock => U(57359),
        N::NumLock => U(57360),
        N::PrintScreen => U(57361),
        N::Pause => U(57362),
        N::Menu => U(57363),
        N::F(1) => Letter(b'P'),
        N::F(2) => Letter(b'Q'),
        N::F(3) => Tilde(13),
        N::F(4) => Letter(b'S'),
        N::F(n @ 5..=12) => Tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        N::F(n @ 13..=35) => U(57376 + u32::from(n - 13)),
        N::F(_) => return None,
        N::Keypad(kp) => match kp {
            K::Digit(d @ 0..=9) => U(57399 + u32::from(d)),
            K::Digit(_) => return None,
            K::Decimal => U(57409),
            K::Divide => U(57410),
            K::Multiply => U(57411),
            K::Subtract => U(57412),
            K::Add => U(57413),
            K::Enter => U(57414),
            K::Equal => U(57415),
            K::Separator => U(57416),
            K::Left => U(57417),
            K::Right => U(57418),
            K::Up => U(57419),
            K::Down => U(57420),
            K::PageUp => U(57421),
            K::PageDown => U(57422),
            K::Home => U(57423),
            K::End => U(57424),
            K::Insert => U(57425),
            K::Delete => U(57426),
            K::Begin => Letter(b'E'),
        },
        N::MediaPlay => U(57428),
        N::MediaPause => U(57429),
        N::MediaPlayPause => U(57430),
        N::MediaReverse => U(57431),
        N::MediaStop => U(57432),
        N::MediaFastForward => U(57433),
        N::MediaRewind => U(57434),
        N::MediaTrackNext => U(57435),
        N::MediaTrackPrevious => U(57436),
        N::MediaRecord => U(57437),
        N::LowerVolume => U(57438),
        N::RaiseVolume => U(57439),
        N::MuteVolume => U(57440),
        N::LeftShift => U(57441),
        N::LeftControl => U(57442),
        N::LeftAlt => U(57443),
        N::LeftSuper => U(57444),
        N::LeftHyper => U(57445),
        N::LeftMeta => U(57446),
        N::RightShift => U(57447),
        N::RightControl => U(57448),
        N::RightAlt => U(57449),
        N::RightSuper => U(57450),
        N::RightHyper => U(57451),
        N::RightMeta => U(57452),
        N::IsoLevel3Shift => U(57453),
        N::IsoLevel5Shift => U(57454),
    })
}

/// Modifier keys, reported only with "Report all keys as escape codes"
/// ("events for pressing modifier keys are reported"), and the bit each one
/// sets. Caps Lock and Num Lock count as modifier keys (they are modifiers
/// in "Modifiers"); their lock bit is taken from the platform as is.
fn modifier_key_bit(key: NamedKey) -> Option<u8> {
    use NamedKey as N;
    Some(match key {
        N::LeftShift | N::RightShift => SHIFT,
        N::LeftControl | N::RightControl => CTRL,
        N::LeftAlt | N::RightAlt => ALT,
        N::LeftSuper | N::RightSuper => SUPER,
        N::LeftHyper | N::RightHyper => HYPER,
        N::LeftMeta | N::RightMeta => META,
        N::CapsLock | N::NumLock | N::IsoLevel3Shift | N::IsoLevel5Shift => 0,
        _ => return None,
    })
}

/// "Legacy text keys": the keys `a-z 0-9 \` - = [ ] \ ; ' , . /`.
fn in_legacy_text_set(c: char) -> bool {
    c.is_ascii_lowercase()
        || c.is_ascii_digit()
        || matches!(
            c,
            '`' | '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/'
        )
}

/// The seven modifier columns of the "C0 controls" table.
fn in_c0_table(m: u8) -> bool {
    matches!(
        m,
        0 | CTRL | ALT | SHIFT | 0x05 /* ctrl+shift */ | 0x03 /* alt+shift */ | 0x06 /* ctrl+alt */
    )
}

struct Encoder<'a> {
    ev: &'a KeyEvent,
    modes: &'a InputModes,
    /// 0b1000 "Report all keys as escape codes".
    all: bool,
    /// 0b1 "Disambiguate escape codes" (implied by `all`: "this enhancement
    /// implies all keys are automatically disambiguated").
    disambiguate: bool,
    /// 0b100 "Report alternate keys".
    alternates: bool,
    /// 0b10000 "Report associated text": "undefined if used without Report
    /// all keys as escape codes", so ignored without it.
    text: bool,
    /// Event-type sub-field (0b10 "Report event types"): 2 repeat, 3 release;
    /// `None` for press, which is the default and is omitted.
    event: Option<u8>,
    release: bool,
}

/// Kitty entry point; `flags` is non-zero and within the defined bits.
pub(crate) fn encode(ev: &KeyEvent, modes: &InputModes, flags: u8, out: &mut Vec<u8>) -> bool {
    let has = |f: KittyKeyboardFlags| flags & f.0 != 0;
    let events = has(KittyKeyboardFlags::REPORT_EVENT_TYPES);
    let all = has(KittyKeyboardFlags::REPORT_ALL_KEYS);
    let event = match ev.kind {
        KeyEventKind::Press => None,
        // "Normally only key press events are reported and key repeat events
        // are treated as key press events."
        KeyEventKind::Repeat => events.then_some(2),
        KeyEventKind::Release if events => Some(3),
        KeyEventKind::Release => return false,
    };
    let enc = Encoder {
        ev,
        modes,
        all,
        disambiguate: all || has(KittyKeyboardFlags::DISAMBIGUATE),
        alternates: has(KittyKeyboardFlags::REPORT_ALTERNATE_KEYS),
        text: all && has(KittyKeyboardFlags::REPORT_TEXT),
        event,
        release: ev.kind == KeyEventKind::Release,
    };
    match ev.key {
        Key::Char(c) => enc.char_key(c, &ev.text, out),
        Key::Named(k) => enc.named(k, out),
    }
}

impl Encoder<'_> {
    /// A key that produces text. `text` is what an unmodified press sends.
    fn char_key(&self, c: char, text: &str, out: &mut Vec<u8>) -> bool {
        // "the codepoint used is always the lower-case (or more technically,
        // un-shifted) version of the key ... It must not be CSI 65".
        let c = c.to_ascii_lowercase();
        let mods = self.ev.mods.0;
        if self.all {
            return self.csi_u(u32::from(c), Some(c), mods, true, out);
        }
        // "the Lock modifiers are not reported for text producing keys".
        let m = mods & NON_LOCK;
        if m & !SHIFT == 0 {
            // Plain text. "Key events that result in text are reported as
            // plain UTF-8 text, so events are not supported for them": no
            // release, and repeat is the text again. A key with no text (a
            // dead key, or one an input method consumed) sends nothing.
            return !self.release && text_without_controls(out, text);
        }
        if !self.disambiguate {
            // "Legacy key event encoding" / "Legacy text keys": these
            // combinations keep their legacy bytes, which have no release.
            let (shift, alt, ctrl) = (m & SHIFT != 0, m & ALT != 0, m & CTRL != 0);
            if c == ' ' && in_c0_table(m) {
                if self.release {
                    return false;
                }
                write_c0_key(C0Key::Space, shift, alt, ctrl, self.modes, out);
                return true;
            }
            if in_legacy_text_set(c) && matches!(m, ALT | CTRL | 0x03 | 0x06) {
                if self.release {
                    return false;
                }
                if alt {
                    out.push(super::write::ESC);
                }
                if ctrl {
                    match ctrl_byte(c) {
                        Some(b) => out.push(b),
                        None => utf8(out, c),
                    }
                } else if shift {
                    utf8(out, shifted_char(self.ev.shifted, c));
                } else {
                    utf8(out, c);
                }
                return true;
            }
            // "Any other combination of modifiers with these keys is output
            // as the appropriate CSI u escape code."
        }
        self.csi_u(u32::from(c), Some(c), m, false, out)
    }

    fn named(&self, key: NamedKey, out: &mut Vec<u8>) -> bool {
        let mods = self.ev.mods.0;
        let m = mods & NON_LOCK;
        let c0 = match key {
            NamedKey::Enter => Some((C0Key::Enter, 13)),
            NamedKey::Tab => Some((C0Key::Tab, 9)),
            NamedKey::Backspace => Some((C0Key::Backspace, 127)),
            NamedKey::Escape => Some((C0Key::Escape, 27)),
            _ => None,
        };
        if let Some((k, code)) = c0 {
            return self.c0_key(k, code, out);
        }
        if let Some(bit) = modifier_key_bit(key) {
            if !self.all {
                return false;
            }
            // "When the key event is related to an actual modifier key, the
            // corresponding modifier's bit must be set to the modifier state
            // including the effect for the current event." A press certainly
            // sets the bit; on release only the platform knows whether the
            // other key of the pair is still down, so its state is used.
            let mods = if self.release { mods } else { mods | bit };
            return self.functional(kitty_form(key), mods, out);
        }
        if let NamedKey::Keypad(kp) = key {
            return self.keypad(kp, out);
        }
        if self.disambiguate {
            // "all key events that do not generate text are represented in
            // one of the following two forms: CSI number; modifier u /
            // CSI 1; modifier [~ABCDEFHPQS]": never SS3.
            return self.functional(kitty_form(key), mods, out);
        }
        // The Kitty "Legacy functional encoding" table stops at F12 (plus
        // Menu); F13 and above are CSI u keys, not xterm's VT220 CSI 25 ~ ...
        let legacy = match key {
            NamedKey::F(13..) => None,
            _ => legacy_form(key),
        };
        match legacy {
            // "Legacy functional keys": lock keys "are not encoded as the
            // legacy mode has no encoding for them"; modifiers use the Kitty
            // bit values. F3 with a parameter cannot be CSI 1;m R (CPR), so it
            // uses its CSI 13 ~ form.
            Some(form) => {
                let form = match form {
                    Form::Pf(b'R') if m != 0 || self.event.is_some() => Form::Tilde(13),
                    f => f,
                };
                let app = self.modes.cursor_keys_application;
                write_form(form, 1 + u32::from(m), self.event, app, out);
                true
            }
            // No legacy encoding: "kitty chooses to encode these using CSI u
            // encoding even in legacy mode". A program that enabled any
            // Kitty flag understands CSI u, so this encoder does the same.
            None => self.functional(kitty_form(key), mods, out),
        }
    }

    /// Enter, Tab, Backspace and Escape.
    fn c0_key(&self, key: C0Key, code: u32, out: &mut Vec<u8>) -> bool {
        let mods = self.ev.mods.0;
        let m = mods & NON_LOCK;
        if self.all {
            return self.csi_u(code, None, mods, false, out);
        }
        let (shift, alt, ctrl) = (m & SHIFT != 0, m & ALT != 0, m & CTRL != 0);
        if self.disambiguate {
            if key == C0Key::Escape {
                return self.csi_u(code, None, mods, false, out);
            }
            // "The only exceptions are the Enter, Tab and Backspace keys
            // which still generate the same bytes as in legacy mode". Read
            // together with "report ... alt+key, ctrl+key ... using CSI u",
            // this applies to the unmodified keys; with a modifier they are
            // reported as CSI u.
            //
            // "The Enter, Tab and Backspace keys will not have release events
            // unless Report all keys as escape codes is also set".
            if self.release {
                return false;
            }
            if m == 0 {
                write_c0_key(key, false, false, false, self.modes, out);
                return true;
            }
            return self.csi_u(code, None, mods, false, out);
        }
        // "C0 controls" table under the legacy encoding.
        if in_c0_table(m) {
            if self.release {
                return false;
            }
            write_c0_key(key, shift, alt, ctrl, self.modes, out);
            return true;
        }
        self.csi_u(code, None, mods, false, out)
    }

    fn keypad(&self, kp: KeypadKey, out: &mut Vec<u8>) -> bool {
        let mods = self.ev.mods.0;
        let m = mods & NON_LOCK;
        if !self.disambiguate {
            // "All keypad keys are reported as their equivalent non-keypad
            // keys. To distinguish these, use the disambiguate flag."
            if let Some(c) = keypad_char(kp) {
                let mut buf = [0u8; 4];
                return self.char_key(c, c.encode_utf8(&mut buf), out);
            }
            let main = match kp {
                KeypadKey::Digit(_) => return false,
                KeypadKey::Enter => NamedKey::Enter,
                KeypadKey::Left => NamedKey::Left,
                KeypadKey::Right => NamedKey::Right,
                KeypadKey::Up => NamedKey::Up,
                KeypadKey::Down => NamedKey::Down,
                KeypadKey::PageUp => NamedKey::PageUp,
                KeypadKey::PageDown => NamedKey::PageDown,
                KeypadKey::Home => NamedKey::Home,
                KeypadKey::End => NamedKey::End,
                KeypadKey::Insert => NamedKey::Insert,
                KeypadKey::Delete => NamedKey::Delete,
                // No main-block equivalent: its legacy form, CSI E.
                _ => {
                    let app = self.modes.cursor_keys_application;
                    write_form(Form::Letter(b'E'), 1 + u32::from(m), self.event, app, out);
                    return true;
                }
            };
            return self.named(main, out);
        }
        if let Some(c) = keypad_char(kp) {
            // Text-producing keypad keys: plain text when unmodified, like
            // any text key; "all non text keypad keys will be reported as
            // separate keys with CSI u encoding".
            if !self.all {
                if m == 0 {
                    if self.release {
                        return false;
                    }
                    utf8(out, c);
                    return true;
                }
                return self.functional(kitty_form(NamedKey::Keypad(kp)), m, out);
            }
        }
        self.functional(kitty_form(NamedKey::Keypad(kp)), mods, out)
    }

    fn functional(&self, form: Option<KForm>, mods: u8, out: &mut Vec<u8>) -> bool {
        match form {
            Some(KForm::U(code)) => self.csi_u(code, None, mods, false, out),
            Some(KForm::Tilde(code)) => {
                csi(out);
                num(out, code);
                self.tail(mods, false, b'~', out);
                true
            }
            Some(KForm::Letter(f)) => {
                csi(out);
                // "The escape codes above of the form CSI 1 letter will omit
                // the 1 if there are no modifiers".
                if mods != 0 || self.event.is_some() {
                    out.push(b'1');
                }
                self.tail(mods, false, f, out);
                true
            }
            None => false,
        }
    }

    /// `CSI code[:shifted[:base]] [; mods[:event] [; text]] u`.
    fn csi_u(
        &self,
        code: u32,
        key: Option<char>,
        mods: u8,
        with_text: bool,
        out: &mut Vec<u8>,
    ) -> bool {
        csi(out);
        num(out, code);
        if let (true, Some(k)) = (self.alternates, key) {
            // "Key codes": "the shifted key must be present only if shift is
            // also present in the modifiers"; "If the terminal wants to send
            // only a base layout key but no shifted key, it must use an empty
            // sub-field". An alternate equal to the key adds nothing.
            let shifted = if mods & SHIFT != 0 {
                self.ev.shifted.filter(|&s| s != k)
            } else {
                None
            };
            let base = self.ev.base_layout.filter(|&b| b != k);
            if shifted.is_some() || base.is_some() {
                out.push(b':');
                if let Some(s) = shifted {
                    num(out, u32::from(s));
                }
                if let Some(b) = base {
                    out.push(b':');
                    num(out, u32::from(b));
                }
            }
        }
        self.tail(mods, with_text, b'u', out);
        true
    }

    /// `[; mods[:event] [; text]] final`.
    fn tail(&self, mods: u8, with_text: bool, fin: u8, out: &mut Vec<u8>) {
        // "Text as code points": only with "Report associated text", never on
        // release, and without control codes.
        let text = self.text && with_text && !self.release;
        let has_text = text && self.ev.text.chars().any(|c| !is_control(c));
        let has_mods = mods != 0 || self.event.is_some();
        if has_mods || has_text {
            out.push(b';');
        }
        if has_mods {
            // "Modifiers": "the modifier value is encoded as a decimal number
            // which is 1 + actual modifiers". "Event types": press is the
            // default and is omitted.
            num(out, 1 + u32::from(mods));
            if let Some(e) = self.event {
                out.push(b':');
                num(out, u32::from(e));
            }
        }
        if has_text {
            out.push(b';');
            let mut first = true;
            for c in self.ev.text.chars().filter(|&c| !is_control(c)) {
                if !first {
                    out.push(b':');
                }
                first = false;
                num(out, u32::from(c));
            }
        }
        out.push(fin);
    }
}
