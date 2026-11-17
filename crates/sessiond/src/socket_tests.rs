//! The daemon end to end over its real socket (spec 23.3): a
//! [`TestDaemon`] serving connections through [`crate::conn`], its panes
//! real streamed `core::Pane`s (scripted programs), and a client made of
//! the session-proto encoder and decoder that mirrors what it is sent.
//! What the mirror holds must be what the daemon's engine holds, exactly.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hermitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId};
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{
    AttachParams, BulkMsg, ClientKind, ControlMsg, Resume, ResumePane, SessionTarget, SnapshotMode,
    StreamMsg,
};
use hermitty_session_proto::{
    Decoder, Encoder, Limits, MAX_MAX_FRAME, Message, features, snapshot,
};
use hermitty_session_transport::{Autostart, ShutdownHandle};
use hermitty_vt_core::Terminal;

use crate::stream::tests::{apply, mirror};
use crate::testing::{TestDaemon, TestOptions, attach_params, eventually};

const T: Duration = Duration::from_secs(10);

/// A client over the daemon's socket. A reader thread decodes everything
/// (unless the client was told not to read) into a queue.
struct Client {
    w: Box<dyn Write + Send>,
    enc: Encoder,
    rx: Receiver<Message>,
    stop: ShutdownHandle,
    reading: Arc<AtomicBool>,
    epoch: u64,
}

fn hello(resume: bool) -> Message {
    Message::Control(ControlMsg::ClientHello {
        magic: hermitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "test".into(),
        client_kind: ClientKind::Test,
        features: features::OFFERED,
        conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
        saved_state_versions: vec![6, 5, 4],
        max_frame: MAX_MAX_FRAME,
        resume,
    })
}

