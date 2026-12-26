use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::*;

fn os(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn plan_of(words: &[&str]) -> Plan {
    let f = folders();
    plan(&os(words), Some(f.as_slice()))
}

fn folders() -> [PathBuf; 2] {
    audit_data_folders(Path::new("/h/.local/share/x"))
}

fn me() -> &'static str {
    crabitty_brand::HELPER_BINARY_NAME
}

/// The words a help text lists in its `commands:` block: the first word
/// of each line indented by two spaces, up to the next empty line.
fn listed_words(help: &str) -> Vec<String> {
    let start = help.find("commands:\n").expect("a commands block") + "commands:\n".len();
    help[start..]
        .lines()
        .take_while(|l| !l.trim().is_empty())
        .filter(|l| l.starts_with("  ") && !l[2..].starts_with(' '))
        .map(|l| l.split_whitespace().next().unwrap().to_owned())
        .collect()
}

/// The plugin tool's own table of commands, read from its source:
/// `(usage, what)` in order.
fn tool_table() -> Vec<(String, String)> {
    let src = include_str!("../../../plugin-tool/src/main.rs");
    let start = src.find("const COMMANDS").expect("the tool's table");
    let body = &src[start..];
    let body = &body[..body.find("];").expect("the end of the table")];
    let mut lits = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find('"') {
        let after = &rest[i + 1..];
        let j = after.find('"').expect("a closing quote");
        lits.push(after[..j].to_owned());
        rest = &after[j + 1..];
    }
    assert_eq!(lits.len() % 2, 0, "{lits:?}");
    lits.chunks(2)
        .map(|c| (c[0].clone(), c[1].clone()))
        .collect()
}

// Broken, this would show a command named in the help that the program
// refuses, or a command it takes that the help does not name.
#[test]
fn every_command_in_the_help_is_taken_and_the_other_way_round() {
    let help = top_help();
    let listed = listed_words(&help);
    let table: Vec<&str> = COMMANDS.iter().map(|c| c.word).collect();
    assert_eq!(listed, table, "{help}");
    for c in COMMANDS {
        assert!(
            help.contains(&format!("{} {}", me(), c.example)),
            "{}: no example in\n{help}",
            c.word
        );
        assert!(
            !matches!(plan_of(&[c.word]), Plan::Refused(_) | Plan::Fail(..)),
            "{} is refused",
            c.word
        );
        let Plan::Print(own) = plan_of(&[c.word, "--help"]) else {
            panic!("{} --help is not a help text", c.word);
        };
        let Plan::Print(via_help) = plan_of(&["help", c.word]) else {
            panic!("help {} is not a help text", c.word);
        };
        assert_eq!(own, via_help, "{}", c.word);
        // The example parses as a command (the part before a pipe).
        let example: Vec<&str> = c
            .example
            .split('|')
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        assert!(
            !matches!(plan_of(&example), Plan::Refused(_) | Plan::Fail(..)),
            "the example {:?} does not parse",
            c.example
        );
    }
    // The other way round: of every word anyone might try, those that are
    // not refused are the help's commands.
    let mut tried: Vec<String> = crabitty_core::launch::session_command_words()
        .map(str::to_owned)
        .collect();
    tried.extend(crate::PHASE6_WORDS.iter().map(|w| (*w).to_owned()));
    tried.extend(
        PLUGIN_COMMANDS
            .iter()
            .map(|(u, _)| plugin_word(u).to_owned()),
    );
    tried.extend(AUDIT_WORDS.iter().map(|w| (*w).to_owned()));
    for w in [
        "layout",
        "import",
        "import-theme",
        "version",
        "plugins",
        "themes",
        "sessiond",
        "+plugin",
        "+terminfo",
        "+import-theme",
        "gui",
        "session",
        "",
    ] {
        tried.push(w.to_owned());
    }
    tried.extend(table.iter().map(|w| (*w).to_owned()));
    for w in &tried {
        let p = plan_of(&[w.as_str()]);
        if !matches!(p, Plan::Refused(_)) {
            assert!(
                table.contains(&w.as_str()),
                "{w:?} is taken but not listed: {p:?}"
            );
        }
    }
}

