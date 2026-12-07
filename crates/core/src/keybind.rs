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
//!
//! Writing: [`Chord::to_config`] gives the config form back
//! (`ctrl+shift+page_up`), so that a chord the settings window records can
//! be written to `[keybinds]`; [`Chord::parse`] reads it as the same chord.
//! [`chord_from_event`] turns a key press into a chord for that recorder.
//!
//! On macOS the menu bar's Command shortcuts are default bindings too
//! ([`MACOS_MENU_CHORDS`]): `[keybinds]` can change or remove them, and the
//! menu shows what [`Keymap::menu_chord`] says. Some keys stay with the
//! system ([`reserved`]).

use crabitty_config::{Action, ActionRef};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};

use crate::action::{ActionError, ActionRegistry, BUILTIN_ACTIONS};

/// The modifier bits bindings consider.
pub(crate) const BINDING_MODS: u8 =
    Modifiers::CTRL.0 | Modifiers::SHIFT.0 | Modifiers::ALT.0 | Modifiers::SUPER.0;

/// The named keys of the config syntax. Where a key has two names, the
/// first is the one [`Chord::to_config`] writes. `f1` to `f35` and `kp_0`
/// to `kp_9` are read by pattern.
const NAMED_KEYS: &[(&str, NamedKey)] = &[
    ("escape", NamedKey::Escape),
    ("esc", NamedKey::Escape),
    ("enter", NamedKey::Enter),
    ("return", NamedKey::Enter),
    ("tab", NamedKey::Tab),
    ("backspace", NamedKey::Backspace),
    ("insert", NamedKey::Insert),
    ("delete", NamedKey::Delete),
    ("left", NamedKey::Left),
    ("right", NamedKey::Right),
    ("up", NamedKey::Up),
    ("down", NamedKey::Down),
    ("page_up", NamedKey::PageUp),
    ("page_down", NamedKey::PageDown),
    ("home", NamedKey::Home),
    ("end", NamedKey::End),
    ("caps_lock", NamedKey::CapsLock),
    ("scroll_lock", NamedKey::ScrollLock),
    ("num_lock", NamedKey::NumLock),
    ("print_screen", NamedKey::PrintScreen),
    ("pause", NamedKey::Pause),
    ("menu", NamedKey::Menu),
    ("kp_add", NamedKey::Keypad(KeypadKey::Add)),
    ("kp_subtract", NamedKey::Keypad(KeypadKey::Subtract)),
    ("kp_multiply", NamedKey::Keypad(KeypadKey::Multiply)),
    ("kp_divide", NamedKey::Keypad(KeypadKey::Divide)),
    ("kp_enter", NamedKey::Keypad(KeypadKey::Enter)),
    ("kp_decimal", NamedKey::Keypad(KeypadKey::Decimal)),
];

/// Characters written by name: `+` would be read as a separator, a space
/// would be trimmed.
const CHAR_NAMES: &[(&str, char)] = &[("plus", '+'), ("minus", '-'), ("space", ' ')];

/// The character Shift gives on a US layout, for the keys where it is not
/// the capital letter. Used only to see that two spellings of a chord
/// (`ctrl+plus` and `ctrl+shift+=`) name the same key, and for the macOS
/// menu, whose shortcuts are written with the shifted character.
const US_SHIFTED: &[(char, char)] = &[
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
    ('`', '~'),
];

/// The character Shift gives with `c` on a US layout, if it is not a
/// letter.
pub(crate) fn us_shifted(c: char) -> Option<char> {
    US_SHIFTED.iter().find(|(k, _)| *k == c).map(|(_, s)| *s)
}

/// Which system's rules apply ([`reserved`], [`Chord::label`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum System {
    /// Linux and the other Unix systems.
    Linux,
    /// macOS.
    MacOs,
    /// Windows.
    Windows,
}

impl System {
    /// The system this program was built for.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// This system as the settings table names it
    /// (`crabitty_config::System`).
    pub const fn in_config(self) -> crabitty_config::System {
        match self {
            Self::Linux => crabitty_config::System::Linux,
            Self::MacOs => crabitty_config::System::Macos,
            Self::Windows => crabitty_config::System::Windows,
        }
    }
}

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
    if let Some((_, c)) = CHAR_NAMES.iter().find(|(n, _)| *n == name) {
        return Some(Key::Char(*c));
    }
    if let Some((_, k)) = NAMED_KEYS.iter().find(|(n, _)| *n == name) {
        return Some(Key::Named(*k));
    }
    let n = if let Some(d) = name.strip_prefix("kp_")
        && let Ok(d) = d.parse::<u8>()
        && d <= 9
    {
        NamedKey::Keypad(KeypadKey::Digit(d))
    } else if let Some(f) = name.strip_prefix('f')
        && let Ok(f) = f.parse::<u8>()
        && (1..=35).contains(&f)
    {
        NamedKey::F(f)
    } else {
        return None;
    };
    Some(Key::Named(n))
}

