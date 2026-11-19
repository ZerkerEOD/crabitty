//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain (mobile spec
//! 20.1; `just fuzz-regressions`). With `MOBILE_PUSH_WRITE_SEEDS=1` it
//! first writes the generated seeds of `open::fuzz::seeds`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("push_open", crabitty_mobile_push::open::fuzz::push_open),
    (
        "webpush_body",
        crabitty_mobile_push::open::fuzz::webpush_body,
    ),
];

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    if std::env::var_os("MOBILE_PUSH_WRITE_SEEDS").is_some() {
        for (target, name, data) in crabitty_mobile_push::open::fuzz::seeds() {
            let dir = base.join("seeds").join(target);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), data).unwrap();
        }
    }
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
