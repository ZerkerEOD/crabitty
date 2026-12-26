//! The whole way with the system's git, in repositories each test makes.
//! Without git every test says so and does nothing.

#[allow(dead_code)]
mod support;

use std::path::Path;
use std::time::{Duration, SystemTime};

use crabitty_gitread::config::{Judgement, judge_text};
use crabitty_gitread::find::{self, DotGit, Head, Repo};
use crabitty_gitread::run::{Cancel, Limits, RunError, Runner, Trust, folder_state};
use crabitty_gitread::status::{Change, Status};
use support::{Place, repo};

fn status(p: &Place, root: &Path) -> Status {
    p.runner
        .status(&repo(root), Trust::PlainOnly, Limits::STATUS)
        .unwrap()
}

fn append(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    let mut all = std::fs::read(&path).unwrap_or_default();
    all.extend_from_slice(text.as_bytes());
    std::fs::write(path, all).unwrap();
}

/// Broken, something could slip an option or a program in before git's own
/// safeguards, or a value of the repository into the command line.
#[test]
fn the_command_line_of_a_status_run() {
    let runner = Runner {
        git: crabitty_gitread::run::Git {
            program: "/usr/bin/git".into(),
        },
        empty_dir: "/state/empty".into(),
        home: "/home/a".into(),
        cancel: Cancel::never(),
    };
    let folder = std::env::temp_dir();
    assert_eq!(
        runner.status_argv(&folder),
        [
            "/usr/bin/git",
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/state/empty",
            "-c",
            "log.showSignature=false",
            "-C",
            std::path::absolute(&folder).unwrap().to_str().unwrap(),
            "-c",
            "safe.bareRepository=explicit",
            "status",
            "--porcelain=v2",
            "--branch",
            "--show-stash",
            "-z",
            "--ignore-submodules=all",
        ]
    );
}

/// Broken, a repository nobody touched would look changed, or one before
/// its first commit would be an error.
#[test]
fn clean_and_before_the_first_commit() {
    let Some(p) = Place::new() else { return };
    let root = p.unborn("new");
    let s = status(&p, &root);
    assert_eq!((s.oid, s.branch.as_deref()), (None, Some("main")));
    let r = repo(&root);
    assert_eq!(p.runner.recent(&r, Trust::PlainOnly, 5), Ok(Vec::new()));
    assert_eq!(
        p.runner.commit_times(&r, Trust::PlainOnly, 7, None),
        Ok(Vec::new())
    );

    let root = p.committed("clean");
    let s = status(&p, &root);
    assert!(s.oid.is_some());
    // No branch is followed.
    assert_eq!((s.follows, s.ahead_behind), (None, None));
    assert_eq!(
        (s.staged, s.changed, s.untracked, s.conflicts),
        (0, 0, 0, 0)
    );
    assert!(s.paths.is_empty());
}

/// Broken, the counts of a row would not be the ones `git status` shows.
#[test]
fn changed_staged_untracked_and_stashed() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    std::fs::write(root.join("one"), "stashed words\n").unwrap();
    p.git(&root, &["stash", "--quiet"]);
    std::fs::write(root.join("two"), "x\n").unwrap();
    p.git(&root, &["add", "two"]);
    append(&root, "two", "more\n");
    append(&root, "one", "more\n");
    std::fs::write(root.join("a new file"), "x\n").unwrap();
    let s = status(&p, &root);
    assert_eq!((s.staged, s.changed, s.untracked), (1, 2, 1));
    assert_eq!(s.stashes, 1);
    let change = |path: &str| {
        s.paths
            .iter()
            .find(|c| c.path == path)
            .map(|c| c.change)
            .unwrap()
    };
    assert_eq!(change("one"), Change::Changed);
    assert_eq!(change("two"), Change::StagedAndChanged);
    assert_eq!(change("a new file"), Change::Untracked);

    p.commit(&root, "more");
    p.git(&root, &["mv", "one", "renamed"]);
    let s = status(&p, &root);
    assert_eq!((s.staged, s.changed, s.untracked), (1, 0, 0));
    assert_eq!(s.paths[0].path, "renamed");
}