/// The config name of `key`: its character, or the first name of
/// [`NAMED_KEYS`] and [`CHAR_NAMES`]. `None` for a key the parser has no
/// name for (a media key, a modifier key) and for a character it would
/// read back as another (a capital letter, white space, a control
/// character).
fn config_key_name(key: Key) -> Option<String> {
    match key {
        Key::Char(c) => {
            if let Some((n, _)) = CHAR_NAMES.iter().find(|(_, k)| *k == c) {
                return Some((*n).to_owned());
            }
            if c.is_control() || c.is_whitespace() {
                return None;
            }
            // The parser lowers the case of the whole chord.
            let mut lower = c.to_lowercase();
            if lower.next() != Some(c) || lower.next().is_some() {
                return None;
            }
            Some(c.to_string())
        }
        Key::Named(NamedKey::F(f)) if (1..=35).contains(&f) => Some(format!("f{f}")),
        Key::Named(NamedKey::Keypad(KeypadKey::Digit(d))) if d <= 9 => Some(format!("kp_{d}")),
        Key::Named(n) => NAMED_KEYS
            .iter()
            .find(|(_, k)| *k == n)
            .map(|(name, _)| (*name).to_owned()),
    }
}

/// Whether `key` is a modifier or lock key: pressed alone it is not a
/// chord ([`chord_from_event`]).
pub fn is_modifier_key(key: Key) -> bool {
    use NamedKey as N;
    matches!(
        key,
        Key::Named(
            N::LeftShift
                | N::LeftControl
                | N::LeftAlt
                | N::LeftSuper
                | N::LeftHyper
                | N::LeftMeta
                | N::RightShift
                | N::RightControl
                | N::RightAlt
                | N::RightSuper
                | N::RightHyper
                | N::RightMeta
                | N::IsoLevel3Shift
                | N::IsoLevel5Shift
                | N::CapsLock
                | N::NumLock
                | N::ScrollLock
        )
    )
}

/// The chord a key press names, for the settings window's recorder: the
/// modifiers Ctrl, Alt, Shift and Super held (lock states left out) and
/// the key as the keymap sees it (a letter in lower case; the unshifted
/// character, so Ctrl+Shift+] is `ctrl+shift+]`). `None` for a release, a
/// modifier or lock key pressed alone, and a key the config file has no
/// name for (a media key, a keypad arrow). Escape is a chord like any
/// other: the recorder decides that Escape alone stops recording.
pub fn chord_from_event(ev: &KeyEvent) -> Option<Chord> {
    if ev.kind == KeyEventKind::Release || is_modifier_key(ev.key) {
        return None;
    }
    let key = match ev.key {
        Key::Char(c) => {
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(l), None) => Key::Char(l),
                _ => Key::Char(c),
            }
        }
        k => k,
    };
    let chord = Chord {
        mods: Modifiers(ev.mods.0 & BINDING_MODS),
        key,
    };
    // Only a chord the config can hold: written and read back unchanged.
    let text = chord.to_config()?;
    (Chord::parse(&text).ok() == Some(chord)).then_some(chord)
}

/// A key equivalent of the macOS menu bar ([`Chord::menu_key`]): the
/// string `NSMenuItem.keyEquivalent` takes and its modifier flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuKey {
    /// The key equivalent: a character in lower case, the shifted
    /// character of a symbol key (`}` for Shift and `]`), or AppKit's
    /// character for a function key (`\u{F700}` for the up arrow).
    pub key: String,
    /// Control.
    pub control: bool,
    /// Option.
    pub option: bool,
    /// Shift (never set with a shifted symbol: the character carries it).
    pub shift: bool,
    /// Command.
    pub command: bool,
}

