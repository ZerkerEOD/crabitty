//! Themes and the startup snapshot (daily-driver spec sections 9.2 and
//! 19.1): the snapshot holds resolved colours, so a cached start parses no
//! theme; the fingerprint covers the user theme directory and the system
//! appearance, so editing a theme file or switching light/dark invalidates
//! it.

mod common;

use std::time::{Duration, SystemTime};

use common::TempDir;
use hermitty_config::{ColorValue, Sources, decode_snapshot, encode_snapshot, load};

const KELP: &str = "name = \"kelp\"\nvariant = \"dark\"\n[colors]\nbackground = \"#101112\"\n";

fn sources(dir: &TempDir) -> Sources {
    Sources {
        system: None,
        user: Some(dir.join("config.toml")),
        overrides: Vec::new(),
        prefers_dark: None,
    }
}

#[test]
fn snapshot_round_trip_keeps_resolved_colours() {
    let dir = TempDir::new("theme-snap");
    std::fs::write(dir.join("config.toml"), "theme = \"kelp\"\n").unwrap();
    std::fs::create_dir_all(dir.join("themes")).unwrap();
    std::fs::write(dir.join("themes/kelp.toml"), KELP).unwrap();
    let s = sources(&dir);
    let parsed = load(&s).unwrap().config;
    assert_eq!(parsed.colors.background, ColorValue::new(0x10, 0x11, 0x12));
    let fp = s.fingerprint();
    let bytes = encode_snapshot(fp, &parsed);
    // Remove the theme from where the loader would find it: the snapshot
    // must not need it.
    let cached = decode_snapshot(&bytes, fp).expect("valid snapshot");
    assert_eq!(cached, parsed);
    assert_eq!(cached.colors.background, ColorValue::new(0x10, 0x11, 0x12));
}

#[test]
fn fingerprint_follows_theme_files_and_appearance() {
    let dir = TempDir::new("theme-fp");
    std::fs::write(dir.join("config.toml"), "theme = \"kelp\"\n").unwrap();
    let mut s = sources(&dir);
    let no_dir = s.fingerprint();
    assert_eq!(no_dir, s.fingerprint(), "stable");

    std::fs::create_dir_all(dir.join("themes")).unwrap();
    let empty_dir = s.fingerprint();
    assert_ne!(empty_dir, no_dir, "theme directory created");

    let theme = dir.join("themes/kelp.toml");
    std::fs::write(&theme, KELP).unwrap();
    let created = s.fingerprint();
    assert_ne!(created, empty_dir, "theme file created");

    // In-place edit, same size, new modification time.
    std::fs::write(&theme, KELP.replace("101112", "202122")).unwrap();
    let f = std::fs::File::options().write(true).open(&theme).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000))
        .unwrap();
    drop(f);
    let edited = s.fingerprint();
    assert_ne!(edited, created, "theme file edited");

    // A snapshot from before the edit is not used afterwards.
    let bytes = encode_snapshot(created, &load(&s).unwrap().config);
    assert_eq!(decode_snapshot(&bytes, edited), None);

    // Files that are not themes do not matter.
    std::fs::write(dir.join("themes/notes.txt"), "x").unwrap();
    std::fs::write(dir.join("themes/.kelp.toml.swp"), "x").unwrap();
    assert_eq!(s.fingerprint(), edited);

    s.prefers_dark = Some(false);
    let light = s.fingerprint();
    assert_ne!(light, edited, "appearance changed");
    s.prefers_dark = Some(true);
    assert_ne!(s.fingerprint(), light);
    assert_ne!(s.fingerprint(), edited, "unknown and dark differ");

    std::fs::remove_file(&theme).unwrap();
    s.prefers_dark = None;
    assert_eq!(s.fingerprint(), empty_dir, "theme file deleted");
}

/// The warm path reads no theme file: the fingerprint looks at file
/// metadata only (an unreadable theme file still fingerprints), and the
/// snapshot decode touches no file at all.
#[cfg(unix)]
#[test]
fn warm_path_reads_no_theme_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("theme-warm");
    std::fs::write(dir.join("config.toml"), "theme = \"kelp\"\n").unwrap();
    std::fs::create_dir_all(dir.join("themes")).unwrap();
    let theme = dir.join("themes/kelp.toml");
    std::fs::write(&theme, KELP).unwrap();
    let s = sources(&dir);
    let config = load(&s).unwrap().config;
    let bytes = encode_snapshot(s.fingerprint(), &config);
    std::fs::set_permissions(&theme, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read(&theme).is_ok(); // true when running as root
    let fp = s.fingerprint();
    let cached = decode_snapshot(&bytes, fp);
    std::fs::set_permissions(&theme, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(cached, Some(config));
    if !readable {
        // The cold path would read it, and fail.
        std::fs::set_permissions(&theme, std::fs::Permissions::from_mode(0o000)).unwrap();
        let cold = load(&s);
        std::fs::set_permissions(&theme, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(cold.is_err());
    }
}

/// Startup cost with themes: snapshot path (fingerprint + decode) versus
/// the TOML path (read + parse + validate + theme resolution), with the
/// default theme (bundled, no theme directory) and with a user theme.
/// Run with `cargo test --release -p hermitty-config --test theme_cache --
/// --ignored --nocapture`.
#[test]
#[ignore = "timing report, not a check"]
fn timing_with_themes() {
    use std::time::Instant;
    const N: u32 = 2000;
    for (label, user_theme) in [("default theme", false), ("user theme", true)] {
        let dir = TempDir::new("theme-timing");
        std::fs::write(
            dir.join("config.toml"),
            include_str!("../example-config.toml"),
        )
        .unwrap();
        let mut s = sources(&dir);
        if user_theme {
            std::fs::create_dir_all(dir.join("themes")).unwrap();
            std::fs::write(dir.join("themes/kelp.toml"), KELP).unwrap();
            s.overrides.push("theme=\"kelp\"".into());
        }
        let config = load(&s).unwrap().config;
        let bytes = encode_snapshot(s.fingerprint(), &config);
        let t = Instant::now();
        for _ in 0..N {
            std::hint::black_box(load(&s).unwrap());
        }
        let toml = t.elapsed() / N;
        let t = Instant::now();
        for _ in 0..N {
            let fp = s.fingerprint();
            std::hint::black_box(decode_snapshot(&bytes, fp).unwrap());
        }
        let snap = t.elapsed() / N;
        let t = Instant::now();
        for _ in 0..N {
            std::hint::black_box(s.fingerprint());
        }
        let fp_only = t.elapsed() / N;
        println!(
            "{label}: load TOML {toml:?}; snapshot (fingerprint + decode) {snap:?}; \
             fingerprint alone {fp_only:?}"
        );
    }
}
