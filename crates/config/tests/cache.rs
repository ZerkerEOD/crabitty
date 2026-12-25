//! The startup snapshot and its invalidation (renderer spec section 11.5).

mod common;

use std::time::{Duration, SystemTime};

use common::TempDir;
use crabitty_config::model::{TabBarMode, WindowStyle};
use crabitty_config::{
    Config, Layer, Sources, decode_snapshot, encode_snapshot, load, parse_str, validate,
};

fn sample() -> Config {
    parse_str(
        r##"
keybinds = { "ctrl+shift+c" = "copy" }
[font]
family = ["Iosevka"]
size = 13.5
[colors]
cursor = "#ff8800"
palette = ["#000000", "#ffffff"]
[shell]
program = "/bin/zsh"
env = { A = "1" }
"##,
        Layer::User,
    )
    .unwrap()
    .config
}

#[test]
fn snapshot_round_trips() {
    for config in [Config::default(), sample()] {
        let bytes = encode_snapshot(42, &config);
        assert_eq!(decode_snapshot(&bytes, 42), Some(config));
    }
}

#[test]
fn snapshot_with_another_fingerprint_is_ignored() {
    let bytes = encode_snapshot(42, &sample());
    assert_eq!(decode_snapshot(&bytes, 43), None);
}

#[test]
fn corrupt_snapshots_are_ignored_without_panicking() {
    let good = encode_snapshot(7, &sample());
    assert_eq!(decode_snapshot(&[], 7), None);
    assert_eq!(decode_snapshot(&good[..7], 7), None);
    for cut in 0..good.len() {
        assert_eq!(decode_snapshot(&good[..cut], 7), None, "cut at {cut}");
    }
    let mut extra = good.clone();
    extra.push(0);
    assert_eq!(decode_snapshot(&extra, 7), None, "trailing bytes");
    // Every single-byte change either is detected or still decodes to a
    // valid configuration.
    for i in 0..good.len() {
        for flip in [0x01u8, 0x80, 0xff] {
            let mut b = good.clone();
            b[i] ^= flip;
            if let Some(c) = decode_snapshot(&b, 7) {
                assert!(validate(&c).is_ok(), "byte {i} ^ {flip:#x}");
            }
        }
    }
}

/// A configuration that sets every Phase 5 table (remote-sessions spec 21).
fn phase5_sample() -> Config {
    parse_str(
        r##"
[colors]
letterbox = "#101010"
[profile.work]
persistent = true
monitor = { activity = true, silence = 300 }
[session]
lost_after = "20s"
[session.host."prod1"]
remote_command = "~/.local/bin/x"
read_only = true
[sessiond]
output_ring = "8MiB"
host_tags = ["prod", "eu"]
[sessiond.limits]
image_budget = "2GiB"
[client]
prefix = "ctrl+a"
prefix_keys = { "y" = "detach", "d" = "none" }
caps = { truecolor = false, osc52 = "auto" }
[notify]
long_command = "1500ms"
[[notify.rule]]
name = "away"
events = ["command.*"]
when.any = [{ session_focused = false }, { idle_minutes_gte = 10 }]
when.none = [{ time_window = { from = "22:00", to = "07:00", days = ["mon"] } }]
cooldown = "2m"
at = 1979-05-27T07:32:00Z
ratio = 0.25
[[notify.channel]]
name = "ops"
kind = "log"
options = { channel = "#ops" }
[relay]
url = "https://relay.example"
interval = "30s"
deadline = "90s"
[tmux]
adopt = ["*"]
"##,
        Layer::User,
    )
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    .config
}

#[test]
fn phase5_tables_round_trip_through_the_snapshot() {
    let c = phase5_sample();
    assert_eq!(c.notify.rule.entries().len(), 1);
    let bytes = encode_snapshot(9, &c);
    assert_eq!(decode_snapshot(&bytes, 9), Some(c));
}

/// The bytes a version 5 build wrote: magic, the header (snapshot version
/// 5, this schema and build, the fingerprint) and the version 5 body from
/// `tests/fixtures/snapshot-v5.bin`, which a build at `SNAPSHOT_VERSION`
/// 5 encoded from `tests/fixtures/snapshot-v5.toml`.
fn version5_snapshot(fingerprint: u64) -> Vec<u8> {
    let mut out = crabitty_config::SNAPSHOT_MAGIC.to_vec();
    let header = (
        5u32,
        crabitty_config::SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION").to_owned(),
        fingerprint,
    );
    out.extend(postcard::to_allocvec(&header).unwrap());
    out.extend_from_slice(include_bytes!("fixtures/snapshot-v5.bin"));
    out
}

