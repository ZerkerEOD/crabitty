//! Base16 and Base24 schemes (YAML).
//!
//! Sources: tinted-theming "Base16 Styling Guidelines", version 0.4.2
//! (<https://github.com/tinted-theming/home/blob/main/styling.md>), for
//! the slot meanings and the ANSI mapping, and its scheme description for
//! the two file forms: the current one (`system`, `name`, `author`,
//! `variant`, and a `palette:` mapping of `base00`.. to `"#rrggbb"`) and
//! the original flat one (`scheme` or `name`, `author`, and `base00`.. at
//! the top level, values without `#`). Base24: tinted-theming "Base24
//! Styling Guidelines", version 0.1.3
//! (<https://github.com/tinted-theming/base24/blob/main/styling.md>).
//!
//! Mapping, ANSI index ← slot:
//!
//! | ANSI | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 |
//! |---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
//! | Base16 | 00 | 08 | 0B | 0A | 0D | 0E | 0C | 05 | 03 | 08 | 0B | 0A | 0D | 0E | 0C | 07 |
//! | Base24 | 00 | 08 | 0B | 0A | 0D | 0E | 0C | 05 | 03 | 12 | 14 | 13 | 16 | 17 | 15 | 07 |
//!
//! Foreground `base05`, background `base00` (the guidelines' "default
//! foreground" and "default background"), selection background `base02`
//! ("selection background"); cursor `base05` and cursor text `base00`
//! (our choice: the guidelines name no cursor colour). The extended
//! indices 16 to 21 the Base16 table lists as "not guaranteed" are not
//! imported (spec 9.4 maps the sixteen ANSI colours only). A file with
//! any of `base10`..`base17` or `system: "base24"` is read as Base24
//! whichever of the two formats the caller named.
//!
//! The parser is our own and reads only the YAML subset these files use
//! (spec 9.4): `key: value` lines in at most two levels of block mappings,
//! values plain, single- or double-quoted, and `#` comments. Anything else
//! (flow collections, sequences, anchors, multi-line scalars, tabs in
//! indentation) is an error with its line, never guessed at.

use super::{Builder, hex_color};
use crate::{ThemeError, Variant};

/// Slots by ANSI index, Base16.
const BASE16: [&str; 16] = [
    "00", "08", "0b", "0a", "0d", "0e", "0c", "05", "03", "08", "0b", "0a", "0d", "0e", "0c", "07",
];

/// Slots by ANSI index, Base24.
const BASE24: [&str; 16] = [
    "00", "08", "0b", "0a", "0d", "0e", "0c", "05", "03", "12", "14", "13", "16", "17", "15", "07",
];

/// Most entries read (a scheme has fewer than 40).
const MAX_ENTRIES: usize = 1000;

pub(super) fn import(text: &str) -> Result<Builder, ThemeError> {
    let entries = parse(text).map_err(ThemeError::Invalid)?;
    let mut b = Builder::default();
    let mut slots: Vec<(String, String)> = Vec::new(); // (lower-case slot, value)
    let mut base24 = false;
    for (path, value, line) in entries {
        let (parent, key) = match path.split_once('.') {
            Some((p, k)) => (Some(p), k),
            None => (None, path.as_str()),
        };
        let slot = key
            .strip_prefix("base")
            .filter(|s| s.len() == 2 && s.bytes().all(|c| c.is_ascii_hexdigit()));
        match (parent, slot) {
            (None | Some("palette"), Some(s)) => {
                let s = s.to_ascii_lowercase();
                base24 |= s.starts_with('1');
                slots.retain(|(k, _)| *k != s);
                slots.push((s, value));
            }
            (None, None) => match key {
                "name" | "scheme" => b.name = Some(value),
                "author" => b.author = Some(value),
                "variant" => match value.as_str() {
                    "dark" => b.variant = Some(Variant::Dark),
                    "light" => b.variant = Some(Variant::Light),
                    other => b.unmapped(format!(
                        "line {line}: `variant: {other}` is not dark or light"
                    )),
                },
                "system" => base24 |= value == "base24",
                "slug" | "description" => {}
                other => b.unmapped(format!("line {line}: `{other}` is not a scheme key")),
            },
            _ => b.unmapped(format!("line {line}: `{path}` is not a scheme key")),
        }
    }
    let get = |slot: &str| {
        slots
            .iter()
            .find(|(k, _)| k == slot)
            .map(|(_, v)| v.as_str())
    };
    let color = |b: &mut Builder, slot: &str| {
        let v = get(slot)?;
        let c = hex_color(v, true);
        if c.is_none() {
            b.unmapped(format!(
                "`base{}: {v}` is not a colour",
                slot.to_ascii_uppercase()
            ));
        }
        c
    };
    let table = if base24 { &BASE24 } else { &BASE16 };
    for (i, slot) in table.iter().enumerate() {
        if let Some(c) = color(&mut b, slot) {
            b.palette(i, c);
        }
    }
    b.colors.foreground = color(&mut b, "05");
    b.colors.background = color(&mut b, "00");
    b.colors.cursor = b.colors.foreground;
    b.colors.cursor_text = b.colors.background;
    b.colors.selection_background = color(&mut b, "02");
    let used: &[&str] = if base24 {
        &[
            "00", "02", "03", "05", "07", "08", "0a", "0b", "0c", "0d", "0e", "12", "13", "14",
            "15", "16", "17",
        ]
    } else {
        &[
            "00", "02", "03", "05", "07", "08", "0a", "0b", "0c", "0d", "0e",
        ]
    };
    let mut rest: Vec<&str> = slots
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| !used.contains(k))
        .collect();
    rest.sort_unstable();
    for k in rest {
        let upper = k.to_ascii_uppercase();
        let why = if (!base24 && k.starts_with('1')) || k > "17" {
            "is not a Base16 or Base24 slot"
        } else {
            "has no terminal colour"
        };
        b.unmapped(format!("`base{upper}` {why}"));
    }
    b.check()
}

