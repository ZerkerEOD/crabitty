//! Windows Terminal colour schemes (JSON).
//!
//! Source: Microsoft Learn, "Color schemes in Windows Terminal"
//! (<https://learn.microsoft.com/windows/terminal/customize-settings/color-schemes>):
//! a scheme object has `name`, `foreground`, `background`,
//! `selectionBackground`, `cursorColor`, and `black`, `red`, `green`,
//! `yellow`, `blue`, `purple`, `cyan`, `white`, `brightBlack`,
//! `brightRed`, `brightGreen`, `brightYellow`, `brightBlue`,
//! `brightPurple`, `brightCyan`, `brightWhite`, colours as `"#RRGGBB"`.
//! Schemes live in the `schemes` array of `settings.json`, which Windows
//! Terminal reads as JSON with comments and trailing commas; we accept a
//! whole settings file (every scheme), one scheme object, or an array of
//! scheme objects. Comments and trailing commas are removed by our own
//! small pass before `serde_json` parses the text (its recursion limit,
//! 128, bounds nesting).

use serde_json::Value;

use super::{Builder, hex_color};
use crate::ThemeError;

/// Most schemes imported from one file.
const MAX_SCHEMES: usize = 256;

const PALETTE: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "purple",
    "cyan",
    "white",
    "brightBlack",
    "brightRed",
    "brightGreen",
    "brightYellow",
    "brightBlue",
    "brightPurple",
    "brightCyan",
    "brightWhite",
];

pub(super) fn import(text: &str) -> Result<Vec<Builder>, ThemeError> {
    let clean = strip_jsonc(text).map_err(ThemeError::Invalid)?;
    let doc: Value = serde_json::from_str(&clean).map_err(|e| {
        ThemeError::Invalid(format!("{}:{}: invalid JSON: {e}", e.line(), e.column()))
    })?;
    let schemes: Vec<&Value> = match &doc {
        Value::Object(o) if o.contains_key("schemes") => match &o["schemes"] {
            Value::Array(a) => a.iter().collect(),
            _ => return Err(ThemeError::Invalid("`schemes` is not an array".into())),
        },
        Value::Object(_) => vec![&doc],
        Value::Array(a) => a.iter().collect(),
        _ => {
            return Err(ThemeError::Invalid(
                "expected a scheme object, an array of schemes or a settings file".into(),
            ));
        }
    };
    let mut out = Vec::new();
    for s in schemes.into_iter().take(MAX_SCHEMES) {
        let Value::Object(o) = s else { continue };
        let mut b = Builder::default();
        for (k, v) in o {
            if k == "name" {
                b.name = v.as_str().map(str::to_owned);
                continue;
            }
            let slot = match k.as_str() {
                "foreground" => Some("foreground"),
                "background" => Some("background"),
                "cursorColor" => Some("cursor"),
                "selectionBackground" => Some("selection_background"),
                _ => None,
            };
            let index = PALETTE.iter().position(|p| p == k);
            if slot.is_none() && index.is_none() {
                b.unmapped(format!("`{k}` is not a theme colour"));
                continue;
            }
            let Some(c) = v.as_str().and_then(|s| hex_color(s, false)) else {
                b.unmapped(format!("`{k}` is not a \"#RRGGBB\" colour"));
                continue;
            };
            if let Some(i) = index {
                b.palette(i, c);
            } else if let Some(s) = slot.and_then(|s| b.colors.slot(s)) {
                *s = Some(c);
            }
        }
        if let Ok(b) = b.check() {
            out.push(b);
        }
    }
    if out.is_empty() {
        return Err(ThemeError::Invalid("no colour scheme found".into()));
    }
    Ok(out)
}

/// Removes `//` and `/* */` comments outside strings and commas that are
/// followed (after white space and comments) by `}` or `]`. Positions of
/// line breaks are kept so serde_json's line numbers stay right.
fn strip_jsonc(text: &str) -> Result<String, String> {
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    // Index in `out` of a comma that may turn out to be trailing.
    let mut pending_comma: Option<usize> = None;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' => {
                pending_comma = None;
                let start = i;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
                out.extend_from_slice(&b[start..i]);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = text[i + 2..].find("*/").ok_or("unterminated /* comment")?;
                for &x in &b[i..i + 2 + end + 2] {
                    if x == b'\n' {
                        out.push(b'\n');
                    }
                }
                i += 2 + end + 2;
                continue;
            }
            b',' => {
                pending_comma = Some(out.len());
            }
            b'}' | b']' => {
                if let Some(p) = pending_comma.take() {
                    out[p] = b' ';
                }
            }
            c if c.is_ascii_whitespace() => {}
            _ => pending_comma = None,
        }
        out.push(c);
        i += 1;
    }
    // Only ASCII bytes were removed or replaced, so this stays UTF-8.
    String::from_utf8(out).map_err(|_| "invalid UTF-8".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc() {
        let t = "{ // c\n \"a\": \"x//y/*z*/\", /* m\n */ \"b\": [1, 2,], }";
        let s = strip_jsonc(t).unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["a"], "x//y/*z*/");
        assert_eq!(v["b"], serde_json::json!([1, 2]));
        assert_eq!(s.matches('\n').count(), t.matches('\n').count());
        assert!(strip_jsonc("/* x").is_err());
        assert_eq!(strip_jsonc("\"a\\\"b\"").unwrap(), "\"a\\\"b\"");
    }
}
