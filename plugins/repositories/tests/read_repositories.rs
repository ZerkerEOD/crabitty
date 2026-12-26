//! The reading side over real repositories, which the test makes with the
//! system's git in a temporary folder when it runs. Only the product's
//! command line and `gh` are doubles. Without git the tests say so and
//! end.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crabitty_gitread::run::{Finder, Git as Program};
use crabitty_gitread::status::Change;
use crabitty_plugin_repositories::model::{HeadFact, Node, NodeKind, ReadState, Snapshot};
use crabitty_plugin_repositories::scan::git::SystemGit;
use crabitty_plugin_repositories::scan::proc::{Output, Stop};
use crabitty_plugin_repositories::scan::queue::Pace;
use crabitty_plugin_repositories::settings::Settings;
use crabitty_plugin_repositories::store::outside::Outside;
use crabitty_plugin_repositories::store::{Parts, Store};

#[cfg(target_os = "macos")]
#[path = "read_support/on_a_mac.rs"]
mod on_a_mac;

/// The product's command line and `gh` are not there.
struct Nothing;

impl Outside for Nothing {
    fn look(&self) {}
    fn product(&self, _: &[OsString], _: Duration, _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        Err(Stop::NotFound)
    }
    fn gh(&self, _: &[OsString], _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        Err(Stop::NotFound)
    }
}

/// A folder with a home and a state folder of its own, removed at the end.
struct Place {
    dir: PathBuf,
    git: Program,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Place {
    fn new() -> Option<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let first = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let Some(git) = (Finder { first, fixed: None }).find() else {
            println!("SKIPPED: no git on this computer, so no repository could be made");
            return None;
        };
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("reporeal-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The temporary folder is behind a link on macOS.
        let real = std::fs::canonicalize(&dir).unwrap();
        let text = real.to_str().unwrap();
        let place = Self {
            dir: PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text)),
            git,
        };
        for d in ["home", "code"] {
            place.folder(d);
        }
        Some(place)
    }

    fn at(&self, name: &str) -> PathBuf {
        name.split('/').fold(self.dir.clone(), |p, c| p.join(c))
    }

    fn folder(&self, name: &str) -> PathBuf {
        let p = self.at(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Runs git as a person would; whether it ended well, and what it
    /// said.
    fn person(&self, folder: &Path, args: &[&str]) -> (bool, String) {
        let mut c = Command::new(&self.git.program);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                c.env_remove(name);
            }
        }
        let out = c
            .current_dir(folder)
            .args(args)
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.at("home"))
            .env("USERPROFILE", self.at("home"))
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "An Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "A Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .output()
            .expect("git starts");
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status.success(), said.into_owned())
    }

    fn git(&self, folder: &Path, args: &[&str]) {
        let (ok, said) = self.person(folder, args);
        assert!(ok, "git {args:?}: {said}");
    }

    /// A repository on `main` with one commit of the file `one`.
    fn repository(&self, name: &str) -> PathBuf {
        let root = self.folder(name);
        self.git(&root, &["init", "--quiet"]);
        self.git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        write(&root, "one", "first\n");
        self.commit(&root, "The first commit");
        root
    }

    fn commit(&self, root: &Path, message: &str) {
        self.git(root, &["add", "--all"]);
        self.git(root, &["commit", "--quiet", "--message", message]);
    }

    fn start(&self, folders: Vec<PathBuf>) -> Store {
        let state = Some(self.at("state"));
        let home = Some(self.at("home"));
        Store::start_with(
            Settings {
                folders,
                agents_on: false,
                history_on: false,
                github: false,
                ..Settings::default()
            },
            Box::new(|| {}),
            Parts {
                git: Arc::new(SystemGit::new(state.clone(), home.clone())),
                outside: Arc::new(Nothing),
                state,
                home,
                settings_folder: None,
                host: None,
                workers: 2,
                pace: Pace::default(),
            },
        )
    }
}

fn write(root: &Path, file: &str, text: &str) {
    std::fs::write(root.join(file), text).unwrap();
}