#[test]
fn a_version_5_snapshot_loads_with_the_new_keys_at_their_defaults() {
    assert_eq!(crabitty_config::SNAPSHOT_VERSION, 30);
    let mut want = parse_str(include_str!("fixtures/snapshot-v5.toml"), Layer::User)
        .unwrap()
        .config;
    // The snapshot holds every resolved value, so it keeps the default of
    // the build that wrote it: focus did not follow the pointer then.
    want.splits.focus_follows_mouse = false;
    // The fixture is not trivial: it has profiles, a plugin table, colours.
    assert_eq!(want.profile.len(), 2);
    assert_eq!(want.plugin.len(), 1);
    let migrated = decode_snapshot(&version5_snapshot(11), 11).expect("migrated");
    assert_eq!(migrated, want);
    assert_eq!(migrated.session, Default::default());
    assert_eq!(migrated.colors.letterbox, None);
    assert!(!migrated.profile["work"].persistent);
    // `[tabs]` keeps what it had and gains `title` at its default.
    assert_eq!(migrated.tabs.show, TabBarMode::Always);
    assert_eq!(migrated.tabs.title, "auto");
    // `[window]` likewise gains `style` and `toasts`.
    assert_eq!(migrated.window.style, WindowStyle::Solid);
    assert!(migrated.window.toasts);
    // `[sessions]` is new and asks.
    assert_eq!(migrated.sessions, Default::default());
    // `[colors]` keeps its colours and gains `minimum_contrast`.
    assert_eq!(migrated.colors.minimum_contrast, 4.5);
    // `[sessiond]` is new, with the keys for programs that control a
    // session.
    assert_eq!(migrated.sessiond, Default::default());
    // Another fingerprint, or a damaged body, is still "no snapshot".
    assert_eq!(decode_snapshot(&version5_snapshot(11), 12), None);
    let good = version5_snapshot(3);
    for cut in 0..good.len() {
        assert_eq!(decode_snapshot(&good[..cut], 3), None, "cut at {cut}");
    }
    for i in 0..good.len() {
        let mut b = good.clone();
        b[i] ^= 0x80;
        if let Some(c) = decode_snapshot(&b, 3) {
            assert!(validate(&c).is_ok(), "byte {i}");
        }
    }
}

/// The bytes a version 6 build wrote (`tests/fixtures/snapshot-v6.bin`,
/// encoded by a build at `SNAPSHOT_VERSION` 6 from
/// `tests/fixtures/snapshot-v6.toml`), behind a version 6 header.
fn version6_snapshot(fingerprint: u64) -> Vec<u8> {
    let mut out = crabitty_config::SNAPSHOT_MAGIC.to_vec();
    let header = (
        6u32,
        crabitty_config::SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION").to_owned(),
        fingerprint,
    );
    out.extend(postcard::to_allocvec(&header).unwrap());
    out.extend_from_slice(include_bytes!("fixtures/snapshot-v6.bin"));
    out
}

