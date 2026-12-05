//! Test support: an in-memory transport pair and a scripted fake daemon
//! built from session-proto's `Encoder` and `Decoder` (the real daemon is
//! WP-DAEMON's, written in parallel). Portable: no sockets, so the tests
//! also type-check for Windows.

#![allow(dead_code)] // each test file uses part of it

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_core::session::{SessionLink, SessionUpdate};
use crabitty_session_client::{
    AttachKind, AttachRequest, AttachedSession, Connection, Dialer, HelloOptions, Timing,
    TransportEvents,
};
use crabitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ControlMsg, LimitSummary, PaneHeader, Presence, Role,
    SessionTarget, Subscription, ViewMode,
};
use crabitty_session_proto::{Decoder, Encoder, FrameHeader, Lane, Limits, Message, features};
use crabitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport, TransportError};

// ------------------------------------------------------------------ pipes

#[derive(Default)]
struct PipeState {
    buf: VecDeque<u8>,
    closed: bool,
}

/// One direction of an in-memory byte stream.
#[derive(Default)]
pub struct Pipe {
    st: Mutex<PipeState>,
    cv: Condvar,
}

impl Pipe {
    fn write(&self, b: &[u8]) -> std::io::Result<usize> {
        let mut st = self.st.lock().unwrap();
        if st.closed {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        st.buf.extend(b);
        self.cv.notify_all();
        Ok(b.len())
    }

    /// Reads; `Ok(0)` at end of stream, `TimedOut` after `timeout`.
    fn read(&self, out: &mut [u8], timeout: Option<Duration>) -> std::io::Result<usize> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut st = self.st.lock().unwrap();
        while st.buf.is_empty() && !st.closed {
            match deadline {
                None => st = self.cv.wait(st).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    st = self.cv.wait_timeout(st, d - now).unwrap().0;
                }
            }
        }
        let n = out.len().min(st.buf.len());
        for (o, b) in out.iter_mut().zip(st.buf.drain(..n)) {
            *o = b;
        }
        Ok(n)
    }

    fn close(&self) {
        self.st.lock().unwrap().closed = true;
        self.cv.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.st.lock().unwrap().closed
    }
}

/// The client's end of an in-memory transport.
pub struct MemTransport {
    inbound: Arc<Pipe>,
    outbound: Arc<Pipe>,
    peer: PeerInfo,
}

struct PipeWriter(Arc<Pipe>);

impl Write for PipeWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Read for MemTransport {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.inbound.read(b, None)
    }
}

impl Write for MemTransport {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.outbound.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Transport for MemTransport {
    fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(PipeWriter(self.outbound.clone())))
    }
    fn shutdown(&self) {
        self.inbound.close();
        self.outbound.close();
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        let (a, b) = (self.inbound.clone(), self.outbound.clone());
        ShutdownHandle::new(move || {
            a.close();
            b.close();
        })
    }
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

impl Drop for MemTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A transport and the fake daemon at its other end.
pub fn pair() -> (Box<dyn Transport>, FakeDaemon) {
    pair_as(PeerKind::Local)
}

/// [`pair`] whose transport says it reaches its daemon as `kind`.
pub fn pair_as(kind: PeerKind) -> (Box<dyn Transport>, FakeDaemon) {
    let to_client = Arc::new(Pipe::default());
    let to_daemon = Arc::new(Pipe::default());
    let t = MemTransport {
        inbound: to_client.clone(),
        outbound: to_daemon.clone(),
        peer: PeerInfo {
            kind,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        },
    };
    let d = FakeDaemon {
        inbound: to_daemon,
        outbound: to_client,
        dec: Decoder::new(Limits::default()),
        enc: Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false),
    };
    (Box::new(t), d)
}

// ------------------------------------------------------------- the daemon

/// The daemon's end: decodes what the client sends, encodes what the
/// script sends, and can send raw bytes the encoder would refuse.
pub struct FakeDaemon {
    inbound: Arc<Pipe>,
    outbound: Arc<Pipe>,
    pub dec: Decoder,
    pub enc: Encoder,
}

pub const EPOCH: u64 = 0xE90C;

