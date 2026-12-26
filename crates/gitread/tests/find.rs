//! Finding repositories, with git folders made by hand (no git needed).

#[allow(dead_code)]
mod support;

use crabitty_gitread::find::{
    self, DotGit, Head, MAX_SMALL_FILE, Midway, at, dot_git, enclosing, head, midway, stamps,
};
use support::{Temp, repo};

/// A main work tree `main` and a linked worktree `linked` beside it, the
/// two joined by relative paths or absolute ones.
fn with_worktree(t: &Temp, relative: bool) {
    t.git_folder("main/.git", "");
    let own = t.folder("main/.git/worktrees/w");
    t.write("main/.git/worktrees/w/HEAD", "ref: refs/heads/side\n");
    t.write("main/.git/worktrees/w/commondir", "../..\n");
    let named = if relative {
        "../main/.git/worktrees/w".to_owned()
    } else {
        own.to_str().unwrap().replace('\\', "/")
    };
    t.write("linked/.git", format!("gitdir: {named}\n"));
}

/// Broken, worktrees would be shown as repositories of their own, or not
/// at all, or their shared config would not be the one that is judged.
#[test]
fn a_linked_worktree_names_its_two_git_folders() {
    for relative in [false, true] {
        let t = Temp::new();
        with_worktree(&t, relative);
        let shared = t.path().join("main/.git");
        let own = t.path().join("main/.git/worktrees/w");
        assert_eq!(
            dot_git(&t.path().join("linked")),
            DotGit::Worktree {
                git_dir: own.clone(),
                common_dir: shared.clone(),
            }
        );
        let r = repo(&t.path().join("linked"));
        assert!(r.linked);
        assert_eq!((&r.git_dir, &r.common_dir), (&own, &shared));
        assert_eq!(head(&r), Head::Branch("side".to_owned()));
        let main = repo(&t.path().join("main"));
        assert!(!main.linked);
        assert_eq!((&main.git_dir, &main.common_dir), (&shared, &shared));
        assert_eq!(head(&main), Head::Branch("main".to_owned()));
    }
}

/// Broken, a submodule would be listed as a repository, or a broken
/// `.git` file would be taken for something.
#[test]
fn other_git_files_are_not_answered() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    t.git_folder("a/.git/modules/part", "");
    t.write("a/part/.git", "gitdir: ../.git/modules/part\n");
    let part = t.path().join("a/part");
    assert_eq!(dot_git(&part), DotGit::Other);
    assert_eq!(at(&part), None);
    // Not the repository around it either.
    assert_eq!(enclosing(&part), None);
    let long = format!("gitdir: /{}\n", "a".repeat(9000));
    assert!(long.len() as u64 > MAX_SMALL_FILE);
    for text in [
        "",
        "gitdir:",
        "gitdir: ",
        "gitdir: \n",
        "gitdir: /nowhere\n",
        "words",
        long.as_str(),
    ] {
        t.write("b/.git", text);
        assert_eq!(dot_git(&t.path().join("b")), DotGit::Other, "{text:.40}");
    }
    assert_eq!(dot_git(&t.folder("c")), DotGit::None);
    assert_eq!(dot_git(&t.path().join("missing")), DotGit::None);
}

/// Broken, a `.git` folder could send git to the config of another folder
/// while the one beside it is judged.
#[test]
fn a_git_folder_that_shares_another_ones_is_not_answered() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    t.git_folder("other", "[core]\nsshCommand = x\n");
    t.write("a/.git/commondir", "../../other\n");
    assert_eq!(dot_git(&t.path().join("a")), DotGit::Other);
    assert_eq!(at(&t.path().join("a")), None);
}

/// Broken, a pane in a folder of a repository would show no branch, or
/// one of the wrong repository.
#[test]
fn enclosing_finds_the_nearest_repository() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    let deep = t.folder("a/b/c/d");
    let a = t.path().join("a");
    assert_eq!(enclosing(&deep).map(|r| r.root), Some(a.clone()));
    assert_eq!(enclosing(&a).map(|r| r.root), Some(a.clone()));
    // An empty `.git` folder is passed, as git does.
    t.folder("a/b/.git");
    assert_eq!(at(&t.path().join("a/b")), None);
    assert_eq!(enclosing(&deep).map(|r| r.root), Some(a));
    t.git_folder("a/b/.git", "");
    assert_eq!(enclosing(&deep).map(|r| r.root), Some(t.path().join("a/b")));
    // A bare repository inside is not answered, and neither is the
    // repository around it.
    let bare = t.git_folder("a/bare.git", "[core]\nbare = true\n");
    assert_eq!(enclosing(&bare), None);
    assert_eq!(enclosing(&bare.join("refs")), None);
    assert_eq!(enclosing(&t.path().join("missing")), None);
}

