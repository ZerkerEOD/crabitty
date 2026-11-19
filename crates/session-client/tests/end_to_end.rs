//! The joined client end to end (spec 6.4 to 6.11): a scripted daemon
//! streams from the core's real streamed pane; an `AttachedSession` builds
//! the window's `Pane` over its mirror (`PaneAdded`), and that pane's
//! engine ends exactly equal to the daemon's after history paging, a flood,
//! resizes and an image, after a reconnect that resumes, and after a daemon
//! restart (a new epoch: fresh ids, fresh snapshot, image data as blobs).

mod mirror_support;
mod support;

use std::time::{Duration, Instant};

use crabitty_core::Pane;
use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_client::AttachedSession;
use crabitty_session_proto::ids::{Instance, PaneId};
use crabitty_session_proto::msg::{BulkMsg, ControlMsg, Role, SnapshotMode, StreamMsg};
use crabitty_session_proto::{BLOB_CHUNK_MAX, Message, features};
use crabitty_vt_core::graphics::ImageState;
use mirror_support::{Daemon, FULL, place, rgba, transmit};
use support::{EPOCH, FakeDaemon, QueueDialer, attach_with, doc, pair, server_hello, timing};

const T: Duration = Duration::from_secs(20);
const PANE: PaneId = PaneId(100);
const INSTANCE: Instance = Instance(1);
const FEATURES: u64 = features::IMAGES | features::INPUT_ACKS;

/// A blob's bytes and SHA-256.
type Blob = (Vec<u8>, [u8; 32]);

/// The daemon's snapshot of `dp` for the client, and its blobs.
fn snapshot(dp: &Daemon, history_rows: Option<usize>) -> (Message, Vec<Blob>) {
    let e = dp.encode(history_rows);
    let blobs = e
        .blobs
        .iter()
        .map(|(r, bytes)| (bytes.clone(), r.sha256))
        .collect();
    let m = Message::Stream(StreamMsg::Snapshot {
        pane: PANE,
        instance: INSTANCE,
        seq: dp.head(),
        mode: SnapshotMode::Bytes,
        input_ack: 0,
        container: e.bytes,
    });
    (m, blobs)
}

/// Sends the records of `dp` from `from` on as `Output`s; returns the head.
fn stream(d: &mut FakeDaemon, dp: &Daemon, from: u64) -> u64 {
    let f = usize::try_from(from).unwrap();
    for (at, body) in mirror_support::outputs(&dp.stream[f..], 256 << 10) {
        d.send(Message::Stream(StreamMsg::Output {
            pane: PANE,
            instance: INSTANCE,
            seq: (f + at) as u64,
            input_ack: 0,
            records: body.to_vec(),
        }));
    }
    dp.head()
}

/// Pushes blobs in chunks (spec 6.7).
fn push_blobs(d: &mut FakeDaemon, blobs: &[Blob]) {
    for (bytes, hash) in blobs {
        for (i, c) in bytes.chunks(BLOB_CHUNK_MAX).enumerate() {
            d.send(Message::Bulk(BulkMsg::BlobChunk {
                hash: *hash,
                offset: (i * BLOB_CHUNK_MAX) as u64,
                total: bytes.len() as u64,
                bytes: c.to_vec(),
            }));
        }
    }
}

