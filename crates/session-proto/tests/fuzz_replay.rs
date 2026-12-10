//! Replays the cargo-fuzz project's committed seeds and regressions
//! (`fuzz/seeds/<target>/`, `fuzz/regressions/<target>/`) through the same
//! bodies the fuzz binaries run, on the stable toolchain
//! (docs/specs/remote-sessions.md 23.4; `just fuzz-regressions`).
#![cfg(feature = "codec")]

use std::path::Path;

type Body = fn(&[u8]);

const TARGETS: &[(&str, Body)] = &[
    ("frames", crabitty_session_proto::fuzz::frames),
    ("history_page", crabitty_session_proto::fuzz::history_page),
    ("layout_doc", crabitty_session_proto::fuzz::layout_doc),
    ("messages", crabitty_session_proto::fuzz::messages),
    ("records", crabitty_session_proto::fuzz::records),
    ("snapshot", crabitty_session_proto::fuzz::snapshot),
    ("zstd_bounded", crabitty_session_proto::fuzz::zstd_bounded),
    ("token_text", crabitty_session_proto::fuzz::token_text),
];

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    for (name, body) in TARGETS {
        let mut n = 0;
        for sub in ["seeds", "regressions"] {
            let dir = base.join(sub).join(name);
            let entries =
                std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            for entry in entries {
                let path = entry.unwrap().path();
                let data = std::fs::read(&path).unwrap();
                let r = std::panic::catch_unwind(|| body(&data));
                assert!(r.is_ok(), "{} panics", path.display());
                n += 1;
            }
        }
        assert!(n > 0, "no seeds for {name}");
    }
}

/// The `messages` seeds reach every kind of every lane, the Phase 6 kinds
/// from 0x80 up included: each seed, framed exactly as the fuzz body frames
/// it, decodes to a message of the kind its second byte names. The Phase 6
/// kinds also have a seed with the split flag (two fragments), written
/// beside the plain one when `SESSION_PROTO_BLESS` is set.
#[test]
fn messages_seeds_reach_every_kind() {
    use crabitty_session_proto::{Lane, kind_of, kind_table};
    use std::collections::BTreeSet;

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/messages");
    let bless = std::env::var_os("SESSION_PROTO_BLESS").is_some();
    let mut reached = BTreeSet::new();
    let mut split_reached = BTreeSet::new();
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for path in names {
        let data = std::fs::read(&path).unwrap();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let wire = crabitty_session_proto::fuzz::messages_wire(&data)
            .unwrap_or_else(|| panic!("{file}: shorter than two bytes"));
        let mut d = crabitty_session_proto::fuzz::messages_decoder();
        d.push(&wire)
            .unwrap_or_else(|e| panic!("{file}: framing refused: {e}"));
        let m = d
            .next()
            .unwrap_or_else(|e| panic!("{file}: refused: {e}"))
            .unwrap_or_else(|| panic!("{file}: no message"));
        let (lane, kind, name) = kind_of(&m);
        assert_eq!((lane as u8, kind), (data[0] & 0x7F, data[1]), "{file}");
        let split = data[0] & 0x80 != 0;
        if split {
            assert_eq!(file, format!("{name}-split"));
            split_reached.insert(kind);
        } else {
            assert_eq!(file, name, "a seed named after another kind");
            reached.insert((lane as u8, kind));
            if lane == Lane::Control && kind >= 0x70 && data.len() > 3 {
                let mut s = data.clone();
                s[0] |= 0x80;
                let p = dir.join(format!("{name}-split"));
                if bless {
                    std::fs::write(&p, &s).unwrap();
                    split_reached.insert(kind);
                } else {
                    assert_eq!(
                        std::fs::read(&p).ok().as_deref(),
                        Some(&s[..]),
                        "{}",
                        p.display()
                    );
                }
            }
        }
    }
    let all: BTreeSet<(u8, u8)> = kind_table().map(|(l, k, _)| (l as u8, k)).collect();
    assert_eq!(reached, all, "a kind without a messages seed");
    assert!(
        all.iter().any(|(l, k)| *l == 0 && *k >= 0x80) && reached.iter().any(|(_, k)| *k >= 0x80),
        "kinds from 0x80 up are reached"
    );
    let phase6_with_body: BTreeSet<u8> = all
        .iter()
        .filter(|(l, k)| *l == 0 && *k >= 0x70)
        .map(|(_, k)| *k)
        .collect();
    assert!(split_reached.is_subset(&phase6_with_body));
    assert!(
        split_reached.len() >= 30,
        "split seeds: {}",
        split_reached.len()
    );
}

/// Broken, this shows the decoder taking an ssh intent that opens no pane
/// (the regression input kept for it would decode), or that input no
/// longer reaching the check it was kept for (refused for another reason,
/// such as its framing). Inputs the decoder must refuse are kept under
/// `fuzz/regressions/messages/`, never among the seeds, which must each
/// decode to their kind (`messages_seeds_reach_every_kind`).
#[test]
fn the_ssh_intent_that_opens_no_pane_stays_refused() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/regressions/messages/intent-ssh-not-a-pane");
    let data = std::fs::read(&path).unwrap();
    let wire = crabitty_session_proto::fuzz::messages_wire(&data).expect("two bytes or more");
    let mut d = crabitty_session_proto::fuzz::messages_decoder();
    d.push(&wire).expect("framing");
    assert_eq!(
        d.next(),
        Err(crabitty_session_proto::ProtoError::Malformed(
            "an ssh intent opens a pane"
        ))
    );
}
