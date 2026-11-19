//! A hostile or broken daemon (spec 6.13, threat model F1; WP-MIRROR):
//! snapshot, record, history-page and blob caps on the mirror's side. Every
//! refusal leaves the mirror as it was.

mod mirror_support;

use std::time::Instant;

use crabitty_session_client::blobs::{BlobFetcher, BlobRefusal};
use crabitty_session_client::history::PAGE_ROWS;
use crabitty_session_client::mirror::{
    GateVerdict, Mirror, MirrorError, MirrorRequest, MirrorSetup, SnapshotGate,
};
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::msg::SnapshotMode;
use crabitty_session_proto::records::{DATA_MAX, Record, append};
use crabitty_session_proto::snapshot::encode_page;
use crabitty_session_proto::{Limits, ProtoError};
use crabitty_vt_core::graphics::ImageState;
use crabitty_vt_core::grid::{Row, Style};
use crabitty_vt_core::snapshot::{SavedHistoryPage, SavedImageData};
use crabitty_vt_core::{Config, Size};
use mirror_support::{Daemon, FULL, assert_same, mirror, pump, rgba, transmit};

fn history_daemon(rows: usize) -> Daemon {
    let mut d = Daemon::new(30, 5);
    for i in 0..rows {
        d.feed(format!("history row {i}\r\n").as_bytes());
    }
    d
}

#[test]
fn an_oversize_or_malformed_snapshot_is_refused_then_resynced_once_then_closed() {
    let d = history_daemon(400);
    let big = d.encode(None).bytes;
    let limits = Limits {
        snapshot_bytes: big.len() - 1,
        ..Limits::default()
    };

    // The first snapshot of a pane, through a gate.
    let mut gate = SnapshotGate::default();
    let setup = MirrorSetup {
        limits: limits.clone(),
        ..MirrorSetup::new(Config::default())
    };
    let e = Mirror::open_container(&big, setup.clone(), &mut gate).unwrap_err();
    assert!(
        matches!(e.0, MirrorError::Protocol(ProtoError::TooLarge { .. })),
        "{e:?}"
    );
    assert_eq!(e.1, GateVerdict::Resync);
    let e = Mirror::open_container(b"HMSS\x01\xff", setup.clone(), &mut gate).unwrap_err();
    assert_eq!(
        e.1,
        GateVerdict::Close,
        "the second refusal in a row closes"
    );
    let mut gate = SnapshotGate::default();
    let small = d.encode(Some(10)).bytes;
    let mut m = Mirror::open_container(&small, setup, &mut gate).unwrap();
    let before = m.terminal().lock().unwrap().save_state(&FULL);

    // Later snapshots of the same pane.
    assert!(matches!(
        m.receive_snapshot(Instance(0), SnapshotMode::Bytes, &big),
        Err(MirrorError::Protocol(ProtoError::TooLarge { .. }))
    ));
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
    assert!(m.awaiting_snapshot());
    assert_eq!(m.terminal().lock().unwrap().save_state(&FULL), before);
    assert!(matches!(
        m.receive_snapshot(Instance(0), SnapshotMode::Bytes, &big[..big.len() / 2]),
        Err(MirrorError::Protocol(_))
    ));
    assert_eq!(m.take_requests(), [MirrorRequest::Close]);
    assert_eq!(m.stats().refused_snapshots, 2);
    // An accepted one resets the count.
    m.receive_snapshot(Instance(0), SnapshotMode::Bytes, &small)
        .unwrap();
    assert!(!m.awaiting_snapshot());
    assert!(
        m.receive_snapshot(Instance(0), SnapshotMode::Bytes, b"junk")
            .is_err()
    );
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
}

#[test]
fn a_state_the_engine_refuses_counts_as_a_refused_snapshot() {
    let mut d = Daemon::new(20, 5);
    d.feed(b"text\r\n");
    let (mut m, _) = mirror(&d, None);
    let before = m.terminal().lock().unwrap().save_state(&FULL);
    let (mut s, _) = d.snapshot(None);
    s.state.size = Size::new(10, 5);
    assert!(matches!(
        m.apply_snapshot(s.clone()),
        Err(MirrorError::Restore(_))
    ));
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
    assert_eq!(m.terminal().lock().unwrap().save_state(&FULL), before);
    assert!(Mirror::new(s, Config::default()).is_err());
}

