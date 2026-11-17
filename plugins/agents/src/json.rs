//! A JSON tree that keeps what it does not change: object key order, and
//! numbers and strings exactly as written (escapes included). The hook
//! installation edits the agent's settings file through it, so the diff
//! the user reviews shows only the plugin's own entries (and indentation,
//! which is normalised to two spaces).
//!
//! The input is the user's file (trusted to be theirs, but still parsed
//! defensively: at most 4 MiB, nesting at most 64).

/// Largest file edited.
pub const MAX_INPUT: usize = 4 << 20;
/// Deepest nesting accepted.
pub const MAX_DEPTH: usize = 64;

/// A JSON value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum J {
    /// `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// A number as written.
    Num(String),
    /// A string: the source text with its quotes, and the decoded value.
    Str {
        /// As written, quotes included.
        raw: String,
        /// Decoded.
        val: String,
    },
    /// An array.
    Arr(Vec<J>),
    /// An object, in file order (duplicate keys kept as written).
    Obj(Vec<(J, J)>),
}

impl J {
    /// A new string value.
    pub fn string(s: &str) -> Self {
        Self::Str {
            raw: serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
            val: s.to_owned(),
        }
    }

    /// The decoded string, if a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str { val, .. } => Some(val),
            _ => None,
        }
    }

    /// The value of the last `key` of an object.
    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            Self::Obj(m) => m
                .iter()
                .rev()
                .find(|(k, _)| k.as_str() == Some(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }

    /// The value of the last `key` of an object, mutable.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut J> {
        match self {
            Self::Obj(m) => m
                .iter_mut()
                .rev()
                .find(|(k, _)| k.as_str() == Some(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }

    /// Sets `key` (replacing the last occurrence, else appending).
    pub fn set(&mut self, key: &str, v: J) {
        if let Some(slot) = self.get_mut(key) {
            *slot = v;
        } else if let Self::Obj(m) = self {
            m.push((J::string(key), v));
        }
    }

    /// Removes every occurrence of `key`.
    pub fn remove(&mut self, key: &str) {
        if let Self::Obj(m) = self {
            m.retain(|(k, _)| k.as_str() != Some(key));
        }
    }

    /// Pretty text, two-space indentation, a final newline.
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }

    fn write(&self, out: &mut String, depth: usize) {
        let pad = |out: &mut String, d: usize| {
            for _ in 0..d {
                out.push_str("  ");
            }
        };
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Num(n) => out.push_str(n),
            Self::Str { raw, .. } => out.push_str(raw),
            Self::Arr(a) if a.is_empty() => out.push_str("[]"),
            Self::Arr(a) => {
                out.push_str("[\n");
                for (i, v) in a.iter().enumerate() {
                    pad(out, depth + 1);
                    v.write(out, depth + 1);
                    out.push_str(if i + 1 < a.len() { ",\n" } else { "\n" });
                }
                pad(out, depth);
                out.push(']');
            }
            Self::Obj(m) if m.is_empty() => out.push_str("{}"),
            Self::Obj(m) => {
                out.push_str("{\n");
                for (i, (k, v)) in m.iter().enumerate() {
                    pad(out, depth + 1);
                    k.write(out, depth + 1);
                    out.push_str(": ");
                    v.write(out, depth + 1);
                    out.push_str(if i + 1 < m.len() { ",\n" } else { "\n" });
                }
                pad(out, depth);
                out.push('}');
            }
        }
    }
}

