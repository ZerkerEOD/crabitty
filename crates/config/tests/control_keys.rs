//! The keys for programs that control a session: `[sessiond.control]` and
//! the two limits `sessiond.limits.control_per_session` and
//! `sessiond.limits.control`. Values, defaults, bounds, writing, and that
//! they stay on this machine.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError, Value};
use crabitty_config::model::{ControlRight, SessiondControl};
use crabitty_config::placement::{is_host_only, is_synced};
use crabitty_config::{
    ApplyScope, Config, Diagnostic, Layer, SETTINGS, Section, Severity, decode_snapshot, diff,
    encode_snapshot, parse_str, validate,
};

const RIGHTS: &str = "sessiond.control.default_rights";

fn config(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{text}: {:#?}", r.diagnostics))
        .config
}

/// The only error of `text`.
fn error_of(text: &str) -> Diagnostic {
    let r = parse_str(text, Layer::User).expect_err(text);
    let mut errors: Vec<_> = r
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{text}: {errors:#?}");
    errors.remove(0)
}

/// The line and column of the only error of `text`.
fn error_at(text: &str) -> (u32, u32) {
    let e = error_of(text);
    (e.line, e.column)
}

fn list(names: &[&str]) -> Value {
    Value::Array(names.iter().map(|n| Value::from(*n)).collect())
}

#[test]
fn the_defaults_allow_reading_and_typing() {
    let c = Config::default();
    assert_eq!(c.sessiond.limits.control_per_session, 8);
    assert_eq!(c.sessiond.limits.control, 16);
    assert!(c.sessiond.control.enabled);
    assert_eq!(
        c.sessiond.control.default_rights,
        [
            ControlRight::ReadScreen,
            ControlRight::ReadHistory,
            ControlRight::Write
        ]
    );
    assert!(!c.sessiond.control.log_text);
    assert_eq!(config(""), c);
    assert_eq!(config("[sessiond.control]\n"), c);
    assert_eq!(config("[sessiond.limits]\n"), c);
    // Spelled out, the defaults are the defaults.
    assert_eq!(
        config(
            "[sessiond.limits]\ncontrol_per_session = 8\ncontrol = 16\n\
             [sessiond.control]\nenabled = true\n\
             default_rights = [\"read_screen\", \"read_history\", \"write\"]\n\
             log_text = false\n"
        ),
        c
    );
}

#[test]
fn every_key_loads() {
    for n in [1, 8, 32] {
        let c = config(&format!("[sessiond.limits]\ncontrol_per_session = {n}\n"));
        assert_eq!(c.sessiond.limits.control_per_session, n);
        // Nothing else follows it.
        let mut only = Config::default();
        only.sessiond.limits.control_per_session = n;
        assert_eq!(c, only, "{n}");
    }
    for n in [1, 16, 64] {
        let c = config(&format!("[sessiond.limits]\ncontrol = {n}\n"));
        assert_eq!(c.sessiond.limits.control, n);
        let mut only = Config::default();
        only.sessiond.limits.control = n;
        assert_eq!(c, only, "{n}");
    }
    for on in [true, false] {
        let c = config(&format!("[sessiond.control]\nenabled = {on}\n"));
        assert_eq!(c.sessiond.control.enabled, on);
        let c = config(&format!("sessiond.control.log_text = {on}\n"));
        assert_eq!(c.sessiond.control.log_text, on);
    }
    for (text, want) in [
        ("\"read_screen\"", vec![ControlRight::ReadScreen]),
        ("\"read_history\"", vec![ControlRight::ReadHistory]),
        ("\"write\"", vec![ControlRight::Write]),
        // The order written is the order kept.
        (
            "\"write\", \"read_screen\"",
            vec![ControlRight::Write, ControlRight::ReadScreen],
        ),
        (
            "\"read_history\", \"write\", \"read_screen\"",
            vec![
                ControlRight::ReadHistory,
                ControlRight::Write,
                ControlRight::ReadScreen,
            ],
        ),
    ] {
        let c = config(&format!("[sessiond.control]\ndefault_rights = [{text}]\n"));
        assert_eq!(c.sessiond.control.default_rights, want, "{text}");
    }
}

#[test]
fn an_empty_list_loads_and_allows_nothing() {
    let c = config("[sessiond.control]\ndefault_rights = []\n");
    assert!(c.sessiond.control.default_rights.is_empty());
    assert_eq!(validate(&c), Ok(()));
    // The rest of the table keeps its defaults.
    assert!(c.sessiond.control.enabled);
    assert!(!c.sessiond.control.log_text);
}

#[test]
fn a_limit_out_of_range_is_refused_with_the_range() {
    for bad in ["0", "33", "-1", "\"8\"", "1.5", "true"] {
        assert_eq!(
            error_at(&format!("[sessiond.limits]\ncontrol_per_session = {bad}\n")),
            (2, 23),
            "{bad}"
        );
    }
    for bad in ["0", "65", "-1", "\"16\"", "1.5", "true"] {
        assert_eq!(
            error_at(&format!("[sessiond.limits]\ncontrol = {bad}\n")),
            (2, 11),
            "{bad}"
        );
    }
    let e = error_of("[sessiond.limits]\ncontrol_per_session = 33\n");
    assert!(
        e.message
            .starts_with("`sessiond.limits.control_per_session` must be between 1 and 32"),
        "{}",
        e.message
    );
    let e = error_of("[sessiond.limits]\ncontrol = 0\n");
    assert!(
        e.message
            .starts_with("`sessiond.limits.control` must be between 1 and 64"),
        "{}",
        e.message
    );
    // A decoded configuration is checked against the same ranges.
    for n in [0, 33, u32::MAX] {
        let mut c = Config::default();
        c.sessiond.limits.control_per_session = n;
        let e = validate(&c).expect_err("out of range");
        assert!(e.contains("between 1 and 32"), "{n}: {e}");
    }
    for n in [0, 65, u32::MAX] {
        let mut c = Config::default();
        c.sessiond.limits.control = n;
        let e = validate(&c).expect_err("out of range");
        assert!(e.contains("between 1 and 64"), "{n}: {e}");
    }
}

#[test]
fn a_switch_takes_true_or_false_only() {
    for bad in ["\"yes\"", "1", "[]"] {
        assert_eq!(
            error_at(&format!("[sessiond.control]\nenabled = {bad}\n")),
            (2, 11),
            "{bad}"
        );
        assert_eq!(
            error_at(&format!("[sessiond.control]\nlog_text = {bad}\n")),
            (2, 12),
            "{bad}"
        );
    }
}

#[test]
fn the_word_of_the_right_that_asked_a_person_is_refused_and_names_write() {
    // The entry is refused where it stands, and the message names the word
    // to use.
    let e = error_of("[sessiond.control]\ndefault_rights = [\"write_ask\"]\n");
    assert_eq!((e.line, e.column), (2, 19));
    assert!(e.message.contains(RIGHTS), "{}", e.message);
    assert!(e.message.contains("use \"write\""), "{}", e.message);
    // Any other unknown word names the three rights there are.
    let e = error_of("[sessiond.control]\ndefault_rights = [\"all\"]\n");
    for right in ["read_screen", "read_history", "write"] {
        assert!(e.message.contains(right), "{}", e.message);
    }
    for bad in ["\"\"", "\"Read_Screen\"", "\"all\"", "\"*\"", "1", "true"] {
        assert_eq!(
            error_at(&format!("[sessiond.control]\ndefault_rights = [{bad}]\n")),
            (2, 19),
            "{bad}"
        );
    }
    // A good entry before a bad one does not hide it.
    assert_eq!(
        error_at("[sessiond.control]\ndefault_rights = [\"read_screen\", \"write_ask\"]\n"),
        (2, 34)
    );
    // Not a list.
    for bad in ["\"read_screen\"", "true", "3", "{ read_screen = true }"] {
        assert_eq!(
            error_at(&format!("[sessiond.control]\ndefault_rights = {bad}\n")),
            (2, 18),
            "{bad}"
        );
    }
    assert_eq!(ControlRight::from_name("write_ask"), None);
    assert_eq!(ControlRight::from_name("write"), Some(ControlRight::Write));
    assert!(
        serde_json::from_value::<SessiondControl>(
            serde_json::json!({ "default_rights": ["write_ask"] })
        )
        .is_err()
    );
    // The old switch of "Allow for this session" is an unknown key: warned
    // about and ignored.
    let r = parse_str("sessiond.control.session_grant = true\n", Layer::User).unwrap();
    assert_eq!(r.config, Config::default());
    assert!(
        r.warnings
            .iter()
            .any(|d| d.severity == Severity::Warning && d.message.contains("session_grant")),
        "{:#?}",
        r.warnings
    );
}

#[test]
fn a_right_listed_twice_is_refused() {
    let e = error_of(
        "[sessiond.control]\ndefault_rights = [\"read_screen\", \"write\", \"read_screen\"]\n",
    );
    assert_eq!((e.line, e.column), (2, 18));
    assert_eq!(
        e.message,
        "`sessiond.control.default_rights`: \"read_screen\" is listed more than once"
    );
    assert_eq!(
        error_at("[sessiond.control]\ndefault_rights = [\"write\", \"write\"]\n"),
        (2, 18)
    );
    // More entries than there are rights.
    let e = error_of(
        "[sessiond.control]\n\
         default_rights = [\"read_screen\", \"read_history\", \"write\", \"write\"]\n",
    );
    assert_eq!((e.line, e.column), (2, 18));
    assert!(e.message.contains("at most 3"), "{}", e.message);
    // A decoded configuration is checked too.
    let mut c = Config::default();
    c.sessiond.control.default_rights = vec![ControlRight::ReadHistory, ControlRight::ReadHistory];
    let e = validate(&c).expect_err("listed twice");
    assert!(e.contains(RIGHTS), "{e}");
    assert!(e.contains("more than once"), "{e}");
    c.sessiond.control.default_rights = vec![ControlRight::ReadHistory; 4];
    assert!(validate(&c).is_err());
    assert_eq!(decode_snapshot(&encode_snapshot(2, &c), 2), None);
}

#[test]
fn an_unknown_key_of_the_table_is_a_warning_not_an_error() {
    let loaded = parse_str("[sessiond.control]\nrights = []\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert_eq!(loaded.config, Config::default());
    assert_eq!(loaded.warnings.len(), 1, "{:#?}", loaded.warnings);
    assert_eq!(loaded.warnings[0].severity, Severity::Warning);
    assert!(
        loaded.warnings[0]
            .message
            .contains("sessiond.control.rights"),
        "{}",
        loaded.warnings[0]
    );
}

#[test]
fn the_keys_round_trip_through_serde_and_the_snapshot() {
    let text = "[sessiond.limits]\ncontrol_per_session = 2\ncontrol = 3\n\
                [sessiond.control]\nenabled = false\n\
                default_rights = [\"write\", \"read_history\"]\nlog_text = true\n";
    let c = config(text);
    assert_eq!(c.sessiond.limits.control_per_session, 2);
    assert_eq!(c.sessiond.limits.control, 3);
    assert!(!c.sessiond.control.enabled);
    assert_eq!(
        c.sessiond.control.default_rights,
        [ControlRight::Write, ControlRight::ReadHistory]
    );
    assert!(c.sessiond.control.log_text);
    // The names on the wire are the names in the file.
    let json = serde_json::to_value(&c.sessiond.control).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "enabled": false,
            "default_rights": ["write", "read_history"],
            "log_text": true
        })
    );
    assert_eq!(
        serde_json::from_value::<SessiondControl>(json).unwrap(),
        c.sessiond.control
    );
    for right in ControlRight::ALL {
        assert_eq!(
            serde_json::to_value(right).unwrap(),
            serde_json::json!(right.as_str())
        );
        assert_eq!(ControlRight::from_name(right.as_str()), Some(right));
    }
    // The table the settings screen reads the values from.
    let table = edit::config_table(&c).expect("a table");
    assert_eq!(
        edit::lookup(&table, RIGHTS),
        Some(&list(&["write", "read_history"]))
    );
    assert_eq!(
        edit::lookup(&table, "sessiond.limits.control"),
        Some(&Value::Integer(3))
    );
    // Through the start-up snapshot, an empty list included.
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c.clone()));
    let mut none = c;
    none.sessiond.control.default_rights.clear();
    assert_eq!(decode_snapshot(&encode_snapshot(7, &none), 7), Some(none));
}

