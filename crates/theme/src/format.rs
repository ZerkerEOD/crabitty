//! Our theme format (`docs/specs/daily-driver.md` section 9.1): parser with
//! located problems, and the writer.
//!
//! ```toml
//! name = "crab-crimson"     # required; lower-case words joined by `-`
//! title = "Crab Crimson"    # optional; derived from `name` when absent
//! family = "..."              # optional; themes of one family list together
//! variant = "dark"            # required; "dark" or "light"
//! author = "..."              # optional
//! license = "Apache-2.0"      # optional
//!
//! [colors]                    # the config's colour keys, all optional
//! foreground = "#ededed"
//! palette = ["#1c1c1c", ...]  # at most 256
//! ```
//!
//! Unknown keys are warnings. Wrong types, malformed colours, a missing or
//! malformed `name`, a missing `variant` and more than 256 palette entries
//! are errors. Files are untrusted: at most [`MAX_THEME_BYTES`]; every
//! message is clipped.

use std::fmt::Write as _;

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::{MAX_THEME_BYTES, Rgb, Theme, ThemeColors, Variant};

/// Largest palette a theme may set.
pub const MAX_PALETTE: usize = 256;

/// Longest theme name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

/// Longest `title`, `family`, `author` or `license`, in characters (longer
/// ones are clipped with a warning).
const MAX_TEXT_CHARS: usize = 200;

/// Most problems reported per file.
const MAX_PROBLEMS: usize = 50;

/// Error or warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProblemSeverity {
    /// The file is not accepted.
    Error,
    /// Accepted; something was ignored.
    Warning,
}

/// A located message about a theme file (same conventions as the config
/// loader's diagnostics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Error or warning.
    pub severity: ProblemSeverity,
    /// 1-based line; 0 when unknown.
    pub line: u32,
    /// 1-based column in characters; 0 when unknown.
    pub column: u32,
    /// Human-readable message.
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line > 0 {
            write!(f, "{}:{}: ", self.line, self.column)?;
        }
        f.write_str(&self.message)
    }
}

/// The `[colors]` keys with a single colour, in writing order.
pub(crate) const COLOR_KEYS: [&str; 16] = [
    "foreground",
    "background",
    "cursor",
    "cursor_text",
    "selection_background",
    "selection_foreground",
    "accent",
    "divider",
    "tab_bar_background",
    "tab_active_background",
    "tab_active_foreground",
    "tab_inactive_foreground",
    "search_match_background",
    "search_match_foreground",
    "search_current_background",
    "search_current_foreground",
];

impl ThemeColors {
    /// The colour stored under a `[colors]` key (not `palette`).
    pub fn get(&self, key: &str) -> Option<Rgb> {
        let found: Option<&Option<Rgb>> = match key {
            "foreground" => Some(&self.foreground),
            "background" => Some(&self.background),
            "cursor" => Some(&self.cursor),
            "cursor_text" => Some(&self.cursor_text),
            "selection_background" => Some(&self.selection_background),
            "selection_foreground" => Some(&self.selection_foreground),
            "accent" => Some(&self.accent),
            "divider" => Some(&self.divider),
            "tab_bar_background" => Some(&self.tab_bar_background),
            "tab_active_background" => Some(&self.tab_active_background),
            "tab_active_foreground" => Some(&self.tab_active_foreground),
            "tab_inactive_foreground" => Some(&self.tab_inactive_foreground),
            "search_match_background" => Some(&self.search_match_background),
            "search_match_foreground" => Some(&self.search_match_foreground),
            "search_current_background" => Some(&self.search_current_background),
            "search_current_foreground" => Some(&self.search_current_foreground),
            _ => None,
        };
        found.copied().flatten()
    }

