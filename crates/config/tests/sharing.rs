//! `[sharing]`: the list's rules and where each is reported, defaults,
//! writing with the editor, that the list stays on this machine, and how an
//! account name becomes a uid.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError};
use crabitty_config::placement::{is_host_only, is_synced};
use crabitty_config::sharing::{
    EMPTY_SESSIONS, ROOT_REFUSED, SYSTEM_REFUSED, ShareRole, SharedAccount, accounts_value,
};
use crabitty_config::{
    ApplyScope, Config, Layer, SETTINGS, Severity, Sources, decode_snapshot, encode_snapshot,
    parse_str,
};

fn config(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{text}: {:#?}", r.diagnostics))
        .config
}

/// The line, column and message of the only error of `text`.
fn error_of(text: &str) -> (u32, u32, String) {
    let r = parse_str(text, Layer::User).expect_err(text);
    let errors: Vec<_> = r
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{text}: {:#?}", r.diagnostics);
    (errors[0].line, errors[0].column, errors[0].message.clone())
}

/// The 1-based line and column of the first `needle` in `text`.
fn place(text: &str, needle: &str) -> (u32, u32) {
    let at = text
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} in {text}"));
    let before = &text[..at];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap().chars().count() + 1;
    (line as u32, column as u32)
}

/// Asserts that `text` has exactly one error, at the first `needle`, whose
/// message contains `says`.
#[track_caller]
fn refused(text: &str, needle: &str, says: &str) {
    let (line, column, message) = error_of(text);
    assert_eq!((line, column), place(text, needle), "{text}: {message}");
    assert!(message.contains(says), "{text}: {message}");
}

/// An account named by number: `#1001` on Linux and macOS; on Windows,
/// where `#N` is no account, a security identifier, the form Windows gives
/// an account by number.
const BY_NUMBER: &str = if cfg!(windows) {
    "S-1-5-21-1-2-3-1001"
} else {
    "#1001"
};

/// The account that can already reach every session and is never listed:
/// root on Linux and macOS, SYSTEM on Windows (where `root` is an ordinary
/// name), with what the list says about it.
const TOP: (&str, &str) = if cfg!(windows) {
    ("SYSTEM", SYSTEM_REFUSED)
} else {
    ("root", ROOT_REFUSED)
};

fn entry(user: &str, role: ShareRole, sessions: Option<&[&str]>) -> SharedAccount {
    SharedAccount {
        user: user.into(),
        role,
        sessions: sessions.map(|s| s.iter().map(|n| (*n).to_owned()).collect()),
    }
}

#[test]
fn the_list_is_empty_by_default() {
    let c = Config::default();
    assert!(c.sharing.accounts.is_empty());
    assert_eq!(config(""), c);
    assert_eq!(config("[sharing]\n"), c);
    assert_eq!(config("[sharing]\naccounts = []\n"), c);
}

/// Broken, this shows one of the two ways of writing the list read
/// differently, or an account named by number refused.
#[test]
fn entries_parse_in_both_spellings() {
    let want = vec![
        entry("dana", ShareRole::ReadOnly, None),
        entry("sam", ShareRole::ReadWrite, Some(&["build", "deploy"])),
        entry(BY_NUMBER, ShareRole::ReadOnly, Some(&["a.b_c-1"])),
    ];
    // The number is written `#1001` here and is the form of this system
    // once read.
    let by_number = |text: &str| text.replace("\"#1001\"", &format!("\"{BY_NUMBER}\""));
    let inline = by_number(
        r##"
[sharing]
accounts = [
  { user = "dana" },
  { user = "sam", role = "read-write", sessions = ["build", "deploy"] },
  { user = "#1001", role = "read-only", sessions = ["a.b_c-1"] },
]
"##,
    );
    assert_eq!(config(&inline).sharing.accounts, want);
    let headers = by_number(
        r##"
[[sharing.accounts]]
user = "dana"

[[sharing.accounts]]
user = "sam"
role = "read-write"
sessions = ["build", "deploy"]

[[sharing.accounts]]
user = "#1001"
sessions = ["a.b_c-1"]
"##,
    );
    assert_eq!(config(&headers).sharing.accounts, want);
    // Left out, `sessions` is every session; that is not the same as a
    // list.
    assert!(want[0].covers("anything"));
    assert!(want[1].covers("build") && !want[1].covers("other"));
}

/// Broken, this shows a malformed account accepted, or its error put
/// elsewhere than at the value. The forms differ by system: on Windows a
/// name may hold a space and `#N` is no account.
#[test]
fn the_form_of_user_is_checked_where_it_stands() {
    // `da na` is a name Windows allows; there a name cannot end with a
    // space.
    let spaced = if cfg!(windows) { "da na " } else { "da na" };
    for bad in [
        "",
        "-dana",
        spaced,
        "dana\\n",
        "da:na",
        "da/na",
        "dan\\u00e9",
        "$(id)",
        "#",
        "#01",
        "#-1",
        "#4294967295",
        "#1x",
    ] {
        let text = format!("[sharing]\naccounts = [{{ user = \"{bad}\" }}]\n");
        let (line, column, message) = error_of(&text);
        assert_eq!((line, column), (2, 22), "{bad}: {message}");
        assert!(message.contains("`sharing.accounts` entry 1"), "{message}");
    }
    let long = "x".repeat(65);
    refused(
        &format!("[sharing]\naccounts = [{{ user = \"{long}\" }}]\n"),
        &format!("\"{long}\""),
        "1 to 64 bytes",
    );
    let longest = "x".repeat(64);
    let c = config(&format!(
        "[sharing]\naccounts = [{{ user = \"{longest}\" }}]\n"
    ));
    assert_eq!(c.sharing.accounts[0].user, longest);
    // Digits only would be read as a number by a lookup: the number is
    // written with `#` (on Windows: the security identifier is given).
    refused(
        "[sharing]\naccounts = [{ user = \"1001\" }]\n",
        "\"1001\"",
        if cfg!(windows) {
            "security identifier"
        } else {
            "`#1001`"
        },
    );
    if cfg!(windows) {
        // The forms only Windows has.
        for ok in ["da na", "PC1\\\\dana", "dana@corp.example", BY_NUMBER] {
            let c = config(&format!("[sharing]\naccounts = [{{ user = \"{ok}\" }}]\n"));
            assert_eq!(c.sharing.accounts[0].user, ok.replace("\\\\", "\\"));
        }
    }
    refused(
        "[sharing]\naccounts = [{ user = 1001 }]\n",
        "1001",
        "`user` expects a string",
    );
}

/// Broken, this shows root (on Windows SYSTEM, by any of its names, or a
/// group's security identifier) let onto the list.
#[test]
fn root_is_refused() {
    let tops: &[&str] = if cfg!(windows) {
        &["SYSTEM", "system", "NT AUTHORITY\\\\SYSTEM", "S-1-5-18"]
    } else {
        &["root", "#0"]
    };
    for root in tops {
        refused(
            &format!("[sharing]\naccounts = [{{ user = \"dana\" }}, {{ user = \"{root}\" }}]\n"),
            &format!("\"{root}\""),
            TOP.1,
        );
    }
    if cfg!(windows) {
        // Administrators: every administrator would be let through the
        // shared pipe's access list.
        refused(
            "[sharing]\naccounts = [{ user = \"S-1-5-32-544\" }]\n",
            "\"S-1-5-32-544\"",
            "a group or a built-in identity",
        );
    }
}

#[test]
fn an_entry_has_a_user_and_nothing_unknown() {
    refused(
        "[sharing]\naccounts = [{ role = \"read-only\" }]\n",
        "{ role",
        "has no `user`",
    );
    refused("[sharing]\naccounts = [{}]\n", "{}", "has no `user`");
    // A misspelt key must not fall back to a default: it is an error, not
    // a warning.
    for (key, value) in [
        ("rol", "\"read-write\""),
        ("session", "[\"build\"]"),
        ("Sessions", "[\"build\"]"),
        ("uid", "1001"),
        ("users", "\"sam\""),
    ] {
        refused(
            &format!("[sharing]\naccounts = [{{ user = \"dana\", {key} = {value} }}]\n"),
            &format!("{key} ="),
            "unknown key",
        );
    }
    refused(
        "[[sharing.accounts]]\nuser = \"dana\"\nnote = \"mine\"\n",
        "note",
        "unknown key",
    );
    for bad in ["\"dana\"", "1001", "[\"dana\"]", "true"] {
        refused(
            &format!("[sharing]\naccounts = [{bad}]\n"),
            bad,
            "must be a table",
        );
    }
    for bad in ["\"dana\"", "1", "true", "{ user = \"dana\" }"] {
        let text = format!("[sharing]\naccounts = {bad}\n");
        let (line, column, _) = error_of(&text);
        assert_eq!((line, column), (2, 12), "{bad}");
    }
}

#[test]
fn role_is_one_of_two_words() {
    for bad in [
        "read_only",
        "readonly",
        "rw",
        "Read-Write",
        "",
        "read-write ",
    ] {
        refused(
            &format!("[sharing]\naccounts = [{{ user = \"dana\", role = \"{bad}\" }}]\n"),
            &format!("\"{bad}\" }}"),
            "\"read-only\" or \"read-write\"",
        );
    }
    refused(
        "[sharing]\naccounts = [{ user = \"dana\", role = true }]\n",
        "true",
        "`role` expects a string",
    );
    // Left out, the role is the narrower one.
    let c = config("[sharing]\naccounts = [{ user = \"dana\" }]\n");
    assert_eq!(c.sharing.accounts[0].role, ShareRole::ReadOnly);
    assert_eq!(ShareRole::default(), ShareRole::ReadOnly);
}

#[test]
fn an_empty_sessions_list_is_an_error_and_never_every_session() {
    let text = "[sharing]\naccounts = [{ user = \"dana\", sessions = [] }]\n";
    refused(text, "[] }", EMPTY_SESSIONS);
    // Nothing of the file is in force after that: the load is refused as a
    // whole rather than read as "every session".
    assert!(parse_str(text, Layer::User).is_err());
    let mut c = Config::default();
    c.sharing.accounts = vec![entry("dana", ShareRole::ReadOnly, Some(&[]))];
    let e = crabitty_config::validate(&c).unwrap_err();
    assert!(e.contains(EMPTY_SESSIONS), "{e}");
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), None);
}

