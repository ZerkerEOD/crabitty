//! Tests of what `run` keeps to itself: the log's parser, the environment,
//! where git is looked for, and the limits (with a program of the test's
//! own in the place of git).

use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("gitread-run-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn runner(&self, program: PathBuf) -> Runner {
        Runner {
            git: Git { program },
            empty_dir: self.0.join("empty"),
            home: self.0.clone(),
            cancel: Cancel::never(),
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const OID: &str = "1234567890abcdef1234567890abcdef12345678";

/// Broken, commits would be shown with another one's author or time.
#[test]
fn a_log_is_read_in_groups() {
    let out = format!("{OID}\x001700000000\0An Author\0The subject\0{OID}\x00-5\0\0\0");
    let commits = parse_commits(out.as_bytes()).unwrap();
    assert_eq!(
        commits,
        [
            Commit {
                oid: OID.to_owned(),
                time: 1_700_000_000,
                author: "An Author".to_owned(),
                subject: "The subject".to_owned(),
            },
            Commit {
                oid: OID.to_owned(),
                time: -5,
                author: String::new(),
                subject: String::new(),
            },
        ]
    );
    assert_eq!(parse_commits(b""), Ok(Vec::new()));
    for bad in [&out[..out.len() - 1], &out[41..], "main\x001\0a\0b\0", "\0"] {
        assert!(matches!(
            parse_commits(bad.as_bytes()),
            Err(RunError::Parse(_))
        ));
    }
    let times = b"30\0A@example.com\x0020\0b@example.com\x0010\0a@example.com\0";
    assert_eq!(parse_times(times, None), Ok(vec![30, 20, 10]));
    assert_eq!(parse_times(times, Some("a@example.com")), Ok(vec![30, 10]));
}

/// Broken, a fetch that needs a password would be tried again every few
/// minutes, or one without a network would never be tried again.
#[test]
fn what_needs_a_person() {
    for said in [
        "fatal: could not read Username for 'https://example.com': terminal prompts disabled",
        "git@example.com: Permission denied (publickey).",
        "Host key verification failed.",
        "remote: x\nfatal: Authentication failed for 'https://example.com/a.git/'",
    ] {
        assert!(needs_person(said.as_bytes()), "{said}");
    }
    for said in [
        "ssh: Could not resolve hostname example.com: Name or service not known",
        "fatal: unable to access 'https://example.com/': Could not resolve host",
        "",
    ] {
        assert!(!needs_person(said.as_bytes()), "{said}");
    }
}

/// Broken, what git says could move the cursor or fill the screen.
#[test]
fn an_error_is_one_clean_line() {
    assert_eq!(
        first_line(b"\n \nfatal: \x1b[31mno\x07\xe2\x80\xae good\r\nmore"),
        "fatal: [31mno good"
    );
    assert_eq!(first_line("é".repeat(300).as_bytes()), "é".repeat(200));
    assert_eq!(first_line(b""), "");
}

/// Broken, a variable of the person's shell could change what git does or
/// which program it starts, a window could open during a fetch, or a fetch
/// would not reach the person's ssh agent.
#[test]
fn the_environment_is_a_fixed_list() {
    let t = Temp::new();
    let runner = t.runner(t.0.join("programs").join("git"));
    let root = t.0.join("a");
    std::fs::create_dir_all(&root).unwrap();
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let set_for_both = [
        ("LC_ALL", "C"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("GIT_NO_LAZY_FETCH", "1"),
        (home, t.0.to_str().unwrap()),
    ];
    let set_for_reading: &[(&str, &str)] = &[("GIT_ALLOW_PROTOCOL", "")];
    let set_for_fetching: &[(&str, &str)] = &[
        ("GIT_ALLOW_PROTOCOL", "https:ssh"),
        ("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
        ("SSH_ASKPASS", ""),
        ("SSH_ASKPASS_REQUIRE", "never"),
        ("GCM_INTERACTIVE", "never"),
    ];
    // Passed on when the caller has them.
    let passed_for_both: &[&str] = if cfg!(windows) {
        &[
            "SystemRoot",
            "SystemDrive",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramFiles",
            "TEMP",
            "USER",
            "LOGNAME",
        ]
    } else {
        &["USER", "LOGNAME"]
    };
    let passed_for_fetching: &[&str] = if cfg!(windows) {
        &["SSH_AUTH_SOCK"]
    } else {
        &[
            "SSH_AUTH_SOCK",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ]
    };
    for (what, set, passed) in [
        (Use::Reading, set_for_reading, &[][..]),
        (Use::Fetching, set_for_fetching, passed_for_fetching),
    ] {
        let env = runner.environment(&root, what);
        let mut want: Vec<(&str, OsString)> = set_for_both
            .iter()
            .chain(set)
            .map(|(name, value)| (*name, OsString::from(value)))
            .collect();
        for name in passed_for_both.iter().chain(passed) {
            if let Some(value) = std::env::var_os(name) {
                want.push((*name, value));
            }
        }
        // These two depend on the folders; they are looked at below.
        let (folders, mut rest): (Vec<_>, Vec<_>) = env
            .into_iter()
            .partition(|(name, _)| ["PATH", "GIT_CEILING_DIRECTORIES"].contains(name));
        rest.sort();
        want.sort();
        // The names first: a failure then shows no value of the caller's.
        let names = |env: &[(&str, OsString)]| -> Vec<String> {
            env.iter().map(|(name, _)| (*name).to_owned()).collect()
        };
        assert_eq!(names(&rest), names(&want));
        assert!(rest == want, "a variable has another value");
        assert_eq!(folders.len(), 2);
        let path = &folders.iter().find(|(name, _)| *name == "PATH").unwrap().1;
        let first = std::env::split_paths(path).next();
        assert_eq!(first, Some(t.0.join("programs")));
    }
}

/// Broken, git would be started from the current folder, or a file that is
/// no program would be taken for it.
#[test]
fn where_git_is_looked_for() {
    let t = Temp::new();
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    let finder = |first: &[&str]| Finder {
        first: first
            .iter()
            .map(|f| match f.strip_prefix('/') {
                Some(f) => t.0.join(f),
                None => PathBuf::from(f),
            })
            .collect(),
        fixed: Some(vec![t.0.join("fixed")]),
    };
    assert_eq!(finder(&["/first"]).find(), None);
    let make = |folder: &str| {
        let path = t.write(&format!("{folder}/{name}"), "x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Some(Git { program: path })
    };
    let fixed = make("fixed");
    assert_eq!(finder(&["", ".", "first", "/first"]).find(), fixed);
    #[cfg(unix)]
    {
        t.write("plain/git", "x");
        assert_eq!(finder(&["/plain"]).find(), fixed);
    }
    std::fs::create_dir_all(t.0.join("folder").join(name)).unwrap();
    assert_eq!(finder(&["/folder"]).find(), fixed);
    let first = make("first");
    assert_eq!(finder(&["/first"]).find(), first);
}

/// Broken, a Mac without the developer tools would open the install window
/// when the screen starts, or one with them would find no git.
#[test]
fn the_developer_tools_of_a_mac() {
    let tools = "Library/Developer/CommandLineTools/usr/bin/git";
    let t = Temp::new();
    assert!(!developer_tools(&t.0));
    t.write(tools, "x");
    assert!(developer_tools(&t.0));
    #[cfg(unix)]
    {
        // A recorded folder that is gone: the stub would ask to install.
        std::fs::create_dir_all(t.0.join("var/db")).unwrap();
        let link = t.0.join("var/db/xcode_select_link");
        std::os::unix::fs::symlink(t.0.join("Gone.app"), &link).unwrap();
        assert!(!developer_tools(&t.0));
        t.write("Gone.app/usr/bin/git", "x");
        assert!(developer_tools(&t.0));
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::time::Instant;

    /// A shell script in the place of git. The shell writes it, so that
    /// this process never holds it open for writing while another test
    /// starts a program (the system would then refuse to run it).
    fn script(t: &Temp, text: &str) -> Runner {
        let path = t.0.join("git");
        let made = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(format!("#!/bin/sh\n{text}\n"))
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        t.runner(path)
    }

    fn limits(time: u64, output: usize) -> Limits {
        Limits {
            time: Duration::from_millis(time),
            output,
        }
    }

    fn run(t: &Temp, r: &Runner, l: Limits) -> Result<Done, RunError> {
        r.git(&t.0, STATUS, Use::Reading, l)
    }

    /// Broken, a git that hangs would leave what it started running for
    /// ever, or the caller waiting.
    #[test]
    fn the_time_limit_ends_everything_it_started() {
        let t = Temp::new();
        let r = script(&t, "sleep 300 &\necho $! > \"$HOME/child\"\nwait");
        let start = Instant::now();
        let ended = run(&t, &r, limits(1500, 1000)).err();
        assert_eq!(ended, Some(RunError::TimedOut));
        assert!(start.elapsed() < Duration::from_secs(20));
        let child = std::fs::read_to_string(t.0.join("child")).unwrap();
        let alive = || {
            // A process that ended and was not yet collected still has a
            // number, but is a zombie (`Z`).
            let out = Command::new("ps")
                .args(["-o", "stat=", "-p", child.trim()])
                .output();
            match out {
                Ok(out) => {
                    let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                    !state.is_empty() && !state.starts_with('Z')
                }
                Err(_) => {
                    println!("SKIPPED: no ps here, the child was not looked for");
                    false
                }
            }
        };
        let until = Instant::now() + Duration::from_secs(10);
        while alive() {
            assert!(Instant::now() < until, "the child outlived its run");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Broken, a screen that closes would leave git running for up to two
    /// minutes, or later runs would still start.
    #[test]
    fn a_cancelled_run_ends_at_once_with_everything_it_started() {
        let t = Temp::new();
        let mut r = script(&t, "echo x > \"$HOME/began\"\nsleep 300 | cat");
        r.cancel = Cancel::new();
        let ended = std::thread::scope(|scope| {
            let running = scope.spawn(|| run(&t, &r, limits(60_000, 1000)).err());
            let until = Instant::now() + Duration::from_secs(20);
            while !t.0.join("began").exists() {
                assert!(Instant::now() < until, "it never began");
                std::thread::sleep(Duration::from_millis(5));
            }
            let start = Instant::now();
            // A clone of the flag, as another thread holds it.
            r.cancel.clone().cancel();
            let ended = running.join().unwrap();
            (ended, start.elapsed())
        });
        assert_eq!(ended.0, Some(RunError::Cancelled));
        // Meant to be a few hundredths of a second; a busy test computer
        // gets more.
        assert!(ended.1 < Duration::from_secs(2), "{:?}", ended.1);
        println!("OBSERVED: a cancelled run ended after {:?}", ended.1);

        std::fs::remove_file(t.0.join("began")).unwrap();
        let again = run(&t, &r, limits(60_000, 1000)).err();
        assert_eq!(again, Some(RunError::Cancelled));
        assert!(!t.0.join("began").exists(), "it was started all the same");
        assert!(!Cancel::never().is_cancelled());
    }

    /// Broken, a repository could fill the memory, or a shortened answer
    /// would be taken for a whole one.
    #[test]
    fn too_much_output_is_an_error() {
        let t = Temp::new();
        let r = script(&t, "while :; do echo 0123456789; done");
        let ended = run(&t, &r, limits(20_000, 5000)).err();
        assert_eq!(ended, Some(RunError::TooMuch));
        let r = script(&t, "while :; do echo 0123456789 >&2; done");
        let ended = run(&t, &r, limits(20_000, 5000)).err();
        assert_eq!(ended, Some(RunError::TooMuch));
        let r = script(&t, "printf 0123456789");
        assert_eq!(run(&t, &r, limits(20_000, 10)).unwrap().out, b"0123456789");
        assert_eq!(
            run(&t, &r, limits(20_000, 9)).err(),
            Some(RunError::TooMuch)
        );
    }

    /// Broken, git could wait for an answer on the terminal, or its error
    /// would be lost.
    #[test]
    fn input_is_closed_and_errors_are_told() {
        let t = Temp::new();
        let r = script(&t, "cat\necho 'fatal: something' >&2\nexit 3");
        let done = run(&t, &r, limits(20_000, 1000)).unwrap();
        assert_eq!((done.code, done.out.len()), (Some(3), 0));
        assert_eq!(
            succeeded(done).err(),
            Some(RunError::Failed {
                code: Some(3),
                said: "fatal: something".to_owned(),
            })
        );
        let r = t.runner(t.0.join("missing"));
        assert!(matches!(
            run(&t, &r, limits(20_000, 1000)).err(),
            Some(RunError::Start(_))
        ));
    }

    /// Broken, a connection that ssh keeps open for later would hold every
    /// fetch up to its time limit.
    #[test]
    fn something_left_behind_does_not_hold_the_answer() {
        let t = Temp::new();
        let r = script(&t, "sleep 15 >/dev/null &\necho done");
        let start = Instant::now();
        let done = run(&t, &r, limits(60_000, 1000)).unwrap();
        assert_eq!((done.code, done.out), (Some(0), b"done\n".to_vec()));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// Broken, a hook somebody put into the folder that must be empty would
    /// run in every repository.
    #[test]
    fn a_hooks_folder_that_is_not_empty_is_refused() {
        let t = Temp::new();
        let r = script(&t, "echo ran");
        assert!(run(&t, &r, limits(20_000, 1000)).is_ok());
        t.write("empty/post-index-change", "x");
        assert!(matches!(
            run(&t, &r, limits(20_000, 1000)).err(),
            Some(RunError::Start(_))
        ));
    }

    /// Broken, the worktrees of a repository would be missing with a git
    /// older than 2.36, or another repository's would be shown as its own.
    #[test]
    fn worktrees_of_an_older_git_and_of_another_repository() {
        let t = Temp::new();
        for name in ["a", "b"] {
            std::fs::create_dir_all(t.0.join(name).join(".git/objects")).unwrap();
            std::fs::create_dir_all(t.0.join(name).join(".git/refs")).unwrap();
            t.write(&format!("{name}/.git/HEAD"), "ref: refs/heads/main\n");
            t.write(&format!("{name}/.git/config"), "");
        }
        let r = script(
            &t,
            "for a in \"$@\"; do [ \"$a\" = -z ] && exit 129; done\n\
             printf 'worktree %s\\nHEAD x\\n\\n' \"$HOME/a\"",
        );
        let a = find::at(&t.0.join("a")).unwrap();
        let list = r.worktrees(&a, Trust::PlainOnly).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, t.0.join("a"));
        let b = find::at(&t.0.join("b")).unwrap();
        assert!(matches!(
            r.worktrees(&b, Trust::PlainOnly),
            Err(RunError::Parse(_))
        ));
    }
}

/// Broken, a git that hangs on Windows would leave what it started
/// running: the inner program would write its file after the limit.
#[cfg(windows)]
#[test]
fn the_time_limit_ends_the_tree_on_windows() {
    let t = Temp::new();
    let marker = t.0.join("marker");
    let inner = t.write(
        "inner.bat",
        &format!(
            "@ping -n 6 127.0.0.1 >nul\r\n@echo ran>\"{}\"\r\n",
            marker.display()
        ),
    );
    let outer = t.write(
        "outer.bat",
        &format!("@cmd /D /C \"{}\"\r\n", inner.display()),
    );
    let mut c = Command::new("cmd");
    c.args(["/D", "/C"]).arg(outer).stdin(Stdio::null());
    let ended = process::run(
        c,
        Limits {
            time: Duration::from_secs(1),
            output: 1000,
        },
        &Cancel::never(),
    );
    assert_eq!(ended.err(), Some(RunError::TimedOut));
    std::thread::sleep(Duration::from_secs(8));
    assert!(!marker.exists(), "the inner program outlived its run");
}

/// Broken, closing the screen on Windows would leave git and what it
/// started running: the inner program would write its file afterwards.
#[cfg(windows)]
#[test]
fn a_cancelled_run_ends_the_tree_on_windows() {
    let t = Temp::new();
    let marker = t.0.join("marker");
    let inner = t.write(
        "inner.bat",
        &format!(
            "@ping -n 5 127.0.0.1 >nul\r\n@echo ran>\"{}\"\r\n",
            marker.display()
        ),
    );
    let mut c = Command::new("cmd");
    c.args(["/D", "/C"]).arg(inner).stdin(Stdio::null());
    let cancel = Cancel::new();
    let flag = cancel.clone();
    let later = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        flag.cancel();
        std::time::Instant::now()
    });
    let limits = Limits {
        time: Duration::from_secs(60),
        output: 1000,
    };
    let ended = process::run(c, limits, &cancel);
    let took = later.join().unwrap().elapsed();
    assert_eq!(ended.err(), Some(RunError::Cancelled));
    assert!(took < Duration::from_secs(3), "{took:?}");
    std::thread::sleep(Duration::from_secs(7));
    assert!(!marker.exists(), "the inner program outlived its run");
}
