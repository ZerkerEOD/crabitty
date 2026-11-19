//! What the shell hands to the Windows shell (daily-driver spec 14.2,
//! 3.7): which URIs `ShellExecuteExW` may open, which files it may open,
//! and the taskbar progress for a tab's progress. Pure code.
//!
//! The core's link policy decides first; these checks repeat the rules
//! that matter for safety at the last step before the system call, so a
//! bug elsewhere cannot make the shell run a program: only the `open` verb
//! (never `runas` or a program as the file), only `http`, `https` and
//! `mailto` URIs (spec 14.2), local files only for `reveal_path` (never
//! opened, only selected in Explorer) and the config file for `open_file`.
//! Nothing goes through `cmd`.
//!
//! Sources (Microsoft Learn, read 2026-11-16): "ShellExecuteExW",
//! "SHELLEXECUTEINFOW", "SHOpenFolderAndSelectItems",
//! "ITaskbarList3::SetProgressState" (`TBPF_NOPROGRESS` 0,
//! `TBPF_INDETERMINATE` 1, `TBPF_NORMAL` 2, `TBPF_ERROR` 4, `TBPF_PAUSED`
//! 8), "ITaskbarList3::SetProgressValue".

use std::path::Path;

use crabitty_core::chrome::TabProgress;

/// Longest URI handed to the shell (the core's link rule caps detected
/// URLs at 2048 bytes; OSC 8 targets are capped by vt-core).
pub(crate) const MAX_URI_BYTES: usize = 8192;

/// Whether `uri` may be opened with the `open` verb: an `http`, `https` or
/// `mailto` URI without control characters or spaces.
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
    let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    if web {
        return rest.starts_with("//") && rest.len() > 2;
    }
    scheme.eq_ignore_ascii_case("mailto") && !rest.is_empty()
}

/// Whether `path` may be revealed: absolute, and neither a UNC nor a
/// device path (`\\server\...`, `\\?\`, `\\.\`), so revealing never
/// reaches the network or a device.
pub(crate) fn reveal_allowed(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\") || s.starts_with("//") || s.chars().any(char::is_control) {
        return false;
    }
    // `C:\...` (std's `is_absolute` on Linux would reject it).
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Whether `path` may be opened in its handler (`open_config_file`): a
/// revealable path whose extension is `.toml`, so the handler is an
/// editor, never the file itself as a program.
pub(crate) fn open_file_allowed(path: &Path) -> bool {
    reveal_allowed(path)
        && path
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("toml"))
}

/// `TBPFLAG` values.
pub(crate) mod tbpf {
    pub(crate) const NOPROGRESS: i32 = 0;
    pub(crate) const INDETERMINATE: i32 = 1;
    pub(crate) const NORMAL: i32 = 2;
    pub(crate) const ERROR: i32 = 4;
    pub(crate) const PAUSED: i32 = 8;
}

/// The taskbar state and value (completed of 100) for a tab's progress.
pub(crate) fn taskbar_progress(p: Option<TabProgress>) -> (i32, Option<u64>) {
    match p {
        None => (tbpf::NOPROGRESS, None),
        Some(TabProgress::Indeterminate) => (tbpf::INDETERMINATE, None),
        Some(TabProgress::Normal(v)) => (tbpf::NORMAL, Some(u64::from(v.min(100)))),
        Some(TabProgress::Error(v)) => (tbpf::ERROR, Some(u64::from(v.min(100)))),
        Some(TabProgress::Paused(v)) => (tbpf::PAUSED, Some(u64::from(v.min(100)))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn only_web_and_mail_uris() {
        for ok in [
            "https://example.org/a?b=c#d",
            "HTTP://example.org",
            "mailto:someone@example.org",
        ] {
            assert!(uri_allowed(ok), "{ok}");
        }
        for bad in [
            "",
            "file:///C:/Windows/notepad.exe",
            "ms-settings:display",
            "javascript:alert(1)",
            "C:\\Windows\\System32\\calc.exe",
            "calc.exe",
            "https:",
            "https://",
            "https://a b",
            "https://a\nb",
            "mailto:",
            "search-ms:query=x",
        ] {
            assert!(!uri_allowed(bad), "{bad}");
        }
        assert!(!uri_allowed(&format!(
            "https://{}",
            "a".repeat(MAX_URI_BYTES)
        )));
    }

    #[test]
    fn local_paths_only() {
        assert!(reveal_allowed(&PathBuf::from(r"C:\Users\me\file.txt")));
        assert!(reveal_allowed(&PathBuf::from("D:/x")));
        for bad in [
            r"\\server\share\x",
            r"\\?\C:\x",
            r"\\.\pipe\x",
            "relative\\x",
            "C:",
            "",
        ] {
            assert!(!reveal_allowed(&PathBuf::from(bad)), "{bad}");
        }
        assert!(open_file_allowed(&PathBuf::from(
            r"C:\Users\me\AppData\Roaming\x\config.toml"
        )));
        assert!(open_file_allowed(&PathBuf::from(r"C:\x\CONFIG.TOML")));
        for bad in [
            r"C:\x\config.exe",
            r"C:\x\config.toml.bat",
            r"C:\x\config",
            r"\\s\x\config.toml",
        ] {
            assert!(!open_file_allowed(&PathBuf::from(bad)), "{bad}");
        }
    }

    #[test]
    fn progress_states() {
        assert_eq!(taskbar_progress(None), (tbpf::NOPROGRESS, None));
        assert_eq!(
            taskbar_progress(Some(TabProgress::Indeterminate)),
            (tbpf::INDETERMINATE, None)
        );
        assert_eq!(
            taskbar_progress(Some(TabProgress::Normal(50))),
            (tbpf::NORMAL, Some(50))
        );
        assert_eq!(
            taskbar_progress(Some(TabProgress::Error(250))),
            (tbpf::ERROR, Some(100))
        );
        assert_eq!(
            taskbar_progress(Some(TabProgress::Paused(3))),
            (tbpf::PAUSED, Some(3))
        );
    }
}
