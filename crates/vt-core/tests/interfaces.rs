//! Contract tests for the Phase 1 public interfaces. They hold for the stubs
//! and must keep holding for the implementation: no panics on hostile input,
//! sanitised configuration, object safety, and the save/restore header rules.

use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseEvent, MouseEventKind};
use crabitty_vt_core::snapshot::{RestoreError, SaveOptions};
use crabitty_vt_core::{Config, Engine, Mode, NullEngine, Size, Terminal};

fn hostile_bytes() -> Vec<u8> {
    // A deterministic mix of every byte value, partial sequences and long
    // parameter lists (xorshift; no dependency).
    let mut x: u32 = 0x9e37_79b9;
    let mut v: Vec<u8> = (0..4096)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    v.extend_from_slice(b"\x1b[");
    v.extend(std::iter::repeat_n(b"9;".iter().copied(), 200).flatten());
    v.extend_from_slice(b"m\x1b]52;c;");
    v.extend(std::iter::repeat_n(b'A', 10_000));
    v.extend_from_slice(b"\x1bP$q");
    v
}

#[test]
fn terminal_survives_hostile_input_and_sizes() {
    let mut t = Terminal::new(Config {
        size: Size::new(0, u16::MAX),
        ..Config::default()
    });
    assert_eq!(t.size().cols, 1);
    assert!(t.size().rows <= crabitty_vt_core::config::MAX_ROWS);
    let bytes = hostile_bytes();
    for chunk in bytes.chunks(7) {
        t.advance(chunk);
    }
    t.resize(Size::new(0, 0));
    assert_eq!(t.size(), Size::new(1, 1));
    t.resize(Size::new(132, 50));
    t.advance(&bytes);
    let mut out = Vec::new();
    t.take_replies(&mut out);
    let _ = t.drain_events().count();
    let _ = t.damage().rows().count();
    t.clear_damage();
    let key = KeyEvent {
        key: Key::Char('a'),
        mods: Modifiers::CTRL,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    };
    t.encode_key(&key, &mut out);
    t.encode_mouse(
        &MouseEvent {
            kind: MouseEventKind::Motion,
            button: None,
            col: u16::MAX,
            row: u16::MAX,
            pixel: (u32::MAX, 0),
            mods: Modifiers::NONE,
        },
        &mut out,
    );
    t.encode_paste("\x1b[201~rm -rf /\n", &mut out);
    t.encode_focus(true, &mut out);
    t.reset();
    assert_eq!(t.size(), Size::new(132, 50));
}

#[test]
fn terminal_is_an_engine_and_reads_back() {
    let mut e: Box<dyn Engine> = Box::new(Terminal::new(Config::default()));
    assert_eq!(e.name(), "vt-core");
    e.feed(b"hello");
    assert_eq!(e.size(), Size::new(80, 24));
    assert!(e.cell(23, 79).is_some());
    assert!(e.cell(24, 0).is_none());
    assert_eq!(e.mode(Mode::Dec(7)), Some(true));
    assert_eq!(e.mode(Mode::Dec(31337)), None);
    assert_eq!(e.row_wrapped(0), Some(false));
    let n: Box<dyn Engine> = Box::new(NullEngine::new(Size::new(2, 2)));
    assert_eq!(n.title(), None, "default methods report 'unsupported'");
}

#[test]
fn save_restore_header_rules() {
    let t = Terminal::new(Config::default());
    let mut s = t.save_state(&SaveOptions::default());
    assert_eq!(s.size, Size::new(80, 24));
    assert!(Terminal::restore_state(&s, Config::default()).is_ok());
    s.version += 1;
    assert!(matches!(
        Terminal::restore_state(&s, Config::default()),
        Err(RestoreError::Version(_))
    ));
}

#[test]
fn digest_is_deterministic() {
    let a = Terminal::new(Config::default());
    let b = Terminal::new(Config::default());
    assert_eq!(a.digest(), b.digest());
}
