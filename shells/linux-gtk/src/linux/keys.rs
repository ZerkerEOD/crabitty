//! Platform-independent key tables and state for the GTK shell (renderer
//! spec section 9.1). Nothing here touches GTK, so all of it is unit tested
//! without a display.
//!
//! Sources: evdev codes are `linux/input-event-codes.h` (stable kernel
//! ABI); physical key names are the W3C UI Events `code` values
//! (<https://www.w3.org/TR/uievents-code/>), with the Linux column of its
//! "Code value tables"; keysym values are X11 `keysymdef.h` and
//! `XF86keysym.h` (also GDK's `gdkkeysyms.h`).

use std::collections::HashSet;

use crabitty_core::PhysicalKey;
use crabitty_core::input::{KeyEventKind, KeypadKey, Modifiers, NamedKey};

/// X11 and Wayland keycodes are evdev codes plus 8 (XKB's `evdev` keycodes
/// file; GDK reports the XKB keycode on both backends).
pub(crate) const XKB_EVDEV_OFFSET: u32 = 8;

/// `KEY_PLAYPAUSE`: the one media key whose keysym (`XF86AudioPlay`, shared
/// with `KEY_PLAYCD`) does not say whether it toggles.
pub(crate) const EVDEV_PLAYPAUSE: u32 = 164;

/// Maps a Linux evdev key code to its W3C physical key.
///
/// Covers the 104-key ANSI and 105-key ISO layouts, the JIS and Korean
/// extras, the numpad, F1 to F24, `Fn`, and the media keys of the W3C
/// "Media keys" section that [`PhysicalKey`] names (play/pause, stop,
/// next and previous track, mute, volume down and up), with the Linux
/// column of the W3C code value tables. Other media and browser keys have
/// no [`PhysicalKey`] variant and return `None`; their logical key comes
/// from the keysym ([`named_from_keysym`]).
pub(crate) fn physical_from_evdev(code: u32) -> Option<PhysicalKey> {
    use PhysicalKey as P;
    Some(match code {
        1 => P::Escape,
        2 => P::Digit1,
        3 => P::Digit2,
        4 => P::Digit3,
        5 => P::Digit4,
        6 => P::Digit5,
        7 => P::Digit6,
        8 => P::Digit7,
        9 => P::Digit8,
        10 => P::Digit9,
        11 => P::Digit0,
        12 => P::Minus,
        13 => P::Equal,
        14 => P::Backspace,
        15 => P::Tab,
        16 => P::KeyQ,
        17 => P::KeyW,
        18 => P::KeyE,
        19 => P::KeyR,
        20 => P::KeyT,
        21 => P::KeyY,
        22 => P::KeyU,
        23 => P::KeyI,
        24 => P::KeyO,
        25 => P::KeyP,
        26 => P::BracketLeft,
        27 => P::BracketRight,
        28 => P::Enter,
        29 => P::ControlLeft,
        30 => P::KeyA,
        31 => P::KeyS,
        32 => P::KeyD,
        33 => P::KeyF,
        34 => P::KeyG,
        35 => P::KeyH,
        36 => P::KeyJ,
        37 => P::KeyK,
        38 => P::KeyL,
        39 => P::Semicolon,
        40 => P::Quote,
        41 => P::Backquote,
        42 => P::ShiftLeft,
        43 => P::Backslash,
        44 => P::KeyZ,
        45 => P::KeyX,
        46 => P::KeyC,
        47 => P::KeyV,
        48 => P::KeyB,
        49 => P::KeyN,
        50 => P::KeyM,
        51 => P::Comma,
        52 => P::Period,
        53 => P::Slash,
        54 => P::ShiftRight,
        55 => P::NumpadMultiply,
        56 => P::AltLeft,
        57 => P::Space,
        58 => P::CapsLock,
        59 => P::F1,
        60 => P::F2,
        61 => P::F3,
        62 => P::F4,
        63 => P::F5,
        64 => P::F6,
        65 => P::F7,
        66 => P::F8,
        67 => P::F9,
        68 => P::F10,
        69 => P::NumLock,
        70 => P::ScrollLock,
        71 => P::Numpad7,
        72 => P::Numpad8,
        73 => P::Numpad9,
        74 => P::NumpadSubtract,
        75 => P::Numpad4,
        76 => P::Numpad5,
        77 => P::Numpad6,
        78 => P::NumpadAdd,
        79 => P::Numpad1,
        80 => P::Numpad2,
        81 => P::Numpad3,
        82 => P::Numpad0,
        83 => P::NumpadDecimal,
        // 84 is unassigned.
        85 => P::Lang5,         // KEY_ZENKAKUHANKAKU
        86 => P::IntlBackslash, // KEY_102ND, the extra ISO key
        87 => P::F11,
        88 => P::F12,
        89 => P::IntlRo,
        90 => P::Lang3,       // KEY_KATAKANA
        91 => P::Lang4,       // KEY_HIRAGANA
        92 => P::Convert,     // KEY_HENKAN
        93 => P::KanaMode,    // KEY_KATAKANAHIRAGANA
        94 => P::NonConvert,  // KEY_MUHENKAN
        95 => P::NumpadComma, // KEY_KPJPCOMMA
        96 => P::NumpadEnter,
        97 => P::ControlRight,
        98 => P::NumpadDivide,
        99 => P::PrintScreen, // KEY_SYSRQ
        100 => P::AltRight,
        102 => P::Home,
        103 => P::ArrowUp,
        104 => P::PageUp,
        105 => P::ArrowLeft,
        106 => P::ArrowRight,
        107 => P::End,
        108 => P::ArrowDown,
        109 => P::PageDown,
        110 => P::Insert,
        111 => P::Delete,
        113 => P::AudioVolumeMute, // KEY_MUTE
        114 => P::AudioVolumeDown, // KEY_VOLUMEDOWN
        115 => P::AudioVolumeUp,   // KEY_VOLUMEUP
        117 => P::NumpadEqual,
        119 => P::Pause,
        121 => P::NumpadComma,
        122 => P::Lang1, // KEY_HANGEUL
        123 => P::Lang2, // KEY_HANJA
        124 => P::IntlYen,
        125 => P::MetaLeft,
        126 => P::MetaRight,
        127 => P::ContextMenu, // KEY_COMPOSE: the Menu key on PC keyboards
        138 => P::Help,
        163 => P::MediaTrackNext,     // KEY_NEXTSONG
        164 => P::MediaPlayPause,     // KEY_PLAYPAUSE
        165 => P::MediaTrackPrevious, // KEY_PREVIOUSSONG
        166 => P::MediaStop,          // KEY_STOPCD
        183 => P::F13,
        184 => P::F14,
        185 => P::F15,
        186 => P::F16,
        187 => P::F17,
        188 => P::F18,
        189 => P::F19,
        190 => P::F20,
        191 => P::F21,
        192 => P::F22,
        193 => P::F23,
        194 => P::F24,
        464 => P::Fn, // KEY_FN
        _ => return None,
    })
}