    /// Mutable access by `[colors]` key (not `palette`).
    pub(crate) fn slot(&mut self, key: &str) -> Option<&mut Option<Rgb>> {
        Some(match key {
            "foreground" => &mut self.foreground,
            "background" => &mut self.background,
            "cursor" => &mut self.cursor,
            "cursor_text" => &mut self.cursor_text,
            "selection_background" => &mut self.selection_background,
            "selection_foreground" => &mut self.selection_foreground,
            "accent" => &mut self.accent,
            "divider" => &mut self.divider,
            "tab_bar_background" => &mut self.tab_bar_background,
            "tab_active_background" => &mut self.tab_active_background,
            "tab_active_foreground" => &mut self.tab_active_foreground,
            "tab_inactive_foreground" => &mut self.tab_inactive_foreground,
            "search_match_background" => &mut self.search_match_background,
            "search_match_foreground" => &mut self.search_match_foreground,
            "search_current_background" => &mut self.search_current_background,
            "search_current_foreground" => &mut self.search_current_foreground,
            _ => return None,
        })
    }

    /// Every set colour as `(key, colour)`, in [`COLOR_KEYS`] order.
    pub fn entries(&self) -> Vec<(&'static str, Rgb)> {
        COLOR_KEYS
            .iter()
            .filter_map(|k| self.get(k).map(|c| (*k, c)))
            .collect()
    }
}

/// Whether `name` is a valid theme name: 1 to 64 bytes of lower-case ASCII
/// letters and digits in words joined by single `-`. Theme names become
/// file names (`<name>.toml`), so nothing else is accepted (no `.`, `/`,
/// `\`, upper case or spaces).
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A valid theme name made from any text ("Solarized Dark (Patched)" →
/// `solarized-dark-patched`); `None` when nothing usable is left.
pub fn slug(text: &str) -> Option<String> {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            if out.len() >= MAX_NAME_BYTES {
                break;
            }
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    is_valid_name(&out).then_some(out)
}

/// "moon-snail" → "Moon Snail".
pub fn title_from_name(name: &str) -> String {
    name.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct Report<'t> {
    text: &'t str,
    problems: Vec<Problem>,
    errors: bool,
}

impl Report<'_> {
    fn push(&mut self, severity: ProblemSeverity, offset: Option<usize>, message: String) {
        self.errors |= severity == ProblemSeverity::Error;
        if self.problems.len() >= MAX_PROBLEMS {
            return;
        }
        let (line, column) = offset.map_or((0, 0), |o| line_col(self.text, o));
        self.problems.push(Problem {
            severity,
            line,
            column,
            message,
        });
    }

    fn error<T>(&mut self, at: &Spanned<T>, message: String) {
        self.push(ProblemSeverity::Error, Some(at.span().start), message);
    }

    fn warning<T>(&mut self, at: &Spanned<T>, message: String) {
        self.push(ProblemSeverity::Warning, Some(at.span().start), message);
    }
}

/// Parses our format: the theme and its warnings, or every problem found
/// (errors first) when it is not accepted.
pub fn parse_checked(text: &str) -> Result<(Theme, Vec<Problem>), Vec<Problem>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut r = Report {
        text,
        problems: Vec::new(),
        errors: false,
    };
    if text.len() > MAX_THEME_BYTES {
        r.push(
            ProblemSeverity::Error,
            None,
            format!("the theme file is larger than {MAX_THEME_BYTES} bytes"),
        );
        return Err(r.problems);
    }
    let doc = match DeTable::parse(text) {
        Ok(doc) => doc,
        Err(e) => {
            let at = e.span().map(|s| s.start);
            r.push(
                ProblemSeverity::Error,
                at,
                format!("invalid TOML: {}", clip(e.message().trim_end())),
            );
            return Err(r.problems);
        }
    };
    let theme = walk(doc.get_ref(), doc.span().start, &mut r);
    let mut problems = r.problems;
    problems.sort_by_key(|p| (p.severity != ProblemSeverity::Error, p.line, p.column));
    if r.errors {
        Err(problems)
    } else {
        Ok((theme, problems))
    }
}

