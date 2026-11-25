//! `sessions.on_close`: what closing a window does with its programs.
//! Parsing, the default, a refused value, and the round trips through the
//! user file, the snapshot and a reload.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError};
use crabitty_config::model::OnClose;
use crabitty_config::{
    ApplyScope, Config, Layer, SETTINGS, Section, Severity, decode_snapshot, diff, encode_snapshot,
    parse_str,
};

fn parsed(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config
}

#[test]
fn the_default_asks() {
    assert_eq!(Config::default().sessions.on_close, OnClose::Ask);
    // A file that does not name the key, or names only other keys, asks.
    assert_eq!(parsed("").sessions.on_close, OnClose::Ask);
    assert_eq!(parsed("[sessions]\n").sessions.on_close, OnClose::Ask);
    assert_eq!(
        parsed("[session]\nreattach_banner = false\n")
            .sessions
            .on_close,
        OnClose::Ask
    );
}

#[test]
fn each_value_parses_in_both_spellings_of_the_table() {
    for (text, want) in [
        ("ask", OnClose::Ask),
        ("detach", OnClose::Detach),
        ("close", OnClose::Close),
    ] {
        let table = parsed(&format!("[sessions]\non_close = \"{text}\"\n"));
        assert_eq!(table.sessions.on_close, want, "{text}");
        let dotted = parsed(&format!("sessions.on_close = \"{text}\"\n"));
        assert_eq!(dotted, table, "{text}");
        // Nothing else follows it.
        let mut only = Config::default();
        only.sessions.on_close = want;
        assert_eq!(table, only, "{text}");
    }
}

#[test]
fn a_value_that_is_not_one_of_the_three_is_refused_where_it_stands() {
    for (text, line, column) in [
        ("[sessions]\non_close = \"never\"\n", 2, 12),
        ("[sessions]\non_close = \"Ask\"\n", 2, 12),
        ("[sessions]\non_close = true\n", 2, 12),
        ("sessions.on_close = 1\n", 1, 21),
    ] {
        let rejected = parse_str(text, Layer::User).expect_err(text);
        let errors: Vec<_> = rejected
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{text}: {:#?}", rejected.diagnostics);
        assert_eq!((errors[0].line, errors[0].column), (line, column), "{text}");
    }
    // The message of a wrong word names the three choices.
    let rejected = parse_str("[sessions]\non_close = \"never\"\n", Layer::User).unwrap_err();
    let message = &rejected.diagnostics[0].message;
    for choice in ["ask", "detach", "close"] {
        assert!(message.contains(choice), "{message}");
    }
}

#[test]
fn an_unknown_key_of_the_table_is_a_warning_not_an_error() {
    let loaded = parse_str("[sessions]\non_quit = \"ask\"\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert_eq!(loaded.config, Config::default());
    assert_eq!(loaded.warnings.len(), 1, "{:#?}", loaded.warnings);
    assert_eq!(loaded.warnings[0].severity, Severity::Warning);
    assert!(
        loaded.warnings[0].message.contains("sessions.on_quit"),
        "{}",
        loaded.warnings[0]
    );
}

#[test]
fn it_is_a_live_setting_of_the_session_section() {
    let s = SETTINGS
        .iter()
        .find(|s| s.path == "sessions.on_close")
        .expect("listed");
    assert_eq!(s.scope, ApplyScope::Live);
    let mut changed = Config::default();
    changed.sessions.on_close = OnClose::Close;
    let changes = diff(&Config::default(), &changed);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].path, "sessions.on_close");
    assert_eq!(changes[0].section, Section::Session);
    assert_eq!(changes[0].scope, ApplyScope::Live);
}

#[test]
fn it_round_trips_through_the_user_file() {
    const START: &str = "# mine\n[font]\nsize = 12.0 # keep\n";
    let dir = TempDir::new("on-close");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[Edit::set("sessions.on_close", "detach")],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(START), "{text}");
    assert!(
        text.contains("[sessions]\non_close = \"detach\"\n"),
        "{text}"
    );
    assert_eq!(parsed(&text).sessions.on_close, OnClose::Detach);
    // A second write replaces the value in place.
    let stamp = edit::write_user_file(
        &path,
        Some(stamp),
        &[Edit::set("sessions.on_close", "close")],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches("on_close").count(), 1, "{text}");
    assert_eq!(parsed(&text).sessions.on_close, OnClose::Close);
    // A value that is not one of the three writes nothing.
    let r = edit::write_user_file(
        &path,
        Some(stamp),
        &[Edit::set("sessions.on_close", "sometimes")],
    );
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    // Removing the key brings the default back.
    let read = edit::read_config_file(&path).unwrap();
    edit::write_user_file(&path, read.stamp, &[Edit::unset("sessions.on_close")]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(parsed(&text).sessions.on_close, OnClose::Ask);
}

#[test]
fn it_round_trips_through_the_snapshot_and_the_written_table() {
    for want in [OnClose::Ask, OnClose::Detach, OnClose::Close] {
        let mut c = Config::default();
        c.sessions.on_close = want;
        let bytes = encode_snapshot(9, &c);
        assert_eq!(decode_snapshot(&bytes, 9), Some(c.clone()), "{want:?}");
        // The table the settings screen reads the value from.
        let table = edit::config_table(&c).expect("a table");
        let text = match want {
            OnClose::Ask => "ask",
            OnClose::Detach => "detach",
            OnClose::Close => "close",
        };
        assert_eq!(
            edit::lookup(&table, "sessions.on_close"),
            Some(&edit::Value::from(text)),
            "{want:?}"
        );
    }
}
