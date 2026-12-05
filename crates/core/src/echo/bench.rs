//! What finding echo costs on the pane's reader path ([`EchoLedger::holes`]
//! runs for every chunk a pane reads while echo is expected), in the
//! ordinary case and in the worst cases. Ignored by default; run once in a
//! release build, from `crates/core`:
//!
//! ```text
//! cargo test --release --lib echo::bench -- --ignored --nocapture
//! ```
//!
//! Each case prints the best of five passes in nanoseconds per byte of
//! output, and how many bytes it left out (so that a case that did nothing
//! shows). The numbers are printed, not asserted: they depend on the
//! machine and its load. For scale, the parser itself takes a few
//! nanoseconds per byte of plain text.
//!
//! - `a paste and its answers`: the echo of a 10 KiB paste with a
//!   program's answer after every line, read in chunks of 4 KiB (the
//!   ordinary case: almost every byte continues the match in place).
//! - `output, nothing expected`: what every chunk costs once a pane has
//!   marked a write and nothing is expected any more.
//! - `typing while output streams`: 1 MiB of a program's output with a key
//!   typed every 1 KiB that the output does not echo back.
//! - `a paste waiting, other output`: 64 KiB of a paste told and 16 KiB of
//!   other output before any of its echo (each byte looks for a jump over
//!   the 1024 places a jump looks at; the expectations then run out).
//! - `a paste started, other output`: the same after its echo started, for
//!   the 4 KiB of other output an expectation lets pass.
//! - `echo that repeats itself`: a paste of lines of `aaaaaaaaaaaaaaab`
//!   four times, and output of `aaaaaaaaaaaaaaac` again and again where
//!   the echo of a `b` is expected, so that almost every place a jump
//!   looks at matches up to 15 bytes and no more (the case the bound on
//!   comparisons is for).
//!
//! What would be worrying: the ordinary case above 200 ns per byte, the
//! nothing-expected case above 20 ns per byte, typing while output streams
//! above 300 ns per byte, a paste waiting or started above 5 µs per byte,
//! and echo that repeats itself above 20 µs per byte (the reader path
//! below 50 KB/s while such a paste waits). Before the search was bounded,
//! a model of it compared about thirty times as many bytes per byte of
//! output in the two cases of a paste with other output, and three times
//! as many in the last case.

use std::hint::black_box;

use super::*;

/// Passes of each case; the best counts.
const PASSES: usize = 5;

/// The flags of a cooked terminal with echo on.
fn modes() -> EchoModes {
    EchoModes {
        echo: true,
        echoe: true,
        echok: true,
        echoke: true,
        echoctl: true,
        icanon: true,
        isig: true,
        iexten: true,
        icrnl: true,
        ixon: true,
        opost: true,
        onlcr: true,
        verase: Some(0x7f),
        vkill: Some(0x15),
        vintr: Some(0x03),
        ..EchoModes::default()
    }
}

/// A sequence of bytes in no pattern.
struct Noise(u32);

impl Noise {
    fn pick(&mut self, from: &[u8]) -> u8 {
        self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        from[(self.0 >> 16) as usize % from.len()]
    }

    fn bytes(&mut self, n: usize, from: &[u8]) -> Vec<u8> {
        (0..n).map(|_| self.pick(from)).collect()
    }
}

const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
/// A program's output: text with spaces, capitals, digits and line ends.
const OUTPUT: &[u8] = b"abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789\r\n";

/// Lines of 99 bytes and a newline, `size` bytes in all: a number, then
/// lower-case letters in no pattern.
fn paste(size: usize, seed: u32) -> Vec<u8> {
    let mut noise = Noise(seed);
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < size {
        let mut line = format!("paste-{i:04}-").into_bytes();
        while line.len() < 99 {
            line.push(noise.pick(LOWER));
        }
        line.push(b'\n');
        out.extend_from_slice(&line);
        i += 1;
    }
    out.truncate(size);
    out
}

/// The echo of plain text: newline as `\r\n`.
fn echo_of(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &c in text {
        if c == b'\n' {
            out.push(b'\r');
        }
        out.push(c);
    }
    out
}

/// `text` told as the writer tells a paste: 256 bytes a write, every
/// write at output position `anchor`.
fn tell(l: &mut EchoLedger, text: &[u8], anchor: u64, t: Instant) {
    for p in text.chunks(256) {
        l.written_with(true, p, Some(modes()), None, anchor, t);
    }
}

