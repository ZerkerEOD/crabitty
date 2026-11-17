//! Client slots: roles, views, resume tokens and the resume grace (spec 5.5, 6.10, 7.3).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! Also the actor's side of the seam with the connection threads
//! (WP-STREAM): [`ConnPort`] is how the actor sends to a connection and
//! tells its scheduler which panes to stream ([`StreamCmd`]); [`ConnInfo`]
//! is what a connection registers after its hello ([`negotiate`] builds the
//! `ServerHello`). These types are proposed to become part of `msg.rs`
//! (see the package report); until then they live here.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_session_proto::features;
use hermitty_session_proto::ids::{ClientId, PaneId, ResumeToken, SessionId, TabId};
use hermitty_session_proto::msg::{
    Area, ClientKind, ControlMsg, GoneReason, LimitSummary, Message, Presence, RefuseReason,
    ResumePane, Role, SubscribeMode, Subscription, ViewMode,
};
use hermitty_session_transport::PeerInfo;

use crate::panes::PaneHandle;

/// How long a dropped client's slot is kept for a resume (spec 6.10).
pub const RESUME_GRACE: Duration = Duration::from_secs(120);

/// Intents per second per client (spec 5.6, 6.13).
pub const INTENTS_PER_SEC: u32 = 50;

/// What the actor tells a connection's scheduler about streams (WP-STREAM
/// carries them out: snapshots, records, credits, resume decisions).
#[derive(Clone, Debug)]
pub enum StreamCmd {
    /// Stream this pane to the connection: a snapshot (or, when `resume`
    /// is given and ADR 0115's conditions hold, records from its
    /// `applied_seq`), then records.
    Start {
        /// The pane.
        pane: PaneHandle,
        /// Byte or screen mode as asked.
        mode: SubscribeMode,
        /// What the client holds of it after a dropped transport.
        resume: Option<ResumePane>,
    },
    /// Stop streaming this pane; the scheduler sends `PaneGone` with the
    /// reason (after anything already queued for it).
    Stop {
        /// The pane.
        pane: PaneId,
        /// Why.
        reason: GoneReason,
    },
}

/// The actor's handle on one connection (implemented by the connection
/// threads). Never blocks the actor: messages are queued.
pub trait ConnPort: Send + Sync {
    /// Queues a message (any lane) for the connection; `false` when the
    /// connection is gone.
    fn send(&self, m: Message) -> bool;
    /// A stream instruction for the scheduler.
    fn stream(&self, c: StreamCmd);
    /// Flushes what is queued (best effort, bounded) and closes.
    fn close(&self);
}

/// What a connection registers with the actor after its hello.
#[derive(Clone)]
pub struct ConnInfo {
    /// Where to send.
    pub port: Arc<dyn ConnPort>,
    /// Client kind from the hello.
    pub kind: ClientKind,
    /// Negotiated features.
    pub features: u64,
    /// The client engine's conformance revision.
    pub conformance_rev: u32,
    /// The saved-state version snapshots use.
    pub saved_state_version: u32,
    /// The peer (after the bridge preamble, if any).
    pub peer: PeerInfo,
}

impl std::fmt::Debug for ConnInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnInfo")
            .field("kind", &self.kind)
            .field("features", &self.features)
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

/// What the daemon says about itself in `ServerHello`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    /// Random per daemon life (spec 3.4).
    pub epoch: u64,
    /// The daemon's application version.
    pub app_version: String,
    /// Host label (at most 255 B).
    pub host_label: String,
    /// The identity key's id, when it has one (spec 18.4).
    pub key_id: Option<[u8; 16]>,
    /// The configured limits.
    pub limits: LimitSummary,
}

/// The result of a good hello.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Negotiated {
    /// The `ServerHello` to send.
    pub reply: ControlMsg,
    /// Client kind.
    pub kind: ClientKind,
    /// Features both sides use.
    pub features: u64,
    /// `max_frame` both sides use.
    pub max_frame: u32,
    /// The client's conformance revision.
    pub conformance_rev: u32,
    /// The saved-state version snapshots use.
    pub saved_state_version: u32,
}

/// Why a hello was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelloError {
    /// Not a hello, or a wrong magic: close without answering (spec 6.3).
    Close,
    /// Answer this `Refused` and close.
    Refuse(Box<ControlMsg>),
}