/// Keysym values used below (`keysymdef.h`, `XF86keysym.h`).
#[allow(missing_docs)]
pub(crate) mod sym {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const PAUSE: u32 = 0xff13;
    pub const SCROLL_LOCK: u32 = 0xff14;
    pub const ESCAPE: u32 = 0xff1b;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const PRINT: u32 = 0xff61;
    pub const INSERT: u32 = 0xff63;
    pub const MENU: u32 = 0xff67;
    pub const NUM_LOCK: u32 = 0xff7f;
    pub const KP_ENTER: u32 = 0xff8d;
    pub const KP_HOME: u32 = 0xff95;
    pub const KP_LEFT: u32 = 0xff96;
    pub const KP_UP: u32 = 0xff97;
    pub const KP_RIGHT: u32 = 0xff98;
    pub const KP_DOWN: u32 = 0xff99;
    pub const KP_PAGE_UP: u32 = 0xff9a;
    pub const KP_PAGE_DOWN: u32 = 0xff9b;
    pub const KP_END: u32 = 0xff9c;
    pub const KP_BEGIN: u32 = 0xff9d;
    pub const KP_INSERT: u32 = 0xff9e;
    pub const KP_DELETE: u32 = 0xff9f;
    pub const KP_MULTIPLY: u32 = 0xffaa;
    pub const KP_ADD: u32 = 0xffab;
    pub const KP_SEPARATOR: u32 = 0xffac;
    pub const KP_SUBTRACT: u32 = 0xffad;
    pub const KP_DECIMAL: u32 = 0xffae;
    pub const KP_DIVIDE: u32 = 0xffaf;
    pub const KP_0: u32 = 0xffb0;
    pub const KP_9: u32 = 0xffb9;
    pub const KP_EQUAL: u32 = 0xffbd;
    pub const F1: u32 = 0xffbe;
    pub const F35: u32 = 0xffe0;
    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const META_L: u32 = 0xffe7;
    pub const META_R: u32 = 0xffe8;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;
    pub const HYPER_L: u32 = 0xffed;
    pub const HYPER_R: u32 = 0xffee;
    pub const DELETE: u32 = 0xffff;
    pub const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
    pub const ISO_LEVEL5_SHIFT: u32 = 0xfe11;
    pub const ISO_LEFT_TAB: u32 = 0xfe20;
    pub const AUDIO_LOWER_VOLUME: u32 = 0x1008_ff11;
    pub const AUDIO_MUTE: u32 = 0x1008_ff12;
    pub const AUDIO_RAISE_VOLUME: u32 = 0x1008_ff13;
    pub const AUDIO_PLAY: u32 = 0x1008_ff14;
    pub const AUDIO_STOP: u32 = 0x1008_ff15;
    pub const AUDIO_PREV: u32 = 0x1008_ff16;
    pub const AUDIO_NEXT: u32 = 0x1008_ff17;
    pub const AUDIO_RECORD: u32 = 0x1008_ff1c;
    pub const AUDIO_PAUSE: u32 = 0x1008_ff31;
    pub const AUDIO_REWIND: u32 = 0x1008_ff3e;
    pub const AUDIO_FORWARD: u32 = 0x1008_ff97;
}