impl FakeDaemon {
    /// The next message from the client; `None` on timeout or end of
    /// stream. Panics on a decoder error (the client must not send one).
    pub fn recv(&mut self, timeout: Duration) -> Option<Message> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(m) = self
                .dec
                .next()
                .expect("the client sent a malformed message")
            {
                return Some(m);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let mut b = [0u8; 65536];
            match self.inbound.read(&mut b, Some(deadline - now)) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.dec.push(&b[..n]).expect("client framing"),
            }
        }
    }

    /// The next control message satisfying `pred`, skipping others.
    pub fn recv_control(
        &mut self,
        timeout: Duration,
        pred: impl Fn(&ControlMsg) -> bool,
    ) -> Option<ControlMsg> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.recv(left)? {
                Message::Control(c) if pred(&c) => return Some(c),
                _ => {}
            }
        }
    }

    /// Whether the client closed its end (or shut the transport down)
    /// within `timeout`, draining what it sent before.
    pub fn closed_by_client(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut b = [0u8; 65536];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            match self.inbound.read(&mut b, Some(deadline - now)) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e) => return e.kind() != std::io::ErrorKind::TimedOut,
            }
        }
    }

    /// Everything the client sent until it closed (or `timeout`), decoded
    /// leniently: what decoded before an error.
    pub fn drain(&mut self, timeout: Duration) -> Vec<Message> {
        let mut out = Vec::new();
        while let Some(m) = self.recv(timeout) {
            out.push(m);
        }
        out
    }

    pub fn send(&mut self, m: Message) {
        let mut b = Vec::new();
        self.enc.encode(&m, &mut b).expect("encodable");
        let _ = self.outbound.write(&b);
    }

    pub fn control(&mut self, c: ControlMsg) {
        self.send(Message::Control(c));
    }

    pub fn send_raw(&self, b: &[u8]) {
        let _ = self.outbound.write(b);
    }

    /// Ends the daemon's side (the client sees end of file).
    pub fn close(&self) {
        self.outbound.close();
        self.inbound.close();
    }

    pub fn is_closed(&self) -> bool {
        self.inbound.is_closed()
    }

    /// Reads the `ClientHello` and answers with `server_hello(features)`;
    /// sets the negotiated features on both codec halves.
    pub fn accept(&mut self, features: u64) -> ControlMsg {
        let hello = self.recv(Duration::from_secs(5)).expect("a ClientHello");
        let Message::Control(h @ ControlMsg::ClientHello { .. }) = hello else {
            panic!("the first message was not a hello: {hello:?}");
        };
        let ControlMsg::ClientHello {
            features: offered, ..
        } = &h
        else {
            unreachable!()
        };
        let f = features & offered;
        self.control(server_hello(f, EPOCH));
        self.dec.set_features(f);
        self.enc = Encoder::new(1 << 20, f & features::ZSTD != 0);
        h
    }

    /// Accepts the hello with `features`, then answers the next `Attach`
    /// (or attaching `NewSession`) with `Attached` for `doc`.
    pub fn accept_attach(&mut self, features: u64, doc: LayoutDoc) -> AttachParams {
        self.accept(features);
        let params = self.expect_attach();
        self.attached(doc, false);
        params
    }

    /// The next `Attach` or attaching `NewSession`, returning its
    /// parameters.
    pub fn expect_attach(&mut self) -> AttachParams {
        let m = self
            .recv_control(Duration::from_secs(5), |c| {
                matches!(
                    c,
                    ControlMsg::Attach { .. }
                        | ControlMsg::NewSession {
                            attach: Some(_),
                            ..
                        }
                )
            })
            .expect("an Attach");
        match m {
            ControlMsg::Attach { params, .. } => params,
            ControlMsg::NewSession {
                attach: Some(p), ..
            } => p,
            _ => unreachable!(),
        }
    }

    pub fn attached(&mut self, doc: LayoutDoc, resumed: bool) {
        let panes = doc
            .panes
            .iter()
            .map(|f| PaneHeader {
                pane: f.pane,
                instance: f.instance,
                cols: doc.cols,
                rows: doc.rows,
            })
            .collect();
        self.control(ControlMsg::Attached {
            session: doc.session,
            client_id: ClientId(5),
            layout: doc,
            panes,
            resumed,
        });
    }
}

pub fn server_hello(features: u64, epoch: u64) -> ControlMsg {
    ControlMsg::ServerHello {
        version: 1,
        app_version: "0.0.0".into(),
        daemon_epoch: epoch,
        host_label: "testhost".into(),
        daemon_key_id: None,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
        features,
        max_frame: 1 << 20,
        admin: true,
        role_ceiling: Role::ReadWrite,
        limits: LimitSummary::default(),
    }
}

// --------------------------------------------------------------- raw bytes

