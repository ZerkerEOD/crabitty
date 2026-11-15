//! Mouse reports for every tracking mode and encoding (xterm ctlseqs "Mouse
//! Tracking": "X10 compatibility mode", "Normal tracking mode", "Wheel mice",
//! "Other buttons", "Button-event tracking", "Any-event tracking",
//! "Extended coordinates"), plus alternate scroll (mode 1007, "Wheel mice").

use hermitty_vt_core::input::{
    InputModes, KittyKeyboardFlags, Modifiers, MouseButton, MouseEncoding, MouseEvent,
    MouseEventKind, MouseTracking, encode_mouse,
};

const S: u8 = 1;
const A: u8 = 2;
const C: u8 = 4;
const SUPER: u8 = 8;
const META: u8 = 32;
const CAPS: u8 = 64;

fn modes(tracking: MouseTracking, encoding: MouseEncoding) -> InputModes {
    InputModes {
        mouse_tracking: tracking,
        mouse_encoding: encoding,
        ..InputModes::default()
    }
}

fn ev(
    kind: MouseEventKind,
    button: Option<MouseButton>,
    col: u16,
    row: u16,
    mods: u8,
) -> MouseEvent {
    MouseEvent {
        kind,
        button,
        col,
        row,
        pixel: (0, 0),
        mods: Modifiers(mods),
    }
}

fn press(b: MouseButton, col: u16, row: u16) -> MouseEvent {
    ev(MouseEventKind::Press, Some(b), col, row, 0)
}

fn enc(e: &MouseEvent, m: &InputModes) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let wrote = encode_mouse(e, m, &mut out);
    assert_eq!(wrote, !out.is_empty());
    wrote.then_some(out)
}

fn check(e: &MouseEvent, m: &InputModes, expected: &[u8]) {
    assert_eq!(
        enc(e, m).map(|v| v.escape_ascii().to_string()),
        Some(expected.escape_ascii().to_string()),
        "{e:?} {m:?}"
    );
}

fn check_none(e: &MouseEvent, m: &InputModes) {
    assert_eq!(enc(e, m), None, "{e:?} {m:?}");
}

const ALL_ENCODINGS: [MouseEncoding; 5] = [
    MouseEncoding::Default,
    MouseEncoding::Utf8,
    MouseEncoding::Sgr,
    MouseEncoding::Urxvt,
    MouseEncoding::SgrPixels,
];