/// Feeds `stream` from output position `pos` in chunks of `chunk` bytes:
/// the bytes left out.
fn feed(l: &mut EchoLedger, stream: &[u8], pos: u64, chunk: usize, t: Instant) -> usize {
    let mut holes = Vec::new();
    let mut gone = 0;
    let mut p = pos;
    for c in stream.chunks(chunk) {
        holes.clear();
        l.holes_with(true, c, p, Phase::Unknown, &[], t, &mut holes);
        gone += holes.iter().map(|h| h.end - h.start).sum::<usize>();
        l.read(c.len());
        p += c.len() as u64;
    }
    gone
}

/// Prints the best of [`PASSES`] passes of `pass`, which returns the time
/// its feeding took and the bytes left out, per byte of `bytes`.
fn report(name: &str, bytes: usize, mut pass: impl FnMut() -> (Duration, usize)) {
    let mut best = Duration::MAX;
    let mut gone = 0;
    for _ in 0..PASSES {
        let (took, g) = pass();
        best = best.min(took);
        gone = g;
    }
    let ns = best.as_nanos() as f64 / bytes as f64;
    println!(
        "echo bench: {name}: {ns:.1} ns per byte ({:.1} MB/s) over {bytes} bytes, {gone} left out",
        1e3 / ns
    );
}

/// The time `f` took, and what it returned.
fn timed(f: impl FnOnce() -> usize) -> (Duration, usize) {
    let start = Instant::now();
    let gone = black_box(f());
    (start.elapsed(), gone)
}

#[test]
#[ignore = "a benchmark: run in release, see the module's text"]
fn the_cost_of_finding_echo() {
    let t = Instant::now();

    let text = paste(10 * 1024, 1);
    let mut stream = Vec::new();
    for line in text.split_inclusive(|&b| b == b'\n') {
        stream.extend_from_slice(&echo_of(line));
        stream.extend_from_slice(b"ANSWERED\r\n");
    }
    report("a paste and its answers", stream.len(), || {
        let mut l = EchoLedger::new();
        tell(&mut l, &text, 0, t);
        timed(|| feed(&mut l, &stream, 0, 4096, t))
    });

    let output = Noise(2).bytes(1 << 20, OUTPUT);
    report("output, nothing expected", output.len(), || {
        let mut l = EchoLedger::new();
        timed(|| feed(&mut l, &output, 0, 4096, t))
    });

    report("typing while output streams", output.len(), || {
        let mut l = EchoLedger::new();
        let mut keys = Noise(3);
        timed(|| {
            let mut gone = 0;
            for (n, c) in output.chunks(1024).enumerate() {
                let pos = (n * 1024) as u64;
                // A key the output never holds: it waits until it runs out.
                let key = [keys.pick(b"!#%&*+<=>?@^~")];
                l.written_with(true, &key, Some(modes()), None, pos, t);
                gone += feed(&mut l, c, pos, 1024, t);
            }
            gone
        })
    });

    let big = paste(64 * 1024, 4);
    let other = Noise(5).bytes(16 * 1024 - 1, OUTPUT);
    report("a paste waiting, other output", other.len(), || {
        let mut l = EchoLedger::new();
        tell(&mut l, &big, 0, t);
        timed(|| feed(&mut l, &other, 0, 4096, t))
    });

    let start = echo_of(&big[..100]);
    let after = &other[..4 * 1024 - 1];
    report("a paste started, other output", after.len(), || {
        let mut l = EchoLedger::new();
        tell(&mut l, &big, 0, t);
        feed(&mut l, &start, 0, 4096, t);
        timed(|| feed(&mut l, after, start.len() as u64, 4096, t))
    });

    let line = b"aaaaaaaaaaaaaaab";
    let row = [&line.repeat(4)[..], &b"\n"[..]].concat();
    let same = row.repeat(64 * 1024 / row.len());
    let lost_place = [&line[..], &line[..15]].concat();
    let like = b"aaaaaaaaaaaaaaac".repeat(4 * 1024 / line.len() - 1);
    report("echo that repeats itself", like.len(), || {
        let mut l = EchoLedger::new();
        tell(&mut l, &same, 0, t);
        feed(&mut l, &lost_place, 0, 4096, t);
        timed(|| feed(&mut l, &like, lost_place.len() as u64, 4096, t))
    });
}
