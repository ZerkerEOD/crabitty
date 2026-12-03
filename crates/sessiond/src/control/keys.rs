//! The bytes of a `PaneInput`: text as it is, a paste as a person's paste
//! is sent, and a named key as the pane's keyboard modes encode it. The
//! keys go through the engine's own encoder
//! ([`crabitty_vt_core::input::encode_key`] for [`Terminal::input_modes`]),
//! so a key typed here is what the same key typed in a window sends.
//!
//! A key is **lossy** when the pane's modes cannot tell it from the same key
//! with fewer modifiers (one of the held modifiers is lost: Shift+Enter
//! with no keyboard protocol on is the carriage return of Enter), or when
//! the modes give it no bytes at all.

use crabitty_session_proto::automation::{InputItem, Key, KeyMods, KeyPress};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{
    self as vt, InputModes, KeyEvent, KeyEventKind, Modifiers, NamedKey, encode_key,
};

use super::SendError;

/// The engine's key event for `k`. A named key is its functional key
/// (Space is the character key ` `); a character is its key, an upper-case
/// ASCII letter the letter's key with Shift. The event's text is what the
/// key types: the character (Shift's form when Shift is held), and nothing
/// while Ctrl is held.
#[must_use]
pub fn key_event(k: KeyPress) -> KeyEvent {
    let mut mods = 0u8;
    for (bit, m) in [
        (KeyMods::SHIFT, Modifiers::SHIFT),
        (KeyMods::ALT, Modifiers::ALT),
        (KeyMods::CTRL, Modifiers::CTRL),
    ] {
        if k.mods.has(bit) {
            mods |= m.0;
        }
    }
    let (key, ch, shifted): (vt::Key, Option<char>, Option<char>) = match k.key {
        Key::Char(c) if c.is_ascii_uppercase() => {
            mods |= Modifiers::SHIFT.0;
            (vt::Key::Char(c.to_ascii_lowercase()), Some(c), Some(c))
        }
        Key::Char(c) => (vt::Key::Char(c), Some(c), None),
        Key::Space => (vt::Key::Char(' '), Some(' '), None),
        other => {
            let named = match other {
                Key::Enter => NamedKey::Enter,
                Key::Escape => NamedKey::Escape,
                Key::Tab => NamedKey::Tab,
                Key::Backspace => NamedKey::Backspace,
                Key::Up => NamedKey::Up,
                Key::Down => NamedKey::Down,
                Key::Left => NamedKey::Left,
                Key::Right => NamedKey::Right,
                Key::Home => NamedKey::Home,
                Key::End => NamedKey::End,
                Key::PageUp => NamedKey::PageUp,
                Key::PageDown => NamedKey::PageDown,
                Key::Insert => NamedKey::Insert,
                Key::Delete => NamedKey::Delete,
                Key::F(n) => NamedKey::F(n),
                Key::Char(_) | Key::Space => unreachable!("matched above"),
            };
            (vt::Key::Named(named), None, None)
        }
    };
    let mods = Modifiers(mods);
    let text = match ch {
        Some(_) if mods.contains(Modifiers::CTRL) => String::new(),
        Some(c) if mods.contains(Modifiers::SHIFT) => shifted
            .unwrap_or_else(|| c.to_ascii_uppercase())
            .to_string(),
        Some(c) => c.to_string(),
        None => String::new(),
    };
    KeyEvent {
        key,
        mods,
        kind: KeyEventKind::Press,
        shifted,
        base_layout: None,
        text,
    }
}

/// The bytes of `k` in `modes`, and whether it is lossy (see the module
/// documentation).
#[must_use]
pub fn encode_press(k: KeyPress, modes: &InputModes) -> (Vec<u8>, bool) {
    let bytes = |k: KeyPress| {
        let mut out = Vec::new();
        encode_key(&key_event(k), modes, &mut out);
        out
    };
    let out = bytes(k);
    let lossy = out.is_empty()
        || [KeyMods::SHIFT, KeyMods::ALT, KeyMods::CTRL]
            .into_iter()
            .filter(|bit| k.mods.has(*bit))
            .any(|bit| {
                bytes(KeyPress {
                    key: k.key,
                    mods: KeyMods(k.mods.0 & !bit),
                }) == out
            });
    (out, lossy)
}

/// The modes a `PaneInput`'s bytes were built with: a write that waited
/// for the access log is refused when they changed meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltWith {
    cursor_keys_application: bool,
    keypad_application: bool,
    newline: bool,
    backarrow_sends_bs: bool,
    kitty: u8,
    modify_other_keys: u8,
    bracketed_paste: bool,
    alt_sends_escape: bool,
    backspace_sends_del: bool,
}

impl BuiltWith {
    /// What of `m` the bytes of keys and pastes depend on.
    #[must_use]
    pub const fn of(m: &InputModes) -> Self {
        Self {
            cursor_keys_application: m.cursor_keys_application,
            keypad_application: m.keypad_application,
            newline: m.newline,
            backarrow_sends_bs: m.backarrow_sends_bs,
            kitty: m.kitty.0,
            modify_other_keys: m.modify_other_keys,
            bracketed_paste: m.bracketed_paste,
            alt_sends_escape: m.alt_sends_escape,
            backspace_sends_del: m.backspace_sends_del,
        }
    }
}

/// The one buffer of a `PaneInput` for `t` now, one `lossy` flag per
/// item, and the modes it was built with.
///
/// # Errors
/// [`SendError::Empty`] when nothing at all is left to write.
pub fn encode_input(
    t: &Terminal,
    items: &[InputItem],
) -> Result<(Vec<u8>, Vec<bool>, BuiltWith), SendError> {
    let modes = t.input_modes();
    let mut out = Vec::new();
    let mut lossy = Vec::with_capacity(items.len());
    for i in items {
        match i {
            InputItem::Text(s) => {
                out.extend_from_slice(s.as_bytes());
                lossy.push(false);
            }
            InputItem::Paste(s) => {
                t.encode_paste(s, &mut out);
                lossy.push(false);
            }
            InputItem::Key(k) => {
                let (b, l) = encode_press(*k, &modes);
                out.extend_from_slice(&b);
                lossy.push(l);
            }
        }
    }
    if out.is_empty() {
        return Err(SendError::Empty);
    }
    Ok((out, lossy, BuiltWith::of(&modes)))
}

#[cfg(test)]
mod tests;
