//! Everything the reading side asks about a repository, behind one trait:
//! [`SystemGit`] passes it to the git-reading crate, the tests answer it from
//! folders made by hand.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crabitty_gitread::config::{self, Judgement};
use crabitty_gitread::find::{self, DotGit, Head, Midway, Repo, Stamps};
use crabitty_gitread::run::{Commit, Finder, Limits, RunError, Runner, Trust};
use crabitty_gitread::status::Status;
use crabitty_gitread::worktree::Listed;

/// What is asked about repositories. The first group reads files only; the
/// second runs git.
pub trait Git: Send + Sync {
    /// What `folder/.git` is.
    fn dot_git(&self, folder: &Path) -> DotGit;
    /// The repository of a folder that has a `.git`.
    fn at(&self, folder: &Path) -> Option<Repo>;
    /// What `HEAD` names.
    fn head(&self, repo: &Repo) -> Head;
    /// What it is in the middle of.
    fn midway(&self, repo: &Repo) -> Midway;
    /// Modification times.
    fn stamps(&self, repo: &Repo) -> Stamps;
    /// Whether its own config is plain.
    fn judge(&self, repo: &Repo) -> Judgement;
    /// The stamp of its config, for the trusted list.
    fn config_stamp(&self, repo: &Repo) -> Option<String>;
    /// The address of a remote.
    fn remote_url(&self, repo: &Repo, name: &str) -> Option<String>;
    /// The remote a branch follows.
    fn branch_remote(&self, repo: &Repo, branch: &str) -> Option<String>;
    /// The address the person commits with there.
    fn user_email(&self, repo: &Repo) -> Option<String>;

    /// Looks for git (again).
    fn look(&self);
    /// Whether git was found by the last look.
    fn found(&self) -> bool;
    /// The state.
    fn status(&self, repo: &Repo, trust: Trust) -> Result<Status, RunError>;
    /// The work trees.
    fn worktrees(&self, repo: &Repo, trust: Trust) -> Result<Vec<Listed>, RunError>;
    /// The newest commits.
    fn recent(&self, repo: &Repo, trust: Trust, count: u8) -> Result<Vec<Commit>, RunError>;
    /// Times of the commits of the last `days` days.
    fn commit_times(
        &self,
        repo: &Repo,
        trust: Trust,
        days: u16,
        email: Option<&str>,
    ) -> Result<Vec<i64>, RunError>;
    /// Fetches what the current branch follows.
    fn fetch(&self, repo: &Repo, trust: Trust) -> Result<(), RunError>;
}

/// The system's git.
#[derive(Debug)]
pub struct SystemGit {
    first: Vec<PathBuf>,
    home: Option<PathBuf>,
    state: Option<PathBuf>,
    runner: Mutex<Option<Runner>>,
}

impl SystemGit {
    /// git from this process's `PATH`, then from the system's folders;
    /// `state` is where the empty hooks folder is made. Nothing is looked
    /// for before [`Git::look`].
    #[must_use]
    pub fn new(state: Option<PathBuf>, home: Option<PathBuf>) -> Self {
        Self {
            first: super::paths::search_folders(std::env::var_os("PATH").as_deref()),
            home,
            state,
            runner: Mutex::new(None),
        }
    }

    fn runner(&self) -> Result<Runner, RunError> {
        self.runner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| RunError::Start("git was not found".to_owned()))
    }
}

impl Git for SystemGit {
    fn dot_git(&self, folder: &Path) -> DotGit {
        find::dot_git(folder)
    }
    fn at(&self, folder: &Path) -> Option<Repo> {
        find::at(folder)
    }
    fn head(&self, repo: &Repo) -> Head {
        find::head(repo)
    }
    fn midway(&self, repo: &Repo) -> Midway {
        find::midway(repo)
    }
    fn stamps(&self, repo: &Repo) -> Stamps {
        find::stamps(repo)
    }
    fn judge(&self, repo: &Repo) -> Judgement {
        config::judge(repo)
    }
    fn config_stamp(&self, repo: &Repo) -> Option<String> {
        config::stamp(repo)
    }
    fn remote_url(&self, repo: &Repo, name: &str) -> Option<String> {
        config::remote_url(repo, name)
    }
    fn branch_remote(&self, repo: &Repo, branch: &str) -> Option<String> {
        config::branch_remote(repo, branch)
    }
    fn user_email(&self, repo: &Repo) -> Option<String> {
        config::user_email(repo)
    }

