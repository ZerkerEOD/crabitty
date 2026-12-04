//! What a drop on the window types (renderer spec 9.7): dragged text as it
//! is, dragged files as their paths quoted for a POSIX shell, separated by
//! spaces and followed by one, as other Mac terminals do. Pure code;
//! `mac::view` reads the pasteboard and the core pastes the result.

/// One path quoted for a POSIX shell (`'…'`, a `'` inside as `'\''`).
/// `None` for a path with a control character, which no shell line
/// carries safely.
pub(crate) fn quote_path(path: &str) -> Option<String> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return None;
    }
    Some(format!("'{}'", path.replace('\'', r"'\''")))
}

/// The text a drop of `paths` types; `None` when none can be typed.
pub(crate) fn paths_text(paths: &[String]) -> Option<String> {
    let quoted: Vec<String> = paths.iter().filter_map(|p| quote_path(p)).collect();
    if quoted.is_empty() {
        return None;
    }
    Some(format!("{} ", quoted.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_for_the_shell() {
        assert_eq!(quote_path("/a b/c").as_deref(), Some("'/a b/c'"));
        assert_eq!(quote_path("/it's").as_deref(), Some(r"'/it'\''s'"));
        assert_eq!(quote_path("/a\nb"), None);
        assert_eq!(quote_path(""), None);
        assert_eq!(
            paths_text(&["/x".into(), "/y z".into()]).as_deref(),
            Some("'/x' '/y z' ")
        );
        assert_eq!(paths_text(&["/a\u{1b}b".into()]), None);
        assert_eq!(paths_text(&[]), None);
    }
}
