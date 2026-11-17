//! Snapshot round trips over the corpus scenarios of spec 6.14 (`basic`,
//! `alt-screen`, `images`, `wide`, `links`) plus the recorded program
//! streams of the conformance corpus, golden containers in
//! `tests/fixtures/snapshots/`, and the measured zstd ratio of the encoder
//! (spec 6.2: "WP-PROTO measures").
//!
//! The wire form (blob references) is compared as data and restored with
//! `Deferred` images that the blobs then fill; history pages complete a
//! partial snapshot.
#![cfg(feature = "codec")]

use std::path::{Path, PathBuf};

use hermitty_session_proto::snapshot::{self, EncodeOptions};
use hermitty_session_proto::{Limits, compress_body, decompress_bounded};
use hermitty_vt_core::grid::Size;
use hermitty_vt_core::snapshot::{DeferredPayload, SaveOptions, SavedImageData, SavedState};
use hermitty_vt_core::{Config, Terminal};

fn dir(sub: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(sub)
}

/// The scenarios: name and the bytes fed to a 40 × 10 terminal.
fn scenarios() -> Vec<(&'static str, Vec<u8>)> {
    let mut basic = Vec::new();
    basic.extend_from_slice(b"\x1b]0;build log\x07\x1b]7;file://host/srv/app\x07");
    for i in 0..30 {
        basic.extend_from_slice(
            format!("\x1b[3{}mline {i}\x1b[0m: \x1b[1msome output\x1b[22m that wraps past forty columns\r\n", i % 8)
                .as_bytes(),
        );
    }
    basic.extend_from_slice(
        b"\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07",
    );
    basic.extend_from_slice(b"\x1b[3g\x1b[5G\x1bH\x1b[?1h\x1b[4h\x1b[2;8r\x1b[1 q\x1b[?2004h");

    let alt = b"primary text\r\nmore\x1b7\x1b[?1049h\x1b[2J\x1b[H\x1b[44malternate\x1b[5;10Hthere\x1b[?1006h\x1b[?1002h"
        .to_vec();

    // A 2 × 2 RGB image transmitted and placed, a second one transmitted
    // only, and a chunked upload in progress.
    let images = b"before\r\n\x1b_Ga=T,f=24,s=2,v=2,i=1;AAAAAAAAAAAAAAAA\x1b\\after\r\n\
\x1b_Ga=t,f=32,s=1,v=1,i=2;/wAA/w==\x1b\\\
\x1b_Ga=t,f=24,s=2,v=2,i=3,m=1;AAAA\x1b\\"
        .to_vec();

    let wide =
        "漢字かな交じり文 and emoji 👩‍💻 e\u{301} 🇫🇷 at the end 漢漢漢漢漢\r\n\u{1F600}x\u{FE0F}"
            .as_bytes()
            .to_vec();

    let links = b"\x1b]8;id=a;https://example.com/a\x1b\\first link that wraps across the row boundary\x1b]8;;\x1b\\ \
\x1b]8;;https://example.com/b\x1b\\second\x1b]8;;\x1b\\\r\n\x1b]8;;mailto:x@example.com\x1b\\mail\x1b]8;;\x1b\\"
        .to_vec();

    vec![
        ("basic", basic),
        ("alt-screen", alt),
        ("images", images),
        ("wide", wide),
        ("links", links),
    ]
}

fn terminal(bytes: &[u8], cols: u16, rows: u16) -> Terminal {
    let mut c = Config {
        size: Size::new(cols, rows),
        cell_pixels: (9, 18),
        ..Config::default()
    };
    c.limits.images.max_memory_bytes = 64 << 20;
    let mut t = Terminal::new(c);
    t.advance(bytes);
    t
}

/// `s` as the wire decodes it: pixel data replaced by `Deferred` with the
/// blob index as the tag.
fn deferred(s: &SavedState, blobs: &[(snapshot::BlobRef, Vec<u8>)]) -> SavedState {
    let mut s = s.clone();
    for img in &mut s.images.images {
        let (bytes, payload) = match &img.data {
            SavedImageData::Encoded {
                format,
                zlib,
                bytes,
            } => (
                bytes.clone(),
                DeferredPayload::Encoded {
                    format: *format,
                    zlib: *zlib,
                },
            ),
            SavedImageData::Decoded(b) => (b.clone(), DeferredPayload::Rgba),
            _ => continue,
        };
        let r = snapshot::blob_ref(&bytes);
        let tag = blobs.iter().position(|(b, _)| *b == r).unwrap() as u64;
        img.data = SavedImageData::Deferred {
            tag,
            payload,
            len: bytes.len() as u64,
        };
    }
    s
}

