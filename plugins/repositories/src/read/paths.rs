//! Paths as the person writes them, as the disk has them, and as two of
//! them are compared: whole components, without regard to case on Windows
//! and macOS.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::text;

/// Whether paths of this system are compared without regard to case.
pub const FOLD: bool = cfg!(any(windows, target_os = "macos"));

/// This account's home folder, when the system says it.
#[must_use]
pub fn home() -> Option<PathBuf> {
    crabitty_tui::app::status::home_folder()
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

/// `path` without `.` and with `..` taken back, from its text alone.
#[must_use]
pub fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// A path as a setting holds it: absolute, or `~` and `~/…` for the home
/// folder. `None` for anything else (a relative path, another account's
/// home, control characters, more than 4096 bytes).
#[must_use]
pub fn expand(written: &str, home: Option<&Path>) -> Option<PathBuf> {
    let w = written.trim();
    if w.is_empty() || w.len() > text::PATH || w.chars().any(char::is_control) {
        return None;
    }
    let path = if w == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = w
        .strip_prefix("~/")
        .or_else(|| w.strip_prefix("~\\").filter(|_| cfg!(windows)))
    {
        // Joined piece by piece: a rest that is itself absolute must not
        // replace the home folder.
        let mut p = home?.to_path_buf();
        for c in Path::new(rest).components() {
            match c {
                Component::Normal(n) => p.push(n),
                Component::ParentDir => {
                    p.pop();
                }
                _ => {}
            }
        }
        p
    } else {
        PathBuf::from(w)
    };
    path.is_absolute().then(|| tidy(&path))
}

/// The form in which two paths are compared: `path` itself, or on systems
/// that do not tell `A` from `a` its lower-case text. Windows' long form
/// (`\\?\C:\…`) compares equal to the plain one.
#[must_use]
pub fn key(path: &Path) -> PathBuf {
    key_on(path, FOLD, cfg!(windows))
}

fn key_on(path: &Path, fold: bool, windows: bool) -> PathBuf {
    if !fold {
        return path.to_path_buf();
    }
    let mut s = path.to_string_lossy().to_lowercase();
    if windows {
        s = s.replace('/', "\\");
        if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
            s = format!(r"\\{rest}");
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_owned();
        }
    }
    PathBuf::from(s)
}

/// The key of the folder `path` really is, every link on the way followed;
/// the key of `path` as written when that cannot be told.
#[must_use]
pub fn real_key(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(p) => key(&p),
        Err(_) => key(path),
    }
}

/// Whether `path` is `above` or lies below it, by whole components.
#[must_use]
pub fn is_under(path: &Path, above: &Path) -> bool {
    key(path).starts_with(key(above))
}

/// `path` as text for the screen: the home folder as `~`, cleaned.
#[must_use]
pub fn shown(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home
        && let Ok(rest) = path.strip_prefix(h)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            text::clean(
                &format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
                text::PATH,
            )
        };
    }
    text::clean(&path.to_string_lossy(), text::PATH)
}

/// The last component of `path` as text for the screen; the whole path
/// when it has none.
#[must_use]
pub fn name(path: &Path) -> String {
    match path.file_name() {
        Some(n) => text::clean(&n.to_string_lossy(), text::NAME),
        None => text::clean(&path.to_string_lossy(), text::NAME),
    }
}

/// Whether two names of files are the same on this system.
#[must_use]
pub fn same_name(a: &OsStr, b: &str) -> bool {
    if FOLD {
        a.to_string_lossy().to_lowercase() == b.to_lowercase()
    } else {
        a == OsStr::new(b)
    }
}

/// The absolute folders of a `PATH` value. A relative entry is left out:
/// it would name a program in whatever folder the screen was started in.
#[must_use]
pub fn search_folders(path: Option<&OsStr>) -> Vec<PathBuf> {
    path.map(|p| {
        std::env::split_paths(p)
            .filter(|d| d.is_absolute())
            .take(512)
            .collect()
    })
    .unwrap_or_default()
}

/// Whether `file` is a program this account may start (on Windows: a
/// regular file).
#[must_use]
pub fn is_program(file: &Path) -> bool {
    let Ok(m) = std::fs::metadata(file) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        m.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path of this system for a path written with `/`.
    fn abs(p: &str) -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        p.split('/')
            .filter(|c| !c.is_empty())
            .fold(PathBuf::from(root), |acc, c| acc.join(c))
    }

    // Broken, `~` in the setting would name a folder called `~`, or a
    // relative path would be read from wherever the screen was started.
    #[test]
    fn settings_paths_are_made_absolute() {
        let h = abs("home/dana");
        let home = Some(h.as_path());
        assert_eq!(expand("~", home), Some(h.clone()));
        assert_eq!(expand("~/code/./x/../y/", home), Some(h.join("code/y")));
        assert_eq!(expand("~//etc", home), Some(h.join("etc")));
        assert_eq!(expand("~", None), None);
        for bad in ["", "code", "./x", "~other/x", "/a\u{0}b", "/a\nb"] {
            assert_eq!(expand(bad, home), None, "{bad:?}");
        }
        let full = abs("srv/a");
        let written = format!("{}/../b/.", full.display());
        assert_eq!(expand(&written, home), Some(abs("srv/b")));
        // `..` never climbs over the root.
        let up = format!("{}/../../../../x", full.display());
        assert_eq!(expand(&up, home), Some(abs("x")));
        assert_eq!(expand(&format!("/{}", "a".repeat(5000)), home), None);
    }

    // Broken, `/a/bc` would count as below `/a/b`, and a run would be
    // shown on the wrong repository.
    #[test]
    fn below_means_whole_components() {
        assert!(is_under(&abs("a/b/c"), &abs("a/b")));
        assert!(is_under(&abs("a/b"), &abs("a/b")));
        assert!(!is_under(&abs("a/bc"), &abs("a/b")));
        assert!(!is_under(&abs("a"), &abs("a/b")));
    }

    // Broken, one folder would show twice on Windows and macOS, or two
    // folders of Linux that differ in case would be taken for one.
    #[test]
    fn case_counts_only_where_the_system_says_so() {
        let (a, b) = (Path::new("/Code/App"), Path::new("/code/app"));
        assert_ne!(key_on(a, false, false), key_on(b, false, false));
        assert_eq!(key_on(a, true, false), key_on(b, true, false));
        assert_eq!(
            key_on(Path::new(r"\\?\C:\Code"), true, true),
            key_on(Path::new("c:/code"), true, true)
        );
        assert_eq!(
            key_on(Path::new(r"\\?\UNC\Srv\Share"), true, true),
            key_on(Path::new(r"\\srv\share"), true, true)
        );
        assert_eq!(same_name(OsStr::new("Target"), "target"), FOLD);
    }

    // Broken, the first column would show the whole home path, or a
    // folder name could carry control characters to the terminal.
    #[test]
    fn paths_are_shown_short_and_clean() {
        let h = abs("home/dana");
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(shown(&h, Some(&h)), "~");
        assert_eq!(shown(&h.join("code"), Some(&h)), format!("~{sep}code"));
        assert_eq!(name(&h.join("a\u{202e}b")), "ab");
        assert!(!name(&abs("")).is_empty());
    }

    // Broken, a program called `git` or `gh` in the folder the screen was
    // started in could be run.
    #[test]
    fn relative_path_entries_are_left_out() {
        let list = std::env::join_paths([PathBuf::from("."), abs("bin"), PathBuf::from("x")]);
        assert_eq!(
            search_folders(Some(&list.expect("a PATH value"))),
            [abs("bin")]
        );
        assert!(search_folders(None).is_empty());
    }
}
