//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain (mobile spec
//! 20.1; `just fuzz-regressions`). It also checks that the seeds are what
//! their names say: a `<file>-valid…` state-file seed is accepted by that
//! file's parser and no other, an `…-invalid…` one by none, and the
//! pairing seeds preview as the kind they name.

#![cfg(feature = "testing")]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use hermitty_mobile_core::PairInputKind;
use hermitty_mobile_core::fuzz;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("pair_input", fuzz::pair_input),
    ("mobile_state_files", fuzz::mobile_state_files),
];

fn base() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let mut out: Vec<(String, Vec<u8>)> = entries
        .map(|e| {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            for (file, data) in files(&base().join(sub).join(name)) {
                let r = std::panic::catch_unwind(|| body(&data));
                assert!(r.is_ok(), "{sub}/{name}/{file} panics");
                n += 1;
            }
        }
        assert!(n > 1, "no seeds for {name}");
    }
}

#[test]
fn state_file_seeds_are_what_their_names_say() {
    let mut valid = 0;
    for (file, data) in files(&base().join("seeds").join("mobile_state_files")) {
        let accepted = fuzz::state_files_accepting(&data);
        if let Some((prefix, _)) = file.split_once("-valid") {
            let want = format!("{prefix}.json");
            assert_eq!(accepted, vec![want.as_str()], "{file}");
            valid += 1;
        } else {
            assert!(file.contains("invalid"), "{file}: name it valid or invalid");
            assert!(accepted.is_empty(), "{file} is accepted by {accepted:?}");
        }
    }
    assert!(valid >= 6, "a valid seed per state file");
}

#[test]
fn pair_input_seeds_preview_as_their_names_say() {
    let scheme = hermitty_brand::PAIR_URI_SCHEME;
    let mut seen = [0; 3];
    for (file, data) in files(&base().join("seeds").join("pair_input")) {
        let Some(rest) = file.strip_prefix("uri-") else {
            continue;
        };
        let text = format!("{scheme}:{}", String::from_utf8_lossy(&data));
        let kind = hermitty_mobile_core::parse_pair_input(text).kind;
        let want = if rest.starts_with("valid") {
            PairInputKind::Invitation
        } else if rest.starts_with("join") {
            PairInputKind::SyncJoin
        } else {
            PairInputKind::Unknown
        };
        assert_eq!(kind, want, "{file}");
        seen[want as usize] += 1;
    }
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
}
