//! The History screen of the in-terminal client, opened for real: the
//! session executable runs as the daemon in a private root and as the
//! client on a private pseudoterminal whose other end is an outer vt-core
//! engine; this computer's windows' log, written by the audit log's own
//! recorder into the root's data folder, is what the screen finds. The
//! prefix then `h` opens it, a query is typed, Enter opens the command's
//! play-by-play, Enter again its details, and the details are read off the
//! client's screen.
//!
//! Unix only, as the client's other pseudoterminal tests (the roots are
//! Unix environments and the outer terminal is a Unix pseudoterminal).
//! Never the person's own data folder, keyring or `~/.ssh`: every folder
//! is the root's, and the keychain is switched off for its processes.
#![cfg(unix)]

#[macro_use]
mod support;

use crabitty_vt_core::input::{Key, Modifiers, NamedKey};
use support::Root;

/// Writes one command (`line`, run in `cwd`, printing `output`) into the
/// data folder `data`, as a window writes its log, with the audit log's
/// own recorder.
fn write_window_log(data: &std::path::Path, line: &str, cwd: &str, output: &[u8]) {
    use crabitty_plugin_audit_log::chain::Signer;
    use crabitty_plugin_audit_log::clock::SystemClock;
    use crabitty_plugin_audit_log::folder;
    use crabitty_plugin_audit_log::keys::KeyState;
    use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
    use crabitty_plugin_audit_log::outstore::{self, OutStore};
    use crabitty_plugin_audit_log::record::{self, body2};
    use crabitty_plugin_audit_log::recorder::Recorder;
    use crabitty_plugin_audit_log::settings::Settings;
    use crabitty_plugin_audit_log::store::{DirStore, MemStore};
    use crabitty_plugin_rpc::capture::{
        CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData,
    };
    let run = "00000000000000dd";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::fs::create_dir_all(data).unwrap();
    let opened = folder::open(data, run, now).unwrap();
    let signer = Signer::from_seed(&[9; 32]);
    let cfg = LogConfig {
        version: record::V2,
        ..LogConfig::default()
    };
    let (log, recovery) = AuditLog::open_with(
        Box::new(opened.store),
        Box::new(SystemClock::default()),
        cfg,
        Some(signer.clone()),
        &opened.link,
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(MemStore::new()),
        Box::new(SystemClock::default()),
        Settings::default(),
    );
    r.set_identity(body2::Identity {
        run: run.into(),
        host_kind: "gui".into(),
        instance: opened.instance.as_str().into(),
        ..Default::default()
    });
    r.start("1.6.0", &recovery, &KeyState::Loaded(signer));
    let out_dir = data.join(outstore::folder_for(&opened.chain));
    let id = r.log.chain_id().unwrap().to_owned();
    let out = OutStore::open(
        Box::new(DirStore::new(&out_dir).unwrap()),
        Box::new(DirStore::new(out_dir.join(outstore::SPOOL)).unwrap()),
        &id,
    )
    .unwrap();
    r.attach_output(out, None, Some("test".into()));
    r.set_capture_active(true);
    let batch = vec![
        CaptureEvent::Begin(Box::new(CommandBegin {
            capture: 1,
            run: run.into(),
            pane: 2,
            tab: 1,
            window: 1,
            cmd: 1,
            command: Some(line.into()),
            cwd: Some(cwd.into()),
            started: now,
            cols: 80,
            rows: 24,
            ..CommandBegin::default()
        })),
        CaptureEvent::Data(OutputData {
            capture: 1,
            pane: 2,
            ms: 1,
            bytes: output.to_vec(),
        }),
        CaptureEvent::End(CommandEnd {
            capture: 1,
            pane: 2,
            state: EndState::Finished,
            exit: Some(0),
            finished: now + 5,
            total_bytes: output.len() as u64,
            typed_by: vec![],
        }),
    ];
    let _ = r.on_capture(&batch);
    r.end("1.6.0", false).unwrap();
    drop(opened.lock);
}

#[test]
fn the_history_screen_opens_searches_and_shows_a_commands_details() {
    // Broken, the prefix then `h` would not open the screen in the real
    // client, typing would not search this computer's windows' log, Enter
    // would not open the command's play-by-play or its details, or the
    // screen would not let the client leave as it came.
    needs_tools!();
    let mut root = Root::new("");
    let data_root = root.dir.join("data").join(crabitty_brand::DIR_NAME);
    let window = crabitty_history::offline::Instance::Window.folder(&data_root);
    write_window_log(
        &window,
        "echo screen-marker-cmd",
        "/srv/screen-folder",
        b"screen-marker-output\r\n",
    );
    root.start_daemon();
    let a = root.client(&["new", "-s", "work"], 100, 30);
    a.attached("work");
    a.prefix('h');
    a.shows("History");
    a.shows("Windows on this computer");
    for c in "screen-marker".chars() {
        a.key(Key::Char(c), Modifiers::NONE, &c.to_string());
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    a.shows("echo screen-marker-cmd");
    // The first hit says what is searched; the command is the next one.
    a.key(Key::Named(NamedKey::Down), Modifiers::NONE, "");
    std::thread::sleep(std::time::Duration::from_millis(100));
    a.key(Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    // The screen's first line is the way back now, not the query.
    a.wait("the command's play-by-play", |t| {
        let rows = support::rows(t);
        rows.iter()
            .any(|r| r.contains("History \u{b7} Search \u{203a}"))
            && rows.iter().any(|r| r.contains("echo screen-marker-cmd"))
    });
    a.key(Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    a.shows("\u{203a} Details");
    a.shows("/srv/screen-folder");
    // The prefix then `h` closes it; the client detaches as always.
    a.prefix('h');
    a.wait("the screen closed", |t| {
        !support::rows(t)
            .iter()
            .any(|r| r.contains("\u{203a} Details"))
    });
    a.prefix('d');
    assert_eq!(a.restored(), 0);
}
