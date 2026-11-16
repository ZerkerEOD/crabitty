//! GTK input translation (renderer spec section 9.1).
//!
//! Keys: from `EventControllerKey` (`key-pressed`, `key-released`) with the
//! IM context attached first, so the IME sees keys before we do. The
//! logical key is the keyval translated without Shift and Caps Lock
//! (`gdk::Display::translate_key` on the hardware keycode with those bits
//! removed, in the event's layout), `shifted` is the keyval with Shift,
//! `text` is the keyval's character when printable and no IME consumed the
//! key. The physical key comes from the hardware keycode (XKB keycode =
//! evdev code + 8 on both X11 and Wayland). Tables live in [`super::keys`].
//!
//! GTK's simple input method (the default when no IME is configured)
//! commits ordinary printable keys itself, so for those the controller
//! emits `commit` instead of `key-pressed`. The window turns a commit that
//! happens while a key press is being dispatched, with no composition in
//! progress, back into that key with the committed text (see
//! `window.rs`); compose and dead-key results and real IME commits stay
//! [`ImeEvent::Commit`](hermitty_core::ImeEvent::Commit).

use gtk4::gdk;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use hermitty_core::KeyInput;
use hermitty_core::input::{Key, KeyEvent, KeyEventKind, Modifiers};

use super::keys::{self, KeyTracker, XKB_EVDEV_OFFSET};

/// One key event as GDK reported it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawKey {
    pub keyval: gdk::Key,
    pub keycode: u32,
    pub state: gdk::ModifierType,
    /// Keyboard layout (XKB group) of the event, when known.
    pub layout: Option<u32>,
}

impl RawKey {
    /// From a GDK key event.
    pub(crate) fn from_event(event: &gdk::KeyEvent) -> Self {
        Self {
            keyval: event.keyval(),
            keycode: event.keycode(),
            state: event.modifier_state(),
            layout: Some(event.layout()),
        }
    }
}

fn num_lock(display: &gdk::Display) -> bool {
    display
        .default_seat()
        .and_then(|s| s.keyboard())
        .is_some_and(|k| k.is_num_locked())
}

fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

/// Translates one key event. `committed`: text the IM context committed
/// for this very key (simple-context path); `None` derives the text from
/// the keyval. Returns `None` for keys that are neither functional nor
/// produce a character (for example an unfiltered dead key).
pub(crate) fn translate_key(
    display: &gdk::Display,
    tracker: &mut KeyTracker,
    raw: RawKey,
    release: bool,
    committed: Option<&str>,
) -> Option<KeyInput> {
    let evdev = raw.keycode.checked_sub(XKB_EVDEV_OFFSET);
    let physical = evdev.and_then(keys::physical_from_evdev);
    let kind = if release {
        tracker.release(raw.keycode, physical);
        KeyEventKind::Release
    } else {
        tracker.press(raw.keycode, physical)
    };
    let before = keys::modifiers_from_gdk(raw.state.bits(), num_lock(display));
    let mods = tracker.mods_after(physical, kind, before);

    let group = raw.layout.map_or(0, |l| l as i32);
    let level_free = raw.state - gdk::ModifierType::SHIFT_MASK - gdk::ModifierType::LOCK_MASK;
    let translate = |state: gdk::ModifierType| {
        display
            .translate_key(raw.keycode, state, group)
            .map(|(k, ..)| k)
    };

    let key = match keys::named_from_keysym(raw.keyval.into_glib(), evdev) {
        Some(named) => Key::Named(named),
        None => {
            let base = translate(level_free)
                .and_then(|k| k.to_unicode())
                .or_else(|| raw.keyval.to_unicode())?;
            Key::Char(lower(base))
        }
    };
    let shifted = match key {
        Key::Char(base) => translate(level_free | gdk::ModifierType::SHIFT_MASK)
            .and_then(|k| k.to_unicode())
            .filter(|&c| c != base && !c.is_control()),
        Key::Named(_) => None,
    };
    let text = match (kind, committed) {
        (KeyEventKind::Release, _) => String::new(),
        (_, Some(t)) => t.to_owned(),
        _ => {
            let chord = mods.0 & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0) != 0;
            match raw.keyval.to_unicode() {
                Some(c) if !chord && !c.is_control() => c.to_string(),
                _ => String::new(),
            }
        }
    };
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

/// GDK button number to the core's button.
pub(crate) fn mouse_button(button: u32) -> Option<hermitty_core::input::MouseButton> {
    use hermitty_core::input::MouseButton as B;
    Some(match button {
        1 => B::Left,
        2 => B::Middle,
        3 => B::Right,
        8 => B::Back,
        9 => B::Forward,
        _ => return None,
    })
}

/// Modifier state for pointer events (no Num Lock: irrelevant there).
pub(crate) fn pointer_mods(state: gdk::ModifierType) -> Modifiers {
    keys::modifiers_from_gdk(state.bits(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons() {
        use hermitty_core::input::MouseButton as B;
        assert_eq!(mouse_button(1), Some(B::Left));
        assert_eq!(mouse_button(2), Some(B::Middle));
        assert_eq!(mouse_button(3), Some(B::Right));
        assert_eq!(mouse_button(8), Some(B::Back));
        assert_eq!(mouse_button(9), Some(B::Forward));
        // GTK 4 never reports wheel buttons as clicks (scroll events).
        assert_eq!(mouse_button(4), None);
    }

    #[test]
    fn lowercase_keeps_single_chars() {
        assert_eq!(lower('A'), 'a');
        assert_eq!(lower('Ä'), 'ä');
        // 'İ' lowercases to two chars: kept as is.
        assert_eq!(lower('İ'), 'İ');
    }
}
