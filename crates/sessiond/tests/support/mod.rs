//! Support of the exit tests (spec 23.5): the REAL daemon
//! (`sessiond::testing::TestDaemon`, its own connection server on a private
//! socket) and the REAL client library (`session-client`'s `Connection`
//! and `AttachedSession`), joined over `session_transport::connect_local`.
//! Nothing here touches the user's runtime directory, bus or keyring.

#![allow(dead_code)] // each exit test uses part of it

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::layout::PaneId as CorePaneId;
use hermitty_core::session::{ConnectionState, IntentId, LayoutView, SessionLink, SessionUpdate};
use hermitty_core::{Pane, Waker};
use hermitty_session_client::{
    AttachKind, AttachRequest, AttachedSession, Connection, Dialer, HelloOptions, Timing,
    TransportEvents,
};
use hermitty_session_proto::ids::PaneId;
use hermitty_session_proto::intent::{Intent, IntentOutcome, Launch};
use hermitty_session_proto::layout::LayoutDoc;
use hermitty_session_proto::msg::{
    AttachParams, ClientKind, ControlMsg, Role, SessionTarget, ViewMode,
};
use hermitty_session_transport::{
    Autostart, Endpoint, ShutdownHandle, Transport, TransportError, connect_local,
};
use hermitty_sessiond::testing::{TestDaemon, attach_params};
use hermitty_vt_core::graphics::ImageState;
use hermitty_vt_core::snapshot::SaveOptions;

/// Everything, all history (vt-core spec 8).
pub const FULL: SaveOptions = SaveOptions { history_rows: None };

/// How long a step may take on a loaded CI host.
pub const T: Duration = Duration::from_secs(30);

/// `<ENV_PREFIX>_TEST_SKIP_LOG`: when set (the gate and
/// `scripts/phase5/exit.sh` set it), every exit test that skips appends
/// one line `<test>\t<reason>` to that file, so a skip is listed at the
/// end of the run instead of passing silently.
#[must_use]
pub fn skip_log_variable() -> String {
    format!("{}_TEST_SKIP_LOG", hermitty_brand::ENV_PREFIX)
}

/// Says why `test` skips (a line starting `skipping:` on standard error,
/// which `scripts/phase5/exit.sh` reports as a skip) and records it in
/// the skip log when one is set.
pub fn skip(test: &str, why: &str) {
    eprintln!("skipping: {test}: {why}");
    if let Some(p) = std::env::var_os(skip_log_variable()) {
        use std::io::Write as _;
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// A waker that does nothing (the tests poll).
pub struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// Short client timers, so reconnects happen quickly.
#[must_use]
pub fn timing() -> Timing {
    Timing {
        hello: Duration::from_secs(5),
        request: Duration::from_secs(20),
        ping_after: Duration::from_secs(2),
        lost_after: Duration::from_secs(6),
        backoff_first: Duration::from_millis(20),
        backoff_max: Duration::from_millis(200),
        prompt_expiry: Duration::from_secs(5),
    }
}

/// Dials the daemon's private socket; remembers the last transport's
/// shutdown handle so a test can drop the connection under the client
/// (spec 23.5 test 2's "transport wrapper").
pub struct LocalDialer {
    endpoint: Endpoint,
    last: Mutex<Option<ShutdownHandle>>,
    /// Transports dialed so far.
    pub dials: AtomicUsize,
    /// Rewrite the client's hello to claim this engine conformance
    /// revision (a client of another build, spec 4.4, 6.5).
    conformance_rev: Option<u32>,
}

impl LocalDialer {
    /// A dialer of `td`'s socket.
    #[must_use]
    pub fn new(td: &TestDaemon) -> Arc<Self> {
        Arc::new(Self {
            endpoint: td.endpoint(),
            last: Mutex::new(None),
            dials: AtomicUsize::new(0),
            conformance_rev: None,
        })
    }

    /// A dialer of a daemon's socket at `path` (a daemon process).
    #[must_use]
    pub fn for_socket(path: &std::path::Path) -> Arc<Self> {
        Arc::new(Self {
            endpoint: Endpoint {
                path: path.to_path_buf(),
            },
            last: Mutex::new(None),
            dials: AtomicUsize::new(0),
            conformance_rev: None,
        })
    }

    /// A dialer whose transports rewrite the client's `ClientHello` to
    /// claim engine conformance revision `rev`: the daemon then streams
    /// every pane in screen mode (spec 4.4, 6.5), which a client of this
    /// build cannot otherwise provoke.
    #[must_use]
    pub fn with_conformance_rev(td: &TestDaemon, rev: u32) -> Arc<Self> {
        Arc::new(Self {
            endpoint: td.endpoint(),
            last: Mutex::new(None),
            dials: AtomicUsize::new(0),
            conformance_rev: Some(rev),
        })
    }

    /// Shuts the current transport down (both directions; no `Bye`).
    pub fn drop_now(&self) {
        if let Some(h) = self.last.lock().unwrap().as_ref() {
            h.shutdown();
        }
    }
}

impl Dialer for LocalDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        let t = connect_local(&self.endpoint, Autostart::Never)?;
        *self.last.lock().unwrap() = Some(t.shutdown_handle());
        self.dials.fetch_add(1, Ordering::Relaxed);
        Ok(match self.conformance_rev {
            Some(rev) => Box::new(HelloRewrite::new(t, rev)),
            None => t,
        })
    }
}

