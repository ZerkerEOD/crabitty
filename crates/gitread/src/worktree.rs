//! The output of `git worktree list --porcelain -z`.

use std::path::PathBuf;

use crate::find::{branch_of, is_oid, path_from_bytes};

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

/// Longest folder kept (bytes); an entry with a longer one is left out.
pub const MAX_PATH: usize = 4096;

/// Parses the list; the main work tree is first, as git prints it. Lines
/// that are not understood are skipped, and so is an entry without a
/// folder.
pub fn parse(out: &[u8]) -> Vec<Listed> {
    let mut list: Vec<Listed> = Vec::new();
    // The entry the lines belong to; `None` between entries and in one
    // that is left out.
    let mut open: Option<Listed> = None;
    for line in out.split(|b| *b == 0) {
        let (label, value) = match line.iter().position(|b| *b == b' ') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &line[line.len()..]),
        };
        if label.is_empty() || label == b"worktree" {
            list.extend(open.take());
            if list.len() >= MAX_WORKTREES {
                return list;
            }
        }
        if label == b"worktree" {
            open = Some(value)
                .filter(|v| v.len() <= MAX_PATH)
                .and_then(path_from_bytes)
                .map(|path| Listed {
                    path,
                    branch: None,
                    oid: None,
                    bare: false,
                    locked: false,
                    prunable: false,
                });
            continue;
        }
        let Some(entry) = &mut open else { continue };
        match label {
            b"HEAD" => {
                entry.oid = std::str::from_utf8(value)
                    .ok()
                    .filter(|v| is_oid(v))
                    .map(str::to_owned);
            }
            b"branch" => entry.branch = branch_of(value),
            b"bare" => entry.bare = true,
            b"locked" => entry.locked = true,
            b"prunable" => entry.prunable = true,
            _ => {}
        }
    }
    list.extend(open);
    list
}
