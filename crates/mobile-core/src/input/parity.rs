//! Key encoding parity with the desktop (mobile spec 14.3, 20.1): for
//! every `KeyCode`, every combination of Shift, Ctrl, Alt and Meta, press,
//! repeat and release, under each keyboard mode a program can negotiate,
//! the phone's bytes equal the desktop's.
//!
//! The desktop side is built independently of the phone's translation:
//! the key and modifiers come from the desktop's own chord parser
//! (`keybind::Chord`, the names of the configuration), the text and the
//! Shift form follow the GTK shell's rules (text empty while Ctrl, Alt or
//! Super is held and on release; `shifted` is the key's Shift form on a
//! US layout), and both go through `Terminal::encode_key`, the call the
//! desktop window makes. A few literal sequences from the desktop's
//! shared input corpus (`crates/core/tests/input-corpus/keys.toml`) pin
//! the absolute bytes too.

use crabitty_core::keybind::Chord;
use crabitty_vt_core::input::{KeyEvent as VtKey, KeyEventKind};
use crabitty_vt_core::{Config, Size, Terminal};

use super::keys;
use crate::api::{KeyCode, KeyEvent, Modifiers};

/// Program output that sets each keyboard mode (none = legacy).
const SETUPS: [&str; 12] = [
    "",
    "\x1b[?1h",   // DECCKM
    "\x1b[20h",   // LNM
    "\x1b[?67h",  // DECBKM
    "\x1b[?66h",  // DECNKM (keypad application)
    "\x1b[>4;1m", // modifyOtherKeys 1
    "\x1b[>4;2m", // modifyOtherKeys 2
    "\x1b[>1u",   // Kitty: disambiguate
    "\x1b[>3u",   // + event types
    "\x1b[>11u",  // + report all keys
    "\x1b[>13u",  // disambiguate, alternate keys, all keys
    "\x1b[>31u",  // every flag, associated text included
];

/// Named keys and their chord names in the desktop configuration.
fn named() -> Vec<(KeyCode, String)> {
    let mut v: Vec<(KeyCode, String)> = vec![
        (KeyCode::Enter, "enter".into()),
        (KeyCode::Tab, "tab".into()),
        (KeyCode::Backspace, "backspace".into()),
        (KeyCode::Escape, "escape".into()),
        (KeyCode::Up, "up".into()),
        (KeyCode::Down, "down".into()),
        (KeyCode::Left, "left".into()),
        (KeyCode::Right, "right".into()),
        (KeyCode::Home, "home".into()),
        (KeyCode::End, "end".into()),
        (KeyCode::PageUp, "page_up".into()),
        (KeyCode::PageDown, "page_down".into()),
        (KeyCode::Insert, "insert".into()),
        (KeyCode::Delete, "delete".into()),
    ];
    for n in 1..=24 {
        v.push((KeyCode::F { n }, format!("f{n}")));
    }
    v
}

/// Characters with their US-layout Shift forms (the GTK shell's
/// `shifted`), written out here rather than taken from the phone code.
const CHARS: [(char, char); 10] = [
    ('a', 'A'),
    ('z', 'Z'),
    ('c', 'C'),
    ('1', '!'),
    (';', ':'),
    ('/', '?'),
    ('-', '_'),
    ('[', '{'),
    ('\'', '"'),
    ('é', 'É'),
];

fn all_mods() -> impl Iterator<Item = Modifiers> {
    (0u8..16).map(|b| Modifiers {
        shift: b & 1 != 0,
        ctrl: b & 2 != 0,
        alt: b & 4 != 0,
        meta: b & 8 != 0,
    })
}

const KINDS: [KeyEventKind; 3] = [
    KeyEventKind::Press,
    KeyEventKind::Repeat,
    KeyEventKind::Release,
];

fn term(setup: &str) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(80, 24),
        ..Config::default()
    });
    t.advance(setup.as_bytes());
    let mut sink = Vec::new();
    t.take_replies(&mut sink);
    t
}

/// The desktop path: chord parser, GTK text rule, the window's encoder.
fn desktop(
    t: &Terminal,
    m: Modifiers,
    key: &str,
    text: &str,
    shifted: Option<char>,
    kind: KeyEventKind,
) -> Vec<u8> {
    let mut chord = String::new();
    for (on, name) in [
        (m.ctrl, "ctrl+"),
        (m.shift, "shift+"),
        (m.alt, "alt+"),
        (m.meta, "super+"),
    ] {
        if on {
            chord.push_str(name);
        }
    }
    chord.push_str(key);
    let c = Chord::parse(&chord).unwrap_or_else(|e| panic!("{e}"));
    let text = if kind == KeyEventKind::Release || m.ctrl || m.alt || m.meta {
        String::new()
    } else {
        text.to_owned()
    };
    let ev = VtKey {
        key: c.key,
        mods: c.mods,
        kind,
        shifted,
        base_layout: None,
        text,
    };
    let mut out = Vec::new();
    t.encode_key(&ev, &mut out);
    out
}

