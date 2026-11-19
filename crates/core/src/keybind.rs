//! Key chords and the binding table.
//!
//! Chord syntax in config: modifiers then one key, joined by `+`, case
//! insensitive: `ctrl+shift+c`, `shift+insert`, `ctrl+plus`, `super+f12`.
//! Modifier names: `ctrl` (`control`), `shift`, `alt`, `super`. Keys: a
//! single character (matched against the unshifted logical key, so the
//! binding follows the user's layout), a vt-core named key in snake case
//! (`page_up`, `insert`, `f1`, `kp_add`), or the aliases `plus`, `minus`
//! and `space`.
//!
//! Matching (our choice where the spec is silent):
//! - Only Ctrl, Shift, Alt and Super take part; lock states are ignored.
//! - A character chord also matches when the key's shifted character is
//!   that character and Shift is the only extra modifier: `ctrl+plus` is
//!   Ctrl+Shift+`=` on a US layout. `plus` and `minus` also match the
//!   keypad keys.
//! - When the logical key is not ASCII (a Cyrillic or Greek layout), the
//!   Kitty base-layout key is tried as well, so Ctrl+Shift+C still copies.

use crabitty_config::{Action, ActionRef};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};

use crate::action::{ActionError, ActionRegistry, BUILTIN_ACTIONS};

/// The modifier bits bindings consider.
const BINDING_MODS: u8 =
    Modifiers::CTRL.0 | Modifiers::SHIFT.0 | Modifiers::ALT.0 | Modifiers::SUPER.0;

/// A parsed chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    /// Only `CTRL`, `SHIFT`, `ALT` and `SUPER` bits.
    pub mods: Modifiers,
    /// The key.
    pub key: crabitty_vt_core::input::Key,
}

/// A chord string that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChordError(pub String);

impl std::fmt::Display for ChordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid key chord {:?}", self.0)
    }
}

impl std::error::Error for ChordError {}

fn named(name: &str) -> Option<Key> {
    use KeypadKey as K;
    use NamedKey as N;
    let n = match name {
        "plus" => return Some(Key::Char('+')),
        "minus" => return Some(Key::Char('-')),
        "space" => return Some(Key::Char(' ')),
        "escape" | "esc" => N::Escape,
        "enter" | "return" => N::Enter,
        "tab" => N::Tab,
        "backspace" => N::Backspace,
        "insert" => N::Insert,
        "delete" => N::Delete,
        "left" => N::Left,
        "right" => N::Right,
        "up" => N::Up,
        "down" => N::Down,
        "page_up" => N::PageUp,
        "page_down" => N::PageDown,
        "home" => N::Home,
        "end" => N::End,
        "caps_lock" => N::CapsLock,
        "scroll_lock" => N::ScrollLock,
        "num_lock" => N::NumLock,
        "print_screen" => N::PrintScreen,
        "pause" => N::Pause,
        "menu" => N::Menu,
        "kp_add" => N::Keypad(K::Add),
        "kp_subtract" => N::Keypad(K::Subtract),
        "kp_multiply" => N::Keypad(K::Multiply),
        "kp_divide" => N::Keypad(K::Divide),
        "kp_enter" => N::Keypad(K::Enter),
        "kp_decimal" => N::Keypad(K::Decimal),
        _ => {
            if let Some(d) = name.strip_prefix("kp_")
                && let Ok(d) = d.parse::<u8>()
                && d <= 9
            {
                N::Keypad(K::Digit(d))
            } else if let Some(f) = name.strip_prefix('f')
                && let Ok(f) = f.parse::<u8>()
                && (1..=35).contains(&f)
            {
                N::F(f)
            } else {
                return None;
            }
        }
    };
    Some(Key::Named(n))
}