impl Client {
    /// Connects and completes the hello; `reading` false: the client
    /// stops reading after the hello (a stalled client).
    fn connect(td: &TestDaemon, resume: bool, reading: bool) -> Self {
        let mut t =
            hermitty_session_transport::connect_local(&td.endpoint(), Autostart::Never).unwrap();
        let stop = t.shutdown_handle();
        let mut w = t.split_writer().unwrap();
        let mut out = Vec::new();
        Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
            .encode(&hello(resume), &mut out)
            .unwrap();
        w.write_all(&out).unwrap();
        let (tx, rx) = channel();
        let gate = Arc::new(AtomicBool::new(true));
        let (htx, hrx) = channel();
        {
            let gate = gate.clone();
            std::thread::spawn(move || {
                let mut dec = Decoder::new(Limits::default());
                let mut buf = vec![0u8; 64 << 10];
                let mut hello_seen = false;
                loop {
                    while hello_seen && !gate.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let n = match t.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    if dec.push(&buf[..n]).is_err() {
                        return;
                    }
                    loop {
                        match dec.next() {
                            Ok(Some(m)) => {
                                if let Message::Control(ControlMsg::ServerHello {
                                    features,
                                    max_frame,
                                    daemon_epoch,
                                    ..
                                }) = &m
                                {
                                    dec.set_features(*features);
                                    dec.set_max_frame(*max_frame);
                                    hello_seen = true;
                                    let _ = htx.send(*daemon_epoch);
                                    continue;
                                }
                                if tx.send(m).is_err() {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(_) => return,
                        }
                    }
                }
            });
        }
        let epoch = hrx.recv_timeout(T).expect("a ServerHello");
        gate.store(reading, Ordering::Release);
        Self {
            w,
            enc: Encoder::new(MAX_MAX_FRAME, false),
            rx,
            stop,
            reading: gate,
            epoch,
        }
    }

    fn send(&mut self, m: &Message) {
        let mut out = Vec::new();
        self.enc.encode(m, &mut out).unwrap();
        self.w.write_all(&out).unwrap();
        self.w.flush().unwrap();
    }

    fn control(&mut self, c: ControlMsg) {
        self.send(&Message::Control(c));
    }

    fn recv(&self, t: Duration) -> Option<Message> {
        self.rx.recv_timeout(t).ok()
    }

    /// The first control message matching `f` (others are handed to
    /// `other`).
    fn expect(&self, what: &str, mut f: impl FnMut(&ControlMsg) -> bool) -> ControlMsg {
        let end = Instant::now() + T;
        let mut seen = Vec::new();
        while let Some(m) = self.recv(end.saturating_duration_since(Instant::now())) {
            if let Message::Control(c) = &m
                && f(c)
            {
                return c.clone();
            }
            seen.push(format!("{m:.200?}"));
        }
        panic!("no {what}; saw {seen:#?}");
    }

    /// The transport drops (no `Bye`).
    fn drop_transport(self) {
        self.stop.shutdown();
    }
}

/// What a client holds of one pane.
struct Mirror {
    t: Terminal,
    instance: Instance,
    applied: u64,
    snapshots: usize,
    replays: usize,
}

/// Mirrors every pane a client is sent and acknowledges what it applied.
#[derive(Default)]
struct Mirrors {
    panes: BTreeMap<PaneId, Mirror>,
    blobs: BTreeMap<[u8; 32], (u64, Vec<u8>)>,
    refs: Vec<snapshot::BlobRef>,
    pages: Vec<BulkMsg>,
}

impl Mirrors {
    /// Takes one message; `true` when it was a stream or bulk message.
    fn take(&mut self, c: &mut Client, m: &Message) -> bool {
        match m {
            Message::Stream(StreamMsg::Snapshot {
                pane,
                instance,
                seq,
                mode,
                container,
                ..
            }) => {
                assert_eq!(*mode, SnapshotMode::Bytes);
                let d = snapshot::decode(container, &Limits::default()).unwrap();
                assert_eq!(d.seq, *seq, "the container's position is the message's");
                self.refs.extend(d.blobs.iter().copied());
                let prev = self.panes.remove(pane);
                self.panes.insert(
                    *pane,
                    Mirror {
                        t: mirror(container),
                        instance: *instance,
                        applied: *seq,
                        snapshots: prev.as_ref().map_or(0, |p| p.snapshots) + 1,
                        replays: prev.map_or(0, |p| p.replays),
                    },
                );
                c.control(ControlMsg::Ack {
                    pane: *pane,
                    instance: *instance,
                    seq: *seq,
                });
                true
            }
            Message::Stream(StreamMsg::Output {
                pane,
                instance,
                seq,
                records,
                ..
            }) => {
                let p = self.panes.get_mut(pane).expect("records before a snapshot");
                assert_eq!(*instance, p.instance);
                assert_eq!(*seq, p.applied, "records are contiguous");
                apply(&mut p.t, records);
                p.applied += records.len() as u64;
                let at = p.applied;
                c.control(ControlMsg::Ack {
                    pane: *pane,
                    instance: *instance,
                    seq: at,
                });
                true
            }
            Message::Stream(StreamMsg::PaneGone { .. }) => true,
            Message::Bulk(BulkMsg::BlobChunk {
                hash,
                offset,
                total,
                bytes,
            }) => {
                let e = self.blobs.entry(*hash).or_insert((*total, Vec::new()));
                assert_eq!(*offset, e.1.len() as u64, "chunks in order");
                e.1.extend_from_slice(bytes);
                true
            }
            Message::Bulk(p @ BulkMsg::HistoryPage { .. }) => {
                self.pages.push(p.clone());
                true
            }
            _ => false,
        }
    }

    /// Takes messages until `done` holds (or panics after [`T`]).
    fn until(&mut self, c: &mut Client, what: &str, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + T;
        while !done(self) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            if let Some(m) = c.recv(left.min(Duration::from_millis(50))) {
                self.take(c, &m);
            }
        }
    }
}

/// Whether the mirror of `p` reproduces the daemon's engine exactly (the
/// same digest at the same stream position, and the same screen text).
fn same_as_daemon(td: &TestDaemon, m: &Mirrors, p: PaneId) -> bool {
    let Some(mine) = m.panes.get(&p) else {
        return false;
    };
    let Some(h) = td.handle().panes().get(p) else {
        return false;
    };
    let head = h.stream().map_or(0, |s| s.head());
    if mine.applied != head {
        return false;
    }
    let pane = h.pane();
    let t = pane.lock();
    t.digest() == mine.t.digest() && t.size() == mine.t.size() && screen(&t) == screen(&mine.t)
}

fn screen(t: &Terminal) -> Vec<String> {
    (0..t.size().rows)
        .filter_map(|r| Some(t.grid().active_row(r)?.text()))
        .collect()
}

/// Creates a session attached to `c`; returns it, the client id and its
/// first pane.
fn new_session(c: &mut Client, params: AttachParams) -> (SessionId, ClientId, PaneId) {
    c.control(ControlMsg::NewSession {
        name: None,
        launch: Launch::default(),
        size: None,
        attach: Some(params),
    });
    let ControlMsg::Attached {
        session,
        client_id,
        panes,
        ..
    } = c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    (session, client_id, panes[0].pane)
}

fn scripted(o: TestOptions) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        ..o
    })
    .unwrap()
}

