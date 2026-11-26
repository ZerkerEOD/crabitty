//! Test doubles and client helpers for the listener's tests and the exit
//! test `exit6_unpaired_limits` (supporter-services spec 23.3, 23.5): a
//! fake device registry ([`FakeDevices`], standing in for WP-DEVICES'
//! service behind `DevicesPort`), a recording [`ConnSink`]
//! ([`FakeSink`]), a TLS client ([`tls_client`]) and attach-protocol frame
//! helpers. Nothing here listens or dials beyond what a test asks for.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner, PublicKey};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, ErrorAbout, ErrorCode, Platform,
};
use crabitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message, features,
};
use crabitty_session_tls::{ConnPolicy, Duplex, PinnedKeys, TlsError, TlsTransport};
use crabitty_session_transport::{PeerInfo, PeerKind, Role, Transport};

use super::ConnSink;
use crate::conn::ServerInfo;
use crate::msg::{ConnId, DevicesPort, ExporterSource, KeyId};

/// A connection the [`FakeSink`] was handed.
pub struct Served {
    /// Its id.
    pub conn: ConnId,
    /// The transport.
    pub t: Box<dyn Transport>,
    /// Its exporter.
    pub exporter: Arc<dyn ExporterSource>,
}

impl std::fmt::Debug for Served {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Served")
            .field("conn", &self.conn)
            .field("peer", self.t.peer())
            .finish_non_exhaustive()
    }
}

/// A [`ConnSink`] that passes every connection to the test.
#[derive(Debug)]
pub struct FakeSink {
    next: AtomicU64,
    tx: Mutex<Sender<Served>>,
}

impl FakeSink {
    /// The sink and where its connections arrive.
    #[must_use]
    pub fn new() -> (Arc<Self>, Receiver<Served>) {
        let (tx, rx) = channel();
        (
            Arc::new(Self {
                next: AtomicU64::new(1),
                tx: Mutex::new(tx),
            }),
            rx,
        )
    }
}

impl ConnSink for FakeSink {
    fn next_id(&self) -> ConnId {
        ConnId(self.next.fetch_add(1, Ordering::Relaxed))
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo::new(
            7,
            "test-host".into(),
            crate::limits::DaemonLimits::default().summary(),
        )
    }

    fn stopping(&self) -> bool {
        false
    }

    fn serve(&self, conn: ConnId, t: Box<dyn Transport>, exporter: Arc<dyn ExporterSource>) {
        let _ = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(Served { conn, t, exporter });
    }
}

/// What a [`FakeDevices`] saw of one `PairRequest`.
#[derive(Clone, Debug)]
pub struct PairSeen {
    /// The peer the request came from.
    pub peer: PeerInfo,
    /// The key its handshake proved.
    pub key: PublicKey,
    /// The `pair v1` exporter of the connection.
    pub exporter: Option<[u8; 32]>,
}

/// A device registry: keys added by the test, and `PairRequest`s that
/// register the requesting key (when `accept`) as read-write.
#[derive(Debug, Default)]
pub struct FakeDevices {
    known: Mutex<HashMap<KeyId, (Role, bool)>>,
    /// The names devices were paired under.
    names: Mutex<HashMap<KeyId, String>>,
    /// Requests seen.
    pub seen: Mutex<Vec<PairSeen>>,
    /// Whether a `PairRequest` succeeds.
    pub accept: std::sync::atomic::AtomicBool,
}

impl FakeDevices {
    /// A registry whose `PairRequest`s succeed.
    #[must_use]
    pub fn accepting() -> Arc<Self> {
        let d = Self::default();
        d.accept.store(true, Ordering::SeqCst);
        Arc::new(d)
    }

