//! Image blobs across a reattach (spec 6.7; WP-MIRROR): the first attach
//! receives each blob once (pushed or requested), the process's cache keeps
//! them, and a second attach fills its images from the cache without asking
//! for anything.

mod mirror_support;

use std::sync::Arc;
use std::time::Instant;

use hermitty_session_client::blobs::{BlobCache, BlobFetcher, PUSH_GRACE};
use hermitty_session_client::mirror::{Mirror, MirrorSetup};
use hermitty_session_proto::{BLOB_CHUNK_MAX, Limits};
use hermitty_vt_core::Config;
use hermitty_vt_core::graphics::ImageState;
use mirror_support::{Daemon, assert_same, place, pump, rgba, transmit};

#[test]
fn a_reattach_transfers_no_image_twice() {
    let mut d = Daemon::new(40, 10);
    // A visible image (pushed by the daemon), one transmitted but not
    // placed (requested), and one large enough for several chunks.
    d.feed(&transmit(1, 6, 6, &rgba(6, 6, 1), 'T', true));
    d.feed(&transmit(2, 3, 3, &rgba(3, 3, 2), 't', true));
    d.feed(&transmit(3, 100, 100, &rgba(100, 100, 3), 't', true));
    d.feed(&place(3));
    d.feed(b"\r\n");
    let (s, blobs) = d.snapshot(None);
    assert_eq!(blobs.len(), 3);
    let by_hash = |h: &[u8; 32]| blobs.iter().find(|(r, _)| r.sha256 == *h).unwrap().clone();

    let cache = Arc::new(BlobCache::new(1 << 20));
    let mut fetcher = BlobFetcher::new(&Limits::default());
    let mut m = Mirror::open(s.clone(), MirrorSetup::new(Config::default())).unwrap();
    assert_eq!(m.fill_from_cache(&cache), 0, "nothing cached yet");
    let t0 = Instant::now();
    for b in m.wanted_blobs() {
        assert!(fetcher.want(b, u64::MAX, t0));
    }
    // The daemon pushes the blobs of visible images (1 and 3) at once.
    let mut transferred = 0;
    for (i, (r, bytes)) in blobs.iter().enumerate() {
        if i == 1 {
            continue;
        }
        let mut done = None;
        for (k, c) in bytes.chunks(BLOB_CHUNK_MAX).enumerate() {
            done = fetcher
                .chunk(&r.sha256, (k * BLOB_CHUNK_MAX) as u64, r.len, c)
                .unwrap();
            transferred += c.len();
        }
        let v = done.unwrap();
        cache.insert(&v);
        assert_eq!(m.provide_verified(&v), 1);
    }
    // The other is requested after the push grace, once.
    assert!(fetcher.requests(t0).is_empty());
    let asked = fetcher.requests(t0 + PUSH_GRACE);
    assert_eq!(asked.len(), 1);
    assert!(fetcher.requests(t0 + PUSH_GRACE).is_empty());
    let (r, bytes) = by_hash(&asked[0]);
    let v = fetcher.chunk(&r.sha256, 0, r.len, &bytes).unwrap().unwrap();
    transferred += bytes.len();
    cache.insert(&v);
    assert_eq!(m.provide_verified(&v), 1);
    assert!(m.wanted_blobs().is_empty());
    assert_eq!(fetcher.outstanding(), 0);
    assert_eq!(
        transferred,
        blobs.iter().map(|(_, b)| b.len()).sum::<usize>(),
        "each blob once"
    );
    assert_same(&mut d, &m);

    // Reattach: a new connection, a new snapshot of the same images.
    d.feed(b"while detached\r\n");
    let (s2, _) = d.snapshot(None);
    let mut m2 = Mirror::open(s2, MirrorSetup::new(Config::default())).unwrap();
    assert_eq!(m2.fill_from_cache(&cache), 3);
    assert!(m2.wanted_blobs().is_empty(), "nothing to request");
    assert!(
        m2.terminal()
            .lock()
            .unwrap()
            .images()
            .all(|i| i.state == ImageState::Ready)
    );
    pump(&d, &mut m2);
    assert_same(&mut d, &m2);
}

#[test]
fn several_images_sharing_one_blob_are_filled_together() {
    let mut d = Daemon::new(40, 10);
    let px = rgba(4, 4, 9);
    d.feed(&transmit(1, 4, 4, &px, 'T', true));
    d.feed(&transmit(2, 4, 4, &px, 'T', true));
    d.feed(b"\r\n");
    let (s, blobs) = d.snapshot(None);
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    let wanted = m.wanted_blobs();
    assert_eq!(wanted.len(), 1, "one blob, wanted once");
    let (r, bytes) = blobs
        .iter()
        .find(|(r, _)| r.sha256 == wanted[0].sha256)
        .unwrap();
    assert_eq!(m.provide_blob(&r.sha256, bytes.clone()), 2);
    assert_same(&mut d, &m);
}
