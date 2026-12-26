//! Windows alone: where git is found, the forms a path has there, another
//! drive, programs a repository names that Windows itself can run, the
//! empty hooks folder given as a Windows path, and a cancelled run with a
//! real git and a helper of it. What the system did is printed on lines
//! that begin with `OBSERVED`.

#![cfg(windows)]

#[allow(dead_code)]
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crabitty_gitread::config::Judgement;
use crabitty_gitread::find::{self, Head};
use crabitty_gitread::run::{Cancel, Finder, Limits, RunError, Trust, folder_state};
use support::{Place, Temp, repo};

fn append(path: &Path, text: &str) {
    let mut all = std::fs::read(path).unwrap_or_default();
    all.extend_from_slice(text.as_bytes());
    std::fs::write(path, all).unwrap();
}

/// Changes a tracked file so that git must read its content to compare it:
/// the same length, another time.
fn touch(root: &Path) {
    let path = root.join("one");
    std::fs::write(&path, "FIRST\n").unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

/// Broken, the branch mark would never show on Windows (the plugin host
/// looks in the fixed folders only) or the Repositories screen would say
/// that there is no git.
#[test]
fn git_is_found() {
    let fixed = Finder::default().find();
    let first: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let in_path = Finder { first, fixed: None }.find();
    println!("OBSERVED: git in the fixed folders: {fixed:?}");
    println!("OBSERVED: git as the screen finds it: {in_path:?}");
    let git = in_path.expect("git in PATH or in the fixed folders");
    let said = std::process::Command::new(&git.program)
        .arg("--version")
        .output()
        .expect("it starts");
    println!(
        "OBSERVED: it says {}",
        String::from_utf8_lossy(&said.stdout).trim()
    );
    assert!(said.status.success());
    assert!(
        fixed.is_some(),
        "the plugin host finds none: it is in {} and not in the fixed folders",
        git.program.display()
    );
}

/// Broken, a repository would be found or read under one way to write its
/// folder and not under another: a drive letter in the other case, forward
/// slashes, the long form the system itself gives.
#[test]
fn every_form_of_a_path() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a folder");
    std::fs::create_dir(root.join("deep")).unwrap();
    std::fs::write(root.join("new"), "x\n").unwrap();
    let text = root.to_str().unwrap().to_owned();
    let other_case = if text.starts_with(|c: char| c.is_ascii_uppercase()) {
        text[..1].to_lowercase() + &text[1..]
    } else {
        text[..1].to_uppercase() + &text[1..]
    };
    let forms = [
        text.clone(),
        other_case,
        text.replace('\\', "/"),
        format!("{text}\\"),
        format!(r"\\?\{text}"),
    ];
    let mut wrong = Vec::new();
    for form in &forms {
        // The way of the plugin host: from any folder up to the repository.
        let deep = PathBuf::from(form).join("deep");
        let state = folder_state(&p.runner, &deep, Limits::HOST);
        println!("OBSERVED: {form}: {state:?}");
        let ok = state.is_some_and(|s| {
            s.repo.root == root
                && s.head == Head::Branch("main".to_owned())
                && s.judgement == Judgement::Plain
                && s.status.is_some_and(|s| s.untracked == 1)
        });
        if !ok {
            wrong.push(format!("from below {form}"));
        }
        // The way of the screen: the folder as the person wrote it.
        let status = find::at(Path::new(form)).map(|r| {
            (
                p.runner.status(&r, Trust::PlainOnly, Limits::STATUS),
                p.runner.worktrees(&r, Trust::PlainOnly).map(|w| w.len()),
            )
        });
        println!("OBSERVED: {form} as written: {status:?}");
        if !matches!(&status, Some((Ok(s), Ok(1))) if s.untracked == 1) {
            wrong.push(format!("as written {form}"));
        }
    }
    assert!(wrong.is_empty(), "not read: {wrong:#?}");
}

