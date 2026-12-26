//! Finding the repository a folder belongs to, and the facts that need no
//! program: `HEAD`, what the repository is in the middle of, time stamps,
//! the address of `origin`.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// Most parent folders [`enclosing`] looks at.
pub const MAX_UP: usize = 64;
/// Largest `.git` file, `HEAD`, `commondir` or `gitdir` file read.
pub const MAX_SMALL_FILE: u64 = 8 << 10;

/// What `folder/.git` is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DotGit {
    /// A folder: `folder` is the main work tree of a repository.
    Dir,
    /// A file that names a `worktrees/<id>` folder with a `commondir`:
    /// `folder` is a linked worktree.
    Worktree {
        /// The worktree's own git folder (`<main>/.git/worktrees/<id>`).
        git_dir: PathBuf,
        /// The shared git folder of the main repository.
        common_dir: PathBuf,
    },
    /// A file that names something else (a submodule) or that cannot be
    /// understood.
    Other,
    /// Nothing called `.git` there.
    None,
}

/// A repository or one of its worktrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    /// The top folder of the work tree.
    pub root: PathBuf,
    /// This work tree's git folder (for the main one: `root/.git`).
    pub git_dir: PathBuf,
    /// The shared git folder (equal to `git_dir` for the main work tree).
    pub common_dir: PathBuf,
    /// Whether this is a linked worktree.
    pub linked: bool,
}

/// Looks at `folder/.git` only. Never follows a link out of `folder`.
///
/// A `.git` folder that holds a file called `commondir` is `Other`: git
/// would then read the config of the folder that file names, which is not
/// the one [`crate::config::judge`] reads.
pub fn dot_git(folder: &Path) -> DotGit {
    let path = folder.join(".git");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return DotGit::None;
    };
    let kind = if meta.file_type().is_symlink() {
        // A link is followed only to something inside the same folder.
        let inside = match (fs::canonicalize(&path), fs::canonicalize(folder)) {
            (Ok(target), Ok(own)) => target != own && target.starts_with(&own),
            _ => false,
        };
        match fs::metadata(&path) {
            Ok(m) if inside => m.file_type(),
            _ => return DotGit::Other,
        }
    } else {
        meta.file_type()
    };
    if kind.is_dir() {
        return match fs::symlink_metadata(path.join("commondir")) {
            Ok(_) => DotGit::Other,
            Err(_) => DotGit::Dir,
        };
    }
    if !kind.is_file() {
        return DotGit::Other;
    }
    linked_worktree(folder, &path).unwrap_or(DotGit::Other)
}

/// The worktree a `.git` file describes; `None` when it is not one.
fn linked_worktree(folder: &Path, dot_git: &Path) -> Option<DotGit> {
    let named = parse_dot_git_file(&read_small(dot_git, MAX_SMALL_FILE).ok()?)?;
    let git_dir = resolve(folder, &named)?;
    if git_dir.parent()?.file_name()? != "worktrees" {
        return None;
    }
    let common = read_small(&git_dir.join("commondir"), MAX_SMALL_FILE).ok()?;
    let common_dir = resolve(&git_dir, &path_line(&common)?)?;
    Some(DotGit::Worktree {
        git_dir,
        common_dir,
    })
}

/// The path a `.git` file names (`gitdir: <path>`), as written.
pub(crate) fn parse_dot_git_file(bytes: &[u8]) -> Option<PathBuf> {
    path_line(bytes.strip_prefix(b"gitdir: ")?)
}

/// The path in a file that holds one path and a line break.
pub(crate) fn path_line(bytes: &[u8]) -> Option<PathBuf> {
    let end = bytes
        .iter()
        .rposition(|b| !matches!(b, b'\n' | b'\r'))
        .map_or(0, |i| i + 1);
    path_from_bytes(&bytes[..end])
}

/// A path from the bytes git wrote; `None` when empty, with a NUL or a
/// line break in it, or (Windows) when it is not UTF-8.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() || bytes.iter().any(|b| matches!(b, 0 | b'\n')) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        // Git writes `/`; the components joined again carry the system's
        // own separator.
        let text = std::str::from_utf8(bytes).ok()?;
        Some(Path::new(text).components().collect())
    }
}

/// Whether `path` names another computer (Windows: `\\server\share`).
/// Looking at such a path sends the person's sign-in to that computer.
fn on_a_server(path: &Path) -> bool {
    cfg!(windows)
        && path
            .to_string_lossy()
            .replace('/', "\\")
            .starts_with("\\\\")
}