/// Waits until the folders and every row are read.
fn read(store: &Store) -> Arc<Snapshot> {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let s = store.snapshot();
        let waiting = |n: &Node| {
            n.repo
                .as_ref()
                .is_some_and(|r| matches!(r.read, ReadState::Waiting | ReadState::Kept(_)))
        };
        if !s.reading && s.read_at_ms.is_some() && !s.nodes.iter().any(waiting) {
            return s;
        }
        assert!(Instant::now() < until, "not read in time: {:#?}", s.nodes);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The last read, once `ready` says that it has what is waited for.
fn read_until(store: &Store, what: &str, ready: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let s = read(store);
        if ready(&s) {
            return s;
        }
        assert!(
            Instant::now() < until,
            "waited in vain: {what}: {:#?}",
            s.nodes
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn row<'a>(s: &'a Snapshot, name: &str) -> &'a Node {
    s.nodes
        .iter()
        .find(|n| n.name == name)
        .unwrap_or_else(|| panic!("no row {name}: {:#?}", s.nodes))
}

// Broken, the numbers on a row would not be those git gives.
#[test]
fn each_state_of_a_repository() {
    let Some(p) = Place::new() else { return };
    p.repository("code/clean");

    let busy = p.repository("code/busy");
    write(&busy, "one", "for later\n");
    p.git(&busy, &["stash", "push", "--quiet"]);
    write(&busy, "two", "x\n");
    p.git(&busy, &["add", "two"]);
    write(&busy, "one", "changed\n");
    write(&busy, "three", "x\n");
    write(&busy, "four", "x\n");

    let fight = p.repository("code/fight");
    p.git(&fight, &["checkout", "--quiet", "-b", "other"]);
    write(&fight, "one", "theirs\n");
    p.commit(&fight, "Theirs");
    p.git(&fight, &["checkout", "--quiet", "main"]);
    write(&fight, "one", "ours\n");
    p.commit(&fight, "Ours");
    let (ok, _) = p.person(&fight, &["merge", "other"]);
    assert!(!ok, "the merge was to stop");

    let loose = p.repository("code/loose");
    p.git(&loose, &["checkout", "--quiet", "--detach"]);

    // One follows a branch and is ahead of it, one has a remote and a
    // branch that follows nothing.
    p.git(&p.dir, &["clone", "--quiet", "code/clean", "code/ahead"]);
    let ahead = p.at("code/ahead");
    write(&ahead, "two", "x\n");
    p.commit(&ahead, "Not pushed");
    p.git(&p.dir, &["clone", "--quiet", "code/clean", "code/alone"]);
    let alone = p.at("code/alone");
    p.git(&alone, &["checkout", "--quiet", "--no-track", "-b", "mine"]);

    let store = p.start(vec![p.at("code")]);
    let s = read(&store);
    assert_eq!(s.totals.repositories, 6);
    assert!(s.git_found && s.notes.is_empty(), "{:?}", s.notes);
    let facts = |name: &str| {
        let r = row(&s, name).repo.clone().unwrap();
        assert!(
            matches!(r.read, ReadState::Fresh(_)),
            "{name}: {:?}",
            r.read
        );
        r
    };

    let r = facts("clean");
    assert_eq!(r.head, HeadFact::Branch("main".into()));
    assert!(!r.has_changes() && !r.not_pushed() && !r.has_remote);
    let c = r.last_commit.unwrap();
    assert_eq!(
        (c.subject.as_str(), c.author.as_str()),
        ("The first commit", "An Author")
    );

    let r = facts("busy");
    assert_eq!((r.staged, r.changed, r.untracked, r.stashes), (1, 1, 2, 1));
    let change = |f: &str| r.paths.iter().find(|p| p.path == f).map(|p| p.change);
    assert_eq!(change("one"), Some(Change::Changed));
    assert_eq!(change("two"), Some(Change::Staged));
    assert_eq!(change("three"), Some(Change::Untracked));

    let r = facts("fight");
    assert_eq!(r.conflicts, 1);
    assert!(r.midway.merge);

    let r = facts("loose");
    let HeadFact::Detached(at) = &r.head else {
        panic!("{:?}", r.head);
    };
    assert_eq!(*at, r.last_commit.unwrap().short);

    let r = facts("ahead");
    assert_eq!(r.follows.as_deref(), Some("origin/main"));
    assert!(r.ahead_behind == Some((1, 0)) && r.not_pushed());

    let r = facts("alone");
    assert_eq!((r.follows.as_deref(), r.ahead_behind), (None, None));
    assert!(r.has_remote && r.not_pushed());

    assert_eq!((s.totals.with_changes, s.totals.not_pushed), (2, 2));

    // The details have the commits, newest first.
    store.want_details(&ahead);
    let until = Instant::now() + Duration::from_secs(30);
    let commits = loop {
        if let Some(c) = store.details().and_then(|d| d.commits.clone()) {
            break c;
        }
        assert!(Instant::now() < until, "no commits");
        std::thread::sleep(Duration::from_millis(10));
    };
    let subjects: Vec<&str> = commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["Not pushed", "The first commit"]);
}

