//! WP-DIAL tests (supporter-services 27.3 row DIAL; threat model G4 and
//! checklist items 34, 35): the splice over TLS to a real test daemon, the
//! pinned-key failure, the 16-connection bound, refusals on network peers,
//! `PairVia` in both forms with its errors, and the notice handling of 6.5
//! against a scripted remote daemon.
//!
//! Until the connection layer hands `Dial` over (the J3 diff), the local
//! side is emulated here: [`dial_through`] runs the outer hello with the
//! connection layer's own `conn::negotiate`, reads `Dial` and calls
//! [`DialPort::dial`], while the client side is session-client's real
//! `DialDialer::dial_through`.

use std::io::Write as _;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner, KeyStore, MemoryKeyStore, PublicKey};
use crabitty_pairing::{KnownDaemon, Role as DRole};
use crabitty_session_client::{DialDialer, DialError};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, DialTarget, ErrorCode, InviteVia, LimitSummary,
    OwnKeyOutcome, PairTarget, Platform, Role,
};
use crabitty_session_proto::{FLAG_MORE, FrameHeader, MAX_MAX_FRAME, MIN_MAX_FRAME, features};
use crabitty_session_tls::{ConnPolicy, Duplex, TlsTransport};
use crabitty_session_transport::{Endpoint, PeerInfo, PeerKind, ShutdownHandle, Transport};

use super::*;
use crate::testing::{TestConn, TestDaemon, TestOptions};

const T: Duration = Duration::from_secs(10);

// ------------------------------------------------------------------ fixtures

/// A local socket pair end as a `Transport`.
struct Pipe {
    s: UnixStream,
    peer: PeerInfo,
}

impl std::io::Read for Pipe {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        // As the local transport reads and shuts its socket.
        crabitty_pty::read_stream(&self.s, b)
    }
}

impl std::io::Write for Pipe {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.s.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.s.flush()
    }
}

impl Transport for Pipe {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(self.s.try_clone()?))
    }
    fn shutdown(&self) {
        crabitty_pty::shut_stream(&self.s);
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        let c = self.s.try_clone().expect("clone");
        ShutdownHandle::new(move || crabitty_pty::shut_stream(&c))
    }
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

fn peer(kind: PeerKind) -> PeerInfo {
    PeerInfo {
        kind,
        admin: true,
        pid: Some(std::process::id()),
        uid: None,
        bridge_addr: None,
        device: None,
        role_ceiling: Role::ReadWrite,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    }
}

/// The dialler of this test, its key store and its records.
struct Local {
    svc: Arc<DialService>,
    store: Arc<MemoryKeyStore>,
    dev: Arc<Identity>,
    log: Arc<Mutex<Vec<DialLogRecord>>>,
    clock: Arc<std::sync::atomic::AtomicU64>,
    root: PathBuf,
}

impl Drop for Local {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn now_ms() -> u64 {
    crate::persist::now_ms()
}

fn local_with(f: impl FnOnce(&mut DialOptions)) -> Local {
    let root = crate::testing::private_root().expect("root");
    let store = Arc::new(MemoryKeyStore::default());
    let dev = Arc::new(Identity::generate().expect("key"));
    let log = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(now_ms()));
    let mut o = DialOptions::new(
        &root.join("state"),
        Some(store.clone() as Arc<dyn KeyStore>),
    );
    o.device_key = Some(dev.clone() as Arc<dyn KeySigner>);
    o.step = Duration::from_secs(5);
    let l = Arc::clone(&log);
    o.log = Some(Arc::new(move |r: DialLogRecord| {
        l.lock().unwrap().push(r);
    }));
    let c = Arc::clone(&clock);
    o.clock = Arc::new(move || c.load(std::sync::atomic::Ordering::SeqCst));
    f(&mut o);
    Local {
        svc: DialService::start(o),
        store,
        dev,
        log,
        clock,
        root,
    }
}

fn local() -> Local {
    local_with(|_| {})
}

impl Local {
    fn outcomes(&self) -> Vec<DialOutcome> {
        self.log.lock().unwrap().iter().map(|r| r.outcome).collect()
    }

    /// Waits until a record with this outcome was written.
    fn wait_outcome(&self, o: DialOutcome) -> bool {
        wait_until(|| self.outcomes().contains(&o))
    }
}

fn wait_until(mut f: impl FnMut() -> bool) -> bool {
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

/// The connection layer's part, emulated (see the module documentation):
/// the outer hello and `Dial`, then the hand-over to the dialler.
fn serve_outer(svc: Arc<DialService>, mut t: Pipe) {
    let Ok(Some(f)) = wire::read_frame(&mut t, MAX_MAX_FRAME) else {
        return;
    };
    let Some(hello) = wire::decode(&f.bytes, 0, MAX_MAX_FRAME) else {
        return;
    };
    let s = crate::conn::ServerInfo::new(1, "local".into(), LimitSummary::default());
    let crate::conn::HelloOutcome::Accept(info, reply) =
        crate::conn::negotiate(&hello, &s, &peer(PeerKind::Local))
    else {
        return;
    };
    if wire::send(&mut t, reply).is_err() {
        return;
    }
    let Ok(Some(f)) = wire::read_frame(&mut t, info.max_frame) else {
        return;
    };
    match wire::decode(&f.bytes, info.features, info.max_frame) {
        Some(ControlMsg::Dial { target }) => {
            let p = t.peer.clone();
            svc.dial(&p, target, Box::new(t));
        }
        _ => t.shutdown(),
    }
}

/// A client's `Dial` through the dialler: session-client's preamble on
/// one end of a socket pair, the emulated connection layer on the other.
fn dial_through(
    svc: &Arc<DialService>,
    target: DialTarget,
) -> Result<Box<dyn Transport>, DialError> {
    let (a, b) = UnixStream::pair().expect("pair");
    let svc = Arc::clone(svc);
    std::thread::spawn(move || {
        serve_outer(
            svc,
            Pipe {
                s: b,
                peer: peer(PeerKind::Local),
            },
        );
    });
    DialDialer {
        local: Endpoint {
            path: PathBuf::from("/nonexistent"),
        },
        target,
    }
    .dial_through_within(
        Box::new(Pipe {
            s: a,
            peer: peer(PeerKind::Local),
        }),
        T,
    )
}

fn tls_target(addr: SocketAddr, key: &PublicKey) -> DialTarget {
    DialTarget::Tls {
        addr: crabitty_session_transport::format_endpoint(addr),
        daemon_key: key.sec1().to_vec(),
    }
}

// ------------------------------------------------------------------ real remote daemon

fn relaxed() -> crate::listen::NetLimits {
    use crate::listen::{NetLimits, Rate};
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

fn remote() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        ..TestOptions::default()
    })
    .expect("test daemon")
}

struct Inv {
    inv_id: [u8; 16],
    secret: [u8; 32],
    uri: String,
}

fn invite(admin: &TestConn) -> Inv {
    admin.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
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
            ..
        } => Inv {
            inv_id,
            secret,
            uri,
        },
        m => panic!("{m:?}"),
    }
}

fn pair_uri(l: &Local, uri: &str, expect: Option<[u8; 16]>) -> ControlMsg {
    l.svc.pair_via(
        &peer(PeerKind::Local),
        ControlMsg::PairVia {
            target: PairTarget::Uri { uri: uri.into() },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: expect,
        },
    )
}

fn pair_short(l: &Local, endpoint: &str, code: &str, expect: Option<[u8; 16]>) -> ControlMsg {
    l.svc.pair_via(
        &peer(PeerKind::Local),
        ControlMsg::PairVia {
            target: PairTarget::ShortCode {
                endpoint: endpoint.into(),
                short_code: code.into(),
            },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: expect,
        },
    )
}

fn code_of(m: &ControlMsg) -> Option<ErrorCode> {
    match m {
        ControlMsg::Error { code, .. } => Some(*code),
        _ => None,
    }
}

