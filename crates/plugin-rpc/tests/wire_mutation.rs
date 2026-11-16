//! Hostile wire input (spec 14.2): a deterministic mutation run over the
//! golden fixtures on stable Rust, in the style of the hostile-manifest
//! test, through the same body the cargo-fuzz target runs
//! (`hermitty_plugin_rpc::fuzz::wire`). Every input must be decoded or
//! rejected without a panic, and the invariants inside the body must hold.
//! Also replays the fuzz project's committed seeds and regressions.

use std::path::PathBuf;

/// xorshift64*: the same run on every machine, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Byte strings that sit on boundaries of the format.
const TOKENS: &[&[u8]] = &[
    &[0xff, 0xff, 0xff, 0xff],
    &[0x00, 0x00, 0x10, 0x00],
    &[0x01, 0x00, 0x10, 0x00],
    &[0x80, 0x80, 0x80, 0x80, 0x80, 0x01],
    &[0xff, 0xff, 0xff, 0xff, 0x0f],
    &[0x7f],
    &[0x80],
    &[0x00],
    &[0x01],
    &[0x02],
    &[0x0f],
    &[0x10],
    b"fs.open",
    b"guest.run-action",
    &[0xc3, 0x28],
    &[0xed, 0xa0, 0x80],
];

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(6) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 if !v.is_empty() => {
                let end = (at + rng.below(16)).min(v.len());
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
                let end = (start + rng.below(64)).min(v.len());
                let copy = v[start..end].to_vec();
                v.splice(at..at, copy);
            }
        }
    }
    v
}

fn files(dir: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut out: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&d)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap_or_default()))
        .collect();
    out.sort();
    out
}

fn hex(text: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(text);
    let mut digits = String::new();
    for line in text.lines() {
        digits.extend(
            line.split('#')
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_hexdigit()),
        );
    }
    (0..digits.len() / 2)
        .map(|i| u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

#[test]
fn mutated_wire_input_never_panics() {
    let seeds: Vec<Vec<u8>> = files("tests/fixtures")
        .into_iter()
        .map(|(_, t)| hex(&t))
        .collect();
    assert!(seeds.len() >= 20, "golden fixtures missing");
    let mut rng = Rng(0x5eed_0fc0_ffee);
    let mut runs = 0;
    for round in 0..4_000 {
        for (i, seed) in seeds.iter().enumerate() {
            if (round + i) % 5 != 0 {
                continue;
            }
            let m = mutate(&mut rng, seed);
            // Every selector over the same mutated bytes.
            for sel in 0u8..5 {
                let mut input = vec![sel];
                input.extend_from_slice(&m);
                hermitty_plugin_rpc::fuzz::wire(&input);
                runs += 1;
            }
        }
    }
    // Pathological inputs.
    let mut big = vec![0u8];
    big.extend_from_slice(&(1u32 << 20).to_le_bytes());
    big.extend_from_slice(&[0; 5]);
    big.extend(std::iter::repeat_n(0xaa, 1 << 20));
    hermitty_plugin_rpc::fuzz::wire(&big);
    for sel in 0u8..5 {
        hermitty_plugin_rpc::fuzz::wire(&[sel]);
        hermitty_plugin_rpc::fuzz::wire(&[
            sel, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        let mut deep = vec![sel];
        deep.extend(std::iter::repeat_n(0x80, 4096));
        hermitty_plugin_rpc::fuzz::wire(&deep);
    }
    println!("{runs} mutated inputs");
    assert!(runs >= 80_000);
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for dir in ["fuzz/seeds/wire", "fuzz/regressions/wire"] {
        for (path, data) in files(dir) {
            let r = std::panic::catch_unwind(|| hermitty_plugin_rpc::fuzz::wire(&data));
            assert!(r.is_ok(), "{} panics", path.display());
            n += 1;
        }
    }
    assert!(n > 0, "no seeds found");
}
