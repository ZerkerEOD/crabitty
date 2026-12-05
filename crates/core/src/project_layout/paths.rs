//! Path rules for a project's layout file that need no file system: which
//! folder is inside the home folder, how a path is shown in the bar, and
//! which program name may be looked up on `PATH`. Written for both kinds
//! of path and tested on every system: `windows` says which rules apply.
//!
//! Windows paths: a drive (`C:\…`, either case) or a share
//! (`\\server\share\…`), in the plain or the long form the system gives
//! back from a canonical path (`\\?\C:\…`, `\\?\UNC\server\share\…`), with
//! either slash. Names are compared without regard to case, as NTFS does
//! for the names a person types. A relative path, a path on a drive
//! without its root (`C:folder`), a device path (`\\.\…`) and any `..` are
//! refused: a canonical path has none of them.

/// A path taken apart for comparison: its root and its folders, each as
/// written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Split {
    /// `/`, a drive (`C:`, upper case) or a share (`\\server\share`).
    root: String,
    /// The folders and the last name, as written.
    parts: Vec<String>,
    /// The rules the path was read with.
    windows: bool,
}

impl Split {
    /// How a name is compared: as it is, or in lower case on Windows.
    fn key(&self, part: &str) -> String {
        if self.windows {
            part.to_lowercase()
        } else {
            part.to_owned()
        }
    }

    fn same_root(&self, other: &Self) -> bool {
        self.key(&self.root) == other.key(&other.root)
    }

    /// Whether `self` starts with every folder of `prefix`.
    fn starts_with(&self, prefix: &Self) -> bool {
        self.same_root(prefix)
            && prefix.parts.len() <= self.parts.len()
            && prefix
                .parts
                .iter()
                .zip(&self.parts)
                .all(|(a, b)| self.key(a) == self.key(b))
    }

    /// The folders past `prefix`'s, as written.
    fn rest(&self, prefix: &Self) -> &[String] {
        &self.parts[prefix.parts.len().min(self.parts.len())..]
    }

    /// Whether the path has no folder below its root.
    pub(crate) fn is_root(&self) -> bool {
        self.parts.is_empty()
    }
}

/// `path` without the long-form prefix of a canonical Windows path:
/// `\\?\C:\x` is `C:\x`, `\\?\UNC\s\x` is `\\s\x`. Slashes are made
/// backslashes. Other paths are given back as they are.
pub(crate) fn plain(path: &str, windows: bool) -> String {
    if !windows {
        return path.to_owned();
    }
    let path = path.replace('/', "\\");
    if let Some(rest) = strip_prefix_ignore_case(&path, "\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
        rest.to_owned()
    } else {
        path
    }
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// `path` taken apart by the rules of `windows`; `None` for a path those
/// rules refuse (see the module's text).
pub(crate) fn split(path: &str, windows: bool) -> Option<Split> {
    let (root, rest) = if windows {
        let path = plain(path, true);
        if path.starts_with("\\\\.\\") || path.starts_with("\\\\?\\") {
            return None;
        }
        if let Some(share) = path.strip_prefix("\\\\") {
            let mut it = share.splitn(3, '\\');
            let server = it.next().filter(|s| !s.is_empty())?;
            let name = it.next().filter(|s| !s.is_empty())?;
            let rest = it.next().unwrap_or("").to_owned();
            (format!("\\\\{server}\\{name}"), rest)
        } else {
            let b = path.as_bytes();
            if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
                return None;
            }
            let drive = format!("{}:", char::from(b[0].to_ascii_uppercase()));
            (drive, path[3..].to_owned())
        }
    } else {
        let rest = path.strip_prefix('/')?;
        ("/".to_owned(), rest.to_owned())
    };
    let sep = if windows { '\\' } else { '/' };
    let mut parts = Vec::new();
    for part in rest.split(sep) {
        match part {
            "" | "." => {}
            ".." => return None,
            p => parts.push(p.to_owned()),
        }
    }
    Some(Split {
        root,
        parts,
        windows,
    })
}