/// The saved-state versions this daemon can produce, preferred first
/// (vt-core down-converts 6 → 5 → 4, spec 4.4).
pub const SAVED_STATE_VERSIONS: [u32; 3] = [
    hermitty_vt_core::snapshot::SAVED_STATE_VERSION,
    hermitty_vt_core::snapshot::SAVED_STATE_VERSION_NO_CHARGES,
    hermitty_vt_core::snapshot::SAVED_STATE_VERSION_NO_IMAGES,
];

/// Answers a `ClientHello` (spec 6.3): the major version must be spoken
/// by both; the saved-state version is the newest the client restores
/// that this daemon writes; features are the intersection; `max_frame` the
/// minimum (clamped to 64 KiB to 1 MiB).
pub fn negotiate(
    hello: &ControlMsg,
    d: &DaemonInfo,
    peer: &PeerInfo,
) -> Result<Negotiated, HelloError> {
    let ControlMsg::ClientHello {
        magic,
        versions,
        client_kind,
        features: theirs,
        conformance_rev,
        saved_state_versions,
        max_frame,
        ..
    } = hello
    else {
        return Err(HelloError::Close);
    };
    if *magic != hermitty_brand::SESSION_PROTO_MAGIC {
        return Err(HelloError::Close);
    }
    let ours = hermitty_session_proto::PROTO_VERSION.0;
    let refuse = |reason, message: String| {
        HelloError::Refuse(Box::new(ControlMsg::Refused {
            reason,
            daemon_versions: [ours, ours],
            message,
        }))
    };
    if !(versions[0] <= ours && ours <= versions[1]) {
        return Err(refuse(
            RefuseReason::Version,
            format!(
                "this daemon speaks protocol version {ours}, the client {}..={}: attach with a matching client",
                versions[0], versions[1]
            ),
        ));
    }
    let Some(ssv) = SAVED_STATE_VERSIONS
        .iter()
        .copied()
        .find(|v| saved_state_versions.contains(v))
    else {
        return Err(refuse(
            RefuseReason::SavedState,
            "this daemon cannot write a screen state the client reads: update the client".into(),
        ));
    };
    let features = theirs & features::OFFERED;
    let max_frame = (*max_frame).clamp(
        hermitty_session_proto::MIN_MAX_FRAME,
        hermitty_session_proto::MAX_MAX_FRAME,
    );
    let reply = ControlMsg::ServerHello {
        version: ours,
        app_version: d.app_version.clone(),
        daemon_epoch: d.epoch,
        host_label: d.host_label.clone(),
        daemon_key_id: d.key_id,
        conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
        saved_state_version: ssv,
        features,
        max_frame,
        admin: peer.admin,
        role_ceiling: peer.role_ceiling,
        limits: d.limits,
    };
    Ok(Negotiated {
        reply,
        kind: *client_kind,
        features,
        max_frame,
        conformance_rev: *conformance_rev,
        saved_state_version: ssv,
    })
}

/// A fixed-window rate limiter (per second).
#[derive(Clone, Copy, Debug)]
pub struct RateLimiter {
    start: Option<Instant>,
    count: u32,
    max: u32,
}

impl RateLimiter {
    /// At most `max` per second.
    #[must_use]
    pub fn new(max: u32) -> Self {
        Self {
            start: None,
            count: 0,
            max,
        }
    }

    /// Whether one more is allowed at `now` (and counts it if so).
    pub fn allow(&mut self, now: Instant) -> bool {
        match self.start {
            Some(s) if now.duration_since(s) < Duration::from_secs(1) => {}
            _ => {
                self.start = Some(now);
                self.count = 0;
            }
        }
        if self.count >= self.max {
            return false;
        }
        self.count += 1;
        true
    }
}

/// One attached client (spec 5.5, 6.10, 7.3).
#[derive(Debug)]
pub struct ClientSlot {
    /// Id (daemon-assigned; kept across a resume).
    pub id: ClientId,
    /// The connection, `None` while within the resume grace.
    pub conn: Option<crate::msg::ConnId>,
    /// Session.
    pub session: SessionId,
    /// Role (the peer's ceiling applied).
    pub role: Role,
    /// Follow or independent (read-only clients navigate independently,
    /// but start by following, spec 5.5).
    pub view: ViewMode,
    /// Available area in cells.
    pub area: Area,
    /// Cell size in pixels.
    pub cell_px: (u16, u16),
    /// Presence (spec 12.4).
    pub presence: Presence,
    /// Ordering of the last input or focus gain (larger is more recent).
    pub last_active: u64,
    /// Names the slot across reconnects.
    pub resume_token: ResumeToken,
    /// An independent client's own tab and focus.
    pub independent: Option<(TabId, PaneId)>,
    /// What is streamed.
    pub subscription: Subscription,
    /// Panes being streamed now.
    pub streaming: BTreeSet<PaneId>,
    /// Intent rate.
    pub intents: RateLimiter,
    /// When the transport dropped (resume grace).
    pub dropped_at: Option<Instant>,
}

