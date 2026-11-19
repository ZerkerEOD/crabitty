//! Property tests: chunk invariance on the conformance corpus and on generated
//! streams, the tail export and replay property (spec section 8), and no panic
//! with bounded memory on arbitrary bytes.

mod parser_support;

use crabitty_vt_core::config::{C1Policy, Limits};
use crabitty_vt_core::parser::{Parser, ParserTail};
use parser_support::{Action, Recorder, Rng, corpus_streams, generate, normalize, small_limits};

struct Run {
    actions: Vec<Action>,
    tail: Vec<u8>,
    discarding: bool,
    mode: crabitty_vt_core::parser::ParserMode,
}

fn run_chunks<'a>(
    limits: &Limits,
    c1: C1Policy,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> Run {
    let mut p = Parser::new(limits, c1);
    let mut r = Recorder::with_mode_switching();
    for c in chunks {
        p.advance(&mut r, c);
    }
    Run {
        actions: normalize(&r.actions),
        tail: p.tail().bytes.to_vec(),
        discarding: p.tail().discarding,
        mode: p.mode(),
    }
}

fn assert_same(a: &Run, b: &Run, what: &str) {
    assert_eq!(a.actions, b.actions, "{what}: actions");
    assert_eq!(a.tail, b.tail, "{what}: tail");
    assert_eq!(a.discarding, b.discarding, "{what}: discarding");
    assert_eq!(a.mode, b.mode, "{what}: mode");
}

/// Whole vs every single split vs byte-at-a-time vs random chunkings.
fn check_chunk_invariance(
    limits: &Limits,
    c1: C1Policy,
    bytes: &[u8],
    rng: &mut Rng,
    every_split: bool,
    name: &str,
) {
    let whole = run_chunks(limits, c1, [bytes]);
    if every_split {
        for k in 0..=bytes.len() {
            let (a, b) = bytes.split_at(k);
            assert_same(
                &whole,
                &run_chunks(limits, c1, [a, b]),
                &format!("{name} split {k}"),
            );
        }
    }
    assert_same(
        &whole,
        &run_chunks(limits, c1, bytes.chunks(1)),
        &format!("{name} bytewise"),
    );
    for _ in 0..8 {
        let mut chunks = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let n = 1 + rng.below(rest.len().min(17));
            let (a, b) = rest.split_at(n);
            chunks.push(a);
            rest = b;
        }
        assert_same(
            &whole,
            &run_chunks(limits, c1, chunks),
            &format!("{name} random"),
        );
    }
}

/// Removes the trailing in-progress DCS (hook plus puts without unhook): the
/// executor buffers it and it is not part of a snapshot; replaying the tail
/// rebuilds it.
fn committed(actions: &[Action]) -> &[Action] {
    let mut end = actions.len();
    for (i, a) in actions.iter().enumerate().rev() {
        match a {
            Action::Put(_) => {}
            Action::Hook { .. } => {
                end = i;
                break;
            }
            _ => break,
        }
    }
    &actions[..end]
}

/// feed(a) + export + restore + feed(b) == feed(a + b), for every split.
fn check_tail_replay(limits: &Limits, c1: C1Policy, bytes: &[u8], name: &str) {
    let whole = run_chunks(limits, c1, [bytes]);
    for k in 0..=bytes.len() {
        let (a, b) = bytes.split_at(k);
        let mut pa = Parser::new(limits, c1);
        let mut ra = Recorder::with_mode_switching();
        pa.advance(&mut ra, a);
        let tail_bytes = pa.tail().bytes.to_vec();
        let tail = ParserTail {
            bytes: &tail_bytes,
            discarding: pa.tail().discarding,
        };
        assert_eq!(pa.at_ground(), tail_bytes.is_empty() && !tail.discarding);

        // A fresh parser and executor; the executor's mode state is part of
        // the snapshot, so the recorder starts in the same grammar.
        let mut pb = Parser::new(limits, c1);
        pb.set_mode(pa.mode());
        let mut rb = Recorder::with_mode_switching();
        if pa.mode() == crabitty_vt_core::parser::ParserMode::Vt52 {
            // Put the emulated executor in VT52 without emitting actions.
            let mut tmp = Parser::new(limits, c1);
            tmp.advance(&mut rb, b"\x1b[?2l");
            rb.actions.clear();
        }
        pb.restore_tail(&mut rb, tail);
        let replayed = normalize(&rb.actions);
        assert!(
            replayed
                .iter()
                .all(|x| matches!(x, Action::Hook { .. } | Action::Put(_))),
            "{name} split {k}: replay must not complete anything: {replayed:?}"
        );
        assert_eq!(
            pb.tail().bytes,
            &tail_bytes[..],
            "{name} split {k}: tail round-trips"
        );
        assert_eq!(pb.tail().discarding, tail.discarding);
        pb.advance(&mut rb, b);

        let first = normalize(&ra.actions);
        let mut combined = committed(&first).to_vec();
        combined.extend(rb.actions);
        assert_eq!(normalize(&combined), whole.actions, "{name} split {k}");
        assert_eq!(
            pb.tail().bytes,
            &whole.tail[..],
            "{name} split {k}: final tail"
        );
        assert_eq!(pb.mode(), whole.mode, "{name} split {k}: mode");
    }
}

#[test]
fn corpus_chunk_invariance() {
    let mut rng = Rng::new(1);
    for (name, bytes) in corpus_streams() {
        for c1 in [C1Policy::Ignore, C1Policy::Execute] {
            check_chunk_invariance(&Limits::default(), c1, &bytes, &mut rng, true, &name);
        }
    }
}

#[test]
fn corpus_tail_replay() {
    for (name, bytes) in corpus_streams() {
        check_tail_replay(&Limits::default(), C1Policy::Ignore, &bytes, &name);
    }
}

