//! Byte-mode and screen-mode mirrors against a real engine on the daemon
//! side (spec 6.5, 6.6, 6.9; WP-MIRROR): the mirror equals the daemon
//! exactly after floods, resizes, images and evictions; digests prove it
//! and a mismatch resyncs.

mod mirror_support;

use std::time::{Duration, Instant};

use crabitty_session_client::blobs::BlobCache;
use crabitty_session_client::mirror::{
    ACK_BYTES, ACK_DELAY, Mirror, MirrorError, MirrorRequest, MirrorSetup, ScreenReason,
};
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::msg::SnapshotMode;
use crabitty_vt_core::config::ImageLimits;
use crabitty_vt_core::graphics::ImageState;
use crabitty_vt_core::{CONFORMANCE_REV, Config, Limits as VtLimits, Size};
use mirror_support::{
    Daemon, ScriptedDaemon, assert_same, decode_images, deliver_blobs, mirror, place, pump, rgba,
    transmit,
};

fn lines(d: &mut Daemon, from: usize, n: usize) {
    for i in from..from + n {
        d.feed(
            format!(
                "\x1b[3{}mline {i}\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07 日本\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
}

#[test]
fn a_byte_mode_mirror_equals_the_daemon_after_floods_resizes_and_screens() {
    let mut d = Daemon::new(40, 10);
    d.feed(b"\x1b]2;title\x07before the snapshot\r\n");
    lines(&mut d, 0, 30);
    let (mut m, blobs) = mirror(&d, None);
    assert!(blobs.is_empty());
    assert!(!m.is_screen_mode());
    assert!(m.history_complete());
    assert_same(&mut d, &m);

    // A flood of several mebibytes: automatic digests on the way.
    let line = b"0123456789abcdef0123456789abcdef0123456789abcdef\r\n";
    let block: Vec<u8> = line.iter().copied().cycle().take(1 << 20).collect();
    for _ in 0..3 {
        d.feed(&block);
    }
    lines(&mut d, 30, 20);
    pump(&d, &mut m);
    assert!(m.stats().digests >= 3, "{:?}", m.stats());
    assert_same(&mut d, &m);

    // Resizes, each with its cell pixels: narrower (reflow), shorter,
    // taller (rows back from history), only the cell size, a size beyond
    // the maxima (recorded as adopted).
    for (c, r, w, h) in [
        (30, 8, 8, 16),
        (12, 4, 10, 20),
        (12, 9, 10, 20),
        (12, 9, 9, 18),
        (0, 0, 0, 0),
        (50, 12, 7, 15),
    ] {
        d.resize(c, r, w, h);
        d.feed("wide 日本語 text that wraps over the edge\r\n".as_bytes());
        pump(&d, &mut m);
        assert_same(&mut d, &m);
        let t = m.terminal().lock().unwrap();
        assert_eq!(t.size(), d.t().size());
        assert_eq!(t.config().cell_pixels, (w, h));
    }

    // The alternate screen, resized while active; a sequence split between
    // records.
    d.feed(b"\x1b[?1049h\x1b[2J\x1b[Halt screen");
    d.resize(18, 5, 8, 16);
    d.feed(b" more\x1b[3");
    pump(&d, &mut m);
    assert_same(&mut d, &m);
    d.feed(b"1mred\x1b[m\x1b[?1049l\r\n");
    d.digest();
    pump(&d, &mut m);
    assert_same(&mut d, &m);
    assert_eq!(m.stats().diverged, 0);
    assert!(m.take_requests().is_empty());
    // Titles and other engine events reach a mirror without a pane.
    d.feed(b"\x1b]2;later\x07\x07");
    pump(&d, &mut m);
    assert!(!m.take_events().is_empty());
}

#[test]
fn acks_after_64_kib_or_within_50_ms() {
    let mut d = Daemon::new(20, 5);
    let (mut m, _) = mirror(&d, None);
    assert_eq!(m.ack_due(Instant::now()), None, "nothing applied");
    d.feed(b"small");
    pump(&d, &mut m);
    let now = Instant::now();
    assert_eq!(m.ack_due(now), None, "too early and too little");
    let deadline = m.ack_deadline().unwrap();
    assert!(deadline <= now + ACK_DELAY);
    assert_eq!(m.ack_due(deadline), Some(d.head()));
    assert_eq!(m.ack_due(deadline + Duration::from_secs(1)), None);
    // A whole window's worth: due at once.
    d.feed(&vec![b'z'; usize::try_from(ACK_BYTES).unwrap()]);
    pump(&d, &mut m);
    assert_eq!(m.ack_due(Instant::now()), Some(d.head()));
}

#[test]
fn a_digest_mismatch_after_a_resize_resyncs() {
    // The mirror holds 2 of the daemon's history rows; a taller resize
    // pulls more rows than that back into view, so the mirror's screen
    // differs, its digest check fails, and a fresh snapshot repairs it
    // (spec 6.6).
    let mut d = Daemon::new(20, 4);
    lines(&mut d, 0, 40);
    let (mut m, _) = mirror(&d, Some(2));
    assert!(!m.history_complete());
    d.resize(20, 12, 8, 16);
    let from = m.seq();
    let recs = d.stream[usize::try_from(from).unwrap()..].to_vec();
    assert_eq!(m.apply_records(from, &recs), Err(MirrorError::Diverged));
    assert!(m.awaiting_snapshot());
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
    assert_eq!(m.stats().diverged, 1);
    // Output still in flight is ignored until the snapshot.
    d.feed(b"more\r\n");
    let recs = d.stream[usize::try_from(m.seq()).unwrap()..].to_vec();
    assert_eq!(m.apply_records(m.seq(), &recs), Ok(0));
    let (s, _) = d.snapshot(Some(1000));
    m.apply_snapshot(s).unwrap();
    assert!(!m.awaiting_snapshot());
    d.feed(b"after\r\n");
    d.digest();
    pump(&d, &mut m);
    assert_same(&mut d, &m);
}

#[test]
fn images_arrive_as_blobs_and_upload_aborts_are_records() {
    let mut d = ScriptedDaemon::new(30, 8);
    // Image 1 decoded and placed; image 2 transmitted but not decoded yet;
    // image 3 a transmission still in assembly.
    d.feed(&transmit(1, 8, 4, &rgba(8, 4, 1), 'T', true));
    d.feed(b"\r\nafter one\r\n");
    d.decode_eagerly = false;
    d.feed(&transmit(2, 5, 3, &rgba(5, 3, 2), 't', true));
    d.feed(&place(2));
    d.feed(&transmit(3, 4, 4, &rgba(4, 4, 3), 't', false));
    assert!(d.t.image_upload_in_progress());
    let (s, blobs) = d.snapshot(None);
    assert_eq!(blobs.len(), 2, "pixels of 1, payload of 2");
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    {
        let t = m.terminal().lock().unwrap();
        assert!(t.images().all(|i| i.state == ImageState::Pending));
        assert!(t.image_upload_in_progress());
    }
    assert_eq!(m.wanted_blobs().len(), 2);
    let cache = BlobCache::new(1 << 20);
    assert_eq!(deliver_blobs(&mut m, &blobs, &cache), 2);
    assert!(m.wanted_blobs().is_empty());
    assert_eq!(cache.len(), 2);
    assert_same(&mut d, &m);

    // The mirror never aborts the stalled upload by itself: time passes,
    // other output arrives, the upload stays until the daemon's record.
    std::thread::sleep(Duration::from_millis(20));
    d.feed(b"x");
    pump(&d, &mut m);
    assert!(m.terminal().lock().unwrap().image_upload_in_progress());
    assert!(d.abort_upload());
    d.feed(b"y");
    pump(&d, &mut m);
    assert!(!m.terminal().lock().unwrap().image_upload_in_progress());
    // The rest of the aborted upload starts an anonymous one on both sides.
    d.feed(b"\x1b_Gm=0;AAAA\x1b\\done\r\n");
    pump(&d, &mut m);
    assert_same(&mut d, &m);

    // Live transmissions are parsed and decoded by the mirror itself.
    d.decode_eagerly = true;
    d.feed(&transmit(4, 6, 6, &rgba(6, 6, 4), 'T', true));
    pump(&d, &mut m);
    assert_same(&mut d, &m);
    assert_eq!(
        m.terminal().lock().unwrap().images().count(),
        d.t.images().count()
    );
}

/// The image-eviction replay case (WP-PANE follow-up, now that image
/// charges are fixed at store time, spec 6.5): which image a transmission
/// evicts no longer depends on when each side's decodes finished. The
/// daemon decodes every image at once; one mirror decodes nothing until
/// the end, another decodes after every record; all three end equal, and a
/// later placement of the evicted image fails alike on every side (the
/// digests after it agree).
#[test]
fn image_eviction_does_not_depend_on_decode_timing() {
    let config = Config {
        size: Size::new(40, 12),
        limits: VtLimits {
            images: ImageLimits {
                max_memory_bytes: 1 << 20,
                ..ImageLimits::default()
            },
            ..VtLimits::default()
        },
        ..Config::default()
    };
    let mut d = Daemon::with_config(config);
    d.feed(b"start\r\n");
    let (mut late, _) = mirror(&d, None);
    let (mut eager, _) = mirror(&d, None);
    // 200 × 200 RGBA: 160 000 bytes of pixels plus the payload while it
    // needs decoding, a fixed charge of 320 000 bytes. Four do not fit in
    // 1 MiB: the fourth evicts the first.
    for id in 1..=4u32 {
        d.feed(&transmit(
            id,
            200,
            200,
            &rgba(200, 200, id as u8),
            't',
            true,
        ));
        d.feed(format!("\r\nimage {id}\r\n").as_bytes());
        // Records one by one for the eager mirror, decoding each time.
        let from = usize::try_from(eager.seq()).unwrap();
        for (at, body) in mirror_support::outputs(&d.stream[from..], 1) {
            eager.apply_records((from + at) as u64, body).unwrap();
            decode_images(&mut eager.terminal().lock().unwrap());
        }
    }
    // The late mirror gets everything in one go and decodes afterwards.
    pump(&d, &mut late);
    {
        let t = late.terminal().lock().unwrap();
        assert!(
            t.images().any(|i| i.state == ImageState::Pending),
            "the late mirror has not decoded yet"
        );
    }
    let ids = |t: &crabitty_vt_core::Terminal| -> Vec<u32> {
        let mut v: Vec<u32> = t.images().map(|i| i.id).collect();
        v.sort_unstable();
        v
    };
    assert_eq!(ids(&d.t()), [2, 3, 4], "the first image was evicted");
    assert_eq!(ids(&late.terminal().lock().unwrap()), [2, 3, 4]);
    assert_eq!(ids(&eager.terminal().lock().unwrap()), [2, 3, 4]);
    // Placing the evicted image fails on every side alike.
    d.feed(&place(1));
    d.feed(&place(3));
    d.feed(b"end\r\n");
    d.digest();
    pump(&d, &mut late);
    pump(&d, &mut eager);
    assert_eq!(late.stats().diverged + eager.stats().diverged, 0);
    assert_same(&mut d, &late);
    assert_same(&mut d, &eager);
}

#[test]
fn screen_mode_when_the_parameters_cannot_be_adopted() {
    let mut d = Daemon::new(20, 5);
    d.feed(b"hello\r\n");
    // A daemon whose limits are beyond this build's hard maxima (a newer
    // build, or a hostile one): the mirror cannot replay it exactly.
    let (mut s, _) = d.snapshot(None);
    s.params.limits.images.max_memory_bytes = 1 << 40;
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    assert!(m.is_screen_mode());
    assert_eq!(m.screen_reason(), Some(ScreenReason::Params));
    assert_eq!(m.take_requests(), [MirrorRequest::ScreenMode]);
    assert!(m.terminal().lock().unwrap().is_display_only());
    // Records are ignored (never parsed into a display-mode engine).
    d.feed(b"ignored\r\n");
    let recs = d.stream[usize::try_from(m.seq()).unwrap()..].to_vec();
    assert_eq!(m.apply_records(m.seq(), &recs), Ok(0));
    assert_eq!(m.stats().ignored_outputs, 1);
    // Screen-mode snapshots replace the screen, which is the daemon's.
    let (s, _) = d.snapshot(Some(0));
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.screen_reason(), Some(ScreenReason::Daemon));
    assert_eq!(m.digest(), d.t().digest());
    assert!(m.take_requests().is_empty());
    assert!(m.ack_deadline().is_some(), "screen mode acks what it shows");
}

#[test]
fn screen_mode_for_another_conformance_revision() {
    let mut d = Daemon::new(20, 5);
    d.feed(b"\x1b[1mbold\x1b[m\r\n");
    let (mut s, _) = d.snapshot(None);
    s.state.conformance_rev = CONFORMANCE_REV + 1;
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    assert_eq!(m.screen_reason(), Some(ScreenReason::Revision));
    assert_eq!(m.take_requests(), [MirrorRequest::ScreenMode]);
    assert_eq!(m.digest(), d.t().digest(), "the daemon's exact screen");
    // The daemon then sends screen-mode snapshots.
    d.feed(b"next\r\n");
    let (mut s, _) = d.snapshot(Some(0));
    s.state.conformance_rev = CONFORMANCE_REV + 1;
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.digest(), d.t().digest());
}

#[test]
fn a_respawned_instance_starts_afresh() {
    let mut d = Daemon::new(20, 5);
    d.feed(b"first program\r\n");
    let (mut m, _) = mirror(&d, None);
    let mut d2 = Daemon::new(20, 5);
    d2.feed(b"second program\r\n");
    let (s, _) = d2.snapshot(None);
    m.apply_snapshot_mode(s, Instance(1), SnapshotMode::Bytes)
        .unwrap();
    assert_eq!(m.instance(), Instance(1));
    assert_eq!(m.seq(), d2.head());
    d2.feed(b"more\r\n");
    let from = m.seq();
    let recs = d2.stream[usize::try_from(from).unwrap()..].to_vec();
    assert_eq!(
        m.apply_output(Instance(0), from, &recs),
        Err(MirrorError::OutOfOrder)
    );
    assert_eq!(m.apply_output(Instance(1), from, &recs), Ok(recs.len()));
    assert_same(&mut d2, &m);
}

/// The hand-written recording rules of `ScriptedDaemon` (kept for the
/// image test above) produce the core's streamed pane's records exactly.
#[test]
fn the_scripted_daemon_records_as_the_core_does() {
    let mut real = Daemon::new(30, 6);
    let mut scripted = ScriptedDaemon::new(30, 6);
    let line = "0123456789 日本語 \x1b[31mred\x1b[m wraps past the edge\r\n";
    let block: Vec<u8> = line.bytes().cycle().take((1 << 20) + 12_345).collect();
    real.feed(&block);
    scripted.feed(&block);
    for (c, r, w, h) in [(20, 5, 8, 16), (40, 9, 7, 15), (40, 9, 9, 18)] {
        real.resize(c, r, w, h);
        scripted.resize(c, r, w, h);
        real.feed(b"\x1b[?1049hshort\x1b[?1049l\r\n");
        scripted.feed(b"\x1b[?1049hshort\x1b[?1049l\r\n");
    }
    real.digest();
    scripted.digest();
    assert_eq!(real.stream.len(), scripted.stream.len());
    assert!(real.stream == scripted.stream, "the record streams differ");
    assert_eq!(real.state(), scripted.state());
}

/// The GUI's path: `Mirror::open_with_pane` builds the core's `Pane` over
/// the restored engine with a remote source; records, resizes, snapshots,
/// history pages and images reach the pane's engine and mark it for a
/// redraw (`PaneInput::engine_changed`), the pane's input goes to the
/// source, and the mirror engine never answers queries (the daemon does).
#[test]
fn a_mirror_with_a_pane_drives_the_windows_pane() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crabitty_core::{Pane, PaneEvent, PaneSource, Waker};
    use crabitty_vt_core::config::EngineRole;

    #[derive(Default)]
    struct Remote(Mutex<Vec<Vec<u8>>>);
    impl PaneSource for Remote {
        fn write(&self, b: Vec<u8>) {
            self.0.lock().unwrap().push(b);
        }
        fn resize(&self, _: crabitty_pty::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> EngineRole {
            EngineRole::Mirror
        }
        fn owns_geometry(&self) -> bool {
            false
        }
    }
    #[derive(Default)]
    struct Wakes(AtomicUsize);
    impl Waker for Wakes {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mut d = Daemon::new(30, 6);
    for i in 0..400 {
        d.feed(format!("history row {i}\r\n").as_bytes());
    }
    let (s, _) = d.snapshot(Some(10));
    let remote = Arc::new(Remote::default());
    let wakes = Arc::new(Wakes::default());
    let (mut m, pane) = {
        let (remote, wakes) = (remote.clone(), wakes.clone());
        Mirror::open_with_pane(s, MirrorSetup::new(Config::default()), move |t| {
            Pane::from_source(t, remote, wakes)
        })
        .unwrap()
    };
    assert!(!pane.owns_geometry());
    assert_eq!(pane.engine_role(), EngineRole::Mirror);
    assert!(Arc::ptr_eq(pane.terminal(), m.terminal()));
    // The restored state is drawn.
    assert!(pane.take_dirty());

    // Records: text and a title; engine events reach the pane.
    d.feed(b"\x1b]2;remote title\x07output\r\n");
    pump(&d, &mut m);
    assert!(pane.take_dirty());
    assert!(
        std::iter::from_fn(|| pane.try_event())
            .any(|e| e == PaneEvent::Engine(crabitty_vt_core::Event::TitleChanged))
    );
    assert_eq!(m.digest(), d.t().digest());

    // History pages redraw too; paged to the end, the mirror equals the
    // daemon.
    let mut pages = 0;
    loop {
        pane.wake_handled();
        pane.take_dirty();
        let oldest = m
            .terminal()
            .lock()
            .unwrap()
            .primary_grid()
            .oldest_row_id()
            .0;
        let Some((epoch, before_row, max)) = m.want_history(oldest) else {
            break;
        };
        let (e, f, c) = d.page(before_row, max);
        assert_eq!(e, epoch);
        assert!(m.receive_page(e, f, false, &c).unwrap() > 0);
        assert!(pane.take_dirty(), "a page redraws");
        pages += 1;
        assert!(pages < 10);
    }
    assert!(pages >= 1 && m.history_complete());
    assert_same(&mut d, &m);

    // A resize alone (no `Data` record) still redraws the pane.
    pane.wake_handled();
    let before = wakes.0.load(Ordering::SeqCst);
    d.resize(24, 5, 8, 16);
    pump(&d, &mut m);
    assert!(pane.take_dirty(), "a resize redraws");
    assert!(
        wakes.0.load(Ordering::SeqCst) > before,
        "and wakes the window"
    );
    assert_eq!(pane.lock().size(), d.t().size());
    assert_same(&mut d, &m);

    // An image arrives as records; the pane's decoder pool decodes it.
    d.feed(&transmit(5, 6, 4, &rgba(6, 4, 9), 'T', true));
    pump(&d, &mut m);
    let deadline = Instant::now() + Duration::from_secs(20);
    while pane.lock().images().any(|i| i.state == ImageState::Pending) {
        assert!(
            Instant::now() < deadline,
            "the mirror's image was never decoded"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_same(&mut d, &m);

    // A fresh snapshot replaces the state and redraws.
    pane.take_dirty();
    d.feed(b"after\r\n");
    let (s, blobs) = d.snapshot(None);
    m.apply_snapshot(s).unwrap();
    assert!(pane.take_dirty(), "a snapshot redraws");
    // The image's pixels come as a blob, and redraw again.
    assert_eq!(deliver_blobs(&mut m, &blobs, &BlobCache::new(1 << 20)), 1);
    assert!(pane.take_dirty(), "image data redraws");
    assert_same(&mut d, &m);

    // Input goes to the remote source; a device query in the output is
    // answered by the daemon, never by the mirror.
    pane.write(b"ls\r".to_vec());
    d.feed(b"\x1b[c\x1b[6n");
    pump(&d, &mut m);
    assert_eq!(*remote.0.lock().unwrap(), vec![b"ls\r".to_vec()]);
    assert_eq!(m.stats().diverged, 0);
}