/// Broken, a link called `.git` could lead anywhere on the disk, and a
/// folder reached through a link would show the repository around the link
/// and not its own.
#[cfg(unix)]
#[test]
fn links() {
    use std::os::unix::fs::symlink;
    let t = Temp::new();
    t.git_folder("store", "");
    t.folder("a");
    symlink(t.path().join("store"), t.path().join("a/.git")).unwrap();
    assert_eq!(dot_git(&t.path().join("a")), DotGit::Other);
    // Inside the same folder it is followed.
    t.git_folder("b/git", "");
    symlink("git", t.path().join("b/.git")).unwrap();
    assert_eq!(dot_git(&t.path().join("b")), DotGit::Dir);
    symlink("nowhere", t.folder("c").join(".git")).unwrap();
    assert_eq!(dot_git(&t.path().join("c")), DotGit::Other);

    t.git_folder("outer/.git", "");
    t.git_folder("inner/.git", "");
    t.folder("inner/part");
    symlink(t.path().join("inner/part"), t.path().join("outer/way")).unwrap();
    assert_eq!(
        enclosing(&t.path().join("outer/way")).map(|r| r.root),
        Some(t.path().join("inner"))
    );

    // The oldest form of HEAD.
    let r = repo(&t.path().join("inner"));
    let file = t.path().join("inner/.git/HEAD");
    std::fs::remove_file(&file).unwrap();
    symlink("refs/heads/old", &file).unwrap();
    assert_eq!(head(&r), Head::Branch("old".to_owned()));
}

/// Broken, a named pipe called `.git` (or in the place of `HEAD`) would
/// stop the reading of a whole location for ever.
#[cfg(unix)]
#[test]
fn a_named_pipe_is_not_opened() {
    let t = Temp::new();
    let pipe = t.folder("a").join(".git");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    if !made.is_ok_and(|s| s.success()) {
        println!("SKIPPED: no mkfifo on this computer");
        return;
    }
    assert_eq!(dot_git(&t.path().join("a")), DotGit::Other);
}

/// Broken, a wrong branch would be shown, or a name could lead out of the
/// git folder when its time stamp is looked up.
#[test]
fn what_head_says() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    let r = repo(&t.path().join("a"));
    let oid = "1234567890ABCDEF1234567890abcdef12345678";
    let branch = |name: &str| Head::Branch(name.to_owned());
    for (text, want) in [
        ("ref: refs/heads/main\n", branch("main")),
        ("ref:refs/heads/a/b.c  \n", branch("a/b.c")),
        ("ref: refs/heads/größe", branch("größe")),
        (oid, Head::Detached(oid.to_ascii_lowercase())),
        // What a repository with its refs in tables has there.
        ("ref: refs/heads/.invalid\n", Head::Unknown),
        ("ref: refs/tags/a\n", Head::Unknown),
        ("ref: refs/heads/\n", Head::Unknown),
        ("ref: refs/heads/../../config\n", Head::Unknown),
        ("ref: refs/heads//etc\n", Head::Unknown),
        ("ref: refs/heads/a\\b\n", Head::Unknown),
        ("ref: refs/heads/a\u{1b}[31m\n", Head::Unknown),
        ("ref: refs/heads/a b\n", Head::Unknown),
        ("ref: refs/heads/a.lock\n", Head::Unknown),
        ("1234", Head::Unknown),
        ("", Head::Unknown),
    ] {
        t.write("a/.git/HEAD", text);
        assert_eq!(head(&r), want, "{text:?}");
    }
    std::fs::remove_file(t.path().join("a/.git/HEAD")).unwrap();
    assert_eq!(head(&r), Head::Unknown);
}

/// Reads one mark of the answer.
type IsSet = fn(&Midway) -> bool;

/// Broken, a repository in the middle of a merge or a rebase would look
/// like any other.
#[test]
fn what_a_repository_is_in_the_middle_of() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    let r = repo(&t.path().join("a"));
    assert_eq!(midway(&r), Midway::default());
    let steps: [(&str, IsSet); 5] = [
        ("MERGE_HEAD", |m| m.merge),
        ("CHERRY_PICK_HEAD", |m| m.cherry_pick),
        ("REVERT_HEAD", |m| m.revert),
        ("BISECT_LOG", |m| m.bisect),
        ("rebase-merge/done", |m| m.rebase),
    ];
    for (name, is_set) in steps {
        assert!(!is_set(&midway(&r)), "{name}");
        t.write(&format!("a/.git/{name}"), "x");
        assert!(is_set(&midway(&r)), "{name}");
    }
    std::fs::remove_dir_all(t.path().join("a/.git/rebase-merge")).unwrap();
    assert!(!midway(&r).rebase);
    t.folder("a/.git/rebase-apply");
    assert!(midway(&r).rebase);
}

/// Broken, a kept answer would be shown although the repository changed,
/// or the time of a fetch made in a linked worktree would be missed.
#[test]
fn time_stamps() {
    let t = Temp::new();
    with_worktree(&t, true);
    let r = repo(&t.path().join("linked"));
    let first = stamps(&r);
    assert!(first.head.is_some());
    assert_eq!(
        (
            first.index,
            first.branch_ref,
            first.packed_refs,
            first.fetch_head
        ),
        (None, None, None, None)
    );
    let time = |secs: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    let set = |name: &str, secs: u64| {
        let path = t.write(name, "x");
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time(secs)).unwrap();
    };
    set("main/.git/worktrees/w/index", 1_000);
    set("main/.git/refs/heads/side", 2_000);
    set("main/.git/packed-refs", 3_000);
    set("main/.git/FETCH_HEAD", 4_000);
    // The main work tree's own index is not this one's.
    set("main/.git/index", 9_000);
    let s = stamps(&r);
    assert_eq!(s.index, Some(time(1_000)));
    assert_eq!(s.branch_ref, Some(time(2_000)));
    assert_eq!(s.packed_refs, Some(time(3_000)));
    assert_eq!(s.fetch_head, Some(time(4_000)));
    set("main/.git/worktrees/w/FETCH_HEAD", 5_000);
    assert_eq!(find::stamps(&r).fetch_head, Some(time(5_000)));
}