impl ClientSlot {
    /// A read-write client.
    #[must_use]
    pub fn read_write(&self) -> bool {
        self.role == Role::ReadWrite
    }

    /// Follows the session's view.
    #[must_use]
    pub fn following(&self) -> bool {
        self.view == ViewMode::Follow
    }

    /// Has a live connection (counts for sizing, spec 6.10).
    #[must_use]
    pub fn connected(&self) -> bool {
        self.conn.is_some()
    }
}

/// The role an attachment gets: what it asked for, lowered to the peer's
/// ceiling (spec 7.3).
#[must_use]
pub fn effective_role(asked: Role, ceiling: Role) -> Role {
    if asked == Role::ReadOnly || ceiling == Role::ReadOnly {
        Role::ReadOnly
    } else {
        Role::ReadWrite
    }
}

/// A sane area (1 to 4096 in each direction; 0 becomes 1).
#[must_use]
pub fn clamp_area(a: Area) -> Area {
    Area {
        cols: a.cols.clamp(1, 4096),
        rows: a.rows.clamp(1, 4096),
    }
}

/// TEMPORARY SHIM (WP-DAEMON, until WP-STREAM's `conn` module lands; the
/// integration owner replaces `ShimConnServer` with it in
/// `actor::run_daemon` and `testing`). A minimal connection server so the
/// daemon and `TestDaemon` work over a real socket now: the bridge
/// preamble, the hello with its 5 s deadline, control messages to the
/// actor, input routed past the actor (read-only refused at the reader),
/// replies written in order. It streams no pane output (`StreamCmd::Start`
/// is ignored; `Stop` sends `PaneGone`), has no keepalive and no credits.
pub mod shim {
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Sender, channel};
    use std::time::Duration;

    use hermitty_session_proto::msg::{ControlMsg, InputMsg, Message, StreamMsg};
    use hermitty_session_proto::{Decoder, Encoder, Limits, features};
    use hermitty_session_transport::{Transport, preamble};

    use super::{ConnInfo, ConnPort, HelloError, StreamCmd, negotiate};
    use crate::actor::{ActorHandle, ConnServer};
    use crate::msg::{ActorMsg, CloseReason, ConnId};

    /// The hello deadline (spec 6.3).
    pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

    enum Out {
        Msg(Box<Message>),
        Close,
    }

    struct Port {
        tx: Mutex<Sender<Out>>,
        closed: AtomicBool,
    }

    impl ConnPort for Port {
        fn send(&self, m: Message) -> bool {
            !self.closed.load(Ordering::Acquire)
                && crate::actor::lock(&self.tx)
                    .send(Out::Msg(Box::new(m)))
                    .is_ok()
        }
        fn stream(&self, c: StreamCmd) {
            if let StreamCmd::Stop { pane, reason } = c {
                self.send(Message::Stream(StreamMsg::PaneGone { pane, reason }));
            }
        }
        fn close(&self) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                let _ = crate::actor::lock(&self.tx).send(Out::Close);
            }
        }
    }

    /// The shim's connection server.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct ShimConnServer;

    impl ConnServer for ShimConnServer {
        fn serve(&self, conn: ConnId, t: Box<dyn Transport>, h: ActorHandle) {
            let _ = std::thread::Builder::new()
                .name("sessiond-conn".into())
                .spawn(move || run(conn, t, &h));
        }
    }

    fn read_exact_or_eof(t: &mut dyn Transport, buf: &mut [u8]) -> bool {
        t.read_exact(buf).is_ok()
    }

    fn run(conn: ConnId, mut t: Box<dyn Transport>, h: &ActorHandle) {
        let stop = t.shutdown_handle();
        let hello_done = Arc::new(AtomicBool::new(false));
        {
            let stop = stop.clone();
            let done = Arc::clone(&hello_done);
            let _ = std::thread::Builder::new()
                .name("sessiond-hello".into())
                .spawn(move || {
                    std::thread::sleep(HELLO_TIMEOUT);
                    if !done.load(Ordering::Acquire) {
                        stop.shutdown();
                    }
                });
        }
        let mut peer = t.peer().clone();
        let mut first = [0u8; 8];
        if !read_exact_or_eof(&mut *t, &mut first) {
            stop.shutdown();
            return;
        }
        let mut dec = Decoder::new(Limits::default());
        if preamble::is_preamble_magic(&first) {
            let mut b = [0u8; preamble::PREAMBLE_LEN];
            b[..8].copy_from_slice(&first);
            if !read_exact_or_eof(&mut *t, &mut b[8..]) {
                stop.shutdown();
                return;
            }
            let Some(p) = preamble::parse(&b) else {
                stop.shutdown();
                return;
            };
            peer = peer.via_bridge(&p);
        } else if dec.push(&first).is_err() {
            stop.shutdown();
            return;
        }
        let mut buf = vec![0u8; 64 << 10];
        let hello = loop {
            match dec.next() {
                Ok(Some(m)) => break m,
                Ok(None) => {}
                Err(_) => {
                    stop.shutdown();
                    return;
                }
            }
            match t.read(&mut buf) {
                Ok(0) | Err(_) => {
                    stop.shutdown();
                    return;
                }
                Ok(n) => {
                    if dec.push(&buf[..n]).is_err() {
                        stop.shutdown();
                        return;
                    }
                }
            }
        };
        let Message::Control(hello) = hello else {
            stop.shutdown();
            return;
        };
        let Ok(mut writer) = t.split_writer() else {
            stop.shutdown();
            return;
        };
        let n = match negotiate(&hello, h.info(), &peer) {
            Ok(n) => n,
            Err(HelloError::Refuse(m)) => {
                let mut out = Vec::new();
                if Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
                    .encode(&Message::Control(*m), &mut out)
                    .is_ok()
                {
                    let _ = writer.write_all(&out);
                    let _ = writer.flush();
                }
                stop.shutdown();
                return;
            }
            Err(HelloError::Close) => {
                stop.shutdown();
                return;
            }
        };
        if h.stopping() {
            let mut out = Vec::new();
            let refused = ControlMsg::Refused {
                reason: hermitty_session_proto::msg::RefuseReason::ShuttingDown,
                daemon_versions: [1, 1],
                message: "the daemon is stopping".into(),
            };
            if Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
                .encode(&Message::Control(refused), &mut out)
                .is_ok()
            {
                let _ = writer.write_all(&out);
            }
            stop.shutdown();
            return;
        }
        hello_done.store(true, Ordering::Release);
        dec.set_features(n.features);
        dec.set_max_frame(n.max_frame);
        let (tx, rx) = channel::<Out>();
        let port = Arc::new(Port {
            tx: Mutex::new(tx),
            closed: AtomicBool::new(false),
        });
        port.send(Message::Control(n.reply.clone()));
        {
            let stop = stop.clone();
            let zstd = n.features & features::ZSTD != 0;
            let max_frame = n.max_frame;
            let _ = std::thread::Builder::new()
                .name("sessiond-write".into())
                .spawn(move || {
                    let mut enc = Encoder::new(max_frame, zstd);
                    let mut out = Vec::new();
                    while let Ok(o) = rx.recv() {
                        match o {
                            Out::Msg(m) => {
                                out.clear();
                                if enc.encode(&m, &mut out).is_ok()
                                    && (writer.write_all(&out).is_err() || writer.flush().is_err())
                                {
                                    break;
                                }
                            }
                            Out::Close => break,
                        }
                    }
                    stop.shutdown();
                });
        }
        h.register(
            conn,
            ConnInfo {
                port: port.clone(),
                kind: n.kind,
                features: n.features,
                conformance_rev: n.conformance_rev,
                saved_state_version: n.saved_state_version,
                peer,
            },
        );
        let reason = loop {
            loop {
                match dec.next() {
                    Ok(Some(Message::Control(c))) => {
                        if !h.post(ActorMsg::Control(conn, c)) {
                            stop.shutdown();
                            return;
                        }
                    }
                    Ok(Some(Message::Input(InputMsg::Input { pane, bytes, .. }))) => {
                        // Read-only and foreign panes are refused here, at
                        // the reader (spec 3.3, 7.3).
                        if let Ok(p) = h.input_target(conn, pane) {
                            h.note_input(conn);
                            p.write(bytes);
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        port.close();
                        let _ = h.post(ActorMsg::ConnClosed(
                            conn,
                            CloseReason::Protocol(e.to_string()),
                        ));
                        return;
                    }
                }
            }
            match t.read(&mut buf) {
                Ok(0) => break CloseReason::Eof,
                Err(e) => break CloseReason::Io(e.to_string()),
                Ok(k) => {
                    if let Err(e) = dec.push(&buf[..k]) {
                        break CloseReason::Protocol(e.to_string());
                    }
                }
            }
        };
        port.close();
        let _ = h.post(ActorMsg::ConnClosed(conn, reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_session_transport::PeerKind;

    fn peer() -> PeerInfo {
        PeerInfo {
            kind: PeerKind::Local,
            admin: true,
            pid: Some(1),
            uid: Some(1000),
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
        }
    }

    fn info() -> DaemonInfo {
        DaemonInfo {
            epoch: 77,
            app_version: "0.0.0".into(),
            host_label: "h".into(),
            key_id: None,
            limits: LimitSummary::default(),
        }
    }

    fn hello(versions: [u16; 2], ssv: Vec<u32>, max_frame: u32) -> ControlMsg {
        ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions,
            app_version: "0.0.0".into(),
            client_kind: ClientKind::Test,
            features: u64::MAX,
            conformance_rev: 1,
            saved_state_versions: ssv,
            max_frame,
            resume: false,
        }
    }

    #[test]
    fn hello_negotiation() {
        let n = negotiate(&hello([1, 3], vec![4, 5], 1 << 30), &info(), &peer()).unwrap();
        assert_eq!(n.saved_state_version, 5);
        assert_eq!(n.features, features::OFFERED);
        assert_eq!(n.max_frame, hermitty_session_proto::MAX_MAX_FRAME);
        assert_eq!(n.kind, ClientKind::Test);
        let ControlMsg::ServerHello {
            version,
            daemon_epoch,
            admin,
            ..
        } = n.reply
        else {
            panic!()
        };
        assert_eq!((version, daemon_epoch, admin), (1, 77, true));
        let n = negotiate(&hello([1, 1], vec![6], 1), &info(), &peer()).unwrap();
        assert_eq!(n.max_frame, hermitty_session_proto::MIN_MAX_FRAME);
        assert_eq!(n.saved_state_version, 6);
        // No common major version, no readable state, not a hello, bad magic.
        assert!(matches!(
            negotiate(&hello([2, 3], vec![6], 1 << 16), &info(), &peer()),
            Err(HelloError::Refuse(m)) if matches!(*m, ControlMsg::Refused {
                reason: RefuseReason::Version,
                ..
            })
        ));
        assert!(matches!(
            negotiate(&hello([1, 1], vec![3, 7], 1 << 16), &info(), &peer()),
            Err(HelloError::Refuse(m)) if matches!(*m, ControlMsg::Refused {
                reason: RefuseReason::SavedState,
                ..
            })
        ));
        assert_eq!(
            negotiate(&ControlMsg::Done, &info(), &peer()),
            Err(HelloError::Close)
        );
        let mut h = hello([1, 1], vec![6], 1 << 16);
        if let ControlMsg::ClientHello { magic, .. } = &mut h {
            magic[0] ^= 1;
        }
        assert_eq!(negotiate(&h, &info(), &peer()), Err(HelloError::Close));
    }

    #[test]
    fn rate_limiter_allows_fifty_a_second() {
        let t0 = Instant::now();
        let mut r = RateLimiter::new(INTENTS_PER_SEC);
        for _ in 0..50 {
            assert!(r.allow(t0));
        }
        assert!(!r.allow(t0 + Duration::from_millis(999)));
        assert!(r.allow(t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn roles_respect_the_ceiling() {
        assert_eq!(
            effective_role(Role::ReadWrite, Role::ReadWrite),
            Role::ReadWrite
        );
        assert_eq!(
            effective_role(Role::ReadWrite, Role::ReadOnly),
            Role::ReadOnly
        );
        assert_eq!(
            effective_role(Role::ReadOnly, Role::ReadWrite),
            Role::ReadOnly
        );
        assert_eq!(
            clamp_area(Area {
                cols: 0,
                rows: 9999
            }),
            Area {
                cols: 1,
                rows: 4096
            }
        );
    }
}
