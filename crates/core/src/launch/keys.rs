//! Key names for `send --key`, in the spellings tmux's `send-keys` uses,
//! so that a program written for tmux sends the same words: `Enter`,
//! `Escape`, `Tab`, `BTab` (Shift+Tab), `Space`, `BSpace`, the arrows `Up`,
//! `Down`, `Left`, `Right`, `Home`, `End`, `PPage` or `PageUp`, `NPage` or
//! `PageDown`, `IC` or `Insert`, `DC` or `Delete`, `F1` to `F12`, and one
//! character; each after any of the prefixes `C-` (Ctrl), `M-` (Alt) and
//! `S-` (Shift) in any order (`C-c`, `S-Enter`, `C-M-x`). A name of more
//! than one character is matched without regard to case.
//!
//! The result is the protocol's own key type
//! ([`crabitty_session_proto::automation::KeyPress`]); the background
//! session service turns it into bytes for the pane's keyboard modes.

use crabitty_session_proto::automation::{FUNCTION_KEYS, Key, KeyMods, KeyPress};

/// Longest key name taken (with its prefixes).
pub const KEY_NAME_MAX: usize = 32;

/// The names a key may have (other than one character), and the key.
const NAMES: &[(&str, Key)] = &[
    ("Enter", Key::Enter),
    ("Escape", Key::Escape),
    ("Tab", Key::Tab),
    ("Space", Key::Space),
    ("BSpace", Key::Backspace),
    ("Up", Key::Up),
    ("Down", Key::Down),
    ("Left", Key::Left),
    ("Right", Key::Right),
    ("Home", Key::Home),
    ("End", Key::End),
    ("PPage", Key::PageUp),
    ("PageUp", Key::PageUp),
    ("NPage", Key::PageDown),
    ("PageDown", Key::PageDown),
    ("IC", Key::Insert),
    ("Insert", Key::Insert),
    ("DC", Key::Delete),
    ("Delete", Key::Delete),
];

/// The sentence for a name that is not a key.
fn unknown(name: &str) -> String {
    format!(
        "send --key: {name:?} is not a key name; a key is Enter, Escape, Tab, BTab, Space, \
         BSpace, Up, Down, Left, Right, Home, End, PPage, NPage, IC, DC, F1 to F12 or one \
         character, after C-, M- and S- in any order"
    )
}

/// Parses one key name (see the module documentation). `Err` holds the
/// sentence that names it.
pub fn parse_key(word: &str) -> Result<KeyPress, String> {
    if word.is_empty() || word.len() > KEY_NAME_MAX {
        return Err(unknown(word));
    }
    let mut mods = 0u8;
    let mut rest = word;
    // A prefix is a letter and `-` with something after it.
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        let bit = match rest.as_bytes()[0] {
            b'C' => KeyMods::CTRL,
            b'M' => KeyMods::ALT,
            b'S' => KeyMods::SHIFT,
            _ => break,
        };
        if mods & bit != 0 {
            return Err(format!(
                "send --key: {word:?} names the same modifier twice"
            ));
        }
        mods |= bit;
        rest = &rest[2..];
    }
    let mut chars = rest.chars();
    let key = match (chars.next(), chars.next()) {
        (Some(c), None) => {
            if c.is_control() {
                return Err(unknown(word));
            }
            Key::Char(c)
        }
        _ => {
            if rest.eq_ignore_ascii_case("BTab") {
                mods |= KeyMods::SHIFT;
                Key::Tab
            } else if let Some(n) = NAMES
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(rest))
                .map(|(_, k)| *k)
            {
                n
            } else {
                function_key(rest).ok_or_else(|| unknown(word))?
            }
        }
    };
    Ok(KeyPress {
        key,
        mods: KeyMods(mods),
    })
}

/// `F1` to `F12` (either case), no leading zero.
fn function_key(s: &str) -> Option<Key> {
    let digits = s.strip_prefix('F').or_else(|| s.strip_prefix('f'))?;
    if digits.is_empty() || digits.len() > 2 || digits.starts_with('0') {
        return None;
    }
    let n: u8 = digits.parse().ok()?;
    (1..=FUNCTION_KEYS).contains(&n).then_some(Key::F(n))
}