/// Whether `path` is inside `home`, below it and not `home` itself.
/// `false` when either is refused by [`split`].
pub(crate) fn inside(path: &str, home: &str, windows: bool) -> bool {
    match (split(path, windows), split(home, windows)) {
        (Some(p), Some(h)) => p.parts.len() > h.parts.len() && p.starts_with(&h),
        _ => false,
    }
}

/// `path` for the bar before it is cleaned and shortened: relative to
/// `home` as `~/…` (`~\…` on Windows) when inside it or equal to it, else
/// the path in its plain form ([`plain`]).
pub(crate) fn shown(path: &str, home: &str, windows: bool) -> String {
    let sep = if windows { "\\" } else { "/" };
    if let (Some(p), Some(h)) = (split(path, windows), split(home, windows))
        && p.starts_with(&h)
    {
        return format!("~{sep}{}", p.rest(&h).join(sep));
    }
    plain(path, windows)
}

/// A Windows path in its plain form ([`plain`]) for a sentence: as it is
/// when every character is plain, the backslash included (on Windows it
/// separates folders and escapes nothing, so doubling it would show
/// another path than the file's); in double quotes when it holds a space,
/// `'`, `(` or `)`, so that it can be copied into a command whole (a
/// Windows name cannot hold `"`, so the quotes cannot be read as part of
/// it); escaped and quoted ([`crabitty_config::layout::quoted`]) when it
/// holds a `"` or a character that is never shown raw.
pub(crate) fn windows_sentence(path: &str) -> String {
    use crabitty_config::layout::{is_never_raw, quoted};
    if path.is_empty() || path.chars().any(|c| c == '"' || is_never_raw(c)) {
        return quoted(path);
    }
    if path.chars().any(|c| matches!(c, ' ' | '\'' | '(' | ')')) {
        format!("\"{path}\"")
    } else {
        path.to_owned()
    }
}