/// Bytes written before the hello was rewritten, shared by a transport
/// and its split writer (whichever writes the hello).
struct HelloState {
    rev: u32,
    done: bool,
    pending: Vec<u8>,
}

impl HelloState {
    /// Takes `buf` into the pending bytes; once they hold the first frame
    /// (the hello, one frame), returns the bytes to send instead: the
    /// hello re-encoded with `rev`, then the rest unchanged.
    fn rewrite(&mut self, buf: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
        use hermitty_session_proto::{FRAME_HEADER_LEN, FrameHeader, Limits, msg::Message};
        if self.done {
            return Ok(Some(buf.to_vec()));
        }
        self.pending.extend_from_slice(buf);
        if self.pending.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        let mut h = [0u8; FRAME_HEADER_LEN];
        h.copy_from_slice(&self.pending[..FRAME_HEADER_LEN]);
        let header = FrameHeader::parse(&h)
            .ok_or_else(|| std::io::Error::other("a malformed first frame"))?;
        let end = FRAME_HEADER_LEN + header.len as usize;
        if self.pending.len() < end {
            return Ok(None);
        }
        let mut dec = hermitty_session_proto::Decoder::new(Limits::default());
        dec.push(&self.pending[..end])
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        let Some(Message::Control(ControlMsg::ClientHello {
            magic,
            versions,
            app_version,
            client_kind,
            features,
            conformance_rev: _,
            saved_state_versions,
            max_frame,
            resume,
        })) = dec
            .next()
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?
        else {
            return Err(std::io::Error::other("the first frame is not a hello"));
        };
        let hello = Message::Control(ControlMsg::ClientHello {
            magic,
            versions,
            app_version,
            client_kind,
            features,
            conformance_rev: self.rev,
            saved_state_versions,
            max_frame,
            resume,
        });
        let mut out = Vec::new();
        hermitty_session_proto::Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
            .encode(&hello, &mut out)
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        out.extend_from_slice(&self.pending[end..]);
        self.pending.clear();
        self.done = true;
        Ok(Some(out))
    }
}

/// Writes through [`HelloState`].
struct RewriteWriter {
    inner: Box<dyn std::io::Write + Send>,
    state: Arc<Mutex<HelloState>>,
}