fn round_trip(name: &str, t: &Terminal) -> Vec<u8> {
    let s = t.save_state(&SaveOptions::default());
    let p = t.engine_params();
    let o = EncodeOptions {
        seq: 0x1234_5678,
        input_ack: 9,
        ..EncodeOptions::default()
    };
    let e = snapshot::encode(&s, &p, &o).unwrap();
    let d = snapshot::decode(&e.bytes, &Limits::default()).unwrap();
    assert_eq!(d.state, deferred(&s, &e.blobs), "{name}");
    assert_eq!(d.params, p, "{name}");
    assert_eq!((d.seq, d.input_ack), (0x1234_5678, 9));
    assert_eq!(
        d.blobs,
        e.blobs.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
        "{name}"
    );
    for (r, bytes) in &e.blobs {
        assert_eq!(snapshot::blob_ref(bytes), *r);
    }

    // Inline images: the exact state, which restores to an equal engine.
    let inline = snapshot::encode(
        &s,
        &p,
        &EncodeOptions {
            inline_images: true,
            ..o
        },
    )
    .unwrap();
    assert!(inline.blobs.is_empty());
    let d = snapshot::decode(&inline.bytes, &Limits::default()).unwrap();
    assert_eq!(d.state, s, "{name}");
    let (config, unchanged) = Config::default().with_engine_params(&d.params);
    assert!(unchanged);
    let back = Terminal::restore_state(&d.state, config).unwrap();
    assert_eq!(back.save_state(&SaveOptions::default()), s, "{name}");
    e.bytes
}

#[test]
fn corpus_scenarios_round_trip_and_match_their_golden_containers() {
    let bless = std::env::var_os("SESSION_PROTO_BLESS").is_some();
    for (name, bytes) in scenarios() {
        let t = terminal(&bytes, 40, 10);
        let s = t.save_state(&SaveOptions::default());
        if name == "images" {
            assert!(s.images.images.len() >= 2, "{:?}", s.images);
            assert!(s.images.upload.is_some());
        }
        if name == "alt-screen" {
            assert!(s.alternate.is_some());
        }
        if name == "links" {
            assert!(!s.hyperlinks.is_empty());
        }
        let wire = round_trip(name, &t);
        let path = dir("tests/fixtures/snapshots").join(format!("{name}.hmss"));
        if bless {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &wire).unwrap();
            std::fs::write(dir("fuzz/seeds/snapshot").join(name), &wire).unwrap();
        } else {
            let want = std::fs::read(&path).unwrap();
            assert!(want == wire, "{} differs", path.display());
        }
    }
}

fn recorded() -> Vec<(String, Vec<u8>)> {
    let root = dir("../vt-conformance/corpus/recorded");
    let mut v: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(p.join("stream.bin")).unwrap())
        })
        .collect();
    v.sort();
    v
}

#[test]
fn recorded_program_streams_round_trip() {
    let recs = recorded();
    assert!(recs.len() >= 5);
    for (name, bytes) in recs {
        // Snapshots at several split points of each stream.
        for cut in [bytes.len() / 3, bytes.len() / 2, bytes.len()] {
            let t = terminal(&bytes[..cut], 80, 24);
            round_trip(&name, &t);
        }
    }
}

#[test]
fn history_pages_round_trip_over_the_corpus() {
    let (_, bytes) = &scenarios()[0];
    let t = terminal(bytes, 40, 10);
    let s = t.save_state(&SaveOptions::default());
    let page = hermitty_vt_core::snapshot::SavedHistoryPage {
        geometry_epoch: s.primary.geometry_epoch,
        first_row: s.primary.oldest_row_id,
        older_remaining: 0,
        styles: s.primary.styles.clone(),
        hyperlinks: s.hyperlinks.clone(),
        rows: s.primary.history.clone(),
    };
    assert!(!page.rows.is_empty());
    let b = snapshot::encode_page(&page).unwrap();
    assert_eq!(snapshot::decode_page(&b, &Limits::default()).unwrap(), page);
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(dir("fuzz/seeds/history_page").join("basic"), &b).unwrap();
    }
}

/// The wire form (pixels as blob references) restores with `Deferred`
/// images, and the blobs fill them back to the saving engine's state
/// (spec 6.5; written in I1 once WP-VT accepted `Deferred`).
#[test]
fn deferred_images_restore_and_fill_from_their_blobs() {
    let (_, bytes) = scenarios()
        .into_iter()
        .find(|(n, _)| *n == "images")
        .unwrap();
    let t = terminal(&bytes, 40, 10);
    let s = t.save_state(&SaveOptions::default());
    let e = snapshot::encode(&s, &t.engine_params(), &EncodeOptions::default()).unwrap();
    assert!(!e.blobs.is_empty());
    let d = snapshot::decode(&e.bytes, &Limits::default()).unwrap();
    let (mut config, _) = Config::default().with_engine_params(&d.params);
    config.limits.images.max_memory_bytes = 64 << 20;
    let mut back = Terminal::restore_state(&d.state, config).unwrap();
    // Before the pixels arrive the state still says `Deferred`.
    assert_eq!(back.save_state(&SaveOptions::default()), d.state);
    for (tag, (r, blob)) in e.blobs.iter().enumerate() {
        assert_eq!(*r, snapshot::blob_ref(blob));
        assert!(back.provide_image_pixels(tag as u64, blob.clone()) >= 1);
    }
    // Encoded payloads become decode jobs again, as after any restore.
    let mut jobs = Vec::new();
    back.take_image_decodes(&mut jobs);
    let mut want = Terminal::restore_state(&s, back.config().clone()).unwrap();
    let mut want_jobs = Vec::new();
    want.take_image_decodes(&mut want_jobs);
    assert_eq!(jobs.len(), want_jobs.len());
    assert_eq!(
        back.save_state(&SaveOptions::default()),
        want.save_state(&SaveOptions::default())
    );
    // A blob of the wrong length marks its image failed, never panics.
    let mut short = Terminal::restore_state(&d.state, back.config().clone()).unwrap();
    assert!(short.provide_image_pixels(0, vec![0; 3]) >= 1);
    // Unknown tags fill nothing.
    assert_eq!(short.provide_image_pixels(u64::MAX, vec![0; 3]), 0);
}

