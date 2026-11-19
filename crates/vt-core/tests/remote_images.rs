//! Remote-session additions for images and saved states
//! (`docs/specs/remote-sessions.md` 6.5, 26.2): the image charge fixed at
//! store time, deferred image data, the display-mode restore,
//! down-conversion to versions 5 and 4, and engine parameters.

mod graphics_support;

use std::sync::Arc;

use crabitty_vt_core::config::{C1Policy, EngineRole};
use crabitty_vt_core::graphics::{ImageState, OwnedPixels, PlacementView};
use crabitty_vt_core::snapshot::{
    DeferredPayload, RestoreError, RestoreMode, SAVED_STATE_VERSION, SaveOptions, SavedImageData,
    SavedImages, SavedState,
};
use crabitty_vt_core::{CONFORMANCE_REV, Config, Size, Terminal};
use graphics_support::*;

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

fn config() -> Config {
    let mut c = Config {
        size: Size::new(20, 6),
        cell_pixels: (10, 20),
        ..Config::default()
    };
    c.limits.scrollback_rows = 100;
    c
}

/// Quiet RGB transmission (no reply) of a `w` x `h` image with id `id`.
/// Sent in 4096-byte chunks (the documented chunk size), so large images
/// stay under the APC string cap.
fn rgb(id: u32, w: u32, h: u32) -> String {
    let data = b64(&vec![id as u8; (w * h * 3) as usize]);
    let chunks: Vec<&str> = data
        .as_bytes()
        .chunks(4096)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    let mut out = String::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let control = if i == 0 {
            format!("a=t,i={id},f=24,s={w},v={h},q=2,m={more}")
        } else {
            format!("m={more}")
        };
        out += &cmd(&control, c);
    }
    out
}

fn ids(t: &Terminal) -> Vec<u32> {
    t.images().map(|i| i.id).collect()
}

// ------------------------------------------------------------------ charge

#[test]
fn charge_is_fixed_when_stored_and_saved() {
    let mut t = Terminal::new(config());
    t.advance(rgb(1, 4, 2).as_bytes());
    t.advance(cmd("a=t,i=2,f=100,q=2", &b64(&png_header(3, 5))).as_bytes());
    let decoded1 = 4 * 2 * 4;
    let charge1 = decoded1 + 4 * 2 * 3;
    let charge2 = 3 * 5 * 4 + png_header(3, 5).len() as u64;
    assert_eq!(t.image_memory_bytes(), charge1 + charge2);
    let s = save(&t);
    assert_eq!(s.version, SAVED_STATE_VERSION);
    let charges: Vec<u64> = s.images.images.iter().map(|i| i.charge).collect();
    assert_eq!(charges, [charge1, charge2]);

    // Decoding one and failing the other changes no charge.
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    for j in &jobs {
        if j.format == crabitty_vt_core::graphics::ImageFormat::Png {
            t.finish_image_decode(j.key, Err(crabitty_vt_core::graphics::DecodeError::Corrupt));
        } else {
            t.finish_image_decode(
                j.key,
                Ok(Arc::new(OwnedPixels {
                    width: j.width,
                    height: j.height,
                    data: vec![9; (j.width * j.height * 4) as usize],
                })),
            );
        }
    }
    assert_eq!(t.image_memory_bytes(), charge1 + charge2);
    let s = save(&t);
    assert!(matches!(
        s.images.images[0].data,
        SavedImageData::Decoded(_)
    ));
    assert!(matches!(s.images.images[1].data, SavedImageData::Failed));
    let charges: Vec<u64> = s.images.images.iter().map(|i| i.charge).collect();
    assert_eq!(charges, [charge1, charge2]);

    // The charge survives a restore.
    let r = Terminal::restore_state(&s, config()).unwrap();
    assert_eq!(r.image_memory_bytes(), charge1 + charge2);
    assert_eq!(save(&r), s);
}