#[test]
fn a_version_6_snapshot_loads_with_the_phase6_keys_at_their_defaults() {
    let mut want = parse_str(include_str!("fixtures/snapshot-v6.toml"), Layer::User)
        .unwrap()
        .config;
    // The snapshot holds every resolved value, so it keeps the default of
    // the build that wrote it: Ctrl+Z parking was off then.
    want.parking.ctrl_z = false;
    // New windows were ordinary windows then.
    want.sessiond.default_persistent = false;
    // Focus did not follow the pointer then.
    want.splits.focus_follows_mouse = false;
    // The fixture sets every Phase 5 table.
    assert_eq!(want.sessiond.host_tags, ["prod", "eu"]);
    assert_eq!(want.notify.rule.entries().len(), 1);
    assert!(want.notify.log_text);
    let migrated = decode_snapshot(&version6_snapshot(21), 21).expect("migrated");
    assert_eq!(migrated, want);
    assert_eq!(migrated.sessiond.listen, Default::default());
    assert!(migrated.notify.accept_managed);
    assert_eq!(migrated.broker, Default::default());
    assert_eq!(migrated.services, Default::default());
    assert_eq!(migrated.sync, Default::default());
    assert_eq!(migrated.tabs.title, "auto");
    assert_eq!(migrated.window.style, WindowStyle::Solid);
    assert!(migrated.window.toasts);
    // `[sessions]` is new and asks.
    assert_eq!(migrated.sessions, Default::default());
    assert_eq!(migrated.colors.minimum_contrast, 4.5);
    // `[sessiond.limits]` keeps what it had and gains the two limits on
    // programs that control a session; `[sessiond.control]` is new.
    assert_eq!(migrated.sessiond.limits.sessions, 32);
    assert_eq!(migrated.sessiond.limits.control_per_session, 8);
    assert_eq!(migrated.sessiond.limits.control, 16);
    assert_eq!(migrated.sessiond.control, Default::default());
    assert_eq!(decode_snapshot(&version6_snapshot(21), 22), None);
    let good = version6_snapshot(3);
    for cut in 0..good.len() {
        assert_eq!(decode_snapshot(&good[..cut], 3), None, "cut at {cut}");
    }
    for i in 0..good.len() {
        let mut b = good.clone();
        b[i] ^= 0x80;
        if let Some(c) = decode_snapshot(&b, 3) {
            assert!(validate(&c).is_ok(), "byte {i}");
        }
    }
}

