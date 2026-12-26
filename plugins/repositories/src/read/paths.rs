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

/// The folder `path` really is: every link on the way followed, and on
/// macOS each name spelled as the disk has it. `None` when it is not
/// there. Asks the disk.
#[must_use]
pub fn real(path: &Path) -> Option<PathBuf> {
    let p = std::fs::canonicalize(path).ok()?;
    #[cfg(target_os = "macos")]
    let p = as_stored(&p);
    // Windows answers in its long form, which nobody writes.
    #[cfg(windows)]
    let p = match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with(r"UNC\") => PathBuf::from(rest),
        _ => p,
    };
    Some(p)
}

/// [`key`] of the folder `path` [`real`]ly is; of `path` as written when
/// that cannot be told.
#[must_use]
pub fn real_key(path: &Path) -> PathBuf {
    real(path).map_or_else(|| key(path), |p| key(&p))
}

/// A folder that another program named, spelled as the disk has it.
///
/// Only macOS needs this, and only for names beyond ASCII: its file
/// systems take a letter with an accent as one character or as a letter
/// and a mark for the same name, and a shell reports the folder as it was
/// typed. There is no table of the two forms in this workspace, so the
/// disk is asked. A folder that is gone keeps its spelling.
#[must_use]
pub fn as_named(path: &Path) -> PathBuf {
    if !cfg!(target_os = "macos") || path.as_os_str().is_ascii() {
        return path.to_path_buf();
    }
    real(path).unwrap_or_else(|| path.to_path_buf())
}

/// `path` with every name beyond ASCII replaced by the one its folder
/// lists for the same file: the file's number on the disk tells, whatever
/// the spelling.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn as_stored(path: &Path) -> PathBuf {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    /// Most entries of one folder looked at.
    const MOST: usize = 50_000;
    let mut out = PathBuf::new();
    for c in path.components() {
        let name = c.as_os_str();
        let listed = (!name.is_ascii())
            .then(|| std::fs::symlink_metadata(out.join(name)).ok())
            .flatten()
            .and_then(|m| {
                std::fs::read_dir(&out)
                    .ok()?
                    .take(MOST)
                    .filter_map(Result::ok)
                    .find(|e| e.ino() == m.ino() && !e.file_name().is_ascii())
                    .map(|e| e.file_name())
            });
        out.push(listed.as_deref().unwrap_or(name));
    }
    out
}

/// The two ways to each location: as the person wrote it, and the folder
/// it really is. Links below a location are not followed, so a folder in
/// it is reached both ways with the same rest, and one rule compares them
/// all: [`Places::key`]. No file system access but in [`Places::look`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Places {
    /// Keys, as written and real, where they differ; the longest first.
    ways: Vec<(PathBuf, PathBuf)>,
}

impl Places {
    /// Asks the disk what each of these locations is.
    #[must_use]
    pub fn look(locations: &[PathBuf]) -> Self {
        Self::of(locations.iter().map(|l| (key(l), real_key(l))))
    }

    /// From the keys as written and real.
    #[must_use]
    pub fn of(ways: impl Iterator<Item = (PathBuf, PathBuf)>) -> Self {
        let mut ways: Vec<_> = ways.filter(|(w, r)| w != r).collect();
        ways.sort_by_key(|(w, _)| std::cmp::Reverse(w.components().count()));
        Self { ways }
    }

    /// These and more ways, as written and real, where this does not know
    /// them yet.
    #[must_use]
    pub fn with(&self, more: impl Iterator<Item = (PathBuf, PathBuf)>) -> Self {
        let new: Vec<_> = more.filter(|(w, r)| self.key(w) != *r).collect();
        Self::of(new.into_iter().chain(self.ways.iter().cloned()))
    }

    /// The form in which folders are compared: one for both ways to it.
    #[must_use]
    pub fn key(&self, path: &Path) -> PathBuf {
        let k = key(path);
        for (written, real) in &self.ways {
            if let Ok(rest) = k.strip_prefix(written) {
                return if rest.as_os_str().is_empty() {
                    real.clone()
                } else {
                    real.join(rest)
                };
            }
        }
        k
    }

    /// Whether two folders are one.
    #[must_use]
    pub fn same(&self, a: &Path, b: &Path) -> bool {
        self.key(a) == self.key(b)
    }

    /// Whether `path` is `above` or lies below it, by whole components.
    #[must_use]
    pub fn is_under(&self, path: &Path, above: &Path) -> bool {
        self.key(path).starts_with(self.key(above))
    }

    /// The one of `rows` that is `folder` or the nearest above it, with
    /// how deep it lies.
    fn nearest<'a>(&self, rows: &[&'a Path], folder: &Path) -> Option<(usize, &'a Path)> {
        let folder = self.key(folder);
        let mut best: Option<(usize, &'a Path)> = None;
        for row in rows {
            let k = self.key(row);
            let depth = k.components().count();
            if folder.starts_with(&k) && best.is_none_or(|(d, _)| depth > d) {
                best = Some((depth, row));
            }
        }
        best
    }
}

