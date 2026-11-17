//! Text handling for every target format. The rendered text of a delivery
//! carries untrusted fields (pane titles, working directories, OSC
//! notifications, output excerpts: remote-sessions spec 12.1); the core
//! has already sanitised them, and this module does it again and then
//! escapes for the one format a service parses:
//!
//! - JSON strings: `serde_json` writes every string.
//! - Plain text shown by apps that turn URLs into links (ntfy, Gotify,
//!   Pushover): [`plain`] breaks every `scheme://` so no link is formed.
//! - Markdown-like chat formats (Discord, Slack): the text goes into a
//!   code block ([`discord_code_block`], [`slack_code_block`]), where the
//!   services render neither markup, mentions nor links; what could close
//!   the block is replaced.
//! - HTML (Telegram's HTML style, Matrix's `formatted_body`):
//!   [`html_pre`] escapes `& < > " '` inside `<pre>`.
//! - URL parts: [`percent_encode`] and [`form_urlencode`].

/// Bidirectional controls (Unicode TR #9): removed, so a title cannot
/// reorder what follows it.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Untrusted text made safe to place in any format before escaping:
/// control characters (C0, DEL, C1) and bidi controls removed, `\t`
/// becomes a space, line ends become `\n`; at most `max_chars` characters
/// (an ellipsis marks a cut).
pub fn clean(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 4));
    let mut n = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let c = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue;
                }
                '\n'
            }
            '\t' => ' ',
            '\n' => '\n',
            c if c.is_control() || is_bidi_control(c) => continue,
            c => c,
        };
        if n == max_chars {
            out.pop();
            out.push('…');
            break;
        }
        out.push(c);
        n += 1;
    }
    out
}

/// One line of untrusted text (a title, a subject): [`clean`] with line
/// ends folded into spaces.
pub fn one_line(s: &str, max_chars: usize) -> String {
    clean(s, max_chars)
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first non-empty line of a rendered text: the notification's title.
pub fn title_of(text: &str, max_chars: usize) -> String {
    let t = clean(text, 4096);
    let line = t.split('\n').map(str::trim).find(|l| !l.is_empty());
    one_line(line.unwrap_or(""), max_chars)
}

/// Breaks every `scheme://` with a zero-width space after the colon, so
/// apps that turn URLs in plain text into links form none (threat model,
/// "notification spoofing": templates never render untrusted text as
/// links). The text still reads the same.
pub fn defang_links(s: &str) -> String {
    s.replace("://", ":\u{200B}//")
}

/// Plain text for apps that show it unformatted but link URLs: [`clean`]
/// and [`defang_links`], at most `max_chars` characters after both.
pub fn plain(s: &str, max_chars: usize) -> String {
    clean(&defang_links(&clean(s, s.len())), max_chars)
}

/// HTML text: `& < > " '` escaped.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Untrusted text as one HTML `<pre>` element: [`clean`]ed, escaped, so
/// no tag, entity or link of the text is interpreted.
pub fn html_pre(s: &str, max_chars: usize) -> String {
    format!("<pre>{}</pre>", html_escape(&clean(s, max_chars)))
}

/// The grave accent that would end a Markdown code span or fence,
/// replaced by U+02CB (modifier letter grave accent), which looks alike.
fn no_backticks(s: &str) -> String {
    s.replace('`', "\u{02CB}")
}

/// Discord: the text as a fenced code block (no Markdown, mentions or
/// links are rendered inside one), at most `max_chars` characters in all.
pub fn discord_code_block(s: &str, max_chars: usize) -> String {
    let inner = max_chars.saturating_sub(8);
    format!("```\n{}\n```", no_backticks(&clean(s, inner)))
}

/// Slack `mrkdwn`: `& < >` escaped as Slack's formatting reference
/// requires (`<...>` is its link and mention syntax), inside a
/// preformatted block.
pub fn slack_code_block(s: &str, max_chars: usize) -> String {
    let inner = max_chars.saturating_sub(8);
    let escaped = no_backticks(&clean(s, inner))
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("```\n{escaped}\n```")
}

/// RFC 3986 percent-encoding of everything but the unreserved characters
/// (`A-Z a-z 0-9 - . _ ~`): safe in a path segment or a query value.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// An `application/x-www-form-urlencoded` body (WHATWG URL standard,
/// "application/x-www-form-urlencoded serializing"): space as `+`, every
/// other byte outside `A-Z a-z 0-9 * - . _` percent-encoded.
pub fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b' ' => out.push('+'),
                b if b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_') => {
                    out.push(char::from(b));
                }
                b => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Answers from services are untrusted too: one line, printable, at most
/// 200 characters, for an error message.
pub fn reason(s: &str) -> String {
    one_line(s, 200)
}

/// Lower-case hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_removes_controls_and_bidi_and_clips() {
        assert_eq!(
            clean("a\x1b[31mb\u{202E}c\r\nd\te\x07", 100),
            "a[31mbc\nd e"
        );
        assert_eq!(clean("abcdef", 3), "ab…");
        assert_eq!(clean("abc", 3), "abc");
        assert_eq!(clean("\u{9b}x\u{85}", 10), "x");
    }

    #[test]
    fn one_line_and_title() {
        assert_eq!(one_line(" a \n\n b ", 10), "a b");
        assert_eq!(title_of("\n  first \nsecond", 50), "first");
        assert_eq!(title_of("", 50), "");
    }

    #[test]
    fn links_are_broken() {
        let t = plain("see https://evil.example/x and ftp://y", 100);
        assert!(!t.contains("://"));
        assert!(t.contains("https:\u{200B}//evil.example/x"));
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            html_pre("<a href=\"x\">&'</a>", 100),
            "<pre>&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;</pre>"
        );
    }

    #[test]
    fn code_blocks_cannot_be_closed() {
        let d = discord_code_block("```\n@everyone [x](https://e)", 2000);
        assert!(d.starts_with("```\n") && d.ends_with("\n```"));
        assert_eq!(d.matches("```").count(), 2);
        let s = slack_code_block("<!channel> <https://e|x> & ```", 2000);
        assert!(!s.contains("<!channel>"));
        assert!(s.contains("&lt;!channel&gt;") && s.contains("&amp;"));
        assert_eq!(s.matches("```").count(), 2);
        assert!(discord_code_block(&"x".repeat(5000), 2000).chars().count() <= 2000);
    }

    #[test]
    fn encodings() {
        assert_eq!(percent_encode("!room:example.org"), "%21room%3Aexample.org");
        assert_eq!(form_urlencode(&[("a b", "c&d=é")]), "a+b=c%26d%3D%C3%A9");
        assert_eq!(hex(&[0, 0xab]), "00ab");
    }
}