/// The Phase 6 tables survive the current snapshot form.
#[test]
fn phase6_tables_round_trip_through_the_snapshot() {
    let c = parse_str(
        r#"
[sessiond.listen]
enabled = true
address = "[fd00::5]:7443"
allow_public_bind = "i-understand"
[notify]
accept_managed = false
[broker]
enabled = true
allow_plain_private = true
[services]
sync = "https://sync.example/base"
tunnel = "http://127.0.0.1:9000"
[sync]
enabled = true
interval = "2h"
"#,
        Layer::User,
    )
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    .config;
    assert_ne!(c, Config::default());
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// `tabs.title` (snapshot version 9) survives the snapshot.
#[test]
fn tab_title_round_trips_through_the_snapshot() {
    let c = parse_str("[tabs]\ntitle = \"{program} {dir}\"\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert_eq!(c.tabs.title, "{program} {dir}");
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// `window.style` (snapshot version 10) survives the snapshot.
#[test]
fn window_style_round_trips_through_the_snapshot() {
    let c = parse_str("[window]\nstyle = \"glass\"\nopacity = 0.8\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert_eq!(c.window.style, WindowStyle::Glass);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// `window.toasts` (snapshot version 11) survives the snapshot.
#[test]
fn window_toasts_round_trips_through_the_snapshot() {
    let c = parse_str("[window]\ntoasts = false\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert!(!c.window.toasts);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// `colors.minimum_contrast` (snapshot version 12) survives the snapshot.
#[test]
fn minimum_contrast_round_trips_through_the_snapshot() {
    let c = parse_str("[colors]\nminimum_contrast = 4.5\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert_eq!(c.colors.minimum_contrast, 4.5);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// The three scrolling keys of `[mouse]` (snapshot version 28) survive the
/// snapshot.
#[test]
fn mouse_scrolling_keys_round_trip_through_the_snapshot() {
    // Broken, this shows a wheel or touchpad setting that a fast start
    // loses: the window would scroll at the default pace until the
    // background re-read.
    let c = parse_str(
        "[mouse]\nprogram_scroll_steps = 3\ntouchpad_scroll_speed = 2.5\n\
         scroll_acceleration = 4\n",
        Layer::User,
    )
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    .config;
    assert_eq!(c.mouse.program_scroll_steps, 3);
    assert_eq!(c.mouse.touchpad_scroll_speed, 2.5);
    assert_eq!(c.mouse.scroll_acceleration, 4.0);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// A snapshot of the version before the scrolling keys is not used: the
/// settings are read from the files again and a new snapshot is written.
#[test]
fn a_version_27_snapshot_is_not_used() {
    // Broken, this shows a snapshot written before the three scrolling
    // keys read with today's `[mouse]`: every section after it would come
    // from the wrong bytes.
    let c = sample();
    let body = postcard::to_allocvec(&c).unwrap();
    let mut old = crabitty_config::SNAPSHOT_MAGIC.to_vec();
    let header = (
        27u32,
        crabitty_config::SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION").to_owned(),
        7u64,
    );
    old.extend(postcard::to_allocvec(&header).unwrap());
    old.extend(&body);
    assert_eq!(decode_snapshot(&old, 7), None);
    // The same body under today's version is used.
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c));
}

/// `tabs.status_pills` (snapshot version 29) survives the snapshot.
#[test]
fn status_pills_round_trips_through_the_snapshot() {
    // Broken, this shows the choice of words in the status pills lost by
    // a fast start: the pills would show icons until the background
    // re-read.
    let c = parse_str("[tabs]\nstatus_pills = \"words\"\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert_eq!(
        c.tabs.status_pills,
        crabitty_config::model::StatusPills::Words
    );
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

/// A snapshot of the version before `tabs.status_pills` is not used: the
/// settings are read from the files again and a new snapshot is written.
#[test]
fn a_version_28_snapshot_is_not_used() {
    // Broken, this shows a snapshot written before `tabs.status_pills`
    // read with today's `[tabs]`: every section after it would come from
    // the wrong bytes.
    let c = sample();
    let body = postcard::to_allocvec(&c).unwrap();
    let mut old = crabitty_config::SNAPSHOT_MAGIC.to_vec();
    let header = (
        28u32,
        crabitty_config::SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION").to_owned(),
        7u64,
    );
    old.extend(postcard::to_allocvec(&header).unwrap());
    old.extend(&body);
    assert_eq!(decode_snapshot(&old, 7), None);
    // The same body under today's version is used.
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c));
}

/// `client.focus_follows_mouse` and the new default of
/// `splits.focus_follows_mouse` (snapshot version 30) survive the snapshot.
#[test]
fn focus_follows_mouse_keys_round_trip_through_the_snapshot() {
    // Broken, this shows the in-terminal client's choice lost by a fast
    // start, or the window's setting turned back to the old default: focus
    // would not follow the pointer (or would) until the background re-read.
    let c = parse_str(
        "[splits]\nfocus_follows_mouse = false\n[client]\nfocus_follows_mouse = true\n",
        Layer::User,
    )
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    .config;
    assert!(!c.splits.focus_follows_mouse);
    assert!(c.client.focus_follows_mouse);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
    let d = Config::default();
    assert!(d.splits.focus_follows_mouse);
    assert!(!d.client.focus_follows_mouse);
    assert_eq!(decode_snapshot(&encode_snapshot(4, &d), 4), Some(d));
}

/// A snapshot of the version before `client.focus_follows_mouse` is not
/// used: the settings are read from the files again and a new snapshot is
/// written, which also gives `splits.focus_follows_mouse` its new default.
#[test]
fn a_version_29_snapshot_is_not_used() {
    // Broken, this shows a snapshot written before
    // `client.focus_follows_mouse` read with today's `[client]`: every
    // section after it would come from the wrong bytes, and the old
    // default of `splits.focus_follows_mouse` would stay in force.
    let c = sample();
    let body = postcard::to_allocvec(&c).unwrap();
    let mut old = crabitty_config::SNAPSHOT_MAGIC.to_vec();
    let header = (
        29u32,
        crabitty_config::SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION").to_owned(),
        7u64,
    );
    old.extend(postcard::to_allocvec(&header).unwrap());
    old.extend(&body);
    assert_eq!(decode_snapshot(&old, 7), None);
    // The same body under today's version is used.
    assert_eq!(decode_snapshot(&encode_snapshot(7, &c), 7), Some(c));
}

/// The keys for programs that control a session (snapshot version 17)
/// survive the snapshot.
#[test]
fn control_keys_round_trip_through_the_snapshot() {
    let c = parse_str(
        "[sessiond.limits]\ncontrol_per_session = 2\ncontrol = 5\n\
         [sessiond.control]\nenabled = false\n\
         default_rights = [\"write\", \"read_screen\"]\nlog_text = true\n",
        Layer::User,
    )
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
    .config;
    assert_eq!(c.sessiond.limits.control_per_session, 2);
    assert_eq!(c.sessiond.limits.control, 5);
    assert!(!c.sessiond.control.enabled);
    assert_eq!(c.sessiond.control.default_rights.len(), 2);
    assert!(c.sessiond.control.log_text);
    let bytes = encode_snapshot(4, &c);
    assert_eq!(decode_snapshot(&bytes, 4), Some(c));
}

#[test]
fn snapshot_of_an_invalid_config_is_ignored() {
    let mut c = Config::default();
    c.font.size = 1000.0;
    assert!(validate(&c).is_err());
    assert_eq!(decode_snapshot(&encode_snapshot(1, &c), 1), None);
    // A right listed twice (a decoded snapshot is checked like a file).
    let mut c = Config::default();
    c.sessiond
        .control
        .default_rights
        .push(crabitty_config::model::ControlRight::Write);
    assert!(validate(&c).is_err());
    assert_eq!(decode_snapshot(&encode_snapshot(1, &c), 1), None);
    let mut c = Config::default();
    c.tabs.title = "{nope}".into();
    assert!(validate(&c).is_err());
    assert_eq!(decode_snapshot(&encode_snapshot(1, &c), 1), None);
}

#[test]
fn fingerprint_follows_the_sources() {
    let dir = TempDir::new("fingerprint");
    let user = dir.join("config.toml");
    let mut sources = Sources {
        system: Some(dir.join("system.toml")),
        user: Some(user.clone()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let missing = sources.fingerprint();
    assert_eq!(missing, sources.fingerprint(), "stable");

    std::fs::write(&user, "font.size = 12\n").unwrap();
    let created = sources.fingerprint();
    assert_ne!(created, missing, "file created");

    std::fs::write(&user, "font.size = 120\n").unwrap();
    let grown = sources.fingerprint();
    assert_ne!(grown, created, "size changed");

    // Same size, new modification time.
    std::fs::write(&user, "font.size = 130\n").unwrap();
    let f = std::fs::File::options().write(true).open(&user).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
        .unwrap();
    drop(f);
    let touched = sources.fingerprint();
    assert_ne!(touched, grown, "mtime changed");

    sources.overrides.push("font.size=14".into());
    assert_ne!(sources.fingerprint(), touched, "overrides changed");
    sources.overrides.clear();
    assert_eq!(sources.fingerprint(), touched);

    std::fs::remove_file(&user).unwrap();
    assert_eq!(sources.fingerprint(), missing, "file deleted");

    sources.user = Some(dir.join("other.toml"));
    assert_ne!(sources.fingerprint(), missing, "another path");
}

#[test]
fn cached_config_equals_parsed_config() {
    let dir = TempDir::new("cache-eq");
    let user = dir.join("config.toml");
    std::fs::write(&user, "font.size = 15\nwindow.columns = 132\n").unwrap();
    let sources = Sources {
        system: None,
        user: Some(user),
        overrides: vec!["window.rows=50".into()],
        prefers_dark: None,
    };
    let parsed = load(&sources).unwrap().config;
    let fp = sources.fingerprint();
    let cached = decode_snapshot(&encode_snapshot(fp, &parsed), sources.fingerprint());
    assert_eq!(cached, Some(parsed));
}

/// Startup cost: decoding the snapshot versus loading the TOML sources.
/// Run with `cargo test --release --test cache (in this crate) -- --ignored --nocapture`.
#[test]
#[ignore = "timing report, not a check"]
fn timing_snapshot_versus_toml() {
    use std::time::Instant;
    let dir = TempDir::new("timing");
    let user = dir.join("config.toml");
    std::fs::write(&user, include_str!("../example-config.toml")).unwrap();
    let sources = Sources {
        system: Some(dir.join("absent.toml")),
        user: Some(user),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let config = load(&sources).unwrap().config;
    let bytes = encode_snapshot(sources.fingerprint(), &config);
    const N: u32 = 2000;
    let t = Instant::now();
    for _ in 0..N {
        std::hint::black_box(load(&sources).unwrap());
    }
    let toml = t.elapsed() / N;
    let t = Instant::now();
    for _ in 0..N {
        let fp = sources.fingerprint();
        std::hint::black_box(decode_snapshot(&bytes, fp).unwrap());
    }
    let snap = t.elapsed() / N;
    let t = Instant::now();
    let fp = sources.fingerprint();
    for _ in 0..N {
        std::hint::black_box(decode_snapshot(&bytes, fp).unwrap());
    }
    let decode_only = t.elapsed() / N;
    println!(
        "snapshot: {} bytes; load TOML (read+parse+validate+merge): {toml:?}; \
         fingerprint+decode+validate: {snap:?}; decode+validate alone: {decode_only:?}",
        bytes.len()
    );
}