/// AppKit's character for a function key (`NSUpArrowFunctionKey` and its
/// neighbours, from 0xF700) or a control character AppKit matches.
fn appkit_key(n: NamedKey) -> Option<char> {
    use NamedKey as N;
    let code: u32 = match n {
        N::Up => 0xF700,
        N::Down => 0xF701,
        N::Left => 0xF702,
        N::Right => 0xF703,
        N::F(f) if (1..=35).contains(&f) => 0xF703 + u32::from(f),
        N::Insert => 0xF727,
        N::Delete => 0xF728,
        N::Home => 0xF729,
        N::End => 0xF72B,
        N::PageUp => 0xF72C,
        N::PageDown => 0xF72D,
        N::PrintScreen => 0xF72E,
        N::ScrollLock => 0xF72F,
        N::Pause => 0xF730,
        N::Menu => 0xF735,
        N::Escape => 0x1B,
        N::Enter => 0x0D,
        N::Tab => 0x09,
        N::Backspace => 0x08,
        _ => return None,
    };
    char::from_u32(code)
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

    /// The config form: modifiers in the order `ctrl`, `alt`, `shift`,
    /// `super`, then the key's name (`ctrl+shift+page_up`, `ctrl+plus`,
    /// `alt+f4`). [`Chord::parse`] reads it as this chord. `None` when the
    /// chord holds another modifier bit or a key the parser has no name
    /// for; a chord [`Chord::parse`] made always has one.
    pub fn to_config(&self) -> Option<String> {
        if self.mods.0 & !BINDING_MODS != 0 {
            return None;
        }
        let key = config_key_name(self.key)?;
        let mut out = String::new();
        for (bit, name) in [
            (Modifiers::CTRL, "ctrl+"),
            (Modifiers::ALT, "alt+"),
            (Modifiers::SHIFT, "shift+"),
            (Modifiers::SUPER, "super+"),
        ] {
            if self.mods.contains(bit) {
                out.push_str(name);
            }
        }
        out.push_str(&key);
        Some(out)
    }

    /// Whether `self` and `other` name the same key: the same chord, or one
    /// written with Shift and the unshifted key and the other with the
    /// character Shift gives on a US layout (`ctrl+shift+=` and
    /// `ctrl+plus`, `super+}` and `shift+super+]`).
    pub fn same_key(&self, other: &Chord) -> bool {
        fn shifted_form(written: &Chord, with_shift: &Chord) -> bool {
            let (Key::Char(w), Key::Char(k)) = (written.key, with_shift.key) else {
                return false;
            };
            !written.mods.contains(Modifiers::SHIFT)
                && with_shift.mods.0 == written.mods.0 | Modifiers::SHIFT.0
                && us_shifted(k) == Some(w)
        }
        self == other || shifted_form(self, other) || shifted_form(other, self)
    }

    /// The macOS menu bar's form of this chord, or `None` when the menu
    /// cannot show it (a keypad key, a lock key, another modifier bit).
    /// Super is Command. A symbol key with Shift is written as the
    /// character Shift gives on a US layout, as AppKit matches it.
    pub fn menu_key(&self) -> Option<MenuKey> {
        if self.mods.0 & !BINDING_MODS != 0 {
            return None;
        }
        let mut shift = self.mods.contains(Modifiers::SHIFT);
        let key = match self.key {
            Key::Char(c) if c.is_control() => return None,
            Key::Char(c) if shift && us_shifted(c).is_some() => {
                shift = false;
                us_shifted(c)?.to_string()
            }
            Key::Char(c) => c.to_lowercase().collect(),
            Key::Named(n) => appkit_key(n)?.to_string(),
        };
        Some(MenuKey {
            key,
            control: self.mods.contains(Modifiers::CTRL),
            option: self.mods.contains(Modifiers::ALT),
            shift,
            command: self.mods.contains(Modifiers::SUPER),
        })
    }

    /// The form a person reads on `system`: the [`Display`] form
    /// (`Ctrl+Shift+T`), and on macOS the Mac names in the Mac order
    /// (`Ctrl+Option+Shift+Cmd+T`).
    ///
    /// [`Display`]: std::fmt::Display
    pub fn label(&self, system: System) -> String {
        if system != System::MacOs {
            return self.to_string();
        }
        let mut out = String::new();
        for (bit, name) in [
            (Modifiers::CTRL, "Ctrl+"),
            (Modifiers::ALT, "Option+"),
            (Modifiers::SHIFT, "Shift+"),
            (Modifiers::SUPER, "Cmd+"),
        ] {
            if self.mods.contains(bit) {
                out.push_str(name);
            }
        }
        out.push_str(&key_name(self.key));
        out
    }
}

/// Why a key that types a character cannot run an action.
pub const TYPES_A_CHARACTER: &str = "This key types a character, so it cannot run an action. \
     Hold Ctrl or another modifier key with it.";
/// Why Option with a character key cannot run an action on macOS.
pub const OPTION_TYPES_ON_MACOS: &str = "On macOS, Option with a letter, digit or sign types a \
     character, so it cannot run an action.";
/// Why a key macOS keeps cannot run an action.
pub const KEPT_BY_MACOS: &str = "macOS keeps this key for itself.";
/// Why a key Windows keeps cannot run an action.
pub const KEPT_BY_WINDOWS: &str = "Windows keeps this key for itself.";
/// Why a key most Linux desktops keep cannot run an action.
pub const KEPT_BY_LINUX: &str = "Most Linux desktops keep this key for themselves.";

