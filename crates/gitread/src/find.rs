//! Finding the repository a folder belongs to, and the facts that need no
//! program: `HEAD`, what the repository is in the middle of, time stamps,
//! the address of `origin`.

use std::path::{Path, PathBuf};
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
pub fn dot_git(folder: &Path) -> DotGit {
    let _ = folder;
    todo!("r10: gitread fills this")
}

/// The repository whose work tree holds `folder`: `folder` itself or the
/// nearest of at most [`MAX_UP`] parents. Submodules and bare repositories
/// are not answered.
pub fn enclosing(folder: &Path) -> Option<Repo> {
    let _ = folder;
    todo!("r10: gitread fills this")
}

/// The repository for a folder known to have a `.git` ([`dot_git`] said
/// `Dir` or `Worktree`).
pub fn at(folder: &Path) -> Option<Repo> {
    let _ = folder;
    todo!("r10: gitread fills this")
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
pub fn head(repo: &Repo) -> Head {
    let _ = repo;
    todo!("r10: gitread fills this")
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
    let _ = repo;
    todo!("r10: gitread fills this")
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
    /// `packed-refs` of the shared folder.
    pub packed_refs: Option<SystemTime>,
    /// `FETCH_HEAD` of the shared folder (the time of the last fetch).
    pub fetch_head: Option<SystemTime>,
}

/// Stats the files; reads none.
pub fn stamps(repo: &Repo) -> Stamps {
    let _ = repo;
    todo!("r10: gitread fills this")
}