/// Broken, a merge that stopped would look like ordinary changes.
#[test]
fn a_conflict() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    p.git(&root, &["checkout", "--quiet", "-b", "side"]);
    std::fs::write(root.join("one"), "side\n").unwrap();
    p.commit(&root, "side");
    p.git(&root, &["checkout", "--quiet", "main"]);
    std::fs::write(root.join("one"), "main\n").unwrap();
    p.commit(&root, "main");
    assert!(!p.person(&root, &["merge", "side"]).0, "no conflict came");
    let s = status(&p, &root);
    assert_eq!(s.conflicts, 1);
    assert_eq!(s.paths[0].change, Change::Conflict);
    assert_eq!(&s.paths[0].code, b"UU");
    assert!(find::midway(&repo(&root)).merge);
}

/// Broken, a detached commit would be shown as a branch.
#[test]
fn detached() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    p.git(&root, &["checkout", "--quiet", "--detach"]);
    let s = status(&p, &root);
    assert_eq!(s.branch, None);
    assert_eq!(find::head(&repo(&root)), Head::Detached(s.oid.unwrap()));
}

/// Broken, "not pushed" and "behind" would be wrong, or a clone (whose
/// config every person has) would not be plain.
#[test]
fn ahead_and_behind_of_a_clone() {
    let Some(p) = Place::new() else { return };
    let origin = p.committed("origin");
    p.git(p.temp.path(), &["clone", "--quiet", "origin", "clone"]);
    let clone = p.temp.path().join("clone");
    std::fs::write(clone.join("mine"), "x\n").unwrap();
    p.commit(&clone, "mine 1");
    append(&clone, "mine", "y\n");
    p.commit(&clone, "mine 2");
    std::fs::write(origin.join("theirs"), "x\n").unwrap();
    p.commit(&origin, "theirs");
    p.git(&clone, &["fetch", "--quiet"]);
    let s = status(&p, &clone);
    assert_eq!(s.follows.as_deref(), Some("origin/main"));
    assert_eq!(s.ahead_behind, Some((2, 1)));
    assert!(find::stamps(&repo(&clone)).fetch_head.is_some());
}

/// Broken, worktrees would be missing or double, or a worktree's row
/// would show the branch of the main one.
#[test]
fn worktrees() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("main one");
    p.git(
        &root,
        &["worktree", "add", "--quiet", "-b", "side", "../linked"],
    );
    let linked = p.temp.path().join("linked");
    append(&linked, "one", "more\n");
    let main = repo(&root);
    let side = repo(&linked);
    assert!(side.linked && !main.linked);
    assert_eq!(side.common_dir, main.git_dir);
    assert_eq!(find::head(&side), Head::Branch("side".to_owned()));
    assert_eq!(status(&p, &linked).changed, 1);
    assert_eq!(status(&p, &root).changed, 0);
    for r in [&main, &side] {
        let list = p.runner.worktrees(r, Trust::PlainOnly).unwrap();
        let seen: Vec<_> = list
            .iter()
            .map(|l| (l.path.clone(), l.branch.as_deref(), l.bare))
            .collect();
        assert_eq!(
            seen,
            [
                (root.clone(), Some("main"), false),
                (linked.clone(), Some("side"), false),
            ]
        );
    }
}

