//! The stable replay of the `frames` and `stream_redact` fuzz targets:
//! their committed seeds, frames the real writer made, and deterministic
//! mutations of both, through the bodies the targets run
//! (`crabitty_plugin_audit_log::fuzz`).

mod common;

use std::path::PathBuf;

use common::Rng;
use crabitty_plugin_audit_log::frames;
use crabitty_plugin_audit_log::fuzz;
use crabitty_plugin_audit_log::okey::OutputKey;
use crabitty_plugin_audit_log::outstore::OutStore;
use crabitty_plugin_audit_log::store::{MemStore, Store};

fn seeds(target: &str) -> Vec<Vec<u8>> {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/seeds")
        .join(target);
    let mut v: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&d)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap()))
        .collect();
    v.sort();
    v.into_iter().map(|(_, b)| b).collect()
}

fn mutate(rng: &mut Rng, b: &[u8]) -> Vec<u8> {
    let mut m = b.to_vec();
    for _ in 0..1 + rng.below(4) {
        match rng.below(4) {
            0 if !m.is_empty() => {
                let i = rng.below(m.len());
                m[i] = rng.next() as u8;
            }
            1 if !m.is_empty() => {
                let i = rng.below(m.len());
                m.remove(i);
            }
            2 => {
                let i = rng.below(m.len() + 1);
                m.insert(i, rng.next() as u8);
            }
            _ if !m.is_empty() => {
                let i = rng.below(m.len());
                m.truncate(i);
            }
            _ => {}
        }
    }
    m
}

/// An output file the writer made: one plain and one sealed frame.
fn written_file() -> Vec<u8> {
    let files = MemStore::new();
    let mut st = OutStore::open(
        Box::new(files.clone()),
        Box::new(MemStore::new()),
        "0123456789abcdef",
    )
    .unwrap();
    let mut ev = Vec::new();
    frames::encode_data(1, b"hello\r\n\x1b[1mbold\x1b[0m\n", &mut ev);
    frames::encode_event(&frames::OutEvent::End { exit: Some(1) }, &mut ev);
    let a = st.write_frame(&ev, None, 1_795_305_600_000).unwrap();
    st.write_frame(
        &ev,
        Some(&OutputKey::from_bytes([0x42; 32])),
        1_795_305_600_000,
    )
    .unwrap();
    files.read(&a.file).unwrap()
}

#[test]
fn frames_seeds_and_mutations_never_panic() {
    let mut all = seeds("frames");
    assert!(all.len() >= 4, "seeds missing");
    all.push(written_file());
    let mut rng = Rng(0x00f4_a3e5);
    let mut runs = 0;
    for s in &all {
        fuzz::frames(s);
        for _ in 0..150 {
            fuzz::frames(&mutate(&mut rng, s));
            runs += 1;
        }
    }
    // Pathological inputs.
    fuzz::frames(&[]);
    fuzz::frames(&vec![0xff; 70_000]);
    fuzz::frames(&[0x28, 0xb5, 0x2f, 0xfd]);
    assert!(runs >= 750);
}

#[test]
fn stream_redact_seeds_and_mutations_keep_their_invariants() {
    let all = seeds("stream_redact");
    assert!(all.len() >= 6, "seeds missing");
    let mut rng = Rng(0x5eed);
    for s in &all {
        fuzz::stream_redact(s);
        for _ in 0..60 {
            fuzz::stream_redact(&mutate(&mut rng, s));
        }
    }
    fuzz::stream_redact(&[7]);
    let mut big = vec![3, 1, 128, 254];
    big.extend(std::iter::repeat_n(b'\x1b', 20_000));
    fuzz::stream_redact(&big);
    let mut long = vec![2, 100, 200];
    long.extend(std::iter::repeat_n(b'a', 40_000));
    fuzz::stream_redact(&long);
}
