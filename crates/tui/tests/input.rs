//! Outer-terminal input decoding (spec 9.4, 9.5; 26.3 TUIR): legacy and
//! Kitty keys (checked by round trips through our own engine's encoders),
//! the escape timeout, SGR and X10 mouse, bracketed paste, focus, hostile
//! input, and the prefix-key machine with its default bindings.

mod support;

use std::time::{Duration, Instant};

use hermitty_tui::input::{
    CLIENT_ACTION_IDS, DEFAULT_PREFIX_KEYS, MAX_PASTE_EVENT_BYTES, PrefixBindings, PrefixMachine,
    PrefixOutcome,
};
use hermitty_tui::{InputDecoder, OuterInput};
use hermitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEventKind, NamedKey,
};
use hermitty_vt_core::{Config, Terminal};
use support::Rng;

fn decode_all(bytes: &[u8]) -> Vec<OuterInput> {
    let t = Instant::now();
    let mut d = InputDecoder::default();
    let mut v = d.feed(bytes, t);
    v.extend(d.timeout(t + Duration::from_millis(30)));
    v
}

fn keys(bytes: &[u8]) -> Vec<KeyEvent> {
    decode_all(bytes)
        .into_iter()
        .map(|e| match e {
            OuterInput::Key(k) => k,
            other => panic!("not a key: {other:?} from {bytes:?}"),
        })
        .collect()
}

fn key1(bytes: &[u8]) -> KeyEvent {
    let k = keys(bytes);
    assert_eq!(k.len(), 1, "{bytes:?} -> {k:?}");
    k.into_iter().next().unwrap()
}