/// The row a wanted folder belongs to: the one of `rows` (paths as the
/// rows have them) that is this folder or the nearest above it, and
/// whether it is this very folder. `locations` are the paths of the
/// location rows. The folder may be written as its location is, as the
/// system says it, or through any other link; the disk is asked, so call
/// it once for a folder and not for every drawing.
#[must_use]
pub fn row_of<'a>(
    locations: &[PathBuf],
    rows: &[&'a Path],
    folder: &Path,
) -> Option<(&'a Path, bool)> {
    let places = Places::look(locations);
    let folder = tidy(folder);
    let real = real(&folder);
    let as_written = places.nearest(rows, &folder);
    let as_it_is = real.as_deref().and_then(|r| places.nearest(rows, r));
    // The way that leads deeper knows more: a link below a location is
    // only seen through by the disk.
    let (row, at) = match (as_written, as_it_is) {
        (Some(a), Some(b)) if b.0 > a.0 => (b.1, real?),
        (Some(a), _) => (a.1, folder),
        (None, Some(b)) => (b.1, real?),
        (None, None) => return None,
    };
    Some((row, places.same(row, &at)))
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

    // Broken, a folder reached through a link and the same one as the
    // system says it would be two, or a run in it would count for the
    // whole location.
    #[test]
    fn both_ways_to_a_location_are_one() {
        let (link, disk) = (abs("home/me/code"), abs("data/src"));
        let p =
            Places::of([(key(&link), key(&disk)), (key(&abs("x")), key(&abs("x")))].into_iter());
        assert!(p.same(&link, &disk));
        assert!(p.same(&link.join("a/b"), &disk.join("a").join("b")));
        assert!(!p.same(&abs("home/me/codex"), &abs("data/srcx")));
        assert!(p.is_under(&disk.join("a/b"), &link.join("a")));
        assert!(!p.is_under(&disk, &link.join("a")));
        assert_eq!(p.key(&abs("other")), key(&abs("other")));
        // A location inside another one has the word on what is in it.
        let (inner, far) = (link.join("in"), abs("far"));
        let p = Places::of([(key(&link), key(&disk)), (key(&inner), key(&far))].into_iter());
        assert_eq!(p.key(&inner.join("x")), key(&far.join("x")));
        assert_eq!(p.key(&link.join("y")), key(&disk.join("y")));
        // More of them are added, the known ones stay.
        let (tree, real) = (abs("trees/w"), abs("mnt/w"));
        let q = p.with([(key(&tree), key(&real)), (key(&inner), key(&far))].into_iter());
        assert_eq!(q.key(&tree.join("z")), key(&real.join("z")));
        assert_eq!(q.key(&inner.join("x")), p.key(&inner.join("x")));
    }

    // Broken, the screen would open on the first row and not on the folder
    // it was asked for.
    #[test]
    fn the_row_of_a_folder() {
        let t = super::super::files::testing::Temp::new("rowof");
        let app = t.dir("code/shell/app/src");
        let (top, shell) = (t.dir("code"), t.dir("code/shell"));
        let repo = t.dir("code/shell/app");
        let rows = [top.as_path(), shell.as_path(), repo.as_path()];
        let find = |f: &Path| row_of(std::slice::from_ref(&top), &rows, f);
        assert_eq!(find(&shell), Some((shell.as_path(), true)));
        assert_eq!(find(&app), Some((repo.as_path(), false)));
        assert_eq!(find(&shell.join("gone")), Some((shell.as_path(), false)));
        assert_eq!(
            find(&shell.join("app/../app")),
            Some((repo.as_path(), true))
        );
        assert_eq!(find(&t.dir("else")), None);
        #[cfg(unix)]
        {
            // The location through a link; the folder as the system says
            // it, as the location is written, and through a third way.
            let link = t.path().join("link");
            std::os::unix::fs::symlink(&top, &link).expect("a link");
            let third = t.path().join("third");
            std::os::unix::fs::symlink(&repo, &third).expect("a link");
            let (l_shell, l_repo) = (link.join("shell"), link.join("shell/app"));
            let rows = [link.as_path(), l_shell.as_path(), l_repo.as_path()];
            for (folder, row, exact) in [
                (&shell, &l_shell, true),
                (&l_shell, &l_shell, true),
                (&app, &l_repo, false),
                (&third, &l_repo, true),
                (&top, &link, true),
            ] {
                let got = row_of(std::slice::from_ref(&link), &rows, folder);
                assert_eq!(got, Some((row.as_path(), exact)), "{folder:?}");
            }
        }
    }

    // Broken, a folder with an accent would be spelled in a way the disk
    // does not have, or a name in ASCII would be changed.
    #[cfg(unix)]
    #[test]
    fn names_are_spelled_as_the_disk_has_them() {
        let t = super::super::files::testing::Temp::new("accent");
        let decomposed = t.dir("Cafe\u{301}/app");
        assert_eq!(as_stored(&decomposed), decomposed);
        let gone = t.path().join("Caf\u{e9}s").join("x");
        assert_eq!(as_stored(&gone), gone);
        let composed = t.path().join("Caf\u{e9}").join("app");
        if composed.is_dir() {
            println!("OBSERVED: this file system takes both spellings for one name");
            assert_eq!(as_stored(&composed), decomposed);
            assert_eq!(real_key(&composed), real_key(&decomposed));
        } else {
            println!("OBSERVED: this file system tells the two spellings apart");
            assert_ne!(real_key(&composed), real_key(&decomposed));
        }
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
