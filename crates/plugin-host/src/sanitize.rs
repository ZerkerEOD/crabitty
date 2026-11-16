//! Plain text from plugins (spec 6.6): control and bidirectional-formatting
//! characters removed, cut to a limit in characters. Everything a plugin
//! shows goes through here before it reaches a request for the UI thread.

/// Characters that reorder or hide text (Unicode bidirectional formatting
/// and a few invisible controls that can disguise text).
fn is_bidi_or_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// One line: controls (newlines and tabs included) become spaces, bidi
/// and invisible characters are removed, at most `max` characters (an
/// ellipsis marks a cut).
pub fn line(s: &str, max: usize) -> String {
    cut(
        s.chars()
            .filter(|c| !is_bidi_or_invisible(*c))
            .map(|c| if c.is_control() { ' ' } else { c }),
        max,
    )
}

/// Several lines: like [`line`], but `\n` (and `\t`) survive; `\r\n`
/// becomes `\n`.
pub fn text(s: &str, max: usize) -> String {
    cut(
        s.chars()
            .filter(|c| !is_bidi_or_invisible(*c) && *c != '\r')
            .map(|c| {
                if c.is_control() && c != '\n' && c != '\t' {
                    ' '
                } else {
                    c
                }
            }),
        max,
    )
}

fn cut(chars: impl Iterator<Item = char>, max: usize) -> String {
    let mut out = String::new();
    for (n, c) in chars.enumerate() {
        if n + 1 > max {
            out.pop();
            out.push('\u{2026}');
            return out;
        }
        out.push(c);
    }
    out
}

/// An identifier the host checks (`status` item, panel, button, row, pick
/// item ids): 1..=`max` bytes, no control characters.
pub fn valid_id(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(|c| c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_and_cuts() {
        assert_eq!(line("a\u{202E}b\nc\u{7}", 10), "ab c ");
        assert_eq!(line("abcdef", 4), "abc\u{2026}");
        assert_eq!(line("abcd", 4), "abcd");
        assert_eq!(text("x\r\ny\u{1b}[31m", 100), "x\ny [31m");
        assert!(valid_id("ok", 4));
        assert!(!valid_id("", 4));
        assert!(!valid_id("a\nb", 4));
        assert!(!valid_id("abcde", 4));
    }
}
