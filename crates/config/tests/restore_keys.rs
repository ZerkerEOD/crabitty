//! The `[restore]` keys: values, defaults, bounds, writing, and that they
//! stay on this machine.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError};
use crabitty_config::model::{RestorePlacement, RestoreWhen};
use crabitty_config::placement::{is_host_only, is_synced};
use crabitty_config::{
    ApplyScope, Config, Layer, SETTINGS, decode_snapshot, encode_snapshot, parse_str,
};

fn config(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{text}: {:#?}", r.diagnostics))
        .config
}

/// The line and column of the only error of `text`.
fn error_at(text: &str) -> (u32, u32) {
    let r = parse_str(text, Layer::User).expect_err(text);
    let errors: Vec<_> = r
        .diagnostics
        .iter()
        .filter(|d| d.severity == crabitty_config::Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{text}: {:#?}", r.diagnostics);
    (errors[0].line, errors[0].column)
}

#[test]
fn defaults_are_restore_after_a_crash_ask_after_quit_full_and_sixteen() {
    let c = Config::default();
    assert_eq!(c.restore.after_crash, RestoreWhen::Restore);
    assert_eq!(c.restore.after_quit, RestoreWhen::Ask);
    assert_eq!(c.restore.placement, RestorePlacement::Full);
    assert_eq!(c.restore.max_windows, 16);
    assert_eq!(config(""), c);
    assert_eq!(config("[restore]\n"), c);
}

#[test]
fn every_value_parses() {
    for (text, want) in [
        ("restore", RestoreWhen::Restore),
        ("ask", RestoreWhen::Ask),
        ("off", RestoreWhen::Off),
    ] {
        let c = config(&format!("[restore]\nafter_crash = \"{text}\"\n"));
        assert_eq!(c.restore.after_crash, want, "{text}");
        assert_eq!(c.restore.after_quit, RestoreWhen::Ask, "{text}");
        let c = config(&format!("[restore]\nafter_quit = \"{text}\"\n"));
        assert_eq!(c.restore.after_quit, want, "{text}");
        assert_eq!(c.restore.after_crash, RestoreWhen::Restore, "{text}");
    }
    for (text, want) in [
        ("full", RestorePlacement::Full),
        ("state", RestorePlacement::State),
        ("off", RestorePlacement::Off),
    ] {
        let c = config(&format!("[restore]\nplacement = \"{text}\"\n"));
        assert_eq!(c.restore.placement, want, "{text}");
    }
    for n in [1, 16, 64] {
        let c = config(&format!("[restore]\nmax_windows = {n}\n"));
        assert_eq!(c.restore.max_windows, n);
    }
}

#[test]
fn bad_values_are_refused_where_they_stand() {
    for bad in ["\"yes\"", "\"Ask\"", "\"always\"", "true", "1", "\"\""] {
        assert_eq!(
            error_at(&format!("[restore]\nafter_crash = {bad}\n")),
            (2, 15),
            "{bad}"
        );
        assert_eq!(
            error_at(&format!("[restore]\nafter_quit = {bad}\n")),
            (2, 14),
            "{bad}"
        );
    }
    for bad in ["\"none\"", "\"FULL\"", "false", "0"] {
        assert_eq!(
            error_at(&format!("[restore]\nplacement = {bad}\n")),
            (2, 13),
            "{bad}"
        );
    }
    for bad in ["0", "65", "-1", "\"16\"", "1.5", "true"] {
        assert_eq!(
            error_at(&format!("[restore]\nmax_windows = {bad}\n")),
            (2, 15),
            "{bad}"
        );
    }
    for n in [0, 65, u32::MAX] {
        let mut c = Config::default();
        c.restore.max_windows = n;
        assert!(crabitty_config::validate(&c).is_err(), "{n}");
    }
}

#[test]
fn the_keys_round_trip_through_serde_and_the_snapshot() {
    let text = "[restore]\nafter_crash = \"ask\"\nafter_quit = \"restore\"\nplacement = \"state\"\nmax_windows = 3\n";
    let c = config(text);
    assert_eq!(c.restore.after_crash, RestoreWhen::Ask);
    assert_eq!(c.restore.after_quit, RestoreWhen::Restore);
    assert_eq!(c.restore.placement, RestorePlacement::State);
    assert_eq!(c.restore.max_windows, 3);
    // The names on the wire are the names in the file.
    let json = serde_json::to_value(&c.restore).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "after_crash": "ask",
            "after_quit": "restore",
            "placement": "state",
            "max_windows": 3,
            "persist_scrollback": false
        })
    );
    assert_eq!(
        serde_json::from_value::<crabitty_config::model::Restore>(json).unwrap(),
        c.restore
    );
    // Through the start-up snapshot.
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c));
}

