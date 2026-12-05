//! Stable replay of the `account_forms` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/account_forms`, `fuzz/regressions/account_forms`),
//! run in every CI run with the crate's tests (`just fuzz-regressions`).
//!
//! Broken, this shows a committed account entry on which the form checks
//! of the sharing list panic or break one of the rules the body checks
//! (see `account_fuzz_body`), or a seed folder that lost its seeds.

mod account_fuzz_body;

use std::path::{Path, PathBuf};

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

#[test]
fn account_fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/account_forms", "regressions/account_forms"] {
        let Ok(rd) = std::fs::read_dir(fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            account_fuzz_body::check(&data);
            n += 1;
        }
    }
    assert!(n >= 20, "only {n} seeds under {}", fuzz_dir().display());
}