/// Keys macOS keeps: the menu bar's AppKit items (Hide, Hide Others,
/// Minimise), the application and window switchers, Spotlight and the
/// character viewer, locking the screen, screenshots, Force Quit and
/// hiding the Dock.
const MACOS_RESERVED: &[&str] = &[
    "super+h",
    "alt+super+h",
    "super+m",
    "super+tab",
    "shift+super+tab",
    "super+`",
    "super+space",
    "ctrl+super+space",
    "ctrl+super+q",
    "shift+super+3",
    "shift+super+4",
    "shift+super+5",
    "alt+super+escape",
    "alt+super+d",
];

/// Keys Windows keeps: closing and switching windows, the window menu,
/// the Start menu, the security screen, Task Manager, and the Windows-key
/// shortcuts for locking, the desktop, File Explorer, Run and Task View.
const WINDOWS_RESERVED: &[&str] = &[
    "alt+f4",
    "alt+tab",
    "alt+shift+tab",
    "alt+space",
    "alt+escape",
    "ctrl+escape",
    "ctrl+alt+delete",
    "ctrl+shift+escape",
    "super+l",
    "super+d",
    "super+e",
    "super+r",
    "super+tab",
];

/// Keys most Linux desktops keep: switching and closing windows, and the
/// keys the system takes before any window (Ctrl+Alt+Delete,
/// Ctrl+Alt+Backspace, and Ctrl+Alt with F1 to F12, which switch to a text
/// console).
const LINUX_RESERVED: &[&str] = &[
    "alt+tab",
    "alt+shift+tab",
    "alt+f4",
    "ctrl+alt+delete",
    "ctrl+alt+backspace",
];

/// Why `chord` cannot be bound on `system`, or `None` when it can:
/// - a character key with no modifier but Shift types that character;
/// - on macOS, Option with a character key types a character (the
///   person's decision for this program: Option is never a modifier for
///   such keys), whatever Shift does;
/// - keys the system or its desktop keep ([`MACOS_RESERVED`],
///   [`WINDOWS_RESERVED`], [`LINUX_RESERVED`] and Ctrl+Alt+F1 to F12 on
///   Linux), compared with [`Chord::same_key`].
pub fn reserved(system: System, chord: &Chord) -> Option<&'static str> {
    let held = |m: Modifiers| chord.mods.contains(m);
    if let Key::Char(_) = chord.key {
        if !held(Modifiers::CTRL) && !held(Modifiers::ALT) && !held(Modifiers::SUPER) {
            return Some(TYPES_A_CHARACTER);
        }
        if system == System::MacOs
            && held(Modifiers::ALT)
            && !held(Modifiers::CTRL)
            && !held(Modifiers::SUPER)
        {
            return Some(OPTION_TYPES_ON_MACOS);
        }
    }
    let (list, why) = match system {
        System::MacOs => (MACOS_RESERVED, KEPT_BY_MACOS),
        System::Windows => (WINDOWS_RESERVED, KEPT_BY_WINDOWS),
        System::Linux => (LINUX_RESERVED, KEPT_BY_LINUX),
    };
    if list
        .iter()
        .filter_map(|s| Chord::parse(s).ok())
        .any(|r| r.same_key(chord))
    {
        return Some(why);
    }
    if system == System::Linux
        && chord.mods.0 == Modifiers::CTRL.0 | Modifiers::ALT.0
        && matches!(chord.key, Key::Named(NamedKey::F(1..=12)))
    {
        return Some(KEPT_BY_LINUX);
    }
    None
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

/// The Command shortcuts of the macOS menu bar, as default bindings
/// (chord, action id): the usual Mac keys (Command+T a new tab, Command+W
/// closes, Command+D a split). They are defaults like the registry's, so
/// `[keybinds]` can change or remove them and the menu follows
/// ([`Keymap::menu_chord`]). The menu's AppKit items (Hide, Hide Others,
/// Minimise) keep their keys ([`reserved`]).
pub const MACOS_MENU_CHORDS: &[(&str, &str)] = &[
    ("super+,", "open_settings"),
    ("super+q", "quit"),
    ("super+n", "new_window"),
    ("super+t", "new_tab"),
    ("super+d", "split_right"),
    ("shift+super+d", "split_down"),
    ("super+w", "close_pane"),
    ("shift+super+w", "close_window"),
    ("super+c", "copy"),
    ("super+v", "paste"),
    ("super+a", "select_all"),
    ("super+f", "search"),
    ("super+g", "search_next"),
    ("shift+super+g", "search_previous"),
    ("super+k", "clear_scrollback"),
    ("super+=", "increase_font_size"),
    ("super+minus", "decrease_font_size"),
    ("super+0", "reset_font_size"),
    ("shift+super+o", "open_overview"),
    ("shift+super+p", "open_palette"),
    ("ctrl+super+f", "toggle_fullscreen"),
    ("super+}", "next_tab"),
    ("super+{", "previous_tab"),
    ("super+]", "next_pane"),
    ("super+[", "previous_pane"),
];

