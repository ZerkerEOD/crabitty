//! The hot-reload watcher on a real directory (renderer spec section 11.4).
//! Timeouts are generous for slow CI runners; the debounce is 100 ms.

mod common;

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use common::TempDir;
use crabitty_config::model::WindowStyle;
use crabitty_config::{ApplyScope, Config, ReloadEvent, Severity, Sources, Watcher, load};

const WAIT: Duration = Duration::from_secs(15);
/// How long "nothing else happens" is watched for.
const QUIET: Duration = Duration::from_millis(1500);

struct Rig {
    dir: TempDir,
    _watcher: Watcher,
    rx: Receiver<ReloadEvent>,
}

impl Rig {
    fn new(tag: &str, initial: Option<&str>) -> Self {
        let dir = TempDir::new(tag);
        if let Some(text) = initial {
            std::fs::write(dir.join("config.toml"), text).unwrap();
        }
        let sources = Sources {
            system: None,
            user: Some(dir.join("config.toml")),
            overrides: Vec::new(),
            prefers_dark: None,
        };
        let current = load(&sources).unwrap().config;
        let (tx, rx) = channel();
        let watcher = Watcher::spawn(
            sources,
            current,
            Box::new(move |e| {
                let _ = tx.send(e);
            }),
        )
        .expect("watcher starts");
        // Give backends that arm asynchronously (ReadDirectoryChangesW) a
        // moment before the first write.
        std::thread::sleep(Duration::from_millis(200));
        Self {
            dir,
            _watcher: watcher,
            rx,
        }
    }

    fn file(&self) -> std::path::PathBuf {
        self.dir.join("config.toml")
    }

    fn next(&self) -> ReloadEvent {
        self.rx.recv_timeout(WAIT).expect("a reload event")
    }

    fn next_applied(&self) -> Config {
        match self.next() {
            ReloadEvent::Applied { config, .. } => *config,
            other => panic!("expected Applied, got {other:#?}"),
        }
    }

    fn assert_quiet(&self) {
        match self.rx.recv_timeout(QUIET) {
            Err(RecvTimeoutError::Timeout) => {}
            other => panic!("unexpected event {other:#?}"),
        }
    }
}

fn atomic_write(path: &Path, text: &str) {
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

#[test]
fn write_in_place_reloads() {
    let rig = Rig::new("in-place", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 14\n").unwrap();
    let ev = rig.next();
    let ReloadEvent::Applied {
        config, changes, ..
    } = ev
    else {
        panic!("{ev:#?}")
    };
    assert_eq!(config.font.size, 14.0);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "font.size");
    rig.assert_quiet();
}

#[test]
fn window_style_reloads_as_a_live_change() {
    let rig = Rig::new("style", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 12\nwindow.style = \"glass\"\n").unwrap();
    let ev = rig.next();
    let ReloadEvent::Applied {
        config, changes, ..
    } = ev
    else {
        panic!("{ev:#?}")
    };
    assert_eq!(config.window.style, WindowStyle::Glass);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "window.style");
    assert_eq!(changes[0].scope, ApplyScope::Live);
    // And back to the default by removing the key.
    std::fs::write(rig.file(), "font.size = 12\n").unwrap();
    assert_eq!(rig.next_applied().window.style, WindowStyle::Solid);
    rig.assert_quiet();
}

#[test]
fn window_toasts_reloads_as_a_live_change() {
    let rig = Rig::new("toasts", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 12\nwindow.toasts = false\n").unwrap();
    let ev = rig.next();
    let ReloadEvent::Applied {
        config, changes, ..
    } = ev
    else {
        panic!("{ev:#?}")
    };
    assert!(!config.window.toasts);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "window.toasts");
    assert_eq!(changes[0].scope, ApplyScope::Live);
    // And back to the default by removing the key.
    std::fs::write(rig.file(), "font.size = 12\n").unwrap();
    assert!(rig.next_applied().window.toasts);
    rig.assert_quiet();
}

#[test]
fn minimum_contrast_reloads_as_a_live_change() {
    let rig = Rig::new("contrast", Some("font.size = 12\n"));
    std::fs::write(
        rig.file(),
        "font.size = 12\ncolors.minimum_contrast = 1\n",
    )
    .unwrap();
    let ev = rig.next();
    let ReloadEvent::Applied {
        config, changes, ..
    } = ev
    else {
        panic!("{ev:#?}")
    };
    assert_eq!(config.colors.minimum_contrast, 1.0);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "colors.minimum_contrast");
    assert_eq!(changes[0].scope, ApplyScope::Live);
    // And back to the default by removing the key.
    std::fs::write(rig.file(), "font.size = 12\n").unwrap();
    assert_eq!(rig.next_applied().colors.minimum_contrast, 3.0);
    rig.assert_quiet();
}

#[test]
fn atomic_rename_save_reloads_and_keeps_working() {
    let rig = Rig::new("rename", Some("font.size = 12\n"));
    atomic_write(&rig.file(), "font.size = 15\n");
    assert_eq!(rig.next_applied().font.size, 15.0);
    // The watch survives the replaced inode.
    atomic_write(&rig.file(), "font.size = 16\n");
    assert_eq!(rig.next_applied().font.size, 16.0);
    rig.assert_quiet();
}

