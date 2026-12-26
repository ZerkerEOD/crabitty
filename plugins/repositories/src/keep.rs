//! What the screen keeps between two runs, in its state folder: the last
//! answers (`cache-1.json`), so that rows appear at once, and the
//! repositories the person trusts (`trusted-1.json`). A file that does not
//! parse is ignored and replaced.
//!
//! Nothing of the agents plugin or the audit log is kept here.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crabitty_gitread::find::{Midway, Repo};
use crabitty_gitread::status::Change;
use serde::{Deserialize, Serialize};

use crate::model::{CommitFact, HeadFact, PathFact, ReadState, RepoFacts};
use crate::scan::{Found, files, paths, repo, text};
use crate::store::github;

/// The kept answers' file.
pub const CACHE: &str = "cache-1.json";
/// The trusted list's file.
pub const TRUSTED: &str = "trusted-1.json";
/// Largest file of kept answers.
pub const MAX_CACHE: usize = 8 << 20;
/// Largest trusted list.
const MAX_TRUSTED: usize = 1 << 20;
/// Most repositories trusted.
const MAX_TRUSTED_ENTRIES: usize = 2_000;
/// Most changed paths kept of one repository.
const MAX_KEPT_PATHS: usize = 20;
/// Most rows kept.
const MAX_ROWS: usize = 6_000;
/// The version both files say.
const VERSION: u32 = 1;

/// One kept row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// The folder of the work tree.
    pub path: PathBuf,
    /// For a worktree: its main repository's folder.
    pub main: Option<PathBuf>,
    /// What was read; `read` is [`ReadState::Kept`].
    pub facts: RepoFacts,
    /// When the index was written.
    pub index_ms: Option<u64>,
    /// The time stamps the facts were read with, in milliseconds: `HEAD`,
    /// index, branch, packed branches.
    pub stamps: [Option<u64>; 4],
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    v: u32,
    repos: Vec<KeptRow>,
}

#[derive(Serialize, Deserialize)]
struct KeptRow {
    path: String,
    #[serde(default)]
    main: Option<String>,
    read_ms: u64,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    follows: Option<String>,
    #[serde(default)]
    ahead_behind: Option<(u32, u32)>,
    /// Staged, changed, untracked, conflicts, stashes.
    counts: [u32; 5],
    #[serde(default)]
    paths: Vec<(String, u8)>,
    #[serde(default)]
    last: Option<KeptCommit>,
    /// Merge, rebase, cherry-pick, revert, bisect.
    #[serde(default)]
    midway: [bool; 5],
    #[serde(default)]
    fetched_ms: Option<u64>,
    #[serde(default)]
    github: Option<String>,
    #[serde(default)]
    has_remote: bool,
    #[serde(default)]
    index_ms: Option<u64>,
    #[serde(default)]
    stamps: [Option<u64>; 4],
}

#[derive(Serialize, Deserialize)]
struct KeptCommit {
    short: String,
    at_ms: u64,
    author: String,
    subject: String,
}

fn change_code(c: Change) -> u8 {
    match c {
        Change::Staged => 0,
        Change::Changed => 1,
        Change::StagedAndChanged => 2,
        Change::Untracked => 3,
        Change::Conflict => 4,
    }
}

fn change_of(code: u8) -> Option<Change> {
    Some(match code {
        0 => Change::Staged,
        1 => Change::Changed,
        2 => Change::StagedAndChanged,
        3 => Change::Untracked,
        4 => Change::Conflict,
        _ => return None,
    })
}

/// The time stamps as they are kept.
#[must_use]
pub fn stamps_ms(s: &crabitty_gitread::find::Stamps) -> [Option<u64>; 4] {
    [s.head, s.index, s.branch_ref, s.packed_refs].map(|t| t.map(repo::time_ms))
}

/// A folder from a kept file: absolute and not too long.
fn folder(s: &str) -> Option<PathBuf> {
    if s.len() > text::PATH || s.contains('\0') {
        return None;
    }
    let p = PathBuf::from(s);
    p.is_absolute().then(|| paths::tidy(&p))
}

