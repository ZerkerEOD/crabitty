//! Inline images in saved states (inline-images spec 7.5): round trip,
//! the split-point property on image streams, hostile states, version 4.

mod graphics_support;

use std::sync::Arc;

use graphics_support::*;
use hermitty_vt_core::graphics::{DecodeError, ImageState, OwnedPixels};
use hermitty_vt_core::snapshot::{
    RestoreError, SAVED_STATE_VERSION, SaveOptions, SavedImageData, SavedState,
};
use hermitty_vt_core::{CONFORMANCE_REV, Config, Size, Terminal};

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

/// A stream exercising most of the image state.
fn stream() -> String {
    let mut s = String::new();
    s += "hello\r\n";
    s += &cmd("a=T,i=1,f=24,s=2,v=2,q=2", &b64(&[7u8; 12]));
    s += "\r\nworld\r\n";
    s += &cmd("a=T,i=2,f=100,q=2,z=-3,X=4,c=3", &b64(&png_header(30, 10)));
    s += &cmd("a=p,i=1,p=5,C=1,q=2", "");
    s += "\x1b[2;5r\x1b[1S\x1b[r";
    s += &cmd("a=T,I=7,f=32,s=1,v=1,q=2", &b64(&[1, 2, 3, 4]));
    s += "\x1b[?1049h";
    s += &cmd("a=p,i=1,C=1,q=2", "");
    s += "\x1b[?1049l\n\n\n\n";
    s += &cmd("a=d,d=z,z=-3", "");
    let big = b64(&[9u8; 300]);
    s += &cmd("a=T,i=9,f=24,s=10,v=10,m=1", &big[..200]);
    s += &cmd("m=1,q=1", &big[200..]);
    s
}

#[test]
fn round_trip_every_state() {
    let mut t = Terminal::new(config());
    t.advance(stream().as_bytes());
    // Decode image 1, fail image 2's decode (it was deleted anyway), keep
    // the numbered one pending.
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    for j in &jobs {
        if j.width == 2 {
            t.finish_image_decode(
                j.key,
                Ok(Arc::new(OwnedPixels {
                    width: 2,
                    height: 2,
                    data: vec![200; 16],
                })),
            );
        } else if j.width == 30 {
            t.finish_image_decode(j.key, Err(DecodeError::Corrupt));
        }
    }
    let s = save(&t);
    assert_eq!(s.version, SAVED_STATE_VERSION);
    assert!(s.images.upload.is_some());
    assert!(
        s.images
            .images
            .iter()
            .any(|i| matches!(i.data, SavedImageData::Decoded(_)))
    );
    let r = Terminal::restore_state(&s, config()).expect("restores");
    assert_eq!(save(&r), s);
    assert_eq!(r.digest(), t.digest());
    // Undecoded images are handed out again; decoded ones are ready.
    let mut again = Vec::new();
    let mut r = r;
    r.take_image_decodes(&mut again);
    assert!(again.iter().all(|j| j.width == 1));
    assert!(r.images().any(|i| i.state == ImageState::Ready));
    // The transmission in progress completes after restore.
    t.advance(cmd("m=0", "").as_bytes());
    r.advance(cmd("m=0", "").as_bytes());
    assert_eq!(save(&r), save(&t));
}

#[test]
fn split_point_property_on_image_streams() {
    let s = stream();
    let bytes = s.as_bytes();
    let mut whole = Terminal::new(config());
    whole.advance(bytes);
    let want = save(&whole);
    for k in 0..=bytes.len() {
        let mut a = Terminal::new(config());
        a.advance(&bytes[..k]);
        let mut b = Terminal::restore_state(&save(&a), config())
            .unwrap_or_else(|e| panic!("restore at {k}: {e:?}"));
        b.advance(&bytes[k..]);
        assert_eq!(save(&b), want, "split at {k}");
        assert_eq!(b.digest(), whole.digest(), "digest at {k}");
    }
}