/// Exit evidence of the row: `PairVia` by URI, then `Dial`, then a real
/// session-client attach-protocol connection inside the splice.
#[test]
fn pair_via_uri_then_dial_splices_a_client_to_the_remote_daemon() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let l = local();
    let rkey = td.tls_key().expect("tls key");
    let answer = pair_uri(&l, &inv.uri, Some(rkey.key_id().0));
    let ControlMsg::PairedVia {
        daemon_key_id,
        role,
        ..
    } = answer
    else {
        panic!("{answer:?}");
    };
    assert_eq!(daemon_key_id, rkey.key_id().0);
    assert_eq!(role, DeviceRole::ReadWrite);
    // The remote registry holds the local daemon's device identity.
    {
        use crate::msg::DevicesPort as _;
        assert!(td.device_service().unwrap().registered(&l.dev.key_id()));
    }
    // The known-daemons file holds the whole key, the endpoints and epoch 1;
    // `K_notify` epoch 1 is in the key store, under the daemon's key id.
    let known = l.svc.known().load().expect("known daemons");
    assert_eq!(known.daemons.len(), 1);
    let d = &known.daemons[0];
    assert_eq!(d.key, rkey);
    assert_eq!(
        d.endpoints,
        vec![crabitty_session_transport::format_endpoint(
            td.tls_addr().unwrap()
        )]
    );
    assert_eq!(d.notify_epoch, 1);
    let k = l
        .store
        .get(
            &crate::relay::watch_key_service(),
            &notify_name(&rkey.key_id(), 1),
        )
        .expect("store")
        .expect("K_notify epoch 1");
    assert_eq!(k.len(), 32);
    // The invitation is burned: the same URI again is refused by the daemon.
    let again = pair_uri(&l, &inv.uri, None);
    assert_eq!(code_of(&again), Some(ErrorCode::Forbidden), "{again:?}");

    // Dial and attach through the splice.
    let t = dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &rkey)).expect("dialled");
    assert_eq!(l.svc.active(), 1);
    let mut c = crabitty_session_client::Connection::open(
        t,
        crabitty_session_client::HelloOptions::new(ClientKind::Gui, "dial-test"),
    )
    .expect("hello inside the splice");
    assert!(!c.server().admin, "a read-write device is no admin there");
    let sessions = c.list(false).expect("list through the splice");
    assert!(sessions.is_empty(), "{sessions:?}");
    drop(c);
    assert!(wait_until(|| l.svc.active() == 0), "the slot is released");
    assert!(l.wait_outcome(DialOutcome::Closed));
    let rec = l.log.lock().unwrap().clone();
    let dialed = rec
        .iter()
        .find(|r| r.outcome == DialOutcome::Dialed)
        .expect("a dialed record");
    assert_eq!(dialed.target, Some(TargetKind::Tls));
    assert_eq!(dialed.daemon_key_id, Some(rkey.key_id()));
    assert_eq!(
        dialed.detail(),
        format!("tls daemon {} dialed", rkey.key_id().hex())
    );
    // Records and answers carry no secret.
    for r in &rec {
        assert!(!r.detail().contains(&inv.uri), "{r:?}");
    }
}

/// 7.9 step 2 against a real daemon: the short form learns the key first
/// (nothing sent), then pairs with the confirmed key.
#[test]
fn pair_via_short_code_takes_two_steps() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let l = local();
    let rkey = td.tls_key().unwrap();
    let ep = crabitty_session_transport::format_endpoint(td.tls_addr().unwrap());
    let (prefix, s16) = crabitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = crabitty_pairing::short_code_encode(prefix, &s16);
    let check = pair_short(&l, &ep, &code, None);
    assert_eq!(
        check,
        ControlMsg::PairViaCheck {
            daemon_key_id: rkey.key_id().0
        }
    );
    assert!(l.svc.known().load().unwrap().daemons.is_empty());
    // A key other than the one confirmed: refused, nothing sent.
    let wrong = pair_short(&l, &ep, &code, Some([7; 16]));
    assert_eq!(code_of(&wrong), Some(ErrorCode::Invalid), "{wrong:?}");
    let paired = pair_short(&l, &ep, &code, Some(rkey.key_id().0));
    assert!(
        matches!(paired, ControlMsg::PairedVia { daemon_key_id, .. } if daemon_key_id == rkey.key_id().0),
        "{paired:?}"
    );
    let known = l.svc.known().load().unwrap();
    assert_eq!(known.daemons[0].endpoints, vec![ep]);
}

#[test]
fn pair_via_errors_follow_7_9_step_5() {
    let td = remote();
    let admin = td.connect();
    let l = local();
    let rkey = td.tls_key().unwrap();
    // Malformed URI and short code.
    assert_eq!(
        code_of(&pair_uri(&l, "nonsense", None)),
        Some(ErrorCode::Invalid)
    );
    assert_eq!(
        code_of(&pair_short(&l, "127.0.0.1:1", "not-a-code", None)),
        Some(ErrorCode::Invalid)
    );
    assert_eq!(
        code_of(&pair_short(&l, "a.host.name:1", "", None)),
        Some(ErrorCode::Invalid)
    );
    // The expected key differs from the URI's.
    let inv = invite(&admin);
    assert_eq!(
        code_of(&pair_uri(&l, &inv.uri, Some([9; 16]))),
        Some(ErrorCode::Invalid)
    );
    // Expired (the local clock past `x`).
    l.clock
        .fetch_add(10 * 60 * 1000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        code_of(&pair_uri(&l, &inv.uri, None)),
        Some(ErrorCode::Invalid)
    );
    l.clock.store(now_ms(), std::sync::atomic::Ordering::SeqCst);
    // A wrong secret: the daemon refuses the proof.
    let mut u = crabitty_pairing::PairUri::parse(&inv.uri).unwrap();
    u.secret = crabitty_pairing::Secret::new(&[0x55; 32]);
    let bad = pair_uri(&l, &u.to_string(), None);
    assert_eq!(code_of(&bad), Some(ErrorCode::Forbidden), "{bad:?}");
    // Unreachable: a port nothing listens on.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = closed.local_addr().unwrap();
    drop(closed);
    let inv2 = invite(&admin);
    let mut u2 = crabitty_pairing::PairUri::parse(&inv2.uri).unwrap();
    u2.endpoints = vec![crabitty_session_transport::format_endpoint(dead)];
    let unreachable = pair_uri(&l, &u2.to_string(), None);
    assert_eq!(
        code_of(&unreachable),
        Some(ErrorCode::Failed),
        "{unreachable:?}"
    );
    // Known at this endpoint with another key: Exists, nothing sent.
    let other = Identity::generate().unwrap().public();
    l.svc
        .known()
        .add(KnownDaemon {
            key: other,
            next_key: None,
            name: "old".into(),
            endpoints: vec![crabitty_session_transport::format_endpoint(
                td.tls_addr().unwrap(),
            )],
            broker: None,
            role: DRole::ReadWrite,
            notify_epoch: 1,
            key_changed: None,
            device_key: None,
        })
        .unwrap()
        .unwrap();
    let exists = pair_uri(&l, &inv2.uri, Some(rkey.key_id().0));
    assert_eq!(code_of(&exists), Some(ErrorCode::Exists), "{exists:?}");
    // Network peers never reach it (6.6; the actor checks too).
    for kind in [PeerKind::Tls, PeerKind::Broker, PeerKind::Ssh] {
        let m = l.svc.pair_via(
            &peer(kind),
            ControlMsg::PairVia {
                target: PairTarget::Uri {
                    uri: inv2.uri.clone(),
                },
                name: "x".into(),
                platform: Platform::Linux,
                expect_key_id: None,
            },
        );
        assert_eq!(code_of(&m), Some(ErrorCode::Forbidden), "{kind:?}");
    }
    // One at a time.
    l.svc
        .inner
        .pairing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        code_of(&pair_uri(&l, &inv2.uri, None)),
        Some(ErrorCode::Limited)
    );
    l.svc
        .inner
        .pairing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // No key store: Failed.
    let bare = local_with(|o| {
        o.key_store = None;
    });
    assert_eq!(
        code_of(&pair_uri(&bare, &inv2.uri, None)),
        Some(ErrorCode::Failed)
    );
}