/// The phone path: the module's translation and the same encoder.
fn phone(t: &Terminal, code: KeyCode, m: Modifiers, kind: KeyEventKind) -> Vec<u8> {
    let ev = KeyEvent {
        code,
        modifiers: m,
        repeat: kind == KeyEventKind::Repeat,
        release: kind == KeyEventKind::Release,
        hardware: true,
    };
    let vt = keys::translate(&ev).expect("a key");
    let mut out = Vec::new();
    t.encode_key(&vt, &mut out);
    out
}

fn show(b: &[u8]) -> String {
    String::from_utf8_lossy(b).escape_debug().to_string()
}

#[test]
fn every_key_and_modifier_matches_the_desktop() {
    let mut n = 0;
    let mut failures = Vec::new();
    let mut check = |what: String, p: Vec<u8>, d: Vec<u8>| {
        n += 1;
        if p != d {
            failures.push(format!(
                "{what}: phone \"{}\" desktop \"{}\"",
                show(&p),
                show(&d)
            ));
        }
    };
    for setup in SETUPS {
        let t = term(setup);
        for m in all_mods() {
            for kind in KINDS {
                let ctx = |k: &str| format!("{setup:?} {m:?} {kind:?} {k}");
                for (code, name) in named() {
                    check(
                        ctx(&name),
                        phone(&t, code, m, kind),
                        desktop(&t, m, &name, "", None, kind),
                    );
                }
                check(
                    ctx("space"),
                    phone(&t, KeyCode::Space, m, kind),
                    desktop(&t, m, "space", " ", None, kind),
                );
                check(
                    ctx("space as text"),
                    phone(&t, KeyCode::Character { text: " ".into() }, m, kind),
                    desktop(&t, m, "space", " ", None, kind),
                );
                for (base, shifted) in CHARS {
                    let typed = if m.shift { shifted } else { base };
                    // The base character, Shift as the modifier says.
                    check(
                        ctx(&base.to_string()),
                        phone(&t, KeyCode::Character { text: base.into() }, m, kind),
                        desktop(
                            &t,
                            m,
                            &base.to_string(),
                            &typed.to_string(),
                            Some(shifted),
                            kind,
                        ),
                    );
                    // The shifted character: Shift is implied.
                    let ms = Modifiers { shift: true, ..m };
                    check(
                        ctx(&shifted.to_string()),
                        phone(
                            &t,
                            KeyCode::Character {
                                text: shifted.into(),
                            },
                            m,
                            kind,
                        ),
                        desktop(
                            &t,
                            ms,
                            &base.to_string(),
                            &shifted.to_string(),
                            Some(shifted),
                            kind,
                        ),
                    );
                }
            }
        }
    }
    // 12 modes x 16 modifier sets x 3 kinds x (38 named + 2 space + 20).
    assert_eq!(n, 12 * 16 * 3 * 60);
    assert!(
        failures.is_empty(),
        "{} of {n} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn corpus_sequences() {
    let ch = |s: &str| KeyCode::Character { text: s.into() };
    let none = Modifiers::default();
    let ctrl = Modifiers { ctrl: true, ..none };
    let shift = Modifiers {
        shift: true,
        ..none
    };
    let alt = Modifiers { alt: true, ..none };
    let cases: [(&str, KeyCode, Modifiers, &[u8]); 17] = [
        ("", ch("a"), none, b"a"),
        ("", ch("A"), none, b"A"),
        ("", ch("é"), none, "é".as_bytes()),
        ("", KeyCode::Enter, none, b"\r"),
        ("\x1b[20h", KeyCode::Enter, none, b"\r\n"),
        ("", KeyCode::Backspace, none, b"\x7f"),
        ("\x1b[?67h", KeyCode::Backspace, none, b"\x08"),
        ("", KeyCode::Tab, shift, b"\x1b[Z"),
        ("", KeyCode::Escape, none, b"\x1b"),
        ("", ch("c"), ctrl, b"\x03"),
        ("", ch("x"), alt, b"\x1bx"),
        ("\x1b[?1h", KeyCode::Up, none, b"\x1bOA"),
        ("", KeyCode::Up, ctrl, b"\x1b[1;5A"),
        ("\x1b[>1u", KeyCode::Escape, none, b"\x1b[27u"),
        ("\x1b[>1u", ch("c"), ctrl, b"\x1b[99;5u"),
        ("\x1b[>8u", ch("a"), none, b"\x1b[97u"),
        ("\x1b[>12u", ch("A"), none, b"\x1b[97:65;2u"),
    ];
    for (setup, code, m, want) in cases {
        let got = phone(&term(setup), code.clone(), m, KeyEventKind::Press);
        assert_eq!(got, want, "{setup:?} {code:?} {m:?}");
    }
}

#[test]
fn space_and_control_text_are_not_keys() {
    assert!(
        keys::translate(&KeyEvent {
            code: KeyCode::Character { text: "\n".into() },
            modifiers: Modifiers::default(),
            repeat: false,
            release: false,
            hardware: false,
        })
        .is_none()
    );
}
