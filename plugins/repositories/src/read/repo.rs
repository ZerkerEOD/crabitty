//! Reading one repository or worktree: the facts its files give, then, if
//! its own config is plain or the person said so, what git says.

use std::time::{SystemTime, UNIX_EPOCH};

use crabitty_gitread::config::Judgement;
use crabitty_gitread::find::{Head, Repo, Stamps};
use crabitty_gitread::run::{Commit, RunError, Trust};
use crabitty_gitread::status::Status;

use super::Found;
use super::git::Git;
use super::{paths, text};
use crate::model::{CommitFact, FetchState, HeadFact, PathFact, ReadState, RepoFacts};

/// Most keys named for a repository with settings of its own.
const MAX_KEYS: usize = 3;
/// Longest key named, in characters.
const KEY: usize = 64;
/// Commits kept with a repository that is read only once.
pub const COMMITS: u8 = 5;

/// How a repository may be read when its config is not plain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Permission {
    /// Not at all.
    #[default]
    None,
    /// This once.
    Once,
    /// Now, and from now on while its config stays as it is.
    FromNow,
    /// While its config has this stamp.
    While(String),
}

/// What a read was allowed by.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Access {
    /// Its config is plain.
    Plain,
    /// The person trusts it while its config has this stamp.
    Trusted(String),
    /// The person said "once"; that is used up.
    Once,
    /// git was not run.
    #[default]
    No,
}

impl Access {
    /// How a later question to git may be asked: not at all without a
    /// lasting permission, which is checked against the config again.
    pub fn trust(&self, git: &dyn Git, repo: &Repo) -> Option<Trust> {
        match self {
            Self::Plain => Some(Trust::PlainOnly),
            Self::Trusted(s) => {
                (git.config_stamp(repo).as_ref() == Some(s)).then_some(Trust::Person)
            }
            Self::Once | Self::No => None,
        }
    }
}

/// What a read gave.
#[derive(Clone, Debug)]
pub struct Answer {
    /// The facts for the row.
    pub facts: RepoFacts,
    /// The time stamps from before the read.
    pub stamps: Stamps,
    /// The branch as its file names it, for the questions about it.
    pub branch: Option<String>,
    /// What allowed the read.
    pub access: Access,
    /// Whether the current branch follows a remote.
    pub fetchable: bool,
    /// The newest commits, when more than one was read.
    pub commits: Option<Vec<CommitFact>>,
    /// Its worktrees, when its own list was read (or it has none).
    pub worktrees: Option<Vec<Found>>,
}

/// Facts with nothing in them yet.
#[must_use]
pub fn unread(read: ReadState) -> RepoFacts {
    RepoFacts {
        read,
        head: HeadFact::Unknown,
        follows: None,
        ahead_behind: None,
        staged: 0,
        changed: 0,
        untracked: 0,
        conflicts: 0,
        stashes: 0,
        paths: Vec::new(),
        last_commit: None,
        midway: crabitty_gitread::find::Midway::default(),
        last_fetch_ms: None,
        github: None,
        has_remote: false,
        fetch: FetchState::Off,
    }
}

/// Milliseconds since 1970.
#[must_use]
pub fn time_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Milliseconds since 1970, now.
#[must_use]
pub fn wall_ms() -> u64 {
    time_ms(SystemTime::now())
}

fn short(oid: &str) -> String {
    text::clean(oid, 12)
}

/// A commit for the screen.
#[must_use]
pub fn commit_fact(c: &Commit) -> CommitFact {
    CommitFact {
        short: short(&c.oid),
        at_ms: u64::try_from(c.time).unwrap_or(0).saturating_mul(1000),
        author: text::clean(&c.author, text::NAME),
        subject: text::clean(&c.subject, text::SUBJECT),
    }
}