/// Exit evidence of 6.5 item 3 against a real daemon: a running daemon key
/// rotation reaches the dialled device's local daemon, which stores the
/// next key and acknowledges it; the client never sees the notice.
#[test]
fn a_daemon_rotation_is_verified_stored_and_acknowledged_by_the_dialler() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let l = local();
    let rkey = td.tls_key().unwrap();
    assert!(matches!(
        pair_uri(&l, &inv.uri, None),
        ControlMsg::PairedVia { .. }
    ));
    let devices = td.device_service().expect("registry");
    let next_id = devices.rotate_daemon_begin().expect("rotation begins");
    let t = dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &rkey)).expect("dialled");
    let mut c = Peer::new(t);
    c.client_hello(features::OFFERED & !features::ZSTD);
    match c.recv(T) {
        Some(ControlMsg::ServerHello { features: f, .. }) => c.features = f,
        m => panic!("{m:?}"),
    }
    // A round trip after the notice: everything the client got before its
    // pong.
    c.send(ControlMsg::Ping { nonce: 5 });
    let mut seen = Vec::new();
    loop {
        match c.recv(T) {
            Some(ControlMsg::Pong { nonce: 5 }) => break,
            Some(m) => seen.push(m),
            None => panic!("no pong; got {seen:?}"),
        }
    }
    assert!(
        !seen
            .iter()
            .any(|m| matches!(m, ControlMsg::DaemonRotation { .. })),
        "the client saw the notice: {seen:?}"
    );
    assert!(
        wait_until(|| l
            .svc
            .known()
            .load()
            .unwrap()
            .daemons
            .first()
            .and_then(|d| d.next_key.as_ref().map(PublicKey::key_id))
            == Some(next_id)),
        "the next key is stored as a second pin"
    );
    assert!(
        wait_until(|| matches!(
            devices.rotate_daemon_step(crabitty_session_proto::msg::RotationStep::Status),
            ControlMsg::DaemonKeyRotation { acked: 1, .. }
        )),
        "the daemon got the dialler's RotationAck"
    );
    // Later dials pin both keys.
    assert!(matches!(
        l.svc.known().pins(&rkey),
        crabitty_session_tls::PinnedKeys::Rotating { .. }
    ));
}

#[test]
fn a_wrong_pinned_key_is_surfaced_as_daemon_key_changed() {
    let td = remote();
    let l = local();
    let stranger = Identity::generate().unwrap().public();
    match dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &stranger)) {
        Err(DialError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Failed);
            assert!(message.contains("daemon key changed"), "{message}");
        }
        Ok(_) => panic!("dialled a daemon with another key"),
        Err(e) => panic!("{e:?}"),
    }
    assert!(l.wait_outcome(DialOutcome::KeyChanged));
    // The dial's thread gives its slot back when it ends, a moment after
    // it answered the client and noted the outcome.
    assert!(
        wait_until(|| l.svc.active() == 0),
        "the slot is released: {} active",
        l.svc.active()
    );
}

#[test]
fn refusals_network_peers_the_bound_and_bad_targets() {
    let l = local();
    let key = Identity::generate().unwrap().public();
    let target = tls_target("127.0.0.1:9".parse().unwrap(), &key);
    // A network peer: Forbidden, whatever the connection layer did.
    for kind in [PeerKind::Tls, PeerKind::Broker] {
        let (a, b) = UnixStream::pair().unwrap();
        l.svc.dial(
            &peer(kind),
            target.clone(),
            Box::new(Pipe {
                s: b,
                peer: peer(kind),
            }),
        );
        let mut a = Pipe {
            s: a,
            peer: peer(PeerKind::Local),
        };
        let f = wire::read_frame(&mut a, MIN_MAX_FRAME).unwrap().unwrap();
        let m = wire::decode(&f.bytes, features::DEVICES, MIN_MAX_FRAME).unwrap();
        assert_eq!(code_of(&m), Some(ErrorCode::Forbidden), "{kind:?}");
    }
    // The 17th dial: Limited, at once.
    l.svc
        .inner
        .active
        .store(MAX_DIALLED, std::sync::atomic::Ordering::SeqCst);
    match dial_through(&l.svc, target.clone()) {
        Err(DialError::Daemon { code, .. }) => assert_eq!(code, ErrorCode::Limited),
        r => panic!("{:?}", r.err()),
    }
    l.svc
        .inner
        .active
        .store(0, std::sync::atomic::Ordering::SeqCst);
    // Malformed targets: Invalid.
    let bad = [
        DialTarget::Tls {
            addr: "a.host.name:1".into(),
            daemon_key: key.sec1().to_vec(),
        },
        DialTarget::Tls {
            addr: "127.0.0.1:1".into(),
            daemon_key: vec![4; 65],
        },
        DialTarget::Broker {
            url: "ftp://broker".into(),
            routing_id: [1; 16],
            daemon_key: key.sec1().to_vec(),
            ticket: vec![0; 106],
        },
    ];
    for t in bad {
        match dial_through(&l.svc, t) {
            Err(DialError::Daemon { code, .. }) => assert_eq!(code, ErrorCode::Invalid),
            r => panic!("{:?}", r.err()),
        }
    }
    // A broker ticket for another routing id.
    let signer = Identity::generate().unwrap();
    let ticket = crabitty_broker_client::Ticket::sign(&signer, 0, [2; 16], now_ms() + 60_000)
        .unwrap()
        .to_bytes()
        .to_vec();
    match dial_through(
        &l.svc,
        DialTarget::Broker {
            url: "ws://127.0.0.1:9".into(),
            routing_id: [1; 16],
            daemon_key: key.sec1().to_vec(),
            ticket,
        },
    ) {
        Err(DialError::Daemon { code, .. }) => assert_eq!(code, ErrorCode::Invalid),
        r => panic!("{:?}", r.err()),
    }
    // Unreachable: Failed.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = closed.local_addr().unwrap();
    drop(closed);
    match dial_through(&l.svc, tls_target(dead, &key)) {
        Err(DialError::Daemon { code, .. }) => assert_eq!(code, ErrorCode::Failed),
        r => panic!("{:?}", r.err()),
    }
    assert!(l.wait_outcome(DialOutcome::Unreachable));
    // No device identity: Failed.
    let bare = local_with(|o| {
        o.key_store = None;
        o.device_key = None;
    });
    match dial_through(&bare.svc, target) {
        Err(DialError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Failed);
            assert!(message.contains("device identity"), "{message}");
        }
        r => panic!("{:?}", r.err()),
    }
}

/// The device identity comes from the key store when none is given, and
/// is the one the device registry uses (`APP_ID`/`device-identity`).
#[test]
fn the_device_identity_is_loaded_from_the_key_store() {
    let l = local_with(|o| o.device_key = None);
    let a = l.svc.inner.signer().expect("created");
    let b = l.svc.inner.signer().expect("cached");
    assert_eq!(a.public(), b.public());
    let der = l
        .store
        .get(
            crate::access_log::identity_service(),
            crate::devices::DEVICE_IDENTITY_NAME,
        )
        .unwrap()
        .expect("stored");
    let back = Identity::from_pkcs8(&crabitty_crypto::zeroize::Zeroizing::new(der)).unwrap();
    assert_eq!(back.public(), a.public());
}

// ------------------------------------------------------------------ scripted remote daemon

/// One side of an attach-protocol connection as whole control messages
/// (a reader thread), for the scripted remote daemon and raw clients.
struct Peer {
    w: Box<dyn std::io::Write + Send>,
    rx: Receiver<wire::Frame>,
    stop: ShutdownHandle,
    features: u64,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

impl Peer {
    fn new(mut t: Box<dyn Transport>) -> Self {
        let w = t.split_writer().expect("writer");
        let stop = t.shutdown_handle();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            while let Ok(Some(f)) = wire::read_frame(&mut *t, MAX_MAX_FRAME) {
                if tx.send(f).is_err() {
                    return;
                }
            }
        });
        Self {
            w,
            rx,
            stop,
            features: 0,
        }
    }

    fn raw(&mut self, b: &[u8]) {
        let _ = self.w.write_all(b).and_then(|()| self.w.flush());
    }

    fn send(&mut self, m: ControlMsg) {
        let b = wire::encode(m, MIN_MAX_FRAME).unwrap();
        self.raw(&b);
    }

    /// The next control message within `t` (`None`: closed or nothing).
    fn recv(&self, t: Duration) -> Option<ControlMsg> {
        let f = self.rx.recv_timeout(t).ok()?;
        wire::decode(&f.bytes, self.features, MAX_MAX_FRAME)
    }

    fn closed_within(&self, t: Duration) -> bool {
        let end = Instant::now() + t;
        loop {
            match self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return true,
                Err(RecvTimeoutError::Timeout) => return false,
            }
        }
    }

    /// The client's inner hello (`DEVICES` unless `without_devices`).
    fn client_hello(&mut self, offered: u64) {
        self.send(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "raw".into(),
            client_kind: ClientKind::Gui,
            features: offered,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: MIN_MAX_FRAME,
            resume: false,
        });
    }
}