    /// Registers `key`.
    pub fn add(&self, key: &PublicKey, role: Role, admin: bool) {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.key_id(), (role, admin));
    }

    /// Gives the device `id` the name it was paired under.
    pub fn name(&self, id: KeyId, name: &str) {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, name.to_owned());
    }

    /// Removes `key` (a revocation: the registry no longer knows it).
    pub fn remove(&self, key: &PublicKey) {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key.key_id());
    }

    /// The requests seen so far.
    #[must_use]
    pub fn seen(&self) -> Vec<PairSeen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DevicesPort for FakeDevices {
    fn lookup(&self, key: &PublicKey) -> Option<(Role, bool)> {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key.key_id())
            .copied()
    }

    fn answer(
        &self,
        _peer: &PeerInfo,
        _conn: ConnId,
        _c: ControlMsg,
        _tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg {
        ControlMsg::Error {
            code: ErrorCode::Unsupported,
            message: "fake registry".into(),
            about: ErrorAbout::Request,
        }
    }

    fn on_revoke(&self, f: Box<dyn Fn(KeyId) + Send + Sync>) {
        drop(f);
    }

    fn pair(
        &self,
        key: &PublicKey,
        peer: &PeerInfo,
        c: ControlMsg,
        tls: &dyn ExporterSource,
    ) -> (ControlMsg, Option<PeerInfo>) {
        let refused = ControlMsg::Error {
            code: ErrorCode::Forbidden,
            message: "wrong proof".into(),
            about: ErrorAbout::Request,
        };
        let ControlMsg::PairRequest { .. } = c else {
            return (refused, None);
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(PairSeen {
                peer: peer.clone(),
                key: key.clone(),
                exporter: tls.exporter("pair v1", None),
            });
        if !self.accept.load(Ordering::SeqCst) {
            return (refused, None);
        }
        self.add(key, Role::ReadWrite, false);
        let mut paired = peer.clone();
        paired.role_ceiling = Role::ReadWrite;
        paired.admin = false;
        (
            ControlMsg::Paired {
                role: DeviceRole::ReadWrite,
                daemon_name: "test-host".into(),
                notify_epoch: 1,
                ticket: None,
            },
            Some(paired),
        )
    }

    fn refused(&self) -> Option<String> {
        None
    }

    fn registered(&self, id: &KeyId) -> bool {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(id)
    }

    fn device_name(&self, id: &KeyId) -> Option<String> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn denied_tickets(&self) -> Vec<([u8; 16], u64)> {
        Vec::new()
    }

    fn daemon_rotation(&self) -> Option<ControlMsg> {
        None
    }

    fn set_push(
        &self,
        _id: &KeyId,
        _push: Option<crabitty_pairing::PushEntry>,
    ) -> Result<(), String> {
        Err("fake registry".into())
    }

    fn set_notify_epoch(&self, _id: &KeyId, _epoch: u32) -> Result<(), String> {
        Err("fake registry".into())
    }

    fn rotate_daemon(&self, _step: crabitty_session_proto::msg::RotationStep) -> ControlMsg {
        ControlMsg::Error {
            code: ErrorCode::Unsupported,
            message: "fake registry".into(),
            about: ErrorAbout::Request,
        }
    }
}

/// A fresh identity.
///
/// # Panics
/// When key generation fails.
#[must_use]
pub fn identity() -> Arc<Identity> {
    Arc::new(Identity::generate().expect("key generation"))
}

/// A TLS client connection to `addr` with `device`'s key, pinning
/// `daemon`, full duplex.
pub fn tls_client(
    addr: SocketAddr,
    device: Arc<Identity>,
    daemon: PublicKey,
) -> Result<TlsTransport, TlsError> {
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    let cfg = crabitty_session_tls::client_config(device, PinnedKeys::One(daemon))?;
    TlsTransport::connect_with(
        Duplex::tcp(sock)?,
        cfg,
        PeerKind::Tls,
        Instant::now() + Duration::from_secs(10),
        ConnPolicy::default(),
    )
}

/// A `ClientHello` offering every feature.
#[must_use]
pub fn client_hello(kind: ClientKind) -> ControlMsg {
    ControlMsg::ClientHello {
        magic: crabitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "test".into(),
        client_kind: kind,
        features: features::OFFERED,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
        max_frame: DEFAULT_MAX_FRAME,
        resume: false,
    }
}

/// A `PairRequest` with a made-up proof.
#[must_use]
pub fn pair_request() -> ControlMsg {
    ControlMsg::PairRequest {
        inv_id: [1; 16],
        name: "phone".into(),
        platform: Platform::Android,
        install_id: [2; 16],
        proof: [3; 32],
    }
}

/// Encodes one control message as a frame.
///
/// # Panics
/// When it does not encode.
#[must_use]
pub fn frame(m: ControlMsg) -> Vec<u8> {
    let mut out = Vec::new();
    Encoder::new(DEFAULT_MAX_FRAME, false)
        .encode(&Message::Control(m), &mut out)
        .expect("encodes");
    out
}

/// Reads one whole frame (header and body); `None` at end of file or on
/// an error.
pub fn read_frame(t: &mut dyn Read) -> Option<Vec<u8>> {
    let mut head = [0u8; FRAME_HEADER_LEN];
    t.read_exact(&mut head).ok()?;
    let h = FrameHeader::parse(&head)?;
    let mut f = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
    f[..FRAME_HEADER_LEN].copy_from_slice(&head);
    t.read_exact(&mut f[FRAME_HEADER_LEN..]).ok()?;
    Some(f)
}

/// Reads and decodes one control message with every feature on.
pub fn read_control(t: &mut dyn Read) -> Option<ControlMsg> {
    let f = read_frame(t)?;
    let mut d = Decoder::new(Limits::default());
    d.set_features(features::OFFERED);
    d.push(&f).ok()?;
    match d.next() {
        Ok(Some(Message::Control(m))) => Some(m),
        _ => None,
    }
}

/// Writes `bytes` and flushes.
///
/// # Errors
/// When the connection is closed.
pub fn send(t: &mut dyn Write, bytes: &[u8]) -> std::io::Result<()> {
    t.write_all(bytes)?;
    t.flush()
}

/// Whether the peer closed `t` within `within` (end of file or an error
/// on read; any data read first is skipped). Reads on a thread of its
/// own, so a peer that never closes fails the check instead of hanging
/// the test (the thread and `t` are then left behind).
pub fn closed_within<R: Read + Send + 'static>(mut t: R, within: Duration) -> bool {
    let (tx, rx) = channel();
    let _ = std::thread::Builder::new()
        .name("test-closed-within".into())
        .spawn(move || {
            let mut b = [0u8; 4096];
            loop {
                match t.read(&mut b) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(());
                        return;
                    }
                    Ok(_) => {}
                }
            }
        });
    rx.recv_timeout(within).is_ok()
}

/// Waits until `f` holds, at most `within`.
pub fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + within;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Shuts a connection down if the test has not finished with it in time,
/// so a read that would wait for ever ends; dropping it disarms.
pub struct Deadline(Option<Sender<()>>);

impl Deadline {
    /// Shuts `h` down after `after` unless dropped first.
    #[must_use]
    pub fn arm(h: crabitty_session_transport::ShutdownHandle, after: Duration) -> Self {
        let (tx, rx) = channel::<()>();
        let _ = std::thread::Builder::new()
            .name("test-deadline".into())
            .spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(after) {
                    h.shutdown();
                }
            });
        Self(Some(tx))
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// The public key of a signer.
#[must_use]
pub fn public_of(k: &dyn KeySigner) -> PublicKey {
    k.public()
}