impl Chord {
    /// Parses the config syntax above.
    pub fn parse(s: &str) -> Result<Self, ChordError> {
        let err = || ChordError(s.to_owned());
        let lower = s.trim().to_lowercase();
        if lower.is_empty() || lower.len() > 64 {
            return Err(err());
        }
        // `ctrl++` means Ctrl and the `+` key.
        let (mods_part, key_part) = if let Some(head) = lower.strip_suffix("++") {
            (head, "+")
        } else {
            match lower.rsplit_once('+') {
                Some((m, k)) => (m, k),
                None => ("", lower.as_str()),
            }
        };
        let mut mods = 0u8;
        if !mods_part.is_empty() {
            for m in mods_part.split('+') {
                let bit = match m.trim() {
                    "ctrl" | "control" => Modifiers::CTRL.0,
                    "shift" => Modifiers::SHIFT.0,
                    "alt" => Modifiers::ALT.0,
                    "super" => Modifiers::SUPER.0,
                    _ => return Err(err()),
                };
                if mods & bit != 0 {
                    return Err(err());
                }
                mods |= bit;
            }
        }
        let key_part = key_part.trim();
        let mut chars = key_part.chars();
        let key = match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => Key::Char(c),
            _ => named(key_part).ok_or_else(err)?,
        };
        Ok(Self {
            mods: Modifiers(mods),
            key,
        })
    }

    /// Whether a key event triggers this chord (see the module docs).
    pub fn matches(&self, event: &KeyEvent) -> bool {
        let mods = event.mods.0 & BINDING_MODS;
        let want = self.mods.0;
        let key_is = |k: Key| -> bool {
            match (self.key, k) {
                (a, b) if a == b => true,
                (Key::Char('+'), Key::Named(NamedKey::Keypad(KeypadKey::Add))) => true,
                (Key::Char('-'), Key::Named(NamedKey::Keypad(KeypadKey::Subtract))) => true,
                _ => false,
            }
        };
        if mods == want && key_is(event.key) {
            return true;
        }
        if let Key::Char(c) = self.key {
            // Shift consumed to produce the character.
            if event.shifted == Some(c) && mods == want | Modifiers::SHIFT.0 {
                return true;
            }
            if let Key::Char(logical) = event.key
                && !logical.is_ascii()
                && event.base_layout == Some(c)
                && mods == want
            {
                return true;
            }
        }
        false
    }
}

fn key_name(key: Key) -> String {
    use KeypadKey as K;
    use NamedKey as N;
    let s = match key {
        Key::Char('+') => "Plus",
        Key::Char('-') => "Minus",
        Key::Char(' ') => "Space",
        Key::Char(c) => return c.to_uppercase().collect(),
        Key::Named(n) => match n {
            N::Escape => "Esc",
            N::Enter => "Enter",
            N::Tab => "Tab",
            N::Backspace => "Backspace",
            N::Insert => "Insert",
            N::Delete => "Delete",
            N::Left => "Left",
            N::Right => "Right",
            N::Up => "Up",
            N::Down => "Down",
            N::PageUp => "Page Up",
            N::PageDown => "Page Down",
            N::Home => "Home",
            N::End => "End",
            N::Menu => "Menu",
            N::F(f) => return format!("F{f}"),
            N::Keypad(K::Digit(d)) => return format!("Num {d}"),
            N::Keypad(K::Add) => "Num +",
            N::Keypad(K::Subtract) => "Num -",
            N::Keypad(K::Multiply) => "Num *",
            N::Keypad(K::Divide) => "Num /",
            N::Keypad(K::Enter) => "Num Enter",
            N::Keypad(K::Decimal) => "Num .",
            other => return format!("{other:?}"),
        },
    };
    s.to_owned()
}

/// Display form for menus and the palette: `Ctrl+Shift+T`, `Shift+Page Up`,
/// `Ctrl+Plus`, `F11` (modifiers in the order Ctrl, Alt, Shift, Super).
impl std::fmt::Display for Chord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (bit, name) in [
            (Modifiers::CTRL, "Ctrl+"),
            (Modifiers::ALT, "Alt+"),
            (Modifiers::SHIFT, "Shift+"),
            (Modifiers::SUPER, "Super+"),
        ] {
            if self.mods.contains(bit) {
                f.write_str(name)?;
            }
        }
        f.write_str(&key_name(self.key))
    }
}