impl KeptRow {
    fn of(k: &Kept) -> Option<Self> {
        let f = &k.facts;
        let (ReadState::Fresh(read_ms) | ReadState::Kept(read_ms)) = f.read else {
            return None;
        };
        let (branch, commit) = match &f.head {
            HeadFact::Branch(b) => (Some(b.clone()), None),
            HeadFact::Detached(c) => (None, Some(c.clone())),
            HeadFact::Unknown => (None, None),
        };
        let m = f.midway;
        Some(Self {
            // A path that is not text cannot be kept in a text file.
            path: k.path.to_str()?.to_owned(),
            main: match &k.main {
                Some(m) => Some(m.to_str()?.to_owned()),
                None => None,
            },
            read_ms,
            branch,
            commit,
            follows: f.follows.clone(),
            ahead_behind: f.ahead_behind,
            counts: [f.staged, f.changed, f.untracked, f.conflicts, f.stashes],
            paths: f
                .paths
                .iter()
                .take(MAX_KEPT_PATHS)
                .map(|p| (p.path.clone(), change_code(p.change)))
                .collect(),
            last: f.last_commit.as_ref().map(|c| KeptCommit {
                short: c.short.clone(),
                at_ms: c.at_ms,
                author: c.author.clone(),
                subject: c.subject.clone(),
            }),
            midway: [m.merge, m.rebase, m.cherry_pick, m.revert, m.bisect],
            fetched_ms: f.last_fetch_ms,
            github: f.github.clone(),
            has_remote: f.has_remote,
            index_ms: k.index_ms,
            stamps: k.stamps,
        })
    }

    fn into_kept(self) -> Option<Kept> {
        let path = folder(&self.path)?;
        let main = match &self.main {
            Some(m) => Some(folder(m)?),
            None => None,
        };
        let line = |s: &str, max| text::clean(s, max);
        let facts = RepoFacts {
            head: match (&self.branch, &self.commit) {
                (Some(b), _) => HeadFact::Branch(line(b, text::BRANCH)),
                (None, Some(c)) => HeadFact::Detached(line(c, 12)),
                (None, None) => HeadFact::Unknown,
            },
            follows: self.follows.as_deref().map(|s| line(s, text::BRANCH)),
            ahead_behind: self.ahead_behind,
            staged: self.counts[0],
            changed: self.counts[1],
            untracked: self.counts[2],
            conflicts: self.counts[3],
            stashes: self.counts[4],
            paths: self
                .paths
                .iter()
                .take(MAX_KEPT_PATHS)
                .filter_map(|(p, c)| {
                    Some(PathFact {
                        path: line(p, text::PATH),
                        change: change_of(*c)?,
                    })
                })
                .collect(),
            last_commit: self.last.as_ref().map(|c| CommitFact {
                short: line(&c.short, 12),
                at_ms: c.at_ms,
                author: line(&c.author, text::NAME),
                subject: line(&c.subject, text::SUBJECT),
            }),
            midway: Midway {
                merge: self.midway[0],
                rebase: self.midway[1],
                cherry_pick: self.midway[2],
                revert: self.midway[3],
                bisect: self.midway[4],
            },
            last_fetch_ms: self.fetched_ms,
            github: self.github.filter(|n| github::is_name(n)),
            has_remote: self.has_remote,
            ..repo::unread(ReadState::Kept(self.read_ms))
        };
        // Sums over many rows must not run over.
        let small = [
            facts.staged,
            facts.changed,
            facts.untracked,
            facts.conflicts,
        ];
        if small.iter().any(|n| *n > 100_000_000) {
            return None;
        }
        Some(Kept {
            path,
            main,
            facts,
            index_ms: self.index_ms,
            stamps: self.stamps,
        })
    }
}

/// Reads the text of a file of kept answers; `None` when it is not one of
/// this version.
#[must_use]
pub fn parse(bytes: &[u8]) -> Option<Vec<Kept>> {
    if bytes.len() > MAX_CACHE {
        return None;
    }
    let f: CacheFile = serde_json::from_slice(bytes).ok()?;
    (f.v == VERSION).then(|| {
        f.repos
            .into_iter()
            .take(MAX_ROWS)
            .filter_map(KeptRow::into_kept)
            .collect()
    })
}

/// The text of the file for `rows`, never more than [`MAX_CACHE`]: when it
/// would be, first the changed paths and then the last rows are left out.
#[must_use]
pub fn text_of(rows: &[Kept]) -> Vec<u8> {
    let mut file = CacheFile {
        v: VERSION,
        repos: rows.iter().take(MAX_ROWS).filter_map(KeptRow::of).collect(),
    };
    loop {
        let bytes = serde_json::to_vec(&file).unwrap_or_default();
        if bytes.len() <= MAX_CACHE {
            return bytes;
        }
        if file.repos.iter().any(|r| !r.paths.is_empty()) {
            for r in &mut file.repos {
                r.paths.clear();
            }
        } else {
            file.repos.truncate(file.repos.len() / 2);
        }
    }
}

