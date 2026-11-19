//! The shared input corpus (renderer spec sections 9.1 and 13.7): key, IME,
//! paste and focus sequences, given the modes a program set, and the bytes
//! the core must write to the PTY. Both shells' translation tables produce
//! the `KeyInput`s these cases start from, so a case here pins the
//! behaviour on Linux and Windows alike.
//!
//! Format (`tests/input-corpus/*.toml`):
//!
//! ```toml
//! [[case]]
//! name = "what it checks"
//! setup = "\u001b[?1h"   # program output fed first (sets modes)
//! events = [
//!   { chord = "ctrl+up" },                       # key press (and nothing else)
//!   { chord = "a", text = "a", kind = "release" },
//!   { chord = "shift+a", text = "A", shifted = "A", physical = "KeyA" },
//!   { preedit = "に" }, { commit = "日本" },
//!   { paste = "text" }, { focus = false },
//! ]
//! expect = "\u001b[1;5A"
//! ```

mod support;

use crabitty_core::keybind::Chord;
use crabitty_core::{ImeEvent, InputEvent, KeyInput, PhysicalKey};
use crabitty_vt_core::input::{KeyEvent, KeyEventKind};
use serde::Deserialize;
use support::Harness;

#[derive(Debug, Deserialize)]
struct File {
    case: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    #[serde(default)]
    setup: String,
    events: Vec<Ev>,
    expect: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Ev {
    chord: Option<String>,
    text: Option<String>,
    shifted: Option<String>,
    kind: Option<String>,
    physical: Option<String>,
    preedit: Option<String>,
    commit: Option<String>,
    paste: Option<String>,
    focus: Option<bool>,
}

fn physical(name: &str) -> PhysicalKey {
    use PhysicalKey as P;
    match name {
        "KeyA" => P::KeyA,
        "KeyC" => P::KeyC,
        "KeyQ" => P::KeyQ,
        "KeyZ" => P::KeyZ,
        "Digit1" => P::Digit1,
        "Semicolon" => P::Semicolon,
        "Quote" => P::Quote,
        "Enter" => P::Enter,
        other => panic!("physical key {other:?} not in the test table"),
    }
}

fn one_char(s: &str) -> char {
    let mut it = s.chars();
    let c = it.next().expect("one character");
    assert!(it.next().is_none(), "{s:?} is not one character");
    c
}

fn run_case(case: &Case) -> Vec<u8> {
    let mut h = Harness::new(80, 24);
    h.output(case.setup.as_bytes());
    h.written(); // replies to the setup, if any
    for ev in &case.events {
        if let Some(chord) = &ev.chord {
            let c = Chord::parse(chord).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            let kind = match ev.kind.as_deref() {
                None | Some("press") => KeyEventKind::Press,
                Some("repeat") => KeyEventKind::Repeat,
                Some("release") => KeyEventKind::Release,
                Some(k) => panic!("{}: kind {k:?}", case.name),
            };
            h.send(InputEvent::Key(KeyInput {
                event: KeyEvent {
                    key: c.key,
                    mods: c.mods,
                    kind,
                    shifted: ev.shifted.as_deref().map(one_char),
                    base_layout: None,
                    text: ev.text.clone().unwrap_or_default(),
                },
                physical: ev.physical.as_deref().map(physical),
            }));
        }
        if let Some(p) = &ev.preedit {
            h.send(InputEvent::Ime(ImeEvent::Preedit {
                text: p.clone(),
                caret: None,
                highlight: None,
            }));
        }
        if let Some(c) = &ev.commit {
            h.send(InputEvent::Ime(ImeEvent::Commit(c.clone())));
        }
        if let Some(p) = &ev.paste {
            h.window.handle_input(
                &mut h.host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key: crabitty_vt_core::input::Key::Char('v'),
                        mods: crabitty_vt_core::input::Modifiers(
                            crabitty_vt_core::input::Modifiers::CTRL.0
                                | crabitty_vt_core::input::Modifiers::SHIFT.0,
                        ),
                        kind: KeyEventKind::Press,
                        shifted: Some('V'),
                        base_layout: None,
                        text: String::new(),
                    },
                    physical: None,
                }),
            );
            let (_, token) = *h.host.reads.last().expect("paste reads the clipboard");
            h.window.clipboard_text(token, Some(p.clone()));
        }
        if let Some(f) = ev.focus {
            h.send(InputEvent::Focus(f));
        }
    }
    h.written()
}

fn printable(b: &[u8]) -> String {
    String::from_utf8_lossy(b).escape_debug().to_string()
}

#[test]
fn corpus() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/input-corpus");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    let mut failures = Vec::new();
    let mut n = 0;
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let file: File =
            toml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for case in &file.case {
            n += 1;
            let got = run_case(case);
            if got != case.expect.as_bytes() {
                failures.push(format!(
                    "{}: {}\n  expected \"{}\"\n  got      \"{}\"",
                    path.file_name().unwrap().to_string_lossy(),
                    case.name,
                    printable(case.expect.as_bytes()),
                    printable(&got)
                ));
            }
        }
    }
    assert!(n >= 40, "only {n} cases");
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