/// Broken, a submodule or a bare repository would be read, each with a
/// config of its own that nobody judged.
#[test]
fn a_submodule_and_a_bare_repository() {
    let Some(p) = Place::new() else { return };
    p.committed("part");
    let root = p.committed("a");
    p.git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            "../part",
            "inside",
        ],
    );
    assert_eq!(find::dot_git(&root.join("inside")), DotGit::Other);
    assert_eq!(find::enclosing(&root.join("inside")), None);
    // The repository around it is read, and its config is still plain.
    // (the submodule itself is left out of the state).
    let paths: Vec<_> = status(&p, &root)
        .paths
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(paths, [".gitmodules"]);

    let bare = p.temp.path().join("bare.git");
    p.git(p.temp.path(), &["init", "--quiet", "--bare", "bare.git"]);
    assert_eq!(find::at(&bare), None);
    assert_eq!(find::enclosing(&bare), None);
    // A repository without a work tree but with worktrees: those are read.
    p.git(p.temp.path(), &["clone", "--quiet", "--bare", "a", "b.git"]);
    p.git(
        &p.temp.path().join("b.git"),
        &["worktree", "add", "--quiet", "../of-bare", "main"],
    );
    let list = p
        .runner
        .worktrees(&repo(&p.temp.path().join("of-bare")), Trust::PlainOnly)
        .unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0].bare);
    assert_eq!(list[1].branch.as_deref(), Some("main"));
}

/// Broken, the details of a repository or the activity page would show
/// wrong commits, or another person's.
#[test]
fn commits() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    append(&root, "one", "more\n");
    p.commit(&root, "The second: größer | 100 %");
    let r = repo(&root);
    let all = p.runner.recent(&r, Trust::PlainOnly, 50).unwrap();
    let subjects: Vec<_> = all.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["The second: größer | 100 %", "The first commit"]);
    assert_eq!(all[0].author, "An Author");
    assert_eq!(Some(&all[0].oid), status(&p, &root).oid.as_ref());
    assert_eq!(p.runner.recent(&r, Trust::PlainOnly, 1).unwrap().len(), 1);
    assert_eq!(p.runner.recent(&r, Trust::PlainOnly, 0), Ok(Vec::new()));

    let times = |email| {
        p.runner
            .commit_times(&r, Trust::PlainOnly, 7, email)
            .unwrap()
    };
    assert_eq!(times(None), [all[0].time, all[1].time]);
    assert_eq!(times(Some("Author@Example.com")).len(), 2);
    // The person who committed is not the author; nor is a pattern one.
    assert_eq!(times(Some("committer@example.com")).len(), 0);
    assert_eq!(times(Some(".*")).len(), 0);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(all[0].time.unsigned_abs().abs_diff(now) < 3600);
}

/// Broken, a fetch would run a program of the repository's choosing, or
/// write where the person works.
#[test]
fn fetches_that_are_refused() {
    let Some(p) = Place::new() else { return };
    let origin = p.committed("origin");
    p.git(p.temp.path(), &["clone", "--quiet", "origin", "clone"]);
    std::fs::write(origin.join("theirs"), "x\n").unwrap();
    p.commit(&origin, "theirs");
    let clone = p.temp.path().join("clone");
    let r = repo(&clone);
    // A folder on this computer is plain, but only https and ssh are
    // allowed to a fetch.
    let refs = |r: &Repo| std::fs::read(r.git_dir.join("refs/remotes/origin/main")).ok();
    let before = refs(&r);
    assert!(matches!(
        p.runner.fetch(&r, Trust::PlainOnly),
        Err(RunError::Failed { code: Some(_), .. })
    ));
    assert_eq!(refs(&r), before);

    // Trust does not loosen the rules for fetching.
    append(
        &clone,
        ".git/config",
        "[remote \"origin\"]\n\tuploadpack = x\n",
    );
    assert_eq!(
        p.runner.fetch(&r, Trust::Person),
        Err(RunError::NotPlain(vec![
            "remote.origin.uploadpack".to_owned()
        ]))
    );

    // Nothing to fetch from.
    let alone = p.committed("alone");
    assert!(matches!(
        p.runner.fetch(&repo(&alone), Trust::PlainOnly),
        Err(RunError::Failed { code: None, .. })
    ));
    // A name that would be an option.
    append(
        &alone,
        ".git/config",
        "[remote \"--all\"]\n\turl = https://example.com/a\n[branch \"main\"]\n\tremote = --all\n",
    );
    assert!(matches!(
        p.runner.fetch(&repo(&alone), Trust::PlainOnly),
        Err(RunError::Failed { code: None, .. })
    ));
}

