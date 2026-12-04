//! What the shell hands to the system to open (renderer spec 9.8): links a
//! person clicked, a file to show in the Finder, the configuration file.
//! Pure code. The core has already asked the person where its settings say
//! so; these checks keep anything else from reaching `NSWorkspace`.

use std::path::Path;

/// The longest link handed over.
const MAX_URI_BYTES: usize = 8 * 1024;

/// Whether `uri` may be opened: `http` and `https` with a host part, or
/// `mailto` with an address, without control characters or spaces.
pub(crate) fn uri_allowed(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_URI_BYTES {
        return false;
    }
    if uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return rest.starts_with("//") && rest.len() > 2;
    }
    scheme.eq_ignore_ascii_case("mailto") && !rest.is_empty()
}

/// Whether `path` may be shown in the Finder: absolute, no control
/// characters.
pub(crate) fn reveal_allowed(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().chars().any(char::is_control)
}

/// Whether `path` may be opened in its handler: a path [`reveal_allowed`]
/// takes whose extension is `.toml`, so the handler is an editor and never
/// the file itself as a program.
pub(crate) fn open_file_allowed(path: &Path) -> bool {
    reveal_allowed(path)
        && path
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        assert!(uri_allowed("https://example.org/a?b=c"));
        assert!(uri_allowed("HTTP://example.org"));
        assert!(uri_allowed("mailto:someone@example.org"));
        assert!(!uri_allowed("https:"));
        assert!(!uri_allowed("https://"));
        assert!(!uri_allowed("file:///etc/passwd"));
        assert!(!uri_allowed("javascript:alert(1)"));
        assert!(!uri_allowed("x-apple.systempreferences:com.apple"));
        assert!(!uri_allowed("https://a b"));
        assert!(!uri_allowed("https://a\u{7}"));
        assert!(!uri_allowed(&format!("https://{}", "a".repeat(9000))));
    }

    /// Paths as macOS writes them: on Windows a path without a drive is
    /// not absolute, and this module is only used on macOS.
    #[cfg(unix)]
    #[test]
    fn files() {
        assert!(reveal_allowed(Path::new("/Users/a/x.txt")));
        assert!(!reveal_allowed(Path::new("x.txt")));
        assert!(!reveal_allowed(Path::new("/tmp/a\nb")));
        assert!(open_file_allowed(Path::new(
            "/Users/a/.config/x/config.toml"
        )));
        assert!(!open_file_allowed(Path::new("/Users/a/run.command")));
        assert!(!open_file_allowed(Path::new("config.toml")));
    }
}
