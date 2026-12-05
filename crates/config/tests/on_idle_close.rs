//! `sessions.on_idle_close`: what closing a window does with a session the
//! window has only because new windows are kept running, when nothing runs
//! in it. Parsing, the default, a refused value, the scope, and the round
//! trips through the user file and the snapshot.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError};
use crabitty_config::model::{OnClose, OnIdleClose};
use crabitty_config::{
    ApplyScope, Config, Layer, SETTINGS, Section, decode_snapshot, diff, encode_snapshot, parse_str,
};

fn parsed(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config
}

/// Closing a session window asks unless an answer is kept, also when
/// nothing runs in it. Broken, this shows the old default, which ended an
/// idle kept session without a word, or a file without the key reading
/// as anything but "ask".
#[test]
fn the_default_asks() {
    assert_eq!(Config::default().sessions.on_idle_close, OnIdleClose::Ask);
    assert_eq!(parsed("").sessions.on_idle_close, OnIdleClose::Ask);
    assert_eq!(
        parsed("[sessions]\non_close = \"detach\"\n")
            .sessions
            .on_idle_close,
        OnIdleClose::Ask
    );
}

/// A file that says "end" keeps its meaning after the default changed.
/// Broken, this shows an existing choice lost.
#[test]
fn a_file_that_chose_end_keeps_it() {
    assert_eq!(
        parsed("[sessions]\non_idle_close = \"end\"\n")
            .sessions
            .on_idle_close,
        OnIdleClose::End
    );
}

#[test]
fn each_value_parses_and_changes_nothing_else() {
    for (text, want) in [
        ("end", OnIdleClose::End),
        ("keep", OnIdleClose::Keep),
        ("ask", OnIdleClose::Ask),
    ] {
        let table = parsed(&format!("[sessions]\non_idle_close = \"{text}\"\n"));
        assert_eq!(table.sessions.on_idle_close, want, "{text}");
        assert_eq!(table.sessions.on_close, OnClose::Ask, "{text}");
        let dotted = parsed(&format!("sessions.on_idle_close = \"{text}\"\n"));
        assert_eq!(dotted, table, "{text}");
        let mut only = Config::default();
        only.sessions.on_idle_close = want;
        assert_eq!(table, only, "{text}");
    }
}

#[test]
fn a_value_that_is_not_one_of_the_three_is_refused() {
    for text in [
        "[sessions]\non_idle_close = \"detach\"\n",
        "[sessions]\non_idle_close = \"End\"\n",
        "[sessions]\non_idle_close = false\n",
    ] {
        let r = parse_str(text, Layer::User);
        assert!(r.is_err(), "{text}");
    }
}

#[test]
fn it_is_a_live_setting_of_the_session_section() {
    let s = SETTINGS
        .iter()
        .find(|s| s.path == "sessions.on_idle_close")
        .expect("listed");
    assert_eq!(s.scope, ApplyScope::Live);
    let mut changed = Config::default();
    changed.sessions.on_idle_close = OnIdleClose::Keep;
    let changes = diff(&Config::default(), &changed);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].path, "sessions.on_idle_close");
    assert_eq!(changes[0].section, Section::Session);
    assert_eq!(changes[0].scope, ApplyScope::Live);
}

#[test]
fn it_round_trips_through_the_user_file_and_the_snapshot() {
    let dir = TempDir::new("on-idle-close");
    let path = dir.join("config.toml");
    std::fs::write(&path, "").unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[Edit::set("sessions.on_idle_close", "keep")],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(parsed(&text).sessions.on_idle_close, OnIdleClose::Keep);
    let r = edit::write_user_file(
        &path,
        Some(stamp),
        &[Edit::set("sessions.on_idle_close", "never")],
    );
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    for want in [OnIdleClose::End, OnIdleClose::Keep, OnIdleClose::Ask] {
        let mut c = Config::default();
        c.sessions.on_idle_close = want;
        let bytes = encode_snapshot(9, &c);
        assert_eq!(decode_snapshot(&bytes, 9), Some(c), "{want:?}");
    }
}