#[test]
fn session_names_are_checked_where_they_stand() {
    for bad in ["", "tmux:main", "a b", "a/b", "caf\\u00e9"] {
        refused(
            &format!(
                "[sharing]\naccounts = [{{ user = \"dana\", sessions = [\"ok\", \"{bad}\"] }}]\n"
            ),
            &format!("\"{bad}\"]"),
            "a session name is",
        );
    }
    let long = "s".repeat(65);
    refused(
        &format!("[sharing]\naccounts = [{{ user = \"dana\", sessions = [\"{long}\"] }}]\n"),
        &format!("\"{long}\""),
        "a session name is",
    );
    refused(
        "[sharing]\naccounts = [{ user = \"dana\", sessions = [\"a\", \"b\", \"a\"] }]\n",
        "\"a\"] }",
        "the session `a` is listed twice",
    );
    refused(
        "[sharing]\naccounts = [{ user = \"dana\", sessions = [\"a\", 2] }]\n",
        "2]",
        "an array of strings",
    );
    refused(
        "[sharing]\naccounts = [{ user = \"dana\", sessions = \"build\" }]\n",
        "\"build\"",
        "an array of strings",
    );
    let names = |n: usize| {
        (0..n)
            .map(|i| format!("\"s{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let c = config(&format!(
        "[sharing]\naccounts = [{{ user = \"dana\", sessions = [{}] }}]\n",
        names(64)
    ));
    assert_eq!(c.sharing.accounts[0].sessions.as_ref().unwrap().len(), 64);
    refused(
        &format!(
            "[sharing]\naccounts = [{{ user = \"dana\", sessions = [{}] }}]\n",
            names(65)
        ),
        "[\"s0\"",
        "at most 64",
    );
}

#[test]
fn an_account_is_listed_once_and_the_list_has_a_limit() {
    refused(
        "[sharing]\naccounts = [{ user = \"dana\" }, { user = \"sam\" }, { user = \"dana\", role = \"read-write\" }]\n",
        "\"dana\", role",
        "`dana` is listed twice",
    );
    let entries = |n: usize| {
        (0..n)
            .map(|i| format!("{{ user = \"u{i}\" }}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let c = config(&format!("[sharing]\naccounts = [{}]\n", entries(32)));
    assert_eq!(c.sharing.accounts.len(), 32);
    refused(
        &format!("[sharing]\naccounts = [{}]\n", entries(33)),
        "[{ user",
        "at most 32",
    );
    // The same rules for a configuration that did not come from a file.
    let mut c = Config::default();
    c.sharing.accounts = vec![
        entry("dana", ShareRole::ReadOnly, None),
        entry("dana", ShareRole::ReadWrite, None),
    ];
    assert!(crabitty_config::validate(&c).is_err());
    c.sharing.accounts = (0..33)
        .map(|i| entry(&format!("u{i}"), ShareRole::ReadOnly, None))
        .collect();
    assert!(crabitty_config::validate(&c).is_err());
    c.sharing.accounts = vec![entry(TOP.0, ShareRole::ReadOnly, None)];
    assert!(crabitty_config::validate(&c).is_err());
    c.sharing.accounts = vec![entry("dana", ShareRole::ReadOnly, Some(&["tmux:main"]))];
    assert!(crabitty_config::validate(&c).is_err());
    // On Windows names do not depend on case: one account in two cases is
    // listed twice; on Linux and macOS they are two accounts.
    c.sharing.accounts = vec![
        entry("dana", ShareRole::ReadOnly, None),
        entry("Dana", ShareRole::ReadOnly, None),
    ];
    assert_eq!(crabitty_config::validate(&c).is_err(), cfg!(windows));
}

#[test]
fn an_unknown_key_of_the_table_is_only_a_warning() {
    let l = parse_str("[sharing]\nacounts = [{ user = \"dana\" }]\n", Layer::User).unwrap();
    assert_eq!(l.warnings.len(), 1);
    // A misspelt list shares with nobody.
    assert!(l.config.sharing.accounts.is_empty());
}

#[test]
fn a_later_layer_replaces_the_whole_list() {
    let dir = TempDir::new("sharing-layers");
    let system = dir.join("system.toml");
    let user = dir.join("config.toml");
    let local = dir.join("local.toml");
    std::fs::write(
        &system,
        "[sharing]\naccounts = [{ user = \"ops\", role = \"read-write\" }]\n",
    )
    .unwrap();
    std::fs::write(
        &user,
        "[sharing]\naccounts = [{ user = \"dana\" }, { user = \"sam\" }]\n",
    )
    .unwrap();
    let sources = Sources {
        system: Some(system),
        user: Some(user),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let users = |s: &Sources| -> Vec<String> {
        crabitty_config::load(s)
            .unwrap()
            .config
            .sharing
            .accounts
            .iter()
            .map(|a| a.user.clone())
            .collect()
    };
    assert_eq!(users(&sources), ["dana", "sam"]);
    // The machine's own file wins over the user file, and an empty list
    // there is "nobody", not "whatever the user file says".
    std::fs::write(&local, "[sharing]\naccounts = [{ user = \"kim\" }]\n").unwrap();
    assert_eq!(users(&sources), ["kim"]);
    std::fs::write(&local, "[sharing]\naccounts = []\n").unwrap();
    assert!(users(&sources).is_empty());
}

#[test]
fn the_list_round_trips_through_serde_and_the_snapshot() {
    let c = config(
        "[sharing]\naccounts = [{ user = \"dana\" }, { user = \"sam\", role = \"read-write\", sessions = [\"build\"] }]\n",
    );
    let json = serde_json::to_value(&c.sharing).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"accounts": [
            {"user": "dana", "role": "read-only", "sessions": null},
            {"user": "sam", "role": "read-write", "sessions": ["build"]},
        ]})
    );
    assert_eq!(
        serde_json::from_value::<crabitty_config::sharing::Sharing>(json).unwrap(),
        c.sharing
    );
    assert!(
        serde_json::from_value::<SharedAccount>(serde_json::json!({"user": "dana", "rol": "x"}))
            .is_err()
    );
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c));
}

