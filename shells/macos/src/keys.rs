//! macOS keys: virtual key codes, modifier flags, and the core's key
//! events (renderer spec section 9.1). Pure code.
//!
//! - A key's position comes from its virtual key code (`NSEvent.keyCode`,
//!   the `kVK_*` values of HIToolbox's `Events.h`), which names a key by
//!   where it is on an ANSI, ISO or JIS keyboard, whatever the layout.
//! - Its logical key is the character the layout gives without modifiers
//!   (`charactersByApplyingModifiers:` with none), lower-cased; the
//!   "shifted key" is the one with Shift alone.
//! - Modifiers: Shift, Control, Option as Alt, Command as Super, Caps Lock.
//!   Command is the shortcut modifier of the menu; a Command key the menu
//!   does not take reaches the terminal as Super, with no text.
//! - Option is as it is by default on macOS: it types the layout's other
//!   characters (Option+e starts an accent, Option+f types "ƒ"). When it
//!   produced text, the key carries that text and no Alt, so the program
//!   receives the character and not Escape and a letter. When Option
//!   produces no text (Option+Left, Option with a function key, or a layout
//!   with nothing on that key), Alt stays and the key is encoded with it.
//! - `window.option_as_meta` makes the left, the right or both Option keys
//!   Meta instead: a key pressed with such an Option key skips the text
//!   system (no accent, no layout character) and reaches the terminal as
//!   the key without Option, with Alt, which the core encodes as Escape
//!   and the key. The side is told by the device-dependent flag bits;
//!   with both keys held, either side that is Meta makes the key Meta.

use crabitty_config::model::OptionAsMeta;
use crabitty_core::input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};
use crabitty_core::{KeyInput, PhysicalKey};

/// `NSEventModifierFlags` (AppKit `NSEvent.h`), device-independent part.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod flag {
    /// Caps Lock is on.
    pub(crate) const CAPS_LOCK: u64 = 1 << 16;
    /// Shift is held.
    pub(crate) const SHIFT: u64 = 1 << 17;
    /// Control is held.
    pub(crate) const CONTROL: u64 = 1 << 18;
    /// Option is held.
    pub(crate) const OPTION: u64 = 1 << 19;
    /// Command is held.
    pub(crate) const COMMAND: u64 = 1 << 20;
    /// The key is on the numeric keypad (or an arrow key).
    pub(crate) const NUMERIC_PAD: u64 = 1 << 21;
    /// The Fn key is held (or a function key was pressed).
    pub(crate) const FUNCTION: u64 = 1 << 23;
    /// The device-dependent bits of the same word (IOKit's
    /// `NX_DEVICE*KEYMASK`, `IOLLEvent.h`), one per side of each modifier.
    pub(crate) const LEFT_CONTROL: u64 = 0x0001;
    pub(crate) const LEFT_SHIFT: u64 = 0x0002;
    pub(crate) const RIGHT_SHIFT: u64 = 0x0004;
    pub(crate) const LEFT_COMMAND: u64 = 0x0008;
    pub(crate) const RIGHT_COMMAND: u64 = 0x0010;
    pub(crate) const LEFT_OPTION: u64 = 0x0020;
    pub(crate) const RIGHT_OPTION: u64 = 0x0040;
    pub(crate) const RIGHT_CONTROL: u64 = 0x2000;
}

/// Virtual key codes (`kVK_*`, HIToolbox `Events.h`) the shell names.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod vk {
    pub(crate) const RETURN: u16 = 0x24;
    pub(crate) const SPACE: u16 = 0x31;
    pub(crate) const DELETE: u16 = 0x33;
    pub(crate) const ESCAPE: u16 = 0x35;
    pub(crate) const RIGHT_COMMAND: u16 = 0x36;
    pub(crate) const COMMAND: u16 = 0x37;
    pub(crate) const SHIFT: u16 = 0x38;
    pub(crate) const CAPS_LOCK: u16 = 0x39;
    pub(crate) const OPTION: u16 = 0x3A;
    pub(crate) const CONTROL: u16 = 0x3B;
    pub(crate) const RIGHT_SHIFT: u16 = 0x3C;
    pub(crate) const RIGHT_OPTION: u16 = 0x3D;
    pub(crate) const RIGHT_CONTROL: u16 = 0x3E;
    pub(crate) const FUNCTION: u16 = 0x3F;
    pub(crate) const LEFT_ARROW: u16 = 0x7B;
    pub(crate) const UP_ARROW: u16 = 0x7E;
}