/// A partial snapshot (newest history rows only) plus pages from
/// `save_history_page`, each through the wire codec, rebuild the full
/// scrollback (spec 6.6; written in I1 once WP-VT landed the pager).
#[test]
fn history_pages_complete_a_partial_snapshot() {
    let (_, bytes) = &scenarios()[0];
    let t = terminal(bytes, 40, 10);
    let full = t.save_state(&SaveOptions::default());
    assert!(
        full.primary.history.len() > 8,
        "{}",
        full.primary.history.len()
    );
    let partial = t.save_state(&SaveOptions {
        history_rows: Some(3),
    });
    let e = snapshot::encode(&partial, &t.engine_params(), &EncodeOptions::default()).unwrap();
    let d = snapshot::decode(&e.bytes, &Limits::default()).unwrap();
    let (mut config, _) = Config::default().with_engine_params(&d.params);
    config.limits.images.max_memory_bytes = 64 << 20;
    let mut mirror = Terminal::restore_state(&d.state, config).unwrap();
    let mut pages = 0;
    loop {
        let m = mirror.save_state(&SaveOptions::default());
        let before = m.primary.oldest_row_id + m.primary.history_omitted;
        let page = t.save_history_page(before, 4);
        let wire = snapshot::encode_page(&page).unwrap();
        let page = snapshot::decode_page(&wire, &Limits::default()).unwrap();
        let added = mirror.prepend_history(&page).unwrap();
        if added == 0 {
            break;
        }
        assert!(added <= 4);
        pages += 1;
        assert!(pages < 100, "paging does not end");
    }
    assert!(pages >= 2);
    let m = mirror.save_state(&SaveOptions::default());
    assert_eq!(m.primary.history_omitted, 0);
    assert_eq!(m.primary.history.len(), full.primary.history.len());
    assert_eq!(m, full);
}

/// The encoder's ratio on terminal data (spec 6.2 asks WP-PROTO to measure
/// it). Prints the numbers (`--nocapture`) and checks that compression
/// pays and decodes within the 1:256 cap.
#[test]
fn zstd_ratio_on_terminal_text() {
    let mut rows = Vec::new();
    let mut total = (0usize, 0usize);
    let mut sample = |what: String, raw: &[u8]| {
        let c = compress_body(raw);
        let mut back = Vec::new();
        decompress_bounded(&c, raw.len(), 256, &mut back).unwrap();
        assert_eq!(back, raw);
        total.0 += raw.len();
        total.1 += c.len();
        rows.push(format!(
            "{what:<28} {:>8} -> {:>7} bytes, ratio {:.2}",
            raw.len(),
            c.len(),
            raw.len() as f64 / c.len() as f64
        ));
    };
    for (name, bytes) in recorded() {
        sample(format!("stream {name}"), &bytes);
        let t = terminal(&bytes, 80, 24);
        let s = t.save_state(&SaveOptions::default());
        let e = snapshot::encode(&s, &t.engine_params(), &EncodeOptions::default()).unwrap();
        sample(format!("snapshot {name}"), &e.bytes);
    }
    let listing: Vec<u8> = (0..2000)
        .flat_map(|i| {
            format!(
                "-rw-r--r-- 1 user user {:>8} Nov 16 22:{:02} src/module_{i}.rs\r\n",
                i * 37 % 100_000,
                i % 60
            )
            .into_bytes()
        })
        .collect();
    sample("ls -l listing".into(), &listing);
    let big = terminal(&listing, 120, 40);
    let s = big.save_state(&SaveOptions::default());
    let e = snapshot::encode(&s, &big.engine_params(), &EncodeOptions::default()).unwrap();
    sample("snapshot of the listing".into(), &e.bytes);
    for r in &rows {
        eprintln!("{r}");
    }
    let ratio = total.0 as f64 / total.1 as f64;
    eprintln!(
        "overall: {} -> {} bytes, ratio {ratio:.2}",
        total.0, total.1
    );
    assert!(ratio > 2.0, "{ratio}");
}