/// The Phase 2 defaults (our choice; both platforms), kept as the record
/// of what Phase 2 bound: Phase 3 builds the table from
/// [`default_bindings`] (the registry's `default_chords`), which contains
/// every pair below with the same meaning (a test checks it):
/// Ctrl+Shift+C copy, Ctrl+Shift+V paste, Shift+Insert paste selection
/// (Linux) or paste (Windows), Ctrl+Insert copy, Ctrl+Plus / Ctrl+Minus /
/// Ctrl+0 font size, Shift+PageUp / Shift+PageDown scroll a page,
/// Shift+Home / Shift+End scroll to top / bottom.
pub const DEFAULT_BINDINGS: &[(&str, Action)] = &[
    ("ctrl+shift+c", Action::Copy),
    ("ctrl+shift+v", Action::Paste),
    ("ctrl+insert", Action::Copy),
    ("shift+insert", Action::PasteSelection),
    ("ctrl+plus", Action::IncreaseFontSize),
    ("ctrl+minus", Action::DecreaseFontSize),
    ("ctrl+0", Action::ResetFontSize),
    ("shift+page_up", Action::ScrollPageUp),
    ("shift+page_down", Action::ScrollPageDown),
    ("shift+home", Action::ScrollToTop),
    ("shift+end", Action::ScrollToBottom),
];

/// A problem with one `[keybinds]` entry, shown in the warning banner. The
/// entry does not apply; every other entry does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeymapWarning {
    /// The chord does not parse.
    Chord(ChordError),
    /// The chord parses but the action cannot run: an unknown namespaced id
    /// (its plugin may be disabled) or an argument that does not fit. The
    /// chord's default binding, if any, is still removed, and the key goes
    /// to the program.
    Action {
        /// The chord as written.
        chord: String,
        /// Why.
        error: ActionError,
    },
}

impl std::fmt::Display for KeymapWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Chord(e) => e.fmt(f),
            Self::Action { chord, error } => write!(f, "key binding {chord:?}: {error}"),
        }
    }
}

impl std::error::Error for KeymapWarning {}

/// The resolved binding table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keymap {
    bindings: Vec<(Chord, ActionRef)>,
}

/// The default chords of every built-in action
/// (`action::BUILTIN_ACTIONS`, spec section 6.3), parsed, in table order.
pub fn default_bindings() -> Vec<(Chord, ActionRef)> {
    let mut out = Vec::new();
    for spec in BUILTIN_ACTIONS {
        let Ok(action) = ActionRef::parse(spec.id) else {
            continue;
        };
        for chord in spec.default_chords {
            if let Ok(c) = Chord::parse(chord) {
                out.push((c, action.clone()));
            }
        }
    }
    out
}

impl Keymap {
    /// Defaults (the registry's `default_chords`, spec section 6.3)
    /// overlaid with `[keybinds]`. Unparsable chords are returned as errors
    /// for the banner; the rest apply. `"none"` removes a binding (default
    /// or not).
    ///
    /// Actions are not checked here: a binding to an unknown namespaced id
    /// stays in the table. Windows use [`build_checked`](Self::build_checked),
    /// which reports such bindings and leaves them out.
    pub fn build(
        config: &std::collections::BTreeMap<String, ActionRef>,
    ) -> (Self, Vec<ChordError>) {
        let (map, warnings) = Self::build_with(config, None);
        let errors = warnings
            .into_iter()
            .filter_map(|w| match w {
                KeymapWarning::Chord(e) => Some(e),
                KeymapWarning::Action { .. } => None,
            })
            .collect();
        (map, errors)
    }

    /// Like [`build`](Self::build), and every bound action is checked with
    /// [`ActionRegistry::check`]: an unknown namespaced id or a bad argument
    /// becomes a [`KeymapWarning::Action`] and the binding is left out (the
    /// chord's default binding is removed all the same, so the key reaches
    /// the program rather than running something the user replaced).
    pub fn build_checked(
        config: &std::collections::BTreeMap<String, ActionRef>,
        registry: &ActionRegistry,
    ) -> (Self, Vec<KeymapWarning>) {
        Self::build_with(config, Some(registry))
    }