// Broken, this would show the program's help, version or empty command
// line giving something other than the text a person expects.
#[test]
fn help_and_version() {
    let top = Plan::Print(top_help());
    for args in [
        &[][..],
        &["--help"],
        &["-h"],
        &["help"],
        &["help", "help"],
        &["help", "--help"],
    ] {
        assert_eq!(plan_of(args), top, "{args:?}");
    }
    let version = Plan::Print(format!("{}\n", crate::version_line()));
    assert_eq!(plan_of(&["--version"]), version);
    assert_eq!(plan_of(&["-V"]), version);
    let help = top_help();
    assert!(
        help.contains(&format!("{} --help", crabitty_brand::BINARY_NAME)),
        "{help}"
    );
    assert!(help.lines().count() <= 24, "one screen:\n{help}");
    assert!(help.lines().all(|l| l.chars().count() <= 100), "{help}");
}

// Broken, this would show the launcher's help no longer pointing to the
// helper program.
#[test]
fn the_launcher_help_points_to_the_helper() {
    let u = crabitty_core::launch::usage();
    assert!(u.contains(&format!("{} --help", me())), "{u}");
}

// Broken, this would show a session word answered as an unknown command,
// or without the launcher's spelling of it.
#[test]
fn session_words_point_to_the_launcher() {
    let bin = crabitty_brand::BINARY_NAME;
    let mut words: Vec<&str> = crabitty_core::launch::session_command_words().collect();
    words.extend(crate::PHASE6_WORDS);
    words.push(crate::LAYOUT_WORD);
    words.push(crate::REPOS_WORD);
    assert!(words.contains(&"ls") && words.contains(&"attach"));
    // The pane moves: a tab of its own (and tmux's name for it), a swap.
    for w in ["break-pane", "swap-pane", "join-pane", "move-pane"] {
        assert!(words.contains(&w), "{w}");
    }
    for w in words {
        let Plan::Refused(m) = plan_of(&[w, "-t", "x"]) else {
            panic!("{w} is not refused");
        };
        assert!(m.contains(&format!("`{bin} {w}`")), "{w}: {m}");
        assert!(m.contains("sessions are driven with"), "{w}: {m}");
    }
}

// Broken, this would show an unknown word answered without the nearest
// command, or an old spelling without its new one.
#[test]
fn unknown_words_name_the_nearest_command() {
    for (typed, near) in [
        ("plugn", "plugin"),
        ("PLUGIN", "plugin"),
        ("audt", "audit"),
        ("themes", "theme"),
        ("terminf", "terminfo"),
        ("hlp", "help"),
    ] {
        let Plan::Refused(m) = plan_of(&[typed]) else {
            panic!("{typed} is not refused");
        };
        assert!(m.contains(&format!("`{} {near}`", me())), "{typed}: {m}");
    }
    for (old, new) in [
        ("+plugin", "plugin"),
        ("+import-theme", "theme import"),
        ("+terminfo", "terminfo"),
    ] {
        let Plan::Refused(m) = plan_of(&[old, "x"]) else {
            panic!("{old} is not refused");
        };
        assert!(m.contains(&format!("`{} {new}`", me())), "{old}: {m}");
    }
    assert!(matches!(plan_of(&["--frobnicate"]), Plan::Refused(_)));
    assert!(matches!(plan_of(&["help", "nope"]), Plan::Refused(_)));
    // A control character typed is not written to the terminal.
    let Plan::Refused(m) = plan_of(&["a\u{1b}[2Jb"]) else {
        panic!("refused");
    };
    assert!(!m.contains('\u{1b}'), "{m:?}");
    // Within a command, the nearest of its own words.
    let Plan::Refused(m) = plan_of(&["audit", "verfy"]) else {
        panic!("refused");
    };
    assert!(m.contains(&format!("`{} audit verify`", me())), "{m}");
    let Plan::Refused(m) = plan_of(&["plugin", "instal", "x"]) else {
        panic!("refused");
    };
    assert!(m.contains(&format!("`{} plugin install`", me())), "{m}");
    let Plan::Refused(m) = plan_of(&["theme", "imprt", "x"]) else {
        panic!("refused");
    };
    assert!(m.contains(&format!("`{} theme import`", me())), "{m}");
}

