//! The Linux launcher guard (remote-sessions spec 3.1, 3.2, 23.6; the
//! launcher half of `scripts/session-guards.sh`): the launcher's own
//! dependency graph (`cargo tree -p <launcher> -e normal,build`) holds no
//! session crate except `session-proto`, and that one without its `codec`
//! feature (so no `ruzstd`), and no cryptography or TLS stack. The session
//! commands of spec 8 are `exec`ed into the session executable; this test
//! keeps it that way.
//!
//! It runs the `cargo` that runs the tests (`CARGO`), offline, on the
//! committed lock file. Without `CARGO` (the test binary started by hand)
//! it skips with a message.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

/// Crates the launcher must never link (spec 3.2's new crates).
const SESSION_CRATES: &[&str] = &[
    "hermitty-session",
    "hermitty-session-transport",
    "hermitty-session-client",
    "hermitty-sessiond",
    "hermitty-tui",
    "hermitty-notify",
    "hermitty-tmux-cc",
    "hermitty-crypto",
    "hermitty-relay-client",
];

/// `session-proto`'s `codec` dependencies, and cryptography or TLS.
const FORBIDDEN: &[&str] = &[
    "ruzstd",
    "aws-lc-rs",
    "aws-lc-sys",
    "ring",
    "rustls",
    "openssl",
    "openssl-sys",
    "native-tls",
];

/// `cargo tree` for the launcher package: one `name` per line, sorted,
/// without duplicates; `None` when cargo is not available.
fn tree() -> Option<Vec<String>> {
    let cargo = std::env::var_os("CARGO")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut c = Command::new(cargo);
    c.current_dir(&root)
        .args([
            "tree",
            "--offline",
            "-p",
            env!("CARGO_PKG_NAME"),
            "-e",
            "normal,build",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ]);
    let out = c.output().expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    Some(names)
}

#[test]
fn the_launcher_links_no_session_code() {
    let Some(names) = tree() else {
        eprintln!("skipped: CARGO is not set (run through cargo test)");
        return;
    };
    assert!(
        names.iter().any(|n| n == "hermitty-core"),
        "the graph was read: {names:?}"
    );
    for c in SESSION_CRATES {
        assert!(
            !names.iter().any(|n| n == c),
            "the launcher links {c} (spec 3.1: it execs the session executable instead)"
        );
    }
    for c in FORBIDDEN {
        assert!(
            !names.iter().any(|n| n == c),
            "the launcher links {c} (session-proto with `codec`, or cryptography)"
        );
    }
}

/// `cargo tree -p <package> -i hermitty-session-proto` with features: the
/// paths to session-proto, with a line `hermitty-session-proto feature
/// "codec"` when any path enables it.
fn proto_features(cargo: &std::ffi::OsStr, package: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new(cargo)
        .current_dir(&root)
        .args([
            "tree",
            "--offline",
            "-p",
            package,
            "-e",
            "normal,build,features",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-i",
            "hermitty-session-proto",
            "--prefix",
            "none",
        ])
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const CODEC: &str = "hermitty-session-proto feature \"codec\"";

#[test]
fn session_proto_comes_without_its_codec_feature() {
    let Some(cargo) = std::env::var_os("CARGO") else {
        eprintln!("skipped: CARGO is not set (run through cargo test)");
        return;
    };
    // The check sees `codec` where it is on: in the session executable.
    let session = proto_features(&cargo, hermitty_brand::SESSION_BINARY_NAME);
    assert!(session.contains(CODEC), "the probe works:\n{session}");
    let text = proto_features(&cargo, env!("CARGO_PKG_NAME"));
    assert!(
        text.contains("hermitty-session-proto"),
        "session-proto is in the launcher's graph (through the core): {text}"
    );
    assert!(
        !text.contains(CODEC) && !text.contains("hermitty-session-proto feature \"default\""),
        "the launcher builds session-proto with `codec`:\n{text}"
    );
}
