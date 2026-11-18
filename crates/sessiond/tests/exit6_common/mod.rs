//! Shared by the Phase 6 exit tests 4 and 5 (supporter-services 23.5,
//! first runs at J2): a real daemon (`TestDaemon` with its own services:
//! the device registry with `devices.json`, the identity loader, the TLS
//! listener on loopback) and a scripted device that speaks the attach
//! protocol over a real TLS connection.

#![allow(dead_code)] // each test file uses part of it

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, KeySigner, PublicKey};
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, InviteVia, Platform, Role, SessionTarget,
};
use hermitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message, features,
};
use hermitty_session_tls::{ConnPolicy, Duplex, PinnedKeys, TlsError, TlsTransport};
use hermitty_session_transport::{PeerKind, ShutdownHandle, Transport as _};
use hermitty_sessiond::listen::{NetLimits, Rate};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, attach_params};

pub const T: Duration = Duration::from_secs(10);

/// Limits for a test that pairs many times a minute from loopback (the
/// spec's own limits are exit test 12's subject).
pub fn relaxed() -> NetLimits {
    NetLimits {
        per_addr_handshakes: Rate {
            per_minute: 600,
            burst: 200,
        },
        per_addr_unpaired: Rate {
            per_minute: 600,
            burst: 200,
        },
        ..NetLimits::default()
    }
}

/// A daemon with its real registry and a loopback TLS listener.
pub fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        ..TestOptions::default()
    })
    .expect("test daemon")
}

/// An invitation as the admin got it.
pub struct Inv {
    pub inv_id: [u8; 16],
    pub secret: [u8; 32],
    pub uri: String,
    pub endpoints: Vec<String>,
}

/// `InviteCreate` from an admin connection.
pub fn invite(admin: &TestConn, role: DeviceRole) -> Inv {
    admin.send(ControlMsg::InviteCreate {
        role,
        ttl_s: 120,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    });
    match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation {
            inv_id,
            secret,
            uri,
            endpoints,
            ..
        } => Inv {
            inv_id,
            secret,
            uri,
            endpoints,
        },
        m => panic!("{m:?}"),
    }
}

/// A device's TLS connection with an attach-protocol reader on a thread.
pub struct Net {
    pub tls_exporter: hermitty_session_tls::ExporterHandle,
    pub peer_key: PublicKey,
    w: Box<dyn Write + Send>,
    enc: Encoder,
    rx: Receiver<Message>,
    stop: ShutdownHandle,
    input_seq: u32,
}

impl Drop for Net {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

/// Connects to `addr` as `dev`, verifying the daemon by `pin`.
pub fn connect(addr: SocketAddr, dev: &Arc<Identity>, pin: PinnedKeys) -> Result<Net, TlsError> {
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    let cfg = hermitty_session_tls::client_config(dev.clone() as Arc<dyn KeySigner>, pin)?;
    let mut t = TlsTransport::connect_with(
        Duplex::tcp(sock)?,
        cfg,
        PeerKind::Tls,
        Instant::now() + T,
        ConnPolicy::default(),
    )?;
    let w = t.split_writer()?;
    let stop = t.shutdown_handle();
    let tls_exporter = t.exporter_handle();
    let peer_key = t.peer_key();
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("exit6-reader".into())
        .spawn(move || {
            let mut dec = Decoder::new(Limits::default());
            dec.set_max_frame(hermitty_session_proto::MAX_MAX_FRAME);
            loop {
                let mut head = [0u8; FRAME_HEADER_LEN];
                if t.read_exact(&mut head).is_err() {
                    return;
                }
                let Some(h) = FrameHeader::parse(&head) else {
                    return;
                };
                let mut f = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
                f[..FRAME_HEADER_LEN].copy_from_slice(&head);
                if t.read_exact(&mut f[FRAME_HEADER_LEN..]).is_err() || dec.push(&f).is_err() {
                    return;
                }
                while let Ok(Some(m)) = dec.next() {
                    if let Message::Control(ControlMsg::ServerHello { features, .. }) = &m {
                        dec.set_features(*features);
                    }
                    if tx.send(m).is_err() {
                        return;
                    }
                }
            }
        })
        .expect("reader thread");
    Ok(Net {
        tls_exporter,
        peer_key,
        w,
        enc: Encoder::new(DEFAULT_MAX_FRAME, false),
        rx,
        stop,
        input_seq: 0,
    })
}

impl Net {
    pub fn send(&mut self, m: Message) {
        let mut out = Vec::new();
        self.enc.encode(&m, &mut out).expect("encodes");
        let _ = self.w.write_all(&out).and_then(|()| self.w.flush());
    }

    pub fn control(&mut self, c: ControlMsg) {
        self.send(Message::Control(c));
    }