/// Why git gave no answer, as one plain sentence.
#[must_use]
pub fn sentence(e: &RunError) -> String {
    match e {
        RunError::NotPlain(_) => "It has settings of its own that may run programs.".to_owned(),
        RunError::Start(why) => {
            format!("git could not be started: {}.", said(why))
        }
        RunError::TimedOut => "git took too long and was stopped.".to_owned(),
        RunError::TooMuch => {
            "git answered with more than this screen reads, so nothing of it is shown.".to_owned()
        }
        RunError::Failed { said: s, .. } if s.trim().is_empty() => {
            "git failed without saying why.".to_owned()
        }
        RunError::Failed { said: s, .. } => format!("git said: {}.", said(s)),
        RunError::Parse(_) => "The answer of git was not understood.".to_owned(),
        RunError::NeedsPerson => "It needs your key or password.".to_owned(),
        RunError::Cancelled => "The read was stopped.".to_owned(),
    }
}

fn said(s: &str) -> String {
    let mut t = text::clean(s.trim(), text::SUBJECT);
    while t.ends_with(['.', ' ']) {
        t.pop();
    }
    t
}

fn put_status(f: &mut RepoFacts, s: &Status) {
    f.head = match (&s.branch, &s.oid) {
        (Some(b), _) => HeadFact::Branch(text::clean(b, text::BRANCH)),
        (None, Some(o)) => HeadFact::Detached(short(o)),
        (None, None) => f.head.clone(),
    };
    f.follows = s.follows.as_deref().map(|b| text::clean(b, text::BRANCH));
    f.ahead_behind = s.ahead_behind;
    f.staged = s.staged;
    f.changed = s.changed;
    f.untracked = s.untracked;
    f.conflicts = s.conflicts;
    f.stashes = s.stashes;
    f.paths = s
        .paths
        .iter()
        .take(crabitty_gitread::status::MAX_PATHS)
        .map(|p| PathFact {
            path: text::clean(&p.path, text::PATH),
            change: p.change,
        })
        .collect();
}

/// The worktrees its own list names and whose folders agree that they
/// belong to it.
fn listed(git: &dyn Git, found: &Found, trust: Trust) -> Result<Vec<Found>, RunError> {
    // Without this folder there is no worktree, and git need not be asked.
    if !found.repo.common_dir.join("worktrees").is_dir() {
        return Ok(Vec::new());
    }
    let list = git.worktrees(&found.repo, trust)?;
    Ok(list
        .into_iter()
        .take(crabitty_gitread::worktree::MAX_WORKTREES)
        .filter(|l| !l.bare && !l.prunable)
        .filter(|l| l.path.is_absolute() && l.path.as_os_str().len() <= text::PATH)
        .filter_map(|l| git.at(&paths::tidy(&l.path)))
        .filter(|r| r.linked)
        .map(|r| Found::new(r, None))
        .filter(|f| f.main_id.as_ref() == Some(&found.id))
        .collect())
}

