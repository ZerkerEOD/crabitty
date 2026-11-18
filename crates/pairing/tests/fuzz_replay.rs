//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/supporter-services.md 23.4; `just fuzz-regressions`).

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("pair_uri", hermitty_pairing::fuzz::pair_uri),
    ("short_code", hermitty_pairing::fuzz::short_code),
    ("registry_file", hermitty_pairing::fuzz::registry_file),
    ("join_wrap", hermitty_pairing::fuzz::join_wrap),
];

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            let dir = base.join(sub).join(name);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                // `regressions/<target>/` exists only once a finding is
                // committed.
                assert_eq!(sub, "regressions", "{}", dir.display());
                continue;
            };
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
