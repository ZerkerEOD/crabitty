//! Stable replay of the `layout_trust` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/layout_trust`, `fuzz/regressions/layout_trust`),
//! run in every CI run with the crate's tests. Also writes the seeds
//! (`--ignored write_trust_fuzz_seeds`).

mod trust_fuzz_body;

use std::path::{Path, PathBuf};

use crabitty_config::layout_trust::{
    MAX_PATH_BYTES, MAX_RECORDS, TrustRecord, decode_store, encode_store, sha256,
};
use trust_fuzz_body::framed;

/// Where the records start in a store: behind the mark, the version, the
/// length and the hash.
const HEADER: usize = 8 + 4 + 4 + 32;

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

fn record(n: u64, path: &str) -> TrustRecord {
    TrustRecord {
        path_hash: sha256(path.as_bytes()),
        file_hash: sha256(&n.to_le_bytes()),
        path: path.to_owned(),
        time: 1_700_000_000 + n,
    }
}

fn store(records: &[TrustRecord]) -> Vec<u8> {
    encode_store(records).expect("the records can be written")
}

fn many(count: usize) -> Vec<TrustRecord> {
    (0..count)
        .map(|n| record(n as u64, &format!("/work/many/l{n}.toml")))
        .collect()
}

/// A store with one byte changed by `change`.
fn changed(at: usize, change: impl Fn(u8) -> u8) -> Vec<u8> {
    let mut bytes = store(&[record(1, "/work/proj/dev.toml")]);
    bytes[at] = change(bytes[at]);
    bytes
}

/// The hand-written seeds: whole stores (empty, small, full, with a path
/// that must be escaped, and wrong in each way the reader refuses), and
/// the records alone, which the target also reads behind a right header.
fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let one = record(1, "/work/proj/dev.toml");
    let two = record(2, "/home/u/src/api/layout.toml");
    let hostile = record(3, "/work/ev\u{202e}il\n\u{1b}[2J/x\u{200b}.toml");
    let longest = record(4, &format!("/{}", "a".repeat(MAX_PATH_BYTES - 1)));
    let too_long = record(5, &format!("/{}", "a".repeat(MAX_PATH_BYTES)));
    let mut not_text = vec![1];
    not_text.extend_from_slice(&[7; 32]);
    not_text.extend_from_slice(&[8; 32]);
    not_text.extend_from_slice(&[3, b'/', 0xff, 0xfe, 5]);
    let mut left_over = store(std::slice::from_ref(&one))[HEADER..].to_vec();
    left_over.push(0);
    vec![
        ("empty", Vec::new()),
        ("no-records", store(&[])),
        ("one", store(std::slice::from_ref(&one))),
        ("two", store(&[one.clone(), two.clone()])),
        ("hostile-path", store(&[hostile])),
        ("many", store(&many(MAX_RECORDS))),
        ("too-many", store(&many(MAX_RECORDS + 1))),
        ("longest-path", store(&[longest])),
        ("path-too-long", store(&[too_long])),
        ("newer-version", changed(8, |_| 2)),
        ("version-0", changed(8, |_| 0)),
        ("wrong-length", changed(12, |b| b + 1)),
        ("wrong-hash", changed(16, |b| b ^ 1)),
        ("wrong-record", changed(HEADER + 40, |b| b ^ 1)),
        (
            "cut-short",
            store(std::slice::from_ref(&one))[..40].to_vec(),
        ),
        ("left-over", framed(&left_over)),
        ("body-none", vec![0]),
        (
            "body-one",
            store(std::slice::from_ref(&one))[HEADER..].to_vec(),
        ),
        ("body-two", store(&[one, two])[HEADER..].to_vec()),
        ("body-not-text", not_text),
    ]
}

#[test]
fn trust_fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/layout_trust", "regressions/layout_trust"] {
        let Ok(rd) = std::fs::read_dir(fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            trust_fuzz_body::check(&data);
            n += 1;
        }
    }
    assert!(n >= 20, "only {n} seeds under {}", fuzz_dir().display());
}

#[test]
fn the_committed_trust_seeds_are_current() {
    for (name, bytes) in seeds() {
        let on_disk = std::fs::read(fuzz_dir().join("seeds/layout_trust").join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}; run write_trust_fuzz_seeds"));
        assert!(on_disk == bytes, "{name}: run write_trust_fuzz_seeds");
    }
}

/// The seeds are not all refused: the fuzzer starts from stores that are
/// read, as they are and behind the header the target puts in front.
#[test]
fn some_seeds_are_accepted_stores() {
    let accepted = |frame: bool| -> Vec<&'static str> {
        seeds()
            .into_iter()
            .filter(|(_, bytes)| {
                let store = if frame { framed(bytes) } else { bytes.clone() };
                decode_store(&store).is_ok()
            })
            .map(|(name, _)| name)
            .collect()
    };
    assert_eq!(
        accepted(false),
        [
            "no-records",
            "one",
            "two",
            "hostile-path",
            "many",
            "longest-path"
        ]
    );
    assert_eq!(accepted(true), ["body-none", "body-one", "body-two"]);
}

/// Regenerates the hand-written seeds.
#[test]
#[ignore = "writes files; run by hand"]
fn write_trust_fuzz_seeds() {
    let dir = fuzz_dir().join("seeds/layout_trust");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in seeds() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}