// Broken, this would show `nearest` picking a far word over a near one.
#[test]
fn distances() {
    assert_eq!(distance("", ""), 0);
    assert_eq!(distance("abc", "abc"), 0);
    assert_eq!(distance("plugn", "plugin"), 1);
    assert_eq!(distance("kitten", "sitting"), 3);
    assert_eq!(distance("", "abc"), 3);
    assert_eq!(nearest("x", std::iter::empty()), None);
    assert_eq!(nearest("--audit", ["plugin", "audit"]), Some("audit"));
}

// Broken, this would show the plugin words drifting from the plugin
// tool's own table, or an internal word of the tool offered to people.
#[test]
fn plugin_words_are_the_tools_words_for_people() {
    let tool = tool_table();
    let people: Vec<(String, String)> = tool
        .iter()
        .filter(|(_, what)| !what.starts_with("internal:"))
        .cloned()
        .collect();
    let ours: Vec<(String, String)> = PLUGIN_COMMANDS
        .iter()
        .map(|(u, w)| ((*u).to_owned(), (*w).to_owned()))
        .collect();
    assert_eq!(ours, people);
    let internal: Vec<String> = tool
        .iter()
        .filter(|(_, what)| what.starts_with("internal:"))
        .map(|(u, _)| plugin_word(u).to_owned())
        .collect();
    assert!(!internal.is_empty());
    // And the words the tool takes without listing them.
    for w in internal.iter().map(String::as_str).chain([
        "net-fetch",
        "secret",
        "notify-desktop",
        "--version",
    ]) {
        assert!(
            matches!(plan_of(&["plugin", w]), Plan::Refused(_)),
            "{w} is offered"
        );
        assert!(!plugin_help().contains(&format!("  {w} ")), "{w} is listed");
    }
}

// Broken, this would show a plugin command not handed to the tool with
// its words unchanged, or its help not answered here.
#[test]
fn plugin_commands_go_to_the_tool() {
    let help = plugin_help();
    let listed = listed_words(&help);
    let words: Vec<&str> = PLUGIN_COMMANDS
        .iter()
        .map(|(u, _)| plugin_word(u))
        .collect();
    assert_eq!(listed, words, "{help}");
    for (usage, what) in PLUGIN_COMMANDS {
        let w = plugin_word(usage);
        let args = os(&[w, "x", "--flag", "y z"]);
        let mut all = os(&["plugin"]);
        all.extend(args.clone());
        assert_eq!(plan(&all, None), Plan::Plugin(args), "{w}");
        // The tool's commands have no help of their own: it is answered
        // here, before the tool could take `--help` for a value.
        let Plan::Print(h) = plan_of(&["plugin", w, "--help"]) else {
            panic!("{w} --help");
        };
        assert!(h.contains(&format!("{} plugin {usage}", me())), "{h}");
        assert_eq!(h, plugin_command_help(usage, what));
        // A `--help` after `--` is a word for the tool.
        assert!(matches!(
            plan_of(&["plugin", w, "--", "--help"]),
            Plan::Plugin(_)
        ));
    }
    for args in [&["plugin"][..], &["plugin", "help"], &["plugin", "-h"]] {
        assert_eq!(plan_of(args), Plan::Print(help.clone()), "{args:?}");
    }
    assert!(help.contains(&format!("{} +plugin", crabitty_brand::BINARY_NAME)));
}

fn audit(action: AuditAction, folders: &[&str], options: &[&str]) -> Plan {
    Plan::Audit(Audit {
        action,
        folders: folders.iter().map(PathBuf::from).collect(),
        options: os(options),
    })
}

