//! Keyboard translation: Win32 keystroke messages to [`KeyInput`]
//! (renderer spec section 9.1). Pure code, unit-tested on every platform;
//! the Win32 layer supplies the message parameters, the key states and a
//! [`Layout`] backed by `ToUnicodeEx`.
//!
//! Sources (Microsoft Learn, "Keyboard Input Overview", read 2026-11-16):
//! - `lParam` of `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEYDOWN`/`WM_SYSKEYUP`:
//!   bits 0-15 repeat count, 16-23 scan code, 24 extended-key flag
//!   (`KF_EXTENDED`, scan code has the `0xE0` prefix), 29 context code
//!   (`KF_ALTDOWN`), 30 previous key state (`KF_REPEAT`, 1 on auto-repeat),
//!   31 transition state (`KF_UP`, 1 on release).
//! - The "Scan 1 Make" codes of the scan code table, including the legacy
//!   message values of note 3: Pause is `0x0045`, Num Lock `0xE045`,
//!   LANG1/LANG2 `0x00F2`/`0x00F1` (release only) besides `0x72`/`0x71`.
//! - W3C UI Events `KeyboardEvent.code` names for the physical keys.
//!
//! Text comes from `ToUnicodeEx`, called exactly once per key press with
//! the real keyboard state (that call owns the dead-key state). The
//! layout-level fields (`key` without Shift, `shifted`) come from
//! `ToUnicodeEx` with `wFlags` bit 2 ("do not change keyboard state",
//! Windows 10 1607 and later), which is skipped while a dead key is pending
//! because a pending dead key would combine into that answer; then the
//! `MapVirtualKeyExW(MAPVK_VK_TO_CHAR)` character is used instead.

use crabitty_core::input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};
use crabitty_core::{KeyInput, PhysicalKey};

/// Virtual-key codes used here (Microsoft Learn, "Virtual-Key Codes").
#[allow(missing_docs, dead_code)]
pub(crate) mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const CLEAR: u16 = 0x0C;
    pub const RETURN: u16 = 0x0D;
    pub const SHIFT: u16 = 0x10;
    pub const CONTROL: u16 = 0x11;
    pub const MENU: u16 = 0x12;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SNAPSHOT: u16 = 0x2C;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const LWIN: u16 = 0x5B;
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;
    pub const NUMPAD0: u16 = 0x60;
    pub const NUMPAD9: u16 = 0x69;
    pub const MULTIPLY: u16 = 0x6A;
    pub const ADD: u16 = 0x6B;
    pub const SEPARATOR: u16 = 0x6C;
    pub const SUBTRACT: u16 = 0x6D;
    pub const DECIMAL: u16 = 0x6E;
    pub const DIVIDE: u16 = 0x6F;
    pub const F1: u16 = 0x70;
    pub const F24: u16 = 0x87;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4;
    pub const RMENU: u16 = 0xA5;
    pub const VOLUME_MUTE: u16 = 0xAD;
    pub const VOLUME_DOWN: u16 = 0xAE;
    pub const VOLUME_UP: u16 = 0xAF;
    pub const MEDIA_NEXT_TRACK: u16 = 0xB0;
    pub const MEDIA_PREV_TRACK: u16 = 0xB1;
    pub const MEDIA_STOP: u16 = 0xB2;
    pub const MEDIA_PLAY_PAUSE: u16 = 0xB3;
    pub const PROCESSKEY: u16 = 0xE5;
    pub const PACKET: u16 = 0xE7;
}

/// The keystroke flags of a key message's `lParam`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyFlags {
    /// Repeat count (at least 1).
    pub repeat: u16,
    /// Scan code with the `0xE0` prefix when extended (`0xE01D` is Right Ctrl).
    pub scancode: u16,
    /// Extended-key flag.
    pub extended: bool,
    /// Context code: Alt was down.
    pub alt_down: bool,
    /// Previous key state: the key was already down (auto-repeat).
    pub was_down: bool,
    /// Transition state: the key is being released.
    pub released: bool,
}

/// Decodes the `lParam` of a keystroke message.
pub(crate) fn decode_key_lparam(lparam: isize) -> KeyFlags {
    let l = lparam as usize as u32;
    let hi = (l >> 16) as u16;
    let extended = hi & 0x0100 != 0;
    let sc = hi & 0x00FF;
    KeyFlags {
        repeat: ((l & 0xFFFF) as u16).max(1),
        scancode: if extended { 0xE000 | sc } else { sc },
        extended,
        alt_down: hi & 0x2000 != 0,
        was_down: hi & 0x4000 != 0,
        released: hi & 0x8000 != 0,
    }
}

