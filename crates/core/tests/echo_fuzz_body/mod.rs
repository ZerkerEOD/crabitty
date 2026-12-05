//! The body of the `echo_ledger` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/echo_ledger.rs` includes this file) and the
//! stable replay (`tests/fuzz_replay.rs`).
//!
//! The bytes are a script of at most 256 operations on one ledger; a
//! missing byte reads as 0. Each operation starts with a byte whose value
//! modulo 5 chooses it:
//!
//! - 0, a write: a length byte (modulo 64), that many typed bytes, the
//!   echo settings before and after the write (see [`modes`]), a byte
//!   added to the bytes read so far to make the anchor, a time step byte.
//! - 1, a read: two bytes, a little-endian count of output bytes read.
//! - 2, a chunk of output: two bytes, a little-endian length modulo 1024,
//!   that many output bytes, a phase byte (modulo 5: unknown, prompt,
//!   command line, output, ended), a byte whose low two bits count the
//!   prompt marks and whose top bit puts a range in the list before the
//!   call, one byte per mark (modulo 4: `A`, `B`, `C`, `D`), a time step
//!   byte. The chunk starts at the bytes read so far, and is read after.
//! - 3, the last write told again, with the settings read after it.
//! - 4, a time step byte alone.
//!
//! A time step byte moves the clock on by 16 ms times its value.
//!
//! A crash means one of these: the ledger panics on what a program and
//! its user write (which the pane feeds it on every write and every
//! chunk); it names a range that is out of order, overlaps another, is
//! empty or lies outside its chunk (the recording and the capture would
//! then cut different bytes, or the pane would slice past a chunk's end);
//! it changes ranges that were in the list before the call; it names a
//! range in a chunk whose echo the prompt marks keep; it holds more
//! expectations than its limit; or one of its counts goes back.

use std::ops::Range;
use std::time::{Duration, Instant};

use crabitty_core::echo::{EchoLedger, Phase, PromptMark, keeps_echo};
use crabitty_pty::EchoModes;

/// Most operations of one input.
const MAX_OPS: usize = 256;
/// Most expectations a ledger holds (its own limit).
const MAX_PENDING: usize = 4096;
/// A range no chunk reaches, put in the list before some calls.
const SENTINEL: Range<usize> = usize::MAX - 1..usize::MAX;
/// The special characters a Linux terminal starts with, in the order of
/// the mask bits of [`modes`]: erase, kill, word erase, reprint, literal
/// next, interrupt, quit, suspend, end of file, start, stop.
const SPECIALS: [u8; 11] = [
    0x7f, 0x15, 0x17, 0x12, 0x16, 0x03, 0x1c, 0x1a, 0x04, 0x11, 0x13,
];

/// The script's bytes, read from the front; 0 once they run out.
struct Script<'a> {
    data: &'a [u8],
    at: usize,
}

impl Script<'_> {
    fn done(&self) -> bool {
        self.at >= self.data.len()
    }

    fn byte(&mut self) -> u8 {
        let b = self.data.get(self.at).copied().unwrap_or(0);
        self.at = self.at.saturating_add(1);
        b
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    /// Up to `n` bytes (fewer at the end).
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let start = self.at.min(self.data.len());
        let end = start.saturating_add(n).min(self.data.len());
        self.at = self.at.saturating_add(n);
        self.data[start..end].to_vec()
    }

    /// The clock moved on by one time step byte.
    fn step(&mut self, now: &mut Instant) {
        *now += Duration::from_millis(u64::from(self.byte()) * 16);
    }
}

/// One reading of the echo settings. A first byte with its low bit clear
/// is a failed reading (`None`). Otherwise: that byte's bits 1 to 7 are
/// `echo`, `echoe`, `echok`, `echoke`, `echonl`, `echoctl`, `echoprt`;
/// the next byte's bits 0 to 7 are `icanon`, `isig`, `iexten`, `noflsh`,
/// `icrnl`, `inlcr`, `igncr`, `ixon`; the next byte's bits 0 to 2 are
/// `iutf8`, `opost`, `onlcr`, and its bit 3 says that two more bytes
/// follow the mask (a special character's index modulo 11 and its value);
/// then two bytes, a little-endian mask whose bit `i` switches on special
/// character `i` with its usual value ([`SPECIALS`]).
///
/// Linux's usual settings are `5f 97 06 ff 07`; the same with echo off is
/// `5d 97 06 ff 07`.
fn modes(s: &mut Script<'_>) -> Option<EchoModes> {
    let tag = s.byte();
    if tag & 1 == 0 {
        return None;
    }
    let f1 = s.byte();
    let f2 = s.byte();
    let mask = s.u16();
    let mut sp: [Option<u8>; 11] =
        std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(SPECIALS[i]));
    if f2 & 8 != 0 {
        let i = usize::from(s.byte()) % 11;
        sp[i] = Some(s.byte());
    }
    let bit = |b: u8, n: u32| b & (1 << n) != 0;
    Some(EchoModes {
        echo: bit(tag, 1),
        echoe: bit(tag, 2),
        echok: bit(tag, 3),
        echoke: bit(tag, 4),
        echonl: bit(tag, 5),
        echoctl: bit(tag, 6),
        echoprt: bit(tag, 7),
        icanon: bit(f1, 0),
        isig: bit(f1, 1),
        iexten: bit(f1, 2),
        noflsh: bit(f1, 3),
        icrnl: bit(f1, 4),
        inlcr: bit(f1, 5),
        igncr: bit(f1, 6),
        ixon: bit(f1, 7),
        iutf8: bit(f2, 0),
        opost: bit(f2, 1),
        onlcr: bit(f2, 2),
        verase: sp[0],
        vkill: sp[1],
        vwerase: sp[2],
        vreprint: sp[3],
        vlnext: sp[4],
        vintr: sp[5],
        vquit: sp[6],
        vsusp: sp[7],
        veof: sp[8],
        vstart: sp[9],
        vstop: sp[10],
    })
}

