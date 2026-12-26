//! Styles, widths, cutting and the short forms of times.

use crabitty_core::shown_time::ShownZone;
use crabitty_tui::encode::{OuterColor, OuterStyle, attr};
use crabitty_vt_core::unicode::graphemes;

/// Conflicts, an error, a failed run.
pub const RED: u8 = 1;
/// Staged, passed, working.
pub const GREEN: u8 = 2;
/// Changed, waiting for the person, running.
pub const YELLOW: u8 = 3;
/// Branch names, groups.
pub const BLUE: u8 = 4;
/// Behind.
pub const MAGENTA: u8 = 5;
/// Not pushed.
pub const CYAN: u8 = 6;

/// The default text.
pub const PLAIN: OuterStyle = OuterStyle::DEFAULT;
/// Secondary text, borders and bars.
pub const FAINT: OuterStyle = with(attr::FAINT);
/// What stands out.
pub const BOLD: OuterStyle = with(attr::BOLD);
/// The selection.
pub const CHOSEN: OuterStyle = with(attr::INVERSE);

const fn with(attrs: u8) -> OuterStyle {
    OuterStyle {
        attrs,
        ..OuterStyle::DEFAULT
    }
}

/// Text in one of the six colours (always beside a sign or a word).
#[must_use]
pub const fn hue(color: u8) -> OuterStyle {
    OuterStyle {
        fg: OuterColor::Index(color),
        ..OuterStyle::DEFAULT
    }
}

/// `style` with more attributes.
#[must_use]
pub const fn plus(style: OuterStyle, attrs: u8) -> OuterStyle {
    OuterStyle {
        attrs: style.attrs | attrs,
        ..style
    }
}

/// A piece of a line in one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// The text.
    pub text: String,
    /// Its style.
    pub style: OuterStyle,
}

/// A piece of a line.
#[must_use]
pub fn span(text: impl Into<String>, style: OuterStyle) -> Span {
    Span {
        text: text.into(),
        style,
    }
}

/// One line of the detail side, a list or a page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// Its pieces, left to right.
    pub spans: Vec<Span>,
    /// What a press or Enter on it chooses (an index the page knows).
    pub item: Option<usize>,
}

impl Line {
    /// A line of one piece.
    #[must_use]
    pub fn of(text: impl Into<String>, style: OuterStyle) -> Self {
        Self {
            spans: vec![span(text, style)],
            item: None,
        }
    }

    /// A line of several pieces.
    #[must_use]
    pub fn new(spans: Vec<Span>) -> Self {
        Self { spans, item: None }
    }

    /// The width in cells.
    #[must_use]
    pub fn width(&self) -> u16 {
        self.spans.iter().map(|s| width(&s.text)).sum()
    }
}

/// The width of `s` in cells, as the terminal counts it.
#[must_use]
pub fn width(s: &str) -> u16 {
    crabitty_tui::app::status::width(s)
}

/// `s` in at most `max` cells, cut in the middle with `…`.
#[must_use]
pub fn cut_middle(s: &str, max: u16) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let keep = max - 1;
    let (head, tail) = (keep - keep / 2, keep / 2);
    let parts: Vec<&str> = graphemes(s).collect();
    let mut out = String::new();
    let mut used = 0;
    for g in &parts {
        let w = width(g);
        if used + w > head {
            break;
        }
        used += w;
        out.push_str(g);
    }
    out.push('\u{2026}');
    let mut end: Vec<&str> = Vec::new();
    used = 0;
    for g in parts.iter().rev() {
        let w = width(g);
        if used + w > tail {
            break;
        }
        used += w;
        end.push(g);
    }
    out.extend(end.into_iter().rev());
    out
}

/// `s` in at most `max` cells, cut at the end with `…`.
#[must_use]
pub fn cut_end(s: &str, max: u16) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for g in graphemes(s) {
        let w = width(g);
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push_str(g);
    }
    out.push('\u{2026}');
    out
}