/// A scripted remote daemon: a TLS listener with its own key that accepts
/// one connection, answers the hello and hands the connection to `script`.
struct FakeRemote {
    addr: SocketAddr,
    key: Arc<Identity>,
    done: Receiver<()>,
}

fn fake_remote(
    key: Arc<Identity>,
    script: impl FnOnce(Peer, &Identity) + Send + 'static,
) -> FakeRemote {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (done_tx, done) = channel();
    let k = Arc::clone(&key);
    std::thread::spawn(move || {
        let _done = done_tx;
        let Ok((s, _)) = l.accept() else { return };
        let cfg = crabitty_session_tls::server_config(k.clone() as Arc<dyn KeySigner>).unwrap();
        let Ok(a) = TlsTransport::accept_with(
            Duplex::tcp(s).unwrap(),
            cfg,
            PeerKind::Tls,
            Instant::now() + T,
            ConnPolicy::default(),
        ) else {
            return;
        };
        let mut p = Peer::new(Box::new(a.transport));
        // The hello: the client's features as offered (no compression).
        let Some(hello) = p.recv(T) else { return };
        let ControlMsg::ClientHello { features: f, .. } = hello else {
            return;
        };
        let granted = f & !features::ZSTD;
        p.send(ControlMsg::ServerHello {
            version: 1,
            app_version: "fake".into(),
            daemon_epoch: Default::default(),
            host_label: "fake".into(),
            daemon_key_id: Some(k.key_id().0),
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
            features: granted,
            max_frame: MIN_MAX_FRAME,
            admin: false,
            role_ceiling: Role::ReadWrite,
            limits: LimitSummary::default(),
        });
        p.features = granted;
        script(p, &k);
    });
    FakeRemote { addr, key, done }
}

impl FakeRemote {
    fn wait(&self) {
        let _ = self.done.recv_timeout(T * 2);
    }
}

fn known_entry(key: &PublicKey, addr: SocketAddr) -> KnownDaemon {
    KnownDaemon {
        key: key.clone(),
        next_key: None,
        name: "fake".into(),
        endpoints: vec![crabitty_session_transport::format_endpoint(addr)],
        broker: None,
        role: DRole::ReadWrite,
        notify_epoch: 1,
        key_changed: None,
        device_key: None,
    }
}

fn rotation(old: &Identity, next: &Identity) -> ControlMsg {
    let m = crabitty_pairing::rotate_daemon_message(&old.key_id(), &next.key_id());
    ControlMsg::DaemonRotation {
        next_public: next.public().sec1().to_vec(),
        sig_old: old.sign(&m).to_vec(),
        sig_next: next.sign(&m).to_vec(),
    }
}

/// A raw client inside the splice.
fn raw_client(l: &Local, fr: &FakeRemote, offered: u64) -> Peer {
    let t = dial_through(&l.svc, tls_target(fr.addr, &fr.key.public())).expect("dialled");
    let mut c = Peer::new(t);
    c.client_hello(offered);
    match c.recv(T) {
        Some(ControlMsg::ServerHello { features: f, .. }) => c.features = f,
        m => panic!("{m:?}"),
    }
    c
}

/// 6.5 item 3: a rotation statement that fails verification closes both
/// connections, is recorded, and every later dial answers "daemon key
/// changed".
#[test]
fn a_bad_rotation_closes_both_and_marks_the_daemon() {
    let key = Arc::new(Identity::generate().unwrap());
    let (seen_tx, seen) = channel::<bool>();
    let fr = fake_remote(Arc::clone(&key), move |mut p, k| {
        let next = Identity::generate().unwrap();
        let mut bad = rotation(k, &next);
        if let ControlMsg::DaemonRotation { sig_next, .. } = &mut bad {
            sig_next[10] ^= 1;
        }
        p.send(bad);
        let _ = seen_tx.send(p.closed_within(T));
    });
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    let c = raw_client(&l, &fr, features::OFFERED & !features::ZSTD);
    assert!(c.closed_within(T), "the client's side is closed");
    assert_eq!(
        seen.recv_timeout(T),
        Ok(true),
        "the daemon's side is closed"
    );
    assert!(l.wait_outcome(DialOutcome::RotationRefused));
    assert!(l.svc.key_changed(&key.key_id()));
    assert!(l.svc.known().load().unwrap().daemons[0].next_key.is_none());
    // The next dial: refused before anything is dialled.
    match dial_through(&l.svc, tls_target(fr.addr, &key.public())) {
        Err(DialError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Failed);
            assert!(message.contains("daemon key changed"));
        }
        r => panic!("{:?}", r.err()),
    }
    // The mark is in the file: a restarted local daemon (a new dialler
    // over the same directory) still refuses, and `KnownDaemons` shows it.
    let file = l.svc.known().load().unwrap();
    assert!(file.daemons[0].key_changed.is_some());
    let restarted = DialService::start(DialOptions::new(&l.root.join("state"), None));
    assert!(restarted.key_changed(&key.key_id()));
    match crate::msg::DialPort::known_daemons(&*restarted) {
        ControlMsg::KnownDaemonsReply { daemons } => {
            assert_eq!(daemons.len(), 1);
            assert_eq!(daemons[0].key_id, key.key_id().0);
            assert!(daemons[0].key_changed);
        }
        m => panic!("{m:?}"),
    }
    // Pairing again replaces the entry, which clears the file's mark.
    restarted
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    assert!(!restarted.key_changed(&key.key_id()));
    fr.wait();
}

/// A daemon that presents another key than the pinned one is marked in
/// the known-daemons file with the presented key's id (7.7).
#[test]
fn a_presented_stranger_key_is_marked_in_the_file() {
    let td = remote();
    let l = local();
    let pinned = Identity::generate().unwrap().public();
    let addr = td.tls_addr().unwrap();
    l.svc
        .known()
        .add(known_entry(&pinned, addr))
        .unwrap()
        .unwrap();
    assert!(dial_through(&l.svc, tls_target(addr, &pinned)).is_err());
    assert!(l.wait_outcome(DialOutcome::KeyChanged));
    let d = l.svc.known().load().unwrap().daemons.remove(0);
    let mark = d.key_changed.expect("marked");
    assert!(mark.presented.is_some_and(|p| p != pinned.key_id()));
    match crate::msg::DialPort::known_daemons(&*l.svc) {
        ControlMsg::KnownDaemonsReply { daemons } => assert!(daemons[0].key_changed),
        m => panic!("{m:?}"),
    }
}

/// 8.4: a paired daemon with a hosted route whose kept ticket has less
/// than 6 h left gets `TicketRenew` inside the dialled connection; the
/// `TicketIssued` is stored where the paired ticket is kept (and a new
/// routing id recorded) and never reaches the client.
#[test]
fn an_expiring_ticket_is_renewed_inside_the_dialled_connection() {
    let key = Arc::new(Identity::generate().unwrap());
    let (renewed_tx, renewed) = channel::<bool>();
    let fresh: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let f2 = Arc::clone(&fresh);
    let fr = fake_remote(Arc::clone(&key), move |mut p, k| {
        // The injected renewal and the client's own ping, in either order.
        let mut asked = false;
        for _ in 0..2 {
            match p.recv(T) {
                Some(ControlMsg::TicketRenew) => {
                    asked = true;
                    let t = crabitty_broker_client::Ticket::sign(
                        k,
                        0,
                        [0x55; 16],
                        now_ms() + 86_000_000,
                    )
                    .unwrap()
                    .to_bytes()
                    .to_vec();
                    *f2.lock().unwrap() = t.clone();
                    p.send(ControlMsg::TicketIssued {
                        ticket: t,
                        broker_url: "https://broker.example".into(),
                    });
                }
                Some(ControlMsg::Ping { nonce }) => p.send(ControlMsg::Pong { nonce }),
                _ => break,
            }
        }
        let _ = renewed_tx.send(asked);
        let _ = p.closed_within(T);
    });
    let l = local();
    let mut e = known_entry(&key.public(), fr.addr);
    e.broker = Some(("https://broker.example".into(), [0x44; 16]));
    l.svc.known().add(e).unwrap().unwrap();
    // The kept ticket expires in an hour: due.
    let old = crabitty_broker_client::Ticket::sign(&*key, 0, [0x44; 16], now_ms() + 3_600_000)
        .unwrap()
        .to_bytes()
        .to_vec();
    let service = crate::relay::watch_key_service();
    let name = super::ticket_name(&key.key_id());
    l.store.put(&service, &name, &old).unwrap();
    let mut c = raw_client(&l, &fr, features::OFFERED & !features::ZSTD);
    c.send(ControlMsg::Ping { nonce: 7 });
    // The first thing the client sees is its own answer.
    assert_eq!(c.recv(T), Some(ControlMsg::Pong { nonce: 7 }));
    assert_eq!(renewed.recv_timeout(T), Ok(true), "TicketRenew was sent");
    assert!(wait_until(
        || l.store.get(&service, &name).unwrap() == Some(fresh.lock().unwrap().clone())
    ));
    // The route the new ticket names is recorded.
    assert_eq!(
        l.svc.known().load().unwrap().daemons[0]
            .broker
            .as_ref()
            .map(|b| b.1),
        Some([0x55; 16])
    );
    // `KnownDaemons` reports the new ticket's expiry, never the ticket.
    match crate::msg::DialPort::known_daemons(&*l.svc) {
        ControlMsg::KnownDaemonsReply { daemons } => {
            let fresh = crabitty_broker_client::Ticket::from_bytes(&fresh.lock().unwrap())
                .unwrap()
                .exp_ms;
            assert_eq!(daemons[0].ticket_exp_ms, Some(fresh));
            assert_eq!(
                daemons[0].broker_url.as_deref(),
                Some("https://broker.example")
            );
        }
        m => panic!("{m:?}"),
    }
    drop(c);
    fr.wait();
}

