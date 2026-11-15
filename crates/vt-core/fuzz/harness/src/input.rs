//! `input` target: arbitrary key, mouse, focus and paste events under
//! arbitrary [`InputModes`] (spec 7, `input`; spec 9).
//!
//! Checked:
//! - encoders are deterministic and append only (prior `out` content kept);
//! - a `false` return appends nothing;
//! - paste output cannot inject: once the bracket markers are removed it
//!   holds no ESC, no C0 other than HT, CR and LF, no DEL and no C1; without
//!   mode 2004 it holds no LF (spec 9, "Paste");
//! - focus reports only with mode 1004;
//! - legacy and modifyOtherKeys encodings send nothing on release, and the
//!   Kitty protocol reports releases only with flag 0b10 (Kitty keyboard
//!   protocol, "report event types");
//! - mouse: nothing without tracking unless mode 1007 applies; in the
//!   default encoding, coordinates past 223 drop the event (spec 9).

use hermitty_vt_core::input::{
    InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, KittyKeyboardFlags, Modifiers, MouseButton,
    MouseEncoding, MouseEvent, MouseEventKind, MouseTracking, NamedKey, encode_focus, encode_key,
    encode_mouse, encode_paste,
};

use crate::reader::Reader;

/// Decodes the modes.
pub fn modes(r: &mut Reader<'_>) -> InputModes {
    let b = r.u16();
    InputModes {
        cursor_keys_application: b & 1 != 0,
        keypad_application: b & 2 != 0,
        newline: b & 4 != 0,
        backarrow_sends_bs: b & 8 != 0,
        kitty: KittyKeyboardFlags(if b & 16 != 0 { r.u8() } else { 0 }),
        modify_other_keys: r.u8() % 4,
        mouse_tracking: [
            MouseTracking::Off,
            MouseTracking::X10,
            MouseTracking::Normal,
            MouseTracking::ButtonEvent,
            MouseTracking::AnyEvent,
        ][usize::from(r.u8() % 5)],
        mouse_encoding: [
            MouseEncoding::Default,
            MouseEncoding::Utf8,
            MouseEncoding::Sgr,
            MouseEncoding::Urxvt,
            MouseEncoding::SgrPixels,
        ][usize::from(r.u8() % 5)],
        focus_reporting: b & 32 != 0,
        bracketed_paste: b & 64 != 0,
        alternate_scroll: b & 128 != 0,
        alternate_screen: b & 256 != 0,
        alt_sends_escape: b & 512 != 0,
        backspace_sends_del: b & 1024 != 0,
    }
}

const KEYPAD: [KeypadKey; 20] = [
    KeypadKey::Digit(0),
    KeypadKey::Decimal,
    KeypadKey::Divide,
    KeypadKey::Multiply,
    KeypadKey::Subtract,
    KeypadKey::Add,
    KeypadKey::Enter,
    KeypadKey::Equal,
    KeypadKey::Separator,
    KeypadKey::Left,
    KeypadKey::Right,
    KeypadKey::Up,
    KeypadKey::Down,
    KeypadKey::PageUp,
    KeypadKey::PageDown,
    KeypadKey::Home,
    KeypadKey::End,
    KeypadKey::Insert,
    KeypadKey::Delete,
    KeypadKey::Begin,
];

const NAMED: [NamedKey; 47] = [
    NamedKey::Escape,
    NamedKey::Enter,
    NamedKey::Tab,
    NamedKey::Backspace,
    NamedKey::Insert,
    NamedKey::Delete,
    NamedKey::Left,
    NamedKey::Right,
    NamedKey::Up,
    NamedKey::Down,
    NamedKey::PageUp,
    NamedKey::PageDown,
    NamedKey::Home,
    NamedKey::End,
    NamedKey::CapsLock,
    NamedKey::ScrollLock,
    NamedKey::NumLock,
    NamedKey::PrintScreen,
    NamedKey::Pause,
    NamedKey::Menu,
    NamedKey::MediaPlay,
    NamedKey::MediaPause,
    NamedKey::MediaPlayPause,
    NamedKey::MediaReverse,
    NamedKey::MediaStop,
    NamedKey::MediaFastForward,
    NamedKey::MediaRewind,
    NamedKey::MediaTrackNext,
    NamedKey::MediaTrackPrevious,
    NamedKey::MediaRecord,
    NamedKey::LowerVolume,
    NamedKey::RaiseVolume,
    NamedKey::MuteVolume,
    NamedKey::LeftShift,
    NamedKey::LeftControl,
    NamedKey::LeftAlt,
    NamedKey::LeftSuper,
    NamedKey::LeftHyper,
    NamedKey::LeftMeta,
    NamedKey::RightShift,
    NamedKey::RightControl,
    NamedKey::RightAlt,
    NamedKey::RightSuper,
    NamedKey::RightHyper,
    NamedKey::RightMeta,
    NamedKey::IsoLevel3Shift,
    NamedKey::IsoLevel5Shift,
];

fn any_char(r: &mut Reader<'_>) -> char {
    match r.u8() % 4 {
        0 => char::from(r.u8() & 0x7F),
        1 => char::from(b'a' + r.u8() % 26),
        _ => char::from_u32(r.u32() % 0x11_0000).unwrap_or('\u{fffd}'),
    }
}

fn key(r: &mut Reader<'_>) -> Key {
    match r.u8() % 6 {
        0 | 1 => Key::Char(any_char(r)),
        2 => Key::Named(NamedKey::F(r.u8())),
        3 => Key::Named(match r.u8() % 21 {
            20 => NamedKey::Keypad(KeypadKey::Digit(r.u8())),
            i => NamedKey::Keypad(KEYPAD[usize::from(i)]),
        }),
        _ => Key::Named(NAMED[usize::from(r.u8()) % NAMED.len()]),
    }
}