/// Broken, repositories on a second drive would not be read, which is
/// where many people keep them on Windows.
#[test]
fn a_repository_on_another_drive() {
    let own = std::env::temp_dir().to_string_lossy()[..1].to_ascii_uppercase();
    let exe = std::env::current_exe().unwrap();
    let beside_the_tests = exe.parent().map(Path::to_path_buf);
    let roots = ('C'..='Z').map(|d| PathBuf::from(format!(r"{d}:\")));
    let elsewhere = beside_the_tests
        .into_iter()
        .chain(roots)
        .filter(|b| b.to_string_lossy()[..1].to_ascii_uppercase() != own)
        .find_map(|b| Temp::below(&b).ok());
    let Some(temp) = elsewhere else {
        println!("SKIPPED: no drive but {own}: that this account may write to");
        return;
    };
    let Some(p) = Place::on(temp) else { return };
    println!("OBSERVED: a repository in {}", p.temp.path().display());
    let root = p.committed("a");
    std::fs::write(root.join("new"), "x\n").unwrap();
    let s = p
        .runner
        .status(&repo(&root), Trust::PlainOnly, Limits::STATUS)
        .unwrap();
    assert_eq!((s.branch.as_deref(), s.untracked), (Some("main"), 1));
    p.git(
        &root,
        &["worktree", "add", "--quiet", "-b", "side", "../linked"],
    );
    let side = repo(&p.temp.path().join("linked"));
    assert!(side.linked);
    assert_eq!(
        p.runner.worktrees(&side, Trust::PlainOnly).unwrap().len(),
        2
    );
}

/// Broken, opening the screen or walking into a folder on Windows would
/// run a command script that a repository's config names.
#[test]
fn no_command_script_named_in_a_config_runs() {
    let Some(p) = Place::new() else { return };
    let mut worked = Vec::new();
    for (i, what) in ["filter.f.process", "filter.f.clean"]
        .into_iter()
        .enumerate()
    {
        let root = p.committed(&format!("repo{i}"));
        let marker = p.temp.path().join(format!("ran{i}"));
        let script = p.temp.write(
            &format!("trap{i}.cmd"),
            format!("@echo ran>\"{}\"\r\n", marker.display()),
        );
        p.git(&root, &["config", what, &slashes(&script)]);
        append(&root.join(".gitattributes"), "* filter=f\n");
        touch(&root);
        let r = repo(&root);
        let answers = [
            p.runner.status(&r, Trust::PlainOnly, Limits::STATUS).err(),
            p.runner.worktrees(&r, Trust::PlainOnly).err(),
            p.runner.recent(&r, Trust::PlainOnly, 5).err(),
        ];
        assert!(!marker.exists(), "{what} ran its program");
        for a in answers {
            assert!(matches!(a, Some(RunError::NotPlain(_))), "{what}: {a:?}");
        }
        let state = folder_state(&p.runner, &root, Limits::HOST).unwrap();
        assert!(state.status.is_none() && !marker.exists(), "{what}");
        // The trap works: the person's own git does run it.
        p.person(&root, &["status"]);
        println!(
            "OBSERVED: {what}: git itself ran the script: {}",
            marker.exists()
        );
        if marker.exists() {
            worked.push(what);
        }
    }
    assert!(!worked.is_empty(), "no trap ever worked");
}

/// Broken, a repository with a hooks folder or a monitor in its config
/// would ask first on Windows, or would be read and run them.
#[test]
fn a_hooks_folder_and_a_monitor_of_the_repository_are_never_used() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    let ran = |name: &str| p.temp.path().join(name);
    let (hook, monitor) = (ran("hook-ran"), ran("monitor-ran"));
    let script = p.temp.write(
        "monitor.cmd",
        format!("@echo ran>\"{}\"\r\n", monitor.display()),
    );
    for name in ["post-index-change", "reference-transaction"] {
        p.temp.write(
            &format!("a/.husky/_/{name}"),
            format!("#!/bin/sh\necho ran >'{}'\n", slashes(&hook)),
        );
    }
    append(
        &root.join(".git/config"),
        &format!(
            "[core]\n\thooksPath = .husky/_\n\tfsmonitor = \"{}\"\n",
            slashes(&script)
        ),
    );
    touch(&root);
    let r = repo(&root);
    let s = p
        .runner
        .status(&r, Trust::PlainOnly, Limits::STATUS)
        .unwrap();
    assert_eq!(s.changed, 1);
    p.runner.worktrees(&r, Trust::PlainOnly).unwrap();
    assert_eq!(p.runner.recent(&r, Trust::PlainOnly, 5).unwrap().len(), 1);
    assert!(!hook.exists() && !monitor.exists());

    // They work where nobody keeps them from running.
    p.person(&root, &["status"]);
    println!("OBSERVED: git itself ran the monitor: {}", monitor.exists());
    p.person(&root, &["update-ref", "refs/heads/other", "HEAD"]);
    println!("OBSERVED: git itself ran the hook: {}", hook.exists());
    assert!(hook.exists(), "the hook never worked");
}

/// Broken, git would not understand the empty folder written as a Windows
/// path, and the hooks copied along with a repository would run.
#[test]
fn the_empty_hooks_folder_is_a_windows_path() {
    let Some(p) = Place::new() else { return };
    let root = p.committed("a");
    let empty = p.runner.empty_dir.display().to_string();
    assert!(empty.contains('\\'), "{empty}");
    let option = format!("core.hooksPath={empty}");
    let said = p.git(&root, &["-c", &option, "rev-parse", "--git-path", "hooks"]);
    println!("OBSERVED: git takes {empty} for {}", said.trim());
    assert!(
        said.trim()
            .replace('\\', "/")
            .eq_ignore_ascii_case(&empty.replace('\\', "/")),
        "{said}"
    );

    let marker = p.temp.path().join("ran");
    let text = format!("#!/bin/sh\necho ran >'{}'\n", slashes(&marker));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join(".git/hooks/post-index-change"), text).unwrap();
    touch(&root);
    p.runner
        .status(&repo(&root), Trust::PlainOnly, Limits::STATUS)
        .unwrap();
    assert!(!marker.exists(), "a hook of the repository ran");
    // The hook works where nothing keeps it from running.
    p.person(&root, &["update-index", "--refresh"]);
    p.person(&root, &["add", "one"]);
    println!("OBSERVED: git itself ran the hook: {}", marker.exists());
    assert!(marker.exists(), "the hook never worked");
}

/// Broken, leaving the screen while git reads would leave git's helper
/// running: the filter would write its second file afterwards.
#[test]
fn a_cancelled_run_ends_git_and_its_helper() {
    let Some(mut p) = Place::new() else { return };
    let root = p.committed("a");
    let (began, ran) = (p.temp.path().join("began"), p.temp.path().join("ran"));
    let script = p.temp.write(
        "slow.cmd",
        format!(
            "@echo x>\"{}\"\r\n@ping -n 8 127.0.0.1 >nul\r\n@echo ran>\"{}\"\r\n",
            began.display(),
            ran.display()
        ),
    );
    p.git(&root, &["config", "filter.f.clean", &slashes(&script)]);
    append(&root.join(".gitattributes"), "* filter=f\n");
    touch(&root);
    p.runner.cancel = Cancel::new();
    let r = repo(&root);
    let limits = Limits {
        time: Duration::from_secs(60),
        ..Limits::STATUS
    };
    let (answer, took) = std::thread::scope(|s| {
        // The person said to read it, so its filter does run.
        let running = s.spawn(|| p.runner.status(&r, Trust::Person, limits));
        let until = Instant::now() + Duration::from_secs(30);
        while !began.exists() && !running.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let start = Instant::now();
        p.runner.cancel.cancel();
        (running.join().unwrap(), start.elapsed())
    });
    println!(
        "OBSERVED: the helper began: {}; cancelled after {took:?}: {answer:?}",
        began.exists()
    );
    assert!(began.exists(), "git never started the helper");
    assert_eq!(answer.err(), Some(RunError::Cancelled));
    assert!(took < Duration::from_secs(3), "{took:?}");
    std::thread::sleep(Duration::from_secs(10));
    assert!(!ran.exists(), "git's helper outlived its run");
}