/// `devices rotate-key` (7.7): a reachable daemon takes the next key and
/// is recorded; an unreachable one keeps the old key and is listed; a later
/// run skips the first; the user's `finish` makes the next key the device
/// identity and clears the marks.
#[test]
fn own_key_rotation_reaches_each_daemon_and_resumes() {
    let key = Arc::new(Identity::generate().unwrap());
    let (got_tx, got) = channel::<Option<Vec<u8>>>();
    let fr = fake_remote(Arc::clone(&key), move |mut p, _| {
        let new = match p.recv(T) {
            Some(ControlMsg::RotateDeviceKey {
                new_public,
                sig_new,
            }) if sig_new.len() == 64 => {
                p.send(ControlMsg::Done);
                Some(new_public)
            }
            _ => None,
        };
        let _ = got_tx.send(new);
        let _ = p.closed_within(T);
    });
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    // A second daemon nobody listens for.
    let gone = Identity::generate().unwrap();
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut e = known_entry(&gone.public(), closed);
    e.name = "gone".into();
    l.svc.known().add(e).unwrap().unwrap();
    let svc: &dyn crate::msg::DialPort = &*l.svc;
    let ControlMsg::OwnKeyRotation {
        current_key_id,
        next_key_id: Some(next),
        results,
        finished: false,
    } = svc.rotate_own_key(false)
    else {
        panic!("first run")
    };
    assert_eq!(current_key_id, l.dev.key_id().0);
    let sent = got.recv_timeout(T).unwrap().expect("RotateDeviceKey sent");
    assert_eq!(crabitty_session_client::key_id(&sent), next);
    let by = |id: KeyId| {
        results
            .iter()
            .find(|r| r.daemon_key_id == id.0)
            .map(|r| r.outcome.clone())
    };
    assert_eq!(by(key.key_id()), Some(OwnKeyOutcome::Rotated));
    assert!(matches!(
        by(gone.key_id()),
        Some(OwnKeyOutcome::Unreachable { .. })
    ));
    // The file records which daemon took the next key; dials to it use it.
    let file = l.svc.known().load().unwrap();
    let moved = file.daemons.iter().find(|d| d.key == key.public()).unwrap();
    assert_eq!(moved.device_key, Some(KeyId(next)));
    assert_eq!(
        l.svc
            .inner
            .signer_for(&key.key_id())
            .unwrap()
            .public()
            .key_id()
            .0,
        next
    );
    assert_eq!(
        l.svc
            .inner
            .signer_for(&gone.key_id())
            .unwrap()
            .public()
            .key_id(),
        l.dev.key_id()
    );
    // A later run: the first daemon is skipped, the next key is the same.
    let ControlMsg::OwnKeyRotation {
        next_key_id: Some(again),
        results,
        finished: false,
        ..
    } = svc.rotate_own_key(false)
    else {
        panic!("second run")
    };
    assert_eq!(again, next);
    assert!(results.iter().any(|r| r.outcome == OwnKeyOutcome::Already));
    // `finish`: the next key becomes the identity.
    let ControlMsg::OwnKeyRotation {
        current_key_id,
        next_key_id: None,
        finished: true,
        ..
    } = svc.rotate_own_key(true)
    else {
        panic!("finish")
    };
    assert_eq!(current_key_id, next);
    let service = crate::access_log::identity_service();
    let der = l
        .store
        .get(service, crate::devices::DEVICE_IDENTITY_NAME)
        .unwrap()
        .expect("identity replaced");
    let id = Identity::from_pkcs8(&der).unwrap();
    assert_eq!(id.key_id().0, next);
    assert_eq!(
        l.store.get(service, super::NEXT_IDENTITY_NAME).unwrap(),
        None
    );
    assert!(
        l.svc
            .known()
            .load()
            .unwrap()
            .daemons
            .iter()
            .all(|d| d.device_key.is_none())
    );
    fr.wait();
}

/// A ticket with more than 6 h left, or a daemon without a hosted route,
/// is not renewed.
#[test]
fn renewal_is_due_only_below_six_hours() {
    let now = 1_000_000_000_000;
    let key = Identity::generate().unwrap();
    let t = |left: u64| {
        crabitty_broker_client::Ticket::sign(&key, 0, [1; 16], now + left)
            .unwrap()
            .to_bytes()
            .to_vec()
    };
    assert!(super::splice::renewal_due(None, now));
    assert!(super::splice::renewal_due(Some(&[1, 2, 3]), now));
    assert!(super::splice::renewal_due(Some(&t(3_600_000)), now));
    assert!(!super::splice::renewal_due(Some(&t(7 * 3_600_000)), now));
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), "127.0.0.1:9".parse().unwrap()))
        .unwrap()
        .unwrap();
    assert!(
        l.svc.inner.renewal(&key.public()).is_none(),
        "no hosted route"
    );
}

/// 6.5 items 2, 3 and 5 frame by frame: a valid rotation split into two
/// lane-0 fragments is consumed whole;
/// the `RotationAck` is injected; the client's own `RotationAck` is
/// dropped; everything else passes in order.
#[test]
fn notices_are_consumed_whole_and_acks_are_the_dialler_s_own() {
    let key = Arc::new(Identity::generate().unwrap());
    let next = Arc::new(Identity::generate().unwrap());
    let (got_tx, got) = channel::<Vec<ControlMsg>>();
    let n2 = Arc::clone(&next);
    let fr = fake_remote(Arc::clone(&key), move |mut p, k| {
        // The rotation in two lane-0 fragments, then a ping.
        let whole = wire::encode(rotation(k, &n2), MIN_MAX_FRAME).unwrap();
        let body = &whole[8..];
        let cut = body.len() / 2;
        let h0 = FrameHeader::parse(whole[..8].try_into().unwrap()).unwrap();
        let first = FrameHeader {
            len: cut as u32,
            flags: h0.flags | FLAG_MORE,
            ..h0
        };
        let second = FrameHeader {
            len: (body.len() - cut) as u32,
            flags: 0,
            ..h0
        };
        let mut b = first.to_bytes().to_vec();
        b.extend_from_slice(&body[..cut]);
        p.raw(&b);
        let gone = wire::encode(ControlMsg::Ping { nonce: 41 }, MIN_MAX_FRAME).unwrap();
        let mut b = second.to_bytes().to_vec();
        b.extend_from_slice(&body[cut..]);
        p.raw(&b);
        p.raw(&gone);
        // What the daemon receives: the injected ack, then the client's
        // Pong and Ping (the client's own RotationAck dropped).
        let mut seen = Vec::new();
        while let Some(m) = p.recv(Duration::from_secs(3)) {
            let stop = matches!(m, ControlMsg::Ping { nonce: 99 });
            seen.push(m);
            if stop {
                break;
            }
        }
        let _ = got_tx.send(seen);
    });
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    let mut c = raw_client(&l, &fr, features::OFFERED & !features::ZSTD);
    // The client sees the ping, never the rotation.
    match c.recv(T) {
        Some(ControlMsg::Ping { nonce: 41 }) => {}
        m => panic!("{m:?}"),
    }
    c.send(ControlMsg::Pong { nonce: 41 });
    c.send(ControlMsg::RotationAck {
        next_key_id: [3; 16],
    });
    c.send(ControlMsg::Ping { nonce: 99 });
    let seen = got.recv_timeout(T).expect("the daemon's view");
    assert_eq!(
        seen,
        vec![
            ControlMsg::RotationAck {
                next_key_id: next.key_id().0
            },
            ControlMsg::Pong { nonce: 41 },
            ControlMsg::Ping { nonce: 99 },
        ]
    );
    let d = l.svc.known().load().unwrap().daemons[0].clone();
    assert_eq!(d.next_key, Some(next.public()));
    drop(c);
    fr.wait();
}