/// The functional key a keysym names, if it is one. `evdev` is the
/// hardware key (used only to tell `KEY_PLAYPAUSE` from `KEY_PLAYCD`).
pub(crate) fn named_from_keysym(keysym: u32, evdev: Option<u32>) -> Option<NamedKey> {
    use KeypadKey as K;
    use NamedKey as N;
    Some(match keysym {
        sym::ESCAPE => N::Escape,
        sym::RETURN => N::Enter,
        sym::TAB | sym::ISO_LEFT_TAB => N::Tab,
        sym::BACKSPACE => N::Backspace,
        sym::INSERT => N::Insert,
        sym::DELETE => N::Delete,
        sym::LEFT => N::Left,
        sym::RIGHT => N::Right,
        sym::UP => N::Up,
        sym::DOWN => N::Down,
        sym::PAGE_UP => N::PageUp,
        sym::PAGE_DOWN => N::PageDown,
        sym::HOME => N::Home,
        sym::END => N::End,
        sym::CAPS_LOCK => N::CapsLock,
        sym::SCROLL_LOCK => N::ScrollLock,
        sym::NUM_LOCK => N::NumLock,
        sym::PRINT => N::PrintScreen,
        sym::PAUSE => N::Pause,
        sym::MENU => N::Menu,
        s @ sym::F1..=sym::F35 => N::F((s - sym::F1 + 1) as u8),
        s @ sym::KP_0..=sym::KP_9 => N::Keypad(K::Digit((s - sym::KP_0) as u8)),
        sym::KP_DECIMAL => N::Keypad(K::Decimal),
        sym::KP_DIVIDE => N::Keypad(K::Divide),
        sym::KP_MULTIPLY => N::Keypad(K::Multiply),
        sym::KP_SUBTRACT => N::Keypad(K::Subtract),
        sym::KP_ADD => N::Keypad(K::Add),
        sym::KP_ENTER => N::Keypad(K::Enter),
        sym::KP_EQUAL => N::Keypad(K::Equal),
        sym::KP_SEPARATOR => N::Keypad(K::Separator),
        sym::KP_LEFT => N::Keypad(K::Left),
        sym::KP_RIGHT => N::Keypad(K::Right),
        sym::KP_UP => N::Keypad(K::Up),
        sym::KP_DOWN => N::Keypad(K::Down),
        sym::KP_PAGE_UP => N::Keypad(K::PageUp),
        sym::KP_PAGE_DOWN => N::Keypad(K::PageDown),
        sym::KP_HOME => N::Keypad(K::Home),
        sym::KP_END => N::Keypad(K::End),
        sym::KP_INSERT => N::Keypad(K::Insert),
        sym::KP_DELETE => N::Keypad(K::Delete),
        sym::KP_BEGIN => N::Keypad(K::Begin),
        sym::AUDIO_PLAY if evdev == Some(EVDEV_PLAYPAUSE) => N::MediaPlayPause,
        sym::AUDIO_PLAY => N::MediaPlay,
        sym::AUDIO_PAUSE => N::MediaPause,
        sym::AUDIO_STOP => N::MediaStop,
        sym::AUDIO_FORWARD => N::MediaFastForward,
        sym::AUDIO_REWIND => N::MediaRewind,
        sym::AUDIO_NEXT => N::MediaTrackNext,
        sym::AUDIO_PREV => N::MediaTrackPrevious,
        sym::AUDIO_RECORD => N::MediaRecord,
        sym::AUDIO_LOWER_VOLUME => N::LowerVolume,
        sym::AUDIO_RAISE_VOLUME => N::RaiseVolume,
        sym::AUDIO_MUTE => N::MuteVolume,
        sym::SHIFT_L => N::LeftShift,
        sym::SHIFT_R => N::RightShift,
        sym::CONTROL_L => N::LeftControl,
        sym::CONTROL_R => N::RightControl,
        sym::ALT_L => N::LeftAlt,
        sym::ALT_R => N::RightAlt,
        sym::SUPER_L => N::LeftSuper,
        sym::SUPER_R => N::RightSuper,
        sym::HYPER_L => N::LeftHyper,
        sym::HYPER_R => N::RightHyper,
        sym::META_L => N::LeftMeta,
        sym::META_R => N::RightMeta,
        sym::ISO_LEVEL3_SHIFT => N::IsoLevel3Shift,
        sym::ISO_LEVEL5_SHIFT => N::IsoLevel5Shift,
        _ => return None,
    })
}

