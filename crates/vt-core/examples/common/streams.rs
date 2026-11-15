//! Deterministic throughput streams, following the method of the baseline
//! measurements behind ADR 0117 (report 17): a 4 MiB block generated from a
//! seeded PRNG is repeated to the requested size.
//!
//! - `ascii`: printable ASCII words from a fixed pool, lines of 10 to 79
//!   characters, LF line ends.
//! - `mixed`: per line 3 to 9 parts, each an SGR sequence (truecolour,
//!   256-colour, attribute, 8-colour pair or reset) followed by a text
//!   segment: ASCII words, Greek and Cyrillic, CJK ideographs and kana (wide),
//!   emoji (including ZWJ, VS16, skin tone and flag sequences), Latin
//!   letters with combining marks, or box drawing. Each line ends with a
//!   reset and LF; the block is cut at its last LF.
//!
//! The generator is our own (xorshift64* seeded with 17); only the method
//! and the content mix follow the report. The streams are byte-for-byte
//! stable across platforms and releases, so results stay comparable.

/// Block size: the stream is this block repeated.
pub const BLOCK: usize = 4 << 20;

/// Which stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Printable ASCII.
    Ascii,
    /// Unicode plus SGR.
    Mixed,
}

impl Kind {
    /// File and metric name.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Ascii => "ascii",
            Kind::Mixed => "mixed",
        }
    }
}

/// xorshift64*, as described by Vigna ("An experimental exploration of
/// Marsaglia's xorshift generators, scrambled", 2016).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Mix the seed so small seeds do not start in a low-entropy state.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((z ^ (z >> 31)) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in `0..n`.
    fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next() >> 11) * n as u128) >> 53) as usize
    }

    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const WORD_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-./:=";
const GREEK_CYRILLIC: &str = "αβγδεζηθικλμνξοπρστυφχψωабвгдежзийклмнопрстуфхцчшщыэюя";
const EMOJI: &[&str] = &[
    "\u{1f600}",
    "\u{1f680}",
    "\u{1f980}",
    "\u{1f44d}\u{1f3fd}",
    "\u{1f469}\u{200d}\u{1f4bb}",
    "\u{2764}\u{fe0f}",
    "\u{1f1ec}\u{1f1e7}",
    "\u{2705}",
    "\u{1f525}",
    "\u{1f9ea}",
];
const COMBINING: &[char] = &['\u{301}', '\u{308}', '\u{323}', '\u{302}'];
const BOX: &str = "─│┌┐└┘├┤┬┴┼═║╔╗╚╝";

fn words(rng: &mut Rng) -> Vec<String> {
    (0..5000)
        .map(|_| {
            let n = rng.range(1, 10);
            (0..n).map(|_| char::from(*rng.pick(WORD_CHARS))).collect()
        })
        .collect()
}

fn ascii_block(rng: &mut Rng, words: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(BLOCK + 128);
    while out.len() < BLOCK {
        let limit = rng.range(10, 79);
        let mut width = 0;
        let mut first = true;
        loop {
            let w = rng.pick(words);
            if width + w.len() + 1 > limit {
                break;
            }
            if !first {
                out.push(b' ');
            }
            out.extend_from_slice(w.as_bytes());
            width += w.len() + 1;
            first = false;
        }
        out.push(b'\n');
    }
    out.truncate(BLOCK);
    out
}

fn segment(rng: &mut Rng, words: &[String], out: &mut String) {
    let k = rng.unit();
    if k < 0.30 {
        out.push_str(rng.pick(words));
    } else if k < 0.45 {
        let gc: Vec<char> = GREEK_CYRILLIC.chars().collect();
        for _ in 0..rng.range(2, 8) {
            out.push(*rng.pick(&gc));
        }
    } else if k < 0.62 {
        for _ in 0..rng.range(1, 5) {
            // CJK Unified Ideographs from U+4E00, or hiragana U+3041..U+3096.
            let c = if rng.below(10) < 9 {
                0x4E00 + rng.below(3000) as u32
            } else {
                0x3041 + rng.below(0x56) as u32
            };
            out.push(char::from_u32(c).unwrap_or('?'));
        }
    } else if k < 0.70 {
        out.push_str(rng.pick(EMOJI));
    } else if k < 0.78 {
        for _ in 0..rng.range(1, 4) {
            out.push(*rng.pick(b"aeiou") as char);
            out.push(*rng.pick(COMBINING));
        }
    } else {
        let bx: Vec<char> = BOX.chars().collect();
        for _ in 0..rng.range(2, 10) {
            out.push(*rng.pick(&bx));
        }
    }
}

fn sgr(rng: &mut Rng, out: &mut String) {
    let k = rng.unit();
    let s = if k < 0.35 {
        format!(
            "\x1b[38;2;{};{};{}m",
            rng.below(256),
            rng.below(256),
            rng.below(256)
        )
    } else if k < 0.55 {
        format!("\x1b[48;5;{}m", rng.below(256))
    } else if k < 0.70 {
        format!("\x1b[{}m", rng.pick(&[1, 2, 3, 4, 7, 9]))
    } else if k < 0.85 {
        format!("\x1b[3{};4{}m", rng.below(8), rng.below(8))
    } else {
        "\x1b[0m".to_string()
    };
    out.push_str(&s);
}

fn mixed_block(rng: &mut Rng, words: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(BLOCK + 4096);
    let mut line = String::new();
    while out.len() < BLOCK {
        line.clear();
        for _ in 0..rng.range(3, 9) {
            sgr(rng, &mut line);
            segment(rng, words, &mut line);
            line.push(' ');
        }
        line.push_str("\x1b[0m\n");
        out.extend_from_slice(line.as_bytes());
    }
    let cut = out[..BLOCK]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    out.truncate(cut);
    out
}

/// The repeating block of a stream (deterministic, seed 17).
pub fn block(kind: Kind) -> Vec<u8> {
    let mut rng = Rng::new(17);
    let words = words(&mut rng);
    match kind {
        Kind::Ascii => ascii_block(&mut rng, &words),
        Kind::Mixed => {
            // Advance past the ASCII block's draws so the two streams use
            // independent parts of the sequence, as one generator run would.
            let _ = ascii_block(&mut rng, &words);
            mixed_block(&mut rng, &words)
        }
    }
}

/// Number of whole blocks needed to reach at least `bytes`.
pub fn repeats(block_len: usize, bytes: usize) -> usize {
    bytes.div_ceil(block_len.max(1)).max(1)
}

/// FNV-1a 64 of a block, printed so runs on different machines can confirm
/// they measured the same bytes.
pub fn fingerprint(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