/// The physical key of a virtual key code. `None` for codes no keyboard
/// sends.
pub(crate) fn physical(code: u16) -> Option<PhysicalKey> {
    use PhysicalKey as P;
    Some(match code {
        0x00 => P::KeyA,
        0x01 => P::KeyS,
        0x02 => P::KeyD,
        0x03 => P::KeyF,
        0x04 => P::KeyH,
        0x05 => P::KeyG,
        0x06 => P::KeyZ,
        0x07 => P::KeyX,
        0x08 => P::KeyC,
        0x09 => P::KeyV,
        // kVK_ISO_Section: the key left of 1 on ISO keyboards (W3C maps
        // it to IntlBackslash).
        0x0A => P::IntlBackslash,
        0x0B => P::KeyB,
        0x0C => P::KeyQ,
        0x0D => P::KeyW,
        0x0E => P::KeyE,
        0x0F => P::KeyR,
        0x10 => P::KeyY,
        0x11 => P::KeyT,
        0x12 => P::Digit1,
        0x13 => P::Digit2,
        0x14 => P::Digit3,
        0x15 => P::Digit4,
        0x16 => P::Digit6,
        0x17 => P::Digit5,
        0x18 => P::Equal,
        0x19 => P::Digit9,
        0x1A => P::Digit7,
        0x1B => P::Minus,
        0x1C => P::Digit8,
        0x1D => P::Digit0,
        0x1E => P::BracketRight,
        0x1F => P::KeyO,
        0x20 => P::KeyU,
        0x21 => P::BracketLeft,
        0x22 => P::KeyI,
        0x23 => P::KeyP,
        0x24 => P::Enter,
        0x25 => P::KeyL,
        0x26 => P::KeyJ,
        0x27 => P::Quote,
        0x28 => P::KeyK,
        0x29 => P::Semicolon,
        0x2A => P::Backslash,
        0x2B => P::Comma,
        0x2C => P::Slash,
        0x2D => P::KeyN,
        0x2E => P::KeyM,
        0x2F => P::Period,
        0x30 => P::Tab,
        0x31 => P::Space,
        0x32 => P::Backquote,
        0x33 => P::Backspace,
        0x35 => P::Escape,
        0x36 => P::MetaRight,
        0x37 => P::MetaLeft,
        0x38 => P::ShiftLeft,
        0x39 => P::CapsLock,
        0x3A => P::AltLeft,
        0x3B => P::ControlLeft,
        0x3C => P::ShiftRight,
        0x3D => P::AltRight,
        0x3E => P::ControlRight,
        0x3F => P::Fn,
        0x40 => P::F17,
        0x41 => P::NumpadDecimal,
        0x43 => P::NumpadMultiply,
        0x45 => P::NumpadAdd,
        // kVK_ANSI_KeypadClear sits where Num Lock is (W3C).
        0x47 => P::NumLock,
        0x48 => P::AudioVolumeUp,
        0x49 => P::AudioVolumeDown,
        0x4A => P::AudioVolumeMute,
        0x4B => P::NumpadDivide,
        0x4C => P::NumpadEnter,
        0x4E => P::NumpadSubtract,
        0x4F => P::F18,
        0x50 => P::F19,
        0x51 => P::NumpadEqual,
        0x52 => P::Numpad0,
        0x53 => P::Numpad1,
        0x54 => P::Numpad2,
        0x55 => P::Numpad3,
        0x56 => P::Numpad4,
        0x57 => P::Numpad5,
        0x58 => P::Numpad6,
        0x59 => P::Numpad7,
        0x5A => P::F20,
        0x5B => P::Numpad8,
        0x5C => P::Numpad9,
        0x5D => P::IntlYen,
        0x5E => P::IntlRo,
        0x5F => P::NumpadComma,
        0x60 => P::F5,
        0x61 => P::F6,
        0x62 => P::F7,
        0x63 => P::F3,
        0x64 => P::F8,
        0x65 => P::F9,
        // kVK_JIS_Eisu and kVK_JIS_Kana (W3C: Lang2 and Lang1).
        0x66 => P::Lang2,
        0x67 => P::F11,
        0x68 => P::Lang1,
        0x69 => P::F13,
        0x6A => P::F16,
        0x6B => P::F14,
        0x6D => P::F10,
        0x6E => P::ContextMenu,
        0x6F => P::F12,
        0x71 => P::F15,
        // kVK_Help sits where Insert is on a PC keyboard (W3C).
        0x72 => P::Insert,
        0x73 => P::Home,
        0x74 => P::PageUp,
        0x75 => P::Delete,
        0x76 => P::F4,
        0x77 => P::End,
        0x78 => P::F2,
        0x79 => P::PageDown,
        0x7A => P::F1,
        0x7B => P::ArrowLeft,
        0x7C => P::ArrowRight,
        0x7D => P::ArrowDown,
        0x7E => P::ArrowUp,
        _ => return None,
    })
}