/// GDK modifier bits (`GdkModifierType`, stable since GTK 4.0).
#[allow(missing_docs)]
pub(crate) mod gdk_mask {
    pub const SHIFT: u32 = 1 << 0;
    pub const LOCK: u32 = 1 << 1;
    pub const CONTROL: u32 = 1 << 2;
    pub const ALT: u32 = 1 << 3;
    pub const SUPER: u32 = 1 << 26;
    pub const HYPER: u32 = 1 << 27;
    pub const META: u32 = 1 << 28;
}

/// GDK modifier state (raw `GdkModifierType` bits) plus Num Lock, which
/// GDK 4 reports through the keyboard device instead of the mask, to the
/// core's modifiers.
pub(crate) fn modifiers_from_gdk(bits: u32, num_lock: bool) -> Modifiers {
    let pairs = [
        (gdk_mask::SHIFT, Modifiers::SHIFT),
        (gdk_mask::CONTROL, Modifiers::CTRL),
        (gdk_mask::ALT, Modifiers::ALT),
        (gdk_mask::SUPER, Modifiers::SUPER),
        (gdk_mask::HYPER, Modifiers::HYPER),
        (gdk_mask::META, Modifiers::META),
        (gdk_mask::LOCK, Modifiers::CAPS_LOCK),
    ];
    let mut m = Modifiers::NONE;
    for (g, c) in pairs {
        if bits & g != 0 {
            m = m | c;
        }
    }
    if num_lock {
        m = m | Modifiers::NUM_LOCK;
    }
    m
}

/// The modifier bit a modifier key itself controls, and its physical twin
/// on the other side of the keyboard.
fn modifier_of(key: PhysicalKey) -> Option<(Modifiers, PhysicalKey)> {
    use PhysicalKey as P;
    Some(match key {
        P::ShiftLeft => (Modifiers::SHIFT, P::ShiftRight),
        P::ShiftRight => (Modifiers::SHIFT, P::ShiftLeft),
        P::ControlLeft => (Modifiers::CTRL, P::ControlRight),
        P::ControlRight => (Modifiers::CTRL, P::ControlLeft),
        P::AltLeft => (Modifiers::ALT, P::AltRight),
        P::AltRight => (Modifiers::ALT, P::AltLeft),
        P::MetaLeft => (Modifiers::SUPER, P::MetaRight),
        P::MetaRight => (Modifiers::SUPER, P::MetaLeft),
        _ => return None,
    })
}

/// Which keys are down, to tell auto-repeat from a new press (GTK emits
/// `key-pressed` again for repeats without marking them) and to compute
/// the modifier state after a modifier key event (vt-core's `KeyEvent::mods`
/// is the state *after* the event for modifier keys; GDK reports the state
/// before it).
#[derive(Debug, Default)]
pub(crate) struct KeyTracker {
    down: HashSet<u32>,
    down_physical: HashSet<PhysicalKey>,
}

impl KeyTracker {
    /// Records a press and says whether it is a first press or a repeat.
    pub(crate) fn press(&mut self, keycode: u32, physical: Option<PhysicalKey>) -> KeyEventKind {
        if let Some(p) = physical {
            self.down_physical.insert(p);
        }
        if self.down.insert(keycode) {
            KeyEventKind::Press
        } else {
            KeyEventKind::Repeat
        }
    }

    /// Records a release.
    pub(crate) fn release(&mut self, keycode: u32, physical: Option<PhysicalKey>) {
        self.down.remove(&keycode);
        if let Some(p) = physical {
            self.down_physical.remove(&p);
        }
    }

    /// Forgets every key (focus lost: releases go elsewhere).
    pub(crate) fn clear(&mut self) {
        self.down.clear();
        self.down_physical.clear();
    }

    /// The modifier state after `kind` of `key`, given the state GDK
    /// reported (before the event). Call after [`press`](Self::press) or
    /// [`release`](Self::release) so the tracker reflects the event.
    pub(crate) fn mods_after(
        &self,
        key: Option<PhysicalKey>,
        kind: KeyEventKind,
        before: Modifiers,
    ) -> Modifiers {
        let Some((bit, twin)) = key.and_then(modifier_of) else {
            return before;
        };
        match kind {
            KeyEventKind::Press | KeyEventKind::Repeat => before | bit,
            KeyEventKind::Release if self.down_physical.contains(&twin) => before | bit,
            KeyEventKind::Release => Modifiers(before.0 & !bit.0),
        }
    }
}

/// Where a scroll amount came from (`GdkScrollUnit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollUnit {
    /// Wheel notches; high-resolution wheels send fractions of a notch.
    Wheel,
    /// Surface pixels in logical units (touchpads, precise devices).
    Pixels,
}