impl std::io::Write for RewriteWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let out = self.state.lock().unwrap().rewrite(buf)?;
        if let Some(out) = out {
            self.inner.write_all(&out)?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A transport whose first frame (the client's hello) is rewritten
/// ([`LocalDialer::with_conformance_rev`]).
struct HelloRewrite {
    inner: Box<dyn Transport>,
    state: Arc<Mutex<HelloState>>,
}

impl HelloRewrite {
    fn new(inner: Box<dyn Transport>, rev: u32) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(HelloState {
                rev,
                done: false,
                pending: Vec::new(),
            })),
        }
    }
}

impl std::io::Read for HelloRewrite {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl std::io::Write for HelloRewrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let out = self.state.lock().unwrap().rewrite(buf)?;
        if let Some(out) = out {
            self.inner.write_all(&out)?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Transport for HelloRewrite {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(RewriteWriter {
            inner: self.inner.split_writer()?,
            state: Arc::clone(&self.state),
        }))
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        self.inner.shutdown_handle()
    }
    fn peer(&self) -> &hermitty_session_transport::PeerInfo {
        self.inner.peer()
    }
}

/// `transport.lost` / `transport.restored` as seen by a client.
#[derive(Default)]
pub struct SeenTransport {
    /// Losses.
    pub lost: AtomicUsize,
    /// Restorations.
    pub restored: AtomicUsize,
}

impl TransportEvents for SeenTransport {
    fn lost(&self, _transport: &str, _alias: Option<&str>) {
        self.lost.fetch_add(1, Ordering::Relaxed);
    }
    fn restored(&self, _down_ms: u64) {
        self.restored.fetch_add(1, Ordering::Relaxed);
    }
}

/// A connection after the hello, through the real socket.
pub fn connect(td: &TestDaemon, kind: ClientKind) -> (Connection, Arc<LocalDialer>) {
    let d = LocalDialer::new(td);
    let c = Connection::dial(d.clone(), HelloOptions::new(kind, "0.0.0"), timing())
        .expect("hello with the daemon");
    (c, d)
}

/// One attached client and what it has received.
pub struct Client {
    /// The link.
    pub link: AttachedSession,
    /// The dialer (to drop its transport).
    pub dialer: Arc<LocalDialer>,
    /// Its window's panes, by this process's id.
    pub panes: BTreeMap<CorePaneId, Box<Pane>>,
    /// The last layout.
    pub view: Option<Box<LayoutView>>,
    /// Session size and policy last reported.
    pub size: Option<(u16, u16)>,
    /// Intent outcomes by id.
    pub outcomes: BTreeMap<u64, IntentOutcome>,
    /// The last `PaneMeta` of each pane (this process's ids).
    pub metas: BTreeMap<CorePaneId, hermitty_session_proto::layout::PaneMetaDoc>,
    /// OSC 52 writes routed to this client: pane, selection, bytes.
    pub clip_writes: Vec<(
        CorePaneId,
        hermitty_session_proto::msg::ClipboardKind,
        Vec<u8>,
    )>,
    /// OSC 52 reads offered to this client: id, pane, selection.
    pub clip_reads: Vec<(u64, CorePaneId, hermitty_session_proto::msg::ClipboardKind)>,
    /// Every other update, in order (debugging, assertions).
    pub other: Vec<String>,
    /// `transport.lost` / `restored` counters.
    pub transport: Arc<SeenTransport>,
}

impl Client {
    /// Attaches (or creates, `new`) session `name` at `cols`×`rows` with
    /// `params` adjusted by `f`.
    pub fn attach(
        td: &TestDaemon,
        kind: ClientKind,
        name: &str,
        new: bool,
        cols: u16,
        rows: u16,
        f: impl FnOnce(&mut AttachParams),
    ) -> Self {
        Self::attach_via(LocalDialer::new(td), kind, name, new, cols, rows, f)
    }