#[test]
fn digest_unchanged_without_images_and_covers_placements() {
    let mut a = Terminal::new(config());
    let mut b = Terminal::new(config());
    a.advance(b"same text");
    b.advance(b"same text");
    // Stored but unplaced images do not change the digest.
    b.advance(cmd("i=3,f=24,s=1,v=1,q=2", "AAAA").as_bytes());
    assert_eq!(a.digest(), b.digest());
    b.advance(cmd("a=p,i=3,C=1,q=2", "").as_bytes());
    assert_ne!(a.digest(), b.digest());
}

#[test]
fn version_four_states_still_restore() {
    let t = Terminal::new(config());
    let mut s = save(&t);
    s.version = 4;
    // Revisions 7 (Phase 3), 8 (images) and 9 (fixed charges).
    for rev in [CONFORMANCE_REV - 2, CONFORMANCE_REV - 1, CONFORMANCE_REV] {
        s.conformance_rev = rev;
        assert!(Terminal::restore_state(&s, config()).is_ok(), "rev {rev}");
    }
    s.conformance_rev = CONFORMANCE_REV - 3;
    assert!(matches!(
        Terminal::restore_state(&s, config()),
        Err(RestoreError::ConformanceRev(_))
    ));
    // Version 5 restores from revisions 8 and 9.
    let mut s = save(&t);
    s.version = 5;
    for rev in [CONFORMANCE_REV - 1, CONFORMANCE_REV] {
        s.conformance_rev = rev;
        assert!(Terminal::restore_state(&s, config()).is_ok(), "rev {rev}");
    }
    s.conformance_rev = CONFORMANCE_REV - 2;
    assert!(Terminal::restore_state(&s, config()).is_err());
    // Version 6 needs the current revision.
    let mut s = save(&t);
    assert_eq!(s.version, 6);
    s.conformance_rev = CONFORMANCE_REV - 1;
    assert!(Terminal::restore_state(&s, config()).is_err());
    // A version 4 state cannot carry images.
    let mut img = Terminal::new(config());
    img.advance(cmd("i=3,f=24,s=1,v=1,q=2", "AAAA").as_bytes());
    let mut s = save(&img);
    s.version = 4;
    assert_eq!(
        Terminal::restore_state(&s, config()).err(),
        Some(RestoreError::Value)
    );
}

#[test]
fn hostile_image_states_are_refused() {
    let mut t = Terminal::new(config());
    t.advance(stream().as_bytes());
    let good = save(&t);
    let refuse = |f: &dyn Fn(&mut SavedState), what: &str| {
        let mut s = good.clone();
        f(&mut s);
        assert!(
            Terminal::restore_state(&s, config()).is_err(),
            "accepted: {what}"
        );
    };
    refuse(&|s| s.images.images[0].width = 0, "zero width");
    refuse(&|s| s.images.images[0].width = 1 << 20, "huge width");
    refuse(
        &|s| s.images.images[0].data = SavedImageData::Decoded(vec![0; 3]),
        "decoded length",
    );
    refuse(
        &|s| {
            s.images.images[0].data = SavedImageData::Encoded {
                format: 24,
                zlib: false,
                bytes: vec![0; 5],
            }
        },
        "raw length",
    );
    refuse(
        &|s| {
            s.images.images[0].data = SavedImageData::Encoded {
                format: 100,
                zlib: true,
                bytes: png_header(2, 2),
            }
        },
        "compressed PNG",
    );
    refuse(
        &|s| {
            s.images.images[0].data = SavedImageData::Encoded {
                format: 7,
                zlib: false,
                bytes: vec![],
            }
        },
        "format",
    );
    refuse(&|s| s.images.placements[0][0].image = 999, "image index");
    refuse(&|s| s.images.placements[0][0].rows = 0, "zero rows");
    refuse(
        &|s| s.images.placements[0][0].clip_top = 60_000,
        "clipped away",
    );
    refuse(
        &|s| s.images.placements[0][0].col = 20,
        "column off the page",
    );
    refuse(&|s| s.images.placements[0][0].row = 6, "row below the page");
    refuse(&|s| s.images.placements[0][0].src = [0, 0, 99, 1], "source");
    refuse(&|s| s.images.placements[0][0].cell = (0, 20), "cell size");
    refuse(&|s| s.images.placements[0][0].seq = u64::MAX, "sequence");
    refuse(
        &|s| {
            let id = s.images.images[0].id;
            s.images.images[1].id = id;
        },
        "repeated id",
    );
    refuse(
        &|s| {
            if let Some(u) = &mut s.images.upload {
                u.carry = b"abcd".to_vec();
            }
        },
        "base64 carry",
    );
    refuse(
        &|s| {
            if let Some(u) = &mut s.images.upload {
                u.error = Some("EVIL:x".into());
            }
        },
        "upload error text",
    );
    refuse(
        &|s| {
            if let Some(u) = &mut s.images.upload {
                u.control = b"a=d".to_vec();
            }
        },
        "upload action",
    );
    // Placements on an alternate screen that does not exist.
    let fresh = Terminal::new(config());
    let mut s = save(&fresh);
    s.images = good.images.clone();
    s.alternate = None;
    s.images.placements[1] = good.images.placements[0].clone();
    assert!(Terminal::restore_state(&s, config()).is_err());

    // Local limits smaller than the saving side's: refused, not trimmed.
    let mut small = config();
    small.limits.images.max_images = 1;
    assert_eq!(
        Terminal::restore_state(&good, small).err(),
        Some(RestoreError::Limits)
    );
}