/// Turns GTK scroll deltas into [`crabitty_core::ScrollInput::lines`].
///
/// - Wheel: fractions of a notch (high-resolution wheels) are accumulated
///   and only whole notches are emitted, each worth `scroll_lines` lines,
///   so mouse reporting never sees a partial wheel click.
/// - Pixels: converted to physical pixels with the scale and divided by
///   the cell height; emitted as fractional lines (the core anchors the
///   viewport and accumulates the remainder itself).
/// - A change of direction drops any partial notch; so does the end of a
///   scroll gesture ([`reset`](Self::reset)).
///
/// GTK's `dy` is positive downwards (towards newer output); the result is
/// positive upwards, as `ScrollInput` defines it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScrollAccumulator {
    partial_notches: f64,
}

impl ScrollAccumulator {
    /// Feeds one GTK delta; returns the lines to emit, if any.
    pub(crate) fn feed(
        &mut self,
        unit: ScrollUnit,
        dy: f64,
        scroll_lines: u16,
        scale: f64,
        cell_height: u16,
    ) -> Option<f64> {
        if !dy.is_finite() || dy == 0.0 {
            return None;
        }
        let up = -dy;
        match unit {
            ScrollUnit::Wheel => {
                if self.partial_notches != 0.0 && self.partial_notches.signum() != up.signum() {
                    self.partial_notches = 0.0;
                }
                self.partial_notches += up;
                let whole = self.partial_notches.trunc();
                if whole == 0.0 {
                    return None;
                }
                self.partial_notches -= whole;
                Some(whole * f64::from(scroll_lines.max(1)))
            }
            ScrollUnit::Pixels => {
                self.partial_notches = 0.0;
                let cell = f64::from(cell_height.max(1));
                Some(up * scale.max(f64::MIN_POSITIVE) / cell)
            }
        }
    }

    /// Drops any partial notch (scroll gesture ended).
    pub(crate) fn reset(&mut self) {
        self.partial_notches = 0.0;
    }
}