fn ev(key: Key, mods: Modifiers) -> KeyEvent {
    KeyEvent {
        key,
        mods,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

#[test]
fn legacy_keys() {
    let k = key1(b"a");
    assert_eq!(
        (k.key, k.mods, k.text.as_str()),
        (Key::Char('a'), Modifiers::NONE, "a")
    );
    let k = key1(b"A");
    assert_eq!(
        (k.key, k.mods, k.shifted),
        (Key::Char('a'), Modifiers::SHIFT, Some('A'))
    );
    assert_eq!(key1(b"\x02").key, Key::Char('b'));
    assert_eq!(key1(b"\x02").mods, Modifiers::CTRL);
    assert_eq!(key1(b"\r").key, Key::Named(NamedKey::Enter));
    assert_eq!(key1(b"\t").key, Key::Named(NamedKey::Tab));
    assert_eq!(key1(b"\x7f").key, Key::Named(NamedKey::Backspace));
    assert_eq!(key1(b"\x00").key, Key::Char(' '));
    let k = key1(b"\x1bx");
    assert_eq!((k.key, k.mods), (Key::Char('x'), Modifiers::ALT));
    assert_eq!(key1(b"\x1b[A").key, Key::Named(NamedKey::Up));
    assert_eq!(key1(b"\x1bOA").key, Key::Named(NamedKey::Up));
    let k = key1(b"\x1b[1;5D");
    assert_eq!(
        (k.key, k.mods),
        (Key::Named(NamedKey::Left), Modifiers::CTRL)
    );
    assert_eq!(key1(b"\x1b[5~").key, Key::Named(NamedKey::PageUp));
    assert_eq!(key1(b"\x1b[24~").key, Key::Named(NamedKey::F(12)));
    assert_eq!(key1(b"\x1bOP").key, Key::Named(NamedKey::F(1)));
    let k = key1(b"\x1b[Z");
    assert_eq!(
        (k.key, k.mods),
        (Key::Named(NamedKey::Tab), Modifiers::SHIFT)
    );
    let k = key1("é".as_bytes());
    assert_eq!((k.key, k.text.as_str()), (Key::Char('é'), "é"));
    // modifyOtherKeys.
    let k = key1(b"\x1b[27;5;13~");
    assert_eq!(
        (k.key, k.mods),
        (Key::Named(NamedKey::Enter), Modifiers::CTRL)
    );
}

#[test]
fn kitty_keys() {
    let k = key1(b"\x1b[98;5u");
    assert_eq!((k.key, k.mods), (Key::Char('b'), Modifiers::CTRL));
    let k = key1(b"\x1b[97;2:3u");
    assert_eq!(
        (k.key, k.mods, k.kind),
        (Key::Char('a'), Modifiers::SHIFT, KeyEventKind::Release)
    );
    assert!(k.text.is_empty());
    // Shifted key and associated text.
    let k = key1(b"\x1b[49:33;2;33u");
    assert_eq!(
        (k.key, k.shifted, k.text.as_str()),
        (Key::Char('1'), Some('!'), "!")
    );
    // Functional keys in the private-use range.
    assert_eq!(
        key1(b"\x1b[57414u").key,
        Key::Named(NamedKey::Keypad(KeypadKey::Enter))
    );
    assert_eq!(key1(b"\x1b[57441;2u").key, Key::Named(NamedKey::LeftShift));
    let k = key1(b"\x1b[1;6:2A");
    assert_eq!(
        (k.key, k.mods, k.kind),
        (
            Key::Named(NamedKey::Up),
            Modifiers::CTRL | Modifiers::SHIFT,
            KeyEventKind::Repeat
        )
    );
    assert_eq!(key1(b"\x1b[27u").key, Key::Named(NamedKey::Escape));
    // Control characters in associated text never become text.
    assert_eq!(key1(b"\x1b[97;1;27:97u").text, "a");
    // A private-use code that is not a known key is not a key.
    assert_eq!(decode_all(b"\x1b[57999u"), vec![OuterInput::Unknown]);
}

/// Keys whose encoding a terminal could send.
fn random_key(r: &mut Rng) -> KeyEvent {
    let named = [
        NamedKey::Escape,
        NamedKey::Enter,
        NamedKey::Tab,
        NamedKey::Backspace,
        NamedKey::Insert,
        NamedKey::Delete,
        NamedKey::Left,
        NamedKey::Right,
        NamedKey::Up,
        NamedKey::Down,
        NamedKey::PageUp,
        NamedKey::PageDown,
        NamedKey::Home,
        NamedKey::End,
        NamedKey::F(1),
        NamedKey::F(3),
        NamedKey::F(5),
        NamedKey::F(12),
        NamedKey::F(13),
        NamedKey::F(20),
        NamedKey::F(30),
        NamedKey::Menu,
        NamedKey::CapsLock,
        NamedKey::Keypad(KeypadKey::Digit(5)),
        NamedKey::Keypad(KeypadKey::Enter),
        NamedKey::Keypad(KeypadKey::Add),
        NamedKey::Keypad(KeypadKey::Begin),
        NamedKey::MediaPlay,
        NamedKey::LeftControl,
        NamedKey::RightAlt,
    ];
    let chars = [
        'a', 'b', 'z', 'q', '1', '5', '0', ';', '[', ']', '\\', '/', '-', '=', ' ', '`', 'é', 'ж',
        '漢', '^', '_', '@', '?',
    ];
    let mods = Modifiers([0u8, 1, 2, 4, 8, 3, 5, 6, 7, 12][r.below(10) as usize]);
    let kind = *r.pick(&[
        KeyEventKind::Press,
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ]);
    if r.below(2) == 0 {
        let mut e = ev(Key::Named(*r.pick(&named)), mods);
        e.kind = kind;
        e
    } else {
        let c = *r.pick(&chars);
        let mut e = ev(Key::Char(c), mods);
        e.kind = kind;
        if mods.contains(Modifiers::SHIFT) && c.is_ascii_lowercase() {
            e.shifted = Some(c.to_ascii_uppercase());
        }
        let plain = !mods.contains(Modifiers::CTRL)
            && !mods.contains(Modifiers::ALT)
            && !mods.contains(Modifiers::SUPER);
        if plain && kind != KeyEventKind::Release {
            e.text = e.shifted.unwrap_or(c).to_string();
        }
        e
    }
}

/// encode(decode(encode(e))) == encode(e): whatever the outer terminal
/// sends, the pane receives the same bytes it would have from a direct key.
fn round_trip(setup: &[u8], seed: u64) {
    let mut t = Terminal::new(Config::default());
    t.advance(setup);
    let mut r = Rng::new(seed);
    let mut checked = 0;
    for _ in 0..4000 {
        let e = random_key(&mut r);
        let mut bytes = Vec::new();
        if !t.encode_key(&e, &mut bytes) || bytes.is_empty() {
            continue;
        }
        let decoded = decode_all(&bytes);
        let mut again = Vec::new();
        for d in &decoded {
            match d {
                OuterInput::Key(k) => {
                    t.encode_key(k, &mut again);
                }
                other => panic!("{e:?} as {bytes:?} decoded to {other:?}"),
            }
        }
        assert_eq!(
            String::from_utf8_lossy(&again),
            String::from_utf8_lossy(&bytes),
            "{e:?} -> {decoded:?}"
        );
        checked += 1;
    }
    assert!(checked > 1000, "only {checked} keys encoded");
}

#[test]
fn legacy_round_trip_through_engine_encoder() {
    round_trip(b"", 1);
    // Application cursor keys.
    round_trip(b"\x1b[?1h", 2);
}

#[test]
fn kitty_round_trip_through_engine_encoder() {
    // The flags the client pushes on the outer terminal.
    let push = format!("\x1b[>{}u", hermitty_tui::encode::KITTY_FLAGS);
    round_trip(push.as_bytes(), 3);
    // Disambiguate only.
    round_trip(b"\x1b[>1u", 4);
}

#[test]
fn escape_timeout() {
    let t = Instant::now();
    let mut d = InputDecoder::default();
    assert!(d.feed(b"\x1b", t).is_empty());
    assert_eq!(d.deadline(), Some(t + Duration::from_millis(25)));
    assert!(d.timeout(t + Duration::from_millis(24)).is_empty());
    let v = d.timeout(t + Duration::from_millis(25));
    assert_eq!(v.len(), 1);
    assert!(matches!(&v[0], OuterInput::Key(k) if k.key == Key::Named(NamedKey::Escape)));
    assert_eq!(d.deadline(), None);
    // A sequence split across reads within the timeout is one key.
    assert!(d.feed(b"\x1b[", t).is_empty());
    let v = d.feed(b"1;5A", t + Duration::from_millis(5));
    assert!(matches!(&v[..], [OuterInput::Key(k)] if k.key == Key::Named(NamedKey::Up)));
    // After the timeout, `ESC [` is Alt+[ and what follows is typed.
    assert!(d.feed(b"\x1b[", t).is_empty());
    let v = d.feed(b"x", t + Duration::from_millis(40));
    assert_eq!(v.len(), 2, "{v:?}");
    assert!(
        matches!(&v[0], OuterInput::Key(k) if k.key == Key::Char('[') && k.mods == Modifiers::ALT)
    );
    // Alt+Escape.
    let k = keys(b"\x1b\x1b");
    assert_eq!(k.len(), 1);
    assert_eq!(
        (k[0].key, k[0].mods),
        (Key::Named(NamedKey::Escape), Modifiers::ALT)
    );
    // `ESC P` typed (Alt+Shift+P) is not swallowed as a DCS forever.
    let k = keys(b"\x1bP");
    assert_eq!(
        (k[0].key, k[0].mods.contains(Modifiers::ALT)),
        (Key::Char('p'), true)
    );
}

#[test]
fn mouse() {
    let v = decode_all(b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<32;11;5M\x1b[<65;1;1M\x1b[<20;3;4M");
    let m: Vec<_> = v
        .iter()
        .map(|e| match e {
            OuterInput::Mouse(m) => *m,
            o => panic!("{o:?}"),
        })
        .collect();
    assert_eq!(
        (m[0].kind, m[0].button, m[0].col, m[0].row),
        (MouseEventKind::Press, Some(MouseButton::Left), 9, 4)
    );
    assert_eq!(m[1].kind, MouseEventKind::Release);
    assert_eq!((m[2].kind, m[2].col), (MouseEventKind::Motion, 10));
    assert_eq!(m[3].button, Some(MouseButton::WheelDown));
    assert_eq!(m[4].mods, Modifiers::SHIFT | Modifiers::CTRL);
    // X10: offsets of 32; coordinates the encoding cannot carry drop it.
    let v = decode_all(&[0x1b, b'[', b'M', 32, 33 + 9, 33 + 4]);
    assert!(matches!(&v[..], [OuterInput::Mouse(m)] if (m.col, m.row) == (9, 4)));
    let v = decode_all(&[0x1b, b'[', b'M', 32, 0, 40]);
    assert_eq!(v, vec![OuterInput::Unknown]);
    let v = decode_all(&[0x1b, b'[', b'M', 32 + 3, 255, 255]);
    assert!(matches!(&v[..], [OuterInput::Mouse(m)] if (m.col, m.row) == (222, 222)));
    // Zero or absurd SGR coordinates are refused, huge ones saturate.
    assert_eq!(decode_all(b"\x1b[<0;0;5M"), vec![OuterInput::Unknown]);
    let v = decode_all(b"\x1b[<0;99999;5M");
    assert!(matches!(&v[..], [OuterInput::Mouse(m)] if m.col == u16::MAX));
    assert_eq!(
        decode_all(b"\x1b[<0;99999999999;5M"),
        vec![OuterInput::Unknown]
    );
}

#[test]
fn paste_and_focus() {
    let v = decode_all(b"\x1b[I\x1b[200~hello\x1b[Aworld\r\n\x1b[201~\x1b[O");
    assert_eq!(
        v,
        vec![
            OuterInput::Focus(true),
            OuterInput::Paste("hello\x1b[Aworld\r\n".into()),
            OuterInput::Focus(false),
        ]
    );
    // Split terminator and pastes over the per-event cap.
    let t = Instant::now();
    let mut d = InputDecoder::default();
    let mut v = d.feed(b"\x1b[200~", t);
    let big = vec![b'x'; MAX_PASTE_EVENT_BYTES * 2 + 10];
    v.extend(d.feed(&big, t));
    v.extend(d.feed(b"\x1b[2", t + Duration::from_secs(1)));
    // A paste waits for its end however long it takes.
    v.extend(d.timeout(t + Duration::from_secs(2)));
    v.extend(d.feed(b"01~a", t + Duration::from_secs(3)));
    let pastes: Vec<usize> = v
        .iter()
        .filter_map(|e| match e {
            OuterInput::Paste(p) => Some(p.len()),
            _ => None,
        })
        .collect();
    assert!(pastes.iter().all(|&n| n <= MAX_PASTE_EVENT_BYTES));
    assert_eq!(pastes.iter().sum::<usize>(), big.len());
    assert!(matches!(v.last(), Some(OuterInput::Key(k)) if k.key == Key::Char('a')));
    // A multi-byte character is never split across paste events.
    let mut d = InputDecoder::default();
    let mut text = vec![b'y'; MAX_PASTE_EVENT_BYTES - 1];
    text.extend_from_slice("é".as_bytes());
    let mut all = b"\x1b[200~".to_vec();
    all.extend_from_slice(&text);
    all.extend_from_slice(b"\x1b[201~");
    let v = d.feed(&all, t);
    let joined: String = v
        .iter()
        .map(|e| match e {
            OuterInput::Paste(p) => p.clone(),
            o => panic!("{o:?}"),
        })
        .collect();
    assert_eq!(joined.as_bytes(), &text[..]);
}

#[test]
fn late_probe_replies_are_unknown() {
    let v = decode_all(b"\x1b[?62;22c\x1b[?2026;2$y\x1bP>|kitty\x1b\\\x1b_Gi=31;OK\x1b\\\x1b[?1u");
    assert!(v.iter().all(|e| *e == OuterInput::Unknown), "{v:?}");
}

#[test]
fn hostile_input_is_bounded_and_never_panics() {
    let mut r = Rng::new(99);
    let t = Instant::now();
    for round in 0..300 {
        let mut d = InputDecoder::default();
        let n = 1 + r.below(2000) as usize;
        let mut bytes = r.bytes(n);
        // Bias towards escapes.
        for b in bytes.iter_mut() {
            if r.below(8) == 0 {
                *b = 0x1b;
            }
        }
        for chunk in bytes.chunks(1 + (round % 7)) {
            for e in d.feed(chunk, t) {
                if let OuterInput::Key(k) = e {
                    assert!(k.text.chars().all(|c| !c.is_control()));
                }
            }
        }
        d.timeout(t + Duration::from_secs(1));
    }
    // An endless control string is skipped without growing a buffer.
    let mut d = InputDecoder::default();
    d.feed(b"\x1bP", t);
    for _ in 0..1000 {
        d.feed(&[b'z'; 4096], t);
    }
    let v = d.feed(b"\x1b\\q", t);
    assert!(matches!(v.last(), Some(OuterInput::Key(k)) if k.key == Key::Char('q')));
    // So is an endless CSI.
    let mut v = d.feed(b"\x1b[", t);
    v.extend(d.feed(&[b'1'; 500], t));
    assert!(v.contains(&OuterInput::Unknown));
}

// ------------------------------------------------------------------ prefix

fn ctrl_b() -> KeyEvent {
    key1(b"\x02")
}

#[test]
fn prefix_machine() {
    let mut m = PrefixMachine::default();
    assert_eq!(m.key(key1(b"x")), PrefixOutcome::Forward(key1(b"x")));
    assert_eq!(m.key(ctrl_b()), PrefixOutcome::Armed);
    assert!(m.armed());
    assert_eq!(m.key(key1(b"d")), PrefixOutcome::Action("detach".into()));
    assert!(!m.armed());
    // Prefix twice sends the prefix key itself.
    assert_eq!(m.key(ctrl_b()), PrefixOutcome::Armed);
    assert_eq!(m.key(ctrl_b()), PrefixOutcome::Forward(ctrl_b()));
    // Shifted characters are told apart.
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"%")),
        PrefixOutcome::Action("split_right".into())
    );
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"J")),
        PrefixOutcome::Action("restore_parked".into())
    );
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"j")),
        PrefixOutcome::Action("toggle_tray".into())
    );
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"\x1b[1;5C")),
        PrefixOutcome::Action("resize_pane:right".into())
    );
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"\x1b[D")),
        PrefixOutcome::Action("focus_pane:left".into())
    );
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"3")),
        PrefixOutcome::Action("goto_tab:3".into())
    );
    m.key(ctrl_b());
    assert_eq!(m.key(key1(b"y")), PrefixOutcome::Cancelled);
    // Kitty: the same through CSI u, with releases swallowed.
    assert_eq!(m.key(key1(b"\x1b[98;5u")), PrefixOutcome::Armed);
    assert_eq!(m.key(key1(b"\x1b[98;5:3u")), PrefixOutcome::Ignored);
    assert_eq!(m.key(key1(b"\x1b[57442;5u")), PrefixOutcome::Ignored); // Left Ctrl
    assert_eq!(
        m.key(key1(b"\x1b[37;2;37u")),
        PrefixOutcome::Action("split_right".into())
    );
    assert_eq!(m.key(key1(b"\x1b[37;2:3u")), PrefixOutcome::Ignored);
    // A release nobody swallowed goes to the pane.
    let r = key1(b"\x1b[120;1:3u");
    assert_eq!(m.key(r.clone()), PrefixOutcome::Forward(r));
    // Shift+Kitty-letter with no text still matches by its shifted key.
    m.key(ctrl_b());
    assert_eq!(
        m.key(key1(b"\x1b[106:74;2u")),
        PrefixOutcome::Action("restore_parked".into())
    );
}

