//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! body the fuzz binary runs, on the stable toolchain
//! (`just fuzz-regressions`). Plain code on every system: the frames of a
//! pane host are compiled everywhere.
//!
//! Broken, this shows a committed input on which a pane host's frame
//! reader or the pipe name check panics or breaks one of the rules the
//! body checks (see `hostwire_fuzz_body`), or a seed folder that is gone.

mod hostwire_fuzz_body;

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[("host_frames", hostwire_fuzz_body::check)];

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
