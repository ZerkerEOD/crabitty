//! Agent-produced text is untrusted (remote-sessions spec 17; threat model):
//! transcripts, tool names, file paths and permission prompts come from a
//! program and from whatever the program read. Everything shown to a user
//! or written to an event passes through here first: control characters
//! (C0 except newline and tab, DEL, C1) and bidirectional-formatting
//! characters are removed, and the text is cut to a byte limit on a
//! character boundary. Nothing here renders markup; the receivers show
//! plain text only.

/// The marker appended to text that was cut.
pub const ELLIPSIS: char = '\u{2026}';

/// Whether `c` is removed from displayed text: C0 controls (newline and
/// tab are handled by the callers), DEL, C1 controls, and the
/// bidirectional formatting and isolate characters (Unicode UAX #9: LRM,
/// RLM, ALM, LRE to RLO, LRI to PDI) that could reorder what a reader sees.
pub fn is_hidden(c: char) -> bool {
    matches!(c,
        '\u{0}'..='\u{8}'
        | '\u{b}'..='\u{1f}'
        | '\u{7f}'..='\u{9f}'
        | '\u{61c}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}'
        | '\u{feff}')
}

fn clip_into(out: &mut String, max: usize) {
    if out.len() > max {
        // Leave room for the marker (3 bytes in UTF-8).
        let mut cut = max.saturating_sub(ELLIPSIS.len_utf8());
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push(ELLIPSIS);
    }
}

/// Multi-line text (newlines and tabs kept, `\r\n` and lone `\r` become
/// `\n`), at most `max` bytes.
pub fn text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if out.len() > max {
            break;
        }
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if is_hidden(c) => {}
            c => out.push(c),
        }
    }
    clip_into(&mut out, max);
    out
}

/// One line: whitespace controls become spaces, runs of spaces collapse, at most `max` bytes, trimmed.
pub fn line(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    let mut last_space = false;
    for c in s.chars() {
        if out.len() > max {
            break;
        }
        match c {
            '\r' | '\n' | '\t' => {
                if !last_space {
                    out.push(' ');
                    last_space = true;
                }
            }
            c if is_hidden(c) => {}
            ' ' if last_space => {}
            c => {
                last_space = c == ' ';
                out.push(c);
            }
        }
    }
    let trimmed = out.trim();
    let mut out = trimmed.to_owned();
    clip_into(&mut out, max);
    out
}

/// Whether `s` is an identifier an agent may use for its session: 1 to
/// 128 bytes of ASCII letters, digits, `-` and `_` (Claude Code and Codex
/// use UUIDs). Anything else is refused, so an id never carries a path,
/// markup or a control sequence.
pub fn valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `p` may be handed to the broker as a file path an agent named:
/// absolute (`/` or a Windows drive), at most 4096 bytes, no control or
/// hidden characters, no `.` or `..` components. The broker still checks
/// the grant after canonicalising; this keeps obviously hostile strings
/// out of every call and every log line.
pub fn valid_agent_path(p: &str) -> bool {
    if p.is_empty() || p.len() > 4096 || p.chars().any(|c| is_hidden(c) || c == '\n' || c == '\t')
    {
        return false;
    }
    let bytes = p.as_bytes();
    let absolute = p.starts_with('/')
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'));
    absolute && !p.split(['/', '\\']).any(|c| c == "." || c == "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_bidi_are_removed() {
        let s = "a\u{1b}[31mb\u{7}c\u{202e}d\u{2066}e\u{9b}f\u{0}g";
        assert_eq!(text(s, 100), "a[31mbcdefg");
        assert_eq!(line("x\r\ny\tz\n\nw", 100), "x y z w");
        assert_eq!(text("x\r\ny\rz", 100), "x\ny\nz");
    }

    #[test]
    fn cut_on_char_boundaries_with_a_marker() {
        let s = "\u{e9}".repeat(100);
        let t = text(&s, 11);
        assert!(t.len() <= 11, "{}", t.len());
        assert!(t.ends_with(ELLIPSIS));
        assert_eq!(text("short", 11), "short");
        assert_eq!(line(&"x".repeat(50), 10).chars().count(), 8);
        // Exactly at the limit: unchanged.
        assert_eq!(text("abcde", 5), "abcde");
    }

    #[test]
    fn session_ids_and_paths() {
        assert!(valid_session_id("0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f"));
        for bad in ["", "a/b", "a b", "..", "x\u{1b}", &"a".repeat(129)] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
        assert!(valid_agent_path("/home/u/.claude/projects/-x/1.jsonl"));
        assert!(valid_agent_path("C:\\Users\\u\\.claude\\x.jsonl"));
        for bad in [
            "",
            "relative/x",
            "/a/../b",
            "/a/./b",
            "/a\nb",
            "/a\u{202e}b",
        ] {
            assert!(!valid_agent_path(bad), "{bad:?}");
        }
    }
}