/// `named`, relative to `base` when it is relative, without `.` and `..`.
/// `None` when nothing is there. The short form is given only when it
/// names the same folder as the written one (a link before a `..` can make
/// them differ); otherwise the real path is.
fn resolve(base: &Path, named: &Path) -> Option<PathBuf> {
    let written = base.join(named);
    if on_a_server(&written) && !on_a_server(base) {
        return None;
    }
    let real = fs::canonicalize(&written).ok()?;
    let short = without_dots(&written);
    if fs::canonicalize(&short).is_ok_and(|s| s == real) {
        Some(short)
    } else {
        Some(ordinary(real))
    }
}

/// `path` with `.` and `..` taken out by their text alone.
fn without_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Windows: `C:\x` for `\\?\C:\x` (what `canonicalize` gives and git does
/// not take). Elsewhere the path itself.
pub(crate) fn ordinary(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let Some(text) = path.to_str() else {
        return path;
    };
    match text.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => PathBuf::from(format!(r"\\{share}")),
            None if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
            None => path,
        },
        None => path,
    }
}

/// Why a small file was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Nothing of that name.
    Missing,
    /// Not an ordinary file, or the system refused.
    Refused,
    /// Larger than the limit.
    TooLarge,
}

/// The whole of an ordinary file of at most `limit` bytes. Anything that
/// is not an ordinary file is refused before it is opened: opening a named
/// pipe would wait for its other end.
pub(crate) fn read_small(path: &Path, limit: u64) -> Result<Vec<u8>, Unread> {
    let refused = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => Unread::Missing,
        _ => Unread::Refused,
    };
    let meta = fs::metadata(path).map_err(refused)?;
    if !meta.is_file() {
        return Err(Unread::Refused);
    }
    let mut out = Vec::new();
    fs::File::open(path)
        .map_err(refused)?
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(refused)?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > limit {
        return Err(Unread::TooLarge);
    }
    Ok(out)
}

/// The repository whose work tree holds `folder`: `folder` itself or the
/// nearest of at most [`MAX_UP`] parents. Submodules and bare repositories
/// are not answered.
///
/// The walk goes up from the real path of `folder` (links resolved), as
/// git's own does, so [`Repo::root`] is a real path too.
pub fn enclosing(folder: &Path) -> Option<Repo> {
    let real = ordinary(fs::canonicalize(folder).ok()?);
    for up in real.ancestors().take(MAX_UP + 1) {
        match dot_git(up) {
            // A `.git` folder that is no git folder (empty, for example)
            // does not end the search; git passes it too.
            DotGit::Dir | DotGit::Worktree { .. } => {
                if let Some(repo) = at(up) {
                    return Some(repo);
                }
            }
            DotGit::Other => return None,
            DotGit::None => {
                let named_git = up.file_name().is_some_and(|n| n == ".git");
                if !named_git && is_git_dir(up, up) {
                    return None;
                }
            }
        }
    }
    None
}

/// Whether git would take `git_dir` (with the shared folder `common`) for
/// a git folder: a `HEAD` it understands, `objects` and `refs`.
fn is_git_dir(git_dir: &Path, common: &Path) -> bool {
    common.join("objects").is_dir()
        && common.join("refs").is_dir()
        && match head_text(git_dir) {
            Some(HeadText::Ref(r)) => r.starts_with(b"refs/"),
            Some(HeadText::Commit(_)) => true,
            None => false,
        }
}

/// The repository for a folder known to have a `.git` ([`dot_git`] said
/// `Dir` or `Worktree`). `None` when git would not take it for one: git
/// would then go on to a folder above, whose config nobody judged.
pub fn at(folder: &Path) -> Option<Repo> {
    let (git_dir, common_dir, linked) = match dot_git(folder) {
        DotGit::Dir => {
            let dir = folder.join(".git");
            (dir.clone(), dir, false)
        }
        DotGit::Worktree {
            git_dir,
            common_dir,
        } => (git_dir, common_dir, true),
        DotGit::Other | DotGit::None => return None,
    };
    is_git_dir(&git_dir, &common_dir).then(|| Repo {
        root: folder.to_path_buf(),
        git_dir,
        common_dir,
        linked,
    })
}

/// What `HEAD` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head {
    /// A branch (the name without `refs/heads/`).
    Branch(String),
    /// A commit, not a branch (the full object name).
    Detached(String),
    /// `HEAD` could not be read or understood.
    Unknown,
}

/// Reads `HEAD` of this work tree. No program is run.
///
/// A repository that keeps its refs in tables (git's `reftable` format)
/// has a stand-in name in this file: [`Head::Unknown`].
pub fn head(repo: &Repo) -> Head {
    match head_text(&repo.git_dir) {
        Some(HeadText::Ref(name)) => branch_of(&name).map_or(Head::Unknown, Head::Branch),
        Some(HeadText::Commit(oid)) => Head::Detached(oid),
        None => Head::Unknown,
    }
}