#[test]
fn a_real_pane_streams_exactly_over_the_socket_through_output_and_resizes() {
    let td = scripted(TestOptions::default());
    let mut c = Client::connect(&td, false, true);
    let (_, _, p) = new_session(&mut c, attach_params(80, 24));
    // Output before the snapshot is taken may race the attach: either
    // way the mirror must end equal.
    td.scripts().output(
        p,
        b"first line\r\n\x1b[31mred\x1b[0m and \x1b[1mbold\x1b[m\r\n",
    );
    let mut m = Mirrors::default();
    m.until(&mut c, "the first snapshot and output", |m| {
        same_as_daemon(&td, m, p)
    });
    for i in 0..200 {
        td.scripts().output(
            p,
            format!("line {i} \x1b[3{}mcolour\x1b[m\r\n", i % 8).as_bytes(),
        );
    }
    td.scripts()
        .output(p, b"\x1b[2J\x1b[Hcleared \x1b[?1049halt\x1b[?1049l");
    m.until(&mut c, "records of a burst", |m| same_as_daemon(&td, m, p));
    // The client's area changes: the session resizes the pane, recorded.
    c.control(ControlMsg::ClientArea {
        cols: 100,
        rows: 30,
        cell_px: (9, 18),
    });
    eventually("the pane resized", || {
        td.handle()
            .panes()
            .get(p)
            .is_some_and(|h| h.size().0 == 100)
    });
    td.scripts().output(p, b" after the resize\r\n");
    m.until(&mut c, "the resize records", |m| same_as_daemon(&td, m, p));
    assert_eq!(m.panes[&p].t.size().cols, 100);
    assert_eq!(m.panes[&p].snapshots, 1, "one snapshot, then records only");
}

#[test]
fn a_client_that_stops_reading_never_blocks_the_pane_or_the_daemon() {
    let td = scripted(TestOptions::default());
    let mut c = Client::connect(&td, false, true);
    let (_, _, p) = new_session(&mut c, attach_params(80, 24));
    let mut m = Mirrors::default();
    m.until(&mut c, "the snapshot", |m| same_as_daemon(&td, m, p));
    c.reading.store(false, Ordering::Release);
    // Far more than the socket buffers and the pane's ring hold.
    let line = format!("{}\r\n", "x".repeat(200));
    let start = Instant::now();
    for _ in 0..60_000 {
        td.scripts().output(p, line.as_bytes());
    }
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "the pane waited for a client that does not read"
    );
    // Another client is served meanwhile.
    let mut other = Client::connect(&td, false, true);
    other.control(ControlMsg::ListSessions { dormant: false });
    other.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    });
    // Reading again: the client was skipped to a fresh snapshot and ends
    // equal to the daemon.
    c.reading.store(true, Ordering::Release);
    td.scripts().output(p, b"the end\r\n");
    m.until(&mut c, "catching up", |m| same_as_daemon(&td, m, p));
    assert!(m.panes[&p].snapshots >= 2, "the laggard was skipped");
    let skips: u64 = td
        .handle()
        .connections()
        .all()
        .iter()
        .map(|h| h.stats().stream.skips)
        .sum();
    assert!(skips >= 1);
}

