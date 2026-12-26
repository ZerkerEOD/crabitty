//! Reading locations: folders, level by level, down to the repositories
//! and worktrees in them ([`Walk`]). The parts of the reading side that
//! know no thread and no timer are modules of this one: text and paths,
//! the screen's files, running programs, asking about one repository, the
//! order in which repositories are read, and laying out the rows.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crabitty_gitread::find::{DotGit, Repo};

#[path = "read/arrange.rs"]
pub mod arrange;
#[path = "read/files.rs"]
pub mod files;
#[doc(hidden)]
#[path = "read/fuzzing.rs"]
pub mod fuzzing;
#[path = "read/git.rs"]
pub mod git;
#[path = "read/paths.rs"]
pub mod paths;
#[path = "read/proc.rs"]
pub mod proc;
#[path = "read/queue.rs"]
pub mod queue;
#[path = "read/repo.rs"]
pub mod repo;
#[path = "read/text.rs"]
pub mod text;

use git::Git;

/// Most repositories one read keeps.
pub const MAX_REPOSITORIES: usize = 5_000;
/// Most folder entries one read looks at.
pub const MAX_ENTRIES: usize = 200_000;
/// Most folders that could not be read named in [`Walked::unreadable`].
const MAX_NAMED: usize = 3;

/// A repository or worktree that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Where it is.
    pub repo: Repo,
    /// The key of the folder it really is (links followed): what tells
    /// two ways to one repository from two repositories.
    pub id: PathBuf,
    /// The key of the shared git folder: one for a repository and all its
    /// worktrees.
    pub shared: PathBuf,
    /// The location it was found under; `None` for a worktree that only
    /// its repository's own list names.
    pub location: Option<usize>,
    /// For a worktree: the main repository's folder.
    pub main: Option<PathBuf>,
    /// For a worktree: the main repository's [`Found::id`].
    pub main_id: Option<PathBuf>,
}

impl Found {
    /// Describes `repo`, found under `location`.
    #[must_use]
    pub fn new(repo: Repo, location: Option<usize>) -> Self {
        let main = repo.linked.then(|| main_folder(&repo.common_dir));
        Self {
            id: paths::real_key(&repo.root),
            shared: paths::real_key(&repo.common_dir),
            main_id: main.as_deref().map(paths::real_key),
            main,
            location,
            repo,
        }
    }
}

/// The main work tree of a shared git folder: the folder that holds
/// `.git`, or the git folder itself when it is bare.
fn main_folder(common: &Path) -> PathBuf {
    match (common.file_name(), common.parent()) {
        (Some(n), Some(p)) if paths::same_name(n, ".git") => p.to_path_buf(),
        _ => common.to_path_buf(),
    }
}

/// Why a read stopped before its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// [`MAX_REPOSITORIES`].
    Repositories,
    /// [`MAX_ENTRIES`].
    Entries,
}

/// What a read of the locations found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Walked {
    /// The repositories and worktrees, by location, level by level.
    pub repos: Vec<Found>,
    /// The key each location really is, in the order of the setting.
    pub location_ids: Vec<PathBuf>,
    /// Locations that are not there, are not folders or cannot be read.
    pub missing: Vec<PathBuf>,
    /// The first folders that could not be read.
    pub unreadable: Vec<PathBuf>,
    /// How many could not be read.
    pub unreadable_count: usize,
    /// The limit that was hit.
    pub stopped: Option<Limit>,
}