/// The functional key a physical key is, if any (writing-system keys and
/// the space bar are characters).
pub(crate) fn named(key: PhysicalKey) -> Option<NamedKey> {
    use KeypadKey as K;
    use NamedKey as N;
    use PhysicalKey as P;
    Some(match key {
        P::Enter => N::Enter,
        P::Tab => N::Tab,
        P::Backspace => N::Backspace,
        P::Escape => N::Escape,
        P::Delete => N::Delete,
        P::Insert => N::Insert,
        P::Home => N::Home,
        P::End => N::End,
        P::PageUp => N::PageUp,
        P::PageDown => N::PageDown,
        P::ArrowLeft => N::Left,
        P::ArrowRight => N::Right,
        P::ArrowUp => N::Up,
        P::ArrowDown => N::Down,
        P::CapsLock => N::CapsLock,
        P::NumLock => N::NumLock,
        P::ContextMenu => N::Menu,
        P::ShiftLeft => N::LeftShift,
        P::ShiftRight => N::RightShift,
        P::ControlLeft => N::LeftControl,
        P::ControlRight => N::RightControl,
        P::AltLeft => N::LeftAlt,
        P::AltRight => N::RightAlt,
        P::MetaLeft => N::LeftSuper,
        P::MetaRight => N::RightSuper,
        P::F1 => N::F(1),
        P::F2 => N::F(2),
        P::F3 => N::F(3),
        P::F4 => N::F(4),
        P::F5 => N::F(5),
        P::F6 => N::F(6),
        P::F7 => N::F(7),
        P::F8 => N::F(8),
        P::F9 => N::F(9),
        P::F10 => N::F(10),
        P::F11 => N::F(11),
        P::F12 => N::F(12),
        P::F13 => N::F(13),
        P::F14 => N::F(14),
        P::F15 => N::F(15),
        P::F16 => N::F(16),
        P::F17 => N::F(17),
        P::F18 => N::F(18),
        P::F19 => N::F(19),
        P::F20 => N::F(20),
        P::Numpad0 => N::Keypad(K::Digit(0)),
        P::Numpad1 => N::Keypad(K::Digit(1)),
        P::Numpad2 => N::Keypad(K::Digit(2)),
        P::Numpad3 => N::Keypad(K::Digit(3)),
        P::Numpad4 => N::Keypad(K::Digit(4)),
        P::Numpad5 => N::Keypad(K::Digit(5)),
        P::Numpad6 => N::Keypad(K::Digit(6)),
        P::Numpad7 => N::Keypad(K::Digit(7)),
        P::Numpad8 => N::Keypad(K::Digit(8)),
        P::Numpad9 => N::Keypad(K::Digit(9)),
        P::NumpadDecimal => N::Keypad(K::Decimal),
        P::NumpadDivide => N::Keypad(K::Divide),
        P::NumpadMultiply => N::Keypad(K::Multiply),
        P::NumpadSubtract => N::Keypad(K::Subtract),
        P::NumpadAdd => N::Keypad(K::Add),
        P::NumpadEnter => N::Keypad(K::Enter),
        P::NumpadEqual => N::Keypad(K::Equal),
        P::NumpadComma => N::Keypad(K::Separator),
        P::AudioVolumeUp => N::RaiseVolume,
        P::AudioVolumeDown => N::LowerVolume,
        P::AudioVolumeMute => N::MuteVolume,
        _ => return None,
    })
}

