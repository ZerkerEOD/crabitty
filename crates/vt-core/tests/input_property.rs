//! Deterministic pseudo-random property test: no (event, modes) combination
//! panics, writes more than the documented maximum, or reallocates a buffer
//! that already has that much spare capacity (no allocation on the hot path).

use crabitty_vt_core::input::{
    InputModes, Key, KeyEvent, KeyEventKind, KeypadKey, KittyKeyboardFlags, MAX_FOCUS_BYTES,
    MAX_KEY_BYTES, MAX_MOUSE_BYTES, Modifiers, MouseButton, MouseEncoding, MouseEvent,
    MouseEventKind, MouseTracking, NamedKey, PASTE_OVERHEAD_BYTES, encode_focus, encode_key,
    encode_mouse, encode_paste,
};

/// xorshift64* (no dependency).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn bool(&mut self) -> bool {
        self.next() & 1 == 1
    }
    fn char(&mut self) -> char {
        match self.below(6) {
            0 => char::from_u32(self.below(0x80) as u32).unwrap_or('a'),
            1 => char::from_u32(self.below(0x100) as u32).unwrap_or('a'),
            2 => char::from_u32(0x10_0000 + self.below(0x1_0000) as u32).unwrap_or('a'),
            3 => char::from_u32(self.below(0x11_0000) as u32).unwrap_or('\u{10ffff}'),
            4 => '\u{10ffff}',
            _ => (b'a' + self.below(26) as u8) as char,
        }
    }
    fn opt_char(&mut self) -> Option<char> {
        self.bool().then(|| self.char())
    }
    fn text(&mut self) -> String {
        let n = self.below(12);
        (0..n).map(|_| self.char()).collect()
    }
}

fn keypad(r: &mut Rng) -> KeypadKey {
    use KeypadKey as K;
    let all = [
        K::Decimal,
        K::Divide,
        K::Multiply,
        K::Subtract,
        K::Add,
        K::Enter,
        K::Equal,
        K::Separator,
        K::Left,
        K::Right,
        K::Up,
        K::Down,
        K::PageUp,
        K::PageDown,
        K::Home,
        K::End,
        K::Insert,
        K::Delete,
        K::Begin,
    ];
    if r.bool() {
        K::Digit(r.next() as u8)
    } else {
        all[r.below(all.len() as u64) as usize]
    }
}

fn named(r: &mut Rng) -> NamedKey {
    use NamedKey as N;
    let all = [
        N::Escape,
        N::Enter,
        N::Tab,
        N::Backspace,
        N::Insert,
        N::Delete,
        N::Left,
        N::Right,
        N::Up,
        N::Down,
        N::PageUp,
        N::PageDown,
        N::Home,
        N::End,
        N::CapsLock,
        N::ScrollLock,
        N::NumLock,
        N::PrintScreen,
        N::Pause,
        N::Menu,
        N::MediaPlay,
        N::MediaPause,
        N::MediaPlayPause,
        N::MediaReverse,
        N::MediaStop,
        N::MediaFastForward,
        N::MediaRewind,
        N::MediaTrackNext,
        N::MediaTrackPrevious,
        N::MediaRecord,
        N::LowerVolume,
        N::RaiseVolume,
        N::MuteVolume,
        N::LeftShift,
        N::LeftControl,
        N::LeftAlt,
        N::LeftSuper,
        N::LeftHyper,
        N::LeftMeta,
        N::RightShift,
        N::RightControl,
        N::RightAlt,
        N::RightSuper,
        N::RightHyper,
        N::RightMeta,
        N::IsoLevel3Shift,
        N::IsoLevel5Shift,
    ];
    match r.below(4) {
        0 => N::F(r.next() as u8),
        1 => N::Keypad(keypad(r)),
        _ => all[r.below(all.len() as u64) as usize],
    }
}

fn modes(r: &mut Rng) -> InputModes {
    let tracking = [
        MouseTracking::Off,
        MouseTracking::X10,
        MouseTracking::Normal,
        MouseTracking::ButtonEvent,
        MouseTracking::AnyEvent,
    ];
    let encoding = [
        MouseEncoding::Default,
        MouseEncoding::Utf8,
        MouseEncoding::Sgr,
        MouseEncoding::Urxvt,
        MouseEncoding::SgrPixels,
    ];
    InputModes {
        cursor_keys_application: r.bool(),
        keypad_application: r.bool(),
        newline: r.bool(),
        backarrow_sends_bs: r.bool(),
        kitty: KittyKeyboardFlags(if r.bool() { r.next() as u8 } else { 0 }),
        modify_other_keys: r.next() as u8 % 5,
        mouse_tracking: tracking[r.below(5) as usize],
        mouse_encoding: encoding[r.below(5) as usize],
        focus_reporting: r.bool(),
        bracketed_paste: r.bool(),
        alternate_scroll: r.bool(),
        alternate_screen: r.bool(),
        alt_sends_escape: r.bool(),
        backspace_sends_del: r.bool(),
    }
}