    /// The next control message within `t`; `None` when the daemon closed
    /// or nothing came.
    pub fn recv(&self, t: Duration) -> Option<ControlMsg> {
        let end = Instant::now() + t;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Message::Control(c)) => return Some(c),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// Skips messages until one matches; panics on a close or a timeout.
    pub fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let end = Instant::now() + T;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Message::Control(c)) if f(&c) => return c,
                Ok(_) => {}
                Err(e) => panic!("no {what}: {e:?}"),
            }
        }
    }

    /// Whether the daemon closed the connection within `t` (messages before
    /// the close are skipped).
    pub fn closed_within(&self, t: Duration) -> bool {
        let end = Instant::now() + t;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return true,
                Err(RecvTimeoutError::Timeout) => return false,
            }
        }
    }

    /// `ClientHello` and the daemon's `ServerHello`: `(admin, ceiling,
    /// granted features)`.
    pub fn hello(&mut self, kind: ClientKind) -> (bool, Role, u64) {
        self.control(ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit6".into(),
            client_kind: kind,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: DEFAULT_MAX_FRAME,
            resume: false,
        });
        match self.expect("ServerHello", |m| {
            matches!(
                m,
                ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
            )
        }) {
            ControlMsg::ServerHello {
                admin,
                role_ceiling,
                features,
                ..
            } => (admin, role_ceiling, features),
            m => panic!("{m:?}"),
        }
    }

    /// `PairRequest` with this proof; the daemon's answer.
    pub fn pair_request(&mut self, inv_id: [u8; 16], proof: [u8; 32]) -> ControlMsg {
        self.control(ControlMsg::PairRequest {
            inv_id,
            name: "test phone".into(),
            platform: Platform::Android,
            install_id: [0x42; 16],
            proof,
        });
        self.expect("Paired or Error", |m| {
            matches!(m, ControlMsg::Paired { .. } | ControlMsg::Error { .. })
        })
    }

    /// This connection's `pair v1` exporter.
    pub fn pair_exporter(&self) -> [u8; 32] {
        self.tls_exporter
            .exporter("pair v1", None)
            .expect("exporter")
    }

    /// Attaches to `target` (or creates a session with `name`): the first
    /// pane.
    pub fn attach(&mut self, target: SessionTarget) -> hermitty_session_proto::ids::PaneId {
        self.control(ControlMsg::Attach {
            target,
            params: attach_params(80, 24),
        });
        match self.expect("Attached", |m| {
            matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Attached { panes, .. } => panes[0].pane,
            m => panic!("{m:?}"),
        }
    }

    /// Types `bytes` into `pane`.
    pub fn type_into(&mut self, pane: hermitty_session_proto::ids::PaneId, bytes: &[u8]) {
        self.input_seq += 1;
        self.send(Message::Input(
            hermitty_session_proto::msg::InputMsg::Input {
                pane,
                input_seq: self.input_seq,
                bytes: bytes.to_vec(),
            },
        ));
    }
}

/// Pairs `dev` by the pairing URI an admin's invitation built (7.2, 7.3):
/// the device pins the daemon by the URI's key id, proves the invitation on
/// this TLS session and goes on as an attach connection. Returns the
/// connection and the `Paired` role.
pub fn pair_by_uri(td: &TestDaemon, inv: &Inv, dev: &Arc<Identity>) -> (Net, DeviceRole) {
    let uri = hermitty_pairing::PairUri::parse(&inv.uri).expect("pairing URI");
    assert_eq!(uri.inv_id, inv.inv_id);
    assert_eq!(uri.endpoints, inv.endpoints);
    let addr: SocketAddr = uri.endpoints[0].parse().expect("endpoint");
    assert_eq!(
        Some(addr),
        td.tls_addr(),
        "the invitation offers the listener"
    );
    let mut n = connect(addr, dev, PinnedKeys::KeyId(uri.daemon_key_id)).expect("TLS");
    assert_eq!(n.peer_key.key_id(), uri.daemon_key_id);
    let (admin, ceiling, f) = n.hello(ClientKind::Mobile);
    assert!(
        !admin && ceiling == Role::ReadOnly,
        "unpaired grants nothing"
    );
    assert_ne!(f & features::DEVICES, 0);
    let proof = hermitty_pairing::pair_proof(
        uri.secret.as_bytes(),
        &uri.inv_id,
        &dev.public(),
        &n.pair_exporter(),
    );
    match n.pair_request(uri.inv_id, proof) {
        ControlMsg::Paired { role, .. } => (n, role),
        m => panic!("{m:?}"),
    }
}

/// A session with one scripted pane, made by the admin.
pub fn session(admin: &TestConn, name: &str) -> hermitty_session_proto::ids::SessionId {
    admin.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: hermitty_session_proto::intent::Launch::default(),
        size: None,
        attach: None,
    });
    match admin.expect("Created", |m| matches!(m, ControlMsg::Created { .. })) {
        ControlMsg::Created { session, .. } => session,
        _ => unreachable!(),
    }
}

/// Waits until `f` holds, at most [`T`].
pub fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + T;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The daemon key the listener presents.
pub fn daemon_key(td: &TestDaemon) -> PublicKey {
    td.tls_key().expect("tls listener")
}

pub fn fresh_device() -> Arc<Identity> {
    Arc::new(Identity::generate().expect("key"))
}

/// Reads whatever the stream has (for unix-socket helpers).
pub fn drain(s: &mut dyn Read) {
    let mut b = [0u8; 4096];
    let _ = s.read(&mut b);
}