/// Maps a scan code (with the `0xE0` prefix for extended keys, as decoded
/// by [`decode_key_lparam`]) to its W3C physical key.
pub(crate) fn physical_from_scancode(sc: u16) -> Option<PhysicalKey> {
    use PhysicalKey as P;
    Some(match sc {
        0x0001 => P::Escape,
        0x0002 => P::Digit1,
        0x0003 => P::Digit2,
        0x0004 => P::Digit3,
        0x0005 => P::Digit4,
        0x0006 => P::Digit5,
        0x0007 => P::Digit6,
        0x0008 => P::Digit7,
        0x0009 => P::Digit8,
        0x000A => P::Digit9,
        0x000B => P::Digit0,
        0x000C => P::Minus,
        0x000D => P::Equal,
        0x000E => P::Backspace,
        0x000F => P::Tab,
        0x0010 => P::KeyQ,
        0x0011 => P::KeyW,
        0x0012 => P::KeyE,
        0x0013 => P::KeyR,
        0x0014 => P::KeyT,
        0x0015 => P::KeyY,
        0x0016 => P::KeyU,
        0x0017 => P::KeyI,
        0x0018 => P::KeyO,
        0x0019 => P::KeyP,
        0x001A => P::BracketLeft,
        0x001B => P::BracketRight,
        0x001C => P::Enter,
        0x001D => P::ControlLeft,
        0x001E => P::KeyA,
        0x001F => P::KeyS,
        0x0020 => P::KeyD,
        0x0021 => P::KeyF,
        0x0022 => P::KeyG,
        0x0023 => P::KeyH,
        0x0024 => P::KeyJ,
        0x0025 => P::KeyK,
        0x0026 => P::KeyL,
        0x0027 => P::Semicolon,
        0x0028 => P::Quote,
        0x0029 => P::Backquote,
        0x002A => P::ShiftLeft,
        // Also "Non-US Hash and Tilde" on ISO keyboards; W3C names both
        // positions `Backslash`.
        0x002B => P::Backslash,
        0x002C => P::KeyZ,
        0x002D => P::KeyX,
        0x002E => P::KeyC,
        0x002F => P::KeyV,
        0x0030 => P::KeyB,
        0x0031 => P::KeyN,
        0x0032 => P::KeyM,
        0x0033 => P::Comma,
        0x0034 => P::Period,
        0x0035 => P::Slash,
        0x0036 => P::ShiftRight,
        0x0037 => P::NumpadMultiply,
        0x0038 => P::AltLeft,
        0x0039 => P::Space,
        0x003A => P::CapsLock,
        0x003B => P::F1,
        0x003C => P::F2,
        0x003D => P::F3,
        0x003E => P::F4,
        0x003F => P::F5,
        0x0040 => P::F6,
        0x0041 => P::F7,
        0x0042 => P::F8,
        0x0043 => P::F9,
        0x0044 => P::F10,
        // Legacy messages: Pause without the extended flag (note 3).
        0x0045 => P::Pause,
        0x0046 => P::ScrollLock,
        0x0047 => P::Numpad7,
        0x0048 => P::Numpad8,
        0x0049 => P::Numpad9,
        0x004A => P::NumpadSubtract,
        0x004B => P::Numpad4,
        0x004C => P::Numpad5,
        0x004D => P::Numpad6,
        0x004E => P::NumpadAdd,
        0x004F => P::Numpad1,
        0x0050 => P::Numpad2,
        0x0051 => P::Numpad3,
        0x0052 => P::Numpad0,
        0x0053 => P::NumpadDecimal,
        // SysRq: emitted on Alt+Print Screen (note 1).
        0x0054 => P::PrintScreen,
        0x0056 => P::IntlBackslash,
        0x0057 => P::F11,
        0x0058 => P::F12,
        0x0059 => P::NumpadEqual,
        0x0064 => P::F13,
        0x0065 => P::F14,
        0x0066 => P::F15,
        0x0067 => P::F16,
        0x0068 => P::F17,
        0x0069 => P::F18,
        0x006A => P::F19,
        0x006B => P::F20,
        0x006C => P::F21,
        0x006D => P::F22,
        0x006E => P::F23,
        // International2 (Japanese katakana/hiragana).
        0x0070 => P::KanaMode,
        0x0071 | 0x00F1 => P::Lang2,
        0x0072 | 0x00F2 => P::Lang1,
        // International1 (Brazilian and Japanese "Ro").
        0x0073 => P::IntlRo,
        // Shared with LANG5 in the table; F24 is the common meaning.
        0x0076 => P::F24,
        // International4 and International5 (Japanese henkan/muhenkan).
        0x0079 => P::Convert,
        0x007B => P::NonConvert,
        // International3 (Japanese yen).
        0x007D => P::IntlYen,
        0x007E => P::NumpadComma,
        0xE01C => P::NumpadEnter,
        0xE01D => P::ControlRight,
        0xE035 => P::NumpadDivide,
        0xE037 => P::PrintScreen,
        0xE038 => P::AltRight,
        // Legacy messages: Num Lock with the extended flag (note 3).
        0xE045 => P::NumLock,
        // Break: emitted on Ctrl+Pause (note 2).
        0xE046 => P::Pause,
        0xE047 => P::Home,
        0xE048 => P::ArrowUp,
        0xE049 => P::PageUp,
        0xE04B => P::ArrowLeft,
        0xE04D => P::ArrowRight,
        0xE04F => P::End,
        0xE050 => P::ArrowDown,
        0xE051 => P::PageDown,
        0xE052 => P::Insert,
        0xE053 => P::Delete,
        0xE05B => P::MetaLeft,
        0xE05C => P::MetaRight,
        0xE05D => P::ContextMenu,
        _ => return None,
    })
}

/// Which modifier and lock keys are down or on, read from `GetKeyState`
/// for the message being processed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KeyStates {
    pub lshift: bool,
    pub rshift: bool,
    pub lctrl: bool,
    pub rctrl: bool,
    pub lalt: bool,
    pub ralt: bool,
    pub lwin: bool,
    pub rwin: bool,
    pub caps_on: bool,
    pub num_on: bool,
}

/// Converts key states to core modifiers. `altgr` is true while Right Alt
/// acts as AltGr (Windows then also reports a synthetic Left Ctrl, see
/// [`is_altgr_fake_ctrl`]): AltGr selects characters and is reported as
/// neither Ctrl nor Alt; a real Ctrl or Alt held with it still counts.
pub(crate) fn modifiers(k: KeyStates, altgr: bool) -> Modifiers {
    let mut m = Modifiers::NONE;
    if k.lshift || k.rshift {
        m = m | Modifiers::SHIFT;
    }
    let ctrl = k.rctrl || (k.lctrl && !altgr);
    let alt = k.lalt || (k.ralt && !altgr);
    if ctrl {
        m = m | Modifiers::CTRL;
    }
    if alt {
        m = m | Modifiers::ALT;
    }
    if k.lwin || k.rwin {
        m = m | Modifiers::SUPER;
    }
    if k.caps_on {
        m = m | Modifiers::CAPS_LOCK;
    }
    if k.num_on {
        m = m | Modifiers::NUM_LOCK;
    }
    m
}

/// One queued keystroke message, as far as AltGr detection needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyMsg {
    /// Virtual key.
    pub vk: u16,
    /// Decoded flags.
    pub flags: KeyFlags,
    /// `GetMessageTime` of the message.
    pub time: u32,
}

/// Whether `cur`, a Left Ctrl message, is the one Windows synthesises for
/// AltGr: on layouts with AltGr, pressing Right Alt queues a Left Ctrl
/// (scan code `0x1D`, not extended) immediately followed by Right Alt
/// (`VK_MENU`, extended) with the same message time, and the same pair on
/// release. `next` is the next queued keystroke message (peeked, not
/// removed). Behaviour observed and widely relied on, not stated on
/// Microsoft Learn; unverified until run on Windows.
pub(crate) fn is_altgr_fake_ctrl(cur: KeyMsg, next: Option<KeyMsg>) -> bool {
    let Some(next) = next else { return false };
    cur.vk == vk::CONTROL
        && cur.flags.scancode == 0x001D
        && next.vk == vk::MENU
        && next.flags.extended
        && next.flags.released == cur.flags.released
        && next.time == cur.time
}