/// The canonical name of a key: the prefixes in the order `C-`, `M-`,
/// `S-`, then tmux's name (`BTab` for Shift+Tab). [`parse_key`] reads it
/// back to the same key.
#[must_use]
pub fn key_name(k: &KeyPress) -> String {
    let mut mods = k.mods.0;
    let mut out = String::new();
    let name: String = match k.key {
        Key::Char(c) => c.to_string(),
        Key::Tab if mods & KeyMods::SHIFT != 0 => {
            mods &= !KeyMods::SHIFT;
            "BTab".into()
        }
        Key::F(n) => format!("F{n}"),
        other => NAMES
            .iter()
            .find(|(_, k)| *k == other)
            .map_or("?", |(n, _)| *n)
            .into(),
    };
    for (bit, p) in [
        (KeyMods::CTRL, "C-"),
        (KeyMods::ALT, "M-"),
        (KeyMods::SHIFT, "S-"),
    ] {
        if mods & bit != 0 {
            out.push_str(p);
        }
    }
    out.push_str(&name);
    out
}

/// Fuzz bodies (`fuzz/fuzz_targets/ctl_keys.rs` and the stable replay
/// test).
pub mod fuzz {
    /// The key name parser: never panics, and what parses prints back to a
    /// name that parses to the same key.
    pub fn ctl_keys(data: &[u8]) {
        let Ok(s) = std::str::from_utf8(data) else {
            return;
        };
        if let Ok(k) = super::parse_key(s) {
            let name = super::key_name(&k);
            assert_eq!(super::parse_key(&name), Ok(k), "{s:?} printed as {name:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(key: Key, mods: u8) -> KeyPress {
        KeyPress {
            key,
            mods: KeyMods(mods),
        }
    }

    #[test]
    fn tmux_spellings_parse() {
        const C: u8 = KeyMods::CTRL;
        const M: u8 = KeyMods::ALT;
        const S: u8 = KeyMods::SHIFT;
        let table: &[(&str, KeyPress)] = &[
            ("Enter", k(Key::Enter, 0)),
            ("enter", k(Key::Enter, 0)),
            ("Escape", k(Key::Escape, 0)),
            ("Tab", k(Key::Tab, 0)),
            ("BTab", k(Key::Tab, S)),
            ("Space", k(Key::Space, 0)),
            ("BSpace", k(Key::Backspace, 0)),
            ("Up", k(Key::Up, 0)),
            ("Down", k(Key::Down, 0)),
            ("Left", k(Key::Left, 0)),
            ("Right", k(Key::Right, 0)),
            ("Home", k(Key::Home, 0)),
            ("End", k(Key::End, 0)),
            ("PPage", k(Key::PageUp, 0)),
            ("PageUp", k(Key::PageUp, 0)),
            ("NPage", k(Key::PageDown, 0)),
            ("PageDown", k(Key::PageDown, 0)),
            ("IC", k(Key::Insert, 0)),
            ("Insert", k(Key::Insert, 0)),
            ("DC", k(Key::Delete, 0)),
            ("Delete", k(Key::Delete, 0)),
            ("F1", k(Key::F(1), 0)),
            ("F12", k(Key::F(12), 0)),
            ("x", k(Key::Char('x'), 0)),
            ("X", k(Key::Char('X'), 0)),
            ("-", k(Key::Char('-'), 0)),
            ("é", k(Key::Char('é'), 0)),
            ("C-c", k(Key::Char('c'), C)),
            ("C--", k(Key::Char('-'), C)),
            ("S-Enter", k(Key::Enter, S)),
            ("C-M-x", k(Key::Char('x'), C | M)),
            ("M-C-x", k(Key::Char('x'), C | M)),
            ("C-S-M-F5", k(Key::F(5), C | M | S)),
            ("C-BTab", k(Key::Tab, C | S)),
            ("C", k(Key::Char('C'), 0)),
            ("M-C", k(Key::Char('C'), M)),
        ];
        for (name, want) in table {
            assert_eq!(parse_key(name).as_ref(), Ok(want), "{name}");
            let back = key_name(want);
            assert_eq!(parse_key(&back).as_ref(), Ok(want), "{name} as {back}");
        }
        assert_eq!(key_name(&k(Key::Tab, S)), "BTab");
        assert_eq!(key_name(&k(Key::Char('x'), C | M)), "C-M-x");
        assert_eq!(key_name(&k(Key::PageUp, 0)), "PPage");
    }

    #[test]
    fn unknown_names_are_named_in_the_refusal() {
        for bad in [
            "",
            "Enterr",
            "F0",
            "F13",
            "F01",
            "C-",
            "M-",
            "C-C-x",
            "S-S-Tab",
            "xy",
            "\u{7}",
            "C-\u{1b}",
            "Ctrl-c",
            "c-x",
            "PgUp",
            &"x".repeat(33),
        ] {
            let e = parse_key(bad).expect_err(bad);
            assert!(e.starts_with("send --key: "), "{bad:?}: {e}");
        }
        assert!(parse_key("Enterr").unwrap_err().contains("\"Enterr\""));
    }
}
