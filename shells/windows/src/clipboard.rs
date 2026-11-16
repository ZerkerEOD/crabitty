//! `CF_UNICODETEXT` conversions (renderer spec section 9.6). Pure code.
//!
//! `CF_UNICODETEXT` is NUL-terminated UTF-16 with `\r\n` line ends
//! (Microsoft Learn, "Standard Clipboard Formats"). The core works with
//! `\n`; the shell converts both ways.

/// Text for the clipboard: `\n` becomes `\r\n` (an existing `\r\n` is kept),
/// interior NULs are dropped (they would truncate the text), and a NUL
/// terminator is appended.
pub(crate) fn to_clipboard(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len() + 1);
    let mut prev_cr = false;
    for c in text.chars() {
        match c {
            '\0' => continue,
            '\n' if !prev_cr => out.push(u16::from(b'\r')),
            _ => {}
        }
        prev_cr = c == '\r';
        let mut buf = [0u16; 2];
        out.extend_from_slice(c.encode_utf16(&mut buf));
    }
    out.push(0);
    out
}

/// Text from the clipboard: up to the first NUL, `\r\n` becomes `\n`, lone
/// surrogates are replaced.
pub(crate) fn from_clipboard(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end]).replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let src = "line 1\nline 2\r\nemoji 👍🏽\n";
        let units = to_clipboard(src);
        assert_eq!(*units.last().unwrap(), 0);
        let mid = String::from_utf16(&units[..units.len() - 1]).unwrap();
        assert_eq!(mid, "line 1\r\nline 2\r\nemoji 👍🏽\r\n");
        assert_eq!(from_clipboard(&units), "line 1\nline 2\nemoji 👍🏽\n");
    }

    #[test]
    fn nul_and_garbage() {
        assert_eq!(
            to_clipboard("a\0b"),
            vec![u16::from(b'a'), u16::from(b'b'), 0]
        );
        assert_eq!(from_clipboard(&[0x41, 0, 0x42]), "A");
        assert_eq!(from_clipboard(&[0x41, 0xDC00]), "A\u{FFFD}");
        assert_eq!(from_clipboard(&[]), "");
        // A lone \r stays.
        assert_eq!(from_clipboard(&[0x41, 0x0D, 0x42]), "A\rB");
    }
}
