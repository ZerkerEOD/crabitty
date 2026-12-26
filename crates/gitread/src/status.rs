//! The output of `git status --porcelain=v2 --branch --show-stash -z`.

/// Most paths kept in [`Status::paths`]; counts are always complete.
pub const MAX_PATHS: usize = 200;
/// Longest path kept (bytes); a longer one is counted and cut.
pub const MAX_PATH: usize = 4096;

/// How one path differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Differs in the index only.
    Staged,
    /// Differs in the work tree only.
    Changed,
    /// Differs in both.
    StagedAndChanged,
    /// Not tracked.
    Untracked,
    /// Unmerged.
    Conflict,
}

/// One changed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathChange {
    /// The path as git gave it (bytes turned into text lossily).
    pub path: String,
    /// How it differs.
    pub change: Change,
    /// The two status letters as git gave them (`.M`, `A.`, `UU`, `??`).
    pub code: [u8; 2],
}

/// A parsed status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The commit `HEAD` is at; `None` before the first commit.
    pub oid: Option<String>,
    /// The branch; `None` when detached.
    pub branch: Option<String>,
    /// The branch it follows (`origin/main`), when one is set.
    pub follows: Option<String>,
    /// Commits not pushed and commits behind; `None` when nothing is
    /// followed or the followed commit is not present.
    pub ahead_behind: Option<(u32, u32)>,
    /// Stash entries.
    pub stashes: u32,
    /// Paths that differ in the index.
    pub staged: u32,
    /// Paths that differ in the work tree.
    pub changed: u32,
    /// Untracked paths.
    pub untracked: u32,
    /// Unmerged paths.
    pub conflicts: u32,
    /// The first [`MAX_PATHS`] paths, in git's order.
    pub paths: Vec<PathChange>,
}

/// Why an output was not understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A record that is none of the documented kinds, or is cut short.
    Malformed(&'static str),
}

/// Parses the NUL-separated output. Unknown header lines are skipped.
pub fn parse(out: &[u8]) -> Result<Status, ParseError> {
    let _ = out;
    todo!("r10: gitread fills this")
}