/// The wire body of a control message (postcard without the variant
/// index) and its kind number, for frames the encoder would refuse.
pub fn raw_control(c: &ControlMsg) -> (u8, Vec<u8>) {
    let (_, kind, _) = crabitty_session_proto::kind_of(&Message::Control(c.clone()));
    let b = postcard::to_stdvec(c).expect("serialises");
    (kind, b[1..].to_vec())
}

/// One frame.
pub fn frame(lane: Lane, kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let h = FrameHeader {
        len: u32::try_from(body.len()).unwrap(),
        lane,
        kind,
        flags,
    };
    let mut v = h.to_bytes().to_vec();
    v.extend_from_slice(body);
    v
}

/// A message's body split into fragments of at most `frag` bytes.
pub fn fragments(lane: Lane, kind: u8, body: &[u8], frag: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = body.chunks(frag).collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = if i + 1 < chunks.len() {
            crabitty_session_proto::FLAG_MORE
        } else {
            0
        };
        out.extend(frame(lane, kind, more, c));
    }
    out
}

// ---------------------------------------------------------------- layouts

/// A valid one-tab document with panes `100..100+n` split side by side.
pub fn doc(rev: u64, n: u64) -> LayoutDoc {
    let mut root = Node::Leaf(PaneId(100));
    for p in 1..n {
        root = Node::Split {
            axis: crabitty_session_proto::intent::Axis::Vertical,
            ratio_bits: 0.5f32.to_bits(),
            first: Box::new(root),
            second: Box::new(Node::Leaf(PaneId(100 + p))),
        };
    }
    LayoutDoc {
        rev,
        daemon_now_ms: 1_000,
        session: SessionId(1),
        name: "work".into(),
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        tabs: vec![TabDoc {
            id: TabId(10),
            name: None,
            root,
            focused: PaneId(100),
            zoomed: None,
            history: Vec::new(),
            bell: false,
            activity: false,
            progress: Progress::None,
        }],
        active_tab: TabId(10),
        tray: Vec::new(),
        panes: (0..n).map(|p| facts(PaneId(100 + p))).collect(),
    }
}

pub fn facts(pane: PaneId) -> PaneFacts {
    PaneFacts {
        pane,
        instance: Instance(1),
        profile: None,
        program: "sh".into(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    }
}

// ------------------------------------------------------------ the client

pub fn timing() -> Timing {
    Timing {
        hello: Duration::from_millis(500),
        request: Duration::from_secs(5),
        ping_after: Duration::from_millis(200),
        // Long: the scripted daemons are mostly silent. Resume tests
        // shorten it.
        lost_after: Duration::from_secs(30),
        backoff_first: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),

        prompt_expiry: Duration::from_secs(30),
    }
}

pub fn hello() -> HelloOptions {
    HelloOptions::new(ClientKind::Test, "0.0.0")
}

pub fn params(role: Role) -> AttachParams {
    AttachParams {
        role,
        view: ViewMode::Follow,
        area: Area { cols: 80, rows: 24 },
        cell_px: (8, 16),
        subscribe: Subscription::All,
        presence: Presence::default(),
        resume_token: [0; 16],
        resume: None,
    }
}

pub fn attach_request(role: Role) -> AttachRequest {
    AttachRequest {
        kind: AttachKind::Existing(SessionTarget::MostRecent),
        params: params(role),
        detach_others: false,
    }
}

/// Counts wake-ups.
#[derive(Default)]
pub struct TestWaker {
    n: AtomicUsize,
}

impl Waker for TestWaker {
    fn wake(&self) {
        self.n.fetch_add(1, Ordering::SeqCst);
    }
}

impl TestWaker {
    pub fn count(&self) -> usize {
        self.n.load(Ordering::SeqCst)
    }
}

