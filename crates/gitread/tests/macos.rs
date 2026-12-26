//! What only a Mac can show: which git is found there and that the
//! system's own `/usr/bin/git` works in the cleared environment, that a
//! repository made on a Mac has a plain config, and folders reached
//! through a link, in another spelling of an accent or in other letter
//! case. The lines marked `OBSERVED` say what this Mac has.
#![cfg(target_os = "macos")]

#[allow(dead_code)]
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use crabitty_gitread::find::{Head, enclosing, head};
use crabitty_gitread::run::{Finder, Limits, Trust};
use crabitty_gitread::status::Status;
use support::{Place, Temp, repo};

/// "é" in one character, as a person types it.
const COMPOSED: &str = "Caf\u{e9}";
/// The same name as a letter and an accent of its own.
const DECOMPOSED: &str = "Cafe\u{301}";

fn status(p: &Place, root: &Path) -> Status {
    p.runner
        .status(&repo(root), Trust::PlainOnly, Limits::STATUS)
        .unwrap()
}

/// The git of the developer tools, as `xcode-select` names them (another
/// way to the answer than the crate's own).
fn git_of_the_tools() -> Option<PathBuf> {
    let out = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .output()
        .ok()?;
    let folder = String::from_utf8(out.stdout).ok()?;
    println!("OBSERVED: xcode-select -p: {:?}", folder.trim());
    if !out.status.success() {
        return None;
    }
    let git = Path::new(folder.trim()).join("usr/bin/git");
    println!("OBSERVED: {} is there: {}", git.display(), git.is_file());
    git.is_file().then_some(git)
}

/// Broken, a window opened from the Finder (whose `PATH` names no git)
/// would say that there is no git on a Mac that has one, or would start
/// the stand-in that opens an install window.
#[test]
fn git_is_found_where_this_mac_has_one() {
    let link = std::fs::read_link("/var/db/xcode_select_link");
    println!("OBSERVED: /var/db/xcode_select_link: {link:?}");
    let mut own = Vec::new();
    for folder in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        let git = Path::new(folder).join("git");
        println!("OBSERVED: {} is there: {}", git.display(), git.is_file());
        if git.is_file() && folder != "/usr/bin" {
            own.push(git);
        }
    }
    let tools = git_of_the_tools();
    let found = Finder::default().find().map(|g| g.program);
    println!("OBSERVED: the git that is found: {found:?}");
    if own.is_empty() && tools.is_none() {
        println!("SKIPPED: this Mac has no git, so only that none is found was checked");
        assert_eq!(found, None);
        return;
    }
    let found = found.expect("this Mac has a git");
    let out = Command::new(&found).arg("--version").output().unwrap();
    println!("OBSERVED: {}", String::from_utf8_lossy(&out.stdout).trim());
    assert!(out.status.success());
    // One of its own comes before the system's.
    match own.first() {
        Some(first) => assert_eq!(&found, first),
        None => assert_eq!(found, Path::new("/usr/bin/git")),
    }
}

/// Broken, the system's own git, which only passes calls on to the
/// developer tools, would be refused where the tools are installed, or
/// would not find them in the environment the crate gives it.
#[test]
fn the_systems_own_git_reads_a_repository() {
    let only = Finder {
        first: Vec::new(),
        fixed: Some(vec!["/usr/bin".into()]),
    };
    let found = only.find();
    assert_eq!(found.is_some(), git_of_the_tools().is_some());
    let (Some(git), Some(mut p)) = (found, Place::new()) else {
        println!("SKIPPED: without the developer tools the system has no git of its own");
        return;
    };
    p.runner.git = git;
    let root = p.committed("a");
    std::fs::write(root.join("new"), "x\n").unwrap();
    let s = status(&p, &root);
    assert_eq!((s.branch.as_deref(), s.untracked), (Some("main"), 1));
    let commits = p.runner.recent(&repo(&root), Trust::PlainOnly, 5).unwrap();
    assert_eq!(commits.len(), 1);
}

/// Broken, every repository made on a Mac would be said to have settings
/// of its own that may run programs (git writes keys there that it writes
/// nowhere else), or every file with an accent in its name would count as
/// a change.
#[test]
fn a_repository_made_here_is_plain_and_accents_are_no_change() {
    let Some(p) = Place::new() else { return };
    let root = p.unborn("a");
    println!(
        "OBSERVED: the config git writes here:\n{}",
        std::fs::read_to_string(root.join(".git/config")).unwrap()
    );
    for (name, text) in [(DECOMPOSED, "1\n"), ("Stra\u{df}e", "2\n")] {
        std::fs::write(root.join(name), text).unwrap();
    }
    let s = status(&p, &root);
    println!("OBSERVED: git's names: {:?}", s.paths);
    assert_eq!(s.untracked, 2);
    p.commit(&root, "Names with accents");
    let s = status(&p, &root);
    assert_eq!((s.staged, s.changed, s.untracked), (0, 0, 0), "{s:?}");
}

/// Broken, a pane in `/var` or `/tmp` (links to `/private/…` on a Mac)
/// would show no branch.
#[test]
fn a_folder_reached_through_the_systems_links() {
    let t = Temp::new();
    t.git_folder("a/.git", "");
    let deep = t.folder("a/b/c");
    let real = t.path().join("a");
    let Some(short) = deep
        .to_str()
        .and_then(|d| d.strip_prefix("/private"))
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
    else {
        println!(
            "SKIPPED: the temporary folder {} is not behind a link",
            t.path().display()
        );
        return;
    };
    println!("OBSERVED: {} is {}", short.display(), deep.display());
    assert_eq!(enclosing(&short).map(|r| r.root), Some(real));
}

/// Broken, a repository in a folder with an accent, or one whose path was
/// typed in other letter case, would not be found, or git would answer for
/// another one.
#[test]
fn another_spelling_of_the_same_folder() {
    let Some(p) = Place::new() else { return };
    let root = p.committed(&format!("{DECOMPOSED}/App"));
    let oid = status(&p, &root).oid;
    assert!(oid.is_some());
    for (what, other) in [
        ("the accent typed", p.temp.path().join(COMPOSED).join("App")),
        (
            "other letter case",
            p.temp.path().join(DECOMPOSED).join("aPP"),
        ),
    ] {
        if !other.is_dir() {
            println!("SKIPPED: this file system tells the two spellings apart ({what})");
            continue;
        }
        let found = enclosing(&other).expect("the repository");
        println!(
            "OBSERVED: {what}: asked {:?}, found {:?}, stored {:?}",
            other, found.root, root
        );
        assert_eq!(head(&found), Head::Branch("main".to_owned()));
        assert_eq!(status(&p, &found.root).oid, oid, "{what}");
    }
}