fn walk(doc: &DeTable<'_>, doc_start: usize, r: &mut Report<'_>) -> Theme {
    let mut theme = Theme::default();
    let mut have_name = false;
    let mut have_variant = false;
    for (key, value) in doc {
        let k: &str = key.get_ref();
        match k {
            "name" => {
                if let Some(s) = string(value, "name", r) {
                    if is_valid_name(&s) {
                        theme.name = s;
                        have_name = true;
                    } else {
                        r.error(
                            value,
                            format!(
                                "`name` must be lower-case letters and digits in words joined \
                                 by `-` (at most {MAX_NAME_BYTES} bytes), found \"{}\"",
                                clip(&s)
                            ),
                        );
                    }
                }
            }
            "title" | "family" | "author" | "license" => {
                if let Some(s) = string(value, k, r) {
                    let s = if s.chars().count() > MAX_TEXT_CHARS {
                        r.warning(
                            value,
                            format!("`{k}` is clipped to {MAX_TEXT_CHARS} characters"),
                        );
                        s.chars().take(MAX_TEXT_CHARS).collect()
                    } else {
                        s
                    };
                    if s.chars().any(char::is_control) {
                        r.error(value, format!("`{k}` must not contain control characters"));
                        continue;
                    }
                    match k {
                        "title" => theme.title = s,
                        "family" => theme.family = Some(s),
                        "author" => theme.author = Some(s),
                        _ => theme.license = Some(s),
                    }
                }
            }
            "variant" => {
                if let Some(s) = string(value, "variant", r) {
                    match s.as_str() {
                        "dark" => theme.variant = Variant::Dark,
                        "light" => theme.variant = Variant::Light,
                        other => {
                            r.error(
                                value,
                                format!(
                                    "`variant` must be \"dark\" or \"light\", found \"{}\"",
                                    clip(other)
                                ),
                            );
                            continue;
                        }
                    }
                    have_variant = true;
                }
            }
            "colors" => match value.get_ref() {
                DeValue::Table(t) => colors(t, &mut theme.colors, r),
                other => r.error(
                    value,
                    format!("`colors` must be a table, found {}", type_name(other)),
                ),
            },
            other => r.warning(key, format!("unknown key `{}` is ignored", clip(other))),
        }
    }
    if !have_name && !r.errors {
        r.push(
            ProblemSeverity::Error,
            Some(doc_start),
            "the theme has no `name`".into(),
        );
    }
    if !have_variant && !r.errors {
        r.push(
            ProblemSeverity::Error,
            Some(doc_start),
            "the theme has no `variant` (\"dark\" or \"light\")".into(),
        );
    }
    if theme.title.is_empty() {
        theme.title = title_from_name(&theme.name);
    }
    theme
}

fn colors(t: &DeTable<'_>, out: &mut ThemeColors, r: &mut Report<'_>) {
    for (key, value) in t {
        let k: &str = key.get_ref();
        if k == "palette" {
            let DeValue::Array(items) = value.get_ref() else {
                r.error(
                    value,
                    format!(
                        "`colors.palette` must be an array of \"#rrggbb\" strings, found {}",
                        type_name(value.get_ref())
                    ),
                );
                continue;
            };
            if items.len() > MAX_PALETTE {
                r.error(
                    value,
                    format!("`colors.palette` has more than {MAX_PALETTE} entries"),
                );
                continue;
            }
            let mut palette = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                if let Some(c) = color(item, &format!("colors.palette[{i}]"), r) {
                    palette.push(c);
                }
            }
            out.palette = palette;
        } else if out.slot(k).is_some() {
            if let Some(c) = color(value, &format!("colors.{k}"), r)
                && let Some(slot) = out.slot(k)
            {
                *slot = Some(c);
            }
        } else if k == "bold_is_bright" {
            r.warning(
                key,
                "`colors.bold_is_bright` is a config setting, not a theme colour; ignored".into(),
            );
        } else {
            r.warning(key, format!("unknown key `colors.{}` is ignored", clip(k)));
        }
    }
}

fn string(v: &Spanned<DeValue<'_>>, path: &str, r: &mut Report<'_>) -> Option<String> {
    match v.get_ref() {
        DeValue::String(s) => Some(s.to_string()),
        other => {
            r.error(
                v,
                format!("`{path}` must be a string, found {}", type_name(other)),
            );
            None
        }
    }
}

fn color(v: &Spanned<DeValue<'_>>, path: &str, r: &mut Report<'_>) -> Option<Rgb> {
    match v.get_ref() {
        DeValue::String(s) => match Rgb::from_hex(s) {
            Some(c) => Some(c),
            None => {
                r.error(
                    v,
                    format!("`{path}` must be \"#rrggbb\", found \"{}\"", clip(s)),
                );
                None
            }
        },
        other => {
            r.error(
                v,
                format!(
                    "`{path}` must be a \"#rrggbb\" string, found {}",
                    type_name(other)
                ),
            );
            None
        }
    }
}