/// The plugin host's one call. Broken, a pane would show nothing, or a
/// state for a repository whose config names a program.
#[test]
fn the_state_of_a_folder() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    std::fs::create_dir(root.join("deep")).unwrap();
    let state = folder_state(&p.runner, &root.join("deep"), Limits::HOST).unwrap();
    assert_eq!(state.repo.root, root);
    assert_eq!(state.head, Head::Branch("main".to_owned()));
    assert_eq!(state.judgement, Judgement::Plain);
    assert!(state.status.is_some() && state.error.is_none());

    append(&root, ".git/config", "[pager]\n\tstatus = x\n");
    let state = folder_state(&p.runner, &root, Limits::HOST).unwrap();
    assert_eq!(state.head, Head::Branch("main".to_owned()));
    assert_eq!(
        state.judgement,
        Judgement::NotPlain {
            keys: vec!["pager.status".to_owned()]
        }
    );
    assert!(state.status.is_none() && state.error.is_none());
    assert!(folder_state(&p.runner, p.temp.path(), Limits::HOST).is_none());

    std::fs::write(root.join(".git/config"), "").unwrap();
    let mut broken = p.runner.clone();
    broken.git.program = p.temp.path().join("missing");
    let state = folder_state(&broken, &root, Limits::HOST).unwrap();
    assert!(matches!(state.error, Some(RunError::Start(_))));
}

/// Broken, a repository found earlier whose git folder is gone would send
/// git on to the repository above, which nobody judged.
#[test]
fn a_repository_that_went_away_is_not_replaced_by_the_one_above() {
    let Some(p) = Place::new() else { return };
    let above = p.committed("above");
    std::fs::rename(p.committed("inner"), above.join("inner")).unwrap();
    let inner = repo(&above.join("inner"));
    assert!(
        p.runner
            .status(&inner, Trust::PlainOnly, Limits::STATUS)
            .is_ok()
    );
    std::fs::remove_file(above.join("inner/.git/HEAD")).unwrap();
    assert!(matches!(
        p.runner.status(&inner, Trust::PlainOnly, Limits::STATUS),
        Err(RunError::Parse(_))
    ));
}

// ------------------------------------------- programs a repository names

/// A program that leaves a file behind when it runs. `sh` finds it on
/// every system (git brings its own on Windows).
struct Trap {
    program: String,
    marker: std::path::PathBuf,
}

impl Trap {
    fn new(p: &Place, name: &str) -> Self {
        let marker = p.temp.path().join(format!("{name}.ran"));
        let slashes = |path: &Path| path.to_str().unwrap().replace('\\', "/");
        let text = format!("#!/bin/sh\necho ran >'{}'\ncat\n", slashes(&marker));
        let path = p.temp.path().join(format!("{name}.sh"));
        write_program(&path, &text);
        Self {
            program: slashes(&path),
            marker,
        }
    }

    /// Every reading command, and nothing may have run.
    fn read_all(&self, p: &Place, r: &Repo, trust: Trust, what: &str) -> Vec<Option<RunError>> {
        let answers = vec![
            p.runner.status(r, trust, Limits::STATUS).err(),
            p.runner.worktrees(r, trust).err(),
            p.runner.recent(r, trust, 5).err(),
            p.runner.commit_times(r, trust, 7, None).err(),
        ];
        assert!(!self.marker.exists(), "{what} ran its program");
        answers
    }

    /// Shows that the trap works: an ordinary `git status` does run it.
    fn springs(&self, p: &Place, root: &Path, what: &str) {
        p.person(root, &["status"]);
        assert!(self.marker.exists(), "{what}: the trap never worked");
        std::fs::remove_file(&self.marker).unwrap();
    }
}

/// Written by a shell on Unix, so that this process never holds the file
/// open for writing while another test starts a program.
fn write_program(path: &Path, text: &str) {
    if cfg!(unix) {
        let made = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(text)
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success());
    } else {
        std::fs::write(path, text).unwrap();
    }
}