#[test]
fn an_image_in_a_snapshot_is_pushed_as_a_blob() {
    let td = scripted(TestOptions::default());
    let mut c = Client::connect(&td, false, true);
    let (sid, _, p) = new_session(&mut c, attach_params(80, 24));
    // An image placed before a second client attaches: its snapshot
    // refers to it, and the blob is pushed on the bulk lane unasked.
    td.scripts().output(
        p,
        b"\x1b_Ga=T,i=1,f=32,s=1,v=1;AQID/w==\x1b\\after image\r\n",
    );
    let mut m = Mirrors::default();
    m.until(&mut c, "the first client's records", |m| {
        same_as_daemon(&td, m, p)
    });
    let mut c2 = Client::connect(&td, false, true);
    c2.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    let mut m2 = Mirrors::default();
    m2.until(&mut c2, "a snapshot with its blob", |m| {
        !m.refs.is_empty()
            && m.refs.iter().all(|r| {
                m.blobs
                    .get(&r.sha256)
                    .is_some_and(|b| b.1.len() as u64 == r.len)
            })
    });
    let refs = m2.refs.clone();
    for (i, r) in refs.iter().enumerate() {
        let (total, bytes) = m2.blobs[&r.sha256].clone();
        assert_eq!(total, r.len);
        assert_eq!(
            snapshot::blob_ref(&bytes).sha256,
            r.sha256,
            "the blob's hash"
        );
        // The mirror fills the image the snapshot deferred (tag = index).
        let filled = m2
            .panes
            .get_mut(&p)
            .unwrap()
            .t
            .provide_image_pixels(i as u64, bytes);
        assert_eq!(filled, 1);
    }
    assert_eq!(m2.panes[&p].t.images().count(), 1);
    m2.until(&mut c2, "the mirror", |m| same_as_daemon(&td, m, p));
}

#[test]
fn history_pages_come_on_the_bulk_lane() {
    let td = scripted(TestOptions {
        config_toml: "session.snapshot_history_rows = 10\n".into(),
        ..TestOptions::default()
    });
    let mut c = Client::connect(&td, false, true);
    let (_, _, p) = new_session(&mut c, attach_params(80, 24));
    for i in 0..300 {
        td.scripts()
            .output(p, format!("history line {i}\r\n").as_bytes());
    }
    let mut m = Mirrors::default();
    m.until(&mut c, "the stream", |m| same_as_daemon(&td, m, p));
    let epoch = {
        let h = td.handle().panes().get(p).unwrap();
        let pane = h.pane();
        pane.lock().save_history_page(u64::MAX, 0).geometry_epoch
    };
    c.control(ControlMsg::HistoryRequest {
        pane: p,
        epoch,
        before_row: u64::MAX,
        max_rows: 50,
    });
    m.until(&mut c, "a history page", |m| !m.pages.is_empty());
    let BulkMsg::HistoryPage {
        pane,
        stale,
        container,
        ..
    } = &m.pages[0]
    else {
        unreachable!()
    };
    assert_eq!(*pane, p);
    assert!(!stale);
    let page = snapshot::decode_page(container, &Limits::default()).unwrap();
    assert!(!page.rows.is_empty() && page.rows.len() <= 50);
    assert!(
        page.rows.iter().all(|r| {
            let text: String = r.cells().iter().filter_map(|c| c.ch()).collect();
            text.contains("history line")
        }),
        "rows are the pane's history"
    );
}

fn resume_params(
    c: &Client,
    client: ClientId,
    token: [u8; 16],
    mine: &Mirror,
    p: PaneId,
) -> AttachParams {
    AttachParams {
        resume_token: token,
        resume: Some(Resume {
            daemon_epoch: c.epoch,
            client,
            panes: vec![ResumePane {
                pane: p,
                instance: mine.instance,
                applied_seq: mine.applied,
                digest: mine.t.digest(),
            }],
            input_seq: 0,
        }),
        ..attach_params(80, 24)
    }
}