// Broken, this would show the audit commands taking options of the other
// command, losing folders or options, or letting a key or an anchor meet
// two logs.
#[test]
fn audit_commands_parse() {
    use super::AuditAction::{ScanRecordings, Verify};
    assert_eq!(plan_of(&["audit", "verify"]), audit(Verify, &[], &[]));
    assert_eq!(
        plan_of(&["audit", "verify", "a", "--require-signed", "b"]),
        audit(Verify, &["a", "b"], &["--require-signed"])
    );
    assert_eq!(
        plan_of(&["audit", "verify", "--pubkey", "ab", "d", "--anchor", "3:ff"]),
        audit(Verify, &["d"], &["--pubkey", "ab", "--anchor", "3:ff"])
    );
    assert_eq!(
        plan_of(&["audit", "verify", "--pubkey-file", "k.txt", "e.jsonl"]),
        audit(Verify, &["e.jsonl"], &["--pubkey-file", "k.txt"])
    );
    assert_eq!(
        plan_of(&["audit", "scan-recordings"]),
        audit(ScanRecordings, &[], &[])
    );
    assert_eq!(
        plan_of(&[
            "audit",
            "scan-recordings",
            "--pattern",
            "hunter[0-9]+",
            "x.cast",
            "--pattern",
            "-starts-with-a-dash"
        ]),
        audit(
            ScanRecordings,
            &["x.cast"],
            &[
                "--pattern",
                "hunter[0-9]+",
                "--pattern",
                "-starts-with-a-dash"
            ]
        )
    );
    // After `--`, a word with a dash is a folder.
    assert_eq!(
        plan_of(&["audit", "scan-recordings", "--", "-odd"]),
        audit(ScanRecordings, &["-odd"], &[])
    );
    for bad in [
        &["audit", "verify", "--pattern", "x"][..],
        &["audit", "scan-recordings", "--pubkey", "ab"],
        &["audit", "scan-recordings", "--require-signed"],
        &["audit", "verify", "--pubkey"],
        &["audit", "scan-recordings", "--pattern"],
        &["audit", "verify", "--bogus"],
        // A key or an anchor names one log: never the two default ones.
        &["audit", "verify", "--pubkey", "ab"],
        &["audit", "verify", "--anchor", "1:aa", "a", "b"],
    ] {
        let Plan::Fail(m, code) = plan_of(bad) else {
            panic!("{bad:?} is taken");
        };
        assert_eq!(code, EXIT_USAGE, "{bad:?}");
        assert!(m.contains("usage:"), "{bad:?}: {m}");
    }
    let f = folders();
    let help = Plan::Print(audit_help(Some(f.as_slice())));
    for args in [
        &["audit"][..],
        &["audit", "help"],
        &["audit", "--help"],
        &["audit", "verify", "-h"],
        &["audit", "scan-recordings", "x", "--help"],
    ] {
        assert_eq!(plan_of(args), help, "{args:?}");
    }
    let Plan::Print(text) = help else {
        unreachable!()
    };
    assert_eq!(listed_words(&text), AUDIT_WORDS);
    for f in folders() {
        assert!(text.contains(&f.display().to_string()), "{text}");
    }
    assert!(audit_help(None).contains("not known here"));
}

