//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/supporter-services.md 23.4; `just fuzz-regressions`).

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[("crypto_inputs", hermitty_crypto::fuzz::crypto_inputs)];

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

/// The seeds reach the interesting branches: a sealed blob that opens, a
/// key that imports, a point on the curve, an Ed25519 vector that
/// verifies.
#[test]
fn seeds_cover_the_accepting_paths() {
    use hermitty_crypto::fuzz::{FUZZ_AAD, FUZZ_KEY};
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/crypto_inputs");
    let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
    assert!(hermitty_crypto::open(&FUZZ_KEY, FUZZ_AAD, &read("sealed")).is_some());
    assert!(hermitty_crypto::Identity::from_pkcs8(&read("pkcs8")).is_ok());
    assert!(hermitty_crypto::PublicKey::from_sec1(&read("sec1")).is_ok());
    let ed = read("ed25519_rfc8032_test2");
    assert!(hermitty_crypto::ed25519_verify(
        ed[..32].try_into().unwrap(),
        &ed[96..],
        ed[32..96].try_into().unwrap()
    ));
}