/// The test the spec asks for (remote-sessions 6.5): which image a
/// transmission evicts no longer depends on whether earlier images were
/// decoded when it arrived.
#[test]
fn eviction_does_not_depend_on_decode_timing() {
    let cfg = || {
        let mut c = config();
        c.limits.images.max_memory_bytes = 1 << 20;
        c
    };
    // A and B: 256x256 RGB, charge 262144 + 196608 each; C: 64x64, 28672.
    let first = [rgb(1, 256, 256), rgb(2, 256, 256), rgb(3, 64, 64)].concat();
    // D: 128x128, charge 114688: over the 1 MiB budget by 12288 bytes while
    // the payloads count, under it if A, B and C counted only their pixels.
    let last = rgb(4, 128, 128);

    let mut decoded_early = Terminal::new(cfg());
    decoded_early.advance(first.as_bytes());
    let before = decoded_early.image_memory_bytes();
    assert_eq!(before, 2 * (262_144 + 196_608) + 28_672);
    decode_all(&mut decoded_early);
    assert_eq!(decoded_early.image_memory_bytes(), before);
    decoded_early.advance(last.as_bytes());

    let mut decoded_late = Terminal::new(cfg());
    decoded_late.advance(first.as_bytes());
    decoded_late.advance(last.as_bytes());
    decode_all(&mut decoded_late);

    // Both evicted A (least recently used, no placement) and kept the rest.
    assert_eq!(ids(&decoded_early), [2, 3, 4]);
    assert_eq!(ids(&decoded_late), [2, 3, 4]);
    decode_all(&mut decoded_early);
    assert_eq!(save(&decoded_early), save(&decoded_late));
}

#[test]
fn hostile_charges_are_refused() {
    let mut t = Terminal::new(config());
    t.advance(rgb(1, 2, 2).as_bytes());
    t.advance(rgb(2, 2, 2).as_bytes());
    decode_all(&mut t);
    t.advance(rgb(3, 2, 2).as_bytes());
    let good = save(&t);
    assert!(Terminal::restore_state(&good, config()).is_ok());
    let refused = |f: &dyn Fn(&mut SavedState)| {
        let mut s = good.clone();
        f(&mut s);
        Terminal::restore_state(&s, config()).err()
    };
    // Held payload: the charge must be exact.
    assert_eq!(
        refused(&|s| s.images.images[2].charge -= 1),
        Some(RestoreError::Value)
    );
    assert_eq!(
        refused(&|s| s.images.images[2].charge += 1),
        Some(RestoreError::Value)
    );
    // Decoded: at least the pixels, at most one payload cap more.
    assert_eq!(
        refused(&|s| s.images.images[0].charge = 15),
        Some(RestoreError::Value)
    );
    assert_eq!(
        refused(&|s| s.images.images[0].charge = u64::MAX),
        Some(RestoreError::Value)
    );
    assert_eq!(refused(&|s| s.images.images[0].charge = 16), None);
    // A version 5 state has no charges.
    assert_eq!(
        refused(&|s| s.version = 5),
        Some(RestoreError::Value),
        "version 5 with charges"
    );
    // Charges over the local budget.
    let mut small = config();
    small.limits.images.max_memory_bytes = 1 << 20;
    let mut s = good.clone();
    let max = 64 << 20;
    s.images.images[0].charge = 16 + max;
    s.images.images[1].charge = 16 + max;
    assert_eq!(
        Terminal::restore_state(&s, small).err(),
        Some(RestoreError::Limits)
    );
}

// ----------------------------------------------------------- deferred data

/// A terminal with a decoded RGBA image (id 1, placed), an undecoded PNG
/// (id 2, placed) and an undecoded raw RGB image (id 3, unplaced).
fn with_images() -> Terminal {
    let mut t = Terminal::new(config());
    t.advance(b"top\r\n");
    send_rgba(&mut t, "a=T,i=1,q=2", 2, 2);
    decode_all(&mut t);
    t.advance(b"\r\n");
    t.advance(cmd("a=T,i=2,f=100,c=3,q=2", &b64(&png_header(30, 10))).as_bytes());
    t.advance(rgb(3, 2, 1).as_bytes());
    t
}

/// `s` with every image's data replaced by a deferred reference whose tag
/// is its index.
fn defer_all(s: &SavedState) -> SavedState {
    let mut s = s.clone();
    for (i, img) in s.images.images.iter_mut().enumerate() {
        img.data = match &img.data {
            SavedImageData::Decoded(px) => SavedImageData::Deferred {
                tag: i as u64,
                payload: DeferredPayload::Rgba,
                len: px.len() as u64,
            },
            SavedImageData::Encoded {
                format,
                zlib,
                bytes,
            } => SavedImageData::Deferred {
                tag: i as u64,
                payload: DeferredPayload::Encoded {
                    format: *format,
                    zlib: *zlib,
                },
                len: bytes.len() as u64,
            },
            other => other.clone(),
        };
    }
    s
}