/// The core's modifiers for AppKit's modifier flags.
pub(crate) fn modifiers(flags: u64) -> Modifiers {
    let mut m = Modifiers::NONE;
    for (bit, mods) in [
        (flag::SHIFT, Modifiers::SHIFT),
        (flag::CONTROL, Modifiers::CTRL),
        (flag::OPTION, Modifiers::ALT),
        (flag::COMMAND, Modifiers::SUPER),
        (flag::CAPS_LOCK, Modifiers::CAPS_LOCK),
    ] {
        if flags & bit != 0 {
            m = m | mods;
        }
    }
    m
}

/// For a modifier key's `flagsChanged:` event: whether that key is now
/// down. The side-specific bits tell a left key from a right one, so
/// releasing one of two held Shift keys is a release. `None` for other
/// keys (Fn, unknown codes).
pub(crate) fn modifier_down(code: u16, flags: u64) -> Option<bool> {
    let bit = match code {
        vk::SHIFT => flag::LEFT_SHIFT,
        vk::RIGHT_SHIFT => flag::RIGHT_SHIFT,
        vk::CONTROL => flag::LEFT_CONTROL,
        vk::RIGHT_CONTROL => flag::RIGHT_CONTROL,
        vk::OPTION => flag::LEFT_OPTION,
        vk::RIGHT_OPTION => flag::RIGHT_OPTION,
        vk::COMMAND => flag::LEFT_COMMAND,
        vk::RIGHT_COMMAND => flag::RIGHT_COMMAND,
        vk::CAPS_LOCK => flag::CAPS_LOCK,
        _ => return None,
    };
    Some(flags & bit != 0)
}

/// What AppKit says about one key event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawKey {
    /// `keyCode`.
    pub code: u16,
    /// `modifierFlags`.
    pub flags: u64,
    /// The layout's characters for the key without modifiers
    /// (`charactersByApplyingModifiers:` with none).
    pub plain: String,
    /// The same with Shift alone.
    pub shifted: String,
    /// `isARepeat`.
    pub repeat: bool,
}

/// Whether `c` may be sent as typed text: AppKit's function-key
/// characters (`NSUpArrowFunctionKey` and the rest, U+F700 to U+F8FF) and
/// control characters are not text.
fn is_text_char(c: char) -> bool {
    !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c)
}

/// `s` without the characters that are not text.
pub(crate) fn printable(s: &str) -> String {
    s.chars().filter(|&c| is_text_char(c)).collect()
}

fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

/// The core's key event for `raw`, released or not, carrying `text` (what
/// the text system typed for this key: empty when it typed nothing, which
/// is always the case for a release). `None` for a key that is neither
/// functional nor a character (an unknown code with no characters).
pub(crate) fn key_input(raw: &RawKey, release: bool, text: &str) -> Option<KeyInput> {
    let physical = physical(raw.code);
    let kind = if release {
        KeyEventKind::Release
    } else if raw.repeat {
        KeyEventKind::Repeat
    } else {
        KeyEventKind::Press
    };
    let mut mods = modifiers(raw.flags);
    let mut text = if release {
        String::new()
    } else {
        printable(text)
    };
    let mut shifted = None;
    let key = match physical.and_then(named) {
        Some(n) => {
            // Only keypad keys type their character; the rest of the
            // functional keys never carry text.
            if !matches!(n, NamedKey::Keypad(_)) || mods.contains(Modifiers::CTRL) {
                text.clear();
            }
            Key::Named(n)
        }
        None => {
            let base = printable(&raw.plain)
                .chars()
                .next()
                .map(lower)
                .or_else(|| text.chars().next())
                .or_else(|| physical.and_then(PhysicalKey::us_base_char))?;
            shifted = printable(&raw.shifted)
                .chars()
                .next()
                .filter(|&c| c != base);
            Key::Char(base)
        }
    };
    // Option typed a character of the layout: it is that character, not
    // Alt and a letter. Control and Command keep their meaning.
    if !text.is_empty()
        && raw.flags & flag::OPTION != 0
        && raw.flags & (flag::CONTROL | flag::COMMAND) == 0
    {
        mods = Modifiers(mods.0 & !Modifiers::ALT.0);
    }
    Some(KeyInput {
        event: KeyEvent {
            key,
            mods,
            kind,
            shifted,
            base_layout: None,
            text,
        },
        physical,
    })
}