/// 6.5 item 4: `NotifyEpoch` is consumed; `K_notify(epoch)` comes from the
/// dialler's own exporter and is stored with the previous one; an epoch
/// not above the stored one closes.
#[test]
fn notify_epochs_are_derived_stored_and_only_go_forward() {
    let key = Arc::new(Identity::generate().unwrap());
    let (exp_tx, exp) = channel::<[u8; 32]>();
    let fr = fake_remote(Arc::clone(&key), move |mut p, _| {
        p.send(ControlMsg::NotifyEpoch { epoch: 3 });
        p.send(ControlMsg::Ping { nonce: 1 });
        // Wait for the client's pong, then a stale epoch.
        let _ = p.recv(T);
        p.send(ControlMsg::NotifyEpoch { epoch: 3 });
        let _ = exp_tx.send([0; 32]);
        let _ = p.closed_within(T);
    });
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    // A stale epoch-1 key the device kept, and an older one that goes.
    let svc_name = crate::relay::watch_key_service();
    l.store
        .put(&svc_name, &notify_name(&key.key_id(), 1), &[1; 32])
        .unwrap();
    // A client without `EPOCH_ACK` (as a Phase 6 one): no repeats.
    let mut c = raw_client(
        &l,
        &fr,
        features::OFFERED & !features::ZSTD & !features::EPOCH_ACK,
    );
    match c.recv(T) {
        Some(ControlMsg::Ping { nonce: 1 }) => {}
        m => panic!("the epoch reached the client: {m:?}"),
    }
    assert_eq!(l.svc.known().epoch(&key.public()).unwrap(), Some(3));
    let k3 = l
        .store
        .get(&svc_name, &notify_name(&key.key_id(), 3))
        .unwrap()
        .expect("K_notify epoch 3");
    assert_eq!(k3.len(), 32);
    assert!(
        l.store
            .get(&svc_name, &notify_name(&key.key_id(), 1))
            .unwrap()
            .is_none(),
        "epochs before the previous one go"
    );
    c.send(ControlMsg::Pong { nonce: 1 });
    let _ = exp.recv_timeout(T);
    assert!(c.closed_within(T), "a stale epoch closes");
    assert!(l.wait_outcome(DialOutcome::EpochRefused));
    fr.wait();
}

/// Supporter-services 10.2 as amended in Phase 7: with `EPOCH_ACK`
/// granted the dialler acknowledges each epoch it stored, and the stored
/// epoch announced again replaces its key with this connection's (and is
/// acknowledged again); an epoch below the stored one still closes.
#[test]
fn with_epoch_ack_epochs_are_acknowledged_and_a_repeat_replaces_the_key() {
    let key = Arc::new(Identity::generate().unwrap());
    let (acks_tx, acks) = channel::<Vec<ControlMsg>>();
    let fr = fake_remote(Arc::clone(&key), move |mut p, _| {
        let mut got = Vec::new();
        let until_ack = |p: &mut Peer, got: &mut Vec<ControlMsg>| {
            while let Some(m) = p.recv(T) {
                let ack = matches!(m, ControlMsg::NotifyEpochAck { .. });
                got.push(m);
                if ack {
                    return;
                }
            }
        };
        p.send(ControlMsg::NotifyEpoch { epoch: 3 });
        until_ack(&mut p, &mut got);
        p.send(ControlMsg::NotifyEpoch { epoch: 3 });
        until_ack(&mut p, &mut got);
        p.send(ControlMsg::NotifyEpoch { epoch: 2 });
        let _ = p.closed_within(T);
        let _ = acks_tx.send(got);
    });
    let l = local();
    l.svc
        .known()
        .add(known_entry(&key.public(), fr.addr))
        .unwrap()
        .unwrap();
    let svc_name = crate::relay::watch_key_service();
    let name3 = notify_name(&key.key_id(), 3);
    let c = raw_client(&l, &fr, features::OFFERED & !features::ZSTD);
    assert!(c.closed_within(T), "an epoch below the stored one closes");
    assert!(l.wait_outcome(DialOutcome::EpochRefused));
    let got = acks.recv_timeout(T).unwrap();
    let n = got
        .iter()
        .filter(|m| matches!(m, ControlMsg::NotifyEpochAck { epoch: 3 }))
        .count();
    assert_eq!(n, 2, "{got:?}");
    assert_eq!(l.svc.known().epoch(&key.public()).unwrap(), Some(3));
    assert!(l.store.get(&svc_name, &name3).unwrap().is_some());
    fr.wait();
}

/// 6.5 item 1: an inner hello without `DEVICES` closes the connection
/// before anything reaches the remote daemon.
#[test]
fn an_inner_hello_without_devices_is_closed() {
    let key = Arc::new(Identity::generate().unwrap());
    let (seen_tx, seen) = channel::<Option<ControlMsg>>();
    let fr = fake_remote(Arc::clone(&key), move |p, _| {
        let _ = seen_tx.send(p.recv(T));
    });
    let l = local();
    let t = dial_through(&l.svc, tls_target(fr.addr, &key.public())).expect("dialled");
    let mut c = Peer::new(t);
    c.client_hello(features::ALL_V1 & !features::ZSTD);
    assert!(c.closed_within(T));
    // The fake never got a hello (it was the one that would answer it).
    let _ = seen.recv_timeout(T);
    assert!(l.wait_outcome(DialOutcome::BadHello));
}

/// 6.5 item 3: a handshake that presents the stored next key makes it the
/// only pin; `Dialed` names the key the client asked for.
#[test]
fn a_switched_daemon_is_reached_through_the_stored_next_key() {
    let old = Identity::generate().unwrap().public();
    let next = Arc::new(Identity::generate().unwrap());
    let fr = fake_remote(Arc::clone(&next), |p, _| {
        let _ = p.closed_within(T);
    });
    let l = local();
    let mut e = known_entry(&old, fr.addr);
    e.next_key = Some(next.public());
    l.svc.known().add(e).unwrap().unwrap();
    let t = dial_through(&l.svc, tls_target(fr.addr, &old)).expect("dialled with the old key");
    drop(t);
    let d = l.svc.known().load().unwrap().daemons[0].clone();
    assert_eq!(d.key, next.public());
    assert_eq!(d.next_key, None);
    fr.wait();
}

/// 7.9 step 2 against a scripted daemon: the learning connection sends
/// nothing at all.
#[test]
fn the_learning_connection_sends_nothing() {
    let key = Arc::new(Identity::generate().unwrap());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let k = Arc::clone(&key);
    let (tx, rx) = channel::<bool>();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let cfg = crabitty_session_tls::server_config(k as Arc<dyn KeySigner>).unwrap();
        let a = TlsTransport::accept_with(
            Duplex::tcp(s).unwrap(),
            cfg,
            PeerKind::Tls,
            Instant::now() + T,
            ConnPolicy::default(),
        )
        .unwrap();
        let mut t: Box<dyn Transport> = Box::new(a.transport);
        let mut b = [0u8; 1];
        let _ = tx.send(matches!(
            std::io::Read::read(&mut *t, &mut b),
            Ok(0) | Err(_)
        ));
    });
    let lo = local();
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[5; 16]);
    let m = pair_short(
        &lo,
        &crabitty_session_transport::format_endpoint(addr),
        &code,
        None,
    );
    assert_eq!(
        m,
        ControlMsg::PairViaCheck {
            daemon_key_id: key.key_id().0
        }
    );
    assert_eq!(rx.recv_timeout(T), Ok(true), "not one byte of plaintext");
}