/// Expected report for (code, 1-based x, 1-based y, release) per encoding.
fn report(enc: MouseEncoding, code: u32, x: u32, y: u32, release: bool) -> Vec<u8> {
    match enc {
        MouseEncoding::Default => vec![
            0x1b,
            b'[',
            b'M',
            (32 + code) as u8,
            (32 + x) as u8,
            (32 + y) as u8,
        ],
        MouseEncoding::Utf8 => {
            let mut v = b"\x1b[M".to_vec();
            for n in [code, x, y] {
                let c = char::from_u32(32 + n).unwrap();
                let mut b = [0; 4];
                v.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
            v
        }
        MouseEncoding::Sgr | MouseEncoding::SgrPixels => {
            format!("\x1b[<{code};{x};{y}{}", if release { 'm' } else { 'M' }).into_bytes()
        }
        MouseEncoding::Urxvt => format!("\x1b[{};{x};{y}M", 32 + code).into_bytes(),
    }
}

#[test]
fn off_reports_nothing() {
    for e in ALL_ENCODINGS {
        let m = modes(MouseTracking::Off, e);
        check_none(&press(MouseButton::Left, 0, 0), &m);
        check_none(&press(MouseButton::WheelUp, 0, 0), &m);
    }
}

// "Normal tracking mode", "Wheel mice", "Other buttons": button codes.
#[test]
fn button_codes_normal_tracking() {
    let buttons = [
        (MouseButton::Left, 0),
        (MouseButton::Middle, 1),
        (MouseButton::Right, 2),
        (MouseButton::WheelUp, 64),
        (MouseButton::WheelDown, 65),
        (MouseButton::WheelLeft, 66),
        (MouseButton::WheelRight, 67),
        (MouseButton::Back, 128),
        (MouseButton::Forward, 129),
    ];
    for enc in ALL_ENCODINGS {
        let m = modes(MouseTracking::Normal, enc);
        for (b, code) in buttons {
            let mut e = press(b, 4, 9);
            if enc == MouseEncoding::SgrPixels {
                e.pixel = (40, 90);
                check(&e, &m, &report(enc, code, 41, 91, false));
            } else {
                check(&e, &m, &report(enc, code, 5, 10, false));
            }
        }
    }
}

// "The next three bits encode the modifiers": Shift 4, Meta 8, Control 16.
#[test]
fn modifiers() {
    let m = modes(MouseTracking::Normal, MouseEncoding::Sgr);
    let table = [
        (S, 4),
        (A, 8),
        (META, 8),
        (C, 16),
        (S | A | C, 28),
        (SUPER, 0),
        (CAPS, 0),
    ];
    for (mods, add) in table {
        let e = ev(MouseEventKind::Press, Some(MouseButton::Right), 0, 0, mods);
        check(&e, &m, format!("\x1b[<{};1;1M", 2 + add).as_bytes());
        let w = ev(
            MouseEventKind::Press,
            Some(MouseButton::WheelDown),
            0,
            0,
            mods,
        );
        check(&w, &m, format!("\x1b[<{};1;1M", 65 + add).as_bytes());
    }
    // X10 mode sends no modifiers.
    let x10 = modes(MouseTracking::X10, MouseEncoding::Sgr);
    let e = ev(
        MouseEventKind::Press,
        Some(MouseButton::Right),
        0,
        0,
        S | A | C,
    );
    check(&e, &x10, b"\x1b[<2;1;1M");
}

// "X10 compatibility mode": press only, buttons 1..3 only.
#[test]
fn x10_mode() {
    for enc in ALL_ENCODINGS {
        let m = modes(MouseTracking::X10, enc);
        let e = press(MouseButton::Middle, 2, 3);
        let exp = if enc == MouseEncoding::SgrPixels {
            report(enc, 1, 1, 1, false)
        } else {
            report(enc, 1, 3, 4, false)
        };
        check(&e, &m, &exp);
        check_none(
            &ev(MouseEventKind::Release, Some(MouseButton::Middle), 2, 3, 0),
            &m,
        );
        check_none(
            &ev(MouseEventKind::Motion, Some(MouseButton::Left), 2, 3, 0),
            &m,
        );
        check_none(&ev(MouseEventKind::Motion, None, 2, 3, 0), &m);
        check_none(&press(MouseButton::WheelUp, 2, 3), &m);
        check_none(&press(MouseButton::Back, 2, 3), &m);
    }
}

// Release: legacy encodings send button 3 ("release"); SGR keeps the button
// and uses the final 'm'. Wheel releases are never reported.
#[test]
fn release_encoding_differences() {
    let rel = |b| ev(MouseEventKind::Release, Some(b), 0, 0, 0);
    for enc in ALL_ENCODINGS {
        let m = modes(MouseTracking::Normal, enc);
        let sgr = matches!(enc, MouseEncoding::Sgr | MouseEncoding::SgrPixels);
        for (b, code) in [
            (MouseButton::Left, 0),
            (MouseButton::Middle, 1),
            (MouseButton::Right, 2),
            (MouseButton::Back, 128),
            (MouseButton::Forward, 129),
        ] {
            let exp = report(enc, if sgr { code } else { 3 }, 1, 1, true);
            check(&rel(b), &m, &exp);
        }
        for b in [
            MouseButton::WheelUp,
            MouseButton::WheelDown,
            MouseButton::WheelLeft,
            MouseButton::WheelRight,
        ] {
            check_none(&rel(b), &m);
        }
        // Modifiers are kept on release.
        let e = ev(MouseEventKind::Release, Some(MouseButton::Left), 0, 0, C);
        check(&e, &m, &report(enc, if sgr { 16 } else { 19 }, 1, 1, true));
    }
}

// "Button-event tracking" and "Any-event tracking": motion adds 32; motion
// without a button reports button 3.
#[test]
fn motion() {
    let mv = |b, mods| ev(MouseEventKind::Motion, b, 9, 0, mods);
    for enc in ALL_ENCODINGS {
        let normal = modes(MouseTracking::Normal, enc);
        let button = modes(MouseTracking::ButtonEvent, enc);
        let any = modes(MouseTracking::AnyEvent, enc);
        // SGR-pixels reports the pixel position, (0, 0) here.
        let x = if enc == MouseEncoding::SgrPixels {
            1
        } else {
            10
        };
        check_none(&mv(Some(MouseButton::Left), 0), &normal);
        // ctlseqs' examples: '@' (32 + 0 + 32) for button 1, 'B' for button 3.
        check(
            &mv(Some(MouseButton::Left), 0),
            &button,
            &report(enc, 32, x, 1, false),
        );
        check(
            &mv(Some(MouseButton::Right), 0),
            &button,
            &report(enc, 34, x, 1, false),
        );
        check(
            &mv(Some(MouseButton::Left), S),
            &button,
            &report(enc, 36, x, 1, false),
        );
        check_none(&mv(None, 0), &button);
        check(&mv(None, 0), &any, &report(enc, 35, x, 1, false));
        check(
            &mv(Some(MouseButton::Middle), C),
            &any,
            &report(enc, 49, x, 1, false),
        );
        // A wheel "held" during motion is not a held button.
        check_none(&mv(Some(MouseButton::WheelUp), 0), &button);
        check(
            &mv(Some(MouseButton::WheelUp), 0),
            &any,
            &report(enc, 35, x, 1, false),
        );
        // Presses and releases are still reported in motion modes.
        check(
            &press(MouseButton::Left, 9, 0),
            &any,
            &report(enc, 0, x, 1, false),
        );
    }
    let raw = modes(MouseTracking::ButtonEvent, MouseEncoding::Default);
    // Column 10 is 32 + 10 = '*', row 1 is '!'.
    check(&mv(Some(MouseButton::Left), 0), &raw, b"\x1b[M@*!");
    check(&mv(Some(MouseButton::Right), 0), &raw, b"\x1b[MB*!");
}

// "Extended coordinates": the X10 limit of 223, UTF-8's 2015, unlimited SGR.
#[test]
fn coordinate_limits() {
    let def = modes(MouseTracking::Normal, MouseEncoding::Default);
    // Column 222 (0-based) is x = 223: byte 255, the last reportable.
    check(
        &press(MouseButton::Left, 222, 222),
        &def,
        b"\x1b[M \xff\xff",
    );
    // Column 223 is x = 224: beyond the default encoding, dropped.
    check_none(&press(MouseButton::Left, 223, 0), &def);
    check_none(&press(MouseButton::Left, 0, 223), &def);
    check_none(&press(MouseButton::Left, u16::MAX, u16::MAX), &def);
    let utf8 = modes(MouseTracking::Normal, MouseEncoding::Utf8);
    // Positions below 95 are identical to the default encoding.
    check(&press(MouseButton::Left, 93, 0), &utf8, b"\x1b[M ~!");
    // x = 95 is 127 (DEL, one byte); x = 96 is U+0080, two bytes.
    check(&press(MouseButton::Left, 94, 0), &utf8, b"\x1b[M \x7f!");
    check(&press(MouseButton::Left, 95, 0), &utf8, b"\x1b[M \xc2\x80!");
    check(
        &press(MouseButton::Left, 223, 0),
        &utf8,
        b"\x1b[M \xc4\x80!",
    );
    // The maximum is 2015 (2015 + 32 = 2047 = U+07FF).
    check(
        &press(MouseButton::Left, 2014, 2014),
        &utf8,
        b"\x1b[M \xdf\xbf\xdf\xbf",
    );
    check_none(&press(MouseButton::Left, 2015, 0), &utf8);
    // The button byte is UTF-8 encoded too.
    check(&press(MouseButton::Back, 0, 0), &utf8, b"\x1b[M\xc2\xa0!!");
    // SGR and urxvt have no limit.
    let sgr = modes(MouseTracking::Normal, MouseEncoding::Sgr);
    check(
        &press(MouseButton::Left, u16::MAX, u16::MAX),
        &sgr,
        b"\x1b[<0;65536;65536M",
    );
    let urxvt = modes(MouseTracking::Normal, MouseEncoding::Urxvt);
    check(
        &press(MouseButton::Left, 300, 400),
        &urxvt,
        b"\x1b[32;301;401M",
    );
    // SGR pixels: pixel coordinates, 1-based, saturating.
    let px = modes(MouseTracking::AnyEvent, MouseEncoding::SgrPixels);
    let mut e = ev(MouseEventKind::Motion, None, 500, 500, 0);
    e.pixel = (0, 7);
    check(&e, &px, b"\x1b[<35;1;8M");
    e.pixel = (u32::MAX, u32::MAX);
    check(&e, &px, b"\x1b[<35;4294967295;4294967295M");
}

#[test]
fn press_without_button_is_not_reported() {
    for enc in ALL_ENCODINGS {
        let m = modes(MouseTracking::AnyEvent, enc);
        check_none(&ev(MouseEventKind::Press, None, 0, 0, 0), &m);
    }
}

// "Wheel mice": with tracking off, alternate scroll (1007) on the alternate
// screen sends cursor up/down.
#[test]
fn alternate_scroll() {
    let mut m = modes(MouseTracking::Off, MouseEncoding::Sgr);
    m.alternate_scroll = true;
    m.alternate_screen = true;
    check(&press(MouseButton::WheelUp, 3, 3), &m, b"\x1b[A");
    check(&press(MouseButton::WheelDown, 3, 3), &m, b"\x1b[B");
    check_none(&press(MouseButton::WheelLeft, 3, 3), &m);
    check_none(&press(MouseButton::Left, 3, 3), &m);
    check_none(
        &ev(MouseEventKind::Release, Some(MouseButton::WheelUp), 3, 3, 0),
        &m,
    );
    // Modifiers are not forwarded.
    check(
        &ev(MouseEventKind::Press, Some(MouseButton::WheelUp), 0, 0, C),
        &m,
        b"\x1b[A",
    );
    m.cursor_keys_application = true;
    check(&press(MouseButton::WheelDown, 3, 3), &m, b"\x1bOB");
    // A program using the Kitty protocol gets the Kitty form of the key.
    m.kitty = KittyKeyboardFlags(1);
    check(&press(MouseButton::WheelDown, 3, 3), &m, b"\x1b[B");
    // Primary screen, or 1007 reset: nothing.
    m.alternate_screen = false;
    check_none(&press(MouseButton::WheelUp, 3, 3), &m);
    m.alternate_screen = true;
    m.alternate_scroll = false;
    check_none(&press(MouseButton::WheelUp, 3, 3), &m);
    // Tracking on: the wheel is a mouse report, not a key.
    let mut t = modes(MouseTracking::Normal, MouseEncoding::Sgr);
    t.alternate_scroll = true;
    t.alternate_screen = true;
    check(&press(MouseButton::WheelUp, 0, 0), &t, b"\x1b[<64;1;1M");
}
