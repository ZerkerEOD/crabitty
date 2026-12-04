//! The layout commands, run in this process against private folders: a
//! fresh root (mode 0700) under the temporary folder holds the config,
//! state and home folders, the search path and the layout files. Nothing
//! here reads the home, configuration or state folder of whoever runs the
//! tests, the environment or a terminal, and nothing starts a program.
//! The running instance is a list of answers the test gives, and a start
//! of an instance is a note of its arguments: no socket is opened.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

use super::*;
use crabitty_config::layout::{TRUST_QUESTION, is_never_raw, write_layout_file};
use crabitty_config::layout_trust::{MAX_RECORDS, hex, sha256};
use crabitty_ipc::{LayoutOutcome, LayoutWindowReport, SavedLayout};

const BIN: &str = crabitty_brand::BINARY_NAME;

/// The smallest layout: one window with one pane.
const SMALL: &str = "version = 1\n[[window]]\n";

/// Two windows, three panes, one session and one program.
const DEV: &str = "version = 1\n[[window]]\nsession = \"api\"\n[[window.tab]]\n\
                   [[window.tab.pane]]\nrun = [\"tool\", \"watch\"]\n\
                   [[window.tab.pane]]\nsplit = \"down\"\n[[window]]\n";

/// A file that parses as TOML and is not a layout this build reads.
const BROKEN: &str = "version = 2\n[[window]]\n";

/// The time every command of a sandbox runs at, unless a test sets one.
const NOW: u64 = 1_700_000_000;
const NOW_SHOWN: &str = "2023-11-14 22:13 UTC";

/// The exit status a start of an instance gives in a sandbox, so that a
/// test sees it passed on.
const STARTED: u8 = 99;

struct Sandbox {
    root: PathBuf,
    now: Cell<u64>,
    home: Cell<bool>,
    /// What the running instance answers, in order. With none left, no
    /// instance runs.
    gui: RefCell<VecDeque<Result<Response, IpcError>>>,
    /// What the running instance was asked.
    asked: RefCell<Vec<Request>>,
    /// The arguments of each instance that would have been started.
    started: RefCell<Vec<Vec<OsString>>>,
}

struct Ran {
    code: u8,
    out: String,
    err: String,
}

