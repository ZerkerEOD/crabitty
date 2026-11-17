//! History paging into mirrors (spec 6.6; WP-MIRROR): pages make a
//! partial mirror whole, stale answers after a resize are dropped and asked
//! again, a reflow that leaves the scrollback out of line asks for a
//! resync, and paged rows survive later snapshots of the same epoch.

mod mirror_support;

use hermitty_session_client::history::{PAGE_ROWS, PREFETCH_ROWS};
use hermitty_session_client::mirror::{Mirror, MirrorRequest, MirrorSetup};
use hermitty_session_proto::ids::Instance;
use hermitty_session_proto::msg::SnapshotMode;
use hermitty_vt_core::Config;
use mirror_support::{Daemon, FULL, assert_same, mirror, pump};

fn rows(d: &mut Daemon, from: usize, n: usize) {
    for i in from..from + n {
        d.feed(
            format!(
                "\x1b[3{}mrow {i}\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
}

fn oldest(m: &Mirror) -> u64 {
    m.terminal()
        .lock()
        .unwrap()
        .primary_grid()
        .oldest_row_id()
        .0
}

/// Pages until the mirror holds everything; returns the pages taken.
fn page_all(d: &Daemon, m: &mut Mirror) -> usize {
    let mut pages = 0;
    while let Some((epoch, before, max)) = m.want_history(oldest(m)) {
        let (e, f, c) = d.page(before, max);
        assert_eq!(e, epoch);
        m.receive_page(e, f, false, &c).expect("page accepted");
        pages += 1;
        assert!(pages < 100);
    }
    pages
}

#[test]
fn paging_makes_a_partial_mirror_equal_to_the_daemon() {
    let mut d = Daemon::new(40, 6);
    rows(&mut d, 0, 5000);
    let (mut m, _) = mirror(&d, Some(1000));
    assert!(!m.history_complete());
    // Not near the oldest row yet: nothing to ask.
    let top = oldest(&m);
    assert_eq!(m.want_history(top + PREFETCH_ROWS), None);
    // Output keeps arriving while paging.
    rows(&mut d, 5000, 30);
    pump(&d, &mut m);
    let (epoch, before, max) = m.want_history(top).unwrap();
    assert_eq!((before, max), (top, PAGE_ROWS));
    assert_eq!(m.want_history(top), None, "one page in flight");
    let (e, f, c) = d.page(before, max);
    assert_eq!(e, epoch);
    assert_eq!(m.receive_page(e, f, false, &c), Ok(2000));
    assert_eq!(oldest(&m), top - 2000);
    assert!(page_all(&d, &mut m) >= 1);
    assert!(m.history_complete());
    assert_eq!(m.want_history(0), None);
    assert_same(&mut d, &m);
    // And it stays equal as records continue.
    rows(&mut d, 5030, 10);
    d.resize(33, 7, 8, 16);
    rows(&mut d, 5040, 3);
    pump(&d, &mut m);
    assert_same(&mut d, &m);
}

#[test]
fn a_stale_answer_is_dropped_and_paging_resumes_after_the_resize() {
    let mut d = Daemon::new(30, 5);
    rows(&mut d, 0, 400);
    let (mut m, _) = mirror(&d, Some(100));
    let (epoch, _, _) = m.want_history(oldest(&m)).unwrap();
    // The daemon resized before the request arrived: the answer is stale.
    d.resize(30, 8, 8, 16);
    assert_ne!(d.t().primary_grid().geometry_epoch(), epoch);
    assert_eq!(m.receive_page(epoch + 1, 0, true, &[]), Ok(0));
    assert_eq!(
        m.want_history(oldest(&m)),
        None,
        "the mirror still holds the old epoch: asking would be stale again"
    );
    assert!(m.take_requests().is_empty());
    // The resize's records arrive. vt-core numbers rows afresh on every
    // resize, so the partial scrollback's ids are no longer the daemon's:
    // the mirror asks for a fresh snapshot, then pages in the new epoch.
    pump(&d, &mut m);
    assert_eq!(m.want_history(oldest(&m)), None);
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
    let (s, _) = d.snapshot(Some(100));
    m.apply_snapshot(s).unwrap();
    let (epoch2, _, _) = m.want_history(oldest(&m)).unwrap();
    assert_eq!(epoch2, d.t().primary_grid().geometry_epoch());
    m.receive_page(epoch2, 0, true, &[]).unwrap();
    // A stale answer in the current epoch would repeat itself: wait.
    assert_eq!(m.want_history(oldest(&m)), None);
    // The next snapshot (say, after a skip) lets the mirror page again.
    let (s, _) = d.snapshot(Some(100));
    m.apply_snapshot(s).unwrap();
    assert!(page_all(&d, &mut m) >= 1);
    assert_same(&mut d, &m);
}

#[test]
fn a_reflow_with_partial_history_asks_for_a_resync_before_paging() {
    let mut d = Daemon::new(30, 5);
    rows(&mut d, 0, 300);
    let (mut m, _) = mirror(&d, Some(50));
    // Narrower: both sides reflow, and row ids start afresh; the mirror's
    // rows are no longer the daemon's rows of the same ids.
    d.resize(20, 5, 8, 16);
    pump(&d, &mut m);
    assert!(
        m.take_requests().is_empty(),
        "the screen itself still agrees"
    );
    assert_eq!(m.want_history(oldest(&m)), None);
    assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
    assert_eq!(m.want_history(oldest(&m)), None);
    assert!(m.take_requests().is_empty(), "asked once");
    // The resync's snapshot brings the daemon's rows and ids.
    let (s, _) = d.snapshot(Some(50));
    m.apply_snapshot(s).unwrap();
    assert!(page_all(&d, &mut m) >= 1);
    assert_same(&mut d, &m);
}

#[test]
fn a_reflow_with_complete_history_stays_in_line() {
    let mut d = Daemon::new(30, 5);
    rows(&mut d, 0, 120);
    let (mut m, _) = mirror(&d, None);
    assert!(m.history_complete());
    d.resize(17, 6, 8, 16);
    rows(&mut d, 120, 5);
    d.resize(41, 4, 8, 16);
    pump(&d, &mut m);
    assert_eq!(m.want_history(0), None);
    assert!(m.take_requests().is_empty());
    assert_same(&mut d, &m);
}

#[test]
fn paged_history_survives_later_snapshots_of_the_same_epoch() {
    let mut d = Daemon::new(30, 5);
    rows(&mut d, 0, 600);
    // Screen mode: snapshots carry the screens only.
    let (s, _) = d.snapshot(Some(0));
    let mut m = Mirror::open(
        s,
        MirrorSetup {
            mode: SnapshotMode::Screens,
            ..MirrorSetup::new(Config::default())
        },
    )
    .unwrap();
    assert!(m.is_screen_mode());
    assert!(m.take_requests().is_empty(), "the daemon chose screen mode");
    page_all(&d, &mut m);
    assert!(m.history_complete());
    let held = m.terminal().lock().unwrap().primary_grid().history_len();
    assert!(held > 500);
    // A new screen without scrolling (a full-screen program redrawing in
    // place): the paged rows are kept.
    d.feed(b"\x1b[H\x1b[2Kredrawn in place");
    let (s, _) = d.snapshot(Some(0));
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.digest(), d.t().digest());
    assert_eq!(
        m.terminal().lock().unwrap().primary_grid().history_len(),
        held
    );
    assert!(m.history_complete());
    // Rows scrolled into the daemon's history since: neither side holds
    // them, so the paged rows cannot join the new screen; they are paged
    // again.
    rows(&mut d, 600, 20);
    let (s, _) = d.snapshot(Some(0));
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.terminal().lock().unwrap().primary_grid().history_len(), 0);
    page_all(&d, &mut m);
    {
        let t = m.terminal().lock().unwrap();
        let mine = t.save_state(&FULL);
        let theirs = d.state();
        assert_eq!(mine.primary.history, theirs.primary.history);
        assert_eq!(mine.primary.oldest_row_id, theirs.primary.oldest_row_id);
    }
    // With some history in the snapshot that overlaps the rows held, the
    // paged rows are kept across scrolling too.
    let held = m.terminal().lock().unwrap().primary_grid().history_len();
    rows(&mut d, 620, 5);
    let (s, _) = d.snapshot(Some(10));
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(
        m.terminal().lock().unwrap().primary_grid().history_len(),
        held + 5
    );
    // Another epoch: nothing is carried over.
    d.resize(30, 7, 8, 16);
    let (s, _) = d.snapshot(Some(0));
    m.apply_snapshot_mode(s, Instance(0), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.terminal().lock().unwrap().primary_grid().history_len(), 0);
    // Another instance: nothing is carried over either.
    page_all(&d, &mut m);
    let mut d2 = Daemon::new(30, 7);
    d2.feed(b"respawned\r\n");
    let (s, _) = d2.snapshot(Some(0));
    m.apply_snapshot_mode(s, Instance(1), SnapshotMode::Screens)
        .unwrap();
    assert_eq!(m.terminal().lock().unwrap().primary_grid().history_len(), 0);
}

#[test]
fn a_byte_mode_resync_keeps_the_paged_rows() {
    let mut d = Daemon::new(30, 5);
    rows(&mut d, 0, 800);
    let (mut m, _) = mirror(&d, Some(100));
    page_all(&d, &mut m);
    rows(&mut d, 800, 10);
    let (s, _) = d.snapshot(Some(100));
    m.apply_snapshot(s).unwrap();
    assert!(m.history_complete());
    assert_same(&mut d, &m);
    // Erasing the scrollback on the daemon: the next snapshot carries no
    // old rows over.
    d.feed(b"\x1b[3J");
    rows(&mut d, 810, 3);
    let (s, _) = d.snapshot(Some(100));
    m.apply_snapshot(s).unwrap();
    assert_same(&mut d, &m);
}
