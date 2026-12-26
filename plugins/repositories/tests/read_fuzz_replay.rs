//! Replays the committed seeds and regressions of the reading side's fuzz
//! targets (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through
//! the same bodies the fuzz binaries run, on the stable toolchain.

use std::path::Path;

use crabitty_plugin_repositories::scan::fuzzing;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("runs_lines", fuzzing::runs_lines),
    ("agents_lines", fuzzing::agents_lines),
    ("history_lines", fuzzing::history_lines),
    ("kept_answers", fuzzing::kept_answers),
];

// Broken, an input that once ended the screen, or passed something raw to
// it, would do so again.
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
        assert!(n > 2, "no seeds for {name}");
    }
}

// Broken, an answer cut anywhere would end the screen.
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
