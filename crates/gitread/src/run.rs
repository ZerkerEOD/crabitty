//! Finding git, building every command line and environment, and running
//! it with limits. No other code of the product starts git.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Judgement;
use crate::find::Repo;
use crate::status::Status;
use crate::worktree::Listed;

/// Where the caller runs, which decides how git is found.
#[derive(Clone, Debug, Default)]
pub struct Finder {
    /// Folders tried first, in order (the screen: its own `PATH`; the
    /// plugin host: empty).
    pub first: Vec<PathBuf>,
    /// Tests: replaces the fixed folders of the system.
    pub fixed: Option<Vec<PathBuf>>,
}

/// A git program that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Git {
    /// Its full path.
    pub program: PathBuf,
}

impl Finder {
    /// The first `git` in [`Finder::first`], then in the system's fixed
    /// folders. On macOS `/usr/bin/git` counts only when the developer
    /// tools are installed (the stub would open an install window).
    pub fn find(&self) -> Option<Git> {
        todo!("r10: gitread fills this")
    }
}

/// Limits of one run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The whole process tree is ended after this.
    pub time: Duration,
    /// More output than this is an error, never a shortened answer.
    pub output: usize,
}

impl Limits {
    /// For status and the worktree list: 10 s, 8 MiB.
    pub const STATUS: Self = Self {
        time: Duration::from_secs(10),
        output: 8 << 20,
    };
    /// For log: 20 s, 8 MiB.
    pub const LOG: Self = Self {
        time: Duration::from_secs(20),
        output: 8 << 20,
    };
    /// For fetch: 120 s, 1 MiB.
    pub const FETCH: Self = Self {
        time: Duration::from_secs(120),
        output: 1 << 20,
    };
    /// For the plugin host's branch state: 5 s, 8 MiB.
    pub const HOST: Self = Self {
        time: Duration::from_secs(5),
        output: 8 << 20,
    };
}

/// Why a run gave no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    /// The repository's own config is not plain and the caller did not
    /// say it is trusted.
    NotPlain(Vec<String>),
    /// git could not be started.
    Start(String),
    /// It ran longer than the limit and was ended.
    TimedOut,
    /// It wrote more than the limit.
    TooMuch,
    /// It ended with an error; the first line of what it said, cleaned
    /// and cut to 200 characters.
    Failed {
        /// The exit code, when there was one.
        code: Option<i32>,
        /// The first line of its error output.
        said: String,
    },
    /// Its output was not understood.
    Parse(&'static str),
    /// A fetch that would have needed a key, a password or an answer.
    NeedsPerson,
}

/// Whether the person trusts a repository whose config is not plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// Run only when [`crate::config::judge`] says plain.
    PlainOnly,
    /// The person said to read it.
    Person,
}

/// An empty folder of the caller's, given to git as its hooks folder so
/// that no hook file of the repository runs. The caller makes it.
#[derive(Clone, Debug)]
pub struct Runner {
    /// The program.
    pub git: Git,
    /// The empty folder.
    pub empty_dir: PathBuf,
    /// The home folder given to git (the person's own config is theirs).
    pub home: PathBuf,
}

/// One commit of a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// The full object name.
    pub oid: String,
    /// Committer time, seconds since 1970.
    pub time: i64,
    /// Author name, as written.
    pub author: String,
    /// The first line of the message, as written.
    pub subject: String,
}

impl Runner {
    /// Judges the config, then `status --porcelain=v2 --branch
    /// --show-stash -z --ignore-submodules=all`.
    pub fn status(&self, repo: &Repo, trust: Trust, limits: Limits) -> Result<Status, RunError> {
        let _ = (repo, trust, limits);
        todo!("r10: gitread fills this")
    }

    /// `worktree list --porcelain -z` of the repository.
    pub fn worktrees(&self, repo: &Repo, trust: Trust) -> Result<Vec<Listed>, RunError> {
        let _ = (repo, trust);
        todo!("r10: gitread fills this")
    }

    /// The newest `count` commits reachable from `HEAD` (at most 50).
    pub fn recent(&self, repo: &Repo, trust: Trust, count: u8) -> Result<Vec<Commit>, RunError> {
        let _ = (repo, trust, count);
        todo!("r10: gitread fills this")
    }

    /// Committer times (seconds) of commits of the last `days` days
    /// reachable from `HEAD`, newest first, at most 20 000; only those of
    /// `author_email` when given.
    pub fn commit_times(
        &self,
        repo: &Repo,
        trust: Trust,
        days: u16,
        author_email: Option<&str>,
    ) -> Result<Vec<i64>, RunError> {
        let _ = (repo, trust, days, author_email);
        todo!("r10: gitread fills this")
    }

    /// Fetches the remote the current branch follows, without prompts,
    /// tags, submodules or maintenance, over https or ssh only. The config
    /// is judged with the stricter rule for fetching whatever `trust` is.
    pub fn fetch(&self, repo: &Repo, trust: Trust) -> Result<(), RunError> {
        let _ = (repo, trust);
        todo!("r10: gitread fills this")
    }

    /// The whole command line of a status run (program first), for tests
    /// and for the capability log. Never holds anything from the
    /// repository but its folder.
    pub fn status_argv(&self, folder: &Path) -> Vec<String> {
        let _ = folder;
        todo!("r10: gitread fills this")
    }
}

/// Convenience for the plugin host: the repository of `folder`, its
/// judgement, and its status when plain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderState {
    /// The repository.
    pub repo: Repo,
    /// `HEAD`, read without git.
    pub head: crate::find::Head,
    /// The judgement of its config.
    pub judgement: Judgement,
    /// The status; `None` when not plain or when the run failed.
    pub status: Option<Status>,
    /// Why there is no status, when the run failed.
    pub error: Option<RunError>,
}

/// `None` when `folder` is in no repository.
pub fn folder_state(runner: &Runner, folder: &Path, limits: Limits) -> Option<FolderState> {
    let _ = (runner, folder, limits);
    todo!("r10: gitread fills this")
}