/// The data of saved image `i`.
fn data_of(s: &SavedState, i: usize) -> Vec<u8> {
    match &s.images.images[i].data {
        SavedImageData::Decoded(b) | SavedImageData::Encoded { bytes: b, .. } => b.clone(),
        _ => panic!("no data"),
    }
}

type Geometry = (i64, u16, u16, u16, [u32; 4], [u32; 4]);

fn geometry(p: &[PlacementView]) -> Vec<Geometry> {
    p.iter()
        .map(|p| (p.row, p.col, p.cols, p.rows, p.dest, p.src))
        .collect()
}

#[test]
fn deferred_images_restore_and_fill() {
    let t = with_images();
    let full = save(&t);
    let deferred = defer_all(&full);
    let mut r = Terminal::restore_state(&deferred, config()).expect("deferred restores");

    // Pending, no pixels, no decode job; placements keep their footprint.
    assert!(r.images().all(|i| i.state == ImageState::Pending));
    assert!(r.images().all(|i| r.image_pixels(i.key).is_none()));
    let mut jobs = Vec::new();
    r.take_image_decodes(&mut jobs);
    assert!(jobs.is_empty());
    assert_eq!(geometry(&placements(&r)), geometry(&placements(&t)));
    assert_eq!(r.digest(), t.digest());
    assert_eq!(r.image_memory_bytes(), t.image_memory_bytes());
    // Saved as restored.
    assert_eq!(save(&r), deferred);

    // Unknown tag: nothing.
    assert_eq!(r.provide_image_pixels(99, vec![1, 2, 3]), 0);
    // RGBA: the pixels.
    let generation = r.graphics_generation();
    assert_eq!(r.provide_image_pixels(0, data_of(&full, 0)), 1);
    assert!(r.graphics_generation() > generation);
    let key = r.images().find(|i| i.id == 1).unwrap().key;
    assert_eq!(r.image_pixels(key).unwrap().rgba(), &data_of(&full, 0)[..]);
    // Encoded: decode jobs with the payload.
    assert_eq!(r.provide_image_pixels(1, data_of(&full, 1)), 1);
    assert_eq!(r.provide_image_pixels(2, data_of(&full, 2)), 1);
    let mut jobs = Vec::new();
    r.take_image_decodes(&mut jobs);
    assert_eq!(jobs.len(), 2);
    assert_eq!(&jobs[0].data[..], &data_of(&full, 1)[..]);
    // Filled: the same state as the terminal that never deferred.
    assert_eq!(save(&r), full);
    // A second provide for a filled image does nothing.
    assert_eq!(r.provide_image_pixels(0, data_of(&full, 0)), 0);
    // And the charge never moved.
    assert_eq!(r.image_memory_bytes(), t.image_memory_bytes());
}

#[test]
fn wrong_deferred_data_marks_the_image_failed() {
    let full = save(&with_images());
    let deferred = defer_all(&full);
    let state_of = |r: &Terminal, id: u32| r.images().find(|i| i.id == id).unwrap().state;
    let mut r = Terminal::restore_state(&deferred, config()).unwrap();
    // RGBA of the wrong length.
    assert_eq!(r.provide_image_pixels(0, vec![0; 3]), 1);
    assert_eq!(state_of(&r, 1), ImageState::Failed);
    // A PNG of another size than the saved one.
    assert_eq!(r.provide_image_pixels(1, png_header(31, 10)), 1);
    assert_eq!(state_of(&r, 2), ImageState::Failed);
    // Raw data of the right declared length but not the saved one.
    assert_eq!(r.provide_image_pixels(2, vec![0; 5]), 1);
    assert_eq!(state_of(&r, 3), ImageState::Failed);
    let mut jobs = Vec::new();
    r.take_image_decodes(&mut jobs);
    assert!(jobs.is_empty());
    // Charges unchanged, so evictions stay where the daemon's are.
    assert_eq!(
        r.image_memory_bytes(),
        Terminal::restore_state(&full, config())
            .unwrap()
            .image_memory_bytes()
    );
}

#[test]
fn one_tag_fills_every_image_that_shares_it() {
    let mut t = Terminal::new(config());
    send_rgba(&mut t, "a=T,i=1,q=2", 1, 1);
    send_rgba(&mut t, "a=T,i=2,q=2", 1, 1);
    decode_all(&mut t);
    let mut s = save(&t);
    for img in &mut s.images.images {
        img.data = SavedImageData::Deferred {
            tag: 7,
            payload: DeferredPayload::Rgba,
            len: 4,
        };
    }
    let mut r = Terminal::restore_state(&s, config()).unwrap();
    assert_eq!(r.provide_image_pixels(7, vec![255; 4]), 2);
    assert!(r.images().all(|i| i.state == ImageState::Ready));
}

