//! The two things a phone reads from the synced `config` blob (mobile spec
//! 10): the theme (`theme = "name"`, or the table form `[theme]` /
//! `theme = { dark = .., light = .. }` that follows the system) and
//! `[font] size`. Nothing else of the desktop's configuration is used.
//!
//! The file is the user's TOML from another device (untrusted). This is a
//! deliberately small reader for exactly those keys: one key per line,
//! basic and literal strings, decimal numbers, comments; anything it does
//! not understand on those keys leaves the value unset, and every other
//! line is skipped. A theme name is kept only if it is a plain file-name
//! stem (letters, digits, `-`, `_`, `.`, at most 64 bytes); a font size
//! only within the phone's range (6 to 32 pt).

/// The values read.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ThemeTable {
    /// The theme, or the dark one of a pair.
    pub theme: Option<String>,
    /// The light one of a pair.
    pub light: Option<String>,
    /// `[font] size`.
    pub font_size: Option<f32>,
}

/// Longest config text read (the blob's plaintext cap).
const MAX_TEXT: usize = 1 << 20;

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A string value at the start of `v` (basic or literal); `None` for
/// anything else.
fn string(v: &str) -> Option<(String, &str)> {
    let v = v.trim_start();
    if let Some(rest) = v.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some((rest[..end].to_owned(), &rest[end + 1..]));
    }
    let rest = v.strip_prefix('"')?;
    let mut out = String::new();
    let mut it = rest.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Some((out, &rest[i + 1..])),
            '\\' => match it.next()?.1 {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                // Escapes a theme name never needs: refused.
                _ => return None,
            },
            c if c.is_control() => return None,
            c => out.push(c),
        }
    }
    None
}

/// Whatever follows a value must be blank or a comment.
fn tail_ok(rest: &str) -> bool {
    let r = rest.trim_start();
    r.is_empty() || r.starts_with('#')
}

fn name_value(v: &str) -> Option<String> {
    let (s, rest) = string(v)?;
    (tail_ok(rest) && valid_name(&s)).then_some(s)
}

fn number(v: &str) -> Option<f32> {
    let v = v.trim();
    let v = v.split('#').next()?.trim();
    if v.is_empty() || v.len() > 16 || !v.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let n: f32 = v.parse().ok()?;
    (6.0..=32.0).contains(&n).then_some(n)
}

/// `{ dark = "a", light = "b" }`.
fn inline_pair(v: &str) -> Option<(String, String)> {
    let v = v.trim();
    let v = v.split('#').next()?.trim();
    let inner = v.strip_prefix('{')?.strip_suffix('}')?;
    let (mut dark, mut light) = (None, None);
    for part in inner.split(',') {
        let (k, val) = part.split_once('=')?;
        let (s, rest) = string(val)?;
        if !rest.trim().is_empty() || !valid_name(&s) {
            return None;
        }
        match k.trim() {
            "dark" => dark = Some(s),
            "light" => light = Some(s),
            _ => return None,
        }
    }
    Some((dark?, light?))
}

/// Reads the theme and font size from the config text.
pub(crate) fn read(text: &str) -> ThemeTable {
    let mut out = ThemeTable::default();
    if text.len() > MAX_TEXT {
        return out;
    }
    // The table the following keys belong to ("" before any header).
    let mut table = String::new();
    let (mut dark, mut light) = (None, None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // `[x]` or `[[x]]`; a header with a comment after it too.
            let head = line.split('#').next().unwrap_or("").trim();
            table = head
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_owned();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        match (table.as_str(), k) {
            ("", "theme") => {
                if let Some(n) = name_value(v) {
                    out.theme = Some(n);
                    out.light = None;
                } else if let Some((d, l)) = inline_pair(v) {
                    out.theme = Some(d);
                    out.light = Some(l);
                }
            }
            ("", "font.size") | ("font", "size") => out.font_size = number(v),
            ("theme", "dark") => dark = name_value(v),
            ("theme", "light") => light = name_value(v),
            _ => {}
        }
    }
    if let (Some(d), Some(l)) = (dark, light) {
        out.theme = Some(d);
        out.light = Some(l);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_forms_and_the_font_size_are_read() {
        let t = read(
            "# mine\ntheme = \"tidepool\" # a comment\n[font]\nsize = 13.5\nfamily = [\"x\"]\n",
        );
        assert_eq!(t.theme.as_deref(), Some("tidepool"));
        assert_eq!(t.light, None);
        assert_eq!(t.font_size, Some(13.5));
        let t = read("[theme]\ndark = 'abyssal'\nlight = \"sand-dollar\"\n[font]\nsize = 99\n");
        assert_eq!(t.theme.as_deref(), Some("abyssal"));
        assert_eq!(t.light.as_deref(), Some("sand-dollar"));
        assert_eq!(t.font_size, None, "out of the phone's range");
        let t = read("theme = { dark = \"a\", light = \"b\" }\n");
        assert_eq!(
            (t.theme.as_deref(), t.light.as_deref()),
            (Some("a"), Some("b"))
        );
    }

    #[test]
    fn hostile_values_are_left_unset() {
        for bad in [
            "theme = \"../../etc/passwd\"\n",
            "theme = \"a\\u0000\"\n",
            "theme = \"x\" trailing\n",
            "theme = 3\n",
            "theme = \".hidden\"\n",
            "[profile.x]\ntheme = \"ok\"\n",
        ] {
            assert_eq!(read(bad).theme, None, "{bad:?}");
        }
        assert_eq!(read("[font]\nsize = -4\n").font_size, None);
        assert_eq!(read("[font]\nsize = 1e3\n").font_size, None);
        assert_eq!(read("").theme, None);
    }
}
