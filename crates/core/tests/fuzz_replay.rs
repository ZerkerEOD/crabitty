//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (`just fuzz-regressions`). The body of `echo_ledger` is
//! `echo_fuzz_body/mod.rs` beside this file, which the fuzz binary
//! includes; the others are in the crate.
//!
//! Broken, this shows a committed input on which a target's body panics
//! or breaks one of the rules it checks, or a target without seeds.

mod echo_fuzz_body;

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    (
        "registry_decode",
        crabitty_core::window_registry::fuzz::registry_decode,
    ),
    (
        "ctl_target",
        crabitty_core::launch::control::fuzz::ctl_target,
    ),
    (
        "ctl_cursor",
        crabitty_core::launch::control::fuzz::ctl_cursor,
    ),
    ("ctl_keys", crabitty_core::launch::keys::fuzz::ctl_keys),
    ("styled_row", crabitty_core::restore::fuzz::styled_row),
    ("view_replay", crabitty_core::views::fuzz::view_replay),
    ("capture_scan", crabitty_core::capture::fuzz::capture_scan),
    ("echo_ledger", echo_fuzz_body::check),
];

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            let dir = base.join(sub).join(name);
            let entries =
                std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            for entry in entries {
                let path = entry.unwrap().path();
                let data = std::fs::read(&path).unwrap();
                let r = std::panic::catch_unwind(|| body(&data));
                assert!(r.is_ok(), "{} panics", path.display());
                n += 1;
            }
        }
        assert!(n > 0, "no seeds for {name}");
    }
}