#[test]
fn hostile_deferred_images_are_refused() {
    let good = defer_all(&save(&with_images()));
    assert!(Terminal::restore_state(&good, config()).is_ok());
    let refused = |f: &dyn Fn(&mut SavedState)| {
        let mut s = good.clone();
        f(&mut s);
        Terminal::restore_state(&s, config()).err()
    };
    let set = |i: usize, payload: DeferredPayload, len: u64| {
        move |s: &mut SavedState| {
            s.images.images[i].data = SavedImageData::Deferred {
                tag: 0,
                payload,
                len,
            }
        }
    };
    // RGBA of another length than the image's pixels.
    assert_eq!(
        refused(&set(0, DeferredPayload::Rgba, 15)),
        Some(RestoreError::Value)
    );
    // Unknown format, compressed PNG.
    let enc = |format, zlib| DeferredPayload::Encoded { format, zlib };
    assert_eq!(
        refused(&set(1, enc(7, false), 33)),
        Some(RestoreError::Value)
    );
    assert_eq!(
        refused(&set(1, enc(100, true), 33)),
        Some(RestoreError::Value)
    );
    // Raw data of the wrong length (2x1 RGB is 6 bytes).
    assert_eq!(
        refused(&set(2, enc(24, false), 7)),
        Some(RestoreError::Value)
    );
    // Longer than the payload cap.
    assert_eq!(
        refused(&set(1, enc(100, false), u64::MAX)),
        Some(RestoreError::Limits)
    );
    // Encoded deferred data: the charge must be the pixels plus the length.
    assert_eq!(
        refused(&|s| s.images.images[1].charge += 1),
        Some(RestoreError::Value)
    );
    // Not in a version 5 state.
    assert_eq!(
        refused(&|s| {
            s.version = 5;
            for i in &mut s.images.images {
                i.charge = 0;
            }
        }),
        Some(RestoreError::Value)
    );
}

// ------------------------------------------------------------ display mode

#[test]
fn display_mode_accepts_another_revision_and_never_parses() {
    let t = with_images();
    let mut s = save(&t);
    s.conformance_rev = CONFORMANCE_REV + 41;
    assert_eq!(
        Terminal::restore_state(&s, config()).err(),
        Some(RestoreError::ConformanceRev(CONFORMANCE_REV + 41))
    );
    assert_eq!(
        Terminal::restore_state_mode(&s, config(), RestoreMode::Exact).err(),
        Some(RestoreError::ConformanceRev(CONFORMANCE_REV + 41))
    );
    let mut d = Terminal::restore_state_mode(&s, config(), RestoreMode::Display)
        .expect("display restore takes any revision");
    assert!(d.is_display_only());
    assert!(
        !Terminal::restore_state(&save(&t), config())
            .unwrap()
            .is_display_only()
    );
    assert_eq!(d.digest(), t.digest());
    assert_eq!(geometry(&placements(&d)), geometry(&placements(&t)));

    // Every other check still applies.
    let mut bad = s.clone();
    bad.cursor.row = 999;
    assert_eq!(
        Terminal::restore_state_mode(&bad, config(), RestoreMode::Display).err(),
        Some(RestoreError::Position)
    );
    let mut bad = s.clone();
    bad.version = 3;
    assert!(Terminal::restore_state_mode(&bad, config(), RestoreMode::Display).is_err());

    // Bytes are refused: a debug assertion, in release a no-op and a count.
    let before = save(&d);
    let mut probe = d.clone();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        probe.advance(b"\x1b[2Jchanged");
    }));
    if cfg!(debug_assertions) {
        assert!(outcome.is_err(), "debug builds assert");
    } else {
        assert!(outcome.is_ok());
        assert_eq!(probe.stats().display_advance_refused, 1);
        assert_eq!(save(&probe), before);
    }
    // It still resizes and saves.
    d.resize(Size::new(30, 8));
    assert_eq!(d.size(), Size::new(30, 8));
    let _ = save(&d);

    // A live upgrade ends display mode (remote-sessions 4.4): the terminal
    // then parses with this build's rules, from the restored state.
    let mut up = Terminal::restore_state_mode(&s, config(), RestoreMode::Display).unwrap();
    up.resume_parsing();
    assert!(!up.is_display_only());
    let mut exact = Terminal::restore_state(&save(&t), config()).unwrap();
    up.advance(b"\x1b[Hafter the upgrade");
    exact.advance(b"\x1b[Hafter the upgrade");
    assert_eq!(up.digest(), exact.digest());
    assert_eq!(up.stats().display_advance_refused, 0);
}

