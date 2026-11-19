//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/supporter-services.md 23.4; `just fuzz-regressions`).

use std::path::{Path, PathBuf};

use crabitty_sync::fuzz::{FUZZ_EPOCH, FUZZ_ID, FUZZ_KEY, FUZZ_NS};
use crabitty_sync::{SyncKey, SyncState, blob_id, seal_blob};

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("sync_blob", crabitty_sync::fuzz::sync_blob),
    ("sync_answers", crabitty_sync::fuzz::sync_answers),
    ("sync_state", crabitty_sync::fuzz::sync_state),
    ("sync_config", crabitty_sync::fuzz::sync_config),
];

fn base() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            let dir = base().join(sub).join(name);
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

/// Writes the seeds (run once by hand; the seeds are committed).
#[test]
#[ignore = "regenerates fuzz/seeds"]
fn regenerate_seeds() {
    let write = |t: &str, name: &str, b: &[u8]| {
        let d = base().join("seeds").join(t);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(name), b).unwrap();
    };
    let k = SyncKey::new(FUZZ_KEY, FUZZ_EPOCH, FUZZ_NS);
    for (i, (v, p)) in [
        (1u64, &b"font.size = 13\n"[..]),
        (2, b""),
        (3, &[0u8; 300][..]),
    ]
    .into_iter()
    .enumerate()
    {
        write(
            "sync_blob",
            &format!("genuine-{i}"),
            &seal_blob(&k, &FUZZ_ID, v, p).unwrap(),
        );
    }
    write("sync_blob", "plaintext", b"[window]\nopacity = 0.9\n");
    let id = hex(&FUZZ_ID);
    let list = format!(
        r#"{{"blobs":[{{"id":"{id}","version":6,"size":40,"sha256":"{}"}}]}}"#,
        "ab".repeat(32)
    );
    let seeds: Vec<(&str, Vec<u8>)> = vec![
        (
            "list",
            [&[0u8][..], b"\x00\x00\x00\x00", list.as_bytes()].concat(),
        ),
        (
            "list-empty",
            [&[0u8][..], b"0000", br#"{"blobs":[]}"#].concat(),
        ),
        (
            "blob",
            [&[0x10u8][..], b"7\x00\x00\x00", &[1u8; 40]].concat(),
        ),
        ("put-ok", [&[0x11u8][..], b"6\x00\x00\x00"].concat()),
        (
            "conflict",
            [
                &[3u8][..],
                b"\x00\x00\x00\x00",
                br#"{"error":"conflict","version":9}"#,
            ]
            .concat(),
        ),
        (
            "not-found",
            [&[2u8][..], b"\x00\x00\x00\x00", br#"{"error":"not_found"}"#].concat(),
        ),
        (
            "limited",
            [&[8u8][..], b"\x00\x00\x00\x00", br#"{"error":"limited"}"#].concat(),
        ),
    ];
    for (n, b) in seeds {
        write("sync_answers", n, &b);
    }
    let mut s = SyncState::for_key(&k);
    s.record_mut(&k, "config").unwrap().version = 3;
    let r = s.record_mut(&k, "theme:dark.toml").unwrap();
    r.applied = Some([7; 32]);
    r.uploaded = Some([8; 32]);
    write("sync_state", "two-blobs", &s.to_json().unwrap());
    write(
        "sync_state",
        "empty",
        &SyncState::for_key(&k).to_json().unwrap(),
    );
    assert_eq!(blob_id(&k, "config").len(), 16);
    let cfg = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");
    for e in std::fs::read_dir(cfg).unwrap() {
        let p = e.unwrap().path();
        write(
            "sync_config",
            &p.file_stem().unwrap().to_string_lossy(),
            &std::fs::read(&p).unwrap(),
        );
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
