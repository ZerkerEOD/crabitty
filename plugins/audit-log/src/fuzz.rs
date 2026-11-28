//! The bodies of the cargo-fuzz targets (`fuzz/`): `records`, shared with
//! the stable mutation test (`tests/record_mutation.rs`), which also replays
//! the fuzz project's seeds and regressions; `frames` and `stream_redact`,
//! replayed by `tests/output_fuzz.rs`.
//!
//! The first byte selects what the rest is fed to:
//! 0: lines to the strict parser (a parsed record must re-encode to its
//! line exactly); 1: the verifier in export mode; 2: the verifier in
//! directory mode, split into segments at `\x00`; 3: the event decoder; 4:
//! the UI-event decoder; 5: the redactor; 6: the verifier in directory
//! mode over fork shapes (segments split at `\x00`, and the first
//! segment's second half written again after it, as a second writer
//! would), with the fork report's invariants.

use crabitty_plugin_rpc::value::Value;

use crate::record;
use crate::verify::{self, Mode, Options};

/// Runs one input; panics only on a broken invariant.
pub fn records(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    match sel % 7 {
        0 => {
            for l in rest.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l)
                    && r.known()
                {
                    assert_eq!(r.to_line().as_bytes(), l, "parsed record is not canonical");
                }
            }
        }
        1 => {
            let r = verify::verify_segments(
                &[("export".into(), rest.to_vec())],
                Mode::Export,
                &Options::default(),
            );
            assert!(r.records <= rest.len() as u64);
        }
        2 => {
            let segs: Vec<(String, Vec<u8>)> = rest
                .split(|&b| b == 0)
                .enumerate()
                .map(|(i, d)| (format!("seg-{i:010}-20261116.jsonl"), d.to_vec()))
                .collect();
            let anchor = Some((3, [0u8; 32]));
            let _ = verify::verify_segments(
                &segs,
                Mode::Directory,
                &Options {
                    anchor,
                    ..Options::default()
                },
            );
        }
        3 => {
            let _ = Vec::<crate::wit::Event>::from_bytes(rest);
        }
        4 => {
            let _ = crate::wit::UiEvent::from_bytes(rest);
        }
        6 => forks(rest),
        _ => {
            let text = String::from_utf8_lossy(rest);
            let out = crate::redact::redact(&text);
            assert!(out.len() <= text.len() + 64 * (text.len() + 1));
        }
    }
}

fn forks(rest: &[u8]) {
    let mut segs: Vec<(String, Vec<u8>)> = rest
        .split(|&b| b == 0)
        .enumerate()
        .map(|(i, d)| (format!("seg-{i:010}-20261116.jsonl"), d.to_vec()))
        .collect();
    if let Some((_, first)) = segs.first_mut() {
        let lines: Vec<Vec<u8>> = first
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        if lines.len() > 2 {
            let mut out = Vec::new();
            for l in lines.iter().chain(&lines[lines.len() / 2..]) {
                out.extend_from_slice(l);
                out.push(b'\n');
            }
            *first = out;
        }
    }
    let total: usize = segs.iter().map(|(_, d)| d.len()).sum();
    let r = verify::verify_segments(&segs, Mode::Directory, &Options::default());
    assert!(r.records <= total as u64);
    for f in &r.forks {
        for b in [&f.existing, &f.new] {
            assert_eq!(b.first_seq, f.seq);
            assert!(b.last_seq >= b.first_seq);
            assert!(b.first.line >= 1 && b.last.line >= 1);
        }
    }
    if !r.forks.is_empty() {
        assert!(r.broken.is_some(), "a fork is a break");
    }
    assert!(r.state_words().len() <= 512);
}

/// The body of the cargo-fuzz target `frames`: any bytes as an output
/// file, as a frame, as an event sequence and as a spool file. Never a
/// panic; memory bounded by the reader's limits.
pub fn frames(data: &[u8]) {
    use crate::frames::{self, FrameRef};
    use crate::okey::OutputKey;
    use crate::outstore::OutStore;
    use crate::store::{MemStore, Store};

    let key = OutputKey::from_bytes([0x42; 32]);
    if let Ok(ev) = frames::decode_events(data) {
        assert!(ev.len() <= data.len() / 5 + 1);
    }
    let _ = frames::decompress_events(data);
    let _ = frames::parse_file_header(data);
    // As a file: every frame it holds, read as a record would name it.
    let files = MemStore::new();
    let name = "out-0000000000-20261116.bin";
    files.put(name, data.to_vec());
    let mut at = frames::FILE_HEADER;
    for _ in 0..64 {
        let Some(rest) = data.get(at..) else { break };
        let Ok((raw, n)) = frames::parse_frame(rest) else {
            break;
        };
        let hash = frames::hex(&frames::out_hash(&raw.id, &[0; frames::BLIND], &[]));
        let f = FrameRef {
            file: name.into(),
            offset: at as u64,
            stored: n as u64,
            frame: frames::hex(&raw.id),
            hash,
        };
        for k in [None, Some(&key)] {
            let _ = frames::read_frame(&files, &f, k);
            let _ = frames::read_frame_limited(&files, &f, k, 4096);
        }
        at += n;
    }
    // As a spool file.
    let spool = MemStore::new();
    spool.put("x.part", data.to_vec());
    if let Ok(st) = OutStore::open(
        Box::new(MemStore::new()),
        Box::new(spool),
        "0123456789abcdef",
    ) {
        for k in [None, Some(&key)] {
            if let Ok(s) = st.spool_read("x.part", k) {
                assert!(s.events.len() <= data.len());
            }
        }
    }
    let _ = files.len(name);
}

/// The body of the cargo-fuzz target `stream_redact`: the first byte
/// gives how many split points follow (one byte each, positions scaled to
/// the rest); the rest is output. Any split gives the same redacted
/// output as none, and the output stays within its bound.
pub fn stream_redact(data: &[u8]) {
    use crate::redact::Redactor;
    use crate::redact_stream::{MAX_MARK, StreamRedactor, redact_all};

    static R: std::sync::OnceLock<Redactor> = std::sync::OnceLock::new();
    let r = R.get_or_init(Redactor::builtin);
    let Some((&n, rest)) = data.split_first() else {
        return;
    };
    let n = usize::from(n % 8).min(rest.len());
    let (points, input) = rest.split_at(n);
    let (whole, fired) = redact_all(r, input);
    assert!(whole.len() <= MAX_MARK * input.len() + MAX_MARK);
    let mut cuts: Vec<usize> = points
        .iter()
        .map(|&p| usize::from(p) * input.len() / 255)
        .collect();
    cuts.sort_unstable();
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    let mut at = 0;
    for c in cuts.into_iter().chain(std::iter::once(input.len())) {
        s.push(r, &input[at..c], &mut out);
        at = c;
    }
    s.finish(r, &mut out);
    assert_eq!(out, whole, "a split changed the output");
    assert_eq!(s.fired(), fired.as_slice());
}
