//! `split` target: chunking invariance and the split-point property.
//!
//! Spec 7 (`split`) and spec 8 ("Parser tail", "Snapshot"):
//! 1. the parser's normalised action sequence does not depend on where the
//!    input is split;
//! 2. replaying the exported parser tail into a fresh parser at ground and
//!    feeding the rest gives the same actions as the original parser;
//! 3. a [`Terminal`] fed the stream whole, fed it in chunks, and saved and
//!    restored at a split point then fed the rest, ends with equal
//!    `digest()` and equal `save_state()`.

use hermitty_vt_core::parser::Parser;
use hermitty_vt_core::snapshot::SaveOptions;
use hermitty_vt_core::{Config, Size, Terminal};

use crate::check::{self, Origin};
use crate::parser::{Action, ParserConfig, Recorder, check_tail, feed_chunks};
use crate::reader::Reader;

/// Input layout: config byte, split count byte (low 3 bits), that many
/// little-endian u16 split offsets (taken modulo the stream length + 1),
/// then the stream.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let h = r.u8();
    let cfg = ParserConfig::from_byte(h);
    let n = usize::from(r.u8() & 7);
    let raw: Vec<u16> = (0..n).map(|_| r.u16()).collect();
    let stream = r.rest();
    let mut cuts: Vec<usize> = raw
        .iter()
        .map(|&c| usize::from(c) % (stream.len() + 1))
        .collect();
    cuts.sort_unstable();

    parser_chunks(&cfg, stream, &cuts);
    if let Some(&at) = cuts.first() {
        parser_tail_replay(&cfg, stream, at);
    }
    terminal_chunks(&cfg, h, stream, &cuts);
}

fn parser_chunks(cfg: &ParserConfig, stream: &[u8], cuts: &[usize]) {
    let mut whole = cfg.parser();
    let mut a = cfg.recorder(true);
    whole.advance(&mut a, stream);

    let mut split = cfg.parser();
    let mut b = cfg.recorder(true);
    feed_chunks(&mut split, &mut b, stream, cuts);
    check_tail(&split);

    assert_eq!(a.actions, b.actions, "actions depend on chunking");
    assert_eq!(whole.at_ground(), split.at_ground());
    assert_eq!(whole.tail(), split.tail(), "tail depends on chunking");
}

/// Actions recorded since the last `dcs_hook`, if a DCS is open: the part of
/// the original parser's output a tail replay re-creates.
fn open_dcs(rec: &Recorder) -> Vec<Action> {
    if !rec.hooked {
        return Vec::new();
    }
    let start = rec
        .actions
        .iter()
        .rposition(|a| matches!(a, Action::Hook(_)))
        .expect("hooked without a recorded hook");
    rec.actions[start..].to_vec()
}

fn parser_tail_replay(cfg: &ParserConfig, stream: &[u8], at: usize) {
    let (head, rest) = stream.split_at(at);
    let mut a = cfg.parser();
    let mut ra = cfg.recorder(true);
    a.advance(&mut ra, head);
    let carry = open_dcs(&ra);
    let tail_bytes = a.tail().bytes.to_vec();
    let discarding = a.tail().discarding;

    let mut b: Parser = cfg.parser();
    b.set_mode(a.mode());
    let mut rb = cfg.recorder(true);
    rb.mode = ra.mode;
    b.restore_tail(
        &mut rb,
        hermitty_vt_core::parser::ParserTail {
            bytes: &tail_bytes,
            discarding,
        },
    );
    // Spec 8: no dispatch completes while replaying a tail; only an open DCS
    // is re-created (hook and buffered data).
    assert!(
        rb.actions
            .iter()
            .all(|x| matches!(x, Action::Hook(_) | Action::Put(_))),
        "tail replay dispatched: {:?}",
        rb.actions
    );
    assert_eq!(b.tail(), a.tail(), "restored tail differs");

    ra.actions = carry;
    a.advance(&mut ra, rest);
    b.advance(&mut rb, rest);
    assert_eq!(ra.actions, rb.actions, "tail replay diverged");
    assert_eq!(a.tail(), b.tail());
    assert_eq!(a.mode(), b.mode());
}

fn terminal_config(h: u8) -> Config {
    let mut c = Config {
        size: Size::new(40, 12),
        ..Config::default()
    };
    c.c1 = ParserConfig::from_byte(h).c1;
    c.limits.osc_max_bytes = ParserConfig::from_byte(h).limits.osc_max_bytes;
    c.limits.scrollback_rows = 64;
    c.ambiguous_wide = h & 0x20 != 0;
    c.reports.rectangle_checksum = h & 0x40 != 0;
    c
}

fn terminal_chunks(cfg: &ParserConfig, h: u8, stream: &[u8], cuts: &[usize]) {
    let _ = cfg;
    let config = terminal_config(h);
    let opts = SaveOptions::default();

    let mut whole = Terminal::new(config.clone());
    whole.advance(stream);
    check::terminal(&whole, Origin::Stream);
    let _ = check::drain(&mut whole);

    let mut chunked = Terminal::new(config.clone());
    let mut start = 0;
    for &c in cuts {
        chunked.advance(&stream[start..c]);
        start = c;
    }
    chunked.advance(&stream[start..]);
    let _ = check::drain(&mut chunked);

    assert_eq!(
        whole.digest(),
        chunked.digest(),
        "digest depends on chunking"
    );
    let saved = whole.save_state(&opts);
    assert_eq!(
        saved,
        chunked.save_state(&opts),
        "state depends on chunking"
    );

    let at = cuts.first().copied().unwrap_or(stream.len() / 2);
    let mut head = Terminal::new(config.clone());
    head.advance(&stream[..at]);
    let snap = head.save_state(&opts);
    let mut resumed = Terminal::restore_state(&snap, config)
        .unwrap_or_else(|e| panic!("restore of a fresh save failed: {e}"));
    assert_eq!(resumed.save_state(&opts), snap, "restore(save(t)) != t");
    resumed.advance(&stream[at..]);
    check::terminal(&resumed, Origin::Stream);
    assert_eq!(
        whole.digest(),
        resumed.digest(),
        "split-point digest differs"
    );
    assert_eq!(
        saved,
        resumed.save_state(&opts),
        "split-point state differs"
    );
}