// Broken, this would show `audit` without a folder reading other folders
// than the audit log's two data folders, or failing when only one of
// them exists.
#[test]
fn audit_reads_the_default_folders_that_exist() {
    let [window, daemon] = folders();
    let defaults = folders();
    let Plan::Audit(verify) = plan_of(&["audit", "verify", "--require-signed"]) else {
        panic!("verify");
    };
    let defaults = defaults.as_slice();
    let both = |_: &Path| true;
    assert_eq!(
        audit_argv(&verify, Some(defaults), &both).unwrap(),
        vec![
            OsString::from("verify"),
            window.clone().into_os_string(),
            daemon.clone().into_os_string(),
            OsString::from("--require-signed"),
        ]
    );
    let window_only = |p: &Path| p == window;
    let Plan::Audit(scan) = plan_of(&["audit", "scan-recordings", "--pattern", "x"]) else {
        panic!("scan");
    };
    assert_eq!(
        audit_argv(&scan, Some(defaults), &window_only).unwrap(),
        vec![
            OsString::from("scan-recordings"),
            window.clone().into_os_string(),
            OsString::from("--pattern"),
            OsString::from("x"),
        ]
    );
    // Neither exists: nothing found for a scan (exit 0), nothing to check
    // for verify (exit 2).
    let none = |_: &Path| false;
    assert!(matches!(
        audit_argv(&scan, Some(defaults), &none),
        Err(Plan::Print(_))
    ));
    assert!(matches!(
        audit_argv(&verify, Some(defaults), &none),
        Err(Plan::Fail(_, EXIT_USAGE))
    ));
    // Not known: name a folder.
    assert!(matches!(
        audit_argv(&verify, None, &both),
        Err(Plan::Fail(_, EXIT_USAGE))
    ));
    // Named folders are taken as they are, whether or not they exist.
    let Plan::Audit(named) = plan_of(&["audit", "verify", "b", "a"]) else {
        panic!("named");
    };
    assert_eq!(
        audit_argv(&named, None, &none).unwrap(),
        os(&["verify", "b", "a"])
    );
}

// Broken, this would show the default folders apart from where the
// plugin host keeps the audit log's data: `<data>/plugins/<id>/data` for
// the windows and the same with the daemon's suffix.
#[test]
fn the_default_folders_are_the_plugin_hosts() {
    let env = |k: &str| match k {
        "HOME" => Some(OsString::from("/home/a")),
        _ => None,
    };
    let dirs = crabitty_config::dirs::AppDirs::resolve(false, &env, None).unwrap();
    let base = Path::new("/home/a/.local/share")
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join(AUDIT_LOG_ID);
    assert_eq!(
        audit_data_folders(&dirs.data),
        [base.join("data"), base.join("data@sessiond")]
    );
    let env = |k: &str| match k {
        "HOME" => Some(OsString::from("/home/a")),
        "XDG_DATA_HOME" => Some(OsString::from("/d")),
        _ => None,
    };
    let dirs = crabitty_config::dirs::AppDirs::resolve(false, &env, None).unwrap();
    assert!(audit_data_folders(&dirs.data)[0].starts_with("/d"));
    // The names agree with the plugin host, the package store and the
    // plugin's manifest.
    let host = include_str!("../../../plugin-host/src/remote.rs");
    assert!(
        host.contains(&format!(
            "pub const DAEMON_SUFFIX: &str = \"{DAEMON_DATA_SUFFIX}\";"
        )),
        "the plugin host's suffix changed"
    );
    let store = include_str!("../../../plugin-package/src/store.rs");
    assert!(store.contains("self.data.join(\"plugins\")"));
    assert!(store.contains("self.plugin_dir(id).join(\"data\")"));
    let manifest = include_str!("../../../../plugins/audit-log/plugin.toml");
    assert!(manifest.contains(&format!("id = \"{AUDIT_LOG_ID}\"")));
    assert!(manifest.contains(&format!("linux = \"bin/{AUDIT_LOG_PROGRAM}\"")));
    assert!(manifest.contains(&format!("windows = \"bin/{AUDIT_LOG_PROGRAM}.exe\"")));
}