    /// The window's keymap with plugins (`docs/specs/plugins.md` 4.1 item 4
    /// and 5.4):
    ///
    /// - built-in defaults, overlaid with `[keybinds]` as in
    ///   [`build_checked`](Self::build_checked);
    /// - while `plugins_known` is false (no plugin host, or its manifest
    ///   index not read yet), a binding to a namespaced id stays in the
    ///   table without a warning: it is inert until the index is read
    ///   (the window swallows the chord), and runs after;
    /// - plugins' default chords (`plugin_defaults`, from the index) are
    ///   merged under everything: a chord a built-in default, the user or
    ///   an earlier plugin binds (a user's `"none"` included) is skipped
    ///   and returned, never taken.
    ///
    /// Returns the keymap, the warnings for the banner, and the skipped
    /// plugin defaults (for the plugin page).
    pub fn build_with_plugins(
        config: &std::collections::BTreeMap<String, ActionRef>,
        registry: &ActionRegistry,
        plugin_defaults: &[(String, ActionRef)],
        plugins_known: bool,
    ) -> (Self, Vec<KeymapWarning>, Vec<(String, ActionRef)>) {
        let mut user = std::collections::BTreeMap::new();
        let mut inert = Vec::new();
        for (k, a) in config {
            if !plugins_known && a.is_namespaced() && registry.check(a).is_err() {
                inert.push((k.clone(), a.clone()));
            } else {
                user.insert(k.clone(), a.clone());
            }
        }
        let (mut map, warnings) = Self::build_with(&user, Some(registry));
        for (k, a) in inert {
            if let Ok(c) = Chord::parse(&k) {
                map.bindings.retain(|(b, _)| *b != c);
                map.bindings.push((c, a));
            }
        }
        // Every chord the user wrote, valid or not, "none" included: a
        // plugin never takes it.
        let user_chords: Vec<Chord> = config.keys().filter_map(|k| Chord::parse(k).ok()).collect();
        let mut skipped = Vec::new();
        for (k, a) in plugin_defaults {
            let Ok(c) = Chord::parse(k) else {
                skipped.push((k.clone(), a.clone()));
                continue;
            };
            let taken = user_chords.contains(&c) || map.bindings.iter().any(|(b, _)| *b == c);
            if taken || !a.is_namespaced() || registry.check(a).is_err() {
                skipped.push((k.clone(), a.clone()));
            } else {
                map.bindings.push((c, a.clone()));
            }
        }
        (map, warnings, skipped)
    }

    fn build_with(
        config: &std::collections::BTreeMap<String, ActionRef>,
        registry: Option<&ActionRegistry>,
    ) -> (Self, Vec<KeymapWarning>) {
        let mut bindings = default_bindings();
        let mut warnings = Vec::new();
        for (k, a) in config {
            match Chord::parse(k) {
                Ok(c) => {
                    bindings.retain(|(b, _)| *b != c);
                    if a.id() == Action::None.id() {
                        continue;
                    }
                    if let Some(r) = registry
                        && let Err(error) = r.check(a)
                    {
                        warnings.push(KeymapWarning::Action {
                            chord: k.clone(),
                            error,
                        });
                        continue;
                    }
                    bindings.push((c, a.clone()));
                }
                Err(e) => warnings.push(KeymapWarning::Chord(e)),
            }
        }
        (Self { bindings }, warnings)
    }

    /// Every binding, defaults first, then `[keybinds]` in key order.
    pub fn bindings(&self) -> &[(Chord, ActionRef)] {
        &self.bindings
    }

    /// The first chord bound to exactly `action` (same id and argument),
    /// for display in the palette and menus.
    pub fn chord_for(&self, action: &ActionRef) -> Option<Chord> {
        self.bindings
            .iter()
            .find(|(_, a)| a == action)
            .map(|(c, _)| *c)
    }