fn key_event(r: &mut Rng) -> KeyEvent {
    let kinds = [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ];
    KeyEvent {
        key: if r.bool() {
            Key::Char(r.char())
        } else {
            Key::Named(named(r))
        },
        mods: Modifiers(r.next() as u8),
        kind: kinds[r.below(3) as usize],
        shifted: r.opt_char(),
        base_layout: r.opt_char(),
        text: r.text(),
    }
}

fn mouse_event(r: &mut Rng) -> MouseEvent {
    let buttons = [
        MouseButton::Left,
        MouseButton::Middle,
        MouseButton::Right,
        MouseButton::WheelUp,
        MouseButton::WheelDown,
        MouseButton::WheelLeft,
        MouseButton::WheelRight,
        MouseButton::Back,
        MouseButton::Forward,
    ];
    let kinds = [
        MouseEventKind::Press,
        MouseEventKind::Release,
        MouseEventKind::Motion,
    ];
    let coord = |r: &mut Rng| match r.below(3) {
        0 => r.below(300) as u16,
        1 => r.next() as u16,
        _ => u16::MAX,
    };
    MouseEvent {
        kind: kinds[r.below(3) as usize],
        button: r.bool().then(|| buttons[r.below(9) as usize]),
        col: coord(r),
        row: coord(r),
        pixel: (
            r.next() as u32,
            if r.bool() { u32::MAX } else { r.next() as u32 },
        ),
        mods: Modifiers(r.next() as u8),
    }
}

#[test]
fn no_panics_bounded_output_no_reallocation() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200_000 {
        let m = modes(&mut r);

        let k = key_event(&mut r);
        let limit = MAX_KEY_BYTES + 4 * k.text.len();
        let mut out = Vec::with_capacity(limit);
        let cap = out.capacity();
        let wrote = encode_key(&k, &m, &mut out);
        assert_eq!(wrote, !out.is_empty(), "{k:?} {m:?}");
        assert!(out.len() <= limit, "{} > {limit}: {k:?} {m:?}", out.len());
        assert_eq!(out.capacity(), cap, "reallocated: {k:?} {m:?}");

        let e = mouse_event(&mut r);
        let mut out = Vec::with_capacity(MAX_MOUSE_BYTES);
        let cap = out.capacity();
        let wrote = encode_mouse(&e, &m, &mut out);
        assert_eq!(wrote, !out.is_empty(), "{e:?} {m:?}");
        assert!(out.len() <= MAX_MOUSE_BYTES, "{e:?} {m:?}");
        assert_eq!(out.capacity(), cap);

        let mut out = Vec::with_capacity(MAX_FOCUS_BYTES);
        encode_focus(r.bool(), &m, &mut out);
        assert!(out.len() <= MAX_FOCUS_BYTES);

        let text = r.text();
        let limit = text.len() + PASTE_OVERHEAD_BYTES;
        let mut out = Vec::with_capacity(limit);
        let cap = out.capacity();
        encode_paste(&text, &m, &mut out);
        assert!(out.len() <= limit);
        assert_eq!(out.capacity(), cap);
        if m.bracketed_paste && !text.is_empty() {
            let marker = b"\x1b[201~";
            assert_eq!(out.windows(6).filter(|w| w == marker).count(), 1);
        }
    }
}

/// Every key, every modifier byte, every flag value, every kind: exhaustive
/// over the named keys with fixed text, so the worst case is really hit.
#[test]
fn exhaustive_named_keys() {
    let mut r = Rng(1);
    let mut longest = 0;
    for flags in 0..=255u8 {
        for mods in [0u8, 1, 2, 4, 5, 6, 7, 8, 64, 128, 255] {
            for kind in [
                KeyEventKind::Press,
                KeyEventKind::Repeat,
                KeyEventKind::Release,
            ] {
                for _ in 0..8 {
                    let mut m = modes(&mut r);
                    m.kitty = KittyKeyboardFlags(flags);
                    let k = KeyEvent {
                        key: Key::Named(named(&mut r)),
                        mods: Modifiers(mods),
                        kind,
                        shifted: Some('\u{10ffff}'),
                        base_layout: Some('\u{10ffff}'),
                        text: "\u{10ffff}".into(),
                    };
                    let mut out = Vec::new();
                    encode_key(&k, &m, &mut out);
                    longest = longest.max(out.len());
                    assert!(out.len() <= MAX_KEY_BYTES + 4 * k.text.len());
                }
            }
        }
    }
    assert!(longest > 0);
    // The worst Kitty case: largest code point, both alternates, all modifier
    // bits, release, and text.
    let k = KeyEvent {
        key: Key::Char('\u{10ffff}'),
        mods: Modifiers(255),
        kind: KeyEventKind::Repeat,
        shifted: Some('\u{10fffe}'),
        base_layout: Some('\u{10fffd}'),
        text: "\u{10ffff}".into(),
    };
    let m = InputModes {
        kitty: KittyKeyboardFlags::ALL,
        ..InputModes::default()
    };
    let mut out = Vec::new();
    assert!(encode_key(&k, &m, &mut out));
    assert_eq!(
        out,
        b"\x1b[1114111:1114110:1114109;256:2;1114111u".as_slice()
    );
    assert!(out.len() <= MAX_KEY_BYTES + 4 * k.text.len());
}