#[test]
fn the_list_is_written_by_the_editor_and_a_bad_one_is_refused() {
    let dir = TempDir::new("sharing-edit");
    let path = dir.join("config.toml");
    std::fs::write(&path, "# mine\n[font]\nsize = 12\n").unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let list = vec![
        entry("dana", ShareRole::ReadOnly, None),
        entry("sam", ShareRole::ReadWrite, Some(&["build", "deploy"])),
    ];
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[Edit::set("sharing.accounts", accounts_value(&list))],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# mine\n[font]\nsize = 12\n"), "{text}");
    let c = config(&text);
    assert_eq!(c.sharing.accounts, list);
    assert_eq!(c.font.size, 12.0);
    for bad in [
        vec![entry(TOP.0, ShareRole::ReadOnly, None)],
        vec![entry("1001", ShareRole::ReadOnly, None)],
        vec![entry("dana", ShareRole::ReadOnly, Some(&[]))],
        vec![entry("dana", ShareRole::ReadOnly, Some(&["tmux:main"]))],
        vec![
            entry("dana", ShareRole::ReadOnly, None),
            entry("dana", ShareRole::ReadWrite, None),
        ],
    ] {
        let r = edit::write_user_file(
            &path,
            Some(stamp),
            &[Edit::set("sharing.accounts", accounts_value(&bad))],
        );
        assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
    // Taking the key out again leaves the rest of the file as it was.
    edit::write_user_file(&path, Some(stamp), &[Edit::unset("sharing.accounts")]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(config(&text).sharing.accounts.is_empty());
    assert!(text.starts_with("# mine\n[font]\nsize = 12\n"), "{text}");
}

#[test]
fn the_list_never_leaves_this_machine() {
    for key in ["sharing", "sharing.accounts"] {
        assert!(is_host_only(key), "{key}");
        assert!(!is_synced(key), "{key}");
    }
    let listed: Vec<_> = SETTINGS
        .iter()
        .filter(|s| s.path.starts_with("sharing."))
        .map(|s| (s.path, s.scope))
        .collect();
    assert_eq!(listed, [("sharing.accounts", ApplyScope::Live)]);
}

// ---- accounts ----

#[cfg(unix)]
mod lookup {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::TempDir;
    use crabitty_config::sharing::{Lookup, ShareRole, SharedAccount, resolve_list};

    const PASSWD: &str = "\
root:x:0:0::/root:/bin/sh
alex:x:1000:1000:Alex:/home/alex:/bin/sh
dana:x:1001:1001::/home/dana:/bin/sh
toor:x:0:0::/root:/bin/sh
bad name:x:1005:1005::/home/bad:/bin/sh
";

    /// A program that answers as `getent passwd -- NAME` does for a
    /// directory of its own: it writes its arguments next to itself, fails
    /// when it was not given exactly those three, and fails when it was
    /// handed any of the caller's environment.
    const STAND_IN: &str = r#"#!/bin/sh
here="${0%/*}"
echo "$#:$1:$2:$3" >> "$here/args"
[ -z "${CARGO_MANIFEST_DIR+x}" ] || exit 9
[ -z "${HOME+x}" ] || exit 9
if [ "$#" = 4 ] && [ "$1" = show-user ] && [ "$3" = --property=Linger ] && [ "$4" = --value ]; then
  case "$2" in
    1000) echo yes; exit 0 ;;
    1001) echo no; exit 0 ;;
    1002) echo maybe; exit 0 ;;
    1004) while :; do :; done ;;
    *) exit 1 ;;
  esac
