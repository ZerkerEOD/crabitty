//! Hostile log input (plugins spec 14.2): a deterministic mutation run over
//! real logs on stable Rust, in the style of the hostile-manifest and wire
//! tests, through the same body the cargo-fuzz target runs
//! (`hermitty_plugin_audit_log::fuzz::records`). Every input must be parsed
//! or rejected without a panic, and the invariants in the body must hold.
//! Also replays the fuzz project's committed seeds and regressions.

mod common;

use std::path::PathBuf;

use common::*;
use hermitty_plugin_audit_log::fuzz;
use hermitty_plugin_audit_log::wit::{self, Event};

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

fn seeds() -> Vec<Vec<u8>> {
    let (store, _) = build(12, small());
    let segs = segs(&store);
    let log: Vec<u8> = segs.iter().flat_map(|(_, d)| d.clone()).collect();
    let mut dir = Vec::new();
    for (i, (_, d)) in segs.iter().enumerate() {
        if i > 0 {
            dir.push(0);
        }
        dir.extend_from_slice(d);
    }
    let batch = wit::encode_batch(&[
        Event::Lost(wit::kinds::COMMANDS, 3),
        Event::CommandFinished(wit::Command {
            command_line: Some("export A_TOKEN=x".into()),
            ..Default::default()
        }),
        Event::Recorded(1, 2, b"out".to_vec()),
    ]);
    let ui = hermitty_plugin_rpc::value::Value::to_bytes(&wit::UiEvent::Submitted(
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
    for sel in 0u8..6 {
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
    assert!(runs >= 4_900);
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
/// `cargo test -p hermitty-plugin-audit-log --test record_mutation -- --ignored`).
#[test]
#[ignore = "regenerates committed files"]
fn write_seeds() {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/records");
    std::fs::create_dir_all(&d).unwrap();
    let names = ["parse", "export", "directory", "events", "ui", "redact"];
    for (n, s) in names.iter().zip(seeds()) {
        std::fs::write(d.join(n), s).unwrap();
    }
}