fn type_name(v: &DeValue<'_>) -> &'static str {
    match v {
        DeValue::String(_) => "a string",
        DeValue::Integer(_) => "an integer",
        DeValue::Float(_) => "a float",
        DeValue::Boolean(_) => "a boolean",
        DeValue::Datetime(_) => "a date-time",
        DeValue::Array(_) => "an array",
        DeValue::Table(_) => "a table",
    }
}

/// At most 80 characters, control characters replaced, for messages.
pub(crate) fn clip(s: &str) -> String {
    const MAX: usize = 80;
    let mut out: String = s
        .chars()
        .take(MAX)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if s.chars().nth(MAX).is_some() {
        out.push('…');
    }
    out
}

/// 1-based line and character column of a byte offset.
pub(crate) fn line_col(text: &str, offset: usize) -> (u32, u32) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before[line_start..].chars().count() + 1;
    (
        u32::try_from(line).unwrap_or(u32::MAX),
        u32::try_from(column).unwrap_or(u32::MAX),
    )
}

/// A TOML basic string: quotes, backslashes and control characters
/// escaped.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Writes `theme` in our format.
pub(crate) fn write(theme: &Theme, header: &[String]) -> String {
    let mut out = String::new();
    for line in header {
        for l in line.lines() {
            let l: String = l
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let _ = writeln!(out, "# {l}");
        }
    }
    let _ = writeln!(out, "name = {}", quoted(&theme.name));
    let _ = writeln!(out, "title = {}", quoted(&theme.title));
    if let Some(f) = &theme.family {
        let _ = writeln!(out, "family = {}", quoted(f));
    }
    let variant = match theme.variant {
        Variant::Dark => "dark",
        Variant::Light => "light",
    };
    let _ = writeln!(out, "variant = \"{variant}\"");
    if let Some(a) = &theme.author {
        let _ = writeln!(out, "author = {}", quoted(a));
    }
    if let Some(l) = &theme.license {
        let _ = writeln!(out, "license = {}", quoted(l));
    }
    out.push_str("\n[colors]\n");
    for (k, c) in theme.colors.entries() {
        let _ = writeln!(out, "{k} = \"{}\"", c.to_hex());
    }
    if !theme.colors.palette.is_empty() {
        out.push_str("palette = [\n");
        for row in theme.colors.palette.chunks(4) {
            let cells: Vec<String> = row.iter().map(|c| format!("\"{}\"", c.to_hex())).collect();
            let _ = writeln!(out, "  {},", cells.join(", "));
        }
        out.push_str("]\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["a", "crab-crimson", "base16-3024", "x1-y2-z3"] {
            assert!(is_valid_name(ok), "{ok}");
        }
        for bad in [
            "", "-a", "a-", "a--b", "A", "a b", "a.b", "../x", "a/b", "a\\b", "é", "a_b",
        ] {
            assert!(!is_valid_name(bad), "{bad}");
        }
        assert!(!is_valid_name(&"a".repeat(65)));
        assert_eq!(
            slug("Solarized Dark (Patched)").as_deref(),
            Some("solarized-dark-patched")
        );
        assert_eq!(slug("../../etc/passwd").as_deref(), Some("etc-passwd"));
        assert_eq!(slug("¡¡¡"), None);
        assert_eq!(slug(&"ab ".repeat(100)).map(|s| s.len() <= 64), Some(true));
        assert_eq!(title_from_name("moon-snail"), "Moon Snail");
    }

    #[test]
    fn quoting_round_trips_through_toml() {
        for s in [
            "plain",
            "q\"uote",
            "back\\slash",
            "tab\tnew\nline",
            "\u{1}ctl",
        ] {
            let doc = format!("v = {}", quoted(s));
            let t: toml::Table = toml::from_str(&doc).unwrap();
            assert_eq!(t["v"].as_str(), Some(s));
        }
    }
}