#[test]
fn malformed_records_change_nothing() {
    let mut d = Daemon::new(20, 5);
    d.feed(b"start\r\n");
    let (mut m, _) = mirror(&d, None);
    let seq = m.seq();
    let before = m.terminal().lock().unwrap().save_state(&FULL);
    let good = {
        let mut v = Vec::new();
        append(&mut v, &Record::Data(b"applied only if all are good"));
        v
    };
    let with = |bad: &[u8]| -> Vec<u8> { [&good[..], bad].concat() };
    let mut over = vec![0u8];
    over.extend_from_slice(&(DATA_MAX as u32 + 1).to_le_bytes());
    over.extend(std::iter::repeat_n(b'a', DATA_MAX + 1));
    let resized = |cols: u16, rows: u16| -> Vec<u8> {
        let mut v = Vec::new();
        append(
            &mut v,
            &Record::Resized {
                cols,
                rows,
                cell_w: 1,
                cell_h: 1,
            },
        );
        v
    };
    for bad in [
        with(&[9]),                   // unknown tag
        with(&[0, 0, 0, 0, 0]),       // empty Data
        with(&over),                  // Data over 65 536 bytes
        with(&[0, 5, 0, 0, 0, b'a']), // truncated Data
        with(&[1, 80, 0]),            // truncated Resized
        with(&[2, 1, 2, 3]),          // truncated Digest
        with(&resized(0, 24)),        // no columns
        with(&resized(80, 0)),        // no rows
        with(&resized(4097, 24)),     // beyond vt-core's maxima
        with(&resized(80, u16::MAX)), // beyond vt-core's maxima
    ] {
        let e = m.apply_records(seq, &bad).unwrap_err();
        assert!(matches!(e, MirrorError::Protocol(_)), "{e:?}");
        assert_eq!(m.seq(), seq);
    }
    assert_eq!(m.terminal().lock().unwrap().save_state(&FULL), before);
    // Not at the applied position.
    assert_eq!(
        m.apply_records(seq + 1, &good),
        Err(MirrorError::OutOfOrder)
    );
    assert_eq!(
        m.apply_records(seq - 1, &good),
        Err(MirrorError::OutOfOrder)
    );
    // Over the Output cap of the mirror's limits.
    let mut capped = Mirror::open(
        d.snapshot(None).0,
        MirrorSetup {
            limits: Limits {
                output_bytes: good.len() - 1,
                ..Limits::default()
            },
            ..MirrorSetup::new(Config::default())
        },
    )
    .unwrap();
    assert!(matches!(
        capped.apply_records(seq, &good),
        Err(MirrorError::Protocol(ProtoError::TooLarge { .. }))
    ));
    // The good records alone apply.
    assert_eq!(m.apply_records(seq, &good), Ok(good.len()));
}

/// A mirror that asked for the page before its oldest row.
fn paging(d: &Daemon) -> (Mirror, (u64, u64, u32)) {
    let (mut m, _) = mirror(d, Some(0));
    let oldest = m
        .terminal()
        .lock()
        .unwrap()
        .primary_grid()
        .oldest_row_id()
        .0;
    let req = m.want_history(oldest).expect("a page is due");
    (m, req)
}

#[test]
fn oversize_unsolicited_and_mismatched_pages_are_refused() {
    let d = history_daemon(3000);
    let (mut m, (epoch, before, max)) = paging(&d);
    assert_eq!(max, PAGE_ROWS);
    let cols = d.t().size().cols;
    let held = m.terminal().lock().unwrap().save_state(&FULL);
    let fake = |rows: usize| SavedHistoryPage {
        geometry_epoch: epoch,
        first_row: before - rows as u64,
        older_remaining: 0,
        styles: vec![Style::default()],
        hyperlinks: Vec::new(),
        rows: vec![Row::new(cols); rows],
    };

    // Over 2000 rows: the decoder refuses it (spec 6.13).
    let p = encode_page(&fake(2001)).unwrap();
    assert!(matches!(
        m.receive_page(epoch, before - 2001, false, &p),
        Err(MirrorError::Protocol(ProtoError::TooLarge { .. }))
    ));
    // Over 8 MiB.
    let huge = vec![0u8; (8 << 20) + 1];
    assert!(m.want_history(before).is_some());
    assert!(matches!(
        m.receive_page(epoch, 0, false, &huge),
        Err(MirrorError::Protocol(ProtoError::TooLarge { .. }))
    ));
    // Nothing in flight: unsolicited.
    let (e2, f2, real) = d.page(before, max);
    assert!(m.receive_page(e2, f2, false, &real).is_err());
    // A header that contradicts its container.
    assert!(m.want_history(before).is_some());
    assert!(m.receive_page(epoch + 1, f2, false, &real).is_err());
    // Rows that do not end where the mirror's start.
    assert!(m.want_history(before).is_some());
    let mut gap = fake(10);
    gap.first_row -= 1;
    let p = encode_page(&gap).unwrap();
    assert!(m.receive_page(epoch, gap.first_row, false, &p).is_err());
    assert_eq!(m.stats().refused_pages, 5);
    assert_eq!(m.terminal().lock().unwrap().save_state(&FULL), held);

    // The real answer to a real request is taken.
    let (epoch, before, max) = m.want_history(before).unwrap();
    let (e, f, real) = d.page(before, max);
    assert_eq!(e, epoch);
    assert_eq!(m.receive_page(e, f, false, &real), Ok(2000));
}