/// Changes a tracked file so that git must read its content to compare
/// it: the same length, another time.
fn touch(root: &Path) {
    let path = root.join("one");
    std::fs::write(&path, "FIRST\n").unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

/// Names a trap's program in the config of a repository.
type SetTrap = fn(&Trap, &Path);

/// Broken, opening the screen would run whatever a repository's config
/// names: this is the promise the whole crate is for.
#[test]
fn no_program_named_in_a_config_runs() {
    let Some(p) = Place::new() else { return };
    let cases: [(&str, bool, SetTrap); 4] = [
        ("a filter", true, |t, root| {
            let line = format!("[filter \"f\"]\n\tclean = \"'{}'\"\n", t.program);
            append(root, ".git/config", &line);
            append(root, ".gitattributes", "* filter=f\n");
        }),
        ("a filter that stays running", true, |t, root| {
            let line = format!("[filter \"f\"]\n\tprocess = \"'{}'\"\n", t.program);
            append(root, ".git/config", &line);
            append(root, ".gitattributes", "* filter=f\n");
        }),
        // Only a git from 2.54 on would run it.
        ("a hook in the config", false, |t, root| {
            let line = format!(
                "[hook \"h\"]\n\tcommand = \"'{}'\"\n\tevent = post-index-change\n",
                t.program
            );
            append(root, ".git/config", &line);
        }),
        ("an included file", true, |t, root| {
            let line = format!("[filter \"f\"]\n\tclean = \"'{}'\"\n", t.program);
            append(root, ".git/more", &line);
            append(root, ".git/config", "[include]\n\tpath = more\n");
            append(root, ".gitattributes", "* filter=f\n");
        }),
    ];
    for (i, (what, springs, set)) in cases.into_iter().enumerate() {
        let root = p.committed(&format!("repo{i}"));
        let trap = Trap::new(&p, &format!("trap{i}"));
        set(&trap, &root);
        touch(&root);
        for answer in trap.read_all(&p, &repo(&root), Trust::PlainOnly, what) {
            assert!(matches!(answer, Some(RunError::NotPlain(_))), "{what}");
        }
        if springs {
            trap.springs(&p, &root, what);
        }
    }
}

/// Broken, a key would stay plain because every run forces it although no
/// run does any more: the repository's program would run.
#[test]
fn a_key_that_is_plain_because_it_is_forced_is_on_the_command_line() {
    let runner = Runner {
        git: crabitty_gitread::run::Git {
            program: "/usr/bin/git".into(),
        },
        empty_dir: "/state/empty".into(),
        home: "/home/a".into(),
        cancel: Cancel::never(),
    };
    let line = runner.status_argv(&std::env::temp_dir());
    for (section, name, forced) in [
        ("core", "fsmonitor", "core.fsmonitor=false"),
        ("core", "hooksPath", "core.hooksPath=/state/empty"),
        ("log", "showSignature", "log.showSignature=false"),
    ] {
        let text = format!("[{section}]\n\t{name} = /x/program\n");
        let plain = judge_text(text.as_bytes(), false) == Judgement::Plain;
        let on_the_line = line.windows(2).any(|w| w[0] == "-c" && w[1] == forced);
        assert!(plain && on_the_line, "{name}: {plain}, {on_the_line}");
    }
}

/// Puts hooks that spring `trap` into `folder`: one for a changed index,
/// one for a changed branch (what a fetch does).
fn set_hooks(trap: &Trap, folder: &Path) {
    std::fs::create_dir_all(folder).unwrap();
    let text = std::fs::read_to_string(&trap.program).unwrap();
    for hook in ["post-index-change", "reference-transaction"] {
        write_program(&folder.join(hook), &text);
    }
}

/// The proof behind the keys that are plain because they are forced.
/// Broken, a repository with a hooks folder or a monitor in its config
/// would ask first, or would be read and run them.
#[test]
fn a_hooks_folder_and_a_monitor_of_the_repository_are_never_used() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    let hooks = Trap::new(&p, "hooks");
    let monitor = Trap::new(&p, "monitor");
    set_hooks(&hooks, &root.join(".husky/_"));
    append(
        &root,
        ".git/config",
        &format!(
            "[core]\n\thooksPath = .husky/_\n\tfsmonitor = \"'{}'\"\n[log]\n\tshowSignature = true\n",
            monitor.program
        ),
    );
    touch(&root);
    let answers = hooks.read_all(&p, &repo(&root), Trust::PlainOnly, "a hooks folder");
    assert_eq!(answers, [None, None, None, None]);
    assert_eq!(status(&p, &root).changed, 1);
    let state = folder_state(&p.runner, &root, Limits::HOST).unwrap();
    assert_eq!(state.judgement, Judgement::Plain);
    assert!(state.status.is_some(), "{:?}", state.error);
    assert!(!hooks.marker.exists() && !monitor.marker.exists());

    // Both work where nobody keeps them from running.
    monitor.springs(&p, &root, "a monitor");
    let _ = std::fs::remove_file(&hooks.marker);
    p.person(&root, &["update-ref", "refs/heads/other", "HEAD"]);
    assert!(hooks.marker.exists(), "the hooks never worked");
}

