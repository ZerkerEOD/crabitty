//! Keys and committed text to terminal input (mobile spec 14.3).
//!
//! The phone's [`KeyEvent`](crate::api::KeyEvent) is translated into the
//! vt-core key event the desktop shells build (the GTK shell's rules:
//! the logical key is the character without Shift, `shifted` is its
//! Shift form, `text` is empty while Ctrl, Alt or Super is held), and
//! the bytes come from the same encoder the desktop window calls,
//! `Terminal::encode_key`, under the modes the program negotiated
//! (legacy, `modifyOtherKeys`, Kitty keyboard protocol). Phones have no
//! physical key positions, so the Kitty base-layout key stays empty, as
//! on the desktop for a US layout.

use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{
    Key, KeyEvent as VtKey, KeyEventKind, Modifiers as VtMods, NamedKey,
};

use crate::api::{KeyCode, KeyEvent, Modifiers};

/// The most backspaces one `delete_backward` sends.
pub(crate) const MAX_DELETE: u32 = 1024;

/// The US layout's Shift pairs for keys that are not letters (the base
/// layout the desktop's `PhysicalKey::us_base_char` names).
const US_SHIFT: [(char, char); 21] = [
    ('`', '~'),
    ('1', '!'),
    ('2', '@'),
    ('3', '#'),
    ('4', '$'),
    ('5', '%'),
    ('6', '^'),
    ('7', '&'),
    ('8', '*'),
    ('9', '('),
    ('0', ')'),
    ('-', '_'),
    ('=', '+'),
    ('[', '{'),
    (']', '}'),
    ('\\', '|'),
    (';', ':'),
    ('\'', '"'),
    (',', '<'),
    ('.', '>'),
    ('/', '?'),
];

/// The vt-core modifier bits of the phone's modifiers. Meta (Command on
/// iOS, the Meta key on Android) is the desktop's Super, as GDK reports
/// the Super and Command keys.
pub(crate) fn vt_mods(m: Modifiers) -> VtMods {
    let mut bits = 0;
    if m.shift {
        bits |= VtMods::SHIFT.0;
    }
    if m.alt {
        bits |= VtMods::ALT.0;
    }
    if m.ctrl {
        bits |= VtMods::CTRL.0;
    }
    if m.meta {
        bits |= VtMods::SUPER.0;
    }
    VtMods(bits)
}

fn one(mut it: impl Iterator<Item = char>) -> Option<char> {
    match (it.next(), it.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// The base (unshifted) key of a character and its Shift form.
fn base_and_shifted(c: char) -> (char, Option<char>) {
    if let Some(&(b, _)) = US_SHIFT.iter().find(|(_, s)| *s == c) {
        return (b, Some(c));
    }
    if let Some(&(_, s)) = US_SHIFT.iter().find(|(b, _)| *b == c) {
        return (c, Some(s));
    }
    let lower = one(c.to_lowercase()).unwrap_or(c);
    let upper = one(lower.to_uppercase()).filter(|&u| u != lower);
    (lower, upper)
}

/// The vt-core event for a phone key, or `None` when it is not a key
/// (several characters, a control character, a function key outside
/// 1 to 24).
pub(crate) fn translate(event: &KeyEvent) -> Option<VtKey> {
    let mut mods = vt_mods(event.modifiers);
    let kind = if event.release {
        KeyEventKind::Release
    } else if event.repeat {
        KeyEventKind::Repeat
    } else {
        KeyEventKind::Press
    };
    let chord = mods.0 & (VtMods::CTRL.0 | VtMods::ALT.0 | VtMods::SUPER.0) != 0;
    let named = |n: NamedKey| (Key::Named(n), None, String::new());
    let (key, shifted, text) = match &event.code {
        KeyCode::Character { text } => {
            let c = one(text.chars()).filter(|c| !c.is_control())?;
            if c == ' ' {
                (Key::Char(' '), None, " ".to_owned())
            } else {
                let (base, shifted) = base_and_shifted(c);
                // A shifted character typed without the Shift flag (a soft
                // keyboard's capital) is Shift and its key, as a
                // hardware keyboard reports it.
                if c != base {
                    mods = VtMods(mods.0 | VtMods::SHIFT.0);
                }
                let typed = if mods.contains(VtMods::SHIFT) {
                    shifted.unwrap_or(c)
                } else {
                    base
                };
                (Key::Char(base), shifted, typed.to_string())
            }
        }
        KeyCode::Space => (Key::Char(' '), None, " ".to_owned()),
        KeyCode::Enter => named(NamedKey::Enter),
        KeyCode::Tab => named(NamedKey::Tab),
        KeyCode::Backspace => named(NamedKey::Backspace),
        KeyCode::Escape => named(NamedKey::Escape),
        KeyCode::Up => named(NamedKey::Up),
        KeyCode::Down => named(NamedKey::Down),
        KeyCode::Left => named(NamedKey::Left),
        KeyCode::Right => named(NamedKey::Right),
        KeyCode::Home => named(NamedKey::Home),
        KeyCode::End => named(NamedKey::End),
        KeyCode::PageUp => named(NamedKey::PageUp),
        KeyCode::PageDown => named(NamedKey::PageDown),
        KeyCode::Insert => named(NamedKey::Insert),
        KeyCode::Delete => named(NamedKey::Delete),
        KeyCode::F { n } if (1..=24).contains(n) => named(NamedKey::F(*n)),
        KeyCode::F { .. } => return None,
    };
    let text = if chord || kind == KeyEventKind::Release {
        String::new()
    } else {
        text
    };
    Some(VtKey {
        key,
        mods,
        kind,
        shifted,
        base_layout: None,
        text,
    })
}

/// Encodes `event` for `term` and appends the bytes (with the engine's
/// replies, as the desktop's `with_term` does) to `out`.
pub(crate) fn encode(term: &mut Terminal, event: &VtKey, out: &mut Vec<u8>) -> bool {
    let wrote = term.encode_key(event, out);
    term.take_replies(out);
    wrote
}

/// A press of a named key with no modifiers.
pub(crate) fn plain(key: NamedKey) -> VtKey {
    VtKey {
        key: Key::Named(key),
        mods: VtMods::NONE,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

/// The bytes of committed IME text. As on the desktop the text goes to
/// the program as typed text, without its control characters; unlike the
/// desktop, a line break is the Enter key and a tab the Tab key (phone
/// keyboards commit `"\n"` for their return key), each through the
/// encoder. `CR LF` is one Enter.
pub(crate) fn commit_bytes(term: &mut Terminal, text: &str, out: &mut Vec<u8>) {
    let mut prev_cr = false;
    let mut buf = [0u8; 4];
    for c in text.chars() {
        match c {
            '\n' if prev_cr => {}
            '\r' | '\n' => {
                encode(term, &plain(NamedKey::Enter), out);
            }
            '\t' => {
                encode(term, &plain(NamedKey::Tab), out);
            }
            c if c.is_control() => {}
            c => out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
        }
        prev_cr = c == '\r';
    }
}