#[test]
fn a_page_longer_than_requested_is_refused() {
    // A daemon that understates the rows it holds: the mirror asks for
    // that many, and a longer answer is refused even though it is
    // adjacent and within the 2000-row cap.
    let d = history_daemon(100);
    let (mut s, _) = d.snapshot(Some(5));
    let omitted = s.state.primary.history_omitted;
    assert!(omitted > 50);
    s.state.primary.oldest_row_id += omitted - 3;
    s.state.primary.history_omitted = 3;
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    let oldest = m
        .terminal()
        .lock()
        .unwrap()
        .primary_grid()
        .oldest_row_id()
        .0;
    let (epoch, before, max) = m.want_history(oldest).unwrap();
    assert_eq!(max, 3);
    let (e, f, too_many) = d.page(before, 10);
    assert_eq!(e, epoch);
    assert!(m.receive_page(e, f, false, &too_many).is_err());
    assert_eq!(m.want_history(oldest), Some((epoch, before, max)));
    let (e, f, page) = d.page(before, max);
    assert_eq!(m.receive_page(e, f, false, &page), Ok(3));
}

#[test]
fn blobs_over_their_caps_or_with_wrong_bytes_leave_placeholders() {
    let mut d = Daemon::new(30, 8);
    d.feed(&transmit(1, 4, 4, &rgba(4, 4, 1), 'T', true));
    d.feed(&transmit(2, 4, 4, &rgba(4, 4, 2), 'T', true));
    d.feed(b"\r\n");
    let (s, blobs) = d.snapshot(None);
    assert_eq!(blobs.len(), 2);

    // A blob over the connection's per-blob cap: never asked for, the
    // image stays a placeholder.
    let mut m = Mirror::open(
        s.clone(),
        MirrorSetup {
            limits: Limits {
                blob_bytes: 63,
                ..Limits::default()
            },
            ..MirrorSetup::new(Config::default())
        },
    )
    .unwrap();
    assert!(m.wanted_blobs().is_empty());
    assert_eq!(m.provide_blob(&blobs[0].0.sha256, blobs[0].1.clone()), 0);

    // A deferred image whose announced length does not fit its size: the
    // engine refuses the snapshot.
    let mut over = s.clone();
    for img in &mut over.state.images.images {
        if let SavedImageData::Deferred { len, .. } = &mut img.data {
            *len = 1 << 40;
        }
    }
    assert!(matches!(
        Mirror::open(over, MirrorSetup::new(Config::default())),
        Err(MirrorError::Restore(_))
    ));

    // Bytes that do not match their hash fill nothing.
    let mut m = Mirror::open(s.clone(), MirrorSetup::new(Config::default())).unwrap();
    let mut wrong = blobs[0].1.clone();
    wrong[0] ^= 1;
    assert_eq!(m.provide_blob(&blobs[0].0.sha256, wrong), 0);
    assert_eq!(m.wanted_blobs().len(), 2);
    assert_eq!(m.provide_blob(&blobs[0].0.sha256, blobs[0].1.clone()), 1);
    assert_eq!(
        m.provide_blob(&blobs[0].0.sha256, blobs[0].1.clone()),
        0,
        "once"
    );

    // Through a connection's fetcher: a chunk that lies about the total is
    // refused and the image stays a placeholder.
    let mut m = Mirror::open(s, MirrorSetup::new(Config::default())).unwrap();
    let mut f = BlobFetcher::new(&Limits::default());
    for b in m.wanted_blobs() {
        assert!(f.want(b, u64::MAX, Instant::now()));
    }
    let (r, bytes) = &blobs[0];
    assert_eq!(
        f.chunk(&r.sha256, 0, r.len + 1, bytes),
        Err(BlobRefusal::Length)
    );
    assert!(
        m.terminal()
            .lock()
            .unwrap()
            .images()
            .all(|i| i.state == ImageState::Pending)
    );
    // The other one arrives intact.
    let (r, bytes) = &blobs[1];
    let v = f.chunk(&r.sha256, 0, r.len, bytes).unwrap().unwrap();
    assert_eq!(m.provide_verified(&v), 1);
}

#[test]
fn a_mirror_survives_a_hostile_stream_and_still_equals_after_a_resync() {
    // After every refusal above, an honest snapshot repairs the mirror.
    let mut d = Daemon::new(20, 5);
    d.feed(b"x\r\n");
    let (mut m, _) = mirror(&d, None);
    assert!(m.apply_records(m.seq(), &[7]).is_err());
    assert!(
        m.receive_snapshot(Instance(0), SnapshotMode::Bytes, b"junk")
            .is_err()
    );
    let (s, _) = d.snapshot(None);
    m.apply_snapshot(s).unwrap();
    d.feed(b"y\r\n");
    pump(&d, &mut m);
    assert_same(&mut d, &m);
}