#[test]
fn the_keys_are_written_by_the_editor_and_refused_when_wrong() {
    const START: &str = "# mine\n[font]\nsize = 12.0 # keep\n";
    let dir = TempDir::new("control-keys");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[
            Edit::set("sessiond.limits.control_per_session", 32),
            Edit::set("sessiond.limits.control", 64),
            Edit::set("sessiond.control.enabled", false),
            Edit::set(RIGHTS, list(&["read_screen"])),
            Edit::set("sessiond.control.log_text", true),
        ],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    // What was in the file stays, the comment included.
    assert!(text.contains(START), "{text}");
    let c = config(&text);
    assert_eq!(c.sessiond.limits.control_per_session, 32);
    assert_eq!(c.sessiond.limits.control, 64);
    assert!(!c.sessiond.control.enabled);
    assert_eq!(
        c.sessiond.control.default_rights,
        [ControlRight::ReadScreen]
    );
    assert!(c.sessiond.control.log_text);
    // A second write replaces a value in place; an empty list is a value.
    let stamp = edit::write_user_file(&path, Some(stamp), &[Edit::set(RIGHTS, list(&[]))]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches("default_rights").count(), 1, "{text}");
    assert!(config(&text).sessiond.control.default_rights.is_empty());
    // A wrong value writes nothing.
    for edit in [
        Edit::set("sessiond.limits.control_per_session", 33),
        Edit::set("sessiond.limits.control", 0),
        Edit::set(RIGHTS, list(&["write_ask"])),
        Edit::set(RIGHTS, list(&["write", "write"])),
        Edit::set(RIGHTS, "read_screen"),
        Edit::set("sessiond.control.enabled", "yes"),
    ] {
        let r = edit::write_user_file(&path, Some(stamp), &[edit]);
        assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
    // Removing the keys brings the defaults back.
    let read = edit::read_config_file(&path).unwrap();
    edit::write_user_file(
        &path,
        read.stamp,
        &[
            Edit::unset("sessiond.limits.control_per_session"),
            Edit::unset("sessiond.limits.control"),
            Edit::unset("sessiond.control.enabled"),
            Edit::unset(RIGHTS),
            Edit::unset("sessiond.control.log_text"),
        ],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(START), "{text}");
    assert_eq!(config(&text).sessiond, Config::default().sessiond);
}

#[test]
fn the_limits_need_a_restart_and_the_rest_applies_at_once() {
    let listed: Vec<(&str, ApplyScope)> = SETTINGS
        .iter()
        .filter(|s| {
            s.path.starts_with("sessiond.control.") || s.path.starts_with("sessiond.limits.control")
        })
        .map(|s| (s.path, s.scope))
        .collect();
    assert_eq!(
        listed,
        [
            ("sessiond.limits.control_per_session", ApplyScope::Restart),
            ("sessiond.limits.control", ApplyScope::Restart),
            ("sessiond.control.enabled", ApplyScope::Live),
            (RIGHTS, ApplyScope::Live),
            ("sessiond.control.log_text", ApplyScope::Live),
        ]
    );
    // Each change is reported on its own, in the daemon's section.
    let mut changed = Config::default();
    changed.sessiond.control.default_rights.pop();
    let changes = diff(&Config::default(), &changed);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].path, RIGHTS);
    assert_eq!(changes[0].section, Section::Sessiond);
    assert_eq!(changes[0].scope, ApplyScope::Live);
    // The order of the list is part of its value.
    let mut reordered = Config::default();
    reordered.sessiond.control.default_rights.reverse();
    assert_eq!(diff(&Config::default(), &reordered).len(), 1);
}

#[test]
fn the_keys_never_leave_this_machine() {
    for key in [
        "sessiond.control",
        "sessiond.control.enabled",
        RIGHTS,
        "sessiond.control.log_text",
        "sessiond.limits.control_per_session",
        "sessiond.limits.control",
    ] {
        assert!(is_host_only(key), "{key}");
        assert!(!is_synced(key), "{key}");
    }
}