/// What the window does with a keystroke besides (or instead of) the
/// terminal translation. The message loop sends only `VK_PROCESSKEY` and
/// `VK_PACKET` through `TranslateMessage` (so `ToUnicodeEx` consumes
/// dead-key state exactly once); the system behaviours that depend on
/// `TranslateMessage` or on `DefWindowProc` seeing system keys are kept
/// here, one by one, for the keys that need them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SystemKey {
    /// Normal terminal key.
    Terminal,
    /// Alt+F4: default processing closes the window.
    Default,
    /// Alt+Space: open the window menu instead of sending the key.
    WindowMenu,
    /// Part of Alt+Numpad character entry: `TranslateMessage` it and do
    /// not send it to the terminal.
    NumpadEntry,
    /// The Alt release that ends Alt+Numpad entry: `TranslateMessage` it
    /// (which produces the character, as `WM_CHAR`) and also send the
    /// release to the terminal.
    NumpadCommit,
}

/// Alt+Numpad character entry (Alt held, decimal digits typed on the
/// numeric keypad with Num Lock on, the character produced when Alt is
/// released). Windows produces that character from `TranslateMessage`
/// on the keystrokes (Microsoft Learn, "Keyboard Input Overview": character
/// messages come from `TranslateMessage`), which the shell otherwise skips;
/// this tracks a sequence so exactly its keystrokes are translated.
/// Unverified until run on Windows (on the owner's Windows checklist).
#[derive(Debug, Default)]
pub(crate) struct AltNumpad {
    active: bool,
}

impl AltNumpad {
    /// Classifies one keystroke message. `altgr` is the translator's
    /// AltGr state (AltGr is not Alt).
    pub(crate) fn key(
        &mut self,
        vkey: u16,
        flags: KeyFlags,
        k: KeyStates,
        altgr: bool,
    ) -> SystemKey {
        let alt = k.lalt || (k.ralt && !altgr);
        let ctrl = k.rctrl || (k.lctrl && !altgr);
        let only_alt = alt && !ctrl && !k.lwin && !k.rwin;
        let is_alt_key = matches!(vkey, vk::MENU | vk::LMENU | vk::RMENU);
        if self.active {
            if is_alt_key && flags.released {
                self.active = false;
                return SystemKey::NumpadCommit;
            }
            if (vk::NUMPAD0..=vk::NUMPAD9).contains(&vkey) {
                return SystemKey::NumpadEntry;
            }
            let modifier = matches!(
                vkey,
                vk::SHIFT
                    | vk::CONTROL
                    | vk::MENU
                    | vk::LSHIFT
                    | vk::RSHIFT
                    | vk::LCONTROL
                    | vk::RCONTROL
                    | vk::LMENU
                    | vk::RMENU
            );
            if !modifier && !flags.released {
                // Any other key ends the sequence, as in Windows itself.
                self.active = false;
            }
            return SystemKey::Terminal;
        }
        if only_alt && !flags.released && (vk::NUMPAD0..=vk::NUMPAD9).contains(&vkey) {
            self.active = true;
            return SystemKey::NumpadEntry;
        }
        if only_alt && !k.lshift && !k.rshift && vkey == vk::SPACE {
            return if flags.released {
                // The release after the menu closed: nothing to send.
                SystemKey::Default
            } else {
                SystemKey::WindowMenu
            };
        }
        if alt && vkey == vk::F1 + 3 {
            return SystemKey::Default;
        }
        SystemKey::Terminal
    }

    /// Focus lost: the Alt release may never arrive.
    pub(crate) fn reset(&mut self) {
        self.active = false;
    }
}

/// What `ToUnicodeEx` produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Translated {
    /// Nothing (return value 0).
    None,
    /// A dead key (return value -1) with its spacing character.
    Dead(char),
    /// Characters (return value > 0; two when a dead key did not combine).
    Text(String),
}

/// The keyboard layout, as the Win32 layer exposes it.
pub(crate) trait Layout {
    /// `ToUnicodeEx` with the real keyboard state; updates the dead-key
    /// state. Called once per key press.
    fn translate(&mut self, vk: u16, scancode: u16) -> Translated;
    /// `ToUnicodeEx` with Ctrl, Alt and Caps Lock cleared and Shift as
    /// given, without changing the keyboard state (`wFlags` bit 2).
    fn peek(&mut self, vk: u16, scancode: u16, shift: bool) -> Translated;
    /// `MapVirtualKeyExW(vk, MAPVK_VK_TO_CHAR)`: the unshifted character,
    /// dead-key bit removed; `None` for 0.
    fn map_char(&mut self, vk: u16) -> Option<char>;
}

/// The logical key of a functional virtual key. Navigation keys without the
/// extended flag come from the numeric keypad with Num Lock off.
pub(crate) fn named_key(vkey: u16, flags: KeyFlags) -> Option<NamedKey> {
    use NamedKey as N;
    let ext = flags.extended;
    let pad = |k: KeypadKey, n: NamedKey| if ext { n } else { N::Keypad(k) };
    Some(match vkey {
        vk::BACK => N::Backspace,
        vk::TAB => N::Tab,
        vk::CLEAR => N::Keypad(KeypadKey::Begin),
        vk::RETURN if ext => N::Keypad(KeypadKey::Enter),
        vk::RETURN => N::Enter,
        vk::SHIFT if flags.scancode == 0x0036 => N::RightShift,
        vk::SHIFT => N::LeftShift,
        vk::CONTROL if ext => N::RightControl,
        vk::CONTROL => N::LeftControl,
        vk::MENU if ext => N::RightAlt,
        vk::MENU => N::LeftAlt,
        vk::LSHIFT => N::LeftShift,
        vk::RSHIFT => N::RightShift,
        vk::LCONTROL => N::LeftControl,
        vk::RCONTROL => N::RightControl,
        vk::LMENU => N::LeftAlt,
        vk::RMENU => N::RightAlt,
        vk::LWIN => N::LeftSuper,
        vk::RWIN => N::RightSuper,
        vk::PAUSE => N::Pause,
        vk::CAPITAL => N::CapsLock,
        vk::ESCAPE => N::Escape,
        vk::PRIOR => pad(KeypadKey::PageUp, N::PageUp),
        vk::NEXT => pad(KeypadKey::PageDown, N::PageDown),
        vk::END => pad(KeypadKey::End, N::End),
        vk::HOME => pad(KeypadKey::Home, N::Home),
        vk::LEFT => pad(KeypadKey::Left, N::Left),
        vk::UP => pad(KeypadKey::Up, N::Up),
        vk::RIGHT => pad(KeypadKey::Right, N::Right),
        vk::DOWN => pad(KeypadKey::Down, N::Down),
        vk::INSERT => pad(KeypadKey::Insert, N::Insert),
        vk::DELETE => pad(KeypadKey::Delete, N::Delete),
        vk::SNAPSHOT => N::PrintScreen,
        vk::APPS => N::Menu,
        vk::NUMPAD0..=vk::NUMPAD9 => N::Keypad(KeypadKey::Digit((vkey - vk::NUMPAD0) as u8)),
        vk::MULTIPLY => N::Keypad(KeypadKey::Multiply),
        vk::ADD => N::Keypad(KeypadKey::Add),
        vk::SEPARATOR => N::Keypad(KeypadKey::Separator),
        vk::SUBTRACT => N::Keypad(KeypadKey::Subtract),
        vk::DECIMAL => N::Keypad(KeypadKey::Decimal),
        vk::DIVIDE => N::Keypad(KeypadKey::Divide),
        vk::F1..=vk::F24 => N::F((vkey - vk::F1 + 1) as u8),
        vk::NUMLOCK => N::NumLock,
        vk::SCROLL => N::ScrollLock,
        vk::VOLUME_MUTE => N::MuteVolume,
        vk::VOLUME_DOWN => N::LowerVolume,
        vk::VOLUME_UP => N::RaiseVolume,
        vk::MEDIA_NEXT_TRACK => N::MediaTrackNext,
        vk::MEDIA_PREV_TRACK => N::MediaTrackPrevious,
        vk::MEDIA_STOP => N::MediaStop,
        vk::MEDIA_PLAY_PAUSE => N::MediaPlayPause,
        _ => return None,
    })
}