/// Whether the Option key held in `flags` is Meta under `setting`. An
/// event without the side bits (one a program made up) counts as the left
/// key.
pub(crate) fn option_is_meta(flags: u64, setting: OptionAsMeta) -> bool {
    if flags & flag::OPTION == 0 || setting == OptionAsMeta::None {
        return false;
    }
    let left = flags & flag::LEFT_OPTION != 0;
    let right = flags & flag::RIGHT_OPTION != 0;
    if !left && !right {
        return setting.applies(false);
    }
    (left && setting.applies(false)) || (right && setting.applies(true))
}

/// The core's key event for a key pressed (or released) with an Option
/// key that is Meta: the key the layout gives without Option (with Shift
/// when Shift is held), carrying Alt.
pub(crate) fn meta_key_input(raw: &RawKey, release: bool) -> Option<KeyInput> {
    let typed = if release {
        ""
    } else if raw.flags & flag::SHIFT != 0 {
        raw.shifted.as_str()
    } else {
        raw.plain.as_str()
    };
    let mut k = key_input(raw, release, typed)?;
    k.event.mods = k.event.mods | Modifiers::ALT;
    Some(k)
}

/// The key event of a modifier key that changed (`flagsChanged:`).
pub(crate) fn modifier_input(code: u16, flags: u64) -> Option<KeyInput> {
    let down = modifier_down(code, flags)?;
    let physical = physical(code)?;
    let key = named(physical)?;
    Some(KeyInput {
        event: KeyEvent {
            key: Key::Named(key),
            mods: modifiers(flags),
            kind: if down {
                KeyEventKind::Press
            } else {
                KeyEventKind::Release
            },
            shifted: None,
            base_layout: None,
            text: String::new(),
        },
        physical: Some(physical),
    })
}