/// The kept answers in the state folder; empty when there are none.
#[must_use]
pub fn load(state: &Path) -> Vec<Kept> {
    files::read(&state.join(CACHE), MAX_CACHE as u64)
        .and_then(|b| parse(&b))
        .unwrap_or_default()
}

/// Replaces the kept answers.
///
/// # Errors
/// When the state folder cannot be written.
pub fn save(state: &Path, rows: &[Kept]) -> io::Result<()> {
    files::replace(state, CACHE, &text_of(rows))
}

/// What is known of a kept row before its folder is looked at again. The
/// git folders are a guess; they are read anew before git is asked.
#[must_use]
pub fn found(k: &Kept, locations: &[PathBuf]) -> Option<Found> {
    let location = locations.iter().position(|l| paths::is_under(&k.path, l));
    if location.is_none() && k.main.is_none() {
        return None;
    }
    let common = k.main.as_ref().unwrap_or(&k.path).join(".git");
    Some(Found::new(
        Repo {
            root: k.path.clone(),
            git_dir: common.clone(),
            common_dir: common,
            linked: k.main.is_some(),
        },
        location,
    ))
}

#[derive(Serialize, Deserialize)]
struct TrustedFile {
    v: u32,
    /// Folder to the stamp of the config it was trusted with.
    trusted: BTreeMap<String, String>,
}

/// The repositories the person trusts, each while its config has the
/// stamp it had then.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trusted(BTreeMap<String, String>);

impl Trusted {
    /// Reads the list; empty when there is none or it does not parse.
    #[must_use]
    pub fn load(state: &Path) -> Self {
        files::read(&state.join(TRUSTED), MAX_TRUSTED as u64)
            .and_then(|b| Self::parse(&b))
            .unwrap_or_default()
    }