/// The YAML subset: `(dotted path, scalar, line)` for every scalar.
fn parse(text: &str) -> Result<Vec<(String, String, usize)>, String> {
    let mut out = Vec::new();
    // The open parent mapping: (indent of its key, name, indent of its
    // children once known).
    let mut parent: Option<(usize, String, Option<usize>)> = None;
    for (n, raw) in text.lines().enumerate() {
        let line = n + 1;
        let err = |m: &str| format!("{line}: {m}");
        let content = raw.trim_end();
        let trimmed = content.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent_part = &content[..content.len() - trimmed.len()];
        if indent_part.contains('\t') {
            return Err(err("tabs are not allowed in YAML indentation"));
        }
        let indent = indent_part.len();
        if trimmed.starts_with(['-', '[', '{', '&', '*', '!', '|', '>', '?']) {
            return Err(err(
                "only `key: value` mappings are supported in a scheme file",
            ));
        }
        let (key, rest) = split_key(trimmed).ok_or_else(|| err("expected `key: value`"))?;
        let value = scalar(rest).map_err(|m| err(&m))?;
        // Where does this line belong?
        let mut nested = false;
        if let Some((p_indent, _, child)) = &mut parent {
            if indent > *p_indent {
                match child {
                    None => *child = Some(indent),
                    Some(c) if *c == indent => {}
                    Some(_) => return Err(err("inconsistent indentation")),
                }
                nested = true;
            } else {
                parent = None;
            }
        }
        if !nested && indent != 0 && parent.is_none() && !out.is_empty() {
            // A top-level key must not be indented after the first one.
            return Err(err("unexpected indentation"));
        }
        let path = if nested {
            let (_, p, _) = parent.as_ref().ok_or_else(|| err("internal"))?;
            format!("{p}.{key}")
        } else {
            key.clone()
        };
        match value {
            Some(v) => out.push((path, v, line)),
            None if nested => return Err(err("mappings nest at most two levels in a scheme file")),
            None => parent = Some((indent, key, None)),
        }
        if out.len() > MAX_ENTRIES {
            return Err(err("too many entries"));
        }
    }
    Ok(out)
}

/// `key: rest` with the key unquoted.
fn split_key(s: &str) -> Option<(String, &str)> {
    let (key, rest) = if let Some(q) = s.strip_prefix('"') {
        let end = q.find('"')?;
        (q[..end].to_owned(), &q[end + 1..])
    } else if let Some(q) = s.strip_prefix('\'') {
        let end = q.find('\'')?;
        (q[..end].to_owned(), &q[end + 1..])
    } else {
        let end = s.find(':')?;
        (s[..end].trim_end().to_owned(), &s[end..])
    };
    let rest = rest.trim_start().strip_prefix(':')?;
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    if key.is_empty() {
        return None;
    }
    Some((key, rest))
}

/// The value after `key:`: `None` for an empty value (a nested mapping
/// follows), else the scalar with quotes and a trailing comment removed.
fn scalar(rest: &str) -> Result<Option<String>, String> {
    let v = rest.trim();
    if v.is_empty() || v.starts_with('#') {
        return Ok(None);
    }
    let tail_ok = |t: &str| {
        let t = t.trim_start();
        t.is_empty() || t.starts_with('#')
    };
    if let Some(q) = v.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = q.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    return if tail_ok(&q[i + 1..]) {
                        Ok(Some(out))
                    } else {
                        Err("text after a quoted value".into())
                    };
                }
                '\\' => match chars.next() {
                    Some((_, '"')) => out.push('"'),
                    Some((_, '\\')) => out.push('\\'),
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, '/')) => out.push('/'),
                    _ => return Err("unsupported escape in a double-quoted value".into()),
                },
                c => out.push(c),
            }
        }
        return Err("unterminated double-quoted value".into());
    }
    if let Some(q) = v.strip_prefix('\'') {
        let mut out = String::new();
        let mut rest = q;
        loop {
            let end = rest.find('\'').ok_or("unterminated single-quoted value")?;
            out.push_str(&rest[..end]);
            rest = &rest[end + 1..];
            if let Some(r) = rest.strip_prefix('\'') {
                out.push('\'');
                rest = r;
            } else if tail_ok(rest) {
                return Ok(Some(out));
            } else {
                return Err("text after a quoted value".into());
            }
        }
    }
    if v.starts_with(['[', '{', '&', '*', '!', '|', '>']) {
        return Err("only plain or quoted scalar values are supported".into());
    }
    // A plain scalar ends at ` #`.
    let end = v.find(" #").unwrap_or(v.len());
    Ok(Some(v[..end].trim_end().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subset() {
        let t = "a: 1 # c\n\"b\": 'it''s'\nc:\n  d: \"x\\\"y\" # c\n  e: plain text\nf: z\n";
        let v = parse(t).unwrap();
        let got: Vec<(&str, &str)> = v.iter().map(|(k, v, _)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            [
                ("a", "1"),
                ("b", "it's"),
                ("c.d", "x\"y"),
                ("c.e", "plain text"),
                ("f", "z")
            ]
        );
    }

    #[test]
    fn refusals() {
        for bad in [
            "a:\n  b:\n    c: 1\n",
            "- a\n",
            "a: [1]\n",
            "a: \"x\n",
            "a: \"x\" y\n",
            "a:\n\tb: 1\n",
            "a:\n  b: 1\n   c: 2\n",
            "a: 1\n  b: 2\n",
            "novalue\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