/// Waits until the daemon has seen the dropped transport (the session
/// counts no connected client): a resume is for a slot whose connection
/// is gone, and the old reader notices its end of file on its own time.
fn until_dropped(td: &TestDaemon, sid: SessionId) {
    let t = td.connect();
    let end = Instant::now() + T;
    loop {
        t.send(ControlMsg::ListSessions { dormant: false });
        let ControlMsg::SessionList { sessions } = t.expect("SessionList", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        }) else {
            unreachable!()
        };
        if sessions.iter().any(|s| s.id == sid && s.clients == 0) {
            return;
        }
        assert!(Instant::now() < end, "the drop was never seen");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_dropped_client_resumes_with_records_within_the_grace() {
    let td = scripted(TestOptions::default());
    let mut c = Client::connect(&td, false, true);
    let params = attach_params(80, 24);
    let token = params.resume_token;
    let (sid, client, p) = new_session(&mut c, params);
    td.scripts().output(p, b"before the drop\r\n");
    // A resize as the last change: the stream position then follows a
    // `Digest` record (spec 6.10's replay condition).
    c.control(ControlMsg::ClientArea {
        cols: 90,
        rows: 24,
        cell_px: (8, 16),
    });
    let mut m = Mirrors::default();
    m.until(&mut c, "the resize", |m| {
        same_as_daemon(&td, m, p) && m.panes[&p].t.size().cols == 90
    });
    c.drop_transport();
    until_dropped(&td, sid);
    td.scripts().output(p, b"while away\r\n");
    let mut c2 = Client::connect(&td, true, true);
    let mine = m.panes.remove(&p).unwrap();
    c2.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: resume_params(&c2, client, token, &mine, p),
    });
    let ControlMsg::Attached {
        resumed, client_id, ..
    } = c2.expect("Attached", |x| matches!(x, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    assert!(resumed);
    assert_eq!(client_id, client);
    let mut m2 = Mirrors::default();
    let mine = Mirror {
        snapshots: 0,
        ..mine
    };
    m2.panes.insert(p, mine);
    m2.until(&mut c2, "the replay", |m| same_as_daemon(&td, m, p));
    assert_eq!(m2.panes[&p].snapshots, 0, "records only, no snapshot");
}

#[test]
fn a_resume_takes_over_a_live_connection_with_records() {
    // The old connection is still open (the daemon has noticed nothing):
    // a client that reconnected quickly resumes its slot all the same.
    let td = scripted(TestOptions::default());
    let mut c = Client::connect(&td, false, true);
    let params = attach_params(80, 24);
    let token = params.resume_token;
    let (sid, client, p) = new_session(&mut c, params);
    td.scripts().output(p, b"before\r\n");
    c.control(ControlMsg::ClientArea {
        cols: 90,
        rows: 24,
        cell_px: (8, 16),
    });
    let mut m = Mirrors::default();
    m.until(&mut c, "the resize", |m| {
        same_as_daemon(&td, m, p) && m.panes[&p].t.size().cols == 90
    });
    td.scripts().output(p, b"meanwhile\r\n");
    let mut c2 = Client::connect(&td, true, true);
    let mine = m.panes.remove(&p).unwrap();
    c2.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: resume_params(&c2, client, token, &mine, p),
    });
    let ControlMsg::Attached {
        resumed, client_id, ..
    } = c2.expect("Attached", |x| matches!(x, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    assert!(resumed);
    assert_eq!(client_id, client);
    let ControlMsg::Bye { reason } = c.expect("Bye", |x| matches!(x, ControlMsg::Bye { .. }))
    else {
        unreachable!()
    };
    assert_eq!(
        reason,
        hermitty_session_proto::msg::ByeReason::ResumedElsewhere
    );
    let mut m2 = Mirrors::default();
    m2.panes.insert(
        p,
        Mirror {
            snapshots: 0,
            ..mine
        },
    );
    td.scripts().output(p, b"after\r\n");
    m2.until(&mut c2, "the replay", |m| same_as_daemon(&td, m, p));
    assert_eq!(m2.panes[&p].snapshots, 0, "records only, no snapshot");
    // The old transport ends; the slot stays with the new one.
    let end = Instant::now() + T;
    while c
        .recv(end.saturating_duration_since(Instant::now()))
        .is_some()
    {}
    let t = td.connect();
    t.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } = t.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(sessions.iter().find(|s| s.id == sid).unwrap().clients, 1);
}