/// Decodes a key event.
pub fn key_event(r: &mut Reader<'_>) -> KeyEvent {
    let key = key(r);
    let mods = Modifiers(r.u8());
    let kind = [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ][usize::from(r.u8() % 3)];
    let shifted = r.bool().then(|| any_char(r));
    let base_layout = r.bool().then(|| any_char(r));
    let n = usize::from(r.u8() % 8);
    let text = String::from_utf8_lossy(r.take(n)).into_owned();
    KeyEvent {
        key,
        mods,
        kind,
        shifted,
        base_layout,
        text,
    }
}

const BUTTONS: [MouseButton; 9] = [
    MouseButton::Left,
    MouseButton::Middle,
    MouseButton::Right,
    MouseButton::WheelUp,
    MouseButton::WheelDown,
    MouseButton::WheelLeft,
    MouseButton::WheelRight,
    MouseButton::Back,
    MouseButton::Forward,
];

/// Decodes a mouse event.
pub fn mouse_event(r: &mut Reader<'_>) -> MouseEvent {
    let coord = |r: &mut Reader<'_>| match r.u8() % 4 {
        0 => r.u16(),
        _ => u16::from(r.u8()),
    };
    MouseEvent {
        kind: [
            MouseEventKind::Press,
            MouseEventKind::Release,
            MouseEventKind::Motion,
        ][usize::from(r.u8() % 3)],
        button: match r.u8() % 10 {
            9 => None,
            i => Some(BUTTONS[usize::from(i)]),
        },
        col: coord(r),
        row: coord(r),
        pixel: (r.u32(), r.u32()),
        mods: Modifiers(r.u8()),
    }
}

/// Runs an encoder twice on a non-empty buffer: append-only, deterministic,
/// and `false` means nothing appended. Returns the appended bytes.
fn appended(f: impl Fn(&mut Vec<u8>) -> bool) -> (bool, Vec<u8>) {
    let mut a = b"prior".to_vec();
    let ra = f(&mut a);
    let mut b = b"prior".to_vec();
    let rb = f(&mut b);
    assert_eq!((ra, &a), (rb, &b), "encoder is not deterministic");
    assert!(a.starts_with(b"prior"), "encoder overwrote existing output");
    let new = a[5..].to_vec();
    if !ra {
        assert!(new.is_empty(), "encoder returned false but wrote {new:?}");
    }
    (ra, new)
}

fn check_paste(text: &str, m: &InputModes) {
    let mut a = b"prior".to_vec();
    encode_paste(text, m, &mut a);
    let mut b = b"prior".to_vec();
    encode_paste(text, m, &mut b);
    assert_eq!(a, b, "paste encoder is not deterministic");
    assert!(a.starts_with(b"prior"), "paste overwrote existing output");
    let mut body = &a[5..];
    if m.bracketed_paste {
        body = body.strip_prefix(b"\x1b[200~").unwrap_or(body);
        body = body.strip_suffix(b"\x1b[201~").unwrap_or(body);
    } else {
        assert!(!body.contains(&b'\n'), "LF not converted without mode 2004");
    }
    assert!(
        !body
            .iter()
            .any(|&b| b == 0x1B || b == 0x7F || (b < 0x20 && !matches!(b, b'\t' | b'\r' | b'\n'))),
        "paste body holds a control: {body:?}"
    );
    let s = String::from_utf8_lossy(body);
    assert!(
        !s.chars().any(|c| ('\u{80}'..='\u{9f}').contains(&c)),
        "paste body holds a C1 control"
    );
}

/// Target body: modes, then a sequence of events.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let m = modes(&mut r);
    let mut steps = 0;
    while !r.is_empty() && steps < 64 {
        steps += 1;
        match r.u8() % 4 {
            0 => {
                let e = key_event(&mut r);
                let (sent, _) = appended(|o| encode_key(&e, &m, o));
                if e.kind == KeyEventKind::Release {
                    let kitty = m.kitty.0 != 0;
                    if !kitty && m.modify_other_keys == 0 {
                        assert!(!sent, "legacy encoding sent a release");
                    }
                    if kitty && !m.kitty.contains(KittyKeyboardFlags::REPORT_EVENT_TYPES) {
                        assert!(!sent, "Kitty sent a release without flag 0b10");
                    }
                }
            }
            1 => {
                let e = mouse_event(&mut r);
                let (sent, _) = appended(|o| encode_mouse(&e, &m, o));
                if m.mouse_tracking == MouseTracking::Off {
                    let wheel = matches!(
                        e.button,
                        Some(MouseButton::WheelUp | MouseButton::WheelDown)
                    );
                    if !(m.alternate_scroll && m.alternate_screen && wheel) {
                        assert!(!sent, "mouse reported without tracking");
                    }
                } else if m.mouse_encoding == MouseEncoding::Default
                    && (e.col >= 224 || e.row >= 224)
                {
                    assert!(!sent, "default encoding sent an unrepresentable position");
                }
            }
            2 => {
                let focused = r.bool();
                let (sent, _) = appended(|o| encode_focus(focused, &m, o));
                if !m.focus_reporting {
                    assert!(!sent, "focus reported without mode 1004");
                }
            }
            _ => {
                let n = usize::from(r.u8());
                let text = String::from_utf8_lossy(r.take(n)).into_owned();
                check_paste(&text, &m);
            }
        }
    }
}