fn os(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn text_of(path: &Path) -> &str {
    path.to_str().expect("a path of the sandbox is text")
}

/// Whether no character of `text` could move the cursor, hide text or
/// turn its direction: all that is left of a line break is `\n`.
fn harmless(text: &str) -> bool {
    text.chars()
        .all(|c| c == '\n' || !(c.is_control() || is_never_raw(c)))
}

fn json(text: &str) -> serde_json::Value {
    assert!(text.ends_with('\n'), "{text:?}");
    assert_eq!(text.lines().count(), 1, "one object on one line: {text:?}");
    assert!(harmless(text), "{text:?}");
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
}

fn keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("launch-layout-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        for dir in ["config/layouts", "home", "work", "bin"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self {
            root,
            now: Cell::new(NOW),
            home: Cell::new(true),
            gui: RefCell::default(),
            asked: RefCell::default(),
            started: RefCell::default(),
        }
    }

    /// The next answer of the running instance.
    fn answers(&self, answer: Result<Response, IpcError>) {
        self.gui.borrow_mut().push_back(answer);
    }

    /// What the running instance was asked since the last call.
    fn asked(&self) -> Vec<Request> {
        std::mem::take(&mut self.asked.borrow_mut())
    }

    /// The arguments of the instances started since the last call.
    fn started(&self) -> Vec<Vec<OsString>> {
        std::mem::take(&mut self.started.borrow_mut())
    }

    /// Whether no instance was asked and none started since the last
    /// look.
    fn kept_to_itself(&self) -> bool {
        self.asked().is_empty() && self.started().is_empty()
    }

    /// The files of the user's layouts folder, sorted.
    fn layouts(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.path("config/layouts"))
            .map(|dir| {
                dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Writes a file, with the folders above it.
    fn put(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A program on the search path that would leave a mark if anything
    /// ever started it.
    fn tool(&self) -> PathBuf {
        let path = self.put(
            "bin/tool",
            &format!("#!/bin/sh\necho ran > '{}'\n", self.path("ran").display()),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn nothing_ran(&self) -> bool {
        !self.path("ran").exists()
    }

    fn store(&self) -> PathBuf {
        TrustStore::new(&self.path("state")).path().to_path_buf()
    }

    fn run_os(&self, words: &[OsString], terminal: bool, answer: &[u8]) -> Ran {
        let mut answer = answer;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut gui = |request: &Request| {
            self.asked.borrow_mut().push(request.clone());
            self.gui
                .borrow_mut()
                .pop_front()
                .unwrap_or(Err(IpcError::NoInstance))
        };
        let mut start = |args: &[OsString]| {
            self.started.borrow_mut().push(args.to_vec());
            STARTED
        };
        let mut host = Host {
            config: Some(self.path("config")),
            state: Some(self.path("state")),
            home: self.home.get().then(|| self.path("home")),
            search: Some(self.path("bin").into_os_string()),
            terminal,
            now: self.now.get(),
            // Times in UTC, named, as when the machine's zone cannot be
            // read: no test depends on the zone of the machine it runs on.
            zone: ShownZone::unread(),
            answer: &mut answer,
            out: &mut out,
            err: &mut err,
            gui: &mut gui,
            start: &mut start,
        };
        let code = run(words, &mut host);
        Ran {
            code,
            out: String::from_utf8(out).expect("standard output is text"),
            err: String::from_utf8(err).expect("standard error is text"),
        }
    }

    /// Runs the words after `layout` with no terminal.
    fn run(&self, words: &[&str]) -> Ran {
        self.run_os(&os(words), false, b"")
    }

    /// Runs the words on a terminal where `answer` is typed.
    fn answer(&self, words: &[&str], answer: &[u8]) -> Ran {
        self.run_os(&os(words), true, answer)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- the command line ----

#[test]
fn only_the_layout_word_starts_a_layout_command() {
    let args = os(&["layout", "trust", "--list"]);
    assert_eq!(layout_words(&args), Some(&args[1..]));
    assert_eq!(layout_words(&os(&["layout"])), Some(&[][..]));
    assert_eq!(layout_words(&[]), None);
    assert_eq!(layout_words(&os(&["ls"])), None);
    assert_eq!(layout_words(&os(&["layouts", "list"])), None);
    assert_eq!(layout_words(&os(&["--new-window", "layout"])), None);
    assert_eq!(layout_words(&[OsString::from_vec(vec![b'l', 0xff])]), None);
}

#[test]
fn the_command_line_is_read_as_the_grammar_says() {
    let lower = "ab".repeat(32);
    let upper = "AB".repeat(32);
    let hash = Some([0xab_u8; 32]);
    let name = |name: &str| Target::Name(name.to_owned());
    let path = |path: &str| Target::Path(PathBuf::from(path));
    let apply = |target: Target, check: bool, json: bool| Command::Apply {
        target,
        check,
        json,
    };
    let trust = |path: &str, hash: Option<[u8; 32]>| Command::Trust {
        path: PathBuf::from(path),
        hash,
    };
    let cases: Vec<(Vec<&str>, Command)> = vec![
        (vec!["list"], Command::List { json: false }),
        (vec!["list", "--json"], Command::List { json: true }),
        (vec!["apply", "dev"], apply(name("dev"), false, false)),
        (
            vec!["apply", "--check", "dev", "--json"],
            apply(name("dev"), true, true),
        ),
        (
            vec!["apply", "v1.2_x-y"],
            apply(name("v1.2_x-y"), false, false),
        ),
        // A slash or `.toml` makes a path.
        (
            vec!["apply", "dev.toml", "--check"],
            apply(path("dev.toml"), true, false),
        ),
        (vec!["apply", "./dev"], apply(path("./dev"), false, false)),
        (
            vec!["apply", "/w/my layout", "--json"],
            apply(path("/w/my layout"), false, true),
        ),
        // After `--` a word is never an option.
        (
            vec!["apply", "--check", "--", "-odd.toml"],
            apply(path("-odd.toml"), true, false),
        ),
        (
            vec!["save", "work"],
            Command::Save(Save {
                name: "work".to_owned(),
                force: false,
                with_commands: false,
                window: None,
                stdout: false,
            }),
        ),
        (
            vec![
                "save",
                "--force",
                "work",
                "--with-commands",
                "--window",
                "main",
                "--stdout",
            ],
            Command::Save(Save {
                name: "work".to_owned(),
                force: true,
                with_commands: true,
                window: Some("main".to_owned()),
                stdout: true,
            }),
        ),
        // `trust` and `forget` take a path, whatever it looks like.
        (vec!["trust", "dev.toml"], trust("dev.toml", None)),
        (vec!["trust", "plain"], trust("plain", None)),
        (
            vec!["trust", "--hash", &lower, "/w/dev.toml"],
            trust("/w/dev.toml", hash),
        ),
        (
            vec!["trust", "/w/dev.toml", "--hash", &upper],
            trust("/w/dev.toml", hash),
        ),
        (vec!["trust", "--list"], Command::TrustList { json: false }),
        (
            vec!["trust", "--json", "--list"],
            Command::TrustList { json: true },
        ),
        (
            vec!["forget", "dev.toml"],
            Command::Forget(PathBuf::from("dev.toml")),
        ),
        (vec!["forget", "--all"], Command::ForgetAll),
        (
            vec!["forget", "--", "--all"],
            Command::Forget(PathBuf::from("--all")),
        ),
    ];
    for (words, expected) in cases {
        assert_eq!(parse(&os(&words)), Ok(expected), "{words:?}");
    }
}

#[test]
fn a_wrong_command_line_is_a_usage_error_and_touches_nothing() {
    let s = Sandbox::new("usage");
    let hash = "0".repeat(64);
    let short = "0".repeat(63);
    let not_hex = format!("{short}g");
    let cases: Vec<Vec<&str>> = vec![
        vec![],
        vec!["frobnicate"],
        vec!["--json"],
        vec!["list", "x"],
        vec!["list", "--jsn"],
        vec!["list", "--json=1"],
        vec!["apply"],
        vec!["apply", "--check"],
        vec!["apply", "a", "b", "--check"],
        vec!["apply", "bad name", "--check"],
        vec!["apply", "", "--check"],
        vec!["apply", "dev", "--yes"],
        vec!["apply", "dev", "--check=1"],
        vec!["save"],
        vec!["save", "a/b"],
        vec!["save", "a.toml/"],
        vec!["save", "x", "y"],
        vec!["save", "x", "--window"],
        vec!["save", "x", "--window", "a b"],
        vec!["save", "x", "--window", ""],
        vec!["save", "x", "--json"],
        vec!["save", "--stdout"],
        vec!["trust"],
        vec!["trust", ""],
        vec!["trust", "a.toml", "--yes"],
        vec!["trust", "--hash"],
        vec!["trust", "a.toml", "--hash"],
        vec!["trust", "a.toml", "--hash", "abc"],
        vec!["trust", "a.toml", "--hash", &short],
        vec!["trust", "a.toml", "--hash", &not_hex],
        vec!["trust", "a.toml", "b.toml"],
        vec!["trust", "a.toml", "--json"],
        vec!["trust", "--list", "a.toml"],
        vec!["trust", "--list", "--hash", &hash],
        vec!["forget"],
        vec!["forget", ""],
        vec!["forget", "a.toml", "--all"],
        vec!["forget", "a.toml", "b.toml"],
        vec!["forget", "--everything"],
        vec!["forget", "--all", "--json"],
    ];
    for words in cases {
        // On a terminal with a yes waiting: a wrong line still asks nothing.
        let ran = s.answer(&words, b"yes\n");
        assert_eq!(ran.code, 2, "{words:?}: {}", ran.err);
        let mut lines = ran.err.lines();
        let first = lines.next().unwrap();
        assert!(first.starts_with(&format!("{BIN}: ")), "{words:?}: {first}");
        assert!(first.ends_with('.'), "{words:?}: {first}");
        // The usage of the layout commands follows.
        let usage: Vec<&str> = lines.collect();
        assert_eq!(usage.len(), 3, "{words:?}: {}", ran.err);
        assert!(usage[0].contains("layout list [--json]"), "{}", ran.err);
        assert!(usage[1].contains("layout save NAME"), "{}", ran.err);
        assert!(usage[2].contains("layout forget --all"), "{}", ran.err);
        if words.contains(&"--json") {
            let object = json(&ran.out);
            assert_eq!(keys(&object), ["error", "ok"]);
            assert_eq!(object["ok"], false);
            assert_eq!(
                object["error"].as_str().unwrap(),
                first.strip_prefix(&format!("{BIN}: ")).unwrap()
            );
        } else {
            assert_eq!(ran.out, "", "{words:?}");
        }
    }
    assert!(!s.path("state").exists());
    assert_eq!(
        std::fs::read_dir(s.path("config/layouts")).unwrap().count(),
        0
    );
}

#[test]
fn a_word_echoed_in_a_usage_error_is_escaped_and_short() {
    let s = Sandbox::new("usage-words");
    let ran = s.run(&["apply", "a\u{1b}[31m\u{202e}b\nc", "--check"]);
    assert_eq!(ran.code, 2);
    assert!(harmless(&ran.err), "{:?}", ran.err);
    assert!(
        ran.err
            .contains("\"a\\u{1b}[31m\\u{202e}b\\u{a}c\" is not the name of a layout"),
        "{}",
        ran.err
    );
    assert_eq!(ran.err.lines().count(), 4);

    let long = "x".repeat(100_000);
    for words in [
        vec![long.as_str()],
        vec!["apply", &long],
        vec!["list", &long],
        vec!["trust", "a.toml", "--hash", &long],
        vec!["forget", &format!("--{long}")],
    ] {
        let ran = s.run(&words);
        assert_eq!(ran.code, 2);
        assert!(ran.err.len() < 2_000, "{}", ran.err.len());
    }

    // A word that is not text.
    let ran = s.run_os(&[OsString::from_vec(vec![b'l', 0xff, 0x1b])], false, b"");
    assert_eq!(ran.code, 2);
    assert!(harmless(&ran.err), "{:?}", ran.err);
    assert!(ran.err.contains("\"l\u{fffd}\\u{1b}\""), "{}", ran.err);
}

// ---- exit status 0: list, check ----

#[test]
fn list_names_each_own_layout_with_what_it_holds() {
    let s = Sandbox::new("list");
    let dir = s.path("config/layouts");
    let empty = format!(
        "You have no layouts. A layout is a file NAME.toml in the folder {}.\n",
        shown_path(&dir)
    );
    let ran = s.run(&["list"]);
    assert_eq!(
        (ran.code, ran.out.as_str(), ran.err.as_str()),
        (0, empty.as_str(), "")
    );
    let object = json(&s.run(&["list", "--json"]).out);
    assert_eq!(keys(&object), ["error", "layouts", "ok"]);
    assert_eq!(object["layouts"], serde_json::json!([]));

    s.put("config/layouts/dev.toml", DEV);
    s.put("config/layouts/a.toml", SMALL);
    let broken = s.put("config/layouts/broken.toml", BROKEN);
    // Not layouts: another ending, a name that is not a layout name, a
    // file in a folder below.
    s.put("config/layouts/notes.txt", SMALL);
    s.put("config/layouts/bad name.toml", SMALL);
    s.put("config/layouts/sub/inner.toml", SMALL);

    let ran = s.run(&["list"]);
    assert_eq!(ran.code, 0);
    assert_eq!(ran.err, "");
    let lines: Vec<&str> = ran.out.lines().collect();
    assert_eq!(lines.len(), 3, "{}", ran.out);
    assert_eq!(lines[0], "a       1 window, 1 pane, 0 programs");
    let error = format!("broken  has an error: {}:1:", shown_path(&broken));
    assert!(lines[1].starts_with(&error), "{}", lines[1]);
    assert_eq!(lines[2], "dev     2 windows, 3 panes, 1 program");

    let ran = s.run(&["list", "--json"]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    let object = json(&ran.out);
    assert_eq!(object["ok"], true);
    assert!(object["error"].is_null());
    let layouts = object["layouts"].as_array().unwrap();
    assert_eq!(layouts.len(), 3);
    for listed in layouts {
        assert_eq!(
            keys(listed),
            ["error", "name", "panes", "path", "programs", "windows"]
        );
    }
    assert_eq!(
        layouts[0],
        serde_json::json!({
            "name": "a", "path": text_of(&dir.join("a.toml")),
            "windows": 1, "panes": 1, "programs": 0, "error": null,
        })
    );
    assert_eq!(layouts[1]["name"], "broken");
    assert!(layouts[1]["windows"].is_null());
    assert!(layouts[1]["panes"].is_null());
    assert!(layouts[1]["programs"].is_null());
    assert_eq!(
        format!(
            "broken  has an error: {}",
            layouts[1]["error"].as_str().unwrap()
        ),
        lines[1]
    );
    assert_eq!(
        layouts[2],
        serde_json::json!({
            "name": "dev", "path": text_of(&dir.join("dev.toml")),
            "windows": 2, "panes": 3, "programs": 1, "error": null,
        })
    );
    assert!(!s.path("state").exists());
}

#[test]
fn list_without_a_layouts_folder_is_empty_and_a_file_in_its_place_fails() {
    let s = Sandbox::new("list-folder");
    std::fs::remove_dir(s.path("config/layouts")).unwrap();
    let ran = s.run(&["list"]);
    assert_eq!(ran.code, 0);
    assert!(ran.out.starts_with("You have no layouts. "), "{}", ran.out);
    assert!(!s.path("config/layouts").exists());

    let file = s.put("config/layouts", "not a folder");
    let ran = s.run(&["list"]);
    assert_eq!(ran.code, 1);
    assert_eq!(ran.out, "");
    let start = format!(
        "{BIN}: cannot read the folder of your layouts, {}: ",
        shown_path(&file)
    );
    assert!(ran.err.starts_with(&start), "{}", ran.err);
    assert_eq!(ran.err.lines().count(), 1);
    let ran = s.run(&["list", "--json"]);
    assert_eq!(ran.code, 1);
    assert_eq!(json(&ran.out)["ok"], false);
}

#[test]
fn check_of_an_own_layout_prints_what_it_would_do_and_does_nothing() {
    let s = Sandbox::new("check-own");
    let tool = s.tool();
    let file = s.put("config/layouts/dev.toml", DEV);
    let digest = hex(&sha256(DEV.as_bytes()));
    let ran = s.run(&["apply", "dev", "--check"]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    let lines: Vec<&str> = ran.out.lines().collect();
    assert_eq!(lines[0], format!("Layout file  {}", shown_path(&file)));
    assert_eq!(lines[1], format!("SHA-256      {digest}"));
    assert_eq!(
        lines[2],
        "This file is one of your own layouts. Applying it will:"
    );
    assert_eq!(lines[3], "");
    assert_eq!(lines[4], "  open 2 windows with 3 panes");
    assert_eq!(lines[5], "  create session \"api\"");
    assert_eq!(lines[6], "  start 1 program:");
    assert_eq!(
        lines[7],
        format!("    1. \"tool\" \"watch\"  (found: {})", shown_path(&tool))
    );
    assert_eq!(lines[lines.len() - 2], "");
    assert_eq!(lines[lines.len() - 1], "Nothing else is run.");
    assert!(ran.out.ends_with("\n\nNothing else is run.\n"));
    assert!(!ran.out.contains("trust"));

    // The same file named by its path, and through a link from elsewhere.
    let by_path = s.run(&["apply", text_of(&file), "--check"]);
    assert_eq!((by_path.code, by_path.out.as_str()), (0, ran.out.as_str()));
    let link = s.path("work/link.toml");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let by_link = s.run(&["apply", text_of(&link), "--check"]);
    assert_eq!((by_link.code, by_link.out.as_str()), (0, ran.out.as_str()));

    // An own layout needs no trust, and asking for it records nothing.
    for path in [&file, &link] {
        let ran = s.answer(&["trust", text_of(path)], b"yes\n");
        assert_eq!(ran.code, 0);
        assert_eq!(ran.err, "");
        assert_eq!(
            ran.out,
            format!(
                "{} is one of your own layouts and needs no trust.\n",
                shown_path(&file)
            )
        );
    }

    let object = json(&s.run(&["apply", "dev", "--check", "--json"]).out);
    assert_eq!(
        keys(&object),
        [
            "error", "file", "ok", "own", "programs", "sha256", "trusted", "windows"
        ]
    );
    assert_eq!(object["ok"], true);
    assert!(object["error"].is_null());
    assert_eq!(object["file"], text_of(&file));
    assert_eq!(object["sha256"], digest.as_str());
    assert_eq!(object["own"], true);
    assert_eq!(object["trusted"], true);
    assert_eq!(object["programs"], 1);
    assert_eq!(
        object["windows"],
        serde_json::json!([
            {"name": "api", "kind": "session", "placed": [], "not_placed": [], "note": null},
            {"name": null, "kind": "plain", "placed": [], "not_placed": [], "note": null},
        ])
    );

    assert!(!s.path("state").exists());
    assert!(s.nothing_ran());
}

#[test]
fn what_makes_a_file_one_of_your_own_layouts() {
    let s = Sandbox::new("own");
    let own = |path: &Path| {
        let ran = s.run(&["apply", text_of(path), "--check", "--json"]);
        assert_eq!(ran.code, 0, "{}", ran.err);
        let object = json(&ran.out);
        (
            object["own"].as_bool().unwrap(),
            object["trusted"].as_bool().unwrap(),
            PathBuf::from(object["file"].as_str().unwrap()),
        )
    };
    // Directly in the layouts folder, with a layout name.
    let direct = s.put("config/layouts/dev.toml", SMALL);
    assert_eq!(own(&direct), (true, true, direct.clone()));
    // In a folder below it, or with a name that is not a layout name.
    let below = s.put("config/layouts/sub/dev.toml", SMALL);
    assert_eq!(own(&below), (false, false, below.clone()));
    let spaced = s.put("config/layouts/my layout.toml", SMALL);
    assert_eq!(own(&spaced), (false, false, spaced.clone()));
    // Anywhere else.
    let project = s.put("work/proj/dev.toml", SMALL);
    assert_eq!(own(&project), (false, false, project.clone()));
    // A link in the layouts folder is the layout of that name, as it is
    // when it is named: the person put it there.
    let linked = s.path("config/layouts/linked.toml");
    std::os::unix::fs::symlink(&project, &linked).unwrap();
    assert_eq!(own(&linked), (true, true, linked.clone()));
    let named = s.run(&["apply", "linked", "--check", "--json"]);
    assert_eq!(json(&named.out)["own"], true);
    // A link elsewhere to a project file is that project file.
    let away = s.path("work/away.toml");
    std::os::unix::fs::symlink(&project, &away).unwrap();
    assert_eq!(own(&away), (false, false, project.clone()));
    // The layouts folder reached through a link is still that folder.
    let door = s.path("work/door");
    std::os::unix::fs::symlink(s.path("config/layouts"), &door).unwrap();
    assert_eq!(own(&door.join("dev.toml")), (true, true, direct));
}

// ---- trust ----

#[test]
fn a_file_is_trusted_after_yes_and_only_at_its_path_with_its_bytes() {
    let s = Sandbox::new("trust");
    let tool = s.tool();
    let file = s.put("work/proj/dev-layout.toml", DEV);
    let f = text_of(&file);
    let digest = hex(&sha256(DEV.as_bytes()));

    // The check: the list of what the file would do.
    let check = s.run(&["apply", f, "--check"]);
    assert_eq!((check.code, check.err.as_str()), (0, ""));
    let lines: Vec<&str> = check.out.lines().collect();
    assert_eq!(lines[0], format!("Layout file  {f}"));
    assert_eq!(lines[1], format!("SHA-256      {digest}"));
    assert_eq!(
        lines[2],
        "This file is not one of your own layouts. If you trust it, applying it will:"
    );
    assert_eq!(
        lines[7],
        format!("    1. \"tool\" \"watch\"  (found: {})", shown_path(&tool))
    );
    assert_eq!(
        lines[lines.len() - 1],
        "Nothing else is run. If the file changes you are asked again."
    );
    let untrusted = json(&s.run(&["apply", f, "--check", "--json"]).out);
    assert_eq!(untrusted["own"], false);
    assert_eq!(untrusted["trusted"], false);
    assert_eq!(untrusted["sha256"], digest.as_str());
    assert!(!s.path("state").exists());

    // No terminal: refused, with the line that says what to run.
    let refused = s.run(&["trust", f]);
    assert_eq!(refused.code, 7);
    assert_eq!(refused.out, "");
    assert_eq!(
        refused.err,
        format!(
            "{BIN}: {f} is not trusted, and there is no terminal to ask you on. Run this in a \
             terminal: {BIN} layout trust {f}\n"
        )
    );
    assert!(!s.path("state").exists());

    // On a terminal the question is the check text, byte for byte, and
    // then the question. Only `yes` and Enter is a yes.
    let prompt = format!("{}{TRUST_QUESTION}", check.out);
    let no = format!("{BIN}: {f} was not trusted, because the answer was not yes.\n");
    let answers: [&[u8]; 16] = [
        b"no\n",
        b"n\n",
        b"y\n",
        b"YES\n",
        b"Yes\n",
        b"yes",
        b" yes\n",
        b"yes \n",
        b"yes\0\n",
        b"yes\r",
        b"ja\n",
        b"yess\n",
        b"yesyesyes\n",
        b"",
        b"\n",
        b"\xff\xfe\n",
    ];
    for answer in answers {
        let ran = s.answer(&["trust", f], answer);
        assert_eq!(ran.code, 7, "{answer:?}");
        assert_eq!(ran.out, "", "{answer:?}");
        let said = ran
            .err
            .strip_prefix(&prompt)
            .expect("the prompt comes first");
        // After an answer without Enter the message starts a new line.
        let ended = answer.ends_with(b"\n") && answer.len() <= MAX_ANSWER_BYTES;
        let expected = if ended { no.clone() } else { format!("\n{no}") };
        assert_eq!(said, expected, "{answer:?}");
        assert!(!s.path("state").exists(), "{answer:?}");
    }

    for yes in [&b"yes\n"[..], b"yes\r\n", b"yes\nno\n"] {
        let ran = s.answer(&["trust", f], yes);
        assert_eq!(ran.code, 0, "{}", ran.err);
        assert_eq!(ran.err, prompt);
        assert_eq!(
            ran.out,
            format!("{f} is now trusted. If the file changes, it must be trusted again.\n")
        );
        assert_eq!(mode_of(&s.store()), 0o600);
        assert_eq!(mode_of(&s.path("state")), 0o700);

        // Trusted: no question again, with or without a terminal.
        for terminal in [false, true] {
            let again = s.run_os(&os(&["trust", f]), terminal, b"no\n");
            assert_eq!(again.code, 0);
            assert_eq!(again.err, "");
            assert_eq!(
                again.out,
                format!("{f} is already trusted with this content.\n")
            );
        }
        let trusted = json(&s.run(&["apply", f, "--check", "--json"]).out);
        assert_eq!(trusted["trusted"], true);
        // The check text does not change with trust.
        assert_eq!(s.run(&["apply", f, "--check"]).out, check.out);

        let listed = s.run(&["trust", "--list"]);
        assert_eq!((listed.code, listed.err.as_str()), (0, ""));
        assert_eq!(listed.out, format!("{NOW_SHOWN}  {digest}  {f}\n"));
        let object = json(&s.run(&["trust", "--list", "--json"]).out);
        assert_eq!(keys(&object), ["error", "ok", "trusted"]);
        assert_eq!(
            object["trusted"],
            serde_json::json!([{"path": f, "sha256": digest, "time": NOW}])
        );

        let forgotten = s.run(&["forget", f]);
        assert_eq!((forgotten.code, forgotten.err.as_str()), (0, ""));
        assert_eq!(forgotten.out, format!("{f} is no longer trusted.\n"));
        let nothing = s.run(&["forget", f]);
        assert_eq!((nothing.code, nothing.err.as_str()), (0, ""));
        assert_eq!(
            nothing.out,
            format!("{f} was not trusted; nothing was changed.\n")
        );
        assert_eq!(s.run(&["trust", f]).code, 7);
    }
    assert_eq!(
        s.run(&["trust", "--list"]).out,
        "No layout file is trusted.\n"
    );

    // The same bytes at another path, and one byte changed at this path.
    assert_eq!(s.answer(&["trust", f], b"yes\n").code, 0);
    let copy = s.put("work/other/dev-layout.toml", DEV);
    let c = text_of(&copy);
    assert_eq!(
        json(&s.run(&["apply", c, "--check", "--json"]).out)["trusted"],
        false
    );
    assert_eq!(s.run(&["trust", c]).code, 7);
    let changed = DEV.replace("watch", "catch");
    std::fs::write(&file, &changed).unwrap();
    let after = json(&s.run(&["apply", f, "--check", "--json"]).out);
    assert_eq!(after["trusted"], false);
    assert_eq!(after["sha256"], hex(&sha256(changed.as_bytes())).as_str());
    let asked = s.answer(&["trust", f], b"no\n");
    assert_eq!(asked.code, 7);
    assert!(asked.err.contains("\"tool\" \"catch\""), "{}", asked.err);
    // Trusting the new content replaces the record of that path.
    assert_eq!(s.answer(&["trust", f], b"yes\n").code, 0);
    assert_eq!(s.answer(&["trust", c], b"yes\n").code, 0);
    let both = json(&s.run(&["trust", "--list", "--json"]).out);
    assert_eq!(
        both["trusted"],
        serde_json::json!([
            {"path": f, "sha256": hex(&sha256(changed.as_bytes())), "time": NOW},
            {"path": c, "sha256": digest, "time": NOW},
        ])
    );

    // A file that is gone can still be forgotten, by the path it had.
    std::fs::remove_file(&copy).unwrap();
    assert_eq!(s.run(&["trust", c]).code, 3);
    let gone = s.run(&["forget", c]);
    assert_eq!(gone.code, 0);
    assert_eq!(gone.out, format!("{c} is no longer trusted.\n"));

    // Everything at once.
    let all = s.run(&["forget", "--all"]);
    assert_eq!((all.code, all.err.as_str()), (0, ""));
    assert_eq!(all.out, "No layout file is trusted any more.\n");
    assert!(!s.store().exists());
    let none = s.run(&["forget", "--all"]);
    assert_eq!(none.code, 0);
    assert_eq!(
        none.out,
        "No layout file was trusted; nothing was changed.\n"
    );
    assert_eq!(
        json(&s.run(&["apply", f, "--check", "--json"]).out)["trusted"],
        false
    );

    assert!(s.nothing_ran());
}

#[test]
fn a_link_to_a_file_is_trusted_as_the_file_it_leads_to() {
    let s = Sandbox::new("trust-link");
    let file = s.put("work/proj/dev.toml", SMALL);
    let link = s.path("work/link.toml");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let ran = s.answer(&["trust", text_of(&link)], b"yes\n");
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(
        ran.err
            .starts_with(&format!("Layout file  {}\n", text_of(&file))),
        "{}",
        ran.err
    );
    let listed = json(&s.run(&["trust", "--list", "--json"]).out);
    assert_eq!(listed["trusted"][0]["path"], text_of(&file));
    // Trusted by either way to it; forgotten by either way too.
    for path in [&file, &link] {
        let ran = s.run(&["apply", text_of(path), "--check", "--json"]);
        assert_eq!(json(&ran.out)["trusted"], true);
    }
    let ran = s.run(&["forget", text_of(&link)]);
    assert_eq!(
        ran.out,
        format!("{} is no longer trusted.\n", text_of(&file))
    );
    // The link now leads to other content at another path: not trusted.
    assert_eq!(
        s.run(&[
            "trust",
            text_of(&file),
            "--hash",
            &hex(&sha256(SMALL.as_bytes()))
        ])
        .code,
        0
    );
    let other = s.put("work/proj/other.toml", SMALL);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&other, &link).unwrap();
    let ran = s.run(&["apply", text_of(&link), "--check", "--json"]);
    assert_eq!(json(&ran.out)["trusted"], false);
}

#[test]
fn a_hash_records_trust_for_exactly_that_content_without_a_question() {
    let s = Sandbox::new("trust-hash");
    let file = s.put("work/dev.toml", DEV);
    let f = text_of(&file);
    let digest = hex(&sha256(DEV.as_bytes()));
    let other = hex(&sha256(SMALL.as_bytes()));

    // Another hash: refused, on a terminal too, and nothing is asked.
    for terminal in [false, true] {
        let ran = s.run_os(&os(&["trust", f, "--hash", &other]), terminal, b"yes\n");
        assert_eq!(ran.code, 7);
        assert_eq!(ran.out, "");
        assert_eq!(
            ran.err,
            format!(
                "{BIN}: the SHA-256 of {f} is {digest}, which is not the one given with --hash; \
                 nothing was recorded.\n"
            )
        );
        assert!(!s.path("state").exists());
    }

    let ran = s.run(&["trust", "--hash", &digest.to_uppercase(), f]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    assert_eq!(
        ran.out,
        format!("{f} is now trusted. If the file changes, it must be trusted again.\n")
    );
    assert_eq!(
        s.run(&["trust", "--list"]).out,
        format!("{NOW_SHOWN}  {digest}  {f}\n")
    );
    // A wrong hash for a file that is trusted is still refused.
    assert_eq!(s.run(&["trust", f, "--hash", &other]).code, 7);
    assert_eq!(s.run(&["trust", f, "--hash", &digest]).code, 0);
}

#[test]
fn the_oldest_record_goes_when_there_are_more_than_the_list_holds() {
    let s = Sandbox::new("trust-many");
    for n in 0..=MAX_RECORDS {
        let text = format!("{SMALL}# {n}\n");
        let file = s.put(&format!("work/many/l{n}.toml"), &text);
        s.now.set(1_000 + n as u64);
        let ran = s.run(&[
            "trust",
            text_of(&file),
            "--hash",
            &hex(&sha256(text.as_bytes())),
        ]);
        assert_eq!(ran.code, 0, "{n}: {}", ran.err);
    }
    let object = json(&s.run(&["trust", "--list", "--json"]).out);
    let records = object["trusted"].as_array().unwrap();
    assert_eq!(records.len(), MAX_RECORDS);
    assert_eq!(records[0]["path"], text_of(&s.path("work/many/l1.toml")));
    assert_eq!(records[0]["time"], 1_001);
    let last = &records[MAX_RECORDS - 1];
    assert_eq!(
        last["path"],
        text_of(&s.path(&format!("work/many/l{MAX_RECORDS}.toml")))
    );
    assert_eq!(s.run(&["trust", "--list"]).out.lines().count(), MAX_RECORDS);
    let first = s.run(&[
        "apply",
        text_of(&s.path("work/many/l0.toml")),
        "--check",
        "--json",
    ]);
    assert_eq!(json(&first.out)["trusted"], false);
    let second = s.run(&[
        "apply",
        text_of(&s.path("work/many/l1.toml")),
        "--check",
        "--json",
    ]);
    assert_eq!(json(&second.out)["trusted"], true);
}

// ---- exit status 1 ----

#[test]
fn a_trust_list_other_users_can_read_is_refused_until_it_is_removed() {
    let s = Sandbox::new("store-mode");
    let file = s.put("work/dev.toml", SMALL);
    let f = text_of(&file);
    let digest = hex(&sha256(SMALL.as_bytes()));
    assert_eq!(s.run(&["trust", f, "--hash", &digest]).code, 0);
    let store = s.store();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();
    let bytes = std::fs::read(&store).unwrap();

    let start = format!("{BIN}: the list of trusted layout files was not used: ");
    let end = format!(
        " To remove the list, after which every file must be trusted again: {BIN} layout forget \
         --all\n"
    );
    let refused = |ran: &Ran| {
        assert_eq!(ran.code, 1, "{}", ran.err);
        assert!(ran.err.starts_with(&start), "{}", ran.err);
        assert!(ran.err.ends_with(&end), "{}", ran.err);
        assert_eq!(ran.err.lines().count(), 1);
    };
    let ran = s.run(&["trust", "--list"]);
    refused(&ran);
    assert_eq!(ran.out, "");
    let ran = s.run(&["trust", "--list", "--json"]);
    refused(&ran);
    let object = json(&ran.out);
    assert_eq!(keys(&object), ["error", "ok"]);
    assert_eq!(object["ok"], false);
    assert_eq!(
        format!("{BIN}: {}\n", object["error"].as_str().unwrap()),
        ran.err
    );
    // No question is asked when the answer could not be kept.
    let ran = s.answer(&["trust", f], b"yes\n");
    refused(&ran);
    refused(&s.run(&["trust", f, "--hash", &digest]));
    refused(&s.run(&["forget", f]));
    assert_eq!(std::fs::read(&store).unwrap(), bytes);

    // A check still works, and says it does not know.
    let ran = s.run(&["apply", f, "--check"]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    let ran = s.run(&["apply", f, "--check", "--json"]);
    assert_eq!(ran.code, 0);
    assert!(json(&ran.out)["trusted"].is_null());

    // The way out the message names.
    let ran = s.run(&["forget", "--all"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(ran.out, "No layout file is trusted any more.\n");
    assert_eq!(
        s.run(&["trust", "--list"]).out,
        "No layout file is trusted.\n"
    );
    assert_eq!(s.run(&["trust", f, "--hash", &digest]).code, 0);
}

#[test]
fn a_state_folder_that_cannot_be_used_fails_and_says_why() {
    let s = Sandbox::new("state-file");
    let file = s.put("work/dev.toml", SMALL);
    let f = text_of(&file);
    s.put("state", "a file where the state folder should be");
    for words in [
        vec!["trust", f, "--hash", &hex(&sha256(SMALL.as_bytes()))],
        vec!["trust", "--list"],
    ] {
        let ran = s.run(&words);
        assert_eq!(ran.code, 1, "{words:?}: {}", ran.err);
        assert_eq!(ran.out, "");
        assert!(
            ran.err.starts_with(&format!("{BIN}: cannot ")),
            "{}",
            ran.err
        );
        assert!(ran.err.ends_with(".\n"), "{}", ran.err);
        assert_eq!(ran.err.lines().count(), 1);
    }
    assert_eq!(
        std::fs::read_to_string(s.path("state")).unwrap(),
        "a file where the state folder should be"
    );
}

#[test]
fn without_a_home_folder_every_command_fails_plainly() {
    let s = Sandbox::new("no-home");
    let file = s.put("work/dev.toml", SMALL);
    s.put("config/layouts/dev.toml", SMALL);
    s.home.set(false);
    for words in [
        vec!["list"],
        vec!["apply", "dev", "--check"],
        vec!["apply", text_of(&file), "--check"],
        vec!["trust", text_of(&file)],
        vec!["trust", "--list"],
        vec!["forget", text_of(&file)],
        vec!["forget", "--all"],
    ] {
        let ran = s.run(&words);
        assert_eq!(ran.code, 1, "{words:?}");
        assert_eq!(ran.out, "");
        assert_eq!(
            ran.err,
            format!("{BIN}: cannot find your settings folder, because no home folder is set.\n")
        );
    }
    assert!(!s.path("state").exists());
}

#[test]
fn a_file_that_may_not_be_read_fails() {
    let s = Sandbox::new("unreadable");
    let file = s.put("work/secret.toml", SMALL);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        // Whoever runs this may read everything; there is nothing to see.
        return;
    }
    let ran = s.run(&["apply", text_of(&file), "--check"]);
    assert_eq!(ran.code, 1);
    assert_eq!(ran.out, "");
    let lines: Vec<&str> = ran.err.lines().collect();
    assert_eq!(lines.len(), 2, "{}", ran.err);
    assert!(
        lines[0].starts_with(&format!("{}:1:1: cannot open the file: ", text_of(&file))),
        "{}",
        ran.err
    );
    assert_eq!(
        lines[1],
        format!("{BIN}: the layout file could not be read.")
    );
}

// ---- exit status 2: the file has errors ----

#[test]
fn a_file_with_errors_is_reported_line_by_line_and_never_used() {
    let s = Sandbox::new("errors");
    let file = s.put("work/bad.toml", BROKEN);
    let f = text_of(&file);
    let last = format!("{BIN}: the layout file has errors and was not used.");
    let ran = s.run(&["apply", f, "--check"]);
    assert_eq!(ran.code, 2);
    assert_eq!(ran.out, "");
    let lines: Vec<&str> = ran.err.lines().collect();
    assert!(lines.len() >= 2, "{}", ran.err);
    assert_eq!(lines[lines.len() - 1], last);
    for line in &lines[..lines.len() - 1] {
        assert!(line.starts_with(&format!("{f}:1:")), "{line}");
    }

    // The same lines for `trust`, which asks nothing about such a file.
    let asked = s.answer(&["trust", f], b"yes\n");
    assert_eq!((asked.code, asked.out.as_str()), (2, ""));
    assert_eq!(asked.err, ran.err);
    let hashed = s.run(&["trust", f, "--hash", &hex(&sha256(BROKEN.as_bytes()))]);
    assert_eq!(hashed.code, 2);
    assert!(!s.path("state").exists());

    // With `--json` the object carries the first error.
    let ran = s.run(&["apply", f, "--check", "--json"]);
    assert_eq!(ran.code, 2);
    let object = json(&ran.out);
    assert_eq!(keys(&object), ["error", "ok"]);
    assert_eq!(object["ok"], false);
    assert_eq!(object["error"], lines[0]);

    // Text that is not TOML at all, and bytes that are not text.
    for bytes in [&b"version = \n"[..], b"\xff\xfe\x00", b""] {
        std::fs::write(&file, bytes).unwrap();
        let ran = s.run(&["apply", f, "--check"]);
        assert_eq!(ran.code, 2, "{bytes:?}");
        assert!(harmless(&ran.err), "{:?}", ran.err);
        assert_eq!(ran.err.lines().last(), Some(last.as_str()));
    }

    // One of the user's own layouts, by name.
    let own = s.put("config/layouts/broken.toml", BROKEN);
    let ran = s.run(&["apply", "broken", "--check"]);
    assert_eq!(ran.code, 2);
    assert!(
        ran.err.starts_with(&format!("{}:1:", text_of(&own))),
        "{}",
        ran.err
    );
}

#[test]
fn a_device_or_a_folder_is_not_opened_as_a_layout_file() {
    let s = Sandbox::new("not-a-file");
    let folder = s.path("work/folder.toml");
    std::fs::create_dir(&folder).unwrap();
    for path in ["/dev/null", text_of(&folder), text_of(&s.path("work"))] {
        for command in ["apply", "trust"] {
            let words = if command == "apply" {
                vec![command, path, "--check"]
            } else {
                vec![command, path]
            };
            let ran = s.answer(&words, b"yes\n");
            assert_eq!(ran.code, 2, "{words:?}: {}", ran.err);
            assert_eq!(ran.out, "");
            assert_eq!(
                ran.err,
                format!(
                    "{path}:1:1: this is not a regular file\n{BIN}: the layout file could not \
                     be read.\n"
                )
            );
        }
    }
    assert!(!s.path("state").exists());
}

// ---- exit status 3: no such layout ----

#[test]
fn a_layout_that_does_not_exist_is_its_own_exit_status() {
    let s = Sandbox::new("missing");
    s.put("work/file.toml", SMALL);
    let ran = s.run(&["apply", "nosuch", "--check"]);
    assert_eq!(ran.code, 3);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        format!("{BIN}: you have no layout named nosuch. To see your layouts: {BIN} layout list\n")
    );
    let dangling = s.path("work/dangling.toml");
    std::os::unix::fs::symlink(s.path("work/nowhere.toml"), &dangling).unwrap();
    for path in [
        s.path("work/nosuch.toml"),
        s.path("nowhere/at/all.toml"),
        s.path("work/file.toml/inside.toml"),
        dangling,
    ] {
        let p = text_of(&path);
        let message = format!("{BIN}: there is no layout file at {p}.\n");
        let ran = s.run(&["apply", p, "--check"]);
        assert_eq!(
            (ran.code, ran.out.as_str(), ran.err.as_str()),
            (3, "", message.as_str())
        );
        let ran = s.answer(&["trust", p], b"yes\n");
        assert_eq!(
            (ran.code, ran.out.as_str(), ran.err.as_str()),
            (3, "", message.as_str())
        );
        let ran = s.run(&["apply", p, "--check", "--json"]);
        assert_eq!(ran.code, 3);
        assert_eq!(
            json(&ran.out),
            serde_json::json!({"ok": false, "error": format!("there is no layout file at {p}.")})
        );
    }
    // Forgetting a file that never was is no error: nothing was trusted.
    let ran = s.run(&["forget", text_of(&s.path("work/nosuch.toml"))]);
    assert_eq!(ran.code, 0);
    assert!(!s.path("state").exists());
}

// ---- apply: the running instance ----

fn window(name: Option<&str>, placed: &[&str], not_placed: &[&str]) -> LayoutWindowReport {
    LayoutWindowReport {
        name: name.map(str::to_owned),
        session: name.is_some(),
        placed: placed.iter().map(|&p| p.to_owned()).collect(),
        not_placed: not_placed.iter().map(|&p| p.to_owned()).collect(),
        note: None,
    }
}

/// What an instance answers when both windows of `DEV` opened.
fn both_opened() -> LayoutReport {
    LayoutReport {
        outcome: LayoutOutcome::Done,
        message: "Opened 2 windows from dev.".to_owned(),
        details: Vec::new(),
        windows: vec![
            window(Some("api"), &["size"], &["workspace"]),
            window(None, &[], &[]),
        ],
        programs: 1,
    }
}

fn apply_of(file: &Path, text: &str, user: bool) -> Request {
    Request::LayoutApply {
        path: OsBytes::from_os_str(file.as_os_str()),
        file_hash: sha256(text.as_bytes()),
        user,
    }
}

#[test]
fn apply_hands_the_file_and_the_hash_of_what_was_read_to_the_running_instance() {
    let s = Sandbox::new("apply-done");
    s.tool();
    let own = s.put("config/layouts/dev.toml", DEV);
    let lines = "Opened 2 windows from dev.\n\
                 Window 1, session api: Applied from the layout: size. Not applied: workspace.\n";

    // By name: one of the user's own layouts, which needs no trust.
    s.answers(Ok(Response::LayoutApplied(both_opened())));
    let ran = s.run(&["apply", "dev"]);
    assert_eq!(
        (ran.code, ran.out.as_str(), ran.err.as_str()),
        (0, lines, "")
    );
    assert_eq!(s.asked(), [apply_of(&own, DEV, true)]);
    assert!(s.started().is_empty());

    // By path, the same file is still the user's own.
    s.answers(Ok(Response::LayoutApplied(both_opened())));
    let ran = s.run(&["apply", text_of(&own)]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(s.asked(), [apply_of(&own, DEV, true)]);

    // A file elsewhere that starts nothing is asked about all the same,
    // and is handed over as a file that is not the user's own.
    let other = s.put("work/small.toml", SMALL);
    let ran = s.run(&["apply", text_of(&other)]);
    assert_eq!(ran.code, EXIT_REFUSED, "{}", ran.err);
    assert!(s.kept_to_itself());
    s.answers(Ok(Response::LayoutApplied(LayoutReport::default())));
    let ran = s.answer(&["apply", text_of(&other)], b"yes\n");
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(s.asked(), [apply_of(&other, SMALL, false)]);

    // Nothing of this started a program or an instance.
    assert!(s.started().is_empty());
    assert!(s.nothing_ran());
}

#[test]
fn each_way_an_apply_ends_has_its_exit_status() {
    let s = Sandbox::new("apply-codes");
    s.tool();
    s.put("config/layouts/dev.toml", DEV);
    for (outcome, code) in [
        (LayoutOutcome::Failed, 1),
        (LayoutOutcome::Errors, 2),
        (LayoutOutcome::Refused, EXIT_REFUSED),
    ] {
        let report = LayoutReport {
            outcome,
            message: "The windows are not all there.".to_owned(),
            details: vec!["line 3: this is wrong".to_owned()],
            windows: vec![LayoutWindowReport {
                note: Some("This window could not be opened.".to_owned()),
                ..LayoutWindowReport::default()
            }],
            programs: 0,
        };
        s.answers(Ok(Response::LayoutApplied(report)));
        let ran = s.run(&["apply", "dev"]);
        assert_eq!(
            (ran.code, ran.out.as_str(), ran.err.as_str()),
            (
                code,
                "",
                "line 3: this is wrong\nThe windows are not all there.\n\
                 Window 1: This window could not be opened.\n"
            ),
            "{outcome:?}"
        );
        assert_eq!(s.asked().len(), 1);
    }

    // Exit status 5: the instance that runs cannot do this.
    s.answers(Err(IpcError::Incompatible));
    let ran = s.run(&["apply", "dev"]);
    assert_eq!(ran.code, 5);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        format!(
            "{BIN}: the {0} that is running is another version than this command and cannot \
             apply or save layouts for it. Close all its windows, start it again, and run this \
             command again.\n",
            crabitty_brand::PRODUCT_NAME
        )
    );

    // Exit status 1: an answer that is no answer to this, a sentence in
    // its place, and an instance that cannot be asked.
    for answer in [
        Ok(Response::Done),
        Ok(Response::LayoutSaved(LayoutSaved::NoWindow)),
        Ok(Response::Failed(
            "layouts cannot be applied or saved on this system yet".to_owned(),
        )),
        Ok(Response::Failed("odd\x1b[2J\nlines".to_owned())),
        Err(IpcError::Unresponsive),
        Err(IpcError::Protocol("bad \x07 frame".to_owned())),
        // An answer over the limits of an answer is not believed.
        Ok(Response::LayoutApplied(LayoutReport {
            windows: vec![LayoutWindowReport::default(); 17],
            ..LayoutReport::default()
        })),
    ] {
        s.answers(answer);
        let ran = s.run(&["apply", "dev"]);
        assert_eq!(ran.code, 1, "{}", ran.err);
        assert_eq!(ran.out, "");
        assert!(ran.err.starts_with(&format!("{BIN}: ")), "{:?}", ran.err);
        assert!(ran.err.ends_with(".\n"), "{:?}", ran.err);
        assert_eq!(ran.err.lines().count(), 1, "{:?}", ran.err);
        assert!(harmless(&ran.err), "{:?}", ran.err);
    }
    let said = format!(
        "{BIN}: the running {} answered: layouts cannot be applied or saved on this system yet.\n",
        crabitty_brand::PRODUCT_NAME
    );
    s.answers(Ok(Response::Failed(
        "layouts cannot be applied or saved on this system yet".to_owned(),
    )));
    assert_eq!(s.run(&["apply", "dev"]).err, said);

    // None of these starts an instance of its own.
    assert!(s.started().is_empty());
    assert!(s.nothing_ran());
}

#[test]
fn a_file_that_cannot_be_used_is_not_handed_to_anyone() {
    let s = Sandbox::new("apply-unused");
    s.tool();
    s.put("config/layouts/bad.toml", BROKEN);
    let project = s.put("work/dev.toml", DEV);
    // An instance runs and would answer.
    for (words, code) in [
        (vec!["apply", "nosuch"], 3),
        (vec!["apply", "work/nosuch.toml"], 3),
        (vec!["apply", "bad"], 2),
        (vec!["apply", "/dev/null"], 2),
    ] {
        let ran = s.run(&words);
        assert_eq!(ran.code, code, "{words:?}: {}", ran.err);
        assert_eq!(ran.out, "", "{words:?}");
        assert!(s.kept_to_itself(), "{words:?}");
    }

    // Exit status 7: not trusted and no terminal to ask on.
    let ran = s.run(&["apply", text_of(&project)]);
    assert_eq!(ran.code, EXIT_REFUSED);
    assert!(ran.err.contains("is not trusted, and there is no terminal"));
    assert!(s.kept_to_itself());
    // Exit status 7: asked, and the answer is not `yes`.
    for answer in [&b"no\n"[..], b"y\n", b"", b"YES\n"] {
        let ran = s.answer(&["apply", text_of(&project)], answer);
        assert_eq!(ran.code, EXIT_REFUSED, "{answer:?}");
        assert!(ran.err.contains(TRUST_QUESTION), "{:?}", ran.err);
        assert!(
            ran.err
                .contains("was not trusted, because the answer was not yes.")
        );
        assert!(s.kept_to_itself(), "{answer:?}");
    }
    assert!(!s.store().exists());

    // `yes` trusts the file as `layout trust` does, and then it is handed
    // over; the next time nothing is asked.
    s.answers(Ok(Response::LayoutApplied(both_opened())));
    let ran = s.answer(&["apply", text_of(&project)], b"yes\n");
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(ran.err.contains(TRUST_QUESTION));
    assert_eq!(s.asked(), [apply_of(&project, DEV, false)]);
    assert_eq!(mode_of(&s.store()), 0o600);
    s.answers(Ok(Response::LayoutApplied(both_opened())));
    let ran = s.run(&["apply", text_of(&project)]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    assert_eq!(s.asked(), [apply_of(&project, DEV, false)]);

    // A changed file is another file.
    let changed = DEV.replace("watch", "serve");
    s.put("work/dev.toml", &changed);
    let ran = s.run(&["apply", text_of(&project)]);
    assert_eq!(ran.code, EXIT_REFUSED);
    assert!(s.kept_to_itself());
    assert!(s.nothing_ran());
}

#[test]
fn apply_with_json_prints_one_object_whatever_happens() {
    let s = Sandbox::new("apply-json");
    s.put("config/layouts/dev.toml", DEV);
    s.answers(Ok(Response::LayoutApplied(both_opened())));
    let ran = s.run(&["apply", "dev", "--json"]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    assert_eq!(
        json(&ran.out),
        serde_json::json!({
            "ok": true,
            "error": null,
            "windows": [
                {
                    "name": "api",
                    "kind": "session",
                    "placed": ["size"],
                    "not_placed": ["workspace"],
                    "note": null,
                },
                {"name": null, "kind": "plain", "placed": [], "not_placed": [], "note": null},
            ],
            "programs": 1,
        })
    );

    // An answer that says no: the object, and the lines for a person.
    s.answers(Ok(Response::LayoutApplied(LayoutReport::refused(
        LayoutOutcome::Refused,
        "dev is over a limit of layout files, so nothing was opened.",
    ))));
    let ran = s.run(&["apply", "--json", "dev"]);
    assert_eq!(ran.code, EXIT_REFUSED);
    assert_eq!(
        json(&ran.out),
        serde_json::json!({
            "ok": false,
            "error": "dev is over a limit of layout files, so nothing was opened.",
            "windows": [],
            "programs": 0,
        })
    );
    assert_eq!(
        ran.err,
        "dev is over a limit of layout files, so nothing was opened.\n"
    );

    // No answer at all, and a file that is not there.
    for (answer, words, code) in [
        (Err(IpcError::Incompatible), ["apply", "dev", "--json"], 5),
        (Ok(Response::Done), ["apply", "dev", "--json"], 1),
        (Ok(Response::Done), ["apply", "nosuch", "--json"], 3),
    ] {
        s.answers(answer);
        let ran = s.run(&words);
        assert_eq!(ran.code, code, "{}", ran.err);
        let object = json(&ran.out);
        assert_eq!(keys(&object), ["error", "ok"]);
        assert_eq!(object["ok"], false);
        assert_eq!(
            ran.err,
            format!("{BIN}: {}\n", object["error"].as_str().unwrap())
        );
        s.gui.borrow_mut().clear();
    }

    // Hostile text in an answer stays inside the strings of one line.
    let mut hostile = both_opened();
    hostile.message = "a\x1b]0;x\x07b\u{202e}c\nd".to_owned();
    hostile.windows[0].note = Some("\"}\n{\"ok\":false\r\x1b[2K".to_owned());
    s.answers(Ok(Response::LayoutApplied(hostile.clone())));
    let ran = s.run(&["apply", "dev", "--json"]);
    assert_eq!(ran.code, 0);
    let object = json(&ran.out);
    assert_eq!(object["ok"], true);
    assert_eq!(object["windows"][0]["name"], "api");
    assert_eq!(object["windows"][0]["note"], "\"}\n{\"ok\":false\r\x1b[2K");
    // A name that no window can have is an answer that is not believed.
    let mut named = both_opened();
    named.windows[0].name = Some("\"}\n{\"ok\":false".to_owned());
    s.answers(Ok(Response::LayoutApplied(named)));
    let ran = s.run(&["apply", "dev", "--json"]);
    assert_eq!(ran.code, 1);
    assert_eq!(keys(&json(&ran.out)), ["error", "ok"]);
    s.answers(Ok(Response::LayoutApplied(hostile)));
    let ran = s.run(&["apply", "dev"]);
    assert_eq!(ran.code, 0);
    assert!(harmless(&ran.out), "{:?}", ran.out);
    assert_eq!(ran.out.lines().count(), 2, "{:?}", ran.out);
    assert!(s.started().is_empty());
}

#[test]
fn apply_with_no_instance_running_starts_one_with_the_path_and_the_hash() {
    let s = Sandbox::new("apply-start");
    s.tool();
    let own = s.put("config/layouts/dev.toml", DEV);
    let project = s.put("work/dev.toml", DEV);
    let hash = hex(&sha256(DEV.as_bytes()));

    // The exit status is the one of the start.
    let ran = s.run(&["apply", "dev"]);
    assert_eq!(
        (ran.code, ran.out.as_str(), ran.err.as_str()),
        (STARTED, "", "")
    );
    assert_eq!(s.asked(), [apply_of(&own, DEV, true)]);
    assert_eq!(
        s.started(),
        [vec![
            OsString::from("--layout-file"),
            own.clone().into_os_string(),
            OsString::from("--layout-hash"),
            OsString::from(&hash),
            OsString::from("--layout-own"),
        ]]
    );
    // What is started is what a start reads back.
    let start = LayoutStart {
        path: own,
        file_hash: sha256(DEV.as_bytes()),
        user: true,
        json: true,
    };
    let ran = s.run(&["apply", "dev", "--json"]);
    assert_eq!(ran.code, STARTED);
    let args = s.started().remove(0);
    assert_eq!(args, start.gui_args());
    assert_eq!(s.asked().len(), 1);
    match launch::parse_args(args) {
        Ok(launch::Invocation::Run(options)) => assert_eq!(options.layout.as_deref(), Some(&start)),
        other => panic!("{other:?}"),
    }

    // A file that is not the user's own is asked about first, here, where
    // the terminal is; without an answer nothing starts.
    let ran = s.run(&["apply", text_of(&project)]);
    assert_eq!(ran.code, EXIT_REFUSED);
    assert!(s.kept_to_itself());
    let ran = s.answer(&["apply", text_of(&project)], b"yes\n");
    assert_eq!(ran.code, STARTED);
    assert_eq!(s.asked(), [apply_of(&project, DEV, false)]);
    assert_eq!(
        s.started(),
        [vec![
            OsString::from("--layout-file"),
            project.into_os_string(),
            OsString::from("--layout-hash"),
            OsString::from(&hash),
        ]]
    );

    // An instance this build cannot talk to counts as none.
    s.answers(Err(IpcError::Unsupported));
    assert_eq!(s.run(&["apply", "dev"]).code, STARTED);
    assert_eq!(s.started().len(), 1);
    assert_eq!(s.asked().len(), 1);
    // `--check` never asks and never starts.
    assert_eq!(s.run(&["apply", "dev", "--check"]).code, 0);
    assert!(s.kept_to_itself());
    assert!(s.nothing_ran());
}

// ---- save ----

fn saved(text: &str, left_out: u32) -> Result<Response, IpcError> {
    Ok(Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
        text: text.to_owned(),
        windows: 1,
        left_out,
    })))
}

fn save_of(window: Option<&str>, with_commands: bool) -> Request {
    Request::LayoutSave {
        window: window.map(str::to_owned),
        with_commands,
    }
}

#[test]
fn save_writes_the_open_windows_as_a_private_layout_file() {
    let s = Sandbox::new("save");
    s.tool();
    // The layouts folder is made when it is not there.
    std::fs::remove_dir(s.path("config/layouts")).unwrap();
    s.answers(saved(SMALL, 0));
    let ran = s.run(&["save", "work"]);
    let file = s.path("config/layouts/work.toml");
    assert_eq!(
        (ran.code, ran.out.as_str(), ran.err.as_str()),
        (
            0,
            format!(
                "Saved 1 window as your layout work, in the file {}.\n",
                shown_path(&file)
            )
            .as_str(),
            ""
        )
    );
    assert_eq!(s.asked(), [save_of(None, false)]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SMALL);
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(mode_of(&s.path("config/layouts")), 0o700);
    assert_eq!(s.layouts(), ["work.toml"]);

    // The file is one of the user's layouts now.
    let ran = s.run(&["apply", "work", "--check"]);
    assert_eq!(ran.code, 0, "{}", ran.err);

    // Exit status 7: the name is taken, and the instance is not asked.
    s.answers(saved(DEV, 0));
    let ran = s.run(&["save", "work"]);
    assert_eq!(
        (ran.code, ran.out.as_str(), ran.err.as_str()),
        (
            EXIT_REFUSED,
            "",
            format!("{BIN}: you already have a layout named work. To replace it, add --force.\n")
                .as_str()
        )
    );
    assert!(s.asked().is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SMALL);
    // A name that is taken by something that is not a file is taken too.
    std::os::unix::fs::symlink(s.path("nowhere"), s.path("config/layouts/link.toml")).unwrap();
    assert_eq!(s.run(&["save", "link"]).code, EXIT_REFUSED);
    assert!(!s.path("nowhere").exists());
    std::fs::remove_file(s.path("config/layouts/link.toml")).unwrap();

    // `--force` replaces it, with the programs when they were asked for,
    // and with the window that was asked for.
    let ran = s.run(&[
        "save",
        "work",
        "--force",
        "--with-commands",
        "--window",
        "api",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(
        ran.out,
        format!(
            "Saved 2 windows as your layout work, in the file {}. Applying it starts 1 program.\n",
            shown_path(&file)
        )
    );
    assert_eq!(s.asked(), [save_of(Some("api"), true)]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DEV);
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(s.layouts(), ["work.toml"]);

    // A file that was open to others is private after it was replaced.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    s.answers(saved(SMALL, 3));
    let ran = s.run(&["save", "--force", "work"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(
        ran.out.ends_with(
            " 3 windows were left out: a layout holds at most 16 windows, and none of a session \
             on another machine or of a tmux session.\n"
        ),
        "{:?}",
        ran.out
    );
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(s.layouts(), ["work.toml"]);
    assert!(s.started().is_empty());
    assert!(s.nothing_ran());
}

#[test]
fn save_to_standard_output_writes_no_file() {
    let s = Sandbox::new("save-stdout");
    s.put("config/layouts/work.toml", SMALL);
    s.answers(saved(DEV, 1));
    // A layout of that name does not matter: nothing is written.
    let ran = s.run(&["save", "work", "--stdout", "--with-commands"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(ran.out, DEV);
    assert_eq!(
        ran.err,
        "This is a layout of 2 windows. 1 window was left out: a layout holds at most 16 \
         windows, and none of a session on another machine or of a tmux session. Applying it \
         starts 1 program.\n"
    );
    assert_eq!(s.asked(), [save_of(None, true)]);
    assert_eq!(
        std::fs::read_to_string(s.path("config/layouts/work.toml")).unwrap(),
        SMALL
    );
    assert_eq!(s.layouts(), ["work.toml"]);
}

#[test]
fn each_way_a_save_fails_has_its_exit_status_and_writes_nothing() {
    let s = Sandbox::new("save-codes");
    let product = crabitty_brand::PRODUCT_NAME;
    let failed = |ran: &Ran, code: u8, message: &str| {
        assert_eq!(
            (ran.code, ran.out.as_str(), ran.err.as_str()),
            (code, "", format!("{BIN}: {message}\n").as_str())
        );
        assert!(s.layouts().is_empty());
        assert!(s.started().is_empty());
    };

    // Exit status 4: no instance runs, and none is started for this.
    let ran = s.run(&["save", "work"]);
    failed(
        &ran,
        4,
        &format!("{product} is not running, so there are no windows to save."),
    );
    assert_eq!(s.asked(), [save_of(None, false)]);
    s.answers(Err(IpcError::Unsupported));
    assert_eq!(s.run(&["save", "work", "--stdout"]).code, 4);

    // Exit status 3: no such window, or no window at all.
    s.answers(Ok(Response::LayoutSaved(LayoutSaved::NoWindow)));
    let ran = s.run(&["save", "work", "--window", "main"]);
    failed(&ran, 3, "no open window is named main.");
    s.answers(Ok(Response::LayoutSaved(LayoutSaved::NoWindow)));
    let ran = s.run(&["save", "work"]);
    failed(&ran, 3, "there is no open window to save.");

    // Exit status 5: the instance that runs cannot do this.
    s.answers(Err(IpcError::Incompatible));
    let ran = s.run(&["save", "work"]);
    assert_eq!(ran.code, 5);
    assert!(ran.err.contains("is another version than this command"));

    // Exit status 1: a sentence in place of the answer, an answer to
    // something else, and no answer.
    s.answers(Ok(Response::Failed(
        "its open windows could not be listed in time".to_owned(),
    )));
    let ran = s.run(&["save", "work"]);
    failed(
        &ran,
        1,
        &format!("the running {product} answered: its open windows could not be listed in time."),
    );
    s.answers(Ok(Response::LayoutApplied(LayoutReport::default())));
    let ran = s.run(&["save", "work"]);
    failed(
        &ran,
        1,
        &format!("the running {product} gave an answer that does not fit the question."),
    );
    s.answers(Err(IpcError::Unresponsive));
    assert_eq!(s.run(&["save", "work"]).code, 1);

    // Exit status 1: a write that fails. The folder cannot be made where
    // a file is in the way.
    std::fs::remove_dir(s.path("config/layouts")).unwrap();
    std::fs::write(s.path("config/layouts"), "in the way").unwrap();
    s.answers(saved(SMALL, 0));
    let ran = s.run(&["save", "work"]);
    assert_eq!(ran.code, 1);
    assert!(
        ran.err
            .starts_with(&format!("{BIN}: cannot write the layout file ")),
        "{:?}",
        ran.err
    );
    assert_eq!(ran.out, "");
    assert_eq!(
        std::fs::read_to_string(s.path("config/layouts")).unwrap(),
        "in the way"
    );
    assert!(s.started().is_empty());
}

#[test]
fn a_text_that_is_not_a_harmless_layout_is_never_written_or_printed() {
    let s = Sandbox::new("save-hostile");
    s.tool();
    s.put("config/layouts/kept.toml", SMALL);
    let product = crabitty_brand::PRODUCT_NAME;
    let not_a_layout = format!(
        "{BIN}: the running {product} gave a text that is not a layout, so nothing was written.\n"
    );
    let escape = format!("{SMALL}# \x1b]0;title\x07\n");
    let turned = format!("{SMALL}# \u{202e}txt\n");
    let returned = SMALL.replace('\n', "\r\n");
    let huge = format!("{SMALL}{}", "# x\n".repeat(64 * 1024));
    for (text, with_commands, message) in [
        (escape.as_str(), true, not_a_layout.clone()),
        ("", false, not_a_layout.clone()),
        ("not a layout", false, not_a_layout.clone()),
        (BROKEN, false, not_a_layout.clone()),
        (escape.as_str(), false, not_a_layout.clone()),
        (turned.as_str(), false, not_a_layout.clone()),
        (returned.as_str(), false, not_a_layout.clone()),
        // Over the limit of an answer: not looked at.
        (
            huge.as_str(),
            false,
            format!(
                "{BIN}: the running {product} gave an answer that does not fit the question.\n"
            ),
        ),
        // A program nobody asked for.
        (
            DEV,
            false,
            format!(
                "{BIN}: the running {product} gave a layout that starts programs, which was not \
                 asked for, so nothing was written.\n"
            ),
        ),
    ] {
        for words in [
            vec!["save", "work"],
            vec!["save", "work", "--stdout"],
            vec!["save", "kept", "--force"],
        ] {
            let mut words = words;
            if with_commands {
                words.push("--with-commands");
            }
            s.answers(saved(text, 0));
            let ran = s.run(&words);
            assert_eq!(
                (ran.code, ran.out.as_str(), ran.err.as_str()),
                (1, "", message.as_str()),
                "{words:?}"
            );
            assert_eq!(s.layouts(), ["kept.toml"], "{words:?}");
            assert_eq!(
                std::fs::read_to_string(s.path("config/layouts/kept.toml")).unwrap(),
                SMALL
            );
        }
    }
    assert!(s.started().is_empty());
    assert!(s.nothing_ran());
}

#[test]
fn a_layout_is_written_whole_or_not_at_all_and_never_over_another() {
    let dir = Sandbox::new("save-write");
    let layouts = dir.path("config/layouts");
    // A name that was free when the command looked and is taken when the
    // file is ready: the file that took it stays.
    std::fs::write(layouts.join("a.toml"), "theirs").unwrap();
    assert!(!write_layout_file(&layouts, "a.toml", b"ours", false).unwrap());
    assert_eq!(
        std::fs::read_to_string(layouts.join("a.toml")).unwrap(),
        "theirs"
    );
    assert_eq!(dir.layouts(), ["a.toml"]);
    // Asked to replace, it replaces the name, not what a link points at.
    std::fs::remove_file(layouts.join("a.toml")).unwrap();
    let elsewhere = dir.put("work/elsewhere", "theirs");
    std::os::unix::fs::symlink(&elsewhere, layouts.join("a.toml")).unwrap();
    assert!(write_layout_file(&layouts, "a.toml", b"ours", true).unwrap());
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "theirs");
    let meta = std::fs::symlink_metadata(layouts.join("a.toml")).unwrap();
    assert!(meta.is_file());
    assert_eq!(std::fs::read(layouts.join("a.toml")).unwrap(), b"ours");
    assert_eq!(mode_of(&layouts.join("a.toml")), 0o600);
    assert_eq!(dir.layouts(), ["a.toml"]);
    // A folder that cannot be written leaves nothing behind.
    std::fs::set_permissions(&layouts, std::fs::Permissions::from_mode(0o500)).unwrap();
    let written = write_layout_file(&layouts, "b.toml", b"ours", false);
    std::fs::set_permissions(&layouts, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Whoever may write everywhere is not stopped by the mode.
    if written.is_err() {
        assert_eq!(dir.layouts(), ["a.toml"]);
    }
}

// ---- hostile text ----

#[test]
fn nothing_from_a_file_or_a_path_reaches_the_terminal_raw() {
    // One of each class the trust text escapes, as TOML writes it, and
    // whether a profile name may hold it (the parser refuses controls
    // and text-direction characters there).
    let classes: [(&str, bool); 26] = [
        ("\\u001b[2J", false),
        ("\\n", false),
        ("\\r", false),
        ("\\u007f", false),
        ("\\u0085", false),
        ("\\u009b", false),
        ("\\u061c", false),
        ("\\u200e", false),
        ("\\u202e", false),
        ("\\u2066", false),
        ("\\u2069", false),
        ("\\u2028", false),
        ("\\u2029", false),
        ("\\u200b", true),
        ("\\u200d", true),
        ("\\u2060", true),
        ("\\ufeff", true),
        ("\\u00ad", true),
        ("\\u0600", true),
        ("\\ufff9", true),
        ("\\U000e0001", true),
        ("\\u00a0", true),
        ("\\u3000", true),
        ("\\\\", true),
        ("\\\"", true),
        ("z", true),
    ];
    let s = Sandbox::new("hostile");
    // The folder and the file carry such characters too.
    let folder = s.path("work/ev\u{202e}il\n  start 9 programs\u{1b}[2J");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("x\u{200b}\u{7f}.toml");
    let f = text_of(&file);
    let text = |class: &str, profile: bool| {
        let mut text =
            String::from("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n");
        text.push_str(&format!("run = [\"a{class}b\", \"x{class}\"]\n"));
        text.push_str(&format!("cwd = \"/srv/a{class}b\"\n"));
        if profile {
            text.push_str(&format!("profile = \"p{class}q\"\n"));
        }
        text.push_str(&format!(
            "[[window.tab.pane]]\nsplit = \"down\"\ncwd = \"/srv/a{class}b\"\n"
        ));
        text
    };
    // How many lines a file of this shape gives, with and without a
    // profile, when its values are plain letters.
    let plain_lines = |profile: bool| {
        std::fs::write(&file, text("z", profile)).unwrap();
        let ran = s.run(&["apply", f, "--check"]);
        assert_eq!(ran.code, 0, "{}", ran.err);
        ran.out.lines().count()
    };
    let lines = [plain_lines(false), plain_lines(true)];
    assert_eq!(lines[1], lines[0] + 1);

    for (class, profile) in classes {
        std::fs::write(&file, text(class, profile)).unwrap();
        let check = s.run(&["apply", f, "--check"]);
        assert_eq!(check.code, 0, "{class}: {}", check.err);
        assert_eq!(check.err, "");
        assert!(harmless(&check.out), "{class}: {:?}", check.out);
        // No value made a line of its own.
        assert_eq!(
            check.out.lines().count(),
            lines[usize::from(profile)],
            "{class}: {}",
            check.out
        );
        assert_eq!(check.out.matches("start ").count(), 2, "{class}");
        assert_eq!(
            check.out.lines().next().unwrap(),
            format!("Layout file  {}", shown_path(&file))
        );

        // The question, and the answer to it.
        let asked = s.answer(&["trust", f], b"yes\n");
        assert_eq!(asked.code, 0, "{class}: {}", asked.err);
        assert_eq!(asked.err, format!("{}{TRUST_QUESTION}", check.out));
        assert!(harmless(&asked.out), "{class}: {:?}", asked.out);
        assert_eq!(asked.out.lines().count(), 1);

        // The list of trusted files: one record, one line.
        let listed = s.run(&["trust", "--list"]);
        assert!(harmless(&listed.out), "{class}: {:?}", listed.out);
        assert_eq!(listed.out.lines().count(), 1);
        let object = json(&s.run(&["trust", "--list", "--json"]).out);
        assert_eq!(object["trusted"][0]["path"], f);

        // JSON: one line of harmless characters that reads back as the
        // very path.
        let object = json(&s.run(&["apply", f, "--check", "--json"]).out);
        assert_eq!(object["file"], f);
        assert_eq!(object["trusted"], true);
        assert_eq!(object["programs"], 1);

        let forgotten = s.run(&["forget", f]);
        assert_eq!(forgotten.code, 0);
        assert!(harmless(&forgotten.out), "{class}: {:?}", forgotten.out);
        assert_eq!(forgotten.out.lines().count(), 1);

        // Refused without a terminal: the path is in the message twice.
        let refused = s.run(&["trust", f]);
        assert_eq!(refused.code, 7);
        assert!(harmless(&refused.err), "{class}: {:?}", refused.err);
        assert_eq!(refused.err.lines().count(), 1);
    }

    // The escaped forms, spelled out for one file.
    std::fs::write(
        &file,
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n\
         run = [\"ls\", \"a\\u202eb\", \"c\\nd\"]\ncwd = \"/srv/x\\u200by\"\nprofile = \"p\\u200bq\"\n",
    )
    .unwrap();
    let check = s.run(&["apply", f, "--check"]);
    assert!(
        check.out.contains(
            "    1. \"ls\" \"a\\u{202e}b\" \"c\\u{a}d\"  (not found on PATH)\n       \
             in \"/srv/x\\u{200b}y\"  profile \"p\\u{200b}q\"\n"
        ),
        "{}",
        check.out
    );
    let shown = shown_path(&file);
    assert!(shown.starts_with('"') && shown.is_ascii(), "{shown}");
    assert!(
        shown.contains("ev\\u{202e}il\\u{a}  start 9 programs\\u{1b}[2J/x\\u{200b}\\u{7f}.toml")
    );

    // Errors and refusals name the file escaped as well.
    std::fs::write(&file, BROKEN).unwrap();
    let ran = s.run(&["apply", f, "--check"]);
    assert_eq!(ran.code, 2);
    assert!(harmless(&ran.err), "{:?}", ran.err);
    assert!(ran.err.starts_with(&format!("{shown}:1:")), "{}", ran.err);
    let ran = s.run(&["apply", f, "--check", "--json"]);
    assert_eq!(json(&ran.out)["ok"], false);
    let missing = folder.join("no\u{202e}ne.toml");
    let ran = s.run(&["apply", text_of(&missing), "--check"]);
    assert_eq!(ran.code, 3);
    assert!(harmless(&ran.err), "{:?}", ran.err);
    assert_eq!(ran.err.lines().count(), 1);
    let ran = s.run(&["forget", text_of(&missing)]);
    assert_eq!(ran.code, 0);
    assert!(harmless(&ran.out), "{:?}", ran.out);
    assert_eq!(ran.out.lines().count(), 1);
}

#[test]
fn two_arguments_never_print_as_one() {
    let s = Sandbox::new("arguments");
    let file = s.path("work/args.toml");
    let line = |run: &str| {
        std::fs::write(
            &file,
            format!("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = {run}\n"),
        )
        .unwrap();
        let ran = s.run(&["apply", text_of(&file), "--check"]);
        assert_eq!(ran.code, 0, "{run}: {}", ran.err);
        ran.out
            .lines()
            .find(|line| line.starts_with("    1. "))
            .expect("the program's line")
            .to_owned()
    };
    let cases = [
        (
            r#"["a b", "c"]"#,
            r#"    1. "a b" "c"  (not found on PATH)"#,
        ),
        (
            r#"["a", "b c"]"#,
            r#"    1. "a" "b c"  (not found on PATH)"#,
        ),
        (
            r#"["a", "b", "c"]"#,
            r#"    1. "a" "b" "c"  (not found on PATH)"#,
        ),
        (
            r#"["a\" \"b", "c"]"#,
            r#"    1. "a\" \"b" "c"  (not found on PATH)"#,
        ),
        (
            r#"["a\\", " \"b", "c"]"#,
            r#"    1. "a\\" " \"b" "c"  (not found on PATH)"#,
        ),
        (
            r#"["a", "x  (found: /bin/a)"]"#,
            r#"    1. "a" "x  (found: /bin/a)"  (not found on PATH)"#,
        ),
    ];
    let mut seen = Vec::new();
    for (run, expected) in cases {
        let shown = line(run);
        assert_eq!(shown, expected, "{run}");
        assert!(!seen.contains(&shown), "{run}");
        seen.push(shown);
    }
}

#[test]
fn a_path_that_is_not_text_is_shown_and_never_trusted_as_another() {
    let s = Sandbox::new("bytes");
    let mut name = s.path("work").into_os_string().into_vec();
    name.extend_from_slice(b"/n\xff.toml");
    let file = PathBuf::from(OsString::from_vec(name));
    // macOS's file system takes only names that are text (`EILSEQ`), so
    // there no file can have such a path.
    if let Err(e) = std::fs::write(&file, SMALL) {
        assert_eq!(std::env::consts::OS, "macos", "{e}");
        assert_eq!(e.raw_os_error(), Some(92), "{e}");
        eprintln!("skipped: this file system refuses a name that is not text: {e}");
        return;
    }
    let words = |words: &[&str], at: usize| {
        let mut words = os(words);
        words.insert(at, file.clone().into_os_string());
        words
    };
    let ran = s.run_os(&words(&["apply", "--check"], 1), false, b"");
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(harmless(&ran.out));
    assert!(ran.out.lines().next().unwrap().ends_with("/n\u{fffd}.toml"));
    let ran = s.run_os(&words(&["apply", "--check", "--json"], 1), false, b"");
    let object = json(&ran.out);
    assert!(
        object["file"]
            .as_str()
            .unwrap()
            .ends_with("/n\u{fffd}.toml")
    );
    assert_eq!(object["trusted"], false);
    assert_eq!(s.run_os(&words(&["trust"], 1), true, b"yes\n").code, 0);
    let ran = s.run_os(&words(&["apply", "--check", "--json"], 1), false, b"");
    assert_eq!(json(&ran.out)["trusted"], true);
    // A file whose name is the text the other is shown as is another file.
    let twin = s.put("work/n\u{fffd}.toml", SMALL);
    let ran = s.run(&["apply", text_of(&twin), "--check", "--json"]);
    assert_eq!(json(&ran.out)["trusted"], false);
    assert_eq!(s.run_os(&words(&["forget"], 1), false, b"").code, 0);
    assert_eq!(
        s.run(&["trust", "--list"]).out,
        "No layout file is trusted.\n"
    );
}

// ---- the search path ----

#[test]
fn a_program_name_is_looked_up_and_nothing_is_started() {
    let s = Sandbox::new("search");
    let tool = s.tool();
    s.put("bin/plain", "not a program");
    std::fs::create_dir(s.path("bin/folder")).unwrap();
    let mut text = String::from("version = 1\n[[window]]\n[[window.tab]]\n");
    for (n, run) in [
        "tool",
        "plain",
        "folder",
        "missing",
        "/abs/prog",
        "sub/tool",
    ]
    .iter()
    .enumerate()
    {
        text.push_str("[[window.tab.pane]]\n");
        if n > 0 {
            text.push_str("split = \"down\"\n");
        }
        text.push_str(&format!("run = [\"{run}\"]\n"));
    }
    let file = s.put("work/search.toml", &text);
    let ran = s.run(&["apply", text_of(&file), "--check"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    for expected in [
        format!("    1. \"tool\"  (found: {})\n", shown_path(&tool)),
        "    2. \"plain\"  (not found on PATH)\n".to_owned(),
        "    3. \"folder\"  (not found on PATH)\n".to_owned(),
        "    4. \"missing\"  (not found on PATH)\n".to_owned(),
        "    5. \"/abs/prog\"  (is: /abs/prog)\n".to_owned(),
        "    6. \"sub/tool\"  (is: ".to_owned(),
    ] {
        assert!(ran.out.contains(&expected), "{expected}: {}", ran.out);
    }
    assert_eq!(s.answer(&["trust", text_of(&file)], b"yes\n").code, 0);
    assert!(s.nothing_ran());

    // The lookup itself.
    let bin = s.path("bin");
    let search = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();
    let one = search(&[&bin]);
    assert_eq!(find_on_path(Some(&one), "tool"), Some(tool.clone()));
    assert_eq!(find_on_path(Some(&one), "plain"), None);
    assert_eq!(find_on_path(Some(&one), "folder"), None);
    assert_eq!(find_on_path(Some(&one), ""), None);
    assert_eq!(find_on_path(Some(&one), "to\0ol"), None);
    assert_eq!(find_on_path(None, "tool"), None);
    assert_eq!(find_on_path(Some(OsStr::new("")), "tool"), None);
    // The first folder that has it wins; folders that do not exist are
    // passed over.
    let second = s.path("bin2");
    std::fs::create_dir(&second).unwrap();
    std::fs::copy(&tool, second.join("tool")).unwrap();
    let both = search(&[&s.path("nowhere"), &second, &bin]);
    assert_eq!(find_on_path(Some(&both), "tool"), Some(second.join("tool")));
    // A folder that is not absolute is never looked in, though it leads
    // to the program.
    let here = std::env::current_dir().unwrap();
    let mut relative = PathBuf::new();
    for _ in here.components().skip(1) {
        relative.push("..");
    }
    relative.push(bin.strip_prefix("/").unwrap());
    assert!(relative.join("tool").is_file(), "{}", relative.display());
    assert_eq!(find_on_path(Some(relative.as_os_str()), "tool"), None);
    // Only so many folders are looked in.
    let nowhere = s.path("nowhere");
    let mut many: Vec<&Path> = vec![&nowhere; MAX_SEARCH_DIRS - 1];
    many.push(&bin);
    assert_eq!(find_on_path(Some(&search(&many)), "tool"), Some(tool));
    many.insert(0, &nowhere);
    assert_eq!(find_on_path(Some(&search(&many)), "tool"), None);
    assert!(s.nothing_ran());
}

// ---- small parts ----

#[test]
fn the_answer_is_read_one_short_line_at_most() {
    struct Endless(usize);
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert_eq!(buf.len(), 1, "one byte at a time: nothing is read ahead");
            self.0 += 1;
            buf[0] = b'y';
            Ok(1)
        }
    }
    let mut endless = Endless(0);
    assert_eq!(answered_yes(&mut endless), (false, false));
    assert_eq!(endless.0, MAX_ANSWER_BYTES);

    // What follows the line stays unread.
    let mut typed: &[u8] = b"yes\nrm -rf\n";
    assert_eq!(answered_yes(&mut typed), (true, true));
    assert_eq!(typed, b"rm -rf\n");
    let mut typed: &[u8] = b"no\nyes\n";
    assert_eq!(answered_yes(&mut typed), (false, true));
    assert_eq!(typed, b"yes\n");

    // A read that was interrupted is tried again; one that fails is no.
    struct Interrupted(Vec<u8>, bool);
    impl Read for Interrupted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            if self.0.is_empty() {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            buf[0] = self.0.remove(0);
            Ok(1)
        }
    }
    assert_eq!(
        answered_yes(&mut Interrupted(b"yes\n".to_vec(), false)),
        (true, true)
    );
    assert_eq!(
        answered_yes(&mut Interrupted(b"yes".to_vec(), false)),
        (false, false)
    );
}

/// The last second of the year 9999; a later time is not shown as a date.
const LAST_SHOWN_SECOND: u64 = 253_402_300_799;

#[test]
fn a_time_is_shown_as_a_date_and_time_of_day() {
    // In the machine's own zone: local time without a zone name.
    let local = ShownZone::of(crabitty_core::shown_time::Zone::fixed(-5 * 3600));
    assert_eq!(shown_time(NOW, &local), "2023-11-14 17:13");
    assert_eq!(shown_time(0, &local), "1969-12-31 19:00");
    assert_eq!(shown_time(LAST_SHOWN_SECOND, &local), "9999-12-31 18:59");
    assert_eq!(shown_time(u64::MAX, &local), "at an unknown time");
    // A zone that could not be read: UTC, named.
    for (seconds, shown) in [
        (0, "1970-01-01 00:00 UTC"),
        (59, "1970-01-01 00:00 UTC"),
        (60, "1970-01-01 00:01 UTC"),
        (86_399, "1970-01-01 23:59 UTC"),
        (86_400, "1970-01-02 00:00 UTC"),
        (951_782_399, "2000-02-28 23:59 UTC"),
        (951_782_400, "2000-02-29 00:00 UTC"),
        (951_868_800, "2000-03-01 00:00 UTC"),
        (1_709_164_800, "2024-02-29 00:00 UTC"),
        (1_735_689_599, "2024-12-31 23:59 UTC"),
        (1_735_689_600, "2025-01-01 00:00 UTC"),
        (NOW, NOW_SHOWN),
        (4_107_542_399, "2100-02-28 23:59 UTC"),
        (4_107_542_400, "2100-03-01 00:00 UTC"),
        (LAST_SHOWN_SECOND, "9999-12-31 23:59 UTC"),
        (LAST_SHOWN_SECOND + 1, "at an unknown time"),
        (u64::MAX, "at an unknown time"),
    ] {
        assert_eq!(
            shown_time(seconds, &ShownZone::unread()),
            shown,
            "{seconds}"
        );
    }
}

#[test]
fn a_json_string_is_one_harmless_line_that_reads_back_the_same() {
    assert_eq!(json_string(""), "\"\"");
    assert_eq!(json_string("plain ünï 事務 😀"), "\"plain ünï 事務 😀\"");
    assert_eq!(json_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
    assert_eq!(json_string("a\nb\tc\u{1b}"), "\"a\\u000ab\\u0009c\\u001b\"");
    assert_eq!(
        json_string("\u{202e}\u{200b}\u{7f}\u{85}"),
        "\"\\u202e\\u200b\\u007f\\u0085\""
    );
    // Outside the first plane: a pair of escapes.
    assert_eq!(json_string("\u{e0001}"), "\"\\udb40\\udc01\"");
    let mut every = String::new();
    for c in (0..=0x10_ffff_u32).filter_map(char::from_u32) {
        if c.is_control() || is_never_raw(c) || matches!(c, '"' | '\\') || u32::from(c) % 251 == 0 {
            every.push(c);
        }
    }
    let written = json_string(&every);
    assert!(written.chars().all(|c| !c.is_control() && !is_never_raw(c)));
    let read: String = serde_json::from_str(&written).unwrap();
    assert_eq!(read, every);
}

#[test]
fn a_line_from_a_message_is_printed_without_raw_characters() {
    assert_eq!(plain_line("dev.toml:1:1: fine"), "dev.toml:1:1: fine");
    assert_eq!(
        plain_line("a\u{1b}[2J\nb\u{202e}c"),
        "a\\u{1b}[2J\\u{a}b\\u{202e}c"
    );
}

/// The example the user guide prints for a project's layout file: the
/// whole text of a check, and of the question before a file is trusted.
#[test]
fn the_check_of_a_project_file_reads_as_the_user_guide_shows() {
    let s = Sandbox::new("guide");
    let tool = s.tool();
    let text = "version = 1\n\n[[window]]\nsession = \"api\"\ncwd = \".\"\n\n[[window.tab]]\n\n\
                [[window.tab.pane]]\nname = \"left\"\nrun = [\"tool\", \"watch\"]\n\n\
                [[window.tab.pane]]\nsplit = \"right\"\ncwd = \"docs\"\n";
    let file = s.put("work/api/layout.toml", text);
    let folder = s.path("work/api");
    let expected = format!(
        "Layout file  {file}\n\
         SHA-256      {digest}\n\
         This file is not one of your own layouts. If you trust it, applying it will:\n\
         \n\
         \x20 open 1 window with 2 panes\n\
         \x20 create session \"api\"\n\
         \x20 start 1 program:\n\
         \x20   1. \"tool\" \"watch\"  (found: {tool})\n\
         \x20      in {folder}  the default profile\n\
         \x20 open shells in:\n\
         \x20   {docs}  (1 pane)\n\
         \n\
         Nothing else is run. If the file changes you are asked again.\n",
        file = shown_path(&file),
        digest = hex(&sha256(text.as_bytes())),
        tool = shown_path(&tool),
        folder = shown_path(&folder),
        docs = shown_path(&folder.join("docs")),
    );
    let ran = s.run(&["apply", text_of(&file), "--check"]);
    assert_eq!((ran.code, ran.err.as_str()), (0, ""));
    assert_eq!(ran.out, expected);

    // The question shows the same text, on standard error, and then asks.
    let asked = s.answer(&["trust", text_of(&file)], b"no\n");
    assert_eq!(asked.code, EXIT_REFUSED);
    assert!(
        asked
            .err
            .starts_with(&format!("{expected}{TRUST_QUESTION}")),
        "{}",
        asked.err
    );
    assert_eq!(asked.out, "");
    assert!(!s.path("state").exists());
    assert!(s.nothing_ran());
}