/// The menu chords that are defaults on `system`: [`MACOS_MENU_CHORDS`]
/// on macOS, none elsewhere.
pub const fn menu_chords(system: System) -> &'static [(&'static str, &'static str)] {
    match system {
        System::MacOs => MACOS_MENU_CHORDS,
        System::Linux | System::Windows => &[],
    }
}

/// The default chords of every built-in action on `system`
/// (`action::BUILTIN_ACTIONS`, spec section 6.3, with
/// [`ActionSpec::chords_on`](crate::action::ActionSpec::chords_on)),
/// parsed, in table order, then the menu chords of that system
/// ([`menu_chords`]). The reference config file of each system lists
/// exactly these.
pub fn default_bindings_for(system: System) -> Vec<(Chord, ActionRef)> {
    let mut out = Vec::new();
    for spec in BUILTIN_ACTIONS {
        let Ok(action) = ActionRef::parse(spec.id) else {
            continue;
        };
        for chord in spec.chords_on(system) {
            if let Ok(c) = Chord::parse(chord) {
                out.push((c, action.clone()));
            }
        }
    }
    for (chord, id) in menu_chords(system) {
        if let (Ok(c), Ok(a)) = (Chord::parse(chord), ActionRef::parse(id)) {
            out.push((c, a));
        }
    }
    out
}