/// The same for a fetch that really brings something. Broken, fetching in
/// the background would run a hook of the repository. The remote is
/// reached through a program called `ssh` that runs the other side here.
#[cfg(unix)]
#[test]
fn a_fetch_does_not_use_the_hooks_folder_of_the_repository() {
    let Some(p) = Place::new() else { return };
    let origin = p.committed("origin");
    p.git(p.temp.path(), &["clone", "--quiet", "origin", "clone"]);
    let clone = p.temp.path().join("clone");
    std::fs::write(origin.join("theirs"), "x\n").unwrap();
    p.commit(&origin, "theirs");
    let address = format!("ssh://example.invalid{}", origin.display());
    p.git(&clone, &["remote", "set-url", "origin", &address]);
    let trap = Trap::new(&p, "hooks");
    set_hooks(&trap, &clone.join(".husky/_"));
    append(&clone, ".git/config", "[core]\n\thooksPath = .husky/_\n");

    // The folder git is in comes first on the run's PATH, so `ssh` is
    // found beside it.
    let programs = p.temp.folder("programs");
    let real = p.runner.git.program.display();
    write_program(
        &programs.join("git"),
        &format!("#!/bin/sh\nexec '{real}' \"$@\"\n"),
    );
    write_program(
        &programs.join("ssh"),
        "#!/bin/sh\nfor last; do :; done\neval \"exec $last\"\n",
    );
    let mut runner = p.runner.clone();
    runner.git.program = programs.join("git");

    let r = repo(&clone);
    assert_eq!(status(&p, &clone).ahead_behind, Some((0, 0)));
    assert_eq!(runner.fetch(&r, Trust::PlainOnly), Ok(()));
    assert_eq!(status(&p, &clone).ahead_behind, Some((0, 1)));
    assert!(!trap.marker.exists(), "a hook ran during the fetch");

    p.person(&clone, &["update-ref", "refs/heads/other", "HEAD"]);
    assert!(trap.marker.exists(), "the hooks never worked");
}

/// Broken, hooks that were copied along with a repository would run, or
/// trusting a repository for reading would switch on its monitor.
#[test]
fn hooks_and_monitors_stay_off_where_git_does_run() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    let trap = Trap::new(&p, "trap");
    set_hooks(&trap, &root.join(".git/hooks"));
    touch(&root);
    let answers = trap.read_all(&p, &repo(&root), Trust::PlainOnly, "a hook");
    assert_eq!(answers, [None, None, None, None]);

    let line = format!("[core]\n\tfsmonitor = \"'{}'\"\n", trap.program);
    append(&root, ".git/config", &line);
    let answers = trap.read_all(&p, &repo(&root), Trust::Person, "a trusted monitor");
    assert_eq!(answers, [None, None, None, None]);
}