// Broken, a worktree would be missing or stand apart from its repository,
// a repository would show twice, or the tree would be a staircase.
#[test]
fn worktrees_groups_and_two_locations() {
    let Some(p) = Place::new() else { return };
    let app = p.repository("code/shell/app");
    p.repository("code/shell/web");
    p.repository("code/fin/bank");
    let inside = p.at("code/trees/inside");
    let outside = p.at("far/outside");
    for (dir, branch) in [(&inside, "in"), (&outside, "out")] {
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        p.git(
            &app,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                dir.to_str().unwrap(),
            ],
        );
    }
    write(&outside, "new", "x\n");

    // `code/shell` is a location too, and the first one counts.
    let store = p.start(vec![p.at("code/shell"), p.at("code")]);
    let s = read_until(&store, "the worktree elsewhere", |s| {
        s.nodes.iter().any(|n| n.name == "outside")
    });
    assert_eq!(s.totals.repositories, 3);
    for name in ["app", "web", "inside", "outside"] {
        let n = s.nodes.iter().filter(|n| n.name.ends_with(name)).count();
        assert_eq!(n, 1, "{name}");
    }
    let main = row(&s, "app");
    assert_eq!(
        (main.kind, main.parent),
        (NodeKind::Repository, Some(s.roots[0]))
    );
    for (name, branch) in [("inside", "in"), ("outside", "out")] {
        let n = row(&s, name);
        assert_eq!((n.kind, n.parent), (NodeKind::Worktree, Some(main.id)));
        let r = n.repo.as_ref().unwrap();
        assert_eq!(r.head, HeadFact::Branch(branch.into()));
        assert!(matches!(r.read, ReadState::Fresh(_)), "{:?}", r.read);
    }
    assert_eq!(row(&s, "inside").worktree_of, None);
    let of = row(&s, "outside").worktree_of.as_ref().unwrap();
    assert_eq!(
        std::fs::canonicalize(of).unwrap(),
        std::fs::canonicalize(&app).unwrap()
    );
    assert_eq!(row(&s, "outside").repo.as_ref().unwrap().untracked, 1);
    // `fin` holds one repository and is only the beginning of its name.
    let folded = format!("fin{}bank", std::path::MAIN_SEPARATOR);
    assert_eq!(row(&s, &folded).parent, Some(s.roots[1]));
    assert!(!s.nodes.iter().any(|n| n.name == "fin"));
}

/// A program that leaves `marker` behind, and its path as git's config
/// takes it.
fn trap(p: &Place, name: &str, marker: &Path) -> String {
    let slashes = |p: &Path| p.to_str().unwrap().replace('\\', "/");
    let script = p.at(name);
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho ran >> '{}'\ncat\n", slashes(marker)),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    slashes(&script)
}

