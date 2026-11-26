//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/remote-sessions.md 23.4; `just fuzz-regressions`).

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("bridge_preamble", crabitty_sessiond::fuzz::bridge_preamble),
    ("hook_payload", crabitty_sessiond::fuzz::hook_payload),
    (
        "persisted_layout",
        crabitty_sessiond::fuzz::persisted_layout,
    ),
    ("handover", crabitty_sessiond::fuzz::handover),
    ("adopt", crabitty_sessiond::fuzz::adopt),
    ("managed_doc", crabitty_sessiond::fuzz::managed_doc),
    ("splice_frames", crabitty_sessiond::fuzz::splice_frames),
    ("services_json", crabitty_sessiond::fuzz::services_json),
    ("command_marks", crabitty_sessiond::fuzz::command_marks),
    ("control_calls", crabitty_sessiond::fuzz::control_calls),
    ("replay_guard", crabitty_sessiond::fuzz::replay_guard),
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