/// `s` in lines of at most `max` cells, broken at spaces where it can be.
#[must_use]
pub fn wrap(s: &str, max: u16) -> Vec<String> {
    let max = max.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split(' ').filter(|w| !w.is_empty()) {
        let gap = u16::from(!line.is_empty());
        if width(&line) + gap + width(word) <= max {
            if gap == 1 {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        // A word longer than a line (a path) is broken where it must be.
        for g in graphemes(word) {
            if width(&line) + width(g) > max && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line.push_str(g);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
/// A day in milliseconds.
pub const DAY: u64 = 24 * HOUR;

/// How long ago, in one short word: `now`, `4m`, `3h`, `5d`, `7w`, `2y`.
#[must_use]
pub fn age(now_ms: u64, at_ms: u64) -> String {
    let d = now_ms.saturating_sub(at_ms);
    match d {
        _ if d < MINUTE => "now".to_owned(),
        _ if d < HOUR => format!("{}m", d / MINUTE),
        _ if d < DAY => format!("{}h", d / HOUR),
        _ if d < 14 * DAY => format!("{}d", d / DAY),
        _ if d < 365 * DAY => format!("{}w", d / (7 * DAY)),
        _ => format!("{}y", d / (365 * DAY)),
    }
}

/// [`age`] in a sentence: `just now`, `4m ago`.
#[must_use]
pub fn ago(now_ms: u64, at_ms: u64) -> String {
    match age(now_ms, at_ms).as_str() {
        "now" => "just now".to_owned(),
        a => format!("{a} ago"),
    }
}

/// How long something took: `under 1m`, `12m`, `2h 5m`, `3d`.
#[must_use]
pub fn length(ms: u64) -> String {
    match ms {
        _ if ms < MINUTE => "under 1m".to_owned(),
        _ if ms < HOUR => format!("{}m", ms / MINUTE),
        _ if ms < DAY && ms % HOUR < MINUTE => format!("{}h", ms / HOUR),
        _ if ms < DAY => format!("{}h {}m", ms / HOUR, ms % HOUR / MINUTE),
        _ => format!("{}d", ms / DAY),
    }
}

/// The date and the time of day of a moment, apart (`2026-12-26`, `12:41`).
fn date_and_clock(zone: &ShownZone, ms: u64) -> (String, String) {
    let whole = zone.text_ms_or_unknown(ms);
    match whole.split_once(' ') {
        Some((d, c)) if d.contains('-') => (d.to_owned(), c.to_owned()),
        _ => (whole, String::new()),
    }
}

/// The date of a moment.
#[must_use]
pub fn date(zone: &ShownZone, ms: u64) -> String {
    date_and_clock(zone, ms).0
}

/// A moment as a person needs it: the time of day when it was today, else
/// the date and the time.
#[must_use]
pub fn moment(zone: &ShownZone, now_ms: u64, ms: u64) -> String {
    let (today, _) = date_and_clock(zone, now_ms);
    let (d, c) = date_and_clock(zone, ms);
    if d == today && !c.is_empty() {
        c
    } else {
        format!("{d} {c}").trim_end().to_owned()
    }
}

/// `1 repository`, `2 repositories`.
#[must_use]
pub fn count(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A sentence from another program made fit to show: one line, no control
/// or bidirectional characters, at most 300 characters, a full stop.
#[must_use]
pub fn sentence(s: &str) -> String {
    let one_line: String = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let mut out = crabitty_core::status_bar::clip(one_line.trim(), 300);
    if !out.is_empty() && !out.ends_with(['.', '!', '?', '\u{2026}']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a name that is wider than its column (it would
    /// push the branch out of line), or one that lost its end, where the
    /// difference between two names often is.
    #[test]
    fn names_are_cut_in_the_middle() {
        assert_eq!(cut_middle("short", 5), "short");
        assert_eq!(cut_middle("a-long-repository", 9), "a-lo\u{2026}tory");
        assert_eq!(cut_middle("abc", 1), "\u{2026}");
        assert_eq!(cut_middle("abc", 0), "");
        for max in 0..12 {
            let cut = cut_middle("\u{6f22}\u{5b57}\u{6f22}\u{5b57}\u{6f22}\u{5b57}", max);
            assert!(width(&cut) <= max, "{cut} in {max}");
        }
        assert_eq!(cut_end("abcdef", 4), "abc\u{2026}");
    }

    /// Broken, this shows ages that jump back or name the wrong unit.
    #[test]
    fn ages_are_short() {
        let now = 1_000 * DAY;
        for (back, want) in [
            (0, "now"),
            (4 * MINUTE, "4m"),
            (3 * HOUR, "3h"),
            (5 * DAY, "5d"),
            (50 * DAY, "7w"),
            (800 * DAY, "2y"),
        ] {
            assert_eq!(age(now, now - back), want);
        }
        // A clock that went backwards is not an age of centuries.
        assert_eq!(age(now, now + DAY), "now");
        assert_eq!(length(125 * MINUTE), "2h 5m");
    }

    /// Broken, this shows a long path running out of its side.
    #[test]
    fn long_text_is_wrapped() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("/a/very/long/path", 6), ["/a/ver", "y/long", "/path"]);
        assert!(wrap("", 10).is_empty());
    }

    /// Broken, this shows another program's text moving the cursor or
    /// turning the line around.
    #[test]
    fn text_from_elsewhere_is_cleaned() {
        assert_eq!(
            sentence("no\x1b[31m such\nsession\u{202e}"),
            "no[31m such session."
        );
        assert_eq!(sentence("  "), "");
    }
}