/// Why a file could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn err<T>(&self, what: &str) -> Result<T, ParseError> {
        Err(ParseError(format!("{what} at byte {}", self.i)))
    }

    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, lit: &[u8]) -> bool {
        if self.s[self.i..].starts_with(lit) {
            self.i += lit.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<J, ParseError> {
        if depth > MAX_DEPTH {
            return self.err("nested too deeply");
        }
        self.ws();
        match self.s.get(self.i) {
            None => self.err("unexpected end"),
            Some(b'{') => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.eat(b"}") {
                    return Ok(J::Obj(m));
                }
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return self.err("expected a key");
                    }
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(b":") {
                        return self.err("expected ':'");
                    }
                    let v = self.value(depth + 1)?;
                    m.push((k, v));
                    self.ws();
                    if self.eat(b",") {
                        continue;
                    }
                    if self.eat(b"}") {
                        return Ok(J::Obj(m));
                    }
                    return self.err("expected ',' or '}'");
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.eat(b"]") {
                    return Ok(J::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(b",") {
                        continue;
                    }
                    if self.eat(b"]") {
                        return Ok(J::Arr(a));
                    }
                    return self.err("expected ',' or ']'");
                }
            }
            Some(b'"') => self.string(),
            Some(b't') if self.eat(b"true") => Ok(J::Bool(true)),
            Some(b'f') if self.eat(b"false") => Ok(J::Bool(false)),
            Some(b'n') if self.eat(b"null") => Ok(J::Null),
            Some(c) if *c == b'-' || c.is_ascii_digit() => {
                let start = self.i;
                while self.i < self.s.len()
                    && matches!(
                        self.s[self.i],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.i += 1;
                }
                let raw = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
                // serde_json is the judge of a number's syntax.
                if serde_json::from_str::<serde_json::Number>(raw).is_err() {
                    return self.err("bad number");
                }
                Ok(J::Num(raw.to_owned()))
            }
            Some(_) => self.err("unexpected character"),
        }
    }

    fn string(&mut self) -> Result<J, ParseError> {
        let start = self.i;
        self.i += 1;
        loop {
            match self.s.get(self.i) {
                None => return self.err("unterminated string"),
                Some(b'\\') => self.i += 2,
                Some(b'"') => {
                    self.i += 1;
                    break;
                }
                Some(c) if *c < 0x20 => return self.err("control character in a string"),
                Some(_) => self.i += 1,
            }
        }
        if self.i > self.s.len() {
            return self.err("unterminated string");
        }
        let raw = std::str::from_utf8(&self.s[start..self.i])
            .map_err(|_| ParseError("invalid UTF-8".into()))?;
        let val: String =
            serde_json::from_str(raw).map_err(|e| ParseError(format!("bad string: {e}")))?;
        Ok(J::Str {
            raw: raw.to_owned(),
            val,
        })
    }
}

/// Parses a whole document.
pub fn parse(text: &[u8]) -> Result<J, ParseError> {
    if text.len() > MAX_INPUT {
        return Err(ParseError("the file is over 4 MiB".into()));
    }
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    let mut p = P { s: text, i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i != text.len() {
        return p.err("text after the value");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_order_and_spelling() {
        let src = "{\n  \"z\": 1.50,\n  \"a\": \"\\u00e9\\n\",\n  \"m\": [true, null, {}],\n  \"e\": []\n}\n";
        let v = parse(src.as_bytes()).unwrap();
        assert_eq!(
            v.pretty(),
            "{\n  \"z\": 1.50,\n  \"a\": \"\\u00e9\\n\",\n  \"m\": [\n    true,\n    null,\n    {}\n  ],\n  \"e\": []\n}\n"
        );
        assert_eq!(v.get("a").unwrap().as_str(), Some("\u{e9}\n"));
    }

    #[test]
    fn edits() {
        let mut v = parse(br#"{"b":1,"a":2}"#).unwrap();
        v.set("a", J::string("x\"y"));
        v.set("c", J::Bool(true));
        v.remove("b");
        assert_eq!(v.pretty(), "{\n  \"a\": \"x\\\"y\",\n  \"c\": true\n}\n");
    }

    #[test]
    fn refusals() {
        for bad in [
            &b""[..],
            b"{",
            b"{\"a\" 1}",
            b"[1,]",
            b"\"\x01\"",
            b"01",
            b"{} x",
            b"\"\\",
            b"nul",
        ] {
            assert!(parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        let deep = "[".repeat(MAX_DEPTH + 2) + &"]".repeat(MAX_DEPTH + 2);
        assert!(parse(deep.as_bytes()).is_err());
        assert!(parse(b"\xef\xbb\xbf{}").is_ok());
    }
}
