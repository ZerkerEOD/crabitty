//! GTK input translation (renderer spec section 9.1).
//!
//! Keys: from `EventControllerKey` (`key-pressed`, `key-released`,
//! `modifiers`) with the IM context attached first, so the IME sees keys
//! before we do. The logical key is the keyval translated without Shift
//! (`gdk::Display::translate_key` on the hardware keycode with the Shift
//! bit removed), `shifted` is the keyval with Shift, `text` is the keyval's
//! Unicode value when it is printable and no IME consumed the key. The
//! physical key comes from the hardware keycode (X11 keycode = evdev code +
//! 8 on both X11 and Wayland).

use hermitty_core::PhysicalKey;

/// Maps a Linux evdev key code (`linux/input-event-codes.h`) to its W3C
/// physical key.
pub(crate) fn physical_from_evdev(code: u32) -> Option<PhysicalKey> {
    let _ = code;
    None
}