    /// The action bound to a key press, if any. Releases never match.
    pub fn lookup(&self, event: &KeyEvent) -> Option<ActionRef> {
        if event.kind == KeyEventKind::Release {
            return None;
        }
        // Exact matches first, so `ctrl+shift+=` beats `ctrl+plus`.
        let exact = self
            .bindings
            .iter()
            .find(|(c, _)| c.mods.0 == event.mods.0 & BINDING_MODS && c.key == event.key);
        exact
            .or_else(|| self.bindings.iter().find(|(c, _)| c.matches(event)))
            .map(|(_, a)| a.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn key(k: Key, mods: Modifiers) -> KeyEvent {
        KeyEvent {
            key: k,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    const CS: Modifiers = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);

    #[test]
    fn parse_forms() {
        let c = Chord::parse("Ctrl+Shift+C").unwrap();
        assert_eq!(c.mods, CS);
        assert_eq!(c.key, Key::Char('c'));
        assert_eq!(
            Chord::parse("shift+page_up").unwrap().key,
            Key::Named(NamedKey::PageUp)
        );
        assert_eq!(Chord::parse("ctrl+plus").unwrap().key, Key::Char('+'));
        assert_eq!(Chord::parse("ctrl++").unwrap().key, Key::Char('+'));
        assert_eq!(
            Chord::parse("super+f12").unwrap().key,
            Key::Named(NamedKey::F(12))
        );
        assert_eq!(
            Chord::parse("kp_7").unwrap().key,
            Key::Named(NamedKey::Keypad(KeypadKey::Digit(7)))
        );
        assert_eq!(Chord::parse("a").unwrap().mods, Modifiers::NONE);
        for bad in [
            "",
            "ctrl+",
            "ctrl+shift",
            "hyper+a",
            "ctrl+ctrl+a",
            "f0",
            "f36",
            "kp_10",
            "ab",
            "ctrl+\u{7}",
        ] {
            assert!(Chord::parse(bad).is_err(), "{bad:?} parsed");
        }
    }

    #[test]
    fn defaults_and_overrides() {
        let (map, errs) = Keymap::build(&BTreeMap::new());
        assert!(errs.is_empty());
        assert_eq!(
            map.lookup(&key(Key::Char('c'), CS)),
            Some(ActionRef::from(Action::Copy))
        );
        assert_eq!(
            map.lookup(&key(Key::Char('v'), CS)),
            Some(ActionRef::from(Action::Paste))
        );
        assert_eq!(map.lookup(&key(Key::Char('c'), Modifiers::CTRL)), None);
        // Caps Lock and Num Lock do not matter.
        assert_eq!(
            map.lookup(&key(
                Key::Char('c'),
                CS | Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK
            )),
            Some(ActionRef::from(Action::Copy))
        );
        // Releases never match.
        let mut r = key(Key::Char('c'), CS);
        r.kind = KeyEventKind::Release;
        assert_eq!(map.lookup(&r), None);
        // Ctrl+Plus as Ctrl+Shift+= on a US layout, and on the keypad.
        let mut plus = key(Key::Char('='), CS);
        plus.shifted = Some('+');
        assert_eq!(
            map.lookup(&plus),
            Some(ActionRef::from(Action::IncreaseFontSize))
        );
        assert_eq!(
            map.lookup(&key(
                Key::Named(NamedKey::Keypad(KeypadKey::Add)),
                Modifiers::CTRL
            )),
            Some(ActionRef::from(Action::IncreaseFontSize))
        );
        assert_eq!(
            map.lookup(&key(Key::Char('-'), Modifiers::CTRL)),
            Some(ActionRef::from(Action::DecreaseFontSize))
        );
        // A Cyrillic layout: the logical key is `с`, the base layout key `c`.
        let mut cyr = key(Key::Char('с'), CS);
        cyr.base_layout = Some('c');
        assert_eq!(map.lookup(&cyr), Some(ActionRef::from(Action::Copy)));

        let mut cfg = BTreeMap::new();
        cfg.insert("ctrl+shift+c".to_owned(), Action::None.into());
        cfg.insert("Alt+C".to_owned(), Action::Copy.into());
        cfg.insert("bogus+x".to_owned(), Action::Paste.into());
        let (map, errs) = Keymap::build(&cfg);
        assert_eq!(errs, [ChordError("bogus+x".into())]);
        assert_eq!(map.lookup(&key(Key::Char('c'), CS)), None);
        assert_eq!(
            map.lookup(&key(Key::Char('c'), Modifiers::ALT)),
            Some(ActionRef::from(Action::Copy))
        );
        // Untouched defaults remain.
        assert_eq!(
            map.lookup(&key(Key::Char('v'), CS)),
            Some(ActionRef::from(Action::Paste))
        );
    }
}
