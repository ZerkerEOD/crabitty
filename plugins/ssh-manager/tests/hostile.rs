//! Hostile files (plugins spec 14.2: the `ssh_config` parser is fuzzed):
//! a deterministic mutation run on stable Rust, in the style of the
//! hostile-manifest and wire tests, through the same body the cargo-fuzz
//! target runs (`crabitty_plugin_ssh_manager::fuzz::input`); pathological
//! inputs (huge, deep includes, long lines, binary); and a replay of the
//! fuzz project's committed seeds and regressions.

use std::path::PathBuf;

use crabitty_plugin_ssh_manager::fuzz;

/// xorshift64*: the same run on every machine.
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

/// Byte strings on the format's boundaries.
const TOKENS: &[&[u8]] = &[
    b"\n",
    b"\r\n",
    b"\"",
    b"'",
    b"\\",
    b"#",
    b"=",
    b"\t",
    b" ",
    b"\0",
    b"\xef\xbb\xbf",
    b"\xff\xfe",
    b"\xc3\x28",
    b"Host ",
    b"Match exec ",
    b"Include ",
    b"Include config.d/*\n",
    b"Include ~/.ssh/f1\n",
    b"Include d/*\n",
    b"Include ../../etc/passwd\n",
    b"ProxyCommand ",
    b"*",
    b"!",
    b"[",
    b"%h",
    b"${HOME}",
    b"SHA256:",
    b"Offending ED25519 key in ",
    b"REMOTE HOST IDENTIFICATION HAS CHANGED",
    b"Permission denied (",
];

fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(8) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 if !v.is_empty() => {
                let end = (at + rng.below(32)).min(v.len());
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
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap_or_default()))
        .collect();
    out.sort();
    out
}

#[test]
fn mutated_input_never_panics() {
    let mut seeds: Vec<Vec<u8>> = files("tests/ssh-config-corpus")
        .into_iter()
        .filter(|(p, _)| p.extension().is_some_and(|x| x == "conf"))
        .map(|(_, b)| b)
        .collect();
    seeds.extend(files("fuzz/seeds/ssh_config").into_iter().map(|(_, b)| {
        // Seeds carry their selector byte; strip it so every selector
        // sees them.
        b.get(1..).unwrap_or_default().to_vec()
    }));
    assert!(seeds.len() >= 10);
    let mut rng = Rng(0x55f0_c0f1_9e5e_ed01);
    let mut runs = 0;
    for round in 0..700 {
        for (i, seed) in seeds.iter().enumerate() {
            if (round + i) % 3 != 0 {
                continue;
            }
            let m = mutate(&mut rng, seed);
            for sel in 0u8..6 {
                let mut input = vec![sel];
                input.extend_from_slice(&m);
                fuzz::input(&input);
                runs += 1;
            }
        }
    }
    println!("{runs} mutated inputs");
    assert!(runs >= 20_000, "{runs}");
}

#[test]
fn pathological_inputs_are_bounded() {
    // Over the size limit, and exactly at it.
    let mut huge = vec![0u8];
    huge.extend(std::iter::repeat_n(b'H', (4 << 20) + 1));
    fuzz::input(&huge);
    // One very long line, and many arguments.
    fuzz::config(format!("Host {}\n  User x\n", "a".repeat(1 << 20)).as_bytes());
    fuzz::config(format!("Host {}\n", "a ".repeat(50_000)).as_bytes());
    // Deep and wide includes: every file includes every other.
    let mut fs = Vec::new();
    for i in 0..40 {
        if i > 0 {
            fs.push(0u8);
        }
        fs.extend_from_slice(
            format!("Include ~/.ssh/f1 ~/.ssh/f3 d/* f{}\nHost h{i}\n", i + 1).as_bytes(),
        );
    }
    let mut input = vec![4u8];
    input.extend_from_slice(&fs);
    fuzz::input(&input);
    // Binary and unterminated quotes everywhere.
    let bin: Vec<u8> = (0..=255u8).cycle().take(1 << 16).collect();
    for sel in 0u8..6 {
        let mut i = vec![sel];
        i.extend_from_slice(&bin);
        fuzz::input(&i);
    }
    fuzz::config(&b"Host \"a\n".repeat(10_000));
    // Lines of only separators.
    fuzz::config(&b"=\t= =\r\n".repeat(10_000));
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for dir in ["fuzz/seeds/ssh_config", "fuzz/regressions/ssh_config"] {
        for (path, data) in files(dir) {
            let r = std::panic::catch_unwind(|| fuzz::input(&data));
            assert!(r.is_ok(), "{} panics", path.display());
            n += 1;
        }
    }
    assert!(n >= 6, "no seeds found");
}
