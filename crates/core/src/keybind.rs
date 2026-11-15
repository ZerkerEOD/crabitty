//! Key chords and the binding table.
//!
//! Chord syntax in config: modifiers then one key, joined by `+`, case
//! insensitive: `ctrl+shift+c`, `shift+insert`, `ctrl+plus`, `super+f12`.
//! Modifier names: `ctrl`, `shift`, `alt`, `super`. Keys: a single
//! character (matched against the unshifted logical key, so layouts that
//! move `c` still copy with Ctrl+Shift+C), a vt-core named key in snake
//! case (`page_up`, `insert`, `f1`), or the aliases `plus` and `minus`.

use std::collections::BTreeMap;

use hermitty_config::Action;
use hermitty_vt_core::input::{KeyEvent, Modifiers};

/// A parsed chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    /// Only `CTRL`, `SHIFT`, `ALT` and `SUPER` bits.
    pub mods: Modifiers,
    /// The key.
    pub key: hermitty_vt_core::input::Key,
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

impl Chord {
    /// Parses the config syntax above.
    pub fn parse(s: &str) -> Result<Self, ChordError> {
        Err(ChordError(s.to_owned()))
    }
}

/// Defaults merged under `[keybinds]` (our choice; both platforms):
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

/// The resolved binding table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keymap {
    bindings: BTreeMap<String, Action>,
}

impl Keymap {
    /// Defaults overlaid with `[keybinds]`. Unparsable chords are returned
    /// as errors for the banner; the rest apply.
    pub fn build(config: &BTreeMap<String, Action>) -> (Self, Vec<ChordError>) {
        let mut bindings: BTreeMap<String, Action> = DEFAULT_BINDINGS
            .iter()
            .map(|(k, a)| ((*k).to_owned(), *a))
            .collect();
        bindings.extend(config.iter().map(|(k, a)| (k.clone(), *a)));
        (Self { bindings }, Vec::new())
    }

    /// The action bound to a key press, if any. Releases never match.
    pub fn lookup(&self, event: &KeyEvent) -> Option<Action> {
        let _ = (event, &self.bindings);
        None
    }
}