/// Whether `name` may be looked up on `PATH` for a trust summary: not
/// empty, no NUL, and no folder in it (no slash; on Windows no backslash
/// and no drive colon either).
pub(crate) fn program_name_ok(name: &str, windows: bool) -> bool {
    !name.is_empty()
        && !name.contains('\0')
        && !name.contains('/')
        && !(windows && (name.contains('\\') || name.contains(':')))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Broken: a drive letter, a share or a long-form prefix read wrongly,
    // or a relative, drive-relative, device or `..` path accepted, would
    // fail.
    #[test]
    fn windows_paths_are_taken_apart_in_every_form_the_system_gives() {
        let a = split(r"C:\Users\Dana\src", true).unwrap();
        assert_eq!(a.root, "C:");
        assert_eq!(a.parts, ["Users", "Dana", "src"]);
        assert_eq!(split(r"\\?\c:\Users\Dana\src", true).unwrap(), a);
        assert_eq!(split("c:/Users/Dana/src/", true).unwrap(), a);
        let unc = split(r"\\?\UNC\files\home\dana", true).unwrap();
        assert_eq!(unc.root, r"\\files\home");
        assert_eq!(unc.parts, ["dana"]);
        assert_eq!(split(r"\\files\home\dana", true).unwrap(), unc);
        assert!(split(r"C:\", true).unwrap().is_root());
        for bad in [
            r"Users\Dana",
            r"C:Users",
            r"\\.\pipe\x",
            r"C:\Users\..\Admin",
            r"\\server",
            r"\\server\",
            "",
        ] {
            assert_eq!(split(bad, true), None, "{bad}");
        }
    }

    // Broken: a Windows folder compared with regard to case, a Unix folder
    // compared without it, the home folder itself counted as inside, or a
    // folder of another drive counted as inside, would fail.
    #[test]
    fn inside_the_home_folder_follows_each_systems_rules() {
        let home = r"\\?\C:\Users\Dana";
        assert!(inside(r"\\?\C:\Users\Dana\src\app", home, true));
        assert!(inside(r"c:\users\dana\SRC", home, true));
        assert!(inside(r"C:/Users/Dana/src", r"C:\Users\Dana\", true));
        assert!(!inside(r"C:\Users\Dana", home, true));
        assert!(!inside(r"C:\Users\Dana2\src", home, true));
        assert!(!inside(r"D:\Users\Dana\src", home, true));
        assert!(!inside(r"C:\Users", home, true));
        assert!(!inside(r"src\app", home, true));
        assert!(inside(
            r"\\?\UNC\files\home\dana\src",
            r"\\FILES\Home\Dana",
            true
        ));
        // Unix: case matters, and a backslash is part of a name.
        assert!(inside("/home/dana/src", "/home/dana", false));
        assert!(!inside("/home/Dana/src", "/home/dana", false));
        assert!(!inside("/home/dana", "/home/dana", false));
        assert!(!inside("/home/dana2/src", "/home/dana", false));
        assert!(!inside(r"C:\Users\Dana\src", r"C:\Users\Dana", false));
    }

    // Broken: a Windows path shown with its long-form prefix, with slashes
    // instead of backslashes, or with the home folder's case instead of
    // the file's own, would fail; so would a Unix path shown differently
    // from before.
    #[test]
    fn the_bar_shows_a_windows_path_in_its_plain_form() {
        let home = r"\\?\C:\Users\Dana";
        assert_eq!(
            shown(
                r"\\?\C:\Users\Dana\Src\App\.x\layout.toml",
                r"\\?\c:\users\dana",
                true
            ),
            r"~\Src\App\.x\layout.toml"
        );
        assert_eq!(shown(r"\\?\C:\Users\Dana", home, true), r"~\");
        assert_eq!(
            shown(r"\\?\D:\work\.x\layout.toml", home, true),
            r"D:\work\.x\layout.toml"
        );
        assert_eq!(
            shown(r"\\?\UNC\files\share\a.toml", home, true),
            r"\\files\share\a.toml"
        );
        assert_eq!(
            shown("/home/dana/src/.x/layout.toml", "/home/dana", false),
            "~/src/.x/layout.toml"
        );
        assert_eq!(
            shown("/srv/x/layout.toml", "/home/dana", false),
            "/srv/x/layout.toml"
        );
    }

    // Broken: a Windows path in a sentence with its backslashes doubled,
    // a path with a space not quoted, or a control character shown raw,
    // would fail.
    #[test]
    fn a_windows_path_in_a_sentence_keeps_its_backslashes() {
        assert_eq!(
            windows_sentence(r"C:\Users\Dana\work\.x\layout.toml"),
            r"C:\Users\Dana\work\.x\layout.toml"
        );
        assert_eq!(
            windows_sentence(r"\\files\share\a.toml"),
            r"\\files\share\a.toml"
        );
        assert_eq!(
            windows_sentence(r"C:\Users\Dana Smith\x (1)\layout.toml"),
            r#""C:\Users\Dana Smith\x (1)\layout.toml""#
        );
        assert_eq!(windows_sentence("C:\\a\u{1b}b"), r#""C:\\a\u{1b}b""#);
        assert_eq!(windows_sentence(""), r#""""#);
    }

    // Broken: a name with a folder in it (either slash, or a drive on
    // Windows) looked up on PATH, or a plain name refused, would fail.
    #[test]
    fn only_a_bare_program_name_is_looked_up() {
        assert!(program_name_ok("just", true));
        assert!(program_name_ok("just", false));
        assert!(program_name_ok("cargo.exe", true));
        for bad in ["", "a/b", "a\0b"] {
            assert!(!program_name_ok(bad, true), "{bad:?}");
            assert!(!program_name_ok(bad, false), "{bad:?}");
        }
        assert!(!program_name_ok(r"bin\just", true));
        assert!(!program_name_ok("C:just", true));
        assert!(program_name_ok(r"odd\name", false));
    }
}