#[test]
fn generated_chunk_invariance() {
    let mut rng = Rng::new(0x5eed);
    for i in 0..300 {
        let bytes = generate(&mut rng, 30);
        let c1 = if i % 2 == 0 {
            C1Policy::Ignore
        } else {
            C1Policy::Execute
        };
        let limits = if i % 3 == 0 {
            Limits::default()
        } else {
            small_limits()
        };
        check_chunk_invariance(
            &limits,
            c1,
            &bytes,
            &mut rng,
            i % 10 == 0,
            &format!("gen {i}"),
        );
    }
}

#[test]
fn generated_tail_replay() {
    let mut rng = Rng::new(0xdec0de);
    for i in 0..120 {
        let bytes = generate(&mut rng, 14);
        let c1 = if i % 2 == 0 {
            C1Policy::Ignore
        } else {
            C1Policy::Execute
        };
        let limits = if i % 3 == 0 {
            Limits::default()
        } else {
            small_limits()
        };
        check_tail_replay(&limits, c1, &bytes, &format!("gen {i}"));
    }
}

#[test]
fn representative_streams_tail_replay() {
    let streams: [&[u8]; 10] = [
        // DCS ignore (invalid header, then data over the cap) with ST split
        // between ESC and '\'.
        b"\x1bP1?data\x1b\\x\x1bPq0123456789012345678901234567890123456789012345678901234\x1b\\y",
        b"plain \x1b[1;31mred\x1b[m and \xe2\x82\xac euro\r\n",
        b"\x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\",
        b"\x1bP1$qm\x1b\\\x1bP+q544e\x1b\\after",
        b"\x1b_Gf=100;AAAA\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\",
        b"\x1b[?2l\x1bY%*\x1bA\x1b<\x1b[2J",
        b"\x1b[38:2::1:2:3;4:3m\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;20;21;22;23;24;25;26;27;28;29;30;31;32;33;34m",
        b"\x1b]0;0123456789012345678901234567890123456789012345\x07z",
        b"\x1b]0;0123456789012345678901234567890123456789012345\x1b\x1b\\z",
        b"\x1b[1\n2\x18\x1b(\x1a\x1b[\x7f\xc2\x9b1m\xf0\x9f\x98\x80",
    ];
    for (i, s) in streams.iter().enumerate() {
        for c1 in [C1Policy::Ignore, C1Policy::Execute] {
            check_tail_replay(&small_limits(), c1, s, &format!("stream {i}"));
            check_tail_replay(&Limits::default(), c1, s, &format!("stream {i}"));
        }
    }
}

/// The tail never exceeds the largest payload cap plus a small header.
fn tail_bound(l: &Limits) -> usize {
    // DCS header: ESC P, marker, 32 params of up to 6 bytes plus separators,
    // overflow separator, 2 intermediates, final; plus pending ESC and 3
    // UTF-8 bytes.
    let header = 2 + 1 + 32 * 7 + 1 + 2 + 1 + 1 + 3;
    l.osc_max_bytes.max(l.apc_max_bytes).max(l.dcs_max_bytes) + header
}

#[test]
fn arbitrary_bytes_never_panic_and_tail_stays_bounded() {
    let mut rng = Rng::new(42);
    for (i, limits) in [small_limits(), Limits::default()].iter().enumerate() {
        let bound = tail_bound(limits);
        for c1 in [C1Policy::Ignore, C1Policy::Execute] {
            let mut p = Parser::new(limits, c1);
            let mut r = Recorder::with_mode_switching();
            let mut max_tail = 0;
            for round in 0..2000 {
                let n = rng.below(512);
                let chunk: Vec<u8> = if round % 2 == 0 {
                    (0..n).map(|_| rng.byte()).collect()
                } else {
                    generate(&mut rng, 6)
                };
                p.advance(&mut r, &chunk);
                max_tail = max_tail.max(p.tail().bytes.len());
                assert!(
                    p.tail().bytes.len() <= bound,
                    "limits {i}: tail {} > {bound}",
                    p.tail().bytes.len()
                );
                r.actions.clear();
            }
            assert!(max_tail > 0);
        }
    }
}

#[test]
fn long_hostile_sequences_keep_the_tail_small() {
    let l = Limits::default();
    let cases: Vec<Vec<u8>> = vec![
        // Endless parameters, digits, separators.
        [&b"\x1b["[..], &b"9;".repeat(100_000)].concat(),
        [&b"\x1b["[..], &b"9".repeat(100_000)].concat(),
        [&b"\x1b["[..], &b"0".repeat(100_000)].concat(),
        [&b"\x1b[?"[..], &b"?".repeat(100_000)].concat(),
        [&b"\x1b"[..], &b"!".repeat(100_000)].concat(),
        [&b"\x1b[1"[..], &b" ".repeat(100_000)].concat(),
        [&b"\x1bP"[..], &b"1;".repeat(100_000)].concat(),
        [&b"\x1b"[..], &b"\x7f".repeat(100_000)].concat(),
        [&b"\x1b[1"[..], &"é".repeat(50_000).into_bytes()].concat(),
        [&b"\x1bPq"[..], &b"#".repeat(100_000)].concat(),
    ];
    for (i, c) in cases.iter().enumerate() {
        let mut p = Parser::new(&l, C1Policy::Ignore);
        let mut r = Recorder::new();
        p.advance(&mut r, c);
        assert!(
            p.tail().bytes.len() <= tail_bound(&l),
            "case {i}: {}",
            p.tail().bytes.len()
        );
        assert!(
            p.tail().bytes.len() <= 512 || i == 9,
            "case {i}: header states stay tiny"
        );
    }
}