/// What a `HEAD` file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeadText {
    /// The full name of a ref, as written.
    Ref(Vec<u8>),
    /// An object name, lower case.
    Commit(String),
}

fn head_text(git_dir: &Path) -> Option<HeadText> {
    let path = git_dir.join("HEAD");
    // The oldest form: a link to the branch's own file.
    if let Ok(target) = fs::read_link(&path) {
        let name = target.to_str()?;
        return name
            .starts_with("refs/")
            .then(|| HeadText::Ref(name.as_bytes().to_vec()));
    }
    parse_head(&read_small(&path, MAX_SMALL_FILE).ok()?)
}

/// Reads the bytes of a `HEAD` file.
pub(crate) fn parse_head(bytes: &[u8]) -> Option<HeadText> {
    if let Some(name) = bytes.strip_prefix(b"ref:") {
        let name = name.trim_ascii();
        return (!name.is_empty()).then(|| HeadText::Ref(name.to_vec()));
    }
    let oid = std::str::from_utf8(bytes.trim_ascii()).ok()?;
    is_oid(oid).then(|| HeadText::Commit(oid.to_ascii_lowercase()))
}

/// Whether `s` is a full object name (SHA-1 or SHA-256).
pub(crate) fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The branch a full ref name stands for, when git allows such a name.
pub(crate) fn branch_of(full: &[u8]) -> Option<String> {
    let name = full.strip_prefix(b"refs/heads/")?;
    let name = String::from_utf8_lossy(name).into_owned();
    is_branch_name(&name).then_some(name)
}

/// Git's rules for the name of a ref. They also keep a name from leaving
/// the `refs/heads` folder when it is used as a path there.
fn is_branch_name(name: &str) -> bool {
    !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && !name
            .chars()
            .any(|c| c.is_ascii_control() || " ~^:?*[\\".contains(c))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// What the repository is in the middle of, from marker files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Midway {
    /// `MERGE_HEAD` exists.
    pub merge: bool,
    /// `rebase-merge` or `rebase-apply` exists.
    pub rebase: bool,
    /// `CHERRY_PICK_HEAD` exists.
    pub cherry_pick: bool,
    /// `REVERT_HEAD` exists.
    pub revert: bool,
    /// `BISECT_LOG` exists.
    pub bisect: bool,
}

/// Marker files of this work tree.
pub fn midway(repo: &Repo) -> Midway {
    let there = |name: &str| fs::symlink_metadata(repo.git_dir.join(name)).is_ok();
    Midway {
        merge: there("MERGE_HEAD"),
        rebase: there("rebase-merge") || there("rebase-apply"),
        cherry_pick: there("CHERRY_PICK_HEAD"),
        revert: there("REVERT_HEAD"),
        bisect: there("BISECT_LOG"),
    }
}

/// Modification times used to tell whether a kept answer is still good.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamps {
    /// `HEAD` of this work tree.
    pub head: Option<SystemTime>,
    /// The index of this work tree.
    pub index: Option<SystemTime>,
    /// The loose ref of the current branch, when there is one.
    pub branch_ref: Option<SystemTime>,
    /// `packed-refs` of the shared folder; for a repository that keeps its
    /// refs in tables, the list of those tables.
    pub packed_refs: Option<SystemTime>,
    /// `FETCH_HEAD` (the time of the last fetch): the newer of the shared
    /// folder's and this work tree's own, where a fetch started in a linked
    /// worktree leaves it.
    pub fetch_head: Option<SystemTime>,
}

/// Stats the files; reads none but `HEAD` (for the branch's name).
pub fn stamps(repo: &Repo) -> Stamps {
    let at = |path: PathBuf| fs::metadata(path).and_then(|m| m.modified()).ok();
    let branch = match head(repo) {
        Head::Branch(b) => Some(b),
        Head::Detached(_) | Head::Unknown => None,
    };
    let shared = |name: &str| at(repo.common_dir.join(name));
    Stamps {
        head: at(repo.git_dir.join("HEAD")),
        index: at(repo.git_dir.join("index")),
        branch_ref: branch.and_then(|b| at(repo.common_dir.join("refs/heads").join(b))),
        packed_refs: shared("packed-refs").or_else(|| shared("reftable/tables.list")),
        fetch_head: shared("FETCH_HEAD").max(at(repo.git_dir.join("FETCH_HEAD"))),
    }
}