fn phase(b: u8) -> Phase {
    match b % 5 {
        0 => Phase::Unknown,
        1 => Phase::Prompt,
        2 => Phase::CommandLine,
        3 => Phase::Output,
        _ => Phase::Ended,
    }
}

fn mark(b: u8) -> PromptMark {
    match b % 4 {
        0 => PromptMark::PromptStart,
        1 => PromptMark::CommandStart,
        2 => PromptMark::OutputStart,
        _ => PromptMark::CommandEnd,
    }
}

/// The last write: its bytes, its reading before, its anchor.
struct LastWrite {
    bytes: Vec<u8>,
    before: Option<EchoModes>,
    anchor: u64,
}

/// Runs the script in `data` on a fresh ledger and checks every answer.
pub fn check(data: &[u8]) {
    let mut s = Script { data, at: 0 };
    let mut ledger = EchoLedger::new();
    let mut now = Instant::now();
    let mut last: Option<LastWrite> = None;
    let mut ops = 0;
    while !s.done() && ops < MAX_OPS {
        ops += 1;
        let before = ledger.counts();
        match s.byte() % 5 {
            0 => {
                let len = usize::from(s.byte() % 64);
                let bytes = s.bytes(len);
                let b = modes(&mut s);
                let a = modes(&mut s);
                let anchor = ledger.read_so_far().saturating_add(u64::from(s.byte()));
                s.step(&mut now);
                ledger.written(&bytes, b, a, anchor, now);
                last = Some(LastWrite {
                    bytes,
                    before: b,
                    anchor,
                });
            }
            1 => ledger.read(usize::from(s.u16())),
            2 => {
                let len = usize::from(s.u16() % 1024);
                let chunk = s.bytes(len);
                let at = phase(s.byte());
                let k = s.byte();
                let marks: Vec<PromptMark> = (0..(k & 3)).map(|_| mark(s.byte())).collect();
                s.step(&mut now);
                chunk_holes(&mut ledger, &chunk, at, &marks, k & 0x80 != 0, now);
                ledger.read(chunk.len());
            }
            3 => {
                let after = modes(&mut s);
                if let Some(w) = &last {
                    ledger.written(&w.bytes, w.before, after, w.anchor, now);
                }
            }
            _ => s.step(&mut now),
        }
        assert!(ledger.pending() <= MAX_PENDING);
        let c = ledger.counts();
        assert!(c.matched >= before.matched);
        assert!(c.abandoned >= before.abandoned);
        assert!(c.restarted >= before.restarted);
        assert!(c.over_budget >= before.over_budget);
        assert_eq!(ledger.counters(), (c.matched, c.abandoned));
    }
}

/// One chunk at the bytes read so far: the ranges named are in order,
/// apart, not empty and inside the chunk; a range already in the list is
/// left as it was; and a chunk whose echo the marks keep has none.
fn chunk_holes(
    ledger: &mut EchoLedger,
    chunk: &[u8],
    at: Phase,
    marks: &[PromptMark],
    prefilled: bool,
    now: Instant,
) {
    let mut out: Vec<Range<usize>> = Vec::new();
    if prefilled {
        out.push(SENTINEL);
    }
    let pos = ledger.read_so_far();
    ledger.holes(chunk, pos, at, marks, now, &mut out);
    let holes = if prefilled {
        assert_eq!(
            out.first(),
            Some(&SENTINEL),
            "the list before the call changed"
        );
        &out[1..]
    } else {
        &out[..]
    };
    let mut end = 0;
    for h in holes {
        assert!(h.start < h.end, "empty range {h:?}");
        assert!(h.start >= end, "range {h:?} before {end}");
        assert!(h.end <= chunk.len(), "range {h:?} past {}", chunk.len());
        end = h.end;
    }
    if keeps_echo(at, marks) {
        assert!(holes.is_empty(), "kept echo named: {holes:?}");
    }
}