// Broken, a repository could have git start a program of its choosing
// without a word when the screen opens.
#[test]
fn a_program_named_by_the_repository_waits_for_the_person() {
    let Some(p) = Place::new() else { return };
    let odd = p.repository("code/odd");
    let marker = p.at("marker");
    let script = trap(&p, "filter.sh", &marker);
    p.git(&odd, &["config", "filter.f.clean", &script]);
    write(&odd, ".gitattributes", "* filter=f\n");
    // As long as before: git has to look at the content, through the filter.
    write(&odd, "one", "FIRST\n");
    // The person's own git does run it: the test's program works.
    p.git(&odd, &["status"]);
    assert!(marker.exists(), "the program never worked");
    std::fs::remove_file(&marker).unwrap();

    let store = p.start(vec![p.at("code")]);
    let s = read(&store);
    let r = row(&s, "odd").repo.as_ref().unwrap();
    assert_eq!(r.read, ReadState::NotPlain(vec!["filter.f.clean".into()]));
    assert_eq!(r.head, HeadFact::Branch("main".into()));
    assert!(!marker.exists(), "it ran before the person said anything");

    store.read_not_plain(&odd, false);
    let s = read_until(&store, "the read", |s| {
        matches!(
            row(s, "odd").repo.as_ref().unwrap().read,
            ReadState::Fresh(_)
        )
    });
    let r = row(&s, "odd").repo.as_ref().unwrap();
    assert_eq!((r.changed, r.untracked), (1, 1));
}

// Broken, every repository with a hooks folder of its own (husky's, for
// one) or a file-system monitor would ask first, or would be read with
// them running.
#[test]
fn a_hooks_folder_and_a_monitor_neither_ask_nor_run() {
    let Some(p) = Place::new() else { return };
    let web = p.repository("code/web");
    let (hook, monitor) = (p.at("hook-ran"), p.at("monitor-ran"));
    for name in ["post-index-change", "reference-transaction"] {
        trap(&p, &format!("code/web/.husky/_/{name}"), &hook);
    }
    let script = trap(&p, "monitor.sh", &monitor);
    p.git(&web, &["config", "core.hooksPath", ".husky/_"]);
    p.git(&web, &["config", "core.fsmonitor", &script]);
    write(&web, "one", "FIRST\n");
    for marker in [&hook, &monitor] {
        let _ = std::fs::remove_file(marker);
    }

    let store = p.start(vec![p.at("code")]);
    let s = read(&store);
    let r = row(&s, "web").repo.as_ref().unwrap();
    assert!(matches!(r.read, ReadState::Fresh(_)), "{:?}", r.read);
    assert_eq!((r.changed, r.untracked), (1, 1));
    drop(store);
    assert!(!hook.exists(), "a hook of the repository ran");
    assert!(!monitor.exists(), "the repository's monitor ran");

    // Both work where nobody keeps them from running.
    p.person(&web, &["status"]);
    p.person(&web, &["update-ref", "refs/heads/other", "HEAD"]);
    assert!(hook.exists(), "the hook never worked");
    println!("OBSERVED: git itself ran the monitor: {}", monitor.exists());
}

// Broken, one closed folder would hide everything beside it, or a link
// that points back up would be followed for ever.
#[cfg(unix)]
#[test]
fn a_closed_folder_and_a_link_loop() {
    use std::os::unix::fs::PermissionsExt;
    let Some(p) = Place::new() else { return };
    let one = p.repository("code/one");
    std::os::unix::fs::symlink(p.at("code"), p.folder("code/group").join("loop")).unwrap();
    std::os::unix::fs::symlink(&one, p.at("code/again")).unwrap();
    let closed = p.folder("code/closed");
    let set = |m| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(m)).unwrap();
    set(0o000);
    let may_read = std::fs::read_dir(&closed).is_ok();
    let store = p.start(vec![p.at("code")]);
    let s = read(&store);
    set(0o700);
    assert_eq!(s.totals.repositories, 1);
    assert!(matches!(
        row(&s, "one").repo.as_ref().unwrap().read,
        ReadState::Fresh(_)
    ));
    if may_read {
        println!("SKIPPED: this account may read every folder, so none is closed to it");
    } else {
        assert_eq!(s.notes.len(), 1, "{:?}", s.notes);
        assert!(s.notes[0].contains("closed"));
    }
}

