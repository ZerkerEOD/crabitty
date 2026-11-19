//! Parser-only throughput with a counting `Perform` (spec section 12, WP-P:
//! ≥ 2 GB/s for ASCII). Ignored by default; run in release mode from `crates/vt-core`:
//!
//! ```text
//! cargo test --release --test parser_throughput -- --ignored --nocapture
//! ```

use std::hint::black_box;
use std::time::Instant;

use crabitty_vt_core::config::{C1Policy, Limits};
use crabitty_vt_core::parser::{Csi, Parser, Perform};

#[derive(Default)]
struct Counter {
    printed: u64,
    chars: u64,
    controls: u64,
    csi: u64,
    params: u64,
}

impl Perform for Counter {
    fn print(&mut self, c: char) {
        self.chars += 1;
        self.printed += c.len_utf8() as u64;
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        self.printed += bytes.len() as u64;
    }

    fn execute(&mut self, _control: u8) {
        self.controls += 1;
    }

    fn csi_dispatch(&mut self, csi: &Csi<'_>) {
        self.csi += 1;
        self.params += csi.params.len() as u64;
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _final_byte: u8) {}
}

const TOTAL: usize = 256 << 20;
const BUF: usize = 16 << 20;

fn measure(name: &str, buf: &[u8]) -> f64 {
    let mut parser = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut c = Counter::default();
    // Warm-up.
    parser.advance(&mut c, buf);
    let mut best = f64::MAX;
    for _ in 0..3 {
        let start = Instant::now();
        let mut fed = 0;
        while fed < TOTAL {
            // 64 KiB reads, like a PTY loop.
            for chunk in buf.chunks(64 << 10) {
                parser.advance(&mut c, black_box(chunk));
            }
            fed += buf.len();
        }
        best = best.min(start.elapsed().as_secs_f64());
    }
    let mbs = TOTAL as f64 / best / 1e6;
    println!(
        "{name}: {} MB in {best:.3} s (best of 3) = {mbs:.0} MB/s  [printed {} chars {} controls {} csi {} params {}]",
        TOTAL >> 20,
        black_box(c.printed),
        c.chars,
        c.controls,
        c.csi,
        c.params
    );
    mbs
}

fn ascii_lines() -> Vec<u8> {
    // 78 printable bytes + CR LF per line, like `cat` of a text file.
    let line: Vec<u8> = (0..78u8).map(|i| b' ' + (i * 7 + 3) % 95).collect();
    let mut v = Vec::with_capacity(BUF);
    while v.len() + 80 <= BUF {
        v.extend_from_slice(&line);
        v.extend_from_slice(b"\r\n");
    }
    v
}

fn ascii_pure() -> Vec<u8> {
    (0..BUF).map(|i| b' ' + (i % 95) as u8).collect()
}

fn mixed() -> Vec<u8> {
    // SGR-coloured words, UTF-8 (2-, 3- and 4-byte), CR LF.
    let words = [
        "\x1b[1;31merror\x1b[0m ",
        "plain text here ",
        "\x1b[38;5;196mcolour\x1b[m ",
        "\x1b[38:2::10:20:30mtruecolour\x1b[39m ",
        "café ",
        "naïve résumé ",
        "日本語のテキスト ",
        "emoji 😀🎉 ",
        "\x1b[4:3mcurly\x1b[24m ",
        "more ascii words ",
        "\r\n",
    ];
    let mut v = Vec::with_capacity(BUF);
    let mut i = 0usize;
    while v.len() + 64 <= BUF {
        v.extend_from_slice(words[i % words.len()].as_bytes());
        i = i.wrapping_mul(31).wrapping_add(7) % 1009;
    }
    v
}

#[test]
#[ignore = "throughput measurement; run in release with --ignored --nocapture"]
fn parser_throughput() {
    let pure = measure("ascii (pure printable)", &ascii_pure());
    let lines = measure("ascii (78-col lines, CR LF)", &ascii_lines());
    let mix = measure("mixed SGR/UTF-8", &mixed());
    let utf8 = measure(
        "utf-8 text (CJK, accents, emoji)",
        &repeat("日本語のテキストと café naïve résumé 😀🎉 ελληνικά русский\r\n"),
    );
    let sgr = measure(
        "sgr only",
        &repeat("\x1b[1;31m\x1b[0m\x1b[38;5;196m\x1b[38:2::10:20:30m\x1b[m"),
    );
    println!("target: >= 2000 MB/s ASCII with a counting sink");
    black_box((pure, lines, mix, utf8, sgr));
}

fn repeat(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(BUF);
    while v.len() + s.len() <= BUF {
        v.extend_from_slice(s.as_bytes());
    }
    v
}