/// Rows a partial snapshot left out still exist on the saving side (a
/// mirror pages them in later, remote-sessions 6.6): a placement on them is
/// kept at its row, as the saving side keeps it (changed in I2c: it used to
/// be dropped, so a paged mirror never equalled its daemon).
#[test]
fn partial_history_keeps_placements_on_rows_left_out() {
    let mut t = Terminal::new(config());
    t.advance(cmd("a=T,i=1,f=24,s=1,v=1,q=2", "AAAA").as_bytes());
    t.advance(b"\n\n\n\n\n\n\n\n\n\n");
    assert_eq!(placements(&t)[0].row, -6);
    let s = t.save_state(&SaveOptions {
        history_rows: Some(2),
    });
    let r = Terminal::restore_state(&s, config()).unwrap();
    assert_eq!(placements(&r).len(), 1);
    assert_eq!(placements(&r)[0].row, -6);
}

/// Regression (fuzz `restore`, `regressions/restore/crash-ed8b1d825d3fd516`):
/// a mirror restored from a partial snapshot and not paged completely saved
/// `history_omitted` as only the rows the save itself cut, forgetting the
/// rows it never held. Restoring that save dropped the placements on those
/// rows, so the digest changed by a save and restore. Both partial saves of a
/// mirror and full ones must now keep the scrollback extent and placements.
#[test]
fn mirror_save_keeps_rows_it_never_held() {
    let mut t = Terminal::new(config());
    t.advance(cmd("a=T,i=1,f=24,s=1,v=1,q=2", "AAAA").as_bytes());
    t.advance(b"\n\n\n\n\n\n\n\n\n\n");
    let partial = t.save_state(&SaveOptions {
        history_rows: Some(2),
    });
    let mut mirror = Terminal::restore_state(&partial, config()).unwrap();
    // New output scrolls more rows into the mirror's scrollback.
    mirror.advance(b"\n\n\n");
    assert_eq!(placements(&mirror)[0].row, -9);
    for history_rows in [None, Some(1), Some(0)] {
        let s = mirror.save_state(&SaveOptions { history_rows });
        let held = s.primary.history.len() as u64;
        assert_eq!(
            s.primary.history_omitted + held,
            partial.primary.history_omitted + 2 + 3,
            "every scrollback row counted ({history_rows:?})"
        );
        assert_eq!(s.primary.oldest_row_id, partial.primary.oldest_row_id);
        let again = Terminal::restore_state(&s, config()).unwrap();
        assert_eq!(placements(&again).len(), 1, "{history_rows:?}");
        assert_eq!(placements(&again)[0].row, -9);
        assert_eq!(again.digest(), mirror.digest(), "{history_rows:?}");
        if history_rows.is_none() {
            assert_eq!(save(&again), s);
        }
    }
}
