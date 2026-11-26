//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain. The session crate
//! has no library, so the pure modules are included as files, as the fuzz
//! targets include them.

use std::path::Path;

#[allow(dead_code)]
#[path = "../src/ctl/mcp/wire.rs"]
mod wire;

#[allow(dead_code)]
#[path = "../src/ctl/mcp/state.rs"]
mod state;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("mcp_input", wire::fuzz_mcp_input),
    ("mcp_request_state", state::fuzz_request_state),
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