// Broken, this would show the audit program looked for outside the
// folders of bundled plugins every program searches, or in the wrong
// order.
#[test]
fn the_audit_program_is_looked_for_among_the_bundled_plugins() {
    let dir = crabitty_brand::DIR_NAME;
    let id = AUDIT_LOG_ID;
    let prog = AUDIT_LOG_PROGRAM;
    let bin = Path::new("/p/bin");
    let at = |d: &Path| d.join(id).join("bin").join(prog);
    assert_eq!(
        audit_program_candidates(bin, "linux", "v1"),
        vec![
            at(&bin.join("plugins")),
            at(&Path::new("/p/lib").join(dir).join("plugins")),
            at(&Path::new("/p/share").join(dir).join("plugins")),
        ]
    );
    // Beside the plugin tool in `<prefix>/lib/<dir>`: the same prefix.
    let lib = Path::new("/p/lib").join(dir);
    let in_lib = audit_program_candidates(&lib, "linux", "v1");
    assert_eq!(in_lib[0], at(&lib.join("plugins")));
    assert_eq!(in_lib.len(), 2, "{in_lib:?}");
    // Windows: `.exe`, and the installer's folder of this build.
    let win = audit_program_candidates(Path::new("/w"), "windows", "v1");
    let exe = |d: &Path| d.join(id).join("bin").join(format!("{prog}.exe"));
    assert_eq!(
        win,
        vec![
            exe(&Path::new("/w").join("plugins")),
            exe(&Path::new("/w").join("v1").join("plugins"))
        ]
    );
    // macOS: the bundle's programs sit beside the executable, once.
    let mac_bin = Path::new("/A.app/Contents/MacOS");
    let mac = audit_program_candidates(mac_bin, "macos", "v1");
    let programs = crabitty_config::dirs::bundled_program_dir(mac_bin, id).join(prog);
    assert_eq!(mac.iter().filter(|p| **p == programs).count(), 1, "{mac:?}");
    assert_eq!(mac[0], programs);
}