    /// Creates session `name` whose first pane runs `launch`, attached at
    /// `cols`×`rows`.
    pub fn attach_launch(
        td: &TestDaemon,
        kind: ClientKind,
        name: &str,
        cols: u16,
        rows: u16,
        launch: Launch,
    ) -> Self {
        Self::attach_full(
            LocalDialer::new(td),
            kind,
            name,
            Some(launch),
            cols,
            rows,
            |_| {},
        )
    }

    /// [`Client::attach`] through `dialer`.
    pub fn attach_via(
        dialer: Arc<LocalDialer>,
        kind: ClientKind,
        name: &str,
        new: bool,
        cols: u16,
        rows: u16,
        f: impl FnOnce(&mut AttachParams),
    ) -> Self {
        let launch = new.then(Launch::default);
        Self::attach_full(dialer, kind, name, launch, cols, rows, f)
    }

    /// Attaches through `dialer`: a new session running `launch`, or the
    /// existing one when `launch` is `None`.
    pub fn attach_full(
        dialer: Arc<LocalDialer>,
        kind: ClientKind,
        name: &str,
        launch: Option<Launch>,
        cols: u16,
        rows: u16,
        f: impl FnOnce(&mut AttachParams),
    ) -> Self {
        let mut c = Connection::dial(dialer.clone(), HelloOptions::new(kind, "0.0.0"), timing())
            .expect("hello with the daemon");
        let transport = Arc::new(SeenTransport::default());
        c.set_transport_events(transport.clone());
        let mut params = attach_params(cols, rows);
        f(&mut params);
        let kind = if let Some(launch) = launch {
            AttachKind::New {
                name: Some(name.into()),
                launch,
                size: None,
            }
        } else {
            AttachKind::Existing(SessionTarget::Name(name.into()))
        };
        let link = c
            .attach(
                AttachRequest {
                    kind,
                    params,
                    detach_others: false,
                },
                Arc::new(NoWake),
            )
            .expect("attach");
        let mut me = Self {
            link,
            dialer,
            panes: BTreeMap::new(),
            view: None,
            size: None,
            outcomes: BTreeMap::new(),
            metas: BTreeMap::new(),
            clip_writes: Vec::new(),
            clip_reads: Vec::new(),
            other: Vec::new(),
            transport,
        };
        me.wait("the first layout", |c| c.view.is_some());
        me
    }

    /// Files every pending update.
    pub fn pump(&mut self) {
        for u in self.link.take_updates() {
            match u {
                SessionUpdate::Layout(v) => self.view = Some(v),
                SessionUpdate::PaneAdded { pane, handle } => {
                    self.panes.insert(pane, handle);
                }
                SessionUpdate::PaneGone { pane, reason } => {
                    self.panes.remove(&pane);
                    self.other.push(format!("gone {pane:?} {reason:?}"));
                }
                SessionUpdate::Size { cols, rows, .. } => self.size = Some((cols, rows)),
                SessionUpdate::IntentResult { id, outcome } => {
                    self.outcomes.insert(id.0, outcome);
                }
                SessionUpdate::Meta { pane, meta } => {
                    self.metas.insert(pane, meta);
                }
                SessionUpdate::ClipboardWrite { pane, kind, data } => {
                    self.clip_writes.push((pane, kind, data));
                }
                SessionUpdate::ClipboardRead { id, pane, kind } => {
                    self.clip_reads.push((id, pane, kind));
                }
                u => self.other.push(format!("{u:?}")),
            }
        }
    }