/// Reads `found` as far as `permission` allows. Nothing is written, and git
/// is not started in a repository whose config is not plain without one.
/// `None` when git was ended in the middle: nothing is known then.
pub fn read(git: &dyn Git, found: &Found, permission: &Permission) -> Option<Answer> {
    let repo = &found.repo;
    let stamps = git.stamps(repo);
    let raw_head = git.head(repo);
    let branch = match &raw_head {
        Head::Branch(b) => Some(b.clone()),
        _ => None,
    };
    let follows = branch
        .as_deref()
        .and_then(|b| git.branch_remote(repo, b))
        // `.` is this repository itself.
        .filter(|r| !r.is_empty() && r != ".");
    let origin = git.remote_url(repo, "origin");
    let mut facts = unread(ReadState::Waiting);
    facts.head = match &raw_head {
        Head::Branch(b) => HeadFact::Branch(text::clean(b, text::BRANCH)),
        Head::Detached(o) => HeadFact::Detached(short(o)),
        Head::Unknown => HeadFact::Unknown,
    };
    facts.midway = git.midway(repo);
    facts.last_fetch_ms = stamps.fetch_head.map(time_ms);
    facts.has_remote = origin.is_some() || follows.is_some();
    facts.github = origin.as_deref().and_then(crate::store::github::name_of);
    let mut answer = Answer {
        facts,
        stamps,
        branch,
        access: Access::No,
        fetchable: follows.is_some(),
        commits: None,
        worktrees: None,
    };

    let (trust, access) = match git.judge(repo) {
        Judgement::Plain => (Trust::PlainOnly, Access::Plain),
        Judgement::NotPlain { keys } => {
            let allowed = match permission {
                Permission::None => None,
                Permission::Once => Some(Access::Once),
                // Without a stamp a change could not be noticed: once.
                Permission::FromNow => {
                    Some(git.config_stamp(repo).map_or(Access::Once, Access::Trusted))
                }
                Permission::While(s) => {
                    (git.config_stamp(repo).as_ref() == Some(s)).then(|| Access::Trusted(s.clone()))
                }
            };
            let Some(access) = allowed else {
                answer.facts.read = ReadState::NotPlain(named(&keys));
                return Some(answer);
            };
            (Trust::Person, access)
        }
    };
    if !git.found() {
        answer.facts.read = ReadState::NoGit;
        return Some(answer);
    }
    let status = match git.status(repo, trust) {
        Ok(s) => s,
        Err(RunError::Cancelled) => return None,
        Err(RunError::NotPlain(keys)) => {
            answer.facts.read = ReadState::NotPlain(named(&keys));
            return Some(answer);
        }
        Err(e) => {
            answer.facts.read = ReadState::Failed(sentence(&e));
            answer.access = access;
            return Some(answer);
        }
    };
    put_status(&mut answer.facts, &status);
    if status.oid.is_some() {
        // A row read only once keeps what its details need with it.
        let once = access == Access::Once;
        let count = if once { COMMITS } else { 1 };
        match git.recent(repo, trust, count) {
            Ok(c) => {
                answer.facts.last_commit = c.first().map(commit_fact);
                if once {
                    answer.commits = Some(c.iter().map(commit_fact).collect());
                }
            }
            Err(RunError::Cancelled) => return None,
            Err(e) => {
                let mut f = unread(ReadState::Failed(sentence(&e)));
                f.head = answer.facts.head.clone();
                f.github = answer.facts.github.take();
                f.has_remote = answer.facts.has_remote;
                f.midway = answer.facts.midway;
                f.last_fetch_ms = answer.facts.last_fetch_ms;
                answer.facts = f;
                answer.access = access;
                return Some(answer);
            }
        }
    }
    if !repo.linked {
        answer.worktrees = match listed(git, found, trust) {
            Err(RunError::Cancelled) => return None,
            l => l.ok(),
        };
    }
    answer.access = access;
    answer.facts.read = ReadState::Fresh(wall_ms());
    Some(answer)
}

