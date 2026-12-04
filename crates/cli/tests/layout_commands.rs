//! The layout commands of the real launcher binary: which words reach
//! them, where they look for the user's layouts and the list of trusted
//! files, and that they start nothing. A copy of the launcher runs in a
//! private directory next to fake session and window executables that
//! would leave a mark, with a cleared environment in which the home folder
//! and every XDG folder is private and standard input is no terminal.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

const BIN: &str = crabitty_brand::BINARY_NAME;

/// One window with one pane that starts a program.
const LAYOUT: &str = "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n\
                      run = [\"tool\", \"watch\"]\n";

/// Held while a test writes an executable and while one spawns a process:
/// a child forked by another thread while a file is open for writing keeps
/// that descriptor until its `exec`, and executing the file then fails.
static EXEC_FILES: Mutex<()> = Mutex::new(());

fn exec_files() -> std::sync::MutexGuard<'static, ()> {
    EXEC_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn launcher() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(BIN)
}

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        // Under `/tmp` itself: a socket address holds at most 103 bytes on
        // macOS, which its long temporary folder would overflow.
        let root =
            std::path::Path::new("/tmp").join(format!("launch-l-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "", "bin", "tools", "home", "config", "data", "state", "run", "cache", "work",
        ] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(root.join(dir))
                .unwrap();
        }
        let root = std::fs::canonicalize(root).unwrap();
        let sandbox = Self { root };
        let _files = exec_files();
        std::fs::copy(launcher(), sandbox.root.join("bin").join(BIN))
            .expect("copy the launcher (build it first)");
        // Whatever the launcher could start leaves a mark.
        for (dir, name) in [
            ("bin", crabitty_brand::SESSION_BINARY_NAME),
            ("bin", crabitty_brand::GUI_BINARY_NAME),
            ("tools", "tool"),
        ] {
            let path = sandbox.root.join(dir).join(name);
            let mark = sandbox.root.join("started");
            std::fs::write(
                &path,
                format!("#!/bin/sh\necho {name} >> '{}'\n", mark.display()),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        sandbox
    }

    /// The user's own layouts, where the launcher looks for them.
    fn layouts(&self) -> PathBuf {
        self.root
            .join("config")
            .join(crabitty_brand::DIR_NAME)
            .join("layouts")
    }

    /// The folder the list of trusted files is kept in.
    fn state(&self) -> PathBuf {
        self.root.join("state").join(crabitty_brand::DIR_NAME)
    }

    fn put(&self, path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let files = exec_files();
        let child = Command::new(self.root.join("bin").join(BIN))
            .args(args)
            .current_dir(self.root.join("work"))
            .env_clear()
            .env("PATH", self.root.join("tools"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/session-bus",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the launcher");
        drop(files);
        child.wait_with_output().expect("launcher output")
    }

    /// Nothing was started, and nothing was written outside the folders a
    /// layout command may write to.
    fn untouched(&self) {
        assert!(!self.root.join("started").exists());
        for dir in ["home", "data", "run", "cache"] {
            let left = std::fs::read_dir(self.root.join(dir)).unwrap().count();
            assert_eq!(left, 0, "{dir}");
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("text")
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("an exit status")
}

#[test]
fn help_for_layout_shows_its_usage_and_exits_zero() {
    let s = Sandbox::new("help");
    for args in [&["layout", "--help"][..], &["layout", "trust", "--help"]] {
        let out = s.run(args);
        assert_eq!(code(&out), 0, "{args:?}: {}", text(&out.stderr));
        let shown = text(&out.stdout);
        assert_eq!(shown.lines().count(), 3, "{shown}");
        assert!(
            shown.contains(&format!("{BIN} layout list [--json]")),
            "{shown}"
        );
        assert!(shown.contains("layout trust PATH [--hash HEX]"), "{shown}");
    }
    assert!(!s.state().exists());
    s.untouched();
}

#[test]
fn own_layouts_are_found_in_the_private_config_folder() {
    let s = Sandbox::new("list");
    let out = s.run(&["layout", "list"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        format!(
            "You have no layouts. A layout is a file NAME.toml in the folder {}.\n",
            s.layouts().display()
        )
    );

    s.put(&s.layouts().join("dev.toml"), LAYOUT);
    let out = s.run(&["layout", "list"]);
    assert_eq!(code(&out), 0);
    assert_eq!(text(&out.stdout), "dev  1 window, 1 pane, 1 program\n");
    assert_eq!(text(&out.stderr), "");

    let out = s.run(&["layout", "list", "--json"]);
    assert_eq!(code(&out), 0);
    let object: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(object["ok"], true);
    assert_eq!(object["layouts"][0]["name"], "dev");

    // The check names where the program would be found; it starts nothing.
    let out = s.run(&["layout", "apply", "dev", "--check"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    assert!(
        shown.contains("This file is one of your own layouts."),
        "{shown}"
    );
    assert!(
        shown.contains(&format!(
            "    1. \"tool\" \"watch\"  (found: {})\n",
            s.root.join("tools/tool").display()
        )),
        "{shown}"
    );
    assert!(!s.state().exists());
    s.untouched();
}

#[test]
fn trust_without_a_terminal_is_refused_and_a_hash_records_it() {
    let s = Sandbox::new("trust");
    let file = s.root.join("work/proj.toml");
    s.put(&file, LAYOUT);
    let f = file.to_str().unwrap();

    // By a path relative to the working folder, as a person would type it.
    let out = s.run(&["layout", "apply", "proj.toml", "--check", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let object: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(object["file"], f);
    assert_eq!(object["own"], false);
    assert_eq!(object["trusted"], false);
    let digest = object["sha256"].as_str().unwrap().to_owned();
    assert_eq!(digest.len(), 64);

    let out = s.run(&["layout", "trust", "proj.toml"]);
    assert_eq!(code(&out), 7);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            "{BIN}: {f} is not trusted, and there is no terminal to ask you on. Run this in a \
             terminal: {BIN} layout trust {f}\n"
        )
    );
    assert!(!s.state().exists());

    let out = s.run(&["layout", "trust", "proj.toml", "--hash", &digest]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        format!("{f} is now trusted. If the file changes, it must be trusted again.\n")
    );
    // The list lives in the private state folder and nowhere else.
    let kept: Vec<_> = std::fs::read_dir(s.state())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(!kept.is_empty());
    let out = s.run(&["layout", "trust", "--list", "--json"]);
    assert_eq!(code(&out), 0);
    let object: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(object["trusted"][0]["path"], f);
    assert_eq!(object["trusted"][0]["sha256"], digest.as_str());
    assert!(object["trusted"][0]["time"].as_u64().unwrap() > 1_700_000_000);

    let out = s.run(&["layout", "forget", "--all"]);
    assert_eq!(code(&out), 0);
    assert_eq!(text(&out.stdout), "No layout file is trusted any more.\n");
    s.untouched();
}

#[test]
fn each_failure_has_its_exit_status() {
    let s = Sandbox::new("status");
    s.put(&s.layouts().join("dev.toml"), LAYOUT);
    s.put(&s.root.join("work/bad.toml"), "version = 2\n[[window]]\n");
    s.put(&s.root.join("work/good.toml"), LAYOUT);
    for (args, status) in [
        (&["layout"][..], 2),
        (&["layout", "frobnicate"], 2),
        (&["layout", "apply", "bad.toml/inner.toml", "--check"], 3),
        (&["layout", "apply", "bad.toml", "--check"], 2),
        (&["layout", "apply", "nosuch", "--check"], 3),
        (&["layout", "apply", "./nosuch.toml", "--check"], 3),
        (&["layout", "trust", "nosuch.toml"], 3),
        (&["layout", "trust", "bad.toml"], 2),
        (&["layout", "apply", "bad.toml"], 2),
        (&["layout", "apply", "nosuch"], 3),
        // A file that is not one of the user's own, and no terminal.
        (&["layout", "apply", "good.toml"], 7),
        // Nothing runs whose windows could be saved, and nothing is
        // started for it.
        (&["layout", "save", "dev"], 7),
        (&["layout", "save", "other"], 4),
        (&["layout", "save", "other", "--stdout"], 4),
    ] {
        let out = s.run(args);
        assert_eq!(code(&out), status, "{args:?}: {}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "", "{args:?}");
        let said = text(&out.stderr);
        assert!(
            said.lines()
                .any(|line| line.starts_with(&format!("{BIN}: "))),
            "{args:?}: {said}"
        );
    }
    assert!(!s.state().exists());
    assert_eq!(
        std::fs::read_to_string(s.layouts().join("dev.toml")).unwrap(),
        LAYOUT
    );
    assert_eq!(std::fs::read_dir(s.layouts()).unwrap().count(), 1);
    s.untouched();
}

#[test]
fn apply_with_nothing_running_becomes_the_window_program_with_the_file_and_its_hash() {
    let s = Sandbox::new("start");
    let file = s.layouts().join("dev.toml");
    s.put(&file, LAYOUT);
    // The window program of this sandbox says what it was started with.
    let args = s.root.join("args");
    {
        let _files = exec_files();
        let gui = s.root.join("bin").join(crabitty_brand::GUI_BINARY_NAME);
        std::fs::write(
            &gui,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\nexit 42\n",
                args.display()
            ),
        )
        .unwrap();
    }
    let hash = crabitty_config::layout_trust::hex(&crabitty_config::layout_trust::sha256(
        LAYOUT.as_bytes(),
    ));
    for (words, last) in [
        (&["layout", "apply", "dev"][..], "--layout-own"),
        (&["layout", "apply", "dev", "--json"], "--layout-json"),
    ] {
        let out = s.run(words);
        // Its exit status is the command's.
        assert_eq!(code(&out), 42, "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "");
        assert_eq!(text(&out.stderr), "");
        let started = std::fs::read_to_string(&args).unwrap();
        let mut expected = vec!["--layout-file", file.to_str().unwrap()];
        expected.extend(["--layout-hash", hash.as_str(), "--layout-own"]);
        if last != "--layout-own" {
            expected.push(last);
        }
        assert_eq!(started.lines().collect::<Vec<_>>(), expected, "{words:?}");
        std::fs::remove_file(&args).unwrap();
    }
    // Nothing of the layout was started by the command itself, and no
    // file of a session or of a trust list was written.
    assert!(!s.root.join("started").exists());
    assert!(!s.state().exists());
}