#[test]
fn the_keys_are_written_by_the_editor_and_refused_out_of_range() {
    let dir = TempDir::new("restore-keys");
    let path = dir.join("config.toml");
    std::fs::write(&path, "# mine\n").unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[
            Edit::set("restore.after_crash", "off"),
            Edit::set("restore.after_quit", "restore"),
            Edit::set("restore.placement", "state"),
            Edit::set("restore.max_windows", 64),
        ],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let c = config(&text);
    assert_eq!(c.restore.after_crash, RestoreWhen::Off);
    assert_eq!(c.restore.after_quit, RestoreWhen::Restore);
    assert_eq!(c.restore.placement, RestorePlacement::State);
    assert_eq!(c.restore.max_windows, 64);
    for edit in [
        Edit::set("restore.max_windows", 65),
        Edit::set("restore.after_crash", "sometimes"),
        Edit::set("restore.after_quit", "always"),
    ] {
        let r = edit::write_user_file(&path, Some(stamp), &[edit]);
        assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
    // The key of the first round is gone.
    let r = edit::write_user_file(&path, Some(stamp), &[Edit::set("restore.windows", "off")]);
    assert!(matches!(r, Err(EditError::UnknownKey(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn the_keys_never_leave_this_machine() {
    for key in [
        "restore",
        "restore.after_crash",
        "restore.after_quit",
        "restore.placement",
        "restore.max_windows",
        "restore.persist_scrollback",
    ] {
        assert!(is_host_only(key), "{key}");
        assert!(!is_synced(key), "{key}");
    }
    let listed: Vec<&str> = SETTINGS
        .iter()
        .filter(|s| s.path.starts_with("restore."))
        .map(|s| s.path)
        .collect();
    assert_eq!(
        listed,
        [
            "restore.after_crash",
            "restore.after_quit",
            "restore.placement",
            "restore.max_windows",
            "restore.persist_scrollback"
        ]
    );
    assert!(
        SETTINGS
            .iter()
            .filter(|s| s.path.starts_with("restore."))
            .all(|s| s.scope == ApplyScope::Live)
    );
}

#[test]
fn kept_window_text_is_off_by_default_and_a_bool() {
    assert!(!Config::default().restore.persist_scrollback);
    assert!(
        config("[restore]\npersist_scrollback = true\n")
            .restore
            .persist_scrollback
    );
    for bad in ["1", "\"yes\"", "[true]"] {
        assert_eq!(
            error_at(&format!("[restore]\npersist_scrollback = {bad}\n")).0,
            2,
            "{bad}"
        );
    }
    let key = SETTINGS
        .iter()
        .find(|s| s.path == "restore.persist_scrollback")
        .expect("listed");
    assert_eq!(key.scope, ApplyScope::Live);
}

#[test]
fn the_key_of_the_first_round_is_unknown_and_its_warning_names_the_new_keys() {
    let r = parse_str("[restore]\nwindows = \"always\"\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert_eq!(r.config, Config::default());
    let warnings: Vec<&str> = r.warnings.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        warnings,
        [
            "unknown key `restore.windows` is ignored; it was replaced by \
             `restore.after_crash` and `restore.after_quit`"
        ]
    );
}