/// Whether a key press goes to the text system (`interpretKeyEvents:`)
/// before the terminal: not with Command (a shortcut the menu did not
/// take), and not for keys that never type (arrows, function keys).
/// While a composition is in progress every key goes there.
pub(crate) fn goes_to_text_system(raw: &RawKey, composing: bool) -> bool {
    if composing {
        return true;
    }
    if raw.flags & flag::COMMAND != 0 {
        return false;
    }
    match physical(raw.code).and_then(named) {
        Some(NamedKey::Keypad(_)) => true,
        Some(_) => false,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(code: u16, flags: u64, plain: &str, shifted: &str) -> RawKey {
        RawKey {
            code,
            flags,
            plain: plain.into(),
            shifted: shifted.into(),
            repeat: false,
        }
    }

    #[test]
    fn every_letter_and_digit_has_its_position() {
        let letters = [
            (0x00, 'a'),
            (0x0B, 'b'),
            (0x08, 'c'),
            (0x02, 'd'),
            (0x0E, 'e'),
            (0x03, 'f'),
            (0x05, 'g'),
            (0x04, 'h'),
            (0x22, 'i'),
            (0x26, 'j'),
            (0x28, 'k'),
            (0x25, 'l'),
            (0x2E, 'm'),
            (0x2D, 'n'),
            (0x1F, 'o'),
            (0x23, 'p'),
            (0x0C, 'q'),
            (0x0F, 'r'),
            (0x01, 's'),
            (0x11, 't'),
            (0x20, 'u'),
            (0x09, 'v'),
            (0x0D, 'w'),
            (0x07, 'x'),
            (0x10, 'y'),
            (0x06, 'z'),
            (0x1D, '0'),
            (0x12, '1'),
            (0x13, '2'),
            (0x14, '3'),
            (0x15, '4'),
            (0x17, '5'),
            (0x16, '6'),
            (0x1A, '7'),
            (0x1C, '8'),
            (0x19, '9'),
        ];
        for (code, c) in letters {
            let p = physical(code).unwrap();
            assert_eq!(p.us_base_char(), Some(c), "code {code:#x}");
        }
    }

    #[test]
    fn no_two_codes_share_a_position() {
        let mut seen = std::collections::BTreeMap::new();
        for code in 0..=0x7Fu16 {
            if let Some(p) = physical(code) {
                assert!(seen.insert(p, code).is_none(), "{p:?} twice");
            }
        }
        assert!(seen.len() > 100);
    }

    #[test]
    fn functional_keys_and_the_keypad() {
        let k = |code| physical(code).and_then(named);
        assert_eq!(k(vk::RETURN), Some(NamedKey::Enter));
        assert_eq!(k(vk::DELETE), Some(NamedKey::Backspace));
        assert_eq!(k(0x75), Some(NamedKey::Delete));
        assert_eq!(k(vk::UP_ARROW), Some(NamedKey::Up));
        assert_eq!(k(0x7A), Some(NamedKey::F(1)));
        assert_eq!(k(0x6F), Some(NamedKey::F(12)));
        assert_eq!(k(0x5A), Some(NamedKey::F(20)));
        assert_eq!(k(0x4C), Some(NamedKey::Keypad(KeypadKey::Enter)));
        assert_eq!(k(0x52), Some(NamedKey::Keypad(KeypadKey::Digit(0))));
        assert_eq!(k(vk::COMMAND), Some(NamedKey::LeftSuper));
        assert_eq!(k(vk::RIGHT_OPTION), Some(NamedKey::RightAlt));
        assert_eq!(k(vk::SPACE), None);
        assert_eq!(k(vk::FUNCTION), None);
    }

    #[test]
    fn modifier_flags_map_command_to_super_and_option_to_alt() {
        assert_eq!(modifiers(0), Modifiers::NONE);
        assert_eq!(
            modifiers(flag::COMMAND | flag::SHIFT),
            Modifiers::SUPER | Modifiers::SHIFT
        );
        assert_eq!(
            modifiers(flag::OPTION | flag::CONTROL),
            Modifiers::ALT | Modifiers::CTRL
        );
        assert_eq!(modifiers(flag::CAPS_LOCK), Modifiers::CAPS_LOCK);
        // Device-dependent and keypad bits add nothing.
        assert_eq!(
            modifiers(flag::LEFT_SHIFT | flag::NUMERIC_PAD | flag::FUNCTION),
            Modifiers::NONE
        );
    }

    #[test]
    fn modifier_keys_tell_press_from_release_by_side() {
        let both = flag::SHIFT | flag::LEFT_SHIFT | flag::RIGHT_SHIFT;
        assert_eq!(modifier_down(vk::SHIFT, both), Some(true));
        // Right Shift released while left is held: Shift stays in the
        // flags, the right key is up.
        let left = flag::SHIFT | flag::LEFT_SHIFT;
        assert_eq!(modifier_down(vk::RIGHT_SHIFT, left), Some(false));
        let e = modifier_input(vk::RIGHT_SHIFT, left).unwrap();
        assert_eq!(e.event.kind, KeyEventKind::Release);
        assert_eq!(e.event.key, Key::Named(NamedKey::RightShift));
        assert!(e.event.mods.contains(Modifiers::SHIFT));
        assert_eq!(
            modifier_down(vk::COMMAND, flag::COMMAND | flag::LEFT_COMMAND),
            Some(true)
        );
        assert_eq!(modifier_down(vk::FUNCTION, flag::FUNCTION), None);
        assert_eq!(modifier_down(0x00, 0), None);
    }

    #[test]
    fn a_letter_with_and_without_shift() {
        let e = key_input(&raw(0x00, 0, "a", "A"), false, "a").unwrap();
        assert_eq!(e.event.key, Key::Char('a'));
        assert_eq!(e.event.shifted, Some('A'));
        assert_eq!(e.event.text, "a");
        assert_eq!(e.physical, Some(PhysicalKey::KeyA));
        let e = key_input(&raw(0x00, flag::SHIFT, "a", "A"), false, "A").unwrap();
        assert_eq!(e.event.key, Key::Char('a'));
        assert_eq!(e.event.mods, Modifiers::SHIFT);
        assert_eq!(e.event.text, "A");
        // A release carries no text.
        let e = key_input(&raw(0x00, 0, "a", "A"), true, "a").unwrap();
        assert_eq!(e.event.kind, KeyEventKind::Release);
        assert!(e.event.text.is_empty());
    }

    #[test]
    fn the_layout_decides_the_logical_key() {
        // The key at the position of Q on a French (AZERTY) layout.
        let e = key_input(&raw(0x0C, 0, "a", "A"), false, "a").unwrap();
        assert_eq!(e.event.key, Key::Char('a'));
        assert_eq!(e.physical, Some(PhysicalKey::KeyQ));
        // A Cyrillic layout: the logical key is the layout's letter.
        let e = key_input(&raw(0x00, 0, "ф", "Ф"), false, "ф").unwrap();
        assert_eq!(e.event.key, Key::Char('ф'));
        assert_eq!(e.event.shifted, Some('Ф'));
    }

    #[test]
    fn control_letters_carry_no_text_but_keep_the_key() {
        // Control+C: AppKit's characters would be U+0003; the text system
        // typed nothing.
        let e = key_input(&raw(0x08, flag::CONTROL, "c", "C"), false, "").unwrap();
        assert_eq!(e.event.key, Key::Char('c'));
        assert_eq!(e.event.mods, Modifiers::CTRL);
        assert!(e.event.text.is_empty());
        // A control character handed over as text is dropped.
        let e = key_input(&raw(0x08, flag::CONTROL, "c", "C"), false, "\u{3}").unwrap();
        assert!(e.event.text.is_empty());
    }

    #[test]
    fn option_that_types_is_the_character_and_option_that_does_not_is_alt() {
        // Option+f on a US layout types "ƒ": the character, no Alt.
        let e = key_input(&raw(0x03, flag::OPTION, "f", "F"), false, "ƒ").unwrap();
        assert_eq!(e.event.key, Key::Char('f'));
        assert_eq!(e.event.text, "ƒ");
        assert_eq!(e.event.mods, Modifiers::NONE);
        // Option+Left: no text, Alt stays.
        let e = key_input(
            &raw(vk::LEFT_ARROW, flag::OPTION, "\u{F702}", "\u{F702}"),
            false,
            "",
        )
        .unwrap();
        assert_eq!(e.event.key, Key::Named(NamedKey::Left));
        assert_eq!(e.event.mods, Modifiers::ALT);
        // Control+Option keeps Alt even if something was typed.
        let e = key_input(
            &raw(0x03, flag::OPTION | flag::CONTROL, "f", "F"),
            false,
            "ƒ",
        )
        .unwrap();
        assert!(e.event.mods.contains(Modifiers::ALT));
    }

    #[test]
    fn option_as_meta_follows_the_side_and_the_setting() {
        let left = flag::OPTION | flag::LEFT_OPTION;
        let right = flag::OPTION | flag::RIGHT_OPTION;
        for (setting, l, r) in [
            (OptionAsMeta::None, false, false),
            (OptionAsMeta::Left, true, false),
            (OptionAsMeta::Right, false, true),
            (OptionAsMeta::Both, true, true),
        ] {
            assert_eq!(option_is_meta(left, setting), l, "{setting:?}");
            assert_eq!(option_is_meta(right, setting), r, "{setting:?}");
            // Both held: either side that is Meta counts.
            assert_eq!(option_is_meta(left | right, setting), l || r);
            // Without Option nothing is Meta.
            assert!(!option_is_meta(flag::LEFT_OPTION, setting));
        }
        // No side bits: the left key.
        assert!(option_is_meta(flag::OPTION, OptionAsMeta::Left));
        assert!(!option_is_meta(flag::OPTION, OptionAsMeta::Right));
    }

    #[test]
    fn a_meta_option_sends_the_plain_key_with_alt() {
        let f = raw(0x03, flag::OPTION | flag::LEFT_OPTION, "f", "F");
        let e = meta_key_input(&f, false).unwrap();
        assert_eq!(e.event.key, Key::Char('f'));
        assert_eq!(e.event.text, "f");
        assert_eq!(e.event.mods, Modifiers::ALT);
        // With Shift: the shifted key.
        let f = raw(0x03, flag::OPTION | flag::SHIFT, "f", "F");
        let e = meta_key_input(&f, false).unwrap();
        assert_eq!(e.event.text, "F");
        assert!(e.event.mods.contains(Modifiers::ALT | Modifiers::SHIFT));
        // Released: no text, still Alt.
        let e = meta_key_input(&raw(0x03, flag::OPTION, "f", "F"), true).unwrap();
        assert!(e.event.text.is_empty());
        assert_eq!(e.event.kind, KeyEventKind::Release);
        assert!(e.event.mods.contains(Modifiers::ALT));
        // An arrow keeps Alt and no text.
        let e = meta_key_input(
            &raw(vk::LEFT_ARROW, flag::OPTION, "\u{F702}", "\u{F702}"),
            false,
        )
        .unwrap();
        assert_eq!(e.event.key, Key::Named(NamedKey::Left));
        assert!(e.event.text.is_empty());
        assert_eq!(e.event.mods, Modifiers::ALT);
    }

    #[test]
    fn functional_keys_never_carry_text_and_keypad_digits_do() {
        let e = key_input(
            &raw(vk::UP_ARROW, 0, "\u{F700}", "\u{F700}"),
            false,
            "\u{F700}",
        )
        .unwrap();
        assert_eq!(e.event.key, Key::Named(NamedKey::Up));
        assert!(e.event.text.is_empty());
        let e = key_input(&raw(vk::RETURN, 0, "\r", "\r"), false, "\r").unwrap();
        assert!(e.event.text.is_empty());
        let e = key_input(&raw(0x53, flag::NUMERIC_PAD, "1", "1"), false, "1").unwrap();
        assert_eq!(
            e.event.key,
            Key::Named(NamedKey::Keypad(KeypadKey::Digit(1)))
        );
        assert_eq!(e.event.text, "1");
        let e = key_input(&raw(0x53, flag::CONTROL, "1", "1"), false, "1").unwrap();
        assert!(e.event.text.is_empty());
    }

    #[test]
    fn command_keys_and_named_keys_skip_the_text_system() {
        assert!(goes_to_text_system(&raw(0x00, 0, "a", "A"), false));
        assert!(!goes_to_text_system(
            &raw(0x00, flag::COMMAND, "a", "A"),
            false
        ));
        assert!(!goes_to_text_system(&raw(vk::UP_ARROW, 0, "", ""), false));
        assert!(goes_to_text_system(&raw(0x53, 0, "1", "1"), false));
        // During a composition everything goes there (the input method
        // takes Return, arrows and Escape).
        assert!(goes_to_text_system(&raw(vk::RETURN, 0, "\r", "\r"), true));
        assert!(goes_to_text_system(&raw(vk::ESCAPE, 0, "", ""), true));
    }

    #[test]
    fn repeat_and_an_unknown_code() {
        let mut r = raw(0x00, 0, "a", "A");
        r.repeat = true;
        assert_eq!(
            key_input(&r, false, "a").unwrap().event.kind,
            KeyEventKind::Repeat
        );
        // An unknown code with characters still is that character.
        let e = key_input(&raw(0x7F, 0, "x", "X"), false, "x").unwrap();
        assert_eq!(e.event.key, Key::Char('x'));
        assert_eq!(e.physical, None);
        // An unknown code with nothing at all is dropped.
        assert!(key_input(&raw(0x7F, 0, "", ""), false, "").is_none());
    }
}