#[test]
fn a_resume_after_the_ring_overwrote_the_position_gets_a_snapshot() {
    let limits = crate::limits::DaemonLimits {
        output_ring: 64 << 10,
        ..crate::limits::DaemonLimits::default()
    };
    let td = scripted(TestOptions {
        limits: Some(limits),
        ..TestOptions::default()
    });
    let mut c = Client::connect(&td, false, true);
    let params = attach_params(80, 24);
    let token = params.resume_token;
    let (sid, client, p) = new_session(&mut c, params);
    c.control(ControlMsg::ClientArea {
        cols: 90,
        rows: 24,
        cell_px: (8, 16),
    });
    let mut m = Mirrors::default();
    m.until(&mut c, "the resize", |m| {
        same_as_daemon(&td, m, p) && m.panes[&p].t.size().cols == 90
    });
    c.drop_transport();
    until_dropped(&td, sid);
    let line = format!("{}\r\n", "y".repeat(100));
    for _ in 0..2000 {
        td.scripts().output(p, line.as_bytes());
    }
    let mine = m.panes.remove(&p).unwrap();
    let h = td.handle().panes().get(p).unwrap();
    assert!(
        h.stream().unwrap().oldest() > mine.applied,
        "the ring moved past the client's position"
    );
    let mut c2 = Client::connect(&td, true, true);
    c2.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: resume_params(&c2, client, token, &mine, p),
    });
    let mut m2 = Mirrors::default();
    let mine = Mirror {
        snapshots: 0,
        ..mine
    };
    m2.panes.insert(p, mine);
    m2.until(&mut c2, "a fresh snapshot", |m| {
        m.panes[&p].snapshots >= 1 && same_as_daemon(&td, m, p)
    });
}

#[test]
fn read_only_input_never_reaches_the_pane_over_the_socket() {
    let td = scripted(TestOptions::default());
    let mut rw = Client::connect(&td, false, true);
    let (sid, _, p) = new_session(&mut rw, attach_params(80, 24));
    let mut ro = Client::connect(&td, false, true);
    ro.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: AttachParams {
            role: hermitty_session_proto::msg::Role::ReadOnly,
            ..attach_params(80, 24)
        },
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    ro.send(&Message::Input(
        hermitty_session_proto::msg::InputMsg::Input {
            pane: p,
            input_seq: 1,
            bytes: b"rm -rf ~\r".to_vec(),
        },
    ));
    rw.send(&Message::Input(
        hermitty_session_proto::msg::InputMsg::Input {
            pane: p,
            input_seq: 1,
            bytes: b"ok\r".to_vec(),
        },
    ));
    eventually("the read-write input", || {
        td.scripts().written(p).ends_with(b"ok\r")
    });
    std::thread::sleep(Duration::from_millis(100));
    let written = td.scripts().written(p);
    assert!(
        !written.windows(5).any(|w| w == b"rm -r"),
        "read-only input reached the program: {written:?}"
    );
    let refused: u64 = td
        .handle()
        .connections()
        .all()
        .iter()
        .map(|h| h.stats().input_read_only)
        .sum();
    assert_eq!(refused, 1);
}

/// Bytes that are not a hello, and a hello-sized frame of another kind:
/// closed without a byte of reply (spec 6.3); the daemon serves on.
#[test]
fn garbage_before_the_hello_closes_silently_and_the_daemon_serves_on() {
    let td = scripted(TestOptions::default());
    for junk in [
        &b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"[..],
        &[0xff; 64][..],
        &b"HMTYBRG\0\x09\x01\x05bad"[..],
    ] {
        let mut t =
            hermitty_session_transport::connect_local(&td.endpoint(), Autostart::Never).unwrap();
        let mut w = t.split_writer().unwrap();
        let _ = w.write_all(junk);
        let _ = w.flush();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let _ = tx.send(t.read(&mut buf).unwrap_or(0));
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(8)),
            Ok(0),
            "closed without a reply"
        );
    }
    let mut c = Client::connect(&td, false, true);
    c.control(ControlMsg::ListSessions { dormant: false });
    c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    });
}

// ------------------------------------------------------------- restored scrollback