// --------------------------------------------------------- down-conversion

#[test]
fn down_conversion_to_five_and_four() {
    let t = with_images();
    let six = t.save_state_version(&SaveOptions::default(), 6).unwrap();
    assert_eq!(six, save(&t));
    for v in [0, 3, 7, u32::MAX] {
        assert!(t.save_state_version(&SaveOptions::default(), v).is_none());
    }

    let five = t.save_state_version(&SaveOptions::default(), 5).unwrap();
    assert_eq!(five.version, 5);
    assert_eq!(five.conformance_rev, CONFORMANCE_REV);
    assert!(five.images.images.iter().all(|i| i.charge == 0));
    let mut want = six.images.clone();
    for i in &mut want.images {
        i.charge = 0;
    }
    assert_eq!(five.images, want);
    let r5 = Terminal::restore_state(&five, config()).expect("version 5 restores");
    assert_eq!(r5.digest(), t.digest());
    // Pixels and payloads come inline; the decoded image's payload is not
    // known any more, so its derived charge is its pixels only.
    assert_eq!(r5.image_memory_bytes(), t.image_memory_bytes() - 2 * 2 * 4);

    // A deferred image whose data has not arrived is sent as failed.
    let deferred = Terminal::restore_state(&defer_all(&six), config()).unwrap();
    let five = deferred
        .save_state_version(&SaveOptions::default(), 5)
        .unwrap();
    assert!(
        five.images
            .images
            .iter()
            .all(|i| i.data == SavedImageData::Failed)
    );
    assert!(Terminal::restore_state(&five, config()).is_ok());

    let four = t.save_state_version(&SaveOptions::default(), 4).unwrap();
    assert_eq!(four.version, 4);
    assert_eq!(four.images, SavedImages::default());
    let r4 = Terminal::restore_state(&four, config()).expect("version 4 restores");
    assert_eq!(r4.images().count(), 0);
    // The text is the same; the digest differs only by the placements.
    assert_eq!(
        r4.grid().active_row(0).unwrap().text(),
        t.grid().active_row(0).unwrap().text()
    );
}

// -------------------------------------------------------- engine parameters

#[test]
fn a_mirror_built_from_engine_params_stays_equal() {
    let mut daemon_cfg = config();
    daemon_cfg.limits.images.max_memory_bytes = 1 << 20;
    daemon_cfg.limits.scrollback_rows = 7;
    daemon_cfg.c1 = C1Policy::Execute;
    daemon_cfg.cell_pixels = (9, 18);
    daemon_cfg.hyperlink_schemes = vec!["https".into(), "file".into()];
    let mut daemon = Terminal::new(daemon_cfg);
    daemon.advance(b"one\r\ntwo\r\n");
    let params = daemon.engine_params();
    assert_eq!(params.limits.images.max_memory_bytes, 1 << 20);

    // The client's own policies differ; the mirror adopts the daemon's.
    let mut client = Config {
        role: EngineRole::Mirror,
        ..Config::default()
    };
    client.limits.images.max_memory_bytes = 256 << 20;
    let (mirror_cfg, unchanged) = client.with_engine_params(&params);
    assert!(unchanged);
    let mut mirror = Terminal::restore_state(&save(&daemon), mirror_cfg).unwrap();
    assert_eq!(mirror.engine_params(), params);

    // The same bytes and resizes give the same state, evictions included.
    // 2 x 458752 + 179200 bytes: over the 1 MiB budget, so image 1 goes.
    let mut bytes = [rgb(1, 256, 256), rgb(2, 256, 256), rgb(3, 160, 160)].concat();
    bytes += "\x1b]8;;file:///x\x1b\\link\x1b]8;;\x1b\\\r\n\u{9b}31mc1\r\n";
    bytes += &"line\r\n".repeat(12);
    bytes += &cmd("a=p,i=2,q=2", "");
    for t in [&mut daemon, &mut mirror] {
        t.advance(bytes.as_bytes());
        t.resize(Size::new(17, 5));
        t.set_cell_pixels(9, 18);
    }
    assert_eq!(ids(&daemon), [2, 3]);
    assert_eq!(save(&mirror), save(&daemon));
    assert_eq!(mirror.digest(), daemon.digest());
}