fn is_modifier(key: NamedKey) -> bool {
    use NamedKey as N;
    matches!(
        key,
        N::LeftShift
            | N::RightShift
            | N::LeftControl
            | N::RightControl
            | N::LeftAlt
            | N::RightAlt
            | N::LeftSuper
            | N::RightSuper
    )
}

/// Keeps printable characters only (vt-core never sends control
/// characters from `text`; Ctrl+letter yields C0 codes from `ToUnicodeEx`).
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn first_char(t: &Translated) -> Option<char> {
    match t {
        Translated::None => None,
        Translated::Dead(c) => Some(*c),
        Translated::Text(s) => s.chars().next(),
    }
}

/// Upper bound on events emitted for one coalesced auto-repeat message.
const MAX_REPEAT: u16 = 32;

/// Per-window keyboard state: pending dead key and AltGr.
#[derive(Debug, Default)]
pub(crate) struct KeyTranslator {
    dead_pending: bool,
    altgr_down: bool,
}

impl KeyTranslator {
    /// Whether AltGr is held (for [`modifiers`]).
    pub(crate) fn altgr(&self) -> bool {
        self.altgr_down
    }

    /// Notes a synthetic AltGr Left Ctrl (see [`is_altgr_fake_ctrl`]); the
    /// caller drops that message.
    pub(crate) fn fake_ctrl(&mut self, released: bool) {
        self.altgr_down = !released;
    }

    /// Focus lost: key-up messages may never arrive.
    pub(crate) fn reset(&mut self) {
        self.altgr_down = false;
    }

    /// Translates one keystroke message into zero or more key inputs
    /// (several for a coalesced auto-repeat).
    pub(crate) fn translate(
        &mut self,
        layout: &mut dyn Layout,
        vkey: u16,
        flags: KeyFlags,
        states: KeyStates,
    ) -> Vec<KeyInput> {
        if vkey == vk::PROCESSKEY || vkey == vk::PACKET || vkey == 0 {
            // The IME owns it, or it carries a character for WM_CHAR.
            return Vec::new();
        }
        let physical = physical_from_scancode(flags.scancode);
        let kind = if flags.released {
            KeyEventKind::Release
        } else if flags.was_down {
            KeyEventKind::Repeat
        } else {
            KeyEventKind::Press
        };
        let mods = modifiers(states, self.altgr_down);
        let named = named_key(vkey, flags);
        let mut text = String::new();
        let mut shifted = None;
        let key = match named {
            Some(n) => {
                if let NamedKey::Keypad(_) = n
                    && !flags.released
                    && !mods.contains(Modifiers::CTRL)
                {
                    // Keypad digits and operators type their character.
                    if let Translated::Text(s) = layout.translate(vkey, flags.scancode) {
                        text = printable(&s);
                    }
                    self.dead_pending = false;
                }
                Key::Named(n)
            }
            None => {
                let (base, up) = if self.dead_pending {
                    (layout.map_char(vkey), None)
                } else {
                    let b = first_char(&layout.peek(vkey, flags.scancode, false));
                    let s = first_char(&layout.peek(vkey, flags.scancode, true));
                    (b.or_else(|| layout.map_char(vkey)), s)
                };
                if !flags.released {
                    match layout.translate(vkey, flags.scancode) {
                        Translated::Dead(_) => self.dead_pending = true,
                        Translated::Text(s) => {
                            self.dead_pending = false;
                            text = printable(&s);
                        }
                        Translated::None => {}
                    }
                }
                let base = base
                    .map(lower)
                    .or_else(|| text.chars().next())
                    .or_else(|| physical.and_then(PhysicalKey::us_base_char));
                let Some(base) = base else {
                    return Vec::new();
                };
                shifted = up.filter(|&c| c != base && !c.is_control());
                Key::Char(base)
            }
        };
        if let Key::Named(n) = key
            && is_modifier(n)
            && kind == KeyEventKind::Repeat
        {
            // Held modifiers auto-repeat on Windows; they carry no meaning.
            return Vec::new();
        }
        let event = KeyEvent {
            key,
            mods,
            kind,
            shifted,
            base_layout: None,
            text,
        };
        let count = if kind == KeyEventKind::Release {
            1
        } else {
            flags.repeat.min(MAX_REPEAT)
        };
        let mut out = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            let mut e = event.clone();
            if i > 0 {
                e.kind = KeyEventKind::Repeat;
            }
            out.push(KeyInput { event: e, physical });
        }
        out
    }
}

fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

/// Assembles UTF-16 code units from `WM_CHAR` (`VK_PACKET` input from
/// `SendInput`, on-screen and touch keyboards) into characters. A lone
/// surrogate becomes U+FFFD.
#[derive(Debug, Default)]
pub(crate) struct Utf16Assembler {
    high: Option<u16>,
}

