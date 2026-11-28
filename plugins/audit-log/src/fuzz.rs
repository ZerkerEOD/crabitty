//! The body of the cargo-fuzz target `records` (`fuzz/`), shared with the
//! stable mutation test (`tests/record_mutation.rs`), which also replays the
//! fuzz project's seeds and regressions.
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