    /// Pumps until `f` holds; panics after [`T`].
    pub fn wait(&mut self, what: &str, f: impl Fn(&Self) -> bool) {
        let until = Instant::now() + T;
        loop {
            self.pump();
            if f(self) {
                return;
            }
            assert!(
                Instant::now() < until,
                "{what}: not within {T:?}; state {:?}; other updates {:#?}",
                self.link.info().state,
                self.other
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Sends `i` (this process's ids) and waits for its outcome.
    pub fn intent(&mut self, i: Intent) -> IntentOutcome {
        let IntentId(id) = self.link.send_intent(i);
        self.wait("an intent's outcome", |c| c.outcomes.contains_key(&id));
        let o = self.outcomes[&id].clone();
        if let IntentOutcome::Applied { rev } = o {
            self.wait("the intent's layout", |c| {
                c.view.as_ref().is_some_and(|v| v.rev >= rev)
            });
        }
        o
    }

    /// The layout (panics before the first).
    #[must_use]
    pub fn view(&self) -> &LayoutView {
        self.view.as_deref().expect("a layout")
    }

    /// This process's id of wire pane `w`.
    #[must_use]
    pub fn core_of(&self, w: PaneId) -> CorePaneId {
        self.view()
            .facts
            .iter()
            .find(|(_, f)| f.pane == w)
            .map(|(p, _)| *p)
            .unwrap_or_else(|| panic!("no pane {w:?} in the client's layout"))
    }

    /// The client's layout as a wire document.
    #[must_use]
    pub fn doc(&self) -> LayoutDoc {
        self.link.wire_doc(self.view())
    }

    /// Whether the link is connected.
    #[must_use]
    pub fn connected(&self) -> bool {
        matches!(self.link.info().state, ConnectionState::Connected { .. })
    }
}

/// The daemon's document of session `name`, read through an in-process
/// independent read-only attachment of `cols`×`rows` (so it changes neither
/// size, focus nor the session), then detached.
#[must_use]
pub fn daemon_doc(td: &TestDaemon, name: &str, cols: u16, rows: u16) -> LayoutDoc {
    let c = td.connect();
    let mut p = attach_params(cols, rows);
    p.role = Role::ReadOnly;
    p.view = ViewMode::Independent;
    p.subscribe = hermitty_session_proto::msg::Subscription::None;
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name(name.into()),
        params: p,
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    c.close();
    layout
}

/// The parts of two documents that must agree between a client and the
/// daemon (the header fields a client fills from other messages aside).
#[must_use]
pub fn body(mut d: LayoutDoc) -> LayoutDoc {
    d.rev = 0;
    d.daemon_now_ms = 0;
    d.session = hermitty_session_proto::ids::SessionId(0);
    d.name.clear();
    d.cols = 0;
    d.rows = 0;
    d.policy = hermitty_session_proto::intent::SizePolicy::default();
    d.panes.sort_by_key(|f| f.pane.0);
    d
}

/// The daemon's pane `w`: its full saved state.
#[must_use]
pub fn daemon_state(td: &TestDaemon, w: PaneId) -> hermitty_vt_core::snapshot::SavedState {
    let h = td.handle().panes().get(w).expect("the daemon's pane");
    h.snapshot(&FULL).0
}

/// Whether the daemon's pane `w` has no image waiting for its decode.
#[must_use]
pub fn daemon_images_settled(td: &TestDaemon, w: PaneId) -> bool {
    let h = td.handle().panes().get(w).expect("the daemon's pane");
    let p = h.pane();
    !p.lock().images().any(|i| i.state == ImageState::Pending)
}

/// Asks the client for all of `core`'s history, then waits until the
/// client's pane equals the daemon's exactly (spec 23.5 test 1).
pub fn assert_pane_equal(td: &TestDaemon, c: &mut Client, w: PaneId, what: &str) {
    let core = c.core_of(w);
    c.wait(&format!("{what}: pane {w:?} mirrored"), |c| {
        c.panes.contains_key(&core)
    });
    c.link.want_history(core, 0);
    let until = Instant::now() + T;
    let mut asked = Instant::now();
    loop {
        c.pump();
        let pane = &c.panes[&core];
        let settled = !pane.lock().images().any(|i| i.state == ImageState::Pending)
            && daemon_images_settled(td, w);
        let theirs = daemon_state(td, w);
        if settled && pane.lock().save_state(&FULL) == theirs {
            return;
        }
        if asked.elapsed() > Duration::from_millis(500) {
            // New output may have grown the history since: ask again.
            c.link.want_history(core, 0);
            asked = Instant::now();
        }
        if Instant::now() >= until {
            let mine = pane.lock().save_state(&FULL);
            let (a, b) = (format!("{mine:#?}"), format!("{theirs:#?}"));
            let first = a
                .lines()
                .zip(b.lines())
                .position(|(x, y)| x != y)
                .unwrap_or(0);
            let ctx = |s: &str| -> String {
                s.lines()
                    .skip(first.saturating_sub(10))
                    .take(30)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            panic!(
                "{what}: pane {w:?} differs from the daemon's at line {first}\n{}\nclient:\n{}\ndaemon:\n{}",
                differences(&mine, &theirs),
                ctx(&a),
                ctx(&b)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Which parts of two saved states differ (a failure's summary).
fn differences(
    a: &hermitty_vt_core::snapshot::SavedState,
    b: &hermitty_vt_core::snapshot::SavedState,
) -> String {
    let mut out = Vec::new();
    let mut f = |n: &str, x: String, y: String| {
        if x != y {
            out.push(n.to_owned());
        }
    };
    f("size", format!("{:?}", a.size), format!("{:?}", b.size));
    f(
        "primary",
        format!("{:?}", a.primary),
        format!("{:?}", b.primary),
    );
    f(
        "alternate",
        format!("{:?}", a.alternate),
        format!("{:?}", b.alternate),
    );
    f(
        "cursor",
        format!("{:?}", a.cursor),
        format!("{:?}", b.cursor),
    );
    f("modes", format!("{:?}", a.modes), format!("{:?}", b.modes));
    f(
        "hyperlinks",
        format!("{:?}", a.hyperlinks),
        format!("{:?}", b.hyperlinks),
    );
    f(
        "parser",
        format!("{:?}{:?}", a.parser_mode, a.parser_tail),
        format!("{:?}{:?}", b.parser_mode, b.parser_tail),
    );
    let imgs = |s: &hermitty_vt_core::snapshot::SavedState| {
        let i = &s.images;
        format!(
            "images {:?} placements {:?} upload {} tick {} seq {}",
            i.images
                .iter()
                .map(|m| format!("{:?}", (m.id, m.number)))
                .collect::<Vec<_>>(),
            i.placements
                .iter()
                .map(|v| v.iter().map(|p| (p.image, p.id, p.row)).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            i.upload.is_some(),
            i.tick,
            i.seq
        )
    };
    let (x, y) = (imgs(a), imgs(b));
    if x != y {
        out.push(format!("images:\n  client {x}\n  daemon {y}"));
    }
    format!("differing parts: {out:?}")
}

/// Coloured, wide-character and hyperlinked lines (a small corpus).
#[must_use]
pub fn corpus_lines(from: usize, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in from..from + n {
        out.extend_from_slice(
            format!(
                "\x1b[3{}mrow {i}\x1b[m \x1b[1;4mbold\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07 \u{65e5}\u{672c}\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
    out
}

/// A Kitty graphics transmit-and-display of a `w`×`h` RGBA image (id `id`).
#[must_use]
pub fn image(id: u32, w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..w * h {
        let v = (i as u8).wrapping_mul(seed).wrapping_add(seed);
        px.extend_from_slice(&[v, v.wrapping_add(80), v.wrapping_add(160), 255]);
    }
    let b64 = base64(&px);
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    for (k, c) in chunks.iter().enumerate() {
        let more = u8::from(k + 1 < chunks.len());
        if k == 0 {
            out.extend_from_slice(
                format!("\x1b_Ga=T,f=32,s={w},v={h},i={id},q=2,m={more};").as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            if k <= c.len() {
                s.push(A[((n >> (18 - 6 * k)) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// A tiny deterministic generator (no external crate in the tests).
pub struct Rng(pub u64);

impl Rng {
    /// The next value.
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// A value below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}