impl Utf16Assembler {
    /// Feeds one code unit; returns the completed characters (0 to 2).
    pub(crate) fn push(&mut self, unit: u16) -> Vec<char> {
        let mut out = Vec::new();
        match unit {
            0xD800..=0xDBFF => {
                if self.high.replace(unit).is_some() {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
            }
            0xDC00..=0xDFFF => match self.high.take() {
                Some(h) => {
                    let c = 0x10000 + ((u32::from(h) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                    out.push(char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
                None => out.push(char::REPLACEMENT_CHARACTER),
            },
            _ => {
                if self.high.take().is_some() {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
                out.push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    fn lp(scancode: u16, extended: bool, was_down: bool, released: bool, repeat: u16) -> isize {
        let mut hi = u32::from(scancode & 0xFF);
        if extended {
            hi |= 0x0100;
        }
        if was_down {
            hi |= 0x4000;
        }
        if released {
            hi |= 0x8000;
        }
        ((hi << 16) | u32::from(repeat)) as i32 as isize
    }

    #[test]
    fn lparam_decoding() {
        let f = decode_key_lparam(lp(0x1D, true, false, false, 1));
        assert_eq!(f.scancode, 0xE01D);
        assert!(f.extended && !f.was_down && !f.released);
        let f = decode_key_lparam(lp(0x1E, false, true, false, 3));
        assert_eq!((f.scancode, f.repeat, f.was_down), (0x1E, 3, true));
        let f = decode_key_lparam(lp(0x1E, false, true, true, 1));
        assert!(f.released);
        // Bit 29: Alt down.
        let f = decode_key_lparam(((0x2000_0000u32 | (0x10 << 16)) | 1) as i32 as isize);
        assert!(f.alt_down);
        // A zero repeat count is treated as one.
        assert_eq!(decode_key_lparam(0).repeat, 1);
        // Sign extension on 64-bit LPARAM does not leak into the flags.
        let f = decode_key_lparam(lp(0x38, true, true, true, 1));
        assert_eq!(f.scancode, 0xE038);
    }

    /// Every key of a US 104-key (ANSI) and an ISO 105-key keyboard, by
    /// W3C code, with the scan codes Windows reports for it.
    fn full_size_keys() -> Vec<(u16, PhysicalKey)> {
        use PhysicalKey as P;
        vec![
            (0x01, P::Escape),
            (0x3B, P::F1),
            (0x3C, P::F2),
            (0x3D, P::F3),
            (0x3E, P::F4),
            (0x3F, P::F5),
            (0x40, P::F6),
            (0x41, P::F7),
            (0x42, P::F8),
            (0x43, P::F9),
            (0x44, P::F10),
            (0x57, P::F11),
            (0x58, P::F12),
            (0xE037, P::PrintScreen),
            (0x46, P::ScrollLock),
            (0x45, P::Pause),
            (0x29, P::Backquote),
            (0x02, P::Digit1),
            (0x03, P::Digit2),
            (0x04, P::Digit3),
            (0x05, P::Digit4),
            (0x06, P::Digit5),
            (0x07, P::Digit6),
            (0x08, P::Digit7),
            (0x09, P::Digit8),
            (0x0A, P::Digit9),
            (0x0B, P::Digit0),
            (0x0C, P::Minus),
            (0x0D, P::Equal),
            (0x0E, P::Backspace),
            (0x0F, P::Tab),
            (0x10, P::KeyQ),
            (0x11, P::KeyW),
            (0x12, P::KeyE),
            (0x13, P::KeyR),
            (0x14, P::KeyT),
            (0x15, P::KeyY),
            (0x16, P::KeyU),
            (0x17, P::KeyI),
            (0x18, P::KeyO),
            (0x19, P::KeyP),
            (0x1A, P::BracketLeft),
            (0x1B, P::BracketRight),
            (0x2B, P::Backslash),
            (0x3A, P::CapsLock),
            (0x1E, P::KeyA),
            (0x1F, P::KeyS),
            (0x20, P::KeyD),
            (0x21, P::KeyF),
            (0x22, P::KeyG),
            (0x23, P::KeyH),
            (0x24, P::KeyJ),
            (0x25, P::KeyK),
            (0x26, P::KeyL),
            (0x27, P::Semicolon),
            (0x28, P::Quote),
            (0x1C, P::Enter),
            (0x2A, P::ShiftLeft),
            (0x2C, P::KeyZ),
            (0x2D, P::KeyX),
            (0x2E, P::KeyC),
            (0x2F, P::KeyV),
            (0x30, P::KeyB),
            (0x31, P::KeyN),
            (0x32, P::KeyM),
            (0x33, P::Comma),
            (0x34, P::Period),
            (0x35, P::Slash),
            (0x36, P::ShiftRight),
            (0x1D, P::ControlLeft),
            (0xE05B, P::MetaLeft),
            (0x38, P::AltLeft),
            (0x39, P::Space),
            (0xE038, P::AltRight),
            (0xE05C, P::MetaRight),
            (0xE05D, P::ContextMenu),
            (0xE01D, P::ControlRight),
            (0xE052, P::Insert),
            (0xE047, P::Home),
            (0xE049, P::PageUp),
            (0xE053, P::Delete),
            (0xE04F, P::End),
            (0xE051, P::PageDown),
            (0xE048, P::ArrowUp),
            (0xE04B, P::ArrowLeft),
            (0xE050, P::ArrowDown),
            (0xE04D, P::ArrowRight),
            (0xE045, P::NumLock),
            (0xE035, P::NumpadDivide),
            (0x37, P::NumpadMultiply),
            (0x4A, P::NumpadSubtract),
            (0x47, P::Numpad7),
            (0x48, P::Numpad8),
            (0x49, P::Numpad9),
            (0x4E, P::NumpadAdd),
            (0x4B, P::Numpad4),
            (0x4C, P::Numpad5),
            (0x4D, P::Numpad6),
            (0x4F, P::Numpad1),
            (0x50, P::Numpad2),
            (0x51, P::Numpad3),
            (0xE01C, P::NumpadEnter),
            (0x52, P::Numpad0),
            (0x53, P::NumpadDecimal),
            // ISO 105th key.
            (0x56, P::IntlBackslash),
        ]
    }

    #[test]
    fn scancode_table_covers_104_and_105_key_layouts() {
        let keys = full_size_keys();
        assert_eq!(keys.len(), 105);
        let distinct: BTreeSet<_> = keys.iter().map(|k| k.1).collect();
        assert_eq!(distinct.len(), 105, "every key is a different code");
        for (sc, want) in keys {
            assert_eq!(
                physical_from_scancode(sc),
                Some(want),
                "scan code {sc:#06x}"
            );
        }
    }

    #[test]
    fn scancode_table_extras_and_unknowns() {
        use PhysicalKey as P;
        assert_eq!(physical_from_scancode(0x54), Some(P::PrintScreen));
        assert_eq!(physical_from_scancode(0xE046), Some(P::Pause));
        assert_eq!(physical_from_scancode(0x73), Some(P::IntlRo));
        assert_eq!(physical_from_scancode(0x7D), Some(P::IntlYen));
        assert_eq!(physical_from_scancode(0x70), Some(P::KanaMode));
        assert_eq!(physical_from_scancode(0x79), Some(P::Convert));
        assert_eq!(physical_from_scancode(0x7B), Some(P::NonConvert));
        assert_eq!(physical_from_scancode(0xF1), Some(P::Lang2));
        assert_eq!(physical_from_scancode(0xF2), Some(P::Lang1));
        assert_eq!(physical_from_scancode(0x64), Some(P::F13));
        assert_eq!(physical_from_scancode(0x76), Some(P::F24));
        assert_eq!(physical_from_scancode(0), None);
        assert_eq!(physical_from_scancode(0xE02A), None);
        assert_eq!(physical_from_scancode(0x00FF), None);
    }

    #[test]
    fn named_keys_and_keypad() {
        let f = |sc: u16, ext: bool| KeyFlags {
            repeat: 1,
            scancode: if ext { 0xE000 | sc } else { sc },
            extended: ext,
            alt_down: false,
            was_down: false,
            released: false,
        };
        assert_eq!(named_key(vk::HOME, f(0x47, true)), Some(NamedKey::Home));
        assert_eq!(
            named_key(vk::HOME, f(0x47, false)),
            Some(NamedKey::Keypad(KeypadKey::Home))
        );
        assert_eq!(
            named_key(vk::RETURN, f(0x1C, true)),
            Some(NamedKey::Keypad(KeypadKey::Enter))
        );
        assert_eq!(named_key(vk::RETURN, f(0x1C, false)), Some(NamedKey::Enter));
        assert_eq!(
            named_key(vk::SHIFT, f(0x36, false)),
            Some(NamedKey::RightShift)
        );
        assert_eq!(
            named_key(vk::SHIFT, f(0x2A, false)),
            Some(NamedKey::LeftShift)
        );
        assert_eq!(
            named_key(vk::CONTROL, f(0x1D, true)),
            Some(NamedKey::RightControl)
        );
        assert_eq!(named_key(vk::MENU, f(0x38, true)), Some(NamedKey::RightAlt));
        assert_eq!(
            named_key(vk::F1 + 23, f(0x76, false)),
            Some(NamedKey::F(24))
        );
        assert_eq!(
            named_key(vk::NUMPAD0 + 7, f(0x47, false)),
            Some(NamedKey::Keypad(KeypadKey::Digit(7)))
        );
        assert_eq!(
            named_key(vk::CLEAR, f(0x4C, false)),
            Some(NamedKey::Keypad(KeypadKey::Begin))
        );
        assert_eq!(named_key(u16::from(b'A'), f(0x1E, false)), None);
    }

    #[test]
    fn altgr_versus_ctrl_alt() {
        let msg = |vkey, sc: u16, ext, released, time| KeyMsg {
            vk: vkey,
            flags: KeyFlags {
                repeat: 1,
                scancode: if ext { 0xE000 | sc } else { sc },
                extended: ext,
                alt_down: false,
                was_down: released,
                released,
            },
            time,
        };
        let fake = msg(vk::CONTROL, 0x1D, false, false, 100);
        let ralt = msg(vk::MENU, 0x38, true, false, 100);
        assert!(is_altgr_fake_ctrl(fake, Some(ralt)));
        // Release pair.
        let fake_up = msg(vk::CONTROL, 0x1D, false, true, 200);
        let ralt_up = msg(vk::MENU, 0x38, true, true, 200);
        assert!(is_altgr_fake_ctrl(fake_up, Some(ralt_up)));
        // A real Left Ctrl followed later by Right Alt: different time.
        assert!(!is_altgr_fake_ctrl(
            fake,
            Some(msg(vk::MENU, 0x38, true, false, 130))
        ));
        // Real Ctrl+Left Alt.
        assert!(!is_altgr_fake_ctrl(
            fake,
            Some(msg(vk::MENU, 0x38, false, false, 100))
        ));
        // Right Ctrl is never fake.
        assert!(!is_altgr_fake_ctrl(
            msg(vk::CONTROL, 0x1D, true, false, 100),
            Some(ralt)
        ));
        assert!(!is_altgr_fake_ctrl(fake, None));

        // Modifiers: AltGr held reports neither Ctrl nor Alt.
        let held = KeyStates {
            lctrl: true,
            ralt: true,
            ..KeyStates::default()
        };
        assert_eq!(modifiers(held, true), Modifiers::NONE);
        // The same key states from a real Ctrl+Right Alt (no AltGr layout).
        assert_eq!(modifiers(held, false), Modifiers::CTRL | Modifiers::ALT);
        // AltGr plus a real Left Alt keeps Alt.
        let both = KeyStates { lalt: true, ..held };
        assert_eq!(modifiers(both, true), Modifiers::ALT);
        let locks = KeyStates {
            caps_on: true,
            num_on: true,
            lwin: true,
            rshift: true,
            ..KeyStates::default()
        };
        assert_eq!(
            modifiers(locks, false),
            Modifiers::SHIFT | Modifiers::SUPER | Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK
        );
    }

    /// A fake layout: US letters and digits, plus a German-style dead
    /// circumflex on VK 0xDC and AltGr+Q = '@'.
    #[derive(Default)]
    struct FakeLayout {
        dead: Option<char>,
        state: KeyStates,
        translate_calls: usize,
    }

    impl FakeLayout {
        fn chars(&self, vkey: u16, shift: bool, ctrl: bool, altgr: bool) -> Translated {
            let c = match vkey {
                0x41..=0x5A => {
                    if altgr && vkey == 0x51 {
                        return Translated::Text("@".into());
                    }
                    let l = char::from(vkey as u8).to_ascii_lowercase();
                    if ctrl {
                        return Translated::Text(char::from(vkey as u8 - 0x40).to_string());
                    }
                    if shift { l.to_ascii_uppercase() } else { l }
                }
                0x31 => {
                    if shift {
                        '!'
                    } else {
                        '1'
                    }
                }
                0x60..=0x69 => char::from(b'0' + (vkey - 0x60) as u8),
                0xDC => return Translated::Dead('^'),
                0x20 => ' ',
                _ => return Translated::None,
            };
            Translated::Text(c.to_string())
        }
    }

    impl Layout for FakeLayout {
        fn translate(&mut self, vkey: u16, _sc: u16) -> Translated {
            self.translate_calls += 1;
            let s = self.state;
            let altgr = s.ralt && s.lctrl;
            let t = self.chars(
                vkey,
                s.lshift || s.rshift,
                (s.lctrl || s.rctrl) && !altgr,
                altgr,
            );
            match (self.dead.take(), t) {
                (None, Translated::Dead(c)) => {
                    self.dead = Some(c);
                    Translated::Dead(c)
                }
                (Some(_), Translated::Dead(c)) => Translated::Text(format!("{c}{c}")),
                (Some('^'), Translated::Text(s)) if s == "e" => Translated::Text("ê".into()),
                (Some(d), Translated::Text(s)) => Translated::Text(format!("{d}{s}")),
                (_, t) => t,
            }
        }
        fn peek(&mut self, vkey: u16, _sc: u16, shift: bool) -> Translated {
            assert!(self.dead.is_none(), "peek while a dead key is pending");
            self.chars(vkey, shift, false, false)
        }
        fn map_char(&mut self, vkey: u16) -> Option<char> {
            match vkey {
                0x41..=0x5A => Some(char::from(vkey as u8)),
                0xDC => Some('^'),
                _ => None,
            }
        }
    }

    fn press(sc: u16) -> KeyFlags {
        decode_key_lparam(lp(sc, false, false, false, 1))
    }

    #[test]
    fn alt_numpad_alt_space_alt_f4() {
        let down = press(0x4F);
        let up = decode_key_lparam(lp(0x4F, false, true, true, 1));
        let alt = KeyStates {
            lalt: true,
            num_on: true,
            ..KeyStates::default()
        };
        let none = KeyStates {
            num_on: true,
            ..KeyStates::default()
        };
        let mut a = AltNumpad::default();
        // Alt+Numpad1, Alt+Numpad6, Alt+Numpad5, release Alt: 'A'.
        assert_eq!(
            a.key(vk::MENU, press(0x38), alt, false),
            SystemKey::Terminal
        );
        assert_eq!(
            a.key(vk::MENU, press(0x38), alt, false),
            SystemKey::Terminal
        );
        for d in [1, 6, 5] {
            assert_eq!(
                a.key(vk::NUMPAD0 + d, down, alt, false),
                SystemKey::NumpadEntry
            );
            assert_eq!(
                a.key(vk::NUMPAD0 + d, up, alt, false),
                SystemKey::NumpadEntry
            );
        }
        // Held Alt auto-repeats in between without ending the sequence.
        assert_eq!(
            a.key(vk::MENU, press(0x38), alt, false),
            SystemKey::Terminal
        );
        let alt_up = decode_key_lparam(lp(0x38, false, true, true, 1));
        assert_eq!(
            a.key(vk::MENU, alt_up, none, false),
            SystemKey::NumpadCommit
        );
        assert_eq!(a.key(vk::MENU, alt_up, none, false), SystemKey::Terminal);
        // Another key ends the sequence; the Alt release is then plain.
        assert_eq!(
            a.key(vk::NUMPAD0 + 4, down, alt, false),
            SystemKey::NumpadEntry
        );
        assert_eq!(
            a.key(u16::from(b'X'), press(0x2D), alt, false),
            SystemKey::Terminal
        );
        assert_eq!(a.key(vk::MENU, alt_up, none, false), SystemKey::Terminal);
        // Not with Ctrl, Win, AltGr, or without Alt (Num Lock off gives
        // navigation VKs, which stay terminal keys).
        for k in [
            KeyStates { lctrl: true, ..alt },
            KeyStates { lwin: true, ..alt },
            none,
        ] {
            assert_eq!(a.key(vk::NUMPAD0 + 1, down, k, false), SystemKey::Terminal);
        }
        let altgr = KeyStates {
            ralt: true,
            lctrl: true,
            ..none
        };
        assert_eq!(
            a.key(vk::NUMPAD0 + 1, down, altgr, true),
            SystemKey::Terminal
        );
        assert_eq!(a.key(vk::END, down, alt, false), SystemKey::Terminal);
        // Focus loss drops a sequence.
        assert_eq!(
            a.key(vk::NUMPAD0 + 2, down, alt, false),
            SystemKey::NumpadEntry
        );
        a.reset();
        assert_eq!(a.key(vk::MENU, alt_up, none, false), SystemKey::Terminal);
        // Alt+Space opens the window menu; Shift+Alt+Space and
        // Ctrl+Alt+Space stay terminal keys.
        let space = press(0x39);
        assert_eq!(a.key(vk::SPACE, space, alt, false), SystemKey::WindowMenu);
        let space_up = decode_key_lparam(lp(0x39, false, true, true, 1));
        assert_eq!(a.key(vk::SPACE, space_up, alt, false), SystemKey::Default);
        let shift_alt = KeyStates {
            lshift: true,
            ..alt
        };
        assert_eq!(
            a.key(vk::SPACE, space, shift_alt, false),
            SystemKey::Terminal
        );
        let ctrl_alt = KeyStates { lctrl: true, ..alt };
        assert_eq!(
            a.key(vk::SPACE, space, ctrl_alt, false),
            SystemKey::Terminal
        );
        // Alt+F4 goes to default processing (closes), AltGr+F4 does not.
        assert_eq!(
            a.key(vk::F1 + 3, press(0x3E), alt, false),
            SystemKey::Default
        );
        assert_eq!(
            a.key(vk::F1 + 3, press(0x3E), altgr, true),
            SystemKey::Terminal
        );
    }

    #[test]
    fn letters_shift_and_ctrl() {
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        let out = t.translate(&mut l, 0x41, press(0x1E), KeyStates::default());
        assert_eq!(out.len(), 1);
        let e = &out[0].event;
        assert_eq!(e.key, Key::Char('a'));
        assert_eq!(e.shifted, Some('A'));
        assert_eq!(e.text, "a");
        assert_eq!(e.kind, KeyEventKind::Press);
        assert_eq!(out[0].physical, Some(PhysicalKey::KeyA));

        l.state.lshift = true;
        let st = l.state;
        let out = t.translate(&mut l, 0x41, press(0x1E), st);
        assert_eq!(out[0].event.key, Key::Char('a'));
        assert_eq!(out[0].event.text, "A");
        assert_eq!(out[0].event.mods, Modifiers::SHIFT);

        l.state = KeyStates {
            lctrl: true,
            ..KeyStates::default()
        };
        let st = l.state;
        let out = t.translate(&mut l, 0x41, press(0x1E), st);
        assert_eq!(out[0].event.key, Key::Char('a'));
        assert_eq!(out[0].event.text, "", "C0 controls are not text");
        assert_eq!(out[0].event.mods, Modifiers::CTRL);
    }

    #[test]
    fn dead_keys_compose_once() {
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        let out = t.translate(&mut l, 0xDC, press(0x29), KeyStates::default());
        assert_eq!(out[0].event.key, Key::Char('^'));
        assert_eq!(out[0].event.text, "", "a dead key types nothing yet");
        // The next key composes; peek is not called while the dead key is
        // pending (FakeLayout::peek asserts that).
        let out = t.translate(&mut l, 0x45, press(0x12), KeyStates::default());
        assert_eq!(out[0].event.key, Key::Char('e'));
        assert_eq!(out[0].event.text, "ê");
        assert_eq!(out[0].event.shifted, None);
        // Non-combining follow-up yields both characters.
        t.translate(&mut l, 0xDC, press(0x29), KeyStates::default());
        let out = t.translate(&mut l, 0x31, press(0x02), KeyStates::default());
        assert_eq!(out[0].event.text, "^1");
        assert_eq!(l.translate_calls, 4, "one consuming call per press");
        // Releases do not consume dead-key state.
        t.translate(&mut l, 0xDC, press(0x29), KeyStates::default());
        let up = decode_key_lparam(lp(0x29, false, true, true, 1));
        let out = t.translate(&mut l, 0xDC, up, KeyStates::default());
        assert_eq!(out[0].event.kind, KeyEventKind::Release);
        assert_eq!(l.translate_calls, 5);
    }

    #[test]
    fn altgr_character() {
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        t.fake_ctrl(false);
        l.state = KeyStates {
            lctrl: true,
            ralt: true,
            ..KeyStates::default()
        };
        let st = l.state;
        let out = t.translate(&mut l, 0x51, press(0x10), st);
        let e = &out[0].event;
        assert_eq!(e.key, Key::Char('q'));
        assert_eq!(e.text, "@");
        assert_eq!(e.mods, Modifiers::NONE);
        t.fake_ctrl(true);
        assert!(!t.altgr());
    }

    #[test]
    fn repeat_and_modifiers() {
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        let rep = decode_key_lparam(lp(0x1E, false, true, false, 3));
        let out = t.translate(&mut l, 0x41, rep, KeyStates::default());
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|k| k.event.kind == KeyEventKind::Repeat));
        let huge = decode_key_lparam(lp(0x1E, false, true, false, 1000));
        assert_eq!(
            t.translate(&mut l, 0x41, huge, KeyStates::default()).len(),
            32
        );
        // A held Shift auto-repeats: dropped.
        let shift_rep = decode_key_lparam(lp(0x2A, false, true, false, 1));
        assert!(
            t.translate(&mut l, vk::SHIFT, shift_rep, KeyStates::default())
                .is_empty()
        );
        let shift = t.translate(
            &mut l,
            vk::SHIFT,
            press(0x2A),
            KeyStates {
                lshift: true,
                ..KeyStates::default()
            },
        );
        assert_eq!(shift[0].event.key, Key::Named(NamedKey::LeftShift));
        assert_eq!(shift[0].event.mods, Modifiers::SHIFT);
        // IME and packet keys are not ours.
        assert!(
            t.translate(&mut l, vk::PROCESSKEY, press(0x1E), KeyStates::default())
                .is_empty()
        );
        assert!(
            t.translate(&mut l, vk::PACKET, press(0), KeyStates::default())
                .is_empty()
        );
    }

    #[test]
    fn keypad_text_and_navigation() {
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        let out = t.translate(
            &mut l,
            vk::NUMPAD0 + 5,
            press(0x4C),
            KeyStates {
                num_on: true,
                ..KeyStates::default()
            },
        );
        assert_eq!(
            out[0].event.key,
            Key::Named(NamedKey::Keypad(KeypadKey::Digit(5)))
        );
        assert_eq!(out[0].event.text, "5");
        assert_eq!(out[0].physical, Some(PhysicalKey::Numpad5));
        let ext = decode_key_lparam(lp(0x48, true, false, false, 1));
        let out = t.translate(&mut l, vk::UP, ext, KeyStates::default());
        assert_eq!(out[0].event.key, Key::Named(NamedKey::Up));
        assert_eq!(out[0].event.text, "");
        assert_eq!(out[0].physical, Some(PhysicalKey::ArrowUp));
    }

    #[test]
    fn every_function_vk_maps_and_unknown_vks_drop() {
        let mut seen = HashMap::new();
        for v in 0u16..=0xFF {
            if let Some(k) = named_key(v, press(0)) {
                seen.insert(v, k);
            }
        }
        for v in vk::F1..=vk::F24 {
            assert!(seen.contains_key(&v));
        }
        let mut t = KeyTranslator::default();
        let mut l = FakeLayout::default();
        // VK 0xFF with no scan code and no layout character: nothing.
        assert!(
            t.translate(&mut l, 0xFF, press(0), KeyStates::default())
                .is_empty()
        );
    }

    #[test]
    fn surrogate_pairs() {
        let mut a = Utf16Assembler::default();
        assert!(a.push(0xD83D).is_empty());
        assert_eq!(a.push(0xDC4D), vec!['\u{1F44D}']);
        assert_eq!(a.push(u16::from(b'x')), vec!['x']);
        // Lone low surrogate.
        assert_eq!(a.push(0xDC00), vec![char::REPLACEMENT_CHARACTER]);
        // High followed by a BMP character.
        assert!(a.push(0xD83D).is_empty());
        assert_eq!(
            a.push(u16::from(b'y')),
            vec![char::REPLACEMENT_CHARACTER, 'y']
        );
        // Two highs.
        a.push(0xD800);
        assert_eq!(a.push(0xD801), vec![char::REPLACEMENT_CHARACTER]);
        assert_eq!(a.push(0xDC00), vec!['\u{10400}']);
    }
}
