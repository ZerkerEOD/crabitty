//! Deciding whether git may be run in a repository at all.
//!
//! Git reads the repository's own config whatever the caller does, and that
//! config can name programs git then starts. So before any git command the
//! repository's `config` (and a worktree's `config.worktree`) is read here
//! and every key is compared with a list of plain keys: what a clone and
//! ordinary use write, none of which starts a program in the commands of
//! [`crate::run`]. Any other key, known or not, makes the repository "not
//! plain". A list of plain keys is used, and not a list of bad ones,
//! because a later git may add a key that runs a program.

use crate::find::Repo;

/// Largest config file read; a larger one is not plain.
pub const MAX_CONFIG: u64 = 256 << 10;
/// Most keys named in [`Judgement::NotPlain`].
pub const MAX_NAMED: usize = 8;

/// The answer of [`judge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgement {
    /// Every key is on the list: git may be run.
    Plain,
    /// At least one key is not (or the file cannot be read or parsed, or
    /// is too large). `keys` names up to [`MAX_NAMED`] of them in the
    /// form `section.subsection.name`, lower case section and name.
    NotPlain {
        /// The keys, or one entry describing why the file was not judged.
        keys: Vec<String>,
    },
}

/// Reads and judges the config of `repo` (shared `config`, and
/// `config.worktree` of this work tree when it exists).
pub fn judge(repo: &Repo) -> Judgement {
    let _ = repo;
    todo!("r10: gitread fills this")
}

/// Judges one config file's text. `allow_fetch` is false for reading; when
/// true the keys a fetch also depends on (addresses, refspecs) are held to
/// the stricter rule for fetching.
pub fn judge_text(text: &[u8], allow_fetch: bool) -> Judgement {
    let _ = (text, allow_fetch);
    todo!("r10: gitread fills this")
}

/// A stamp of the judged files (lengths and a hash of their bytes), kept
/// with a person's "trust this repository" so that a changed config asks
/// again.
pub fn stamp(repo: &Repo) -> Option<String> {
    let _ = repo;
    todo!("r10: gitread fills this")
}

/// The address of the remote called `name` (`remote.<name>.url`), as
/// written. Reads the shared config only; runs nothing.
pub fn remote_url(repo: &Repo, name: &str) -> Option<String> {
    let _ = (repo, name);
    todo!("r10: gitread fills this")
}

/// The remote the branch follows (`branch.<name>.remote`), when set.
pub fn branch_remote(repo: &Repo, branch: &str) -> Option<String> {
    let _ = (repo, branch);
    todo!("r10: gitread fills this")
}

/// `user.email` of the repository's own config, when set there.
pub fn user_email(repo: &Repo) -> Option<String> {
    let _ = repo;
    todo!("r10: gitread fills this")
}