/// 11.3 (J3): a pairing URI with `&j=` makes the dialler send `JoinFetch`
/// right after `Paired` on the same connection and hand the wrap, `j` and
/// the invitation id to the sync agent; without `&j=` nothing is fetched.
#[test]
fn a_join_secret_in_the_uri_fetches_the_wrap_after_paired() {
    for with_join in [true, false] {
        let key = Arc::new(Identity::generate().unwrap());
        let (fetched_tx, fetched) = channel::<Option<[u8; 16]>>();
        let ticket = crabitty_broker_client::Ticket::sign(&*key, 0, [0x44; 16], now_ms() + 60_000)
            .unwrap()
            .to_bytes()
            .to_vec();
        let sent = ticket.clone();
        let fr = fake_remote(Arc::clone(&key), move |mut p, _| {
            let Some(ControlMsg::PairRequest { .. }) = p.recv(T) else {
                return;
            };
            p.send(ControlMsg::Paired {
                role: DeviceRole::ReadWrite,
                daemon_name: "fake".into(),
                notify_epoch: 1,
                ticket: Some(sent),
            });
            match p.recv(Duration::from_secs(2)) {
                Some(ControlMsg::JoinFetch { inv_id }) => {
                    let _ = fetched_tx.send(Some(inv_id));
                    p.send(ControlMsg::JoinWrap {
                        wrap: vec![0xee; crabitty_pairing::JOIN_WRAP_LEN],
                    });
                }
                _ => {
                    let _ = fetched_tx.send(None);
                }
            }
        });
        let lo = local_with(|o| o.allow_plain_private = true);
        let adopted = Arc::new(Mutex::new(Vec::new()));
        {
            let adopted = Arc::clone(&adopted);
            lo.svc.set_join_sink(Arc::new(
                move |j: &[u8; 32], inv: &[u8; 16], wrap: &[u8]| {
                    adopted.lock().unwrap().push((*j, *inv, wrap.to_vec()));
                    Ok(())
                },
            ));
        }
        let inv_id = [0x5a; 16];
        let uri = crabitty_pairing::PairUri {
            daemon_key_id: key.key_id(),
            daemon_name: "fake".into(),
            endpoints: vec![crabitty_session_transport::format_endpoint(fr.addr)],
            broker: None,
            inv_id,
            secret: crabitty_pairing::Secret::new(&[3; 32]),
            expires_ms: now_ms() + 60_000,
            role: DRole::ReadWrite,
            join: with_join.then(|| crabitty_pairing::Secret::new(&[9; 32])),
        }
        .to_string();
        let m = pair_uri(&lo, &uri, None);
        assert!(matches!(m, ControlMsg::PairedVia { .. }), "{m:?}");
        fr.wait();
        // The `Paired` ticket is kept (17, J3) and an empty-ticket broker
        // target uses it.
        assert_eq!(
            lo.store
                .get(
                    &crate::relay::watch_key_service(),
                    &super::ticket_name(&key.key_id())
                )
                .unwrap(),
            Some(ticket.clone())
        );
        let t = lo.svc.inner.parse_target(&DialTarget::Broker {
            url: "ws://127.0.0.1:9/".into(),
            routing_id: [0x44; 16],
            daemon_key: key.public().sec1().to_vec(),
            ticket: Vec::new(),
        });
        assert!(t.is_ok(), "the stored ticket was found");
        let other = Identity::generate().unwrap();
        let t = lo.svc.inner.parse_target(&DialTarget::Broker {
            url: "ws://127.0.0.1:9/".into(),
            routing_id: [0x44; 16],
            daemon_key: other.public().sec1().to_vec(),
            ticket: Vec::new(),
        });
        assert!(
            matches!(t, Err(e) if e == "no broker ticket is stored for this daemon"),
            "no ticket for a daemon never paired"
        );
        if with_join {
            assert_eq!(fetched.recv_timeout(T), Ok(Some(inv_id)));
            assert_eq!(
                *adopted.lock().unwrap(),
                vec![([9; 32], inv_id, vec![0xee; crabitty_pairing::JOIN_WRAP_LEN])]
            );
        } else {
            assert_eq!(fetched.recv_timeout(T), Ok(None));
            assert!(adopted.lock().unwrap().is_empty());
        }
    }
}

// ------------------------------------------------------------------ through a real local daemon

/// The whole path through the connection layer's `Dial` hand-over: a
/// GUI-kind client asks its local test daemon to pair with `PairVia`, then
/// dials through it with session-client's `DialDialer` and lists the
/// remote daemon's sessions.
#[test]
fn a_client_pairs_and_dials_through_its_local_daemon() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let dev = Arc::new(Identity::generate().unwrap());
    let local = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        device_key: Some(dev.clone() as Arc<dyn KeySigner>),
        ..TestOptions::default()
    })
    .expect("local daemon");
    assert!(local.ports().dial.is_some(), "the daemon's dialler (J3)");
    let rkey = td.tls_key().unwrap();
    let t = crabitty_session_transport::connect_local(
        &local.endpoint(),
        crabitty_session_transport::Autostart::Never,
    )
    .expect("local socket");
    let mut c = crabitty_session_client::Connection::open(
        t,
        crabitty_session_client::HelloOptions::new(ClientKind::Gui, "dial-test"),
    )
    .expect("local hello");
    let paired = c
        .pair_via(
            &crabitty_session_client::PairTarget::Uri(crabitty_session_client::SecretText(
                inv.uri.clone(),
            )),
            "desk",
            Platform::Linux,
            None,
        )
        .expect("paired via the local daemon");
    assert!(
        matches!(paired, crabitty_session_client::PairedVia::Paired { daemon_key_id, .. } if daemon_key_id == rkey.key_id().0),
        "{paired:?}"
    );
    let dialer = DialDialer {
        local: local.endpoint(),
        target: tls_target(td.tls_addr().unwrap(), &rkey),
    };
    let mut remote_c = crabitty_session_client::Connection::dial(
        Arc::new(dialer),
        crabitty_session_client::HelloOptions::new(ClientKind::Gui, "dial-test"),
        crabitty_session_client::Timing::default(),
    )
    .expect("dialled through the local daemon");
    assert!(remote_c.list(false).expect("list").is_empty());
    // The local daemon's own connections are unaffected.
    assert!(c.list(false).is_ok());
}

/// Exit evidence of the row (22, "keystroke overhead"; not a gate): the
/// round trip of a ping through `Dial` + TLS against the same over a
/// direct TLS connection to the same daemon, on loopback. Prints p50 and
/// p95; run with `--ignored` on the benchmark machine.
#[test]
#[ignore = "a measurement, not a check"]
fn bench_ping_round_trip_through_dial() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let l = local();
    assert!(matches!(
        pair_uri(&l, &inv.uri, None),
        ControlMsg::PairedVia { .. }
    ));
    let rkey = td.tls_key().unwrap();
    let rtt = |c: &mut Peer| -> Vec<Duration> {
        let mut v = Vec::new();
        for i in 0..2000u64 {
            let t0 = Instant::now();
            c.send(ControlMsg::Ping { nonce: i });
            loop {
                match c.recv(T) {
                    Some(ControlMsg::Pong { nonce }) if nonce == i => break,
                    Some(_) => {}
                    None => panic!("no pong"),
                }
            }
            v.push(t0.elapsed());
        }
        v.sort();
        v
    };
    let pct = |v: &[Duration], p: usize| v[v.len() * p / 100];
    // Through Dial.
    let t = dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &rkey)).unwrap();
    let mut c = Peer::new(t);
    c.client_hello(features::OFFERED & !features::ZSTD);
    let _ = c.recv(T);
    let via = rtt(&mut c);
    drop(c);
    // Direct TLS with the same device key.
    let sock = std::net::TcpStream::connect(td.tls_addr().unwrap()).unwrap();
    sock.set_nodelay(true).unwrap();
    let cfg = crabitty_session_tls::client_config(
        l.dev.clone() as Arc<dyn KeySigner>,
        crabitty_session_tls::PinnedKeys::One(rkey),
    )
    .unwrap();
    let tls = TlsTransport::connect_with(
        Duplex::tcp(sock).unwrap(),
        cfg,
        PeerKind::Tls,
        Instant::now() + T,
        ConnPolicy::default(),
    )
    .unwrap();
    let mut d = Peer::new(Box::new(tls));
    d.client_hello(features::OFFERED & !features::ZSTD);
    let _ = d.recv(T);
    let direct = rtt(&mut d);
    eprintln!(
        "ping round trip: through Dial p50 {:?} p95 {:?}; direct TLS p50 {:?} p95 {:?}; overhead p50 {:?} p95 {:?}",
        pct(&via, 50),
        pct(&via, 95),
        pct(&direct, 50),
        pct(&direct, 95),
        pct(&via, 50).saturating_sub(pct(&direct, 50)),
        pct(&via, 95).saturating_sub(pct(&direct, 95)),
    );
}

