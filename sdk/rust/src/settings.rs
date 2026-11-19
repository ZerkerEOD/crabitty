//! This plugin's settings (WIT interface `settings`): the manifest's
//! `[[settings]]` with the user's values from `[plugin."<id>"]`.
//! Capability: none. Values arrive as the TOML text of one value of the
//! declared type; [`Settings`] parses them.
//!
//! ```ignore
//! let s = settings::get_all()?;
//! let label = s.string("label").unwrap_or("Failed".into());
//! ```

use crate::error::{Result, r};
use crate::generated::crabitty::plugin::settings as wit;

/// Every declared setting with its effective value (the user's or the
/// default).
pub fn get_all() -> Result<Settings> {
    Ok(Settings(
        r(wit::get_all())?
            .into_iter()
            .map(|kv| (kv.key, kv.value))
            .collect(),
    ))
}

/// Settings as the host sends them: key and TOML text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings(pub Vec<(String, String)>);

impl Settings {
    /// A setting's TOML text.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    /// A string (or choice) setting.
    pub fn string(&self, key: &str) -> Option<String> {
        parse_string(self.raw(key)?)
    }
    /// A bool setting.
    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.raw(key)?.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }
    /// An integer setting.
    pub fn integer(&self, key: &str) -> Option<i64> {
        parse_integer(self.raw(key)?)
    }
    /// A string-list setting.
    pub fn string_list(&self, key: &str) -> Option<Vec<String>> {
        parse_string_list(self.raw(key)?)
    }
}

/// Parses a TOML integer (decimal with sign and `_`, or `0x`/`0o`/`0b`).
pub fn parse_integer(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (neg, s) = match s.as_bytes().first()? {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => (false, s),
    };
    let (radix, s) = match s.get(..2) {
        Some("0x") if s.len() > 2 => (16, &s[2..]),
        Some("0o") if s.len() > 2 => (8, &s[2..]),
        Some("0b") if s.len() > 2 => (2, &s[2..]),
        _ => (10, s),
    };
    if (radix != 10 && neg)
        || s.is_empty()
        || s.starts_with('_')
        || s.ends_with('_')
        || s.contains("__")
        || s.starts_with(['+', '-'])
    {
        return None;
    }
    let digits: String = s.chars().filter(|c| *c != '_').collect();
    let u = u64::from_str_radix(&digits, radix).ok()?;
    if neg {
        if u > 1 << 63 {
            return None;
        }
        Some((u as i64).wrapping_neg())
    } else {
        i64::try_from(u).ok()
    }
}

/// Parses a TOML basic (`"..."`) or literal (`'...'`) string.
pub fn parse_string(raw: &str) -> Option<String> {
    let (s, rest) = string_prefix(raw.trim())?;
    rest.trim().is_empty().then_some(s)
}

/// Parses a TOML array of strings.
pub fn parse_string_list(raw: &str) -> Option<Vec<String>> {
    let mut s = raw.trim().strip_prefix('[')?.trim_start();
    let mut out = Vec::new();
    loop {
        if let Some(rest) = s.strip_prefix(']') {
            return rest.trim().is_empty().then_some(out);
        }
        let (v, rest) = string_prefix(s)?;
        out.push(v);
        s = rest.trim_start();
        if let Some(rest) = s.strip_prefix(',') {
            s = rest.trim_start();
        } else if !s.starts_with(']') {
            return None;
        }
    }
}

fn string_prefix(s: &str) -> Option<(String, &str)> {
    if let Some(body) = s.strip_prefix('\'') {
        let end = body.find('\'')?;
        return Some((body[..end].to_owned(), &body[end + 1..]));
    }
    let body = s.strip_prefix('"')?;
    let mut out = String::new();
    let mut it = body.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Some((out, &body[i + 1..])),
            '\\' => {
                let (_, e) = it.next()?;
                match e {
                    'b' => out.push('\u{8}'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'f' => out.push('\u{c}'),
                    'r' => out.push('\r'),
                    'e' => out.push('\u{1b}'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' | 'U' => {
                        let n = if e == 'u' { 4 } else { 8 };
                        let mut hex = String::new();
                        for _ in 0..n {
                            hex.push(it.next()?.1);
                        }
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    }
                    _ => return None,
                }
            }
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_value_forms() {
        for (raw, want) in [
            ("42", 42),
            ("-7", -7),
            ("+1_000", 1000),
            ("0x1f", 31),
            ("0b101", 5),
            ("0o17", 15),
            ("-9223372036854775808", i64::MIN),
        ] {
            assert_eq!(parse_integer(raw), Some(want), "{raw}");
        }
        for raw in [
            "",
            "x",
            "1__0",
            "_1",
            "9223372036854775808",
            "-0x1",
            "1.5",
            "--1",
        ] {
            assert_eq!(parse_integer(raw), None, "{raw}");
        }
        for (raw, want) in [
            (r#""Failed""#, "Failed"),
            (r"'C:\x'", r"C:\x"),
            (r#""a\"b\\c\n""#, "a\"b\\c\n"),
            (r#""\u00e9""#, "é"),
            (r#" "x" "#, "x"),
        ] {
            assert_eq!(parse_string(raw).as_deref(), Some(want), "{raw}");
        }
        for raw in [r#""open"#, "x", r#""a" b"#, r#""\q""#, r#""\ud800""#] {
            assert_eq!(parse_string(raw), None, "{raw}");
        }
        assert_eq!(
            parse_string_list(r#"[ "a", 'b' ,"c",]"#),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(parse_string_list("[]"), Some(vec![]));
        for raw in [r#"["a" "b"]"#, r#"["a""#, r#""a""#, "[1]"] {
            assert_eq!(parse_string_list(raw), None, "{raw}");
        }
        let s = Settings(vec![
            ("label".into(), r#""Failed""#.into()),
            ("on".into(), "true".into()),
            ("n".into(), "3".into()),
        ]);
        assert_eq!(s.string("label").as_deref(), Some("Failed"));
        assert_eq!(s.bool("on"), Some(true));
        assert_eq!(s.integer("n"), Some(3));
        assert_eq!(s.integer("label"), None);
        assert_eq!(s.string("missing"), None);
    }
}
