//! The output of `git worktree list --porcelain -z`.

use std::path::PathBuf;

/// Most worktrees kept.
pub const MAX_WORKTREES: usize = 512;

/// One line of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The work tree's folder.
    pub path: PathBuf,
    /// The branch (without `refs/heads/`); `None` when detached or bare.
    pub branch: Option<String>,
    /// The commit, when given.
    pub oid: Option<String>,
    /// A bare repository's entry.
    pub bare: bool,
    /// Marked locked.
    pub locked: bool,
    /// Marked as one git would prune (its folder is gone).
    pub prunable: bool,
}

/// Parses the list; the main work tree is first, as git prints it.
pub fn parse(out: &[u8]) -> Vec<Listed> {
    let _ = out;
    todo!("r10: gitread fills this")
}