// ------------------------------------------------------------------ stop

/// A dial through `l` to `td` spliced with a raw client that has its
/// inner `ServerHello`, with the remote listener counting it.
fn live_dial(l: &Local, td: &TestDaemon) -> Peer {
    let rkey = td.tls_key().unwrap();
    let t = dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &rkey)).expect("dialled");
    let mut c = Peer::new(t);
    c.client_hello(features::OFFERED & !features::ZSTD);
    assert!(
        matches!(c.recv(T), Some(ControlMsg::ServerHello { .. })),
        "the remote daemon's hello through the splice"
    );
    let listener = td.tls_listener_ref().unwrap();
    assert!(wait_until(|| listener.live_connections() == 1));
    c
}

/// The dialler's stop (the daemon's stop path): a live splice ends on
/// both sides within the deadline, its threads are joined, and later
/// `Dial` and `PairVia` requests are refused.
#[test]
fn the_stop_ends_live_dials_on_both_sides_and_refuses_later_ones() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let l = local();
    assert!(matches!(
        pair_uri(&l, &inv.uri, None),
        ControlMsg::PairedVia { .. }
    ));
    let c = live_dial(&l, &td);
    assert_eq!(l.svc.active(), 1);
    let started = Instant::now();
    assert!(
        l.svc.stop(started + DIAL_STOP_WAIT),
        "every dial ended in time"
    );
    assert!(started.elapsed() < DIAL_STOP_WAIT);
    assert_eq!(l.svc.active(), 0, "the dial's thread ended");
    assert!(c.closed_within(T), "the local client sees the end");
    let listener = td.tls_listener_ref().unwrap();
    assert!(
        wait_until(|| listener.live_connections() == 0),
        "the remote daemon sees its side close"
    );
    assert!(l.wait_outcome(DialOutcome::Closed));
    // Later requests are refused at once.
    let rkey = td.tls_key().unwrap();
    match dial_through(&l.svc, tls_target(td.tls_addr().unwrap(), &rkey)) {
        Err(DialError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Failed);
            assert!(message.contains("stopping"), "{message}");
        }
        r => panic!("{:?}", r.err()),
    }
    let again = invite(&admin);
    assert_eq!(
        code_of(&pair_uri(&l, &again.uri, None)),
        Some(ErrorCode::Failed)
    );
    assert_eq!(listener.live_connections(), 0, "nothing was dialled");
    // Idempotent.
    assert!(l.svc.stop(Instant::now() + DIAL_STOP_WAIT));
}

/// A dial still in its TLS handshake (a remote that accepted the TCP
/// connection and never answers) is ended by the stop at once: the local
/// connection goes and the handshake does not run to its 10 s deadline.
#[test]
fn the_stop_ends_a_dial_still_in_its_handshake() {
    let l = local_with(|o| o.step = Duration::from_secs(30));
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let (accepted_tx, accepted) = channel();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = silent.accept() {
            // Read (the ClientHello) and never answered, until the
            // dialler closes it.
            let _ = accepted_tx.send(());
            let mut b = [0u8; 4096];
            while matches!(std::io::Read::read(&mut s, &mut b), Ok(n) if n > 0) {}
            let _ = accepted_tx.send(());
        }
    });
    let key = Identity::generate().unwrap().public();
    let svc = Arc::clone(&l.svc);
    let client = std::thread::spawn(move || dial_through(&svc, tls_target(addr, &key)).err());
    accepted.recv_timeout(T).expect("the dial connected");
    assert!(wait_until(|| l.svc.active() == 1));
    let started = Instant::now();
    assert!(l.svc.stop(started + T), "the dial ended");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the handshake was ended, not waited out: {:?}",
        started.elapsed()
    );
    assert_eq!(l.svc.active(), 0);
    // The client's local connection ended without `Dialed`.
    assert!(client.join().unwrap().is_some(), "no Dialed after the stop");
    // The outgoing connection is closed too.
    accepted
        .recv_timeout(T)
        .expect("the remote end saw the close");
}

/// The daemon's stop (the Phase 6 stop, then `Running::join`): a daemon
/// with a live dialled connection stops within the connection wait, the
/// dialled client sees the end, the remote daemon sees its side close,
/// the stopped dialler refuses `Dial`, and a new daemon binds the same
/// endpoint at once.
#[test]
fn a_stopping_daemon_ends_its_dialled_connections_and_frees_its_endpoint() {
    let td = remote();
    let admin = td.connect();
    let inv = invite(&admin);
    let root = crate::testing::private_root().expect("root");
    let dev = Arc::new(Identity::generate().unwrap());
    let opts = || TestOptions {
        scripted: true,
        services: true,
        device_key: Some(dev.clone() as Arc<dyn KeySigner>),
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    let local = TestDaemon::start_with(opts()).expect("local daemon");
    let endpoint = local.endpoint();
    let connect = || {
        crabitty_session_transport::connect_local(
            &endpoint,
            crabitty_session_transport::Autostart::Never,
        )
        .expect("local socket")
    };
    let mut c = crabitty_session_client::Connection::open(
        connect(),
        crabitty_session_client::HelloOptions::new(ClientKind::Gui, "dial-test"),
    )
    .expect("local hello");
    let paired = c
        .pair_via(
            &crabitty_session_client::PairTarget::Uri(crabitty_session_client::SecretText(
                inv.uri.clone(),
            )),
            "desk",
            Platform::Linux,
            None,
        )
        .expect("paired via the local daemon");
    assert!(
        matches!(paired, crabitty_session_client::PairedVia::Paired { .. }),
        "{paired:?}"
    );
    drop(c);
    let rkey = td.tls_key().unwrap();
    let t = DialDialer {
        local: endpoint.clone(),
        target: tls_target(td.tls_addr().unwrap(), &rkey),
    }
    .dial_through_within(connect(), T)
    .expect("dialled through the local daemon");
    let mut dialled = Peer::new(t);
    dialled.client_hello(features::OFFERED & !features::ZSTD);
    assert!(matches!(
        dialled.recv(T),
        Some(ControlMsg::ServerHello { .. })
    ));
    let listener = td.tls_listener_ref().unwrap();
    assert!(wait_until(|| listener.live_connections() == 1));
    let dial = local.ports().dial.clone().expect("the daemon's dialler");

    let started = Instant::now();
    local.stop();
    // Without the dialler's stop the connection wait would run out (5 s).
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stopped in {:?}",
        started.elapsed()
    );
    assert!(dialled.closed_within(T), "the dialled client sees the end");
    assert!(
        wait_until(|| listener.live_connections() == 0),
        "the remote daemon sees its side close"
    );
    // The stopped dialler refuses.
    let (a, b) = UnixStream::pair().unwrap();
    dial.dial(
        &peer(PeerKind::Local),
        tls_target(td.tls_addr().unwrap(), &rkey),
        Box::new(Pipe {
            s: b,
            peer: peer(PeerKind::Local),
        }),
    );
    let mut a = Pipe {
        s: a,
        peer: peer(PeerKind::Local),
    };
    let f = wire::read_frame(&mut a, MIN_MAX_FRAME).unwrap().unwrap();
    let m = wire::decode(&f.bytes, features::DEVICES, MIN_MAX_FRAME).unwrap();
    assert_eq!(code_of(&m), Some(ErrorCode::Failed), "{m:?}");
    // A new daemon binds the same endpoint at once.
    let next = TestDaemon::start_with(opts()).expect("a new daemon on the same endpoint");
    assert_eq!(next.endpoint().path, endpoint.path);
    drop(next);
    let _ = std::fs::remove_dir_all(&root);
}
