//! Hostile log input (plugins spec 14.2): a deterministic mutation run over
//! real logs on stable Rust, in the style of the hostile-manifest and wire
//! tests, through the same body the cargo-fuzz target runs
//! (`crabitty_plugin_audit_log::fuzz::records`). Every input must be parsed
//! or rejected without a panic, and the invariants in the body must hold.
//! Also replays the fuzz project's committed seeds and regressions.

mod common;

use std::path::PathBuf;

use common::*;
use crabitty_plugin_audit_log::fuzz;
use crabitty_plugin_audit_log::wit::{self, Event};

const TOKENS: &[&[u8]] = &[
    b"\n",
    b"\"",
    b"\\u0000",
    b"\\",
    b"{\"v\":1,",
    b"\"kind\":\"segment\"",
    b"\"sig\":null}",
    b"18446744073709551616",
    b"-1",
    b"1e9",
    b"null",
    &[0xff],
    &[0xc3, 0x28],
    &[0x00],
    b"\xe2\x82",
];

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(6) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 if !v.is_empty() => {
                let end = (at + rng.below(64)).min(v.len());
                v.drain(at.min(end)..end);
            }
            1 => {
                let t = TOKENS[rng.below(TOKENS.len())];
                v.splice(at..at, t.iter().copied());
            }
            2 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = rng.next() as u8;
            }
            3 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            _ => {
                let start = rng.below(v.len() + 1);
                let end = (start + rng.below(256)).min(v.len());
                let copy = v[start..end].to_vec();
                v.splice(at..at, copy);
            }
        }
    }
    v
}

/// A log of `v` as one export and as segments joined by `\x00`.
fn log_and_dir(v: u64) -> (Vec<u8>, Vec<u8>) {
    let (store, _) = build(12, small_v(v));
    let segs = segs(&store);
    let log: Vec<u8> = segs.iter().flat_map(|(_, d)| d.clone()).collect();
    let mut dir = Vec::new();
    for (i, (_, d)) in segs.iter().enumerate() {
        if i > 0 {
            dir.push(0);
        }
        dir.extend_from_slice(d);
    }
    (log, dir)
}

fn seeds() -> Vec<Vec<u8>> {
    let (log, dir) = log_and_dir(1);
    let (log2, dir2) = log_and_dir(2);
    let batch = wit::encode_batch(&[
        Event::Lost(wit::kinds::COMMANDS, 3),
        Event::CommandFinished(wit::Command {
            command_line: Some("export A_TOKEN=x".into()),
            ..Default::default()
        }),
        Event::Recorded(1, 2, b"out".to_vec()),
    ]);
    let ui = crabitty_plugin_rpc::value::Value::to_bytes(&wit::UiEvent::Submitted(
        "filter".into(),
        "apply".into(),
        vec![("from".into(), "2026-11-16".into())],
    ));
    let sel = |s: u8, d: &[u8]| {
        let mut v = vec![s];
        v.extend_from_slice(d);
        v
    };
    vec![
        sel(0, &log),
        sel(1, &log),
        sel(2, &dir),
        sel(3, &batch),
        sel(4, &ui),
        sel(
            5,
            b"curl -u a:b https://x:y@h -H 'Authorization: Bearer t' GITHUB_TOKEN=x",
        ),
        sel(0, &log2),
        sel(1, &log2),
        sel(2, &dir2),
        sel(6, &dir),
        sel(6, &dir2),
    ]
}

#[test]
fn mutated_logs_never_panic() {
    let seeds = seeds();
    let mut rng = Rng(0x5eed_a0d1);
    let mut runs = 0;
    for round in 0..2500 {
        for (i, seed) in seeds.iter().enumerate() {
            if (round + i) % 3 != 0 {
                continue;
            }
            let mut m = mutate(&mut rng, &seed[1..]);
            m.insert(0, seed[0]);
            fuzz::records(&m);
            runs += 1;
        }
    }
    // Pathological inputs.
    for sel in 0u8..7 {
        fuzz::records(&[sel]);
        let mut big = vec![sel];
        big.extend(std::iter::repeat_n(b'{', 70_000));
        fuzz::records(&big);
        let mut deep = vec![sel];
        deep.extend(std::iter::repeat_n(b'[', 4096));
        fuzz::records(&deep);
        let mut lines = vec![sel];
        lines.extend(std::iter::repeat_n(b'\n', 100_000));
        fuzz::records(&lines);
    }
    println!("{runs} mutated inputs");
    assert!(runs >= 9_000);
}

fn files(dir: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut out: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&d)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap_or_default()))
        .collect();
    out.sort();
    out
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for dir in ["fuzz/seeds/records", "fuzz/regressions/records"] {
        for (path, data) in files(dir) {
            let r = std::panic::catch_unwind(|| fuzz::records(&data));
            assert!(r.is_ok(), "{} panics", path.display());
            n += 1;
        }
    }
    assert!(n >= 6, "seeds missing ({n})");
}

/// Writes the seed corpus (run by hand after a format change:
/// `cargo test` of this test file with `-- --ignored`).
#[test]
#[ignore = "regenerates committed files"]
fn write_seeds() {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/records");
    std::fs::create_dir_all(&d).unwrap();
    let names = [
        "parse",
        "export",
        "directory",
        "events",
        "ui",
        "redact",
        "parse-v2",
        "export-v2",
        "directory-v2",
        "forks",
        "forks-v2",
    ];
    for (n, s) in names.iter().zip(seeds()) {
        std::fs::write(d.join(n), s).unwrap();
    }
}

/// The committed version 2 and fork seeds are what they claim: a sound
/// version 2 log, and a version 1 log two writers forked.
#[test]
fn committed_v2_and_fork_seeds_verify_as_written() {
    use crabitty_plugin_audit_log::verify::{BreakKind, Mode, Options, verify_segments};
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/records");
    let dir = |name: &str| -> Vec<(String, Vec<u8>)> {
        let data = std::fs::read(d.join(name)).unwrap();
        data[1..]
            .split(|&b| b == 0)
            .enumerate()
            .map(|(i, s)| (format!("seg-{i:010}-20261116.jsonl"), s.to_vec()))
            .collect()
    };
    let r = verify_segments(&dir("directory-v2"), Mode::Directory, &Options::default());
    assert!(r.ok() && r.sealed && r.version == Some(2), "{r}");
    let r = verify_segments(&dir("directory-fork"), Mode::Directory, &Options::default());
    assert_eq!(r.broken.map(|b| b.kind), Some(BreakKind::Forked));
    assert_eq!(r.forks.len(), 1);
}