/// The default bindings of this system ([`default_bindings_for`] of
/// [`System::current`]).
pub fn default_bindings() -> Vec<(Chord, ActionRef)> {
    default_bindings_for(System::current())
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

    /// The shortcut the macOS menu bar shows for the built-in action
    /// `action_id` (no argument): the chord with Super (Command) bound to
    /// it, the person's own before the default ([`MACOS_MENU_CHORDS`]), and
    /// only one the menu can show ([`Chord::menu_key`]). `None` when no
    /// such chord is bound: the item then has no shortcut, and any other
    /// chord bound to the action still runs it through the keymap. A chord
    /// is bound to one action at most, so no two items get the same
    /// shortcut.
    pub fn menu_chord(&self, action_id: &str) -> Option<Chord> {
        let action = ActionRef::parse(action_id).ok()?;
        // `[keybinds]` entries come after the defaults.
        self.bindings
            .iter()
            .rev()
            .find(|(c, a)| {
                *a == action && c.mods.contains(Modifiers::SUPER) && c.menu_key().is_some()
            })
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

    /// Every modifier set, as config text, in the writer's order.
    fn modifier_prefixes() -> Vec<String> {
        let names = ["ctrl+", "alt+", "shift+", "super+"];
        (0..16u8)
            .map(|bits| {
                names
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| bits & (1 << i) != 0)
                    .map(|(_, n)| *n)
                    .collect()
            })
            .collect()
    }

    /// Broken, this shows a chord the settings window records being written
    /// to the file as something that reads back as another key (or not at
    /// all): every default chord of every action, the macOS menu's chords,
    /// and every key name the parser knows with every modifier set.
    #[test]
    fn every_chord_the_parser_accepts_is_written_back_as_itself() {
        let mut texts: Vec<String> = Vec::new();
        for spec in BUILTIN_ACTIONS {
            texts.extend(spec.default_chords.iter().map(|c| (*c).to_owned()));
        }
        texts.push(crate::action::HELP_CHORD.to_owned());
        texts.extend(MACOS_MENU_CHORDS.iter().map(|(c, _)| (*c).to_owned()));
        let mut keys: Vec<String> = NAMED_KEYS.iter().map(|(n, _)| (*n).to_owned()).collect();
        keys.extend(CHAR_NAMES.iter().map(|(n, _)| (*n).to_owned()));
        keys.extend((1..=35).map(|f| format!("f{f}")));
        keys.extend((0..=9).map(|d| format!("kp_{d}")));
        // `+` alone does not parse (it is the separator); `plus` names it.
        keys.extend(
            (0x21u8..=0x7e)
                .filter(|b| *b != b'+')
                .map(|b| char::from(b).to_string()),
        );
        keys.extend(["é", "с", "ß", "ü"].map(str::to_owned));
        for prefix in modifier_prefixes() {
            for k in &keys {
                texts.push(format!("{prefix}{k}"));
            }
        }
        assert!(texts.len() > 16 * 150);
        for t in &texts {
            let c = Chord::parse(t).unwrap_or_else(|e| panic!("{t:?}: {e}"));
            let written = c
                .to_config()
                .unwrap_or_else(|| panic!("{t:?} has no config form"));
            assert_eq!(
                Chord::parse(&written),
                Ok(c),
                "{t:?} written as {written:?}"
            );
            // Written once more, nothing changes.
            assert_eq!(c.to_config().as_deref(), Some(written.as_str()), "{t:?}");
        }
        // Canonical names, in the writer's order.
        let w = |t: &str| Chord::parse(t).unwrap().to_config().unwrap();
        assert_eq!(w("Shift+Ctrl+Page_Up"), "ctrl+shift+page_up");
        assert_eq!(w("ctrl++"), "ctrl+plus");
        assert_eq!(w("ctrl+-"), "ctrl+minus");
        assert_eq!(w("esc"), "escape");
        assert_eq!(w("super+alt+return"), "alt+super+enter");
        assert_eq!(w("ctrl+shift+space"), "ctrl+shift+space");
        assert_eq!(w("kp_7"), "kp_7");
        // Keys the config cannot name have no form.
        let media = Chord {
            mods: Modifiers::CTRL,
            key: Key::Named(NamedKey::MediaPlay),
        };
        assert_eq!(media.to_config(), None);
        let capital = Chord {
            mods: Modifiers::CTRL,
            key: Key::Char('A'),
        };
        assert_eq!(capital.to_config(), None);
        let hyper = Chord {
            mods: Modifiers::HYPER,
            key: Key::Char('a'),
        };
        assert_eq!(hyper.to_config(), None);
    }

    fn press(k: Key, mods: Modifiers) -> KeyEvent {
        key(k, mods)
    }

    /// Broken, this shows the recorder taking a modifier pressed alone as a
    /// chord, writing Shift and a letter as a capital the parser would not
    /// give back, or losing a named key.
    #[test]
    fn chords_from_key_presses() {
        use NamedKey as N;
        for m in [
            N::LeftShift,
            N::RightShift,
            N::LeftControl,
            N::RightControl,
            N::LeftAlt,
            N::RightAlt,
            N::LeftSuper,
            N::RightSuper,
            N::LeftMeta,
            N::LeftHyper,
            N::IsoLevel3Shift,
            N::CapsLock,
            N::NumLock,
        ] {
            assert_eq!(chord_from_event(&press(Key::Named(m), CS)), None, "{m:?}");
        }
        // Shift and a letter, with the letter in either case.
        let shift_a = Chord::parse("shift+a").unwrap();
        assert_eq!(
            chord_from_event(&press(Key::Char('a'), Modifiers::SHIFT)),
            Some(shift_a)
        );
        assert_eq!(
            chord_from_event(&press(Key::Char('A'), Modifiers::SHIFT)),
            Some(shift_a)
        );
        assert_eq!(shift_a.to_config().as_deref(), Some("shift+a"));
        // Lock states are left out.
        assert_eq!(
            chord_from_event(&press(
                Key::Char('t'),
                CS | Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK
            )),
            Chord::parse("ctrl+shift+t").ok()
        );
        // Keys with names.
        for (k, mods, want) in [
            (N::PageUp, Modifiers::CTRL, "ctrl+page_up"),
            (N::F(5), Modifiers::NONE, "f5"),
            (N::Escape, Modifiers::NONE, "escape"),
            (N::Escape, Modifiers::CTRL, "ctrl+escape"),
            (N::Keypad(KeypadKey::Digit(3)), Modifiers::ALT, "alt+kp_3"),
            (N::Insert, Modifiers::SHIFT, "shift+insert"),
        ] {
            let c =
                chord_from_event(&press(Key::Named(k), mods)).unwrap_or_else(|| panic!("{k:?}"));
            assert_eq!(c.to_config().as_deref(), Some(want));
        }
        // A space and a plus have names.
        assert_eq!(
            chord_from_event(&press(Key::Char(' '), CS))
                .and_then(|c| c.to_config())
                .as_deref(),
            Some("ctrl+shift+space")
        );
        // Keys the config cannot name, and releases, are not chords.
        assert_eq!(
            chord_from_event(&press(Key::Named(N::MediaPlay), Modifiers::NONE)),
            None
        );
        assert_eq!(
            chord_from_event(&press(
                Key::Named(N::Keypad(KeypadKey::Up)),
                Modifiers::CTRL
            )),
            None
        );
        let mut up = press(Key::Char('t'), CS);
        up.kind = KeyEventKind::Release;
        assert_eq!(chord_from_event(&up), None);
        // A recorded chord runs its binding: what the recorder writes is
        // what the keymap matches.
        let ev = press(Key::Char(']'), CS);
        let c = chord_from_event(&ev).unwrap();
        let mut cfg = BTreeMap::new();
        cfg.insert(c.to_config().unwrap(), ActionRef::parse("new_tab").unwrap());
        let (map, _) = Keymap::build(&cfg);
        assert_eq!(map.lookup(&ev), ActionRef::parse("new_tab").ok());
    }

    /// Broken, this shows two spellings of one key seen as different keys
    /// (so the settings window misses a conflict), or two keys seen as one.
    #[test]
    fn spellings_of_the_same_key() {
        let p = |t: &str| Chord::parse(t).unwrap();
        assert!(p("ctrl+plus").same_key(&p("ctrl+shift+=")));
        assert!(p("ctrl+shift+=").same_key(&p("ctrl+plus")));
        assert!(p("super+}").same_key(&p("shift+super+]")));
        assert!(p("ctrl+a").same_key(&p("Ctrl+A")));
        assert!(!p("super+}").same_key(&p("super+]")));
        assert!(!p("ctrl+plus").same_key(&p("ctrl+=")));
        assert!(!p("ctrl+shift+a").same_key(&p("ctrl+a")));
        assert!(!p("alt+plus").same_key(&p("ctrl+shift+=")));
    }

    /// Broken, this shows the macOS menu showing a shortcut AppKit does not
    /// match (Shift with a symbol, an arrow), or one for a key it cannot
    /// show.
    #[test]
    fn menu_keys() {
        let mk = |t: &str| Chord::parse(t).unwrap().menu_key();
        let item = |key: &str, control, option, shift, command| MenuKey {
            key: key.to_owned(),
            control,
            option,
            shift,
            command,
        };
        assert_eq!(mk("super+t"), Some(item("t", false, false, false, true)));
        assert_eq!(
            mk("shift+super+d"),
            Some(item("d", false, false, true, true))
        );
        assert_eq!(mk("super+}"), Some(item("}", false, false, false, true)));
        assert_eq!(
            mk("shift+super+]"),
            Some(item("}", false, false, false, true))
        );
        assert_eq!(mk("super+="), Some(item("=", false, false, false, true)));
        assert_eq!(
            mk("ctrl+super+f"),
            Some(item("f", true, false, false, true))
        );
        assert_eq!(
            mk("alt+super+up"),
            Some(item("\u{F700}", false, true, false, true))
        );
        assert_eq!(
            mk("super+f1"),
            Some(item("\u{F704}", false, false, false, true))
        );
        assert_eq!(mk("super+kp_1"), None);
        assert_eq!(mk("super+caps_lock"), None);
    }

    /// Broken, this shows the macOS menu keeping a shortcut the person
    /// removed or moved, or showing a chord without Command.
    #[test]
    fn the_menu_follows_the_keymap() {
        let r = |id: &str| ActionRef::parse(id).unwrap();
        let p = |t: &str| Chord::parse(t).unwrap();
        // Defaults: the menu chords on macOS, none elsewhere (the defaults
        // there have no Command key).
        let (map, _) = Keymap::build(&BTreeMap::new());
        if cfg!(target_os = "macos") {
            assert_eq!(map.menu_chord("new_tab"), Some(p("super+t")));
            assert_eq!(map.menu_chord("next_tab"), Some(p("super+}")));
            assert_eq!(
                map.lookup(&key(Key::Char('t'), Modifiers::SUPER)),
                Some(r("new_tab"))
            );
        } else {
            assert_eq!(map.menu_chord("new_tab"), None);
            assert_eq!(map.lookup(&key(Key::Char('t'), Modifiers::SUPER)), None);
        }
        // A Command chord the person binds is the menu's, on every system.
        let mut cfg = BTreeMap::new();
        cfg.insert("super+y".to_owned(), r("new_tab"));
        cfg.insert("super+t".to_owned(), r("none"));
        cfg.insert("ctrl+alt+n".to_owned(), r("new_window"));
        let (map, _) = Keymap::build(&cfg);
        assert_eq!(map.menu_chord("new_tab"), Some(p("super+y")));
        // A chord without Command is not the menu's.
        if !cfg!(target_os = "macos") {
            assert_eq!(map.menu_chord("new_window"), None);
        }
        // Removed: no shortcut.
        let mut cfg = BTreeMap::new();
        cfg.insert("super+t".to_owned(), r("none"));
        let (map, _) = Keymap::build(&cfg);
        assert_eq!(map.menu_chord("new_tab"), None);
        // Moved to another action: that action's item shows it.
        let mut cfg = BTreeMap::new();
        cfg.insert("super+t".to_owned(), r("split_right"));
        let (map, _) = Keymap::build(&cfg);
        assert_eq!(map.menu_chord("split_right"), Some(p("super+t")));
        assert_eq!(map.menu_chord("new_tab"), None);
        assert_eq!(map.menu_chord("not an id"), None);
    }

    /// Broken, this shows the defaults of one system leaking into another
    /// (a Mac's Command keys on Linux, F1 on a Mac), so that a config file
    /// written for one system lists keys it does not have; or the defaults
    /// in force differing from the list for this system.
    #[test]
    fn each_system_has_its_own_defaults() {
        let p = |t: &str| Chord::parse(t).unwrap();
        let mac = default_bindings_for(System::MacOs);
        let linux = default_bindings_for(System::Linux);
        let windows = default_bindings_for(System::Windows);
        for (c, id) in MACOS_MENU_CHORDS {
            let pair = (p(c), ActionRef::parse(id).unwrap());
            assert!(mac.contains(&pair), "{c}");
            assert!(!linux.iter().any(|(d, _)| *d == pair.0), "{c}");
            assert!(!windows.iter().any(|(d, _)| *d == pair.0), "{c}");
        }
        let f1 = p(crate::action::HELP_CHORD);
        assert!(!mac.iter().any(|(c, _)| *c == f1));
        assert!(
            linux
                .iter()
                .any(|(c, a)| *c == f1 && a.as_str() == "open_help")
        );
        assert!(
            windows
                .iter()
                .any(|(c, a)| *c == f1 && a.as_str() == "open_help")
        );
        assert_eq!(linux, windows);
        assert!(menu_chords(System::Linux).is_empty());
        assert!(menu_chords(System::Windows).is_empty());
        assert_eq!(menu_chords(System::MacOs), MACOS_MENU_CHORDS);
        assert_eq!(default_bindings(), default_bindings_for(System::current()));
    }

    /// Broken, this shows the settings window offering a key the system
    /// takes first, a key that types a character, or Option and a letter on
    /// macOS; or refusing a default binding.
    #[test]
    fn reserved_keys() {
        let p = |t: &str| Chord::parse(t).unwrap();
        for s in [System::Linux, System::MacOs, System::Windows] {
            assert_eq!(reserved(s, &p("a")), Some(TYPES_A_CHARACTER));
            assert_eq!(reserved(s, &p("shift+5")), Some(TYPES_A_CHARACTER));
            assert_eq!(reserved(s, &p("ctrl+shift+t")), None);
            assert_eq!(reserved(s, &p("f5")), None);
            assert_eq!(reserved(s, &p("escape")), None);
            // No default binding of the registry is refused anywhere.
            for (c, a) in default_bindings() {
                if !c.mods.contains(Modifiers::SUPER) {
                    assert_eq!(reserved(s, &c), None, "{s:?} {c} {}", a.as_str());
                }
            }
        }
        // The macOS menu's own chords are not refused there.
        for (c, _) in MACOS_MENU_CHORDS {
            assert_eq!(reserved(System::MacOs, &p(c)), None, "{c}");
        }
        assert_eq!(
            reserved(System::MacOs, &p("alt+e")),
            Some(OPTION_TYPES_ON_MACOS)
        );
        assert_eq!(
            reserved(System::MacOs, &p("alt+shift+2")),
            Some(OPTION_TYPES_ON_MACOS)
        );
        assert_eq!(reserved(System::MacOs, &p("ctrl+alt+e")), None);
        assert_eq!(reserved(System::Linux, &p("alt+e")), None);
        assert_eq!(reserved(System::Windows, &p("alt+e")), None);
        assert_eq!(reserved(System::MacOs, &p("super+h")), Some(KEPT_BY_MACOS));
        assert_eq!(reserved(System::MacOs, &p("super+m")), Some(KEPT_BY_MACOS));
        assert_eq!(
            reserved(System::MacOs, &p("shift+super+4")),
            Some(KEPT_BY_MACOS)
        );
        // Command and `$` is Shift+Command+4 on a US layout.
        assert_eq!(reserved(System::MacOs, &p("super+$")), Some(KEPT_BY_MACOS));
        assert_eq!(reserved(System::MacOs, &p("super+j")), None);
        assert_eq!(reserved(System::Linux, &p("super+h")), None);
        assert_eq!(
            reserved(System::Windows, &p("alt+f4")),
            Some(KEPT_BY_WINDOWS)
        );
        assert_eq!(
            reserved(System::Windows, &p("super+l")),
            Some(KEPT_BY_WINDOWS)
        );
        assert_eq!(reserved(System::Linux, &p("alt+f4")), Some(KEPT_BY_LINUX));
        assert_eq!(
            reserved(System::Linux, &p("ctrl+alt+f2")),
            Some(KEPT_BY_LINUX)
        );
        assert_eq!(reserved(System::Linux, &p("ctrl+alt+f13")), None);
        assert_eq!(reserved(System::Windows, &p("ctrl+alt+f2")), None);
        assert_eq!(reserved(System::MacOs, &p("alt+f4")), None);
    }

    /// Broken, this shows the settings window naming keys with the Linux
    /// words on a Mac, or the Mac words elsewhere.
    #[test]
    fn labels_per_system() {
        let c = Chord::parse("ctrl+alt+shift+super+page_up").unwrap();
        assert_eq!(c.label(System::Linux), "Ctrl+Alt+Shift+Super+Page Up");
        assert_eq!(c.label(System::Windows), c.to_string());
        assert_eq!(c.label(System::MacOs), "Ctrl+Option+Shift+Cmd+Page Up");
    }
}
