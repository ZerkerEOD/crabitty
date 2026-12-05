//! Golden bytes for every message kind (spec 6.14): each sample is framed
//! (one frame, no compression) and compared with
//! `tests/fixtures/messages/<lane>-<kind>-<name>.bin`; each fixture decodes
//! back to its sample. Changing a fixture changes the protocol.
//!
//! Running this test with `SESSION_PROTO_BLESS=1` set (`cargo test -p
//! <this crate> --test golden`) rewrites the fixtures and the fuzz seeds
//! derived from them.
#![cfg(feature = "codec")]

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::{
    Decoder, Encoder, FRAME_HEADER_LEN, Lane, Limits, Message, features, kind_of, kind_table,
};

use support::samples;

fn dir(sub: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(sub)
}

fn bless() -> bool {
    std::env::var_os("SESSION_PROTO_BLESS").is_some()
}

fn lane_name(l: Lane) -> &'static str {
    match l {
        Lane::Control => "control",
        Lane::Input => "input",
        Lane::Stream => "stream",
        Lane::Bulk => "bulk",
        Lane::Plugin => "plugin",
    }
}

fn frame(m: &Message) -> Vec<u8> {
    let mut out = Vec::new();
    Encoder::new(1 << 20, false).encode(m, &mut out).unwrap();
    out
}

fn decoder() -> Decoder {
    let mut d = Decoder::new(Limits::default());
    // `PROMOTE`, `SHARING`, `ROSTER` and `ACCOUNT_IDS` by name: `OFFERED`
    // does not hold each of them on every platform, and their kinds have
    // fixtures on every platform.
    d.set_features(
        features::OFFERED
            | features::PROMOTE
            | features::SHARING
            | features::ROSTER
            | features::ACCOUNT_IDS,
    );
    d
}

fn check_or_write(path: &Path, bytes: &[u8]) {
    if bless() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        return;
    }
    let want = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        want == bytes,
        "{} differs from the encoder's bytes",
        path.display()
    );
}

#[test]
fn every_kind_has_a_golden_fixture() {
    let all = samples::all();
    let mut seen = BTreeSet::new();
    let fixtures = dir("tests/fixtures/messages");
    for m in &all {
        let (lane, kind, name) = kind_of(m);
        assert_ne!(name, "?");
        assert!(seen.insert((lane as u8, kind)), "{name} twice");
        let bytes = frame(m);
        assert_eq!(bytes.len() - FRAME_HEADER_LEN, {
            let h =
                crabitty_session_proto::FrameHeader::parse(bytes.first_chunk().unwrap()).unwrap();
            assert_eq!((h.lane, h.kind, h.flags), (lane, kind, 0));
            h.len as usize
        });
        let file = fixtures.join(format!("{}-{kind:02x}-{name}.bin", lane_name(lane)));
        check_or_write(&file, &bytes);
        // The fixture decodes to the sample.
        let mut d = decoder();
        d.push(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(d.next().unwrap().as_ref(), Some(m), "{name}");
        assert_eq!(d.next().unwrap(), None);

        if bless() {
            let seeds = dir("fuzz/seeds");
            // The frames target reads a piece size first.
            let mut f = vec![7u8];
            f.extend_from_slice(&bytes);
            std::fs::write(seeds.join("frames").join(name), f).unwrap();
            let mut msg = vec![lane as u8, kind];
            msg.extend_from_slice(&bytes[FRAME_HEADER_LEN..]);
            std::fs::write(seeds.join("messages").join(name), msg).unwrap();
        }
    }
    let table: BTreeSet<(u8, u8)> = kind_table().map(|(l, k, _)| (l as u8, k)).collect();
    assert_eq!(seen, table, "a kind without a sample");
    // No stray fixture files.
    let files = std::fs::read_dir(&fixtures).unwrap().count();
    assert_eq!(files, all.len());
}

#[test]
fn nested_enums_are_pinned() {
    // Every intent in one Intent message each: the variant indices of
    // `Intent`, `Axis`, `Dir` and friends are part of the wire.
    let mut bytes = Vec::new();
    for (i, intent) in samples::intents().into_iter().enumerate() {
        bytes.extend(frame(&Message::Control(ControlMsg::Intent {
            id: i as u64,
            rev: 1,
            intent,
        })));
    }
    check_or_write(&dir("tests/fixtures/nested-intents.bin"), &bytes);
    let mut d = decoder();
    d.push(&bytes).unwrap();
    let mut n = 0;
    while let Some(m) = d.next().unwrap() {
        let Message::Control(ControlMsg::Intent { intent, .. }) = m else {
            panic!()
        };
        assert_eq!(intent, samples::intents()[n]);
        n += 1;
    }
    assert_eq!(n, samples::intents().len());
}

#[test]
fn a_session_of_messages_round_trips_through_the_scheduler_with_compression() {
    let mut e = Encoder::new(64 << 10, true);
    for m in samples::all() {
        e.queue(&m).unwrap();
    }
    let mut wire = Vec::new();
    while e.next_frame(&mut wire).is_some() {}
    let mut d = decoder();
    // In odd-sized reads.
    let mut got = Vec::new();
    for chunk in wire.chunks(777) {
        d.push(chunk).unwrap();
        while let Some(m) = d.next().unwrap() {
            got.push(m);
        }
    }
    let mut want = samples::all();
    // Scheduling reorders by lane priority; compare as multisets per lane.
    let key = |m: &Message| format!("{m:?}");
    got.sort_by_key(key);
    want.sort_by_key(key);
    assert_eq!(got, want);
}

/// Seeds of the targets without golden fixtures (written when blessing;
/// checked to exist otherwise).
#[test]
fn other_fuzz_seeds() {
    let seeds = dir("fuzz/seeds");
    let doc = postcard::to_stdvec(&samples::layout()).unwrap();
    let mut records = Vec::new();
    {
        use crabitty_session_proto::records::{Record, append};
        append(&mut records, &Record::Data(b"hello\r\n"));
        append(
            &mut records,
            &Record::Resized {
                cols: 80,
                rows: 24,
                cell_w: 9,
                cell_h: 18,
            },
        );
        append(&mut records, &Record::Digest(0x0123_4567_89AB_CDEF));
        append(&mut records, &Record::ImageUploadAborted);
    }
    let text = b"drwxr-xr-x 2 user user 4096 Nov 16 src\r\n".repeat(100);
    let mut zstd_text = vec![64, 0];
    zstd_text.extend(crabitty_session_proto::compress_body(&text));
    // An RLE bomb: 16 blocks of 128 KiB of one byte, 4 bytes each.
    let mut bomb = vec![64, 0, 0x28, 0xB5, 0x2F, 0xFD, 0x00, 7 << 3];
    for i in 0..16u32 {
        let h = u32::from(i == 15) | (1 << 1) | ((128u32 << 10) << 3);
        bomb.extend_from_slice(&h.to_le_bytes()[..3]);
        bomb.push(b'A');
    }
    let files: [(&str, &str, Vec<u8>); 4] = [
        ("layout_doc", "sample", doc),
        ("records", "all-kinds", records),
        ("zstd_bounded", "text", zstd_text),
        ("zstd_bounded", "rle-bomb", bomb),
    ];
    for (target, name, bytes) in files {
        let path = seeds.join(target).join(name);
        check_or_write(&path, &bytes);
    }
}