/// What only Windows has: names without regard to case, drives, and paths
/// past the length its older calls allow.
#[cfg(windows)]
mod windows {
    use super::*;

    fn fresh(s: &Snapshot, name: &str) -> bool {
        let r = &row(s, name).repo;
        r.as_ref()
            .is_some_and(|r| matches!(r.read, ReadState::Fresh(_)))
    }

    // Broken, a location typed in other letters than the disk has would
    // show every repository twice, or lose its worktrees.
    #[test]
    fn a_location_in_other_letters_is_the_same_one() {
        let Some(p) = Place::new() else { return };
        let app = p.repository("code/App");
        p.git(
            &app,
            &["worktree", "add", "--quiet", "-b", "side", "../Side"],
        );
        let loud = PathBuf::from(p.at("code").to_str().unwrap().to_uppercase());
        let store = p.start(vec![loud, p.at("code")]);
        let s = read_until(&store, "the worktree", |s| {
            s.nodes.iter().any(|n| n.kind == NodeKind::Worktree)
        });
        for n in &s.nodes {
            println!("OBSERVED: {:?} {} {}", n.kind, n.name, n.path.display());
        }
        assert_eq!(s.totals.repositories, 1);
        let worktrees = s.nodes.iter().filter(|n| n.kind == NodeKind::Worktree);
        assert_eq!(worktrees.count(), 1);
        assert_eq!(row(&s, "Side").parent, Some(row(&s, "App").id));
        assert!(fresh(&s, "App") && fresh(&s, "Side"), "{:#?}", s.nodes);
    }

    /// A drive letter that stands for a folder, given back at the end.
    struct Drive(String);

