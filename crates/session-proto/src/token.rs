//! A control token's value and its text form (session-control 6.2).
//!
//! A token is 32 random bytes. As text it is `ct1-` and 64 hexadecimal
//! digits. The daemon keeps only a hash of the bytes; the caller keeps the
//! value in its keychain. Nothing here prints the value by accident: the
//! type has no `Display`, its `Debug` says `<redacted>`, and the only way
//! to the digits is [`TokenValue::text`].

/// The prefix of a token's text form.
pub const TOKEN_PREFIX: &str = "ct1-";
/// Bytes of a token.
pub const TOKEN_BYTES: usize = 32;
/// Characters of a token's text form.
pub const TOKEN_TEXT_LEN: usize = TOKEN_PREFIX.len() + 2 * TOKEN_BYTES;

/// A token's value. On the wire it is its 32 bytes and nothing else (a
/// newtype is transparent to postcard). Its `Debug` prints `<redacted>`,
/// and so does the redacted `Debug` of every message that carries one,
/// by this type rather than by the name of a field.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TokenValue([u8; TOKEN_BYTES]);

/// The name the redacted `Debug` of the messages knows a token by.
pub const TOKEN_TYPE_NAME: &str = "TokenValue";

impl std::fmt::Debug for TokenValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenValue(<redacted>)")
    }
}

impl zeroize::Zeroize for TokenValue {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

/// The bytes are overwritten when a value is dropped, so no copy that a
/// holder let go of stays in memory.
impl Drop for TokenValue {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(self);
    }
}

impl TokenValue {
    /// The token of these bytes.
    #[must_use]
    pub const fn from_bytes(b: [u8; TOKEN_BYTES]) -> Self {
        Self(b)
    }

    /// Its bytes, as `ControlOpen.token` and `TokenMinted.token` carry
    /// them.
    #[must_use]
    pub const fn bytes(&self) -> &[u8; TOKEN_BYTES] {
        &self.0
    }

    /// Its text form: `ct1-` and 64 lower-case hexadecimal digits. The
    /// result is the secret itself; it is for the caller's keychain and,
    /// once, for a person who asked to see it.
    #[must_use]
    pub fn text(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(TOKEN_TEXT_LEN);
        out.push_str(TOKEN_PREFIX);
        for b in self.0 {
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
        out
    }

    /// The token of a text form: exactly `ct1-` and 64 hexadecimal digits
    /// (either case). Anything else, a blank or a line end included, is
    /// `None`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let digits = s.strip_prefix(TOKEN_PREFIX)?.as_bytes();
        if digits.len() != 2 * TOKEN_BYTES {
            return None;
        }
        let mut out = [0u8; TOKEN_BYTES];
        for (o, pair) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
            *o = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        Some(Self(out))
    }

    /// [`TokenValue::parse`] of a line read from standard input or a
    /// keychain: blanks and line ends at both ends are removed first.
    #[must_use]
    pub fn parse_line(s: &str) -> Option<Self> {
        Self::parse(s.trim_matches(|c: char| c.is_ascii_whitespace()))
    }
}

const fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_form_round_trips_and_is_strict() {
        let v = TokenValue::from_bytes(core::array::from_fn(|i| (i as u8) * 8 + 1));
        let t = v.text();
        assert_eq!(t.len(), TOKEN_TEXT_LEN);
        assert!(t.starts_with("ct1-01091119"), "{t}");
        assert_eq!(TokenValue::parse(&t), Some(v.clone()));
        assert_eq!(
            TokenValue::parse(&t.to_uppercase().replace("CT1-", "ct1-")),
            Some(v.clone())
        );
        assert_eq!(
            TokenValue::parse_line(&format!("  {t}\r\n")),
            Some(v.clone())
        );
        for bad in [
            String::new(),
            "ct1-".into(),
            t[..t.len() - 1].to_owned(),
            format!("{t}0"),
            format!("{t}\n"),
            format!(" {t}"),
            t.replace("ct1-", "ct2-"),
            t.replace("ct1-", "CT1-"),
            format!("ct1-{}", "g".repeat(64)),
            format!("ct1-{}", "é".repeat(32)),
        ] {
            assert_eq!(TokenValue::parse(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_value_can_be_wiped() {
        let mut v = TokenValue::from_bytes([0xAB; TOKEN_BYTES]);
        zeroize::Zeroize::zeroize(&mut v);
        assert_eq!(v.bytes(), &[0; TOKEN_BYTES]);
    }

    #[test]
    fn debug_never_shows_the_value() {
        let v = TokenValue::from_bytes([0xAB; TOKEN_BYTES]);
        let d = format!("{v:?} {v:#?}");
        assert!(!d.to_lowercase().contains("abab"), "{d}");
        assert!(!d.contains("171"), "{d}");
    }
}