    /// Reads the text of a trusted list.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let f: TrustedFile = serde_json::from_slice(bytes).ok()?;
        let fits = |s: &str, max: usize| !s.is_empty() && s.len() <= max;
        (f.v == VERSION).then(|| {
            Self(
                f.trusted
                    .into_iter()
                    .filter(|(p, s)| {
                        fits(p, text::PATH) && fits(s, 256) && Path::new(p).is_absolute()
                    })
                    .take(MAX_TRUSTED_ENTRIES)
                    .collect(),
            )
        })
    }

    /// The stamp `folder` is trusted with.
    #[must_use]
    pub fn stamp(&self, folder: &Path) -> Option<&str> {
        self.0.get(folder.to_str()?).map(String::as_str)
    }

    /// Trusts `folder` while its config has `stamp`; false when the list
    /// is full or the path cannot be written down.
    pub fn add(&mut self, folder: &Path, stamp: &str) -> bool {
        let Some(p) = folder.to_str() else {
            return false;
        };
        if self.0.len() >= MAX_TRUSTED_ENTRIES && !self.0.contains_key(p) {
            return false;
        }
        self.0.insert(p.to_owned(), stamp.to_owned());
        true
    }

    /// Adds `folder` to the list on the disk, which another screen may
    /// have written since, and to this one.
    ///
    /// # Errors
    /// When the state folder cannot be written.
    pub fn add_and_save(&mut self, state: &Path, folder: &Path, stamp: &str) -> io::Result<()> {
        let mut on_disk = Self::load(state);
        for (folder, stamp) in std::mem::take(&mut self.0) {
            on_disk.0.entry(folder).or_insert(stamp);
        }
        *self = on_disk;
        if !self.add(folder, stamp) {
            return Ok(());
        }
        let file = TrustedFile {
            v: VERSION,
            trusted: self.0.clone(),
        };
        files::replace(
            state,
            TRUSTED,
            &serde_json::to_vec(&file).unwrap_or_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::files::testing::Temp;

    fn abs(p: &str) -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        p.split('/')
            .filter(|c| !c.is_empty())
            .fold(PathBuf::from(root), |acc, c| acc.join(c))
    }

    fn row(path: &str, read: ReadState) -> Kept {
        Kept {
            path: abs(path),
            main: None,
            facts: RepoFacts {
                head: HeadFact::Branch("main".into()),
                follows: Some("origin/main".into()),
                ahead_behind: Some((1, 2)),
                staged: 3,
                changed: 4,
                untracked: 5,
                conflicts: 6,
                stashes: 7,
                paths: vec![PathFact {
                    path: "a b".into(),
                    change: Change::Conflict,
                }],
                last_commit: Some(CommitFact {
                    short: "0123456789ab".into(),
                    at_ms: 8,
                    author: "Dana".into(),
                    subject: "s".into(),
                }),
                midway: Midway {
                    rebase: true,
                    ..Midway::default()
                },
                last_fetch_ms: Some(9),
                github: Some("o/n".into()),
                has_remote: true,
                ..repo::unread(read)
            },
            index_ms: Some(10),
            stamps: [Some(1), None, Some(3), None],
        }
    }

    // Broken, rows would come back with other numbers than were read, or
    // as if they were new.
    #[test]
    fn kept_answers_come_back_as_kept() {
        let t = Temp::new("keep");
        let mut tree = row("code/w", ReadState::Fresh(77));
        tree.main = Some(abs("code/one"));
        let rows = [
            row("code/one", ReadState::Fresh(77)),
            tree.clone(),
            row("code/odd", ReadState::NotPlain(vec![])),
            row("code/new", ReadState::Waiting),
        ];
        save(t.path(), &rows).expect("written");
        tree.facts.read = ReadState::Kept(77);
        assert_eq!(load(t.path()), [row("code/one", ReadState::Kept(77)), tree]);
    }

    // Broken, a file changed by another program would end the screen, or
    // bring control characters and wild numbers on it.
    #[test]
    fn a_strange_file_is_ignored() {
        let t = Temp::new("keep2");
        assert!(load(t.path()).is_empty());
        for bad in ["", "{", "[]", r#"{"v":2,"repos":[]}"#, r#"{"v":1}"#] {
            t.file(CACHE, bad);
            assert!(load(t.path()).is_empty(), "{bad}");
        }
        let one = String::from_utf8(text_of(&[row("a", ReadState::Fresh(1))])).expect("text");
        let hostile = one
            .replace("\"main\"", "\"ma\\u001b\\u202ein\"")
            .replace("\"o/n\"", "\"o/n --web\"");
        let k = parse(hostile.as_bytes()).expect("parsed");
        assert_eq!(k[0].facts.head, HeadFact::Branch("main".into()));
        assert_eq!(k[0].facts.github, None);
        let wild = one.replace("[3,4,5,6,7]", "[4294967295,4,5,6,7]");
        assert_ne!(wild, one);
        assert!(parse(wild.as_bytes()).expect("parsed").is_empty());
        let relative = one.replace(&serde_json::to_string(&abs("a")).expect("text"), "\"a\"");
        assert_ne!(relative, one);
        assert!(parse(relative.as_bytes()).expect("parsed").is_empty());
    }

    // Broken, the file would grow without end.
    #[test]
    fn the_file_stays_small() {
        let mut big = row("a", ReadState::Fresh(1));
        big.facts.paths = vec![
            PathFact {
                path: "p".repeat(4_000),
                change: Change::Changed,
            };
            200
        ];
        let rows = vec![big; 300];
        let bytes = text_of(&rows);
        assert!(bytes.len() <= MAX_CACHE);
        let back = parse(&bytes).expect("parsed");
        assert_eq!(back.len(), 300);
        assert!(back[0].facts.paths.is_empty());
    }

    // Broken, rows of a location the person removed would come back.
    #[test]
    fn only_rows_of_the_locations_come_back() {
        let k = row("code/one", ReadState::Kept(1));
        assert_eq!(found(&k, &[abs("srv")]), None);
        let f = found(&k, &[abs("srv"), abs("code")]).expect("a row");
        assert_eq!((f.location, f.repo.linked), (Some(1), false));
        let mut tree = row("far/w", ReadState::Kept(1));
        tree.main = Some(abs("code/one"));
        let w = found(&tree, &[abs("code")]).expect("a row");
        assert_eq!((w.location, w.main_id), (None, Some(f.id)));
    }

    // Broken, trust would outlive a change of the config, be lost when two
    // screens are open, or be readable by others.
    #[test]
    fn the_trusted_list() {
        let t = Temp::new("trust");
        let mut a = Trusted::load(t.path());
        let mut b = a.clone();
        a.add_and_save(t.path(), &abs("one"), "s1")
            .expect("written");
        b.add_and_save(t.path(), &abs("two"), "s2")
            .expect("written");
        let now = Trusted::load(t.path());
        assert_eq!(now.stamp(&abs("one")), Some("s1"));
        assert_eq!(now.stamp(&abs("two")), Some("s2"));
        assert_eq!(now.stamp(&abs("three")), None);
        b.add_and_save(t.path(), &abs("one"), "s3")
            .expect("written");
        assert_eq!(Trusted::load(t.path()).stamp(&abs("one")), Some("s3"));
        assert_eq!(Trusted::parse(b"{\"v\":9,\"trusted\":{}}"), None);
        let odd = Trusted::parse(b"{\"v\":1,\"trusted\":{\"rel\":\"s\"}}");
        assert_eq!(odd, Some(Trusted::default()));
    }
}