    impl Drive {
        fn over(folder: &Path) -> Option<Self> {
            for d in ('F'..='Z').rev() {
                let d = format!("{d}:");
                if Path::new(&format!(r"{d}\")).exists() {
                    continue;
                }
                let made = Command::new("subst").arg(&d).arg(folder).status();
                if made.is_ok_and(|s| s.success()) {
                    return Some(Self(d));
                }
            }
            None
        }
    }

    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = Command::new("subst").args([&self.0, "/D"]).status();
        }
    }

    // Broken, a whole drive could not be a location: its path has no last
    // name, and its separator belongs to it.
    #[test]
    fn a_location_on_a_drive_root() {
        let Some(p) = Place::new() else { return };
        let app = p.repository("code/app");
        write(&app, "new", "x\n");
        p.repository("code/shell/web");
        p.repository("code/shell/api");
        let Some(drive) = Drive::over(&p.at("code")) else {
            println!("SKIPPED: no drive letter could be made with subst");
            return;
        };
        let root = PathBuf::from(format!(r"{}\", drive.0));
        println!("OBSERVED: the location {}", root.display());
        let store = p.start(vec![root.clone()]);
        let s = read(&store);
        for n in &s.nodes {
            println!("OBSERVED: {:?} {} {}", n.kind, n.name, n.path.display());
        }
        assert!(s.notes.is_empty(), "{:?}", s.notes);
        assert_eq!(s.totals.repositories, 3);
        assert_eq!(s.nodes.iter().filter(|n| n.name.is_empty()).count(), 0);
        assert_eq!(row(&s, "app").parent, Some(s.roots[0]));
        assert_eq!(row(&s, "app").path, root.join("app"));
        assert!(fresh(&s, "app") && fresh(&s, "web"), "{:#?}", s.nodes);
        assert_eq!(row(&s, "app").repo.as_ref().unwrap().untracked, 1);
    }

    // Broken, one repository deep in the folders would be missing without
    // a word, or would keep the others from being read. Whether git itself
    // reads it is the system's and git's affair; the branch comes without
    // git.
    #[test]
    fn a_path_of_more_than_260_characters() {
        let Some(p) = Place::new() else { return };
        p.repository("code/near");
        let far = p
            .at("code")
            .join("a".repeat(120))
            .join("b".repeat(120))
            .join("far");
        let git = far.join(".git");
        for d in ["objects", "refs/heads"] {
            std::fs::create_dir_all(git.join(d)).unwrap();
        }
        write(&git, "HEAD", "ref: refs/heads/deep\n");
        write(
            &git,
            "config",
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        );
        assert!(far.as_os_str().len() > 260);
        let store = p.start(vec![p.at("code")]);
        let s = read(&store);
        assert!(fresh(&s, "near"), "{:#?}", s.nodes);
        let n = s
            .nodes
            .iter()
            .find(|n| n.name.ends_with("far"))
            .unwrap_or_else(|| panic!("it is missing: {:?}", s.notes));
        let r = n.repo.as_ref().unwrap();
        println!(
            "OBSERVED: {} characters: {:?}",
            far.as_os_str().len(),
            r.read
        );
        assert_eq!(r.head, HeadFact::Branch("deep".into()));
    }
}

/// The agents plugin with one working run in one folder.
#[cfg(unix)]
struct RunIn(PathBuf);

#[cfg(unix)]
impl Outside for RunIn {
    fn look(&self) {}
    fn product(&self, q: &[OsString], _: Duration, _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        let mut lines = vec![serde_json::json!({"v": 1, "type": "status", "state": "on"})];
        if q.iter().any(|w| w == "runs") {
            lines.push(serde_json::json!({
                "v": 1, "type": "run", "id": "r", "agent": "claude", "title": "Claude Code",
                "cwd": self.0.to_str().unwrap(), "started_ms": 10, "changed_ms": 20,
                "state": "working",
            }));
        }
        let count = lines.len() - 1;
        lines.push(serde_json::json!({"v": 1, "type": "end", "count": count}));
        let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
        Ok(Output {
            code: Some(0),
            out: lines.join("\n").into_bytes(),
            err: Vec::new(),
        })
    }
    fn gh(&self, _: &[OsString], _: &dyn Fn() -> bool) -> Result<Output, Stop> {
        Err(Stop::NotFound)
    }
}

// Broken, an agent started in the folder that holds several repositories
// would count for the whole location when the location is written through a
// link, and a row asked for as the system says it would have no details.
#[cfg(unix)]
#[test]
fn a_location_through_a_link_and_folders_as_the_system_says_them() {
    let Some(p) = Place::new() else { return };
    let app = p.repository("code/shell/app");
    p.repository("code/shell/web");
    p.repository("code/other");
    let link = p.at("link");
    std::os::unix::fs::symlink(p.at("code"), &link).unwrap();
    // `Place` has the real path of its folder, as an agent says it.
    let shell = p.at("code/shell");
    let (state, home) = (Some(p.at("state")), Some(p.at("home")));
    let store = Store::start_with(
        Settings {
            folders: vec![link.clone()],
            agents_on: true,
            history_on: false,
            github: false,
            ..Settings::default()
        },
        Box::new(|| {}),
        Parts {
            git: Arc::new(SystemGit::new(state.clone(), home.clone())),
            outside: Arc::new(RunIn(shell.clone())),
            state,
            home,
            settings_folder: None,
            host: None,
            workers: 2,
            pace: Pace::default(),
        },
    );
    let s = read_until(&store, "the run", |s| {
        s.nodes.iter().any(|n| !n.runs.is_empty())
    });
    let on: Vec<&str> = s
        .nodes
        .iter()
        .filter(|n| !n.runs.is_empty())
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(on, ["shell"], "the rows that show the run");
    assert_eq!(row(&s, "shell").path, link.join("shell"));

    store.want_details(&app);
    let until = Instant::now() + Duration::from_secs(30);
    let details = loop {
        if let Some(d) = store.details().filter(|d| d.commits.is_some()) {
            break d;
        }
        assert!(Instant::now() < until, "no details");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        (&details.path, details.commits.as_ref().unwrap().len()),
        (&app, 1)
    );

    store.want_activity(Some(&shell), true);
    let page = loop {
        if let Some(a) = store.activity().filter(|a| a.complete) {
            break a;
        }
        assert!(Instant::now() < until, "no activity page");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(page.scope.as_ref(), Some(&shell));
    assert_eq!(page.commits_per_day.iter().sum::<u32>(), 2);
}