impl Walked {
    /// Plain sentences for the foot line.
    #[must_use]
    pub fn notes(&self, home: Option<&Path>) -> Vec<String> {
        let mut out = Vec::new();
        for m in &self.missing {
            out.push(format!(
                "The location {} is not there or cannot be read.",
                paths::shown(m, home)
            ));
        }
        match self.unreadable_count {
            0 => {}
            1 => out.push(format!(
                "One folder could not be read: {}.",
                self.unreadable
                    .first()
                    .map(|p| paths::shown(p, home))
                    .unwrap_or_default()
            )),
            n => {
                let named: Vec<String> = self
                    .unreadable
                    .iter()
                    .map(|p| paths::shown(p, home))
                    .collect();
                let more = if n > named.len() { " and others" } else { "" };
                out.push(format!(
                    "{n} folders could not be read: {}{more}.",
                    named.join(", ")
                ));
            }
        }
        match self.stopped {
            Some(Limit::Repositories) => out.push(format!(
                "Reading stopped after {MAX_REPOSITORIES} repositories. Choose smaller locations to see the rest."
            )),
            Some(Limit::Entries) => out.push(format!(
                "Reading stopped after {MAX_ENTRIES} files and folders. Choose smaller locations, fewer levels or more names to skip."
            )),
            None => {}
        }
        out
    }
}

/// One read of every location.
pub struct Walk<'a> {
    /// Who tells a repository from a folder.
    pub git: &'a dyn Git,
    /// Folder levels read below a location.
    pub depth: u8,
    /// Folder names never entered.
    pub skip: &'a [String],
    /// Asked for every folder: true ends the read.
    pub cancelled: &'a dyn Fn() -> bool,
    /// [`MAX_REPOSITORIES`], less in tests.
    pub max_repositories: usize,
    /// [`MAX_ENTRIES`], less in tests.
    pub max_entries: usize,
}

