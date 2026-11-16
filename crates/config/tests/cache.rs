//! The startup snapshot and its invalidation (renderer spec section 11.5).

mod common;

use std::time::{Duration, SystemTime};

use common::TempDir;
use hermitty_config::{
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

#[test]
fn snapshot_of_an_invalid_config_is_ignored() {
    let mut c = Config::default();
    c.font.size = 1000.0;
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