/// A private folder for one test, removed first.
fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("helper-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

// Broken, this would show the helper program unable to find the audit
// program in an installed layout (`<prefix>/bin` beside
// `<prefix>/lib/<dir>/plugins`).
#[test]
fn the_audit_program_is_found_in_an_install() {
    let root = scratch("audit");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let crab = bin.join(me());
    assert_eq!(audit_program_near(&crab), None);
    let progs = root
        .join("lib")
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join(AUDIT_LOG_ID)
        .join("bin");
    std::fs::create_dir_all(&progs).unwrap();
    let file = progs.join(format!(
        "{AUDIT_LOG_PROGRAM}{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::write(&file, b"").unwrap();
    // macOS and Windows look in the same `<prefix>/lib` only on Unix.
    if cfg!(unix) {
        assert_eq!(audit_program_near(&crab), Some(file));
    }
    let _ = std::fs::remove_dir_all(&root);
}

// Broken, this would show the helper program looking for the plugin tool
// (or the launcher for the session executable) in other places than the
// launcher's helper folders, or in another order.
#[test]
fn helpers_are_found_where_the_launcher_finds_them() {
    let root = scratch("tools");
    let bin = root.join("bin");
    let lib = root.join("lib").join(crabitty_brand::DIR_NAME);
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    let crab = bin.join(me());
    let file = |n: &str| format!("{n}{}", std::env::consts::EXE_SUFFIX);
    let tool = file(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    let session = file(crabitty_brand::SESSION_BINARY_NAME);
    assert_eq!(crate::plugin_tool_near(&crab), None);
    std::fs::write(lib.join(&tool), b"").unwrap();
    std::fs::write(lib.join(&session), b"").unwrap();
    assert_eq!(crate::plugin_tool_near(&crab), Some(lib.join(&tool)));
    assert_eq!(crate::session_binary_near(&crab), Some(lib.join(&session)));
    std::fs::write(bin.join(&tool), b"").unwrap();
    assert_eq!(
        crate::plugin_tool_near(&crab),
        Some(bin.join(&tool)),
        "beside the program first"
    );
    // The folders are the launcher's (`helper_candidates`), in its order.
    let candidates = crabitty_config::dirs::helper_candidates(
        &bin,
        std::env::consts::OS,
        crabitty_config::dirs::VERSION,
    );
    assert_eq!(candidates[0], bin);
    assert_eq!(candidates[1], lib);
    // The launcher and the helper program sit in one folder, so each finds
    // the same programs.
    let launcher = bin.join(crabitty_brand::BINARY_NAME);
    assert_eq!(
        crate::plugin_tool_near(&launcher),
        crate::plugin_tool_near(&crab)
    );
    let _ = std::fs::remove_dir_all(&root);
}

// Broken, this would show `theme import` losing the file, the name or
// `--force`, or taking a command line it cannot carry out.
#[test]
fn theme_import_parses() {
    assert_eq!(
        plan_of(&["theme", "import", "a.conf"]),
        Plan::ImportTheme(ImportTheme {
            file: "a.conf".into(),
            name: None,
            force: false
        })
    );
    assert_eq!(
        plan_of(&["theme", "import", "--force", "a.yaml", "--name", "my-theme"]),
        Plan::ImportTheme(ImportTheme {
            file: "a.yaml".into(),
            name: Some("my-theme".into()),
            force: true
        })
    );
    for bad in [
        &["theme", "import"][..],
        &["theme", "import", "a", "b"],
        &["theme", "import", "a", "--name"],
        &["theme", "import", "a", "--bogus"],
    ] {
        assert!(
            matches!(plan_of(bad), Plan::Fail(_, EXIT_USAGE)),
            "{bad:?} is taken"
        );
    }
    let help = Plan::Print(theme_help());
    for args in [
        &["theme"][..],
        &["theme", "help"],
        &["theme", "--help"],
        &["theme", "import", "--help"],
        &["theme", "import", "a.conf", "-h"],
    ] {
        assert_eq!(plan_of(args), help, "{args:?}");
    }
    assert!(theme_help().contains(&format!("{} theme import FILE", me())));
}

// Broken, this would show `terminfo` taking words it ignores, or not
// answering its help.
#[test]
fn terminfo_parses() {
    assert_eq!(plan_of(&["terminfo"]), Plan::Terminfo);
    for args in [
        &["terminfo", "--help"][..],
        &["terminfo", "-h"],
        &["terminfo", "help"],
    ] {
        assert_eq!(plan_of(args), Plan::Print(terminfo_help()), "{args:?}");
    }
    assert!(matches!(
        plan_of(&["terminfo", "x"]),
        Plan::Fail(_, EXIT_USAGE)
    ));
    assert!(terminfo_help().contains(crabitty_brand::TERM_NAME));
}

// Broken, this would show `config reference` printing another system's
// file than the one asked for (or not this system's without `--system`),
// taking a system or a word it does not know, or not answering its help.
#[test]
fn config_reference_parses() {
    use crabitty_core::settings::reference::reference_text;
    assert_eq!(
        plan_of(&["config", "reference"]),
        Plan::Print(reference_text(System::current()))
    );
    for (word, system) in SYSTEM_WORDS {
        let want = Plan::Print(reference_text(*system));
        assert_eq!(plan_of(&["config", "reference", "--system", *word]), want);
        let joined = format!("--system={word}");
        assert_eq!(plan_of(&["config", "reference", joined.as_str()]), want);
    }
    let Plan::Print(mac) = plan_of(&["config", "reference", "--system", "macos"]) else {
        panic!("not printed");
    };
    assert!(mac.contains("# \"super+t\" = \"new_tab\"\n"));
    for bad in [
        &["config", "reference", "--system"][..],
        &["config", "reference", "--system", "beos"],
        &["config", "reference", "--system", "Linux"],
        &["config", "reference", "x"],
        &["config", "reference", "--bogus"],
    ] {
        assert!(
            matches!(plan_of(bad), Plan::Fail(_, EXIT_USAGE)),
            "{bad:?} is taken"
        );
    }
    assert!(matches!(plan_of(&["config", "show"]), Plan::Refused(_)));
    let help = Plan::Print(config_help());
    for args in [
        &["config"][..],
        &["config", "help"],
        &["config", "--help"],
        &["config", "reference", "--help"],
        &["config", "reference", "--system", "linux", "-h"],
        &["help", "config"],
    ] {
        assert_eq!(plan_of(args), help, "{args:?}");
    }
    assert!(config_help().contains(&format!("{} config reference", me())));
    assert!(config_help().lines().all(|l| l.chars().count() <= 100));
}
