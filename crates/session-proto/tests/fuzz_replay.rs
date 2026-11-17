//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/remote-sessions.md 23.4; `just fuzz-regressions`).
#![cfg(feature = "codec")]

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("frames", hermitty_session_proto::fuzz::frames),
    ("history_page", hermitty_session_proto::fuzz::history_page),
    ("layout_doc", hermitty_session_proto::fuzz::layout_doc),
    ("messages", hermitty_session_proto::fuzz::messages),
    ("records", hermitty_session_proto::fuzz::records),
    ("snapshot", hermitty_session_proto::fuzz::snapshot),
    ("zstd_bounded", hermitty_session_proto::fuzz::zstd_bounded),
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