/// Converts the IME's caret position (in characters) to a byte offset into
/// `text`, clamped to its length.
pub(crate) fn char_to_byte_offset(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(byte, _)| byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key of a 105-key ISO board (104-key ANSI plus `IntlBackslash`),
    /// by evdev code, with its W3C name.
    const PC105: &[(u32, PhysicalKey)] = {
        use PhysicalKey as P;
        &[
            (1, P::Escape),
            (59, P::F1),
            (60, P::F2),
            (61, P::F3),
            (62, P::F4),
            (63, P::F5),
            (64, P::F6),
            (65, P::F7),
            (66, P::F8),
            (67, P::F9),
            (68, P::F10),
            (87, P::F11),
            (88, P::F12),
            (99, P::PrintScreen),
            (70, P::ScrollLock),
            (119, P::Pause),
            (41, P::Backquote),
            (2, P::Digit1),
            (3, P::Digit2),
            (4, P::Digit3),
            (5, P::Digit4),
            (6, P::Digit5),
            (7, P::Digit6),
            (8, P::Digit7),
            (9, P::Digit8),
            (10, P::Digit9),
            (11, P::Digit0),
            (12, P::Minus),
            (13, P::Equal),
            (14, P::Backspace),
            (15, P::Tab),
            (16, P::KeyQ),
            (17, P::KeyW),
            (18, P::KeyE),
            (19, P::KeyR),
            (20, P::KeyT),
            (21, P::KeyY),
            (22, P::KeyU),
            (23, P::KeyI),
            (24, P::KeyO),
            (25, P::KeyP),
            (26, P::BracketLeft),
            (27, P::BracketRight),
            (43, P::Backslash),
            (58, P::CapsLock),
            (30, P::KeyA),
            (31, P::KeyS),
            (32, P::KeyD),
            (33, P::KeyF),
            (34, P::KeyG),
            (35, P::KeyH),
            (36, P::KeyJ),
            (37, P::KeyK),
            (38, P::KeyL),
            (39, P::Semicolon),
            (40, P::Quote),
            (28, P::Enter),
            (42, P::ShiftLeft),
            (86, P::IntlBackslash),
            (44, P::KeyZ),
            (45, P::KeyX),
            (46, P::KeyC),
            (47, P::KeyV),
            (48, P::KeyB),
            (49, P::KeyN),
            (50, P::KeyM),
            (51, P::Comma),
            (52, P::Period),
            (53, P::Slash),
            (54, P::ShiftRight),
            (29, P::ControlLeft),
            (125, P::MetaLeft),
            (56, P::AltLeft),
            (57, P::Space),
            (100, P::AltRight),
            (126, P::MetaRight),
            (127, P::ContextMenu),
            (97, P::ControlRight),
            (110, P::Insert),
            (102, P::Home),
            (104, P::PageUp),
            (111, P::Delete),
            (107, P::End),
            (109, P::PageDown),
            (103, P::ArrowUp),
            (105, P::ArrowLeft),
            (108, P::ArrowDown),
            (106, P::ArrowRight),
            (69, P::NumLock),
            (98, P::NumpadDivide),
            (55, P::NumpadMultiply),
            (74, P::NumpadSubtract),
            (71, P::Numpad7),
            (72, P::Numpad8),
            (73, P::Numpad9),
            (78, P::NumpadAdd),
            (75, P::Numpad4),
            (76, P::Numpad5),
            (77, P::Numpad6),
            (79, P::Numpad1),
            (80, P::Numpad2),
            (81, P::Numpad3),
            (96, P::NumpadEnter),
            (82, P::Numpad0),
            (83, P::NumpadDecimal),
        ]
    };

    #[test]
    fn pc105_layout_is_complete_and_exact() {
        assert_eq!(PC105.len(), 105, "a 105-key board has 105 keys");
        let mut seen = HashSet::new();
        for &(code, key) in PC105 {
            assert_eq!(physical_from_evdev(code), Some(key), "evdev {code}");
            assert!(seen.insert(key), "{key:?} listed twice");
        }
    }

    #[test]
    fn extra_keys_and_gaps() {
        use PhysicalKey as P;
        for (code, key) in [
            (89, P::IntlRo),
            (124, P::IntlYen),
            (92, P::Convert),
            (94, P::NonConvert),
            (93, P::KanaMode),
            (122, P::Lang1),
            (123, P::Lang2),
            (121, P::NumpadComma),
            (95, P::NumpadComma),
            (117, P::NumpadEqual),
            (138, P::Help),
            (464, P::Fn),
            (85, P::Lang5),
            (90, P::Lang3),
            (91, P::Lang4),
            (113, P::AudioVolumeMute),
            (114, P::AudioVolumeDown),
            (115, P::AudioVolumeUp),
            (163, P::MediaTrackNext),
            (164, P::MediaPlayPause),
            (165, P::MediaTrackPrevious),
            (166, P::MediaStop),
        ] {
            assert_eq!(physical_from_evdev(code), Some(key), "evdev {code}");
        }
        for (i, code) in (183..=194).enumerate() {
            let key = physical_from_evdev(code).expect("F13-F24");
            assert_eq!(format!("{key:?}"), format!("F{}", 13 + i));
        }
        // Unassigned, and keys PhysicalKey cannot name (KEY_PLAYCD,
        // KEY_PAUSECD, KEY_FASTFORWARD, KEY_REWIND, KEY_RECORD).
        for code in [0, 84, 200, 201, 208, 168, 167, 999] {
            assert_eq!(physical_from_evdev(code), None, "evdev {code}");
        }
    }

    #[test]
    fn every_physical_key_is_reachable() {
        let reachable: HashSet<_> = (0..1024).filter_map(physical_from_evdev).collect();
        // Every one of the enum's 138 variants (50 writing-system, 22
        // functional, 7 control-pad, 4 arrow, 19 numpad, 29 function
        // section, 7 media) has an evdev code.
        assert_eq!(reachable.len(), 138);
    }

    #[test]
    fn functional_keysyms() {
        use KeypadKey as K;
        use NamedKey as N;
        let cases = [
            (sym::ESCAPE, N::Escape),
            (sym::RETURN, N::Enter),
            (sym::ISO_LEFT_TAB, N::Tab),
            (sym::F1, N::F(1)),
            (sym::F1 + 11, N::F(12)),
            (sym::F35, N::F(35)),
            (sym::KP_0 + 7, N::Keypad(K::Digit(7))),
            (sym::KP_ENTER, N::Keypad(K::Enter)),
            (sym::KP_BEGIN, N::Keypad(K::Begin)),
            (sym::KP_PAGE_DOWN, N::Keypad(K::PageDown)),
            (sym::MENU, N::Menu),
            (sym::ISO_LEVEL3_SHIFT, N::IsoLevel3Shift),
        ];
        for (s, k) in cases {
            assert_eq!(named_from_keysym(s, None), Some(k), "{s:#x}");
        }
        assert_eq!(named_from_keysym(u32::from('a'), None), None);
        assert_eq!(named_from_keysym(0x20, None), None);
    }

    #[test]
    fn media_keys() {
        use NamedKey as N;
        let cases = [
            (sym::AUDIO_PLAY, Some(207), N::MediaPlay),
            (sym::AUDIO_PLAY, Some(EVDEV_PLAYPAUSE), N::MediaPlayPause),
            (sym::AUDIO_PAUSE, None, N::MediaPause),
            (sym::AUDIO_STOP, None, N::MediaStop),
            (sym::AUDIO_FORWARD, None, N::MediaFastForward),
            (sym::AUDIO_REWIND, None, N::MediaRewind),
            (sym::AUDIO_NEXT, None, N::MediaTrackNext),
            (sym::AUDIO_PREV, None, N::MediaTrackPrevious),
            (sym::AUDIO_RECORD, None, N::MediaRecord),
            (sym::AUDIO_LOWER_VOLUME, None, N::LowerVolume),
            (sym::AUDIO_RAISE_VOLUME, None, N::RaiseVolume),
            (sym::AUDIO_MUTE, None, N::MuteVolume),
        ];
        for (s, ev, k) in cases {
            assert_eq!(named_from_keysym(s, ev), Some(k), "{s:#x}");
        }
    }

    /// The hand-written keysym values agree with GDK's own name table
    /// (`gdk_keyval_from_name`, no display needed).
    #[test]
    fn keysym_values_match_gdk() {
        use gtk4::glib::translate::IntoGlib;
        let names = [
            ("Escape", sym::ESCAPE),
            ("Return", sym::RETURN),
            ("Tab", sym::TAB),
            ("ISO_Left_Tab", sym::ISO_LEFT_TAB),
            ("BackSpace", sym::BACKSPACE),
            ("Insert", sym::INSERT),
            ("Delete", sym::DELETE),
            ("Home", sym::HOME),
            ("End", sym::END),
            ("Page_Up", sym::PAGE_UP),
            ("Page_Down", sym::PAGE_DOWN),
            ("Left", sym::LEFT),
            ("Up", sym::UP),
            ("Right", sym::RIGHT),
            ("Down", sym::DOWN),
            ("Print", sym::PRINT),
            ("Pause", sym::PAUSE),
            ("Scroll_Lock", sym::SCROLL_LOCK),
            ("Num_Lock", sym::NUM_LOCK),
            ("Caps_Lock", sym::CAPS_LOCK),
            ("Menu", sym::MENU),
            ("F1", sym::F1),
            ("F35", sym::F35),
            ("KP_0", sym::KP_0),
            ("KP_9", sym::KP_9),
            ("KP_Enter", sym::KP_ENTER),
            ("KP_Home", sym::KP_HOME),
            ("KP_Left", sym::KP_LEFT),
            ("KP_Up", sym::KP_UP),
            ("KP_Right", sym::KP_RIGHT),
            ("KP_Down", sym::KP_DOWN),
            ("KP_Page_Up", sym::KP_PAGE_UP),
            ("KP_Page_Down", sym::KP_PAGE_DOWN),
            ("KP_End", sym::KP_END),
            ("KP_Begin", sym::KP_BEGIN),
            ("KP_Insert", sym::KP_INSERT),
            ("KP_Delete", sym::KP_DELETE),
            ("KP_Multiply", sym::KP_MULTIPLY),
            ("KP_Add", sym::KP_ADD),
            ("KP_Separator", sym::KP_SEPARATOR),
            ("KP_Subtract", sym::KP_SUBTRACT),
            ("KP_Decimal", sym::KP_DECIMAL),
            ("KP_Divide", sym::KP_DIVIDE),
            ("KP_Equal", sym::KP_EQUAL),
            ("Shift_L", sym::SHIFT_L),
            ("Shift_R", sym::SHIFT_R),
            ("Control_L", sym::CONTROL_L),
            ("Control_R", sym::CONTROL_R),
            ("Meta_L", sym::META_L),
            ("Meta_R", sym::META_R),
            ("Alt_L", sym::ALT_L),
            ("Alt_R", sym::ALT_R),
            ("Super_L", sym::SUPER_L),
            ("Super_R", sym::SUPER_R),
            ("Hyper_L", sym::HYPER_L),
            ("Hyper_R", sym::HYPER_R),
            ("ISO_Level3_Shift", sym::ISO_LEVEL3_SHIFT),
            ("ISO_Level5_Shift", sym::ISO_LEVEL5_SHIFT),
            ("XF86AudioLowerVolume", sym::AUDIO_LOWER_VOLUME),
            ("XF86AudioMute", sym::AUDIO_MUTE),
            ("XF86AudioRaiseVolume", sym::AUDIO_RAISE_VOLUME),
            ("XF86AudioPlay", sym::AUDIO_PLAY),
            ("XF86AudioStop", sym::AUDIO_STOP),
            ("XF86AudioPrev", sym::AUDIO_PREV),
            ("XF86AudioNext", sym::AUDIO_NEXT),
            ("XF86AudioRecord", sym::AUDIO_RECORD),
            ("XF86AudioPause", sym::AUDIO_PAUSE),
            ("XF86AudioRewind", sym::AUDIO_REWIND),
            ("XF86AudioForward", sym::AUDIO_FORWARD),
        ];
        for (name, value) in names {
            let k = gtk4::gdk::Key::from_name(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(k.into_glib(), value, "{name}");
        }
    }

    #[test]
    fn gdk_modifier_bits_match_gdk() {
        use gtk4::gdk::ModifierType as M;
        assert_eq!(M::SHIFT_MASK.bits(), gdk_mask::SHIFT);
        assert_eq!(M::LOCK_MASK.bits(), gdk_mask::LOCK);
        assert_eq!(M::CONTROL_MASK.bits(), gdk_mask::CONTROL);
        assert_eq!(M::ALT_MASK.bits(), gdk_mask::ALT);
        assert_eq!(M::SUPER_MASK.bits(), gdk_mask::SUPER);
        assert_eq!(M::HYPER_MASK.bits(), gdk_mask::HYPER);
        assert_eq!(M::META_MASK.bits(), gdk_mask::META);
    }

    #[test]
    fn modifier_mapping() {
        assert_eq!(modifiers_from_gdk(0, false), Modifiers::NONE);
        assert_eq!(
            modifiers_from_gdk(gdk_mask::SHIFT | gdk_mask::CONTROL, false),
            Modifiers::SHIFT | Modifiers::CTRL
        );
        assert_eq!(
            modifiers_from_gdk(
                gdk_mask::ALT | gdk_mask::SUPER | gdk_mask::HYPER | gdk_mask::META,
                false
            ),
            Modifiers::ALT | Modifiers::SUPER | Modifiers::HYPER | Modifiers::META
        );
        assert_eq!(
            modifiers_from_gdk(gdk_mask::LOCK, true),
            Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK
        );
        // Button and other bits are ignored.
        assert_eq!(modifiers_from_gdk(1 << 8 | 1 << 9, false), Modifiers::NONE);
    }

    #[test]
    fn repeat_detection_and_modifier_state_after_event() {
        use PhysicalKey as P;
        let mut t = KeyTracker::default();
        let a = Some(P::KeyA);
        assert_eq!(t.press(38, a), KeyEventKind::Press);
        assert_eq!(t.press(38, a), KeyEventKind::Repeat);
        t.release(38, a);
        assert_eq!(t.press(38, a), KeyEventKind::Press);

        // Shift pressed: state after includes Shift.
        let ls = Some(P::ShiftLeft);
        let rs = Some(P::ShiftRight);
        t.press(50, ls);
        assert_eq!(
            t.mods_after(ls, KeyEventKind::Press, Modifiers::NONE),
            Modifiers::SHIFT
        );
        // Both shifts down, release one: Shift still held.
        t.press(62, rs);
        t.release(50, ls);
        assert_eq!(
            t.mods_after(ls, KeyEventKind::Release, Modifiers::SHIFT),
            Modifiers::SHIFT
        );
        // Release the other: gone, other bits kept.
        t.release(62, rs);
        assert_eq!(
            t.mods_after(
                rs,
                KeyEventKind::Release,
                Modifiers::SHIFT | Modifiers::CAPS_LOCK
            ),
            Modifiers::CAPS_LOCK
        );
        // Non-modifier keys report GDK's state unchanged.
        assert_eq!(
            t.mods_after(a, KeyEventKind::Press, Modifiers::CTRL),
            Modifiers::CTRL
        );
        t.clear();
        assert_eq!(t.press(38, a), KeyEventKind::Press);
    }

    #[test]
    fn wheel_notches_accumulate_to_whole_clicks() {
        let mut s = ScrollAccumulator::default();
        // A plain wheel: one notch down = 3 lines towards newer output.
        assert_eq!(s.feed(ScrollUnit::Wheel, 1.0, 3, 1.0, 17), Some(-3.0));
        assert_eq!(s.feed(ScrollUnit::Wheel, -2.0, 3, 1.0, 17), Some(6.0));
        // A high-resolution wheel: quarter notches.
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.25, 3, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.25, 3, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.25, 3, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.25, 3, 1.0, 17), Some(3.0));
        // Reversing drops the partial notch.
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.5, 1, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, 0.75, 1, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, 0.25, 1, 1.0, 17), Some(-1.0));
        // End of gesture drops it too.
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.5, 1, 1.0, 17), None);
        s.reset();
        assert_eq!(s.feed(ScrollUnit::Wheel, -0.5, 1, 1.0, 17), None);
        // Nothing for zero or garbage.
        assert_eq!(s.feed(ScrollUnit::Wheel, 0.0, 3, 1.0, 17), None);
        assert_eq!(s.feed(ScrollUnit::Wheel, f64::NAN, 3, 1.0, 17), None);
    }

    #[test]
    fn precise_scroll_is_pixels_over_cell_height() {
        let mut s = ScrollAccumulator::default();
        // 10 logical px up at scale 2 with 20 px cells: one line.
        assert_eq!(s.feed(ScrollUnit::Pixels, -10.0, 3, 2.0, 20), Some(1.0));
        // 5 logical px down at 1.25 with 25 px cells: a quarter line.
        assert_eq!(s.feed(ScrollUnit::Pixels, 5.0, 3, 1.25, 25), Some(-0.25));
        assert_eq!(s.feed(ScrollUnit::Pixels, 0.0, 3, 1.25, 25), None);
    }

    #[test]
    fn caret_offsets() {
        assert_eq!(char_to_byte_offset("abc", 1), 1);
        assert_eq!(char_to_byte_offset("日本語", 2), 6);
        assert_eq!(char_to_byte_offset("日本語", 3), 9);
        assert_eq!(char_to_byte_offset("日本語", 99), 9);
        assert_eq!(char_to_byte_offset("", 0), 0);
    }
}