#[test]
fn delete_then_recreate() {
    let rig = Rig::new("delete", Some("font.size = 12\n"));
    std::fs::remove_file(rig.file()).unwrap();
    assert_eq!(
        rig.next_applied(),
        Config::default(),
        "a missing file means defaults"
    );
    std::fs::write(rig.file(), "font.size = 17\n").unwrap();
    assert_eq!(rig.next_applied().font.size, 17.0);
}

/// `local.toml` next to the user file is a layer of its own (Phase 6,
/// supporter-services spec 11.5): saving it reloads, and it wins over the
/// user file.
#[test]
fn local_file_reloads_over_the_user_file() {
    let rig = Rig::new("local", Some("font.size = 12\n"));
    std::fs::write(rig.dir.join("local.toml"), "font.size = 18\n").unwrap();
    assert_eq!(rig.next_applied().font.size, 18.0);
    atomic_write(&rig.dir.join("local.toml"), "window.padding = 3\n");
    let c = rig.next_applied();
    assert_eq!((c.font.size, c.window.padding), (12.0, 3));
}

#[test]
fn file_created_after_start_is_seen() {
    let rig = Rig::new("create", None);
    std::fs::write(rig.file(), "window.padding = 9\n").unwrap();
    assert_eq!(rig.next_applied().window.padding, 9);
}

#[test]
fn burst_of_writes_is_debounced_into_one_reload() {
    let rig = Rig::new("burst", Some("font.size = 10\n"));
    for size in 11..=30 {
        std::fs::write(rig.file(), format!("font.size = {size}\n")).unwrap();
    }
    // A burst that fits in one debounce window gives one reload. On a slow
    // machine the writes can span more than one window, so earlier values
    // may be applied first; the last value always arrives, and nothing
    // follows it.
    let mut reloads = 0;
    loop {
        reloads += 1;
        if rig.next_applied().font.size == 30.0 {
            break;
        }
    }
    assert!(reloads <= 5, "{reloads} reloads for one burst");
    rig.assert_quiet();
}

#[test]
fn invalid_file_is_rejected_then_recovery_is_reported() {
    let rig = Rig::new("invalid", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 12\n[window\n").unwrap();
    match rig.next() {
        ReloadEvent::Rejected { diagnostics } => {
            assert_eq!(diagnostics[0].severity, Severity::Error);
            assert_eq!(diagnostics[0].line, 2, "{}", diagnostics[0]);
        }
        other => panic!("{other:#?}"),
    }
    // Back to the snapshot in force: nothing changed, but the banner must
    // clear, so an Applied with no changes is sent.
    std::fs::write(rig.file(), "font.size = 12\n").unwrap();
    match rig.next() {
        ReloadEvent::Applied {
            config, changes, ..
        } => {
            assert_eq!(config.font.size, 12.0);
            assert!(changes.is_empty());
        }
        other => panic!("{other:#?}"),
    }
}

#[test]
fn saving_without_changes_sends_nothing_and_other_files_are_ignored() {
    let rig = Rig::new("nochange", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 12\n# a comment\n").unwrap();
    std::fs::write(rig.dir.join("unrelated.txt"), "x").unwrap();
    std::fs::write(rig.dir.join(".config.toml.swp"), "x").unwrap();
    rig.assert_quiet();
}

#[test]
fn new_unknown_key_reports_its_warning() {
    let rig = Rig::new("warn", Some("font.size = 12\n"));
    std::fs::write(rig.file(), "font.size = 12\nfont.szie = 3\n").unwrap();
    match rig.next() {
        ReloadEvent::Applied {
            changes, warnings, ..
        } => {
            assert!(changes.is_empty());
            assert_eq!(warnings.len(), 1);
        }
        other => panic!("{other:#?}"),
    }
}

#[test]
fn dropping_the_watcher_stops_events() {
    let rig = Rig::new("drop", Some("font.size = 12\n"));
    let Rig { dir, _watcher, rx } = rig;
    drop(_watcher);
    std::fs::write(dir.join("config.toml"), "font.size = 13\n").unwrap();
    match rx.recv_timeout(QUIET) {
        Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => {}
        Ok(e) => panic!("event after drop: {e:#?}"),
    }
}

#[test]
fn config_directory_created_after_start_is_seen() {
    let dir = TempDir::new("mkdir");
    let user = dir.join("sub").join("config.toml");
    let sources = Sources {
        system: None,
        user: Some(user.clone()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let (tx, rx) = channel();
    let _watcher = Watcher::spawn(
        sources,
        Config::default(),
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(&user, "window.rows = 33\n").unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left).expect("a reload event") {
            ReloadEvent::Applied { config, .. } if config.window.rows == 33 => break,
            ReloadEvent::Applied { .. } => continue,
            other => panic!("{other:#?}"),
        }
    }
}