    fn look(&self) {
        // Without the empty folder a repository's own hooks could run, so
        // git is not used at all then.
        let empty = self
            .state
            .as_deref()
            .and_then(|s| super::files::empty_folder(s).ok());
        let runner = match (empty, &self.home) {
            (Some(empty_dir), Some(home)) => Finder {
                first: self.first.clone(),
                fixed: None,
            }
            .find()
            .map(|git| Runner {
                git,
                empty_dir,
                home: home.clone(),
            }),
            _ => None,
        };
        *self.runner.lock().unwrap_or_else(PoisonError::into_inner) = runner;
    }

    fn found(&self) -> bool {
        self.runner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn status(&self, repo: &Repo, trust: Trust) -> Result<Status, RunError> {
        self.runner()?.status(repo, trust, Limits::STATUS)
    }
    fn worktrees(&self, repo: &Repo, trust: Trust) -> Result<Vec<Listed>, RunError> {
        self.runner()?.worktrees(repo, trust)
    }
    fn recent(&self, repo: &Repo, trust: Trust, count: u8) -> Result<Vec<Commit>, RunError> {
        self.runner()?.recent(repo, trust, count)
    }
    fn commit_times(
        &self,
        repo: &Repo,
        trust: Trust,
        days: u16,
        email: Option<&str>,
    ) -> Result<Vec<i64>, RunError> {
        self.runner()?.commit_times(repo, trust, days, email)
    }
    fn fetch(&self, repo: &Repo, trust: Trust) -> Result<(), RunError> {
        self.runner()?.fetch(repo, trust)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A `Git` that reads folders made by hand and answers what a test
    //! put in; it runs nothing.

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    /// The answers for one work tree, by its folder's name.
    #[derive(Clone, Debug, Default)]
    pub struct Scripted {
        /// The status; `None` fails.
        pub status: Option<Status>,
        /// The commits, newest first.
        pub commits: Vec<Commit>,
        /// The listed work trees.
        pub listed: Vec<Listed>,
        /// Keys off the list; empty is plain.
        pub not_plain: Vec<String>,
        /// Commit times by address (`""` is everybody).
        pub times: HashMap<String, Vec<i64>>,
        /// What a fetch gives.
        pub fetch: Option<RunError>,
        /// How long a status takes.
        pub slow: Duration,
    }

    /// The double.
    #[derive(Debug, Default)]
    pub struct ByHand {
        /// Answers by folder name.
        pub repos: Mutex<HashMap<String, Scripted>>,
        /// Every run, as `verb name`.
        pub ran: Mutex<Vec<String>>,
        /// No git on this computer.
        pub missing: AtomicBool,
    }

    impl ByHand {
        /// Sets the answers of the folder called `name`.
        pub fn set(&self, name: &str, s: Scripted) {
            self.repos.lock().unwrap().insert(name.to_owned(), s);
        }

        /// The runs so far.
        pub fn runs(&self) -> Vec<String> {
            self.ran.lock().unwrap().clone()
        }

        fn of(&self, repo: &Repo) -> Scripted {
            let name = repo.root.file_name().unwrap().to_string_lossy();
            let all = self.repos.lock().unwrap();
            all.get(name.as_ref()).cloned().unwrap_or_default()
        }

        fn run(&self, verb: &str, repo: &Repo, trust: Trust) -> Result<Scripted, RunError> {
            let s = self.of(repo);
            let name = repo.root.file_name().unwrap().to_string_lossy();
            self.ran.lock().unwrap().push(format!("{verb} {name}"));
            if !s.not_plain.is_empty() && trust == Trust::PlainOnly {
                return Err(RunError::NotPlain(s.not_plain));
            }
            Ok(s)
        }
    }

    fn small(path: PathBuf) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
    }

    impl Git for ByHand {
        fn dot_git(&self, folder: &Path) -> DotGit {
            let dot = folder.join(".git");
            if dot.is_dir() {
                return DotGit::Dir;
            }
            let Some(text) = small(dot) else {
                return DotGit::None;
            };
            let Some(dir) = text.strip_prefix("gitdir: ").map(PathBuf::from) else {
                return DotGit::Other;
            };
            match small(dir.join("commondir")) {
                Some(c) => DotGit::Worktree {
                    common_dir: super::super::paths::tidy(&dir.join(c)),
                    git_dir: dir,
                },
                None => DotGit::Other,
            }
        }
        fn at(&self, folder: &Path) -> Option<Repo> {
            match self.dot_git(folder) {
                DotGit::Dir => Some(Repo {
                    root: folder.to_path_buf(),
                    git_dir: folder.join(".git"),
                    common_dir: folder.join(".git"),
                    linked: false,
                }),
                DotGit::Worktree {
                    git_dir,
                    common_dir,
                } => Some(Repo {
                    root: folder.to_path_buf(),
                    git_dir,
                    common_dir,
                    linked: true,
                }),
                _ => None,
            }
        }
        fn head(&self, repo: &Repo) -> Head {
            match small(repo.git_dir.join("HEAD")) {
                Some(t) => match t.strip_prefix("ref: refs/heads/") {
                    Some(b) => Head::Branch(b.to_owned()),
                    None => Head::Detached(t),
                },
                None => Head::Unknown,
            }
        }
        fn midway(&self, repo: &Repo) -> Midway {
            Midway {
                merge: repo.git_dir.join("MERGE_HEAD").exists(),
                ..Midway::default()
            }
        }
        fn stamps(&self, repo: &Repo) -> Stamps {
            let at = |p: PathBuf| std::fs::metadata(p).ok().and_then(|m| m.modified().ok());
            Stamps {
                head: at(repo.git_dir.join("HEAD")),
                index: at(repo.git_dir.join("index")),
                branch_ref: None,
                packed_refs: None,
                fetch_head: at(repo.common_dir.join("FETCH_HEAD")),
            }
        }
        fn judge(&self, repo: &Repo) -> Judgement {
            match self.of(repo).not_plain {
                k if k.is_empty() => Judgement::Plain,
                keys => Judgement::NotPlain { keys },
            }
        }
        fn config_stamp(&self, repo: &Repo) -> Option<String> {
            small(repo.common_dir.join("config")).map(|t| format!("{}:{t}", t.len()))
        }
        fn remote_url(&self, repo: &Repo, name: &str) -> Option<String> {
            let text = small(repo.common_dir.join("config"))?;
            let want = format!("{name}=");
            text.lines()
                .find_map(|l| l.strip_prefix(&want))
                .map(str::to_owned)
        }
        fn branch_remote(&self, repo: &Repo, _: &str) -> Option<String> {
            self.remote_url(repo, "follows")
        }
        fn user_email(&self, repo: &Repo) -> Option<String> {
            self.remote_url(repo, "email")
        }
        fn look(&self) {}
        fn found(&self) -> bool {
            !self.missing.load(Ordering::Relaxed)
        }
        fn status(&self, repo: &Repo, trust: Trust) -> Result<Status, RunError> {
            let s = self.run("status", repo, trust)?;
            std::thread::sleep(s.slow);
            s.status.ok_or(RunError::TimedOut)
        }
        fn worktrees(&self, repo: &Repo, trust: Trust) -> Result<Vec<Listed>, RunError> {
            Ok(self.run("worktrees", repo, trust)?.listed)
        }
        fn recent(&self, repo: &Repo, trust: Trust, count: u8) -> Result<Vec<Commit>, RunError> {
            let mut c = self.run("recent", repo, trust)?.commits;
            c.truncate(usize::from(count));
            Ok(c)
        }
        fn commit_times(
            &self,
            repo: &Repo,
            trust: Trust,
            _: u16,
            email: Option<&str>,
        ) -> Result<Vec<i64>, RunError> {
            let s = self.run("times", repo, trust)?;
            Ok(s.times
                .get(email.unwrap_or(""))
                .cloned()
                .unwrap_or_default())
        }
        fn fetch(&self, repo: &Repo, trust: Trust) -> Result<(), RunError> {
            self.run("fetch", repo, trust)?.fetch.map_or(Ok(()), Err)
        }
    }
}