#[test]
fn prefix_configuration() {
    let mut b = PrefixBindings::defaults();
    b.set_prefix("ctrl+a").unwrap();
    b.bind("d", "none").unwrap();
    b.bind("q", "detach").unwrap();
    assert!(b.bind("ctrl+nope", "detach").is_err());
    assert!(b.bind("q", "bad\x07").is_err());
    let mut m = PrefixMachine::new(b);
    assert_eq!(m.key(ctrl_b()), PrefixOutcome::Forward(ctrl_b()));
    assert_eq!(m.key(key1(b"\x01")), PrefixOutcome::Armed);
    assert_eq!(m.key(key1(b"d")), PrefixOutcome::Cancelled);
    m.key(key1(b"\x01"));
    assert_eq!(m.key(key1(b"q")), PrefixOutcome::Action("detach".into()));
    let mut b = PrefixBindings::defaults();
    b.set_prefix("none").unwrap();
    let mut m = PrefixMachine::new(b);
    assert_eq!(m.key(ctrl_b()), PrefixOutcome::Forward(ctrl_b()));
}

#[test]
fn default_prefix_keys_map_to_existing_action_ids() {
    let reg = hermitty_core::action::ActionRegistry::new();
    for (key, action) in DEFAULT_PREFIX_KEYS {
        if CLIENT_ACTION_IDS.contains(action) {
            continue;
        }
        let r = hermitty_config::ActionRef::parse(action)
            .unwrap_or_else(|e| panic!("{key} -> {action}: {e}"));
        reg.resolve(&r)
            .unwrap_or_else(|e| panic!("{key} -> {action}: {e}"));
    }
    // Every row of spec 9.4's table is bound.
    let bound: Vec<&str> = DEFAULT_PREFIX_KEYS.iter().map(|(k, _)| *k).collect();
    for k in [
        "d", "c", "n", "p", "0", "9", "%", "\"", "left", "o", "ctrl+up", "z", "x", "&", ",", "$",
        "b", "j", "J", "M", "S", "g", "[", "/", "s", ":", "r", "?",
    ] {
        assert!(bound.contains(&k), "{k} unbound");
    }
}

#[test]
fn skipped_string_ending_in_a_lone_esc_waits() {
    // Fuzzer find (2026-11-16): this hung the decoder.
    let t = Instant::now();
    let mut d = InputDecoder::default();
    let mut bytes = b"\x1bP".to_vec();
    bytes.extend(std::iter::repeat_n(b'z', 5000));
    bytes.push(0x1b);
    d.feed(&bytes, t);
    d.timeout(t + Duration::from_secs(1));
    let v = d.feed(b"\\q", t + Duration::from_secs(2));
    assert!(matches!(v.last(), Some(OuterInput::Key(k)) if k.key == Key::Char('q')));
    hermitty_tui::fuzz::outer_input(&bytes);
}
