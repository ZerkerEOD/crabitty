//! Mouse reports (xterm ctlseqs "Mouse Tracking" and "Extended coordinates").

use super::write::{csi, num, utf8};
use super::{
    InputModes, Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, MouseEncoding, MouseEvent,
    MouseEventKind, MouseTracking, NamedKey,
};

/// The button code and whether it is a wheel button.
///
/// "Normal tracking mode": buttons 1..3 are 0..2. "Wheel mice": buttons 4
/// and 5 add 64 to the codes of buttons 1 and 2. "Other buttons": 6 and 7
/// add 64 (66, 67), 8 through 11 add 128 (128, 129, ...).
fn button_code(b: MouseButton) -> (u32, bool) {
    match b {
        MouseButton::Left => (0, false),
        MouseButton::Middle => (1, false),
        MouseButton::Right => (2, false),
        MouseButton::WheelUp => (64, true),
        MouseButton::WheelDown => (65, true),
        MouseButton::WheelLeft => (66, true),
        MouseButton::WheelRight => (67, true),
        MouseButton::Back => (128, false),
        MouseButton::Forward => (129, false),
    }
}

/// "The next three bits encode the modifiers which were down": Shift 4,
/// Meta 8, Control 16. Alt counts as Meta (xterm uses Alt when no Meta key
/// exists); Super, Hyper and the locks are not reported.
fn modifier_bits(mods: Modifiers) -> u32 {
    let mut bits = 0;
    if mods.contains(Modifiers::SHIFT) {
        bits |= 4;
    }
    if mods.0 & (Modifiers::ALT.0 | Modifiers::META.0) != 0 {
        bits |= 8;
    }
    if mods.contains(Modifiers::CTRL) {
        bits |= 16;
    }
    bits
}

pub(crate) fn encode(ev: &MouseEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    let tracking = modes.mouse_tracking;
    if tracking == MouseTracking::Off {
        return alternate_scroll(ev, modes, out);
    }
    let x10 = tracking == MouseTracking::X10;
    let encoding = modes.mouse_encoding;
    let sgr = matches!(encoding, MouseEncoding::Sgr | MouseEncoding::SgrPixels);
    let button = ev.button.map(button_code);
    let code = match ev.kind {
        MouseEventKind::Press => match button {
            // "X10 compatibility mode": "Cb is button-1, where button is 1,
            // 2 or 3".
            Some((c, _)) if x10 && c > 2 => return false,
            Some((c, _)) => c,
            None => return false,
        },
        MouseEventKind::Release => match button {
            // X10 mode "sends an escape sequence only on button press".
            _ if x10 => return false,
            // "Release events for the wheel buttons are not reported."
            Some((_, true)) => return false,
            // SGR: "A different final character is used for button release
            // to resolve the X10 ambiguity regarding which button was
            // released", so the button is kept. The other encodings send 3,
            // "release".
            Some((c, false)) if sgr => c,
            _ => 3,
        },
        MouseEventKind::Motion => {
            let held = match button {
                Some((c, false)) => Some(c),
                _ => None,
            };
            // "Button-event tracking": motion with a button down; "Any-event
            // tracking": all motion, no button being 3. Motion adds 32.
            // ("Motion events are reported only if the mouse pointer has
            // moved to a different character cell": that needs the previous
            // position, which the caller tracks; this function is pure.)
            32 + match (tracking, held) {
                (MouseTracking::ButtonEvent, Some(c)) | (MouseTracking::AnyEvent, Some(c)) => c,
                (MouseTracking::AnyEvent, None) => 3,
                _ => return false,
            }
        }
    };
    // X10 mode carries no modifiers.
    let code = if x10 {
        code
    } else {
        code + modifier_bits(ev.mods)
    };
    // "The upper left character position on the terminal is denoted as 1,1."
    // SGR-Pixels (1016) reports "position in pixels rather than character
    // cells"; the same 1-based origin is used.
    let (x, y) = if encoding == MouseEncoding::SgrPixels {
        (ev.pixel.0.saturating_add(1), ev.pixel.1.saturating_add(1))
    } else {
        (u32::from(ev.col) + 1, u32::from(ev.row) + 1)
    };
    match encoding {
        MouseEncoding::Default => {
            // "The original X10 mouse protocol limits the Cx and Cy ordinates
            // to 223 (=255 - 32)". A position that cannot be encoded is not
            // reported (spec vt-core section 9).
            let (Ok(b), Ok(cx), Ok(cy)) = (
                u8::try_from(32 + code),
                u8::try_from(32 + x),
                u8::try_from(32 + y),
            ) else {
                return false;
            };
            csi(out);
            out.extend_from_slice(&[b'M', b, cx, cy]);
        }
        MouseEncoding::Utf8 => {
            // "expanding the maximum encodable position from 223 to 2015";
            // "Cb will be UTF-8 encoded" too. 2015 + 32 = U+07FF, the last
            // two-byte code point.
            let enc = |v: u32| {
                if v <= 2015 {
                    char::from_u32(32 + v)
                } else {
                    None
                }
            };
            let (Some(b), Some(cx), Some(cy)) = (enc(code), enc(x), enc(y)) else {
                return false;
            };
            csi(out);
            out.push(b'M');
            for c in [b, cx, cy] {
                utf8(out, c);
            }
        }
        MouseEncoding::Sgr | MouseEncoding::SgrPixels => {
            // "CSI < followed by semicolon-separated encoded button value, Px
            // and Py ordinates and a final character which is M for button
            // press and m for button release." The value "does not add 32".
            csi(out);
            out.push(b'<');
            num(out, code);
            out.push(b';');
            num(out, x);
            out.push(b';');
            num(out, y);
            out.push(if ev.kind == MouseEventKind::Release {
                b'm'
            } else {
                b'M'
            });
        }
        MouseEncoding::Urxvt => {
            // "the same button encoding as X10, but printing it as a decimal
            // integer", then "Px and Py ordinates and final character M".
            csi(out);
            num(out, 32 + code);
            out.push(b';');
            num(out, x);
            out.push(b';');
            num(out, y);
            out.push(b'M');
        }
    }
    true
}

/// "Wheel mice": "if Alternate Scroll mode is set, then cursor up/down
/// controls are sent when the terminal is displaying the Alternate Screen
/// Buffer". One wheel step is one key press, encoded as the key would be
/// (DECCKM, or the Kitty form if the program enabled the protocol).
fn alternate_scroll(ev: &MouseEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    if !(modes.alternate_scroll && modes.alternate_screen) || ev.kind != MouseEventKind::Press {
        return false;
    }
    let key = match ev.button {
        Some(MouseButton::WheelUp) => NamedKey::Up,
        Some(MouseButton::WheelDown) => NamedKey::Down,
        _ => return false,
    };
    let key = KeyEvent {
        key: Key::Named(key),
        mods: Modifiers::NONE,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        // An empty String does not allocate.
        text: String::new(),
    };
    super::encode_key(&key, modes, out)
}