/// Collects updates until a `PaneAdded`; returns its pane.
fn pane_added(link: &AttachedSession, seen: &mut Vec<SessionUpdate>) -> (CorePaneId, Box<Pane>) {
    let deadline = Instant::now() + T;
    loop {
        for u in link.take_updates() {
            if let SessionUpdate::PaneAdded { pane, handle } = u {
                return (pane, handle);
            }
            seen.push(u);
        }
        assert!(
            Instant::now() < deadline,
            "no PaneAdded; updates: {seen:#?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the window's pane has the daemon's state exactly (images
/// decoded on both sides; full state, all history: vt-core spec 8).
fn assert_equal(pane: &Pane, dp: &Daemon, what: &str) {
    let deadline = Instant::now() + T;
    let theirs = dp.state();
    loop {
        let ready = !pane.lock().images().any(|i| i.state == ImageState::Pending);
        if ready && pane.lock().save_state(&FULL) == theirs {
            return;
        }
        if Instant::now() >= deadline {
            let mine = pane.lock().save_state(&FULL);
            assert_eq!(format!("{mine:#?}"), format!("{theirs:#?}"), "{what}");
            panic!("{what}: the states differ");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Answers the client's history requests from `dp` until it stops asking.
fn serve_history(d: &mut FakeDaemon, dp: &Daemon) -> usize {
    let mut pages = 0;
    while let Some(ControlMsg::HistoryRequest {
        pane,
        epoch,
        before_row,
        max_rows,
    }) = d.recv_control(Duration::from_millis(1500), |c| {
        matches!(c, ControlMsg::HistoryRequest { .. })
    }) {
        assert_eq!(pane, PANE);
        let (e, first_row, container) = dp.page(before_row, max_rows);
        assert_eq!(e, epoch);
        d.send(Message::Bulk(BulkMsg::HistoryPage {
            pane,
            epoch: e,
            first_row,
            stale: false,
            container,
        }));
        pages += 1;
        assert!(pages < 100);
    }
    pages
}

fn lines(dp: &mut Daemon, from: usize, n: usize) {
    for i in from..from + n {
        dp.feed(
            format!(
                "\x1b[3{}mrow {i}\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07 日本\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
}

#[test]
fn the_window_pane_equals_the_daemon_through_reconnects_and_restarts() {
    let mut dp = Daemon::new(80, 24);
    lines(&mut dp, 0, 600);

    let dialer = std::sync::Arc::new(QueueDialer::default());
    let dd = dialer.clone();
    let (link, mut d, _w) = attach_with(FEATURES, doc(1, 1), Role::ReadWrite, timing(), |c| {
        c.set_dialer(dd);
    });
    // The first snapshot carries 50 history rows of 600.
    let (snap, blobs) = snapshot(&dp, Some(50));
    assert!(blobs.is_empty());
    d.send(snap);
    let mut seen = Vec::new();
    let (core, pane) = pane_added(&link, &mut seen);
    assert!(!pane.owns_geometry());

    // History: copy mode (or a search) asks for all of it.
    link.want_history(core, 0);
    assert!(serve_history(&mut d, &dp) >= 1);
    assert_equal(&pane, &dp, "after paging the history");

    // A flood of several mebibytes (automatic digests on the way).
    let mut head = dp.head();
    let block: Vec<u8> = b"0123456789abcdef0123456789abcdef 0123456789\r\n"
        .iter()
        .copied()
        .cycle()
        .take(3 << 20)
        .collect();
    dp.feed(&block);
    lines(&mut dp, 600, 40);
    head = stream(&mut d, &dp, head);
    assert_equal(&pane, &dp, "after a flood");

    // Resizes with cell pixels, alternate screen across one.
    for (c, r, w, h) in [(100, 30, 8, 16), (60, 20, 9, 18), (60, 20, 7, 14)] {
        dp.resize(c, r, w, h);
        dp.feed(b"\x1b[?1049hfull screen\x1b[?1049l wide \xe6\x97\xa5\xe6\x9c\xac text\r\n");
        head = stream(&mut d, &dp, head);
        assert_equal(&pane, &dp, "after a resize");
    }

    // An image transmitted and placed through the stream.
    dp.feed(&transmit(7, 16, 8, &rgba(16, 8, 3), 'T', true));
    dp.feed(b"\r\nunder the image\r\n");
    head = stream(&mut d, &dp, head);
    assert_equal(&pane, &dp, "after an image");

    // The transport drops; the client reconnects and resumes at its
    // position and digest (spec 6.10).
    let (t2, mut d2) = pair();
    dialer.queue.lock().unwrap().push_back(t2);
    d.close();
    d2.accept(FEATURES);
    let m = d2
        .recv_control(T, |c| matches!(c, ControlMsg::Attach { .. }))
        .expect("a reattach");
    let ControlMsg::Attach { params, .. } = m else {
        unreachable!()
    };
    let r = params.resume.expect("a resume");
    assert_eq!(r.daemon_epoch, EPOCH);
    assert_eq!(r.panes.len(), 1);
    assert_eq!(r.panes[0].pane, PANE);
    assert_eq!(r.panes[0].instance, INSTANCE);
    assert_eq!(r.panes[0].applied_seq, head, "the applied position");
    assert_eq!(r.panes[0].digest, dp.t().digest(), "the engine's digest");
    d2.attached(doc(1, 1), true);
    // The stream continues where it was; no new pane, no snapshot.
    lines(&mut dp, 640, 30);
    dp.digest();
    head = stream(&mut d2, &dp, head);
    let _ = head;
    assert_equal(&pane, &dp, "after a resumed reconnect");
    seen.extend(link.take_updates());
    assert!(
        !seen.iter().any(|u| matches!(
            u,
            SessionUpdate::PaneAdded { .. } | SessionUpdate::PaneGone { .. }
        )),
        "a resume keeps the pane"
    );

    // The daemon restarts: a new epoch, a new pane life with an image
    // whose pixels come as a blob.
    let mut dp2 = Daemon::new(70, 20);
    dp2.feed(&transmit(1, 12, 6, &rgba(12, 6, 8), 't', true));
    dp2.feed(&place(1));
    lines(&mut dp2, 0, 30);
    let (t3, mut d3) = pair();
    dialer.queue.lock().unwrap().push_back(t3);
    d2.close();
    let hello = d3.recv(T).expect("a hello");
    assert!(matches!(
        hello,
        Message::Control(ControlMsg::ClientHello { resume: true, .. })
    ));
    d3.control(server_hello(FEATURES, EPOCH + 1));
    d3.dec.set_features(FEATURES);
    let p = d3.expect_attach();
    assert!(p.resume.is_none(), "no resume across daemon lives");
    d3.attached(doc(1, 1), false);
    let (snap, blobs) = snapshot(&dp2, None);
    assert_eq!(blobs.len(), 1, "the image's data travels as a blob");
    d3.send(snap);
    let mut seen = Vec::new();
    let (core2, pane2) = pane_added(&link, &mut seen);
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::PaneGone { pane, .. } if *pane == core)),
        "the old life's pane is gone"
    );
    assert_ne!(core2, core, "fresh ids in a new daemon life");
    push_blobs(&mut d3, &blobs);
    assert_equal(&pane2, &dp2, "after a daemon restart");
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
    assert_eq!(link.stats().blobs_refused, 0);
}

/// A snapshot whose message `seq` is not its container's is refused like
/// a broken one: no pane, a resync, and a second one closes (spec 6.5,
/// 6.13; I2c regression).
#[test]
fn a_snapshot_disagreeing_with_its_container_is_refused() {
    let mut dp = Daemon::new(80, 24);
    lines(&mut dp, 0, 10);
    let (link, mut d, _w) = attach_with(FEATURES, doc(1, 1), Role::ReadWrite, timing(), |_| {});
    let lying = |dp: &Daemon| {
        let (m, _) = snapshot(dp, None);
        let Message::Stream(StreamMsg::Snapshot {
            pane,
            instance,
            seq,
            mode,
            input_ack,
            container,
        }) = m
        else {
            unreachable!()
        };
        Message::Stream(StreamMsg::Snapshot {
            pane,
            instance,
            seq: seq + 7,
            mode,
            input_ack,
            container,
        })
    };
    d.send(lying(&dp));
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ResyncRequest { .. })),
        Some(ControlMsg::ResyncRequest { pane: PANE })
    );
    assert!(
        !link
            .take_updates()
            .iter()
            .any(|u| matches!(u, SessionUpdate::PaneAdded { .. })),
        "a pane from a lying snapshot"
    );
    // The truthful one is accepted.
    let (good, _) = snapshot(&dp, None);
    d.send(good);
    let mut seen = Vec::new();
    let (_core, pane) = pane_added(&link, &mut seen);
    assert_equal(&pane, &dp, "after the truthful snapshot");
    assert_eq!(link.stats().snapshots_refused, 1);
}
