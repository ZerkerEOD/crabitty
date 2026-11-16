//! String caps and sanitising (spec 6.13 "Strings"). Complete (WP-0).
//!
//! Every string a peer sends is clipped to its cap and has control and
//! bidirectional-formatting characters removed before it is shown or
//! stored. Decoders refuse strings over their cap outright (a hostile peer
//! gains nothing from a long string); `sanitize` is for display.

/// Session names, profile names, channel and plugin names.
pub const NAME_MAX: usize = 64;
/// Titles (tab names, pane titles, card titles, program names).
pub const TITLE_MAX: usize = 1024;
/// Messages (errors, banners, confirmation texts).
pub const MESSAGE_MAX: usize = 4096;
/// The daemon's host label.
pub const HOST_LABEL_MAX: usize = 255;
/// A directory or file path sent as text.
pub const PATH_MAX: usize = 4096;
/// One `argv` element.
pub const ARG_MAX: usize = 4096;
/// Elements of an `argv`.
pub const ARGV_MAX: usize = 256;

/// `true` for characters a sanitised string never contains: C0 and C1
/// controls, DEL, and the Unicode bidirectional formatting characters
/// (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069).
#[must_use]
pub fn is_forbidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// `s` without forbidden characters, clipped to at most `max` bytes at a
/// character boundary.
#[must_use]
pub fn sanitize(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    for c in s.chars().filter(|c| !is_forbidden(*c)) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// `true` when `s` is within `max` bytes and has no forbidden character
/// (what a validator accepts unchanged).
#[must_use]
pub fn is_clean(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(is_forbidden)
}

/// A session name (spec 8.2): 1 to 64 characters of `[A-Za-z0-9._-]`, or
/// an adopted tmux session's `tmux:` followed by such a name (spec 11.1).
#[must_use]
pub fn is_session_name(s: &str) -> bool {
    let plain = |n: &str| {
        !n.is_empty()
            && n.len() <= NAME_MAX
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    match s.strip_prefix("tmux:") {
        Some(rest) => plain(rest),
        None => plain(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_removes_controls_and_bidi_and_clips() {
        assert_eq!(sanitize("a\x1b[31mb\u{202E}c\u{9b}d", 64), "a[31mbcd");
        assert_eq!(sanitize("héllo", 2), "h");
        assert_eq!(sanitize("héllo", 3), "hé");
        assert!(is_clean("plain", 5));
        assert!(!is_clean("plain", 4));
        assert!(!is_clean("a\u{2066}", 10));
    }

    #[test]
    fn session_names() {
        assert!(is_session_name("0"));
        assert!(is_session_name("deploy-1.x_y"));
        assert!(is_session_name("tmux:work"));
        assert!(!is_session_name(""));
        assert!(!is_session_name("tmux:"));
        assert!(!is_session_name("a b"));
        assert!(!is_session_name(&"a".repeat(65)));
    }
}