impl Walk<'_> {
    /// Reads `locations` in order; `after_each` gets what is known after
    /// each one. `None` when it was cancelled.
    pub fn run(
        &self,
        locations: &[PathBuf],
        after_each: &mut dyn FnMut(&Walked),
    ) -> Option<Walked> {
        let mut out = Walked {
            location_ids: locations.iter().map(|l| paths::real_key(l)).collect(),
            ..Walked::default()
        };
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut entries = 0usize;
        for (i, l) in locations.iter().enumerate() {
            // The location itself may be a link; those below it are not
            // followed.
            if !std::fs::metadata(l).is_ok_and(|m| m.is_dir()) {
                out.missing.push(l.clone());
                continue;
            }
            self.location(i, l, &mut out, &mut seen, &mut entries)?;
            after_each(&out);
            if out.stopped.is_some() {
                break;
            }
        }
        Some(out)
    }

    fn location(
        &self,
        index: usize,
        top: &Path,
        out: &mut Walked,
        seen: &mut HashSet<PathBuf>,
        entries: &mut usize,
    ) -> Option<()> {
        let mut todo: VecDeque<(PathBuf, u8)> = VecDeque::from([(top.to_path_buf(), 0)]);
        while let Some((dir, level)) = todo.pop_front() {
            if (self.cancelled)() {
                return None;
            }
            match self.git.dot_git(&dir) {
                DotGit::Dir | DotGit::Worktree { .. } => {
                    if let Some(repo) = self.git.at(&dir) {
                        let f = Found::new(repo, Some(index));
                        if !seen.contains(&f.id) {
                            if out.repos.len() >= self.max_repositories {
                                out.stopped = Some(Limit::Repositories);
                                return Some(());
                            }
                            seen.insert(f.id.clone());
                            out.repos.push(f);
                        }
                    }
                    continue;
                }
                // A submodule: it belongs to a repository.
                DotGit::Other => continue,
                DotGit::None => {}
            }
            if level >= self.depth {
                continue;
            }
            let Ok(list) = std::fs::read_dir(&dir) else {
                if level == 0 {
                    out.missing.push(dir);
                    continue;
                }
                out.unreadable_count += 1;
                if out.unreadable.len() < MAX_NAMED {
                    out.unreadable.push(dir);
                }
                continue;
            };
            let mut below = Vec::new();
            for e in list {
                *entries += 1;
                if *entries > self.max_entries {
                    out.stopped = Some(Limit::Entries);
                    return Some(());
                }
                if entries.is_multiple_of(256) && (self.cancelled)() {
                    return None;
                }
                let Ok(e) = e else { continue };
                // The entry's own kind: a link to a folder is a link.
                if !e.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let name = e.file_name();
                if name.as_encoded_bytes().starts_with(b".")
                    || self.skip.iter().any(|s| paths::same_name(&name, s))
                {
                    continue;
                }
                let path = e.path();
                if path.as_os_str().len() <= text::PATH {
                    below.push(path);
                }
            }
            below.sort();
            todo.extend(below.into_iter().map(|p| (p, level + 1)));
        }
        Some(())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::PathBuf;

    use super::files::testing::Temp;

    /// Makes a repository by hand: a `.git` folder with a `HEAD` and a
    /// config of `name=value` lines.
    pub fn repository(t: &Temp, rel: &str, branch: &str, config: &str) -> PathBuf {
        t.file(
            &format!("{rel}/.git/HEAD"),
            &format!("ref: refs/heads/{branch}\n"),
        );
        t.file(&format!("{rel}/.git/config"), config);
        t.dir(rel)
    }

    /// Makes a worktree of the repository `main` by hand.
    pub fn worktree(t: &Temp, main: &str, rel: &str, branch: &str) -> PathBuf {
        let id = rel.replace('/', "-");
        let git = format!("{main}/.git/worktrees/{id}");
        t.file(
            &format!("{git}/HEAD"),
            &format!("ref: refs/heads/{branch}\n"),
        );
        t.file(&format!("{git}/commondir"), "../..\n");
        let dir = t.dir(&git);
        t.file(
            &format!("{rel}/.git"),
            &format!("gitdir: {}\n", dir.display()),
        );
        t.dir(rel)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::files::testing::Temp;
    use super::git::testing::ByHand;
    use super::testing::{repository, worktree};
    use super::*;

    const GO_ON: &dyn Fn() -> bool = &|| false;

    fn walk<'a>(git: &'a ByHand, depth: u8, skip: &'a [String]) -> Walk<'a> {
        Walk {
            git,
            depth,
            skip,
            cancelled: GO_ON,
            max_repositories: MAX_REPOSITORIES,
            max_entries: MAX_ENTRIES,
        }
    }

    fn names(w: &Walked, top: &Path) -> Vec<String> {
        let mut n: Vec<String> = w
            .repos
            .iter()
            .map(|f| {
                f.repo
                    .root
                    .strip_prefix(top)
                    .expect("below the location")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        n.sort();
        n
    }

    // Broken, repositories would be missed, or the read would go into
    // folders the person said to skip, hidden ones, or repositories.
    #[test]
    fn finds_what_is_there_and_enters_nothing_else() {
        let t = Temp::new("walk");
        repository(&t, "code/one", "main", "");
        repository(&t, "code/one/inner", "main", "");
        repository(&t, "code/group/two", "main", "");
        repository(&t, "code/node_modules/three", "main", "");
        repository(&t, "code/.hidden/four", "main", "");
        repository(&t, "code/a/b/c/d", "main", "");
        repository(&t, "code/a/b/c/e/f", "main", "");
        t.file("code/sub/.git", "gitdir: ../one/.git/modules/sub");
        t.dir("code/sub/deeper");
        worktree(&t, "code/one", "code/trees/x", "x");
        let top = t.dir("code");
        let git = ByHand::default();
        let skip = ["node_modules".to_owned()];
        let w = walk(&git, 4, &skip)
            .run(std::slice::from_ref(&top), &mut |_| {})
            .expect("not cancelled");
        assert_eq!(names(&w, &top), ["a/b/c/d", "group/two", "one", "trees/x"]);
        let tree = w.repos.iter().find(|f| f.repo.linked).expect("a worktree");
        let main = w.repos.iter().find(|f| f.repo.root.ends_with("one"));
        assert_eq!(tree.main_id.as_ref(), main.map(|m| &m.id));
        // One level less, and the deep one is out of reach.
        let w = walk(&git, 3, &skip)
            .run(std::slice::from_ref(&top), &mut |_| {})
            .expect("not cancelled");
        assert_eq!(names(&w, &top), ["group/two", "one", "trees/x"]);
        assert_eq!((w.unreadable_count, w.stopped), (0, None));
    }

    // Broken, a repository under two locations would be counted twice, or
    // a location that is gone would end the read.
    #[test]
    fn two_locations_and_a_missing_one() {
        let t = Temp::new("walk2");
        repository(&t, "code/group/two", "main", "");
        repository(&t, "code/one", "main", "");
        let (outer, inner) = (t.dir("code"), t.dir("code/group"));
        let gone = t.path().join("gone");
        let git = ByHand::default();
        let mut steps = 0;
        let w = walk(&git, 4, &[])
            .run(&[inner, gone.clone(), outer], &mut |_| steps += 1)
            .expect("not cancelled");
        let at: Vec<Option<usize>> = w.repos.iter().map(|f| f.location).collect();
        assert_eq!(at, [Some(0), Some(2)]);
        assert_eq!(w.missing, [gone]);
        assert_eq!((steps, w.location_ids.len()), (2, 3));
        assert_eq!(w.notes(None).len(), 1);
    }

    // Broken, a link that points back up would be followed for ever, or a
    // repository reached through a link would show twice.
    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let t = Temp::new("links");
        repository(&t, "code/one", "main", "");
        let top = t.dir("code");
        std::os::unix::fs::symlink(&top, top.join("loop")).expect("a link");
        std::os::unix::fs::symlink(top.join("one"), top.join("again")).expect("a link");
        let as_link = t.path().join("link");
        std::os::unix::fs::symlink(&top, &as_link).expect("a link");
        let git = ByHand::default();
        // The location itself may be a link, and is then the same place.
        let w = walk(&git, 8, &[])
            .run(&[as_link, top], &mut |_| {})
            .expect("not cancelled");
        assert_eq!(w.repos.len(), 1);
        assert_eq!(w.location_ids[0], w.location_ids[1]);
    }

    // Broken, a folder without permission would end the read or go
    // unsaid. (An administrator may read every folder; then this says so.)
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        let t = Temp::new("closed");
        repository(&t, "code/one", "main", "");
        let closed = t.dir("code/closed");
        let set = |m| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(m)).expect("set");
        };
        set(0o000);
        if std::fs::read_dir(&closed).is_ok() {
            println!("skipping: this account may read every folder");
            set(0o700);
            return;
        }
        let git = ByHand::default();
        let w = walk(&git, 4, &[])
            .run(&[t.dir("code")], &mut |_| {})
            .expect("not cancelled");
        // As a location of its own it is marked, not counted.
        let own = walk(&git, 4, &[])
            .run(std::slice::from_ref(&closed), &mut |_| {})
            .expect("not cancelled");
        assert_eq!(
            (own.missing.as_slice(), own.unreadable_count),
            (std::slice::from_ref(&closed), 0)
        );
        set(0o700);
        assert_eq!((w.repos.len(), w.unreadable_count), (1, 1));
        assert_eq!(w.unreadable, [closed]);
        assert!(w.notes(None)[0].starts_with("One folder could not be read"));
    }

    // Broken, a huge folder would be read without end, a read would go on
    // after new settings, or a limit would be hit in silence.
    #[test]
    fn limits_and_the_end_on_request() {
        let t = Temp::new("limits");
        for i in 0..6 {
            repository(&t, &format!("code/r{i}"), "main", "");
        }
        let top = [t.dir("code")];
        let git = ByHand::default();
        let mut few = walk(&git, 4, &[]);
        few.max_repositories = 3;
        let w = few.run(&top, &mut |_| {}).expect("not cancelled");
        assert_eq!((w.repos.len(), w.stopped), (3, Some(Limit::Repositories)));
        let mut short = walk(&git, 4, &[]);
        short.max_entries = 4;
        let w = short.run(&top, &mut |_| {}).expect("not cancelled");
        assert_eq!(w.stopped, Some(Limit::Entries));
        assert_eq!(w.notes(None).len(), 1);
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 2
        };
        let mut ended = walk(&git, 4, &[]);
        ended.cancelled = &stop;
        assert_eq!(ended.run(&top, &mut |_| {}), None);
        assert_eq!(asked.get(), 3);
    }
}
