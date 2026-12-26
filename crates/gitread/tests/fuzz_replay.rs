//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain.
//!
//! Broken, an input like these would make a parser panic or break one of
//! the promises `src/fuzz.rs` checks.

use std::path::Path;

use crabitty_gitread::fuzz;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("status", fuzz::status),
    ("config", fuzz::config),
    ("worktree_list", fuzz::worktree_list),
    ("dot_git_file", fuzz::dot_git_file),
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
        assert!(n > 1, "no seeds for {name}");
    }
}

/// Every beginning of every seed. Broken, an answer that was cut short
/// (or a file caught while it is written) would panic.
#[test]
fn every_prefix_of_every_seed() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    for (name, body) in TARGETS {
        for entry in std::fs::read_dir(base.join(name)).unwrap() {
            let data = std::fs::read(entry.unwrap().path()).unwrap();
            for cut in 0..=data.len() {
                body(&data[..cut]);
            }
        }
    }
}