fn named(keys: &[String]) -> Vec<String> {
    keys.iter()
        .take(MAX_KEYS)
        .map(|k| text::clean(k, KEY))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crabitty_gitread::status::{Change, PathChange};
    use crabitty_gitread::worktree::Listed;

    use super::super::files::testing::Temp;
    use super::super::git::testing::{ByHand, Scripted};
    use super::super::testing::{repository, worktree};
    use super::*;

    fn commit(n: i64, subject: &str) -> Commit {
        Commit {
            oid: format!("{n:040x}"),
            time: n,
            author: "Dana".to_owned(),
            subject: subject.to_owned(),
        }
    }

    /// [`super::read`], which nobody ends here.
    fn read(git: &ByHand, found: &Found, permission: &Permission) -> Answer {
        super::read(git, found, permission).expect("not ended")
    }

    fn found(git: &ByHand, folder: &Path) -> Found {
        Found::new(git.at(folder).expect("a repository"), Some(0))
    }

    fn clean_status(branch: &str) -> Status {
        Status {
            oid: Some("a".repeat(40)),
            branch: Some(branch.to_owned()),
            ..Status::default()
        }
    }

    // Broken, the counts, the branch or the commit of a row would be
    // wrong, or text from the repository would reach the screen raw.
    #[test]
    fn a_plain_repository_is_read_whole() {
        let t = Temp::new("read1");
        let dir = repository(
            &t,
            "one",
            "main",
            "origin=git@github.com:o/n.git\nfollows=origin",
        );
        let git = ByHand::default();
        git.set(
            "one",
            Scripted {
                status: Some(Status {
                    follows: Some("origin/main".into()),
                    ahead_behind: Some((2, 1)),
                    staged: 1,
                    changed: 3,
                    untracked: 4,
                    conflicts: 5,
                    stashes: 6,
                    paths: vec![PathChange {
                        path: "a\u{1b}b".into(),
                        change: Change::Changed,
                        code: *b".M",
                    }],
                    ..clean_status("main")
                }),
                commits: vec![commit(9, "x\u{202e}y"), commit(8, "older")],
                ..Scripted::default()
            },
        );
        let a = read(&git, &found(&git, &dir), &Permission::None);
        let f = &a.facts;
        assert!(matches!(f.read, ReadState::Fresh(_)));
        assert_eq!(f.head, HeadFact::Branch("main".into()));
        assert_eq!((f.staged, f.changed, f.untracked), (1, 3, 4));
        assert_eq!((f.conflicts, f.stashes), (5, 6));
        assert_eq!(f.ahead_behind, Some((2, 1)));
        assert_eq!(f.paths[0].path, "ab");
        assert_eq!(f.github.as_deref(), Some("o/n"));
        assert!(f.has_remote && a.fetchable);
        let c = f.last_commit.as_ref().expect("a commit");
        assert_eq!((c.subject.as_str(), c.at_ms), ("xy", 9_000));
        assert_eq!(c.short.len(), 12);
        assert_eq!(a.access, Access::Plain);
        // No worktree folder: git is not asked for a list.
        assert_eq!(git.runs(), ["status one", "recent one"]);
        assert_eq!(a.worktrees, Some(Vec::new()));
    }

    // Broken, git would be run in a repository whose own settings can
    // name programs before the person said so.
    #[test]
    fn settings_of_its_own_stop_the_read() {
        let t = Temp::new("read2");
        let dir = repository(&t, "odd", "dev", "x");
        let git = ByHand::default();
        let odd = Scripted {
            status: Some(clean_status("dev")),
            commits: (1..9).map(|n| commit(n, "s")).collect(),
            not_plain: ["a", "b", "c", "d"].map(|k| format!("filter.{k}")).to_vec(),
            ..Scripted::default()
        };
        git.set("odd", odd);
        let f = found(&git, &dir);
        let a = read(&git, &f, &Permission::None);
        assert_eq!(
            a.facts.read,
            ReadState::NotPlain(vec![
                "filter.a".into(),
                "filter.b".into(),
                "filter.c".into()
            ])
        );
        assert_eq!(a.facts.head, HeadFact::Branch("dev".into()));
        assert!(git.runs().is_empty(), "git was run");
        assert_eq!(a.access.trust(&git, &f.repo), None);

        // Once: read, with what the details need, and no lasting right.
        let a = read(&git, &f, &Permission::Once);
        assert!(matches!(a.facts.read, ReadState::Fresh(_)));
        assert_eq!(a.commits.as_ref().map(Vec::len), Some(5));
        assert_eq!(a.access.trust(&git, &f.repo), None);

        // Trusted: until the config changes.
        let a = read(&git, &f, &Permission::FromNow);
        let Access::Trusted(stamp) = a.access.clone() else {
            panic!("{:?}", a.access);
        };
        assert_eq!(a.access.trust(&git, &f.repo), Some(Trust::Person));
        let again = read(&git, &f, &Permission::While(stamp.clone()));
        assert!(matches!(again.facts.read, ReadState::Fresh(_)));
        t.file("odd/.git/config", "changed");
        assert_eq!(a.access.trust(&git, &f.repo), None);
        let after = read(&git, &f, &Permission::While(stamp));
        assert!(matches!(after.facts.read, ReadState::NotPlain(_)));
    }

    // Broken, a repository without commits, one git cannot read, or a
    // computer without git would show old or invented numbers.
    #[test]
    fn what_cannot_be_read_says_so() {
        let t = Temp::new("read3");
        let git = ByHand::default();
        let new = repository(&t, "new", "main", "");
        git.set(
            "new",
            Scripted {
                status: Some(Status {
                    branch: Some("main".into()),
                    untracked: 1,
                    ..Status::default()
                }),
                ..Scripted::default()
            },
        );
        let a = read(&git, &found(&git, &new), &Permission::None);
        assert_eq!((a.facts.untracked, a.facts.last_commit), (1, None));
        assert_eq!(git.runs(), ["status new"]);

        let bad = repository(&t, "bad", "main", "");
        let a = read(&git, &found(&git, &bad), &Permission::None);
        assert!(matches!(a.facts.read, ReadState::Failed(_)));
        assert!(!a.facts.has_changes());

        git.missing
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let a = read(&git, &found(&git, &new), &Permission::None);
        assert_eq!(a.facts.read, ReadState::NoGit);
        assert_eq!(a.facts.head, HeadFact::Branch("main".into()));
    }

    // Broken, a list from a repository could bring in folders that are
    // not its worktrees.
    #[test]
    fn listed_worktrees_are_checked() {
        let t = Temp::new("read4");
        let one = repository(&t, "one", "main", "");
        repository(&t, "other", "main", "");
        let real = worktree(&t, "one", "away/w1", "w1");
        let foreign = worktree(&t, "other", "away/w2", "w2");
        let git = ByHand::default();
        let entry = |path: &Path| Listed {
            path: path.to_path_buf(),
            branch: None,
            oid: None,
            bare: false,
            locked: false,
            prunable: false,
        };
        let mut gone = entry(&t.path().join("gone"));
        gone.prunable = true;
        git.set(
            "one",
            Scripted {
                status: Some(Status {
                    oid: None,
                    ..clean_status("main")
                }),
                listed: vec![
                    entry(&one),
                    entry(&real),
                    entry(&foreign),
                    gone,
                    entry(Path::new("relative")),
                ],
                ..Scripted::default()
            },
        );
        let a = read(&git, &found(&git, &one), &Permission::None);
        let trees = a.worktrees.expect("a list");
        assert_eq!(trees.len(), 1);
        assert_eq!(
            (trees[0].repo.root.as_path(), trees[0].location),
            (real.as_path(), None)
        );
        // A worktree does not list its siblings again.
        git.set(
            "w1",
            Scripted {
                status: Some(clean_status("w1")),
                ..Scripted::default()
            },
        );
        assert_eq!(read(&git, &trees[0], &Permission::None).worktrees, None);
    }

    // Broken, the foot line would show codes or half sentences.
    #[test]
    fn failures_are_sentences() {
        for e in [
            RunError::NotPlain(vec![]),
            RunError::Start("no\u{1b} rights.".into()),
            RunError::TimedOut,
            RunError::TooMuch,
            RunError::Failed {
                code: Some(128),
                said: "fatal: bad object".into(),
            },
            RunError::Failed {
                code: None,
                said: String::new(),
            },
            RunError::Parse("x"),
            RunError::NeedsPerson,
            RunError::Cancelled,
        ] {
            let s = sentence(&e);
            assert!(
                s.ends_with('.') && !s.ends_with("..") && !s.contains('\u{1b}'),
                "{s}"
            );
        }
    }
}