fi
[ "$#" = 3 ] && [ "$1" = passwd ] && [ "$2" = -- ] || exit 1
case "$3" in
  kim) echo "kim:*:2001:2001:Kim:/home/kim:/bin/sh"; exit 0 ;;
  twice) echo "twice:*:2002:2002::/h:/bin/sh"; echo "twice:*:2003:2003::/h:/bin/sh"; exit 0 ;;
  noisy) echo "not a passwd line"; exit 0 ;;
  other) echo "someone:*:2004:2004::/h:/bin/sh"; exit 0 ;;
  admin) echo "admin:*:0:0::/root:/bin/sh"; exit 0 ;;
  stuck) while :; do :; done ;;
  broken) exit 3 ;;
  *) exit 2 ;;
esac
"#;

    fn stand_in(dir: &Path) -> PathBuf {
        let path = dir.join("getent");
        std::fs::write(&path, STAND_IN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn asked(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    // One test, so that only one thread of this program starts the
    // stand-in it has just written.
    #[test]
    fn a_name_becomes_a_uid() {
        let dir = TempDir::new("sharing-lookup");
        let passwd = dir.join("passwd");
        std::fs::write(&passwd, PASSWD).unwrap();
        let getent = stand_in(dir.path());
        let lookup = Lookup {
            passwd: passwd.clone(),
            getent: vec![dir.join("missing"), getent.clone()],
            loginctl: vec![dir.join("missing"), getent.clone()],
            deadline: Duration::from_secs(20),
        };
        // The stand-in's environment check means something only when this
        // test has an environment to hand on.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());

        // `#N` is the number; nothing is read or run for it.
        assert_eq!(lookup.resolve("#1001").unwrap(), Some(1001));
        assert_eq!(lookup.resolve("#77777").unwrap(), Some(77777));
        assert_eq!(lookup.resolve("#0").unwrap(), Some(0));
        // The passwd file answers first.
        assert_eq!(lookup.resolve("dana").unwrap(), Some(1001));
        assert_eq!(lookup.resolve("alex").unwrap(), Some(1000));
        assert_eq!(lookup.resolve("toor").unwrap(), Some(0));
        assert!(asked(dir.path()).is_empty(), "{:?}", asked(dir.path()));

        // A name of the wrong form is refused before anything is run: it is
        // never an argument.
        for bad in [
            "1001", "0", "-dana", "--help", "da na", "bad name", "dana\n", "$(id)", "", "#01", "#x",
        ] {
            let e = lookup.resolve(bad).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(asked(dir.path()).is_empty(), "{:?}", asked(dir.path()));

        // Not in the file: the other sources are asked, with exactly the
        // name after `--`.
        assert_eq!(lookup.resolve("kim").unwrap(), Some(2001));
        assert_eq!(asked(dir.path()), ["3:passwd:--:kim"]);
        assert_eq!(lookup.resolve("nobody-here").unwrap(), None);
        assert_eq!(lookup.resolve("twice").unwrap(), Some(2002));
        assert_eq!(lookup.resolve("noisy").unwrap(), None);
        // Only a line for the name asked for counts.
        assert_eq!(lookup.resolve("other").unwrap(), None);
        assert_eq!(lookup.resolve("admin").unwrap(), Some(0));
        // A lookup that ran and did not answer is an error, not "no such
        // account".
        let e = lookup.resolve("broken").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Other);
        let quick = Lookup {
            deadline: Duration::from_millis(300),
            ..lookup.clone()
        };
        let started = Instant::now();
        let e = quick.resolve("stuck").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(15));

        // No such program: only the file counts.
        let file_only = Lookup {
            getent: vec![dir.join("missing"), PathBuf::from("getent")],
            ..lookup.clone()
        };
        assert_eq!(file_only.resolve("dana").unwrap(), Some(1001));
        assert_eq!(file_only.resolve("kim").unwrap(), None);
        // No passwd file: the program is still asked.
        let program_only = Lookup {
            passwd: dir.join("no-passwd"),
            ..lookup.clone()
        };
        assert_eq!(program_only.resolve("kim").unwrap(), Some(2001));
        assert_eq!(program_only.resolve("dana").unwrap(), None);

        // The owner's own name comes from the file, and only a name that
        // could be listed.
        assert_eq!(lookup.name_of(1000).as_deref(), Some("alex"));
        assert_eq!(lookup.name_of(0).as_deref(), Some("root"));
        assert_eq!(lookup.name_of(1005), None);
        assert_eq!(lookup.name_of(4242), None);
        assert_eq!(program_only.name_of(1000), None);

        // A list through the lookup.
        let entry = |user: &str| SharedAccount {
            user: user.into(),
            role: ShareRole::ReadOnly,
            sessions: None,
        };
        let list = [
            entry("dana"),
            entry("kim"),
            entry("gone"),
            entry("#1001"),
            entry("alex"),
            entry("admin"),
            entry("broken"),
        ];
        let got = resolve_list(&list, 1000, &mut |user| lookup.resolve(user));
        let states: Vec<_> = got.iter().map(|a| (a.uid, a.state.as_str())).collect();
        assert_eq!(
            states,
            [
                (Some(1001), "active"),
                (Some(2001), "active"),
                (None, "no-such-account"),
                (Some(1001), "duplicate"),
                (Some(1000), "own-account"),
                (Some(0), "root"),
                (None, "lookup-failed"),
            ]
        );

        // Lingering: the same stand-in answers as `loginctl show-user UID
        // --property=Linger --value` does.
        assert_eq!(lookup.lingering(1000), Some(true));
        assert_eq!(lookup.lingering(1001), Some(false));
        assert_eq!(lookup.lingering(1002), None, "an answer that is no word");
        assert_eq!(lookup.lingering(1003), None, "a failure");
        assert_eq!(quick.lingering(1004), None, "no answer in time");
        let no_loginctl = Lookup {
            loginctl: vec![dir.join("missing"), PathBuf::from("loginctl")],
            ..lookup.clone()
        };
        assert_eq!(no_loginctl.lingering(1000), None, "no such program");
        assert!(asked(dir.path()).contains(&"4:show-user:1000:--property=Linger".to_owned()));
    }

    #[test]
    fn this_machine_is_only_asked_for_what_it_cannot_get_wrong() {
        // `#N` reads nothing. Nothing else of the real machine's accounts
        // is asserted here.
        assert_eq!(
            crabitty_config::sharing::resolve_account("#1234").unwrap(),
            Some(1234)
        );
        assert!(crabitty_config::sharing::resolve_account("12 34").is_err());
        let system = Lookup::system();
        assert_eq!(system.passwd, Path::new("/etc/passwd"));
        // macOS has no `getent`; its `id` asks Directory Services.
        if cfg!(target_os = "macos") {
            assert_eq!(system.getent, [Path::new("/usr/bin/id")]);
        } else {
            assert_eq!(
                system.getent,
                [Path::new("/usr/bin/getent"), Path::new("/bin/getent")]
            );
        }
        assert_eq!(
            system.loginctl,
            [Path::new("/usr/bin/loginctl"), Path::new("/bin/loginctl")]
        );
        assert_eq!(system.deadline, Duration::from_secs(2));
    }
}

/// The `id` lookup (macOS's, which has no `getent` and keeps its ordinary
/// accounts out of `/etc/passwd`), against the system's own `id`: no
/// passwd file, so every answer comes from `id`.
#[cfg(unix)]
#[test]
fn the_id_program_looks_names_up_where_there_is_no_getent() {
    use std::path::PathBuf;
    use std::time::Duration;

    use crabitty_config::sharing::Lookup;

    let id = PathBuf::from("/usr/bin/id");
    if !id.is_file() {
        eprintln!("skipped: no /usr/bin/id");
        return;
    }
    let dir = TempDir::new("sharing-id");
    let lookup = Lookup {
        passwd: dir.join("no-passwd"),
        getent: vec![dir.join("missing"), id],
        loginctl: Vec::new(),
        deadline: Duration::from_secs(20),
    };
    assert_eq!(lookup.resolve("root").unwrap(), Some(0));
    assert_eq!(
        lookup.resolve("no-such-account-of-this-test").unwrap(),
        None
    );
    // macOS's `id` takes a number for the account too; the name comes back.
    if cfg!(target_os = "macos") {
        assert_eq!(lookup.name_of(0).as_deref(), Some("root"));
        assert_eq!(lookup.name_of(u32::MAX - 7), None);
    }
    // This machine's lookup: on macOS through `id`.
    let system = Lookup::system();
    assert_eq!(
        system
            .getent
            .first()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str()),
        Some(if cfg!(target_os = "macos") {
            "id"
        } else {
            "getent"
        })
    );
}
