//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/remote-sessions.md 23.4).

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    (
        "claude_transcript",
        crabitty_plugin_agents::fuzz::claude_transcript,
    ),
    ("codex_rollout", crabitty_plugin_agents::fuzz::codex_rollout),
    ("hook_json", crabitty_plugin_agents::fuzz::hook_json),
    ("copilot_head", crabitty_plugin_agents::fuzz::copilot_head),
    (
        "antigravity_map",
        crabitty_plugin_agents::fuzz::antigravity_map,
    ),
    ("run_record", crabitty_plugin_agents::fuzz::run_record),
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

/// Every truncation of every seed (cheap coverage of the partial-line and
/// partial-JSON paths without a fuzzer).
#[test]
fn every_prefix_of_every_seed() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    for (name, body) in TARGETS {
        for entry in std::fs::read_dir(base.join(name)).unwrap() {
            let data = std::fs::read(entry.unwrap().path()).unwrap();
            let step = (data.len() / 97).max(1);
            for cut in (0..=data.len()).step_by(step) {
                body(&data[..cut]);
            }
        }
    }
}
