//! Hot reload of themes (daily-driver spec section 9.6): the watcher also
//! watches `<config dir>/themes/`; editing the active theme reloads, an
//! invalid theme file is rejected (the previous colours stay), and a
//! change of the system appearance reloads like a file change.

mod common;

use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use common::TempDir;
use hermitty_config::{ColorValue, Config, ReloadEvent, Severity, Sources, Watcher, load};

const WAIT: Duration = Duration::from_secs(15);
const QUIET: Duration = Duration::from_millis(1500);

fn kelp(bg: &str) -> String {
    format!("name = \"kelp\"\nvariant = \"dark\"\n[colors]\nbackground = \"{bg}\"\n")
}

struct Rig {
    dir: TempDir,
    watcher: Watcher,
    rx: Receiver<ReloadEvent>,
}

impl Rig {
    fn new(tag: &str, config: &str, theme_dir: bool) -> Self {
        let dir = TempDir::new(tag);
        std::fs::write(dir.join("config.toml"), config).unwrap();
        if theme_dir {
            std::fs::create_dir_all(dir.join("themes")).unwrap();
            std::fs::write(dir.join("themes/kelp.toml"), kelp("#101112")).unwrap();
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
        std::thread::sleep(Duration::from_millis(200));
        Self { dir, watcher, rx }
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

#[test]
fn editing_the_active_theme_reloads() {
    let rig = Rig::new("theme-edit", "theme = \"kelp\"\n", true);
    std::fs::write(rig.dir.join("themes/kelp.toml"), kelp("#202122")).unwrap();
    let c = rig.next_applied();
    assert_eq!(c.colors.background, ColorValue::new(0x20, 0x21, 0x22));

    // Invalid: rejected with the theme file's position; nothing applied.
    std::fs::write(
        rig.dir.join("themes/kelp.toml"),
        "name = \"kelp\"\nvariant = 3\n",
    )
    .unwrap();
    match rig.next() {
        ReloadEvent::Rejected { diagnostics } => {
            let e = &diagnostics[0];
            assert_eq!(e.severity, Severity::Error);
            assert_eq!(e.line, 2, "{e}");
            assert!(e.file.as_ref().unwrap().ends_with("themes/kelp.toml"));
        }
        other => panic!("{other:#?}"),
    }
    // Fixed again: applied.
    std::fs::write(rig.dir.join("themes/kelp.toml"), kelp("#303132")).unwrap();
    assert_eq!(
        rig.next_applied().colors.background,
        ColorValue::new(0x30, 0x31, 0x32)
    );
    rig.assert_quiet();
}

#[test]
fn switching_the_theme_key_reloads() {
    let rig = Rig::new("theme-key", "", true);
    std::fs::write(rig.dir.join("config.toml"), "theme = \"kelp\"\n").unwrap();
    assert_eq!(
        rig.next_applied().colors.background,
        ColorValue::new(0x10, 0x11, 0x12)
    );
}

#[test]
fn theme_directory_created_after_start_is_watched() {
    let rig = Rig::new("theme-late", "theme = \"kelp\"\n", false);
    std::fs::create_dir_all(rig.dir.join("themes")).unwrap();
    std::fs::write(rig.dir.join("themes/kelp.toml"), kelp("#404142")).unwrap();
    // One or more events while the directory appears; the last one applies
    // the theme.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let c = rig.next_applied();
        if c.colors.background == ColorValue::new(0x40, 0x41, 0x42) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never applied");
    }
    // Later edits are seen too.
    std::fs::write(rig.dir.join("themes/kelp.toml"), kelp("#505152")).unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let c = rig.next_applied();
        if c.colors.background == ColorValue::new(0x50, 0x51, 0x52) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never applied");
    }
}

#[test]
fn other_files_in_the_theme_directory_do_not_reload() {
    let rig = Rig::new("theme-noise", "theme = \"kelp\"\n", true);
    std::fs::write(rig.dir.join("themes/notes.txt"), "x").unwrap();
    std::fs::write(rig.dir.join("themes/.kelp.toml.swp"), "x").unwrap();
    rig.assert_quiet();
}

#[test]
fn appearance_change_reloads() {
    let rig = Rig::new(
        "theme-appearance",
        "theme = { dark = \"abyssal\", light = \"sand-dollar\" }\n",
        false,
    );
    rig.watcher.set_prefers_dark(Some(false));
    assert_eq!(
        rig.next_applied().colors.background,
        ColorValue::new(0xf6, 0xf2, 0xe8)
    );
    rig.watcher.set_prefers_dark(Some(false));
    rig.assert_quiet();
    rig.watcher.set_prefers_dark(Some(true));
    assert_eq!(
        rig.next_applied().colors.background,
        ColorValue::new(0, 0, 0)
    );
}
