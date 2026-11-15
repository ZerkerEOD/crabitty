//! Byte-writing helpers shared by the encoders. They only append to the
//! caller's buffer: no intermediate allocation.

/// ESC (0x1B).
pub(crate) const ESC: u8 = 0x1b;

/// Appends CSI (7-bit form, `ESC [`).
pub(crate) fn csi(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
}

/// Appends SS3 (7-bit form, `ESC O`).
pub(crate) fn ss3(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1bO");
}

/// Appends `n` in decimal.
pub(crate) fn num(out: &mut Vec<u8>, n: u32) {
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    let mut n = n;
    loop {
        i -= 1;
        // `n % 10` is below 10, so the cast cannot truncate.
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
}

/// Appends `c` as UTF-8.
pub(crate) fn utf8(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// C0 (U+0000..U+001F), DEL (U+007F) and C1 (U+0080..U+009F): the "control
/// codes" the Kitty specification excludes from associated text ("Text as
/// code points") and that the paste filter removes.
pub(crate) const fn is_control(c: char) -> bool {
    matches!(c as u32, 0..=0x1f | 0x7f..=0x9f)
}

/// Appends `text` without its control characters. Returns whether anything
/// was written.
pub(crate) fn text_without_controls(out: &mut Vec<u8>, text: &str) -> bool {
    let start = out.len();
    for c in text.chars().filter(|&c| !is_control(c)) {
        utf8(out, c);
    }
    out.len() > start
}