/// Collects a link's updates until `pred` holds for one of them (returns
/// everything taken so far), or panics after `timeout`.
pub fn wait_for(
    link: &dyn SessionLink,
    seen: &mut Vec<SessionUpdate>,
    timeout: Duration,
    pred: impl Fn(&SessionUpdate) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let mut checked = 0;
    loop {
        seen.extend(link.take_updates());
        if seen[checked..].iter().any(&pred) {
            return;
        }
        checked = seen.len();
        assert!(
            Instant::now() < deadline,
            "timed out; updates so far: {seen:#?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until `f` holds, polling.
pub fn eventually(timeout: Duration, f: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

/// Opens a connection to a fake daemon run by `script` on its own thread.
pub fn open_with<R: Send + 'static>(
    timing: Timing,
    script: impl FnOnce(FakeDaemon) -> R + Send + 'static,
) -> (
    Result<Connection, crabitty_session_client::ClientError>,
    std::thread::JoinHandle<R>,
) {
    let (t, d) = pair();
    let h = std::thread::spawn(move || script(d));
    (Connection::open_with(t, hello(), timing), h)
}

/// An attached session over a fake daemon that accepted with `features`
/// and `doc`; the daemon end is returned for the test to script.
pub fn attach(
    features: u64,
    doc: LayoutDoc,
    role: Role,
) -> (AttachedSession, FakeDaemon, Arc<TestWaker>) {
    attach_with(features, doc, role, timing(), |_| {})
}

/// [`attach`] with explicit timers and a hook to set up the connection
/// (dialer, event sink) before attaching.
pub fn attach_with(
    features: u64,
    doc: LayoutDoc,
    role: Role,
    timing: Timing,
    setup: impl FnOnce(&mut Connection),
) -> (AttachedSession, FakeDaemon, Arc<TestWaker>) {
    attach_over(PeerKind::Local, features, doc, role, timing, setup)
}

/// [`attach_with`] over a transport that reaches its daemon as `kind`.
pub fn attach_over(
    kind: PeerKind,
    features: u64,
    doc: LayoutDoc,
    role: Role,
    timing: Timing,
    setup: impl FnOnce(&mut Connection),
) -> (AttachedSession, FakeDaemon, Arc<TestWaker>) {
    let (t, mut d) = pair_as(kind);
    let h = std::thread::spawn(move || {
        d.accept_attach(features, doc);
        d
    });
    let mut c = Connection::open_with(t, hello(), timing).expect("hello");
    setup(&mut c);
    let w = Arc::new(TestWaker::default());
    let link = c.attach(attach_request(role), w.clone()).expect("attach");
    (link, h.join().unwrap(), w)
}

/// A dialer handing out queued transports; fails when none is queued.
#[derive(Default)]
pub struct QueueDialer {
    pub queue: Mutex<VecDeque<Box<dyn Transport>>>,
    pub dials: AtomicUsize,
}

impl Dialer for QueueDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        self.dials.fetch_add(1, Ordering::SeqCst);
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(TransportError::NotRunning)
    }
    fn alias(&self) -> Option<String> {
        Some("prod1".into())
    }
}

// ---------------------------------------------------------------- streams

/// A byte-mode snapshot of an empty 80×24 engine at `seq`.
pub fn snapshot(pane: PaneId, instance: Instance, seq: u64) -> Message {
    use crabitty_session_proto::msg::{SnapshotMode, StreamMsg};
    use crabitty_session_proto::snapshot::{EncodeOptions, encode};
    let t = crabitty_vt_core::Terminal::new(crabitty_vt_core::Config::default());
    let s = t.save_state(&crabitty_vt_core::snapshot::SaveOptions::default());
    let e = encode(
        &s,
        &t.engine_params(),
        &EncodeOptions {
            history_rows: None,
            inline_images: false,
            seq,
            input_ack: 0,
        },
    )
    .expect("snapshot");
    Message::Stream(StreamMsg::Snapshot {
        pane,
        instance,
        seq,
        mode: SnapshotMode::Bytes,
        input_ack: 0,
        container: e.bytes,
    })
}

/// `Output` with one `Data` record of `text`.
pub fn output(pane: PaneId, instance: Instance, seq: u64, text: &[u8], input_ack: u32) -> Message {
    use crabitty_session_proto::msg::StreamMsg;
    use crabitty_session_proto::records::{Record, append};
    let mut records = Vec::new();
    append(&mut records, &Record::Data(text));
    Message::Stream(StreamMsg::Output {
        pane,
        instance,
        seq,
        input_ack,
        records,
    })
}

/// Records `transport.lost` and `transport.restored`.
#[derive(Default)]
pub struct EventLog {
    pub events: Mutex<Vec<String>>,
}

impl TransportEvents for EventLog {
    fn lost(&self, transport: &str, host_alias: Option<&str>) {
        self.events
            .lock()
            .unwrap()
            .push(format!("lost {transport} {}", host_alias.unwrap_or("-")));
    }
    fn restored(&self, _down_ms: u64) {
        self.events.lock().unwrap().push("restored".into());
    }
}