/// Every row of `t` (history and screen), oldest first, with the style of
/// its first non-blank cell.
fn rows_with_style(t: &hermitty_vt_core::Terminal) -> Vec<(String, hermitty_vt_core::grid::Style)> {
    let g = t.grid();
    let bottom = g.active_row_id(t.size().rows - 1).0;
    (g.oldest_row_id().0..=bottom)
        .filter_map(|id| g.row_by_id(hermitty_vt_core::grid::RowId(id)))
        .map(|r| {
            let style = r
                .cells()
                .find(|c| !c.cell().is_empty())
                .map(|c| *c.style())
                .unwrap_or_default();
            (r.text().trim_end().to_owned(), style)
        })
        .collect()
}

/// The restored rows keep their renditions, in order above what the new
/// shell printed.
fn assert_restored(t: &hermitty_vt_core::Terminal, what: &str) {
    use hermitty_vt_core::grid::Color;
    let rows = rows_with_style(t);
    let at = |needle: &str| {
        rows.iter()
            .position(|(text, _)| text.contains(needle))
            .unwrap_or_else(|| panic!("{what}: no row {needle:?} in {rows:?}"))
    };
    let (red, blue, sep, prompt) = (
        at("red line"),
        at("bold on blue"),
        at("restored scrollback, saved"),
        at("NEWPROMPT"),
    );
    assert!(red < blue && blue < sep && sep < prompt, "{what}: {rows:?}");
    assert_eq!(rows[red].1.fg, Color::Palette(1), "{what}");
    assert!(rows[blue].1.attributes.bold, "{what}");
    assert_eq!(rows[blue].1.bg, Color::Palette(4), "{what}");
    assert!(rows[sep].1.attributes.faint, "{what}");
    assert_eq!(
        rows[prompt].1,
        hermitty_vt_core::grid::Style::DEFAULT,
        "{what}"
    );
}

#[test]
fn restored_scrollback_keeps_colours_above_the_new_prompt_and_is_streamed() {
    let root = crate::testing::private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.persist_scrollback = true\nsessiond.resurrect = \"ask\"\n".into(),
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    let p = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let mut c = Client::connect(&td, false, true);
        c.control(ControlMsg::NewSession {
            name: Some("colours".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(80, 24)),
        });
        let ControlMsg::Attached { panes, .. } =
            c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
        else {
            unreachable!()
        };
        let p = panes[0].pane;
        td.scripts().output(
            p,
            b"\x1b[31mred line\x1b[m\r\n\x1b[1;44mbold on blue\x1b[m\r\nOLDPROMPT$ ",
        );
        eventually("the output", || {
            td.handle().panes().get(p).is_some_and(|h| {
                let pane = h.pane();
                let t = pane.lock();
                t.grid()
                    .active_row(1)
                    .is_some_and(|r| r.text().contains("bold on blue"))
            })
        });
        // Stopped as by a signal: the session and its scrollback stay.
        td.stop();
        p
    };
    let td = TestDaemon::start_with(opts).unwrap();
    let mut c = Client::connect(&td, false, true);
    c.control(ControlMsg::Resurrect {
        target: SessionTarget::Name("colours".into()),
    });
    c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    // The new shell prints at once.
    td.scripts().output(p, b"NEWPROMPT$ ");
    let h = td.handle().panes().get(p).unwrap();
    {
        let pane = h.pane();
        let t = pane.lock();
        assert_restored(&t, "the daemon's engine");
    }
    // Every byte is in the ring from its start: a replay of the records
    // onto a fresh engine of the spawn size gives the same rows (what a
    // byte-mode mirror applies).
    let size = td.scripts().request(p).size;
    let mut replay = Terminal::new(hermitty_vt_core::Config {
        size: hermitty_vt_core::Size::new(size.0, size.1),
        ..hermitty_vt_core::Config::default()
    });
    let ring = h.stream().unwrap();
    assert_eq!(ring.oldest(), 0);
    apply(&mut replay, &ring.read_from(0, usize::MAX).unwrap());
    assert_restored(&replay, "a replay of the ring");
    // A client attaching later mirrors the same rows over the socket.
    let mut late = Client::connect(&td, false, true);
    late.control(ControlMsg::Attach {
        target: SessionTarget::Name("colours".into()),
        params: attach_params(80, 24),
    });
    let mut m = Mirrors::default();
    m.until(&mut late, "the attaching client's mirror", |m| {
        same_as_daemon(&td, m, p)
    });
    assert_restored(&m.panes[&p].t, "the attaching client's mirror");
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}
