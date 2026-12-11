//! The listener against loopback (127.0.0.1, ports the OS picks), a fake
//! registry and a recording connection sink (supporter-services spec
//! 27.3, LISTEN's row): live reload, the pre-authentication and unpaired
//! limits, the handshake pool bound, the ClientHello cap, the per-device
//! bound, the unpaired path and its hello replay, the preamble guard and
//! the summaries.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_crypto::Identity;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorAbout, ErrorCode, RefuseReason, Role as ProtoRole,
};
use crabitty_session_proto::{FRAME_HEADER_LEN, features};
use crabitty_session_transport::{PeerKind, Role, Transport, preamble};

use super::testkit::{
    Deadline, FakeDevices, FakeSink, Served, client_hello, closed_within, frame, identity,
    pair_request, read_control, read_frame, send, tls_client, wait_until,
};
use super::{Listen, ListenConfig, ListenDeps, NetLimits, Rate};
use crate::msg::{AccessAction, AccessRecord};

const T: Duration = Duration::from_secs(5);

struct Rig {
    listen: Listen,
    daemon: Arc<Identity>,
    devices: Arc<FakeDevices>,
    served: Receiver<Served>,
    addr: SocketAddr,
}

impl Rig {
    fn new(limits: NetLimits) -> Self {
        Self::with(limits, FakeDevices::accepting())
    }

    fn with(limits: NetLimits, devices: Arc<FakeDevices>) -> Self {
        let daemon = identity();
        let (sink, served) = FakeSink::new();
        let listen = Listen::new(ListenDeps {
            daemon_key: daemon.clone(),
            devices: devices.clone(),
            sink,
            access: None,
            alert: None,
            log: Arc::new(|_: &str| {}),
            limits,
            clock: Arc::new(Instant::now),
        })
        .unwrap();
        listen.reconfigure(&loopback()).unwrap();
        let addr = listen.local_addr().unwrap();
        Self {
            listen,
            daemon,
            devices,
            served,
            addr,
        }
    }

    fn client(
        &self,
        device: &Arc<Identity>,
    ) -> Result<crabitty_session_tls::TlsTransport, crabitty_session_tls::TlsError> {
        tls_client(self.addr, device.clone(), self.daemon.public())
    }

    fn paired(&self) -> Arc<Identity> {
        let d = identity();
        self.devices.add(&d.public(), Role::ReadWrite, false);
        d
    }

    fn serve(&self) -> Served {
        self.served.recv_timeout(T).expect("a served connection")
    }
}

fn loopback() -> ListenConfig {
    ListenConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        allow_public: false,
    }
}

fn never(per_minute: u32, burst: u32) -> Rate {
    Rate { per_minute, burst }
}

#[test]
fn a_paired_device_is_served_with_its_peer_and_exporter() {
    let rig = Rig::new(NetLimits::default());
    let dev = identity();
    rig.devices.add(&dev.public(), Role::ReadOnly, true);
    let mut c = rig.client(&dev).unwrap();
    let mut s = rig.serve();
    let p = s.t.peer().clone();
    assert_eq!(p.kind, PeerKind::Tls);
    assert!(p.admin);
    assert_eq!(p.role_ceiling, Role::ReadOnly);
    assert_eq!(p.pid, None);
    assert_eq!(p.uid, None);
    assert_eq!(p.device.unwrap().key_id, dev.key_id().hex());
    let from = p.bridge_addr.unwrap();
    assert!(from.starts_with("127.0.0.1:"), "{from}");
    assert_eq!(
        s.exporter.exporter("pair v1", None),
        c.exporter("pair v1", None).ok()
    );
    // Bytes pass both ways.
    send(&mut c, b"0123456789").unwrap();
    let mut b = [0u8; 10];
    s.t.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"0123456789");
    send(&mut s.t, b"back").unwrap();
    let mut b = [0u8; 4];
    c.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"back");
    // Waited for: the handshake keeps an entry of its own for the
    // connection until it has handed it on, a moment after the sink has it.
    assert!(wait_until(T, || rig.listen.live_connections() == 1));
    drop(s);
    assert!(wait_until(T, || rig.listen.live_connections() == 0));
}

#[test]
fn a_bridge_preamble_on_a_network_connection_is_refused() {
    let rig = Rig::new(NetLimits::default());
    let dev = rig.paired();
    let mut c = rig.client(&dev).unwrap();
    let mut s = rig.serve();
    send(
        &mut c,
        &preamble::encode(Some("192.0.2.7 50022 198.51.100.1 22")),
    )
    .unwrap();
    let mut b = [0u8; 8];
    let _d = Deadline::arm(s.t.shutdown_handle(), T);
    let e = s.t.read_exact(&mut b).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(closed_within(c, T));
}

#[test]
fn an_unpaired_device_pairs_and_goes_on_with_its_hello_replayed() {
    let rig = Rig::new(NetLimits::default());
    let dev = identity();
    let mut c = rig.client(&dev).unwrap();
    let _d = Deadline::arm(c.shutdown_handle(), T);
    let hello = frame(client_hello(ClientKind::Mobile));
    send(&mut c, &hello).unwrap();
    match read_control(&mut c) {
        Some(ControlMsg::ServerHello {
            admin,
            role_ceiling,
            features: f,
            ..
        }) => {
            assert!(!admin);
            assert_eq!(role_ceiling, ProtoRole::ReadOnly);
            assert_ne!(f & features::DEVICES, 0);
        }
        other => panic!("{other:?}"),
    }
    send(&mut c, &frame(pair_request())).unwrap();
    assert!(matches!(
        read_control(&mut c),
        Some(ControlMsg::Paired { .. })
    ));
    let seen = rig.devices.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].peer.kind, PeerKind::Tls);
    assert!(!seen[0].peer.admin);
    assert_eq!(seen[0].peer.role_ceiling, Role::ReadOnly);
    assert_eq!(
        seen[0].peer.device.as_ref().unwrap().key_id,
        dev.key_id().hex()
    );
    assert_eq!(seen[0].exporter, c.exporter("pair v1", None).ok());
    // The registry got the full key the handshake proved (J2: the seam gap
    // of the key id alone is closed).
    assert_eq!(seen[0].key, dev.public());
    // The connection layer gets the connection with the paired peer and
    // reads the hello again.
    let mut s = rig.serve();
    assert_eq!(s.t.peer().role_ceiling, Role::ReadWrite);
    let _ds = Deadline::arm(s.t.shutdown_handle(), T);
    assert_eq!(read_frame(&mut s.t).unwrap(), hello);
    // Its own ServerHello is dropped; what follows reaches the device.
    let mut out = frame(ControlMsg::Done);
    out.extend(frame(ControlMsg::Pong { nonce: 9 }));
    // Written in two cuts, inside the first frame.
    send(&mut s.t, &out[..3]).unwrap();
    send(&mut s.t, &out[3..]).unwrap();
    assert_eq!(read_control(&mut c), Some(ControlMsg::Pong { nonce: 9 }));
    send(&mut c, &frame(ControlMsg::Ping { nonce: 4 })).unwrap();
    assert_eq!(read_control(&mut s.t), Some(ControlMsg::Ping { nonce: 4 }));
    assert_eq!(rig.listen.counters().unpaired_closed, 0);
}

#[test]
fn an_unpaired_connection_may_send_only_pair_request() {
    let rig = Rig::new(NetLimits::default());
    for m in [ControlMsg::DevicesList, ControlMsg::Ping { nonce: 1 }] {
        let mut c = rig.client(&identity()).unwrap();
        let _d = Deadline::arm(c.shutdown_handle(), T);
        send(&mut c, &frame(client_hello(ClientKind::Mobile))).unwrap();
        assert!(matches!(
            read_control(&mut c),
            Some(ControlMsg::ServerHello { .. })
        ));
        send(&mut c, &frame(m)).unwrap();
        assert_eq!(read_control(&mut c), Some(not_paired_error()));
        assert_eq!(read_control(&mut c), None, "closed");
    }
    // A frame before the hello closes too.
    let mut c = rig.client(&identity()).unwrap();
    let _d = Deadline::arm(c.shutdown_handle(), T);
    send(&mut c, &frame(pair_request())).unwrap();
    assert_eq!(read_control(&mut c), None);
    assert!(
        wait_until(T, || rig.listen.counters().unpaired_closed == 3),
        "{:?}",
        rig.listen.counters()
    );
    assert!(rig.devices.seen().is_empty());
    assert!(rig.served.try_recv().is_err());
}

fn not_paired_error() -> ControlMsg {
    ControlMsg::Error {
        code: ErrorCode::Forbidden,
        message: super::unpaired::NOT_PAIRED.into(),
        about: ErrorAbout::Request,
    }
}

/// A revoked key (removed from the registry) is told it is not paired, in
/// the same words as a key that was never paired: a reconnect's resuming
/// hello is refused `Forbidden`, and a fresh connection's first request
/// other than `PairRequest` gets `Error{Forbidden}`; then the connection
/// closes. Nothing reaches the connection layer.
#[test]
fn a_revoked_key_is_told_it_is_not_paired() {
    let rig = Rig::new(NetLimits::default());
    let dev = rig.paired();
    {
        let _c = rig.client(&dev).unwrap();
        let s = rig.serve();
        assert_eq!(s.t.peer().role_ceiling, Role::ReadWrite);
    }
    rig.devices.remove(&dev.public());
    let never = identity();
    for key in [&dev, &never] {
        let mut c = rig.client(key).unwrap();
        let _d = Deadline::arm(c.shutdown_handle(), T);
        let mut hello = client_hello(ClientKind::Mobile);
        if let ControlMsg::ClientHello { resume, .. } = &mut hello {
            *resume = true;
        }
        send(&mut c, &frame(hello)).unwrap();
        match read_control(&mut c) {
            Some(ControlMsg::Refused {
                reason: RefuseReason::Forbidden,
                message,
                ..
            }) => assert_eq!(message, super::unpaired::NOT_PAIRED),
            other => panic!("{other:?}"),
        }
        assert_eq!(read_control(&mut c), None, "closed");

        let mut c = rig.client(key).unwrap();
        let _d = Deadline::arm(c.shutdown_handle(), T);
        send(&mut c, &frame(client_hello(ClientKind::Mobile))).unwrap();
        assert!(matches!(
            read_control(&mut c),
            Some(ControlMsg::ServerHello { .. })
        ));
        send(&mut c, &frame(ControlMsg::ListSessions { dormant: true })).unwrap();
        assert_eq!(read_control(&mut c), Some(not_paired_error()));
        assert_eq!(read_control(&mut c), None, "closed");
    }
    assert!(
        wait_until(T, || rig.listen.counters().unpaired_closed == 4),
        "{:?}",
        rig.listen.counters()
    );
    assert!(rig.devices.seen().is_empty());
    assert!(rig.served.try_recv().is_err());
}

#[test]
fn a_refused_proof_closes_and_counts() {
    let rig = Rig::with(NetLimits::default(), Arc::new(FakeDevices::default()));
    let mut c = rig.client(&identity()).unwrap();
    let _d = Deadline::arm(c.shutdown_handle(), T);
    send(&mut c, &frame(client_hello(ClientKind::Mobile))).unwrap();
    assert!(read_control(&mut c).is_some());
    send(&mut c, &frame(pair_request())).unwrap();
    assert!(matches!(
        read_control(&mut c),
        Some(ControlMsg::Error { .. })
    ));
    assert_eq!(read_control(&mut c), None);
    assert!(
        wait_until(T, || {
            let k = rig.listen.counters();
            k.auth_failures == 1 && k.unpaired_closed == 1
        }),
        "{:?}",
        rig.listen.counters()
    );
    assert!(rig.served.try_recv().is_err());
}

#[test]
fn a_silent_unpaired_connection_is_closed_at_its_lifetime() {
    let rig = Rig::new(NetLimits {
        unpaired_lifetime: Duration::from_millis(300),
        ..NetLimits::default()
    });
    let c = rig.client(&identity()).unwrap();
    let at = Instant::now();
    assert!(closed_within(c, T));
    assert!(
        at.elapsed() >= Duration::from_millis(250),
        "{:?}",
        at.elapsed()
    );
    // Half a hello, then silence: the same.
    let mut c = rig.client(&identity()).unwrap();
    send(&mut c, &frame(client_hello(ClientKind::Mobile))[..5]).unwrap();
    assert!(closed_within(c, T));
    assert!(
        wait_until(T, || rig.listen.counters().unpaired_closed == 2),
        "{:?}",
        rig.listen.counters()
    );
}

#[test]
fn unpaired_connections_are_rate_limited_per_source() {
    let rig = Rig::new(NetLimits {
        per_addr_unpaired: never(0, 2),
        ..NetLimits::default()
    });
    for _ in 0..2 {
        let mut c = rig.client(&identity()).unwrap();
        let _d = Deadline::arm(c.shutdown_handle(), T);
        send(&mut c, &frame(client_hello(ClientKind::Mobile))).unwrap();
        assert!(matches!(
            read_control(&mut c),
            Some(ControlMsg::ServerHello { .. })
        ));
    }
    // The third from this address: closed after its handshake, unread.
    let mut c = rig.client(&identity()).unwrap();
    let _d = Deadline::arm(c.shutdown_handle(), T);
    let _ = send(&mut c, &frame(client_hello(ClientKind::Mobile)));
    assert_eq!(read_control(&mut c), None);
    assert!(
        wait_until(T, || rig.listen.counters().rate_limited == 1),
        "{:?}",
        rig.listen.counters()
    );
    // A paired device is not an unpaired connection.
    let dev = rig.paired();
    let _c = rig.client(&dev).unwrap();
    rig.serve();
}

#[test]
fn concurrent_unpaired_connections_are_bounded() {
    let rig = Rig::new(NetLimits {
        max_unpaired: 1,
        ..NetLimits::default()
    });
    let mut first = rig.client(&identity()).unwrap();
    let _d1 = Deadline::arm(first.shutdown_handle(), T);
    send(&mut first, &frame(client_hello(ClientKind::Mobile))).unwrap();
    assert!(read_control(&mut first).is_some(), "the first is in");
    let mut second = rig.client(&identity()).unwrap();
    let _d2 = Deadline::arm(second.shutdown_handle(), T);
    let _ = send(&mut second, &frame(client_hello(ClientKind::Mobile)));
    assert_eq!(read_control(&mut second), None);
    assert_eq!(rig.listen.counters().rate_limited, 1);
    // The first finishes; the place is free again.
    send(&mut first, &frame(pair_request())).unwrap();
    assert!(matches!(
        read_control(&mut first),
        Some(ControlMsg::Paired { .. })
    ));
    let mut third = rig.client(&identity()).unwrap();
    let _d3 = Deadline::arm(third.shutdown_handle(), T);
    send(&mut third, &frame(client_hello(ClientKind::Mobile))).unwrap();
    assert!(read_control(&mut third).is_some());
}

#[test]
fn handshakes_are_rate_limited_per_source_and_globally() {
    let rig = Rig::new(NetLimits {
        per_addr_handshakes: never(0, 3),
        ..NetLimits::default()
    });
    let dev = rig.paired();
    for _ in 0..3 {
        let _c = rig.client(&dev).unwrap();
        rig.serve();
    }
    assert!(rig.client(&dev).is_err(), "the fourth from this address");
    assert_eq!(rig.listen.counters().rate_limited, 1);

    let rig = Rig::new(NetLimits {
        global_handshakes: never(0, 2),
        ..NetLimits::default()
    });
    let dev = rig.paired();
    for _ in 0..2 {
        let _c = rig.client(&dev).unwrap();
        rig.serve();
    }
    assert!(rig.client(&dev).is_err(), "the third from anyone");
    assert_eq!(rig.listen.counters().rate_limited, 1);
}

#[test]
fn the_handshake_pool_is_bounded_and_stalled_handshakes_time_out() {
    let rig = Rig::new(NetLimits {
        max_handshakes: 2,
        handshake_timeout: Duration::from_millis(800),
        ..NetLimits::default()
    });
    // Two connections that never say anything hold the pool.
    let stalled: Vec<TcpStream> = (0..2)
        .map(|_| TcpStream::connect(rig.addr).unwrap())
        .collect();
    assert!(wait_until(T, || rig.listen.handshakes_running() == 2));
    // A third is closed at once, unread.
    let third = TcpStream::connect(rig.addr).unwrap();
    third.set_read_timeout(Some(T)).unwrap();
    let at = Instant::now();
    assert!(closed_within(third, T));
    assert!(
        at.elapsed() < Duration::from_millis(700),
        "{:?}",
        at.elapsed()
    );
    assert_eq!(rig.listen.handshakes_running(), 2);
    // The deadline frees the pool.
    for s in stalled {
        s.set_read_timeout(Some(T)).unwrap();
        assert!(closed_within(s, T));
    }
    assert!(wait_until(T, || rig.listen.handshakes_running() == 0));
    let k = rig.listen.counters();
    assert_eq!((k.rate_limited, k.auth_failures), (1, 2));
    let dev = rig.paired();
    let _c = rig.client(&dev).unwrap();
    rig.serve();
}

/// The stop ends a handshake and an unpaired connection in progress at
/// once (neither runs to its deadline) and returns after their threads
/// let go of them: the listener holds no socket afterwards.
#[test]
fn the_stop_ends_handshakes_and_unpaired_connections_in_progress() {
    let rig = Rig::new(NetLimits {
        handshake_timeout: Duration::from_secs(30),
        unpaired_lifetime: Duration::from_secs(30),
        ..NetLimits::default()
    });
    // A connection that never says anything: its handshake waits.
    let stalled = TcpStream::connect(rig.addr).unwrap();
    assert!(wait_until(T, || rig.listen.handshakes_running() == 1));
    // An unknown key: the unpaired path waits for its hello.
    let unpaired = rig.client(&identity()).unwrap();
    // The stalled handshake, and the unpaired connection's handshake
    // entry and its own.
    assert!(wait_until(T, || rig.listen.live_connections() == 3));
    let at = Instant::now();
    rig.listen.stop();
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
    assert_eq!(rig.listen.handshakes_running(), 0);
    assert_eq!(rig.listen.live_connections(), 0);
    stalled.set_read_timeout(Some(T)).unwrap();
    assert!(closed_within(stalled, T));
    assert!(closed_within(unpaired, T));
}

#[test]
fn a_client_hello_over_8_kib_is_closed() {
    let rig = Rig::new(NetLimits::default());
    let mut sock = TcpStream::connect(rig.addr).unwrap();
    sock.set_read_timeout(Some(T)).unwrap();
    // A handshake record announcing 16 KiB of ClientHello.
    sock.write_all(&[22, 3, 1, 0x40, 0x00, 1, 0, 0x3f, 0xfc])
        .unwrap();
    for _ in 0..9 {
        if sock.write_all(&[0u8; 1024]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed_within(sock, T));
    assert!(
        wait_until(T, || rig.listen.counters().auth_failures == 1),
        "{:?}",
        rig.listen.counters()
    );
    assert_eq!(rig.listen.handshakes_running(), 0);
}

#[test]
fn live_connections_per_device_key_are_bounded() {
    let rig = Rig::new(NetLimits {
        per_device: 2,
        ..NetLimits::default()
    });
    let dev = rig.paired();
    let _c1 = rig.client(&dev).unwrap();
    let s1 = rig.serve();
    let _c2 = rig.client(&dev).unwrap();
    let _s2 = rig.serve();
    let c3 = rig.client(&dev).unwrap();
    assert!(closed_within(c3, T));
    assert_eq!(rig.listen.counters().rate_limited, 1);
    // Another device is not affected; a slot comes back when one ends.
    let other = rig.paired();
    let _o = rig.client(&other).unwrap();
    rig.serve();
    drop(s1);
    let _c4 = rig.client(&dev).unwrap();
    rig.serve();
}

#[test]
fn the_listener_reloads_rebinds_and_closes() {
    let devices = FakeDevices::accepting();
    let daemon = identity();
    let (sink, served) = FakeSink::new();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let l2 = Arc::clone(&lines);
    let listen = Listen::new(ListenDeps {
        daemon_key: daemon.clone(),
        devices: devices.clone(),
        sink,
        access: None,
        alert: None,
        log: Arc::new(move |s: &str| l2.lock().unwrap().push(s.to_owned())),
        limits: NetLimits::default(),
        clock: Arc::new(Instant::now),
    })
    .unwrap();
    // Off by default.
    assert_eq!(listen.local_addr(), None);
    listen.reconfigure(&ListenConfig::default()).unwrap();
    assert_eq!(listen.local_addr(), None);
    // Enabled.
    listen.reconfigure(&loopback()).unwrap();
    let a1 = listen.local_addr().unwrap();
    // The same configuration again changes nothing.
    listen.reconfigure(&loopback()).unwrap();
    assert_eq!(listen.local_addr(), Some(a1));
    let dev = identity();
    devices.add(&dev.public(), Role::ReadWrite, false);
    let mut c1 = tls_client(a1, dev.clone(), daemon.public()).unwrap();
    let mut s1 = served.recv_timeout(T).unwrap();

    // A changed address: the new one listens, the old one is closed, the
    // established connection stays.
    let free = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    listen
        .reconfigure(&ListenConfig {
            address: Some(free),
            allow_public: false,
        })
        .unwrap();
    assert_eq!(listen.local_addr(), Some(free));
    assert!(TcpStream::connect(a1).is_err(), "the old address is closed");
    send(&mut s1.t, b"still").unwrap();
    let mut b = [0u8; 5];
    c1.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"still");
    let _c2 = tls_client(free, dev.clone(), daemon.public()).unwrap();
    let _s2 = served.recv_timeout(T).unwrap();

    // A rebind that fails keeps the listener and says why.
    let blocker = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = blocker.local_addr().unwrap();
    let e = listen
        .reconfigure(&ListenConfig {
            address: Some(busy),
            allow_public: false,
        })
        .unwrap_err();
    assert!(e.contains("still listening on"), "{e}");
    assert_eq!(listen.local_addr(), Some(free));
    assert!(listen.last_error().is_some());
    let _c3 = tls_client(free, dev.clone(), daemon.public()).unwrap();
    let _s3 = served.recv_timeout(T).unwrap();

    // A public address without the opt-in is refused before binding; the
    // loopback listener stays (the policy still allows it).
    let e = listen
        .reconfigure(&ListenConfig {
            address: Some("192.0.2.10:7443".parse().unwrap()),
            allow_public: false,
        })
        .unwrap_err();
    assert!(e.contains("allow_public_bind"), "{e}");
    assert_eq!(listen.local_addr(), Some(free));
    // Back to a good configuration clears the error.
    listen
        .reconfigure(&ListenConfig {
            address: Some(free),
            allow_public: false,
        })
        .unwrap();
    assert_eq!(listen.last_error(), None);

    // Disabled: the listener and every connection it accepted close.
    listen.reconfigure(&ListenConfig::default()).unwrap();
    assert_eq!(listen.local_addr(), None);
    assert!(TcpStream::connect(free).is_err());
    let _d = Deadline::arm(c1.shutdown_handle(), T);
    assert!(closed_within(c1, T));
    assert_eq!(listen.live_connections(), 0);
    let mut b = [0u8; 1];
    assert!(matches!(s1.t.read(&mut b), Ok(0) | Err(_)));
    let log = lines.lock().unwrap().join("\n");
    assert!(log.contains("listening on"), "{log}");
    assert!(log.contains("stopped listening"), "{log}");
    drop(blocker);
}

#[test]
fn config_maps_to_listen_config() {
    use crabitty_config::services::{PublicBind, SessiondListen};
    let off = SessiondListen::default();
    assert_eq!(
        ListenConfig::from_config(&off).unwrap(),
        ListenConfig::default()
    );
    let mut on = SessiondListen {
        enabled: true,
        address: "192.168.1.5:7443".into(),
        allow_public_bind: PublicBind::Refuse,
    };
    assert_eq!(
        ListenConfig::from_config(&on).unwrap().address,
        Some("192.168.1.5:7443".parse().unwrap())
    );
    on.allow_public_bind = PublicBind::Allow;
    assert!(ListenConfig::from_config(&on).unwrap().allow_public);
    on.address = String::new();
    assert!(ListenConfig::from_config(&on).is_err());
    on.address = "host:7443".into();
    assert!(ListenConfig::from_config(&on).is_err());
}

#[test]
fn failures_are_summarised_not_logged_one_by_one() {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let l2 = Arc::clone(&lines);
    let devices = FakeDevices::accepting();
    let (sink, _served) = FakeSink::new();
    let records = Arc::new(Mutex::new(Vec::<AccessRecord>::new()));
    let r = Arc::clone(&records);
    let listen = Listen::new(ListenDeps {
        daemon_key: identity(),
        devices,
        sink,
        access: Some(Arc::new(move |a| r.lock().unwrap().push(a))),
        alert: None,
        log: Arc::new(move |s: &str| l2.lock().unwrap().push(s.to_owned())),
        limits: NetLimits {
            per_addr_handshakes: never(0, 1),
            summary_every: Duration::from_millis(400),
            ..NetLimits::default()
        },
        clock: Arc::new(Instant::now),
    })
    .unwrap();
    listen.reconfigure(&loopback()).unwrap();
    let addr = listen.local_addr().unwrap();
    // One failed handshake, then many rate-limited connections.
    let s = TcpStream::connect(addr).unwrap();
    drop(s);
    for _ in 0..30 {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(T)).unwrap();
        assert!(closed_within(s, T));
    }
    assert!(
        wait_until(T, || {
            let k = listen.counters();
            k.auth_failures == 1 && k.rate_limited == 30
        }),
        "{:?}",
        listen.counters()
    );
    assert!(wait_until(T, || !records.lock().unwrap().is_empty()));
    std::thread::sleep(Duration::from_millis(900));
    let recs = records.lock().unwrap().clone();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].action, AccessAction::AuthFailureSummary);
    assert_eq!(recs[0].transport, PeerKind::Tls);
    assert_eq!(recs[0].bridge_addr, None);
    let d = recs[0].detail.as_deref().unwrap();
    assert!(d.contains("1 failed authentications"), "{d}");
    assert!(d.contains("30 rate-limited"), "{d}");
    assert!(!d.contains("127.0.0.1"), "{d}");
    // The log: the listening line and the one summary, nothing per peer.
    let log = lines.lock().unwrap().clone();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log.iter()
            .all(|l| !l.contains("127.0.0.1:") || l.contains("listening on"))
    );
}

/// The frame-header length the replay relies on.
#[test]
fn frames_have_an_eight_byte_header() {
    assert_eq!(FRAME_HEADER_LEN, 8);
}

#[test]
fn broker_connections_are_served_without_an_address_and_share_one_source() {
    use crabitty_session_tls::{ConnPolicy, Duplex, TlsTransport};

    use super::Origin;

    let rig = Rig::new(NetLimits {
        per_addr_unpaired: never(0, 1),
        ..NetLimits::default()
    });
    // Stands in for the broker link: its own socket, its own handshake.
    let side = TcpListener::bind("127.0.0.1:0").unwrap();
    let side_addr = side.local_addr().unwrap();
    let cfg = crabitty_session_tls::server_config(rig.daemon.clone()).unwrap();
    let accept_one = |side: &TcpListener| {
        let (sock, _) = side.accept().unwrap();
        TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            Arc::clone(&cfg),
            PeerKind::Broker,
            Instant::now() + T,
            ConnPolicy::default(),
        )
        .unwrap()
    };
    let dev = rig.paired();
    let d2 = dev.clone();
    let pk = rig.daemon.public();
    let client = std::thread::spawn(move || tls_client(side_addr, d2, pk).unwrap());
    rig.listen.serve_accepted(accept_one(&side), Origin::Broker);
    let _c = client.join().unwrap();
    let s = rig.serve();
    assert_eq!(s.t.peer().kind, PeerKind::Broker);
    assert_eq!(s.t.peer().bridge_addr, None);
    assert_eq!(s.t.peer().role_ceiling, Role::ReadWrite);
    // Unpaired through the broker: one source for the per-source table.
    for i in 0..2 {
        let pk = rig.daemon.public();
        let client = std::thread::spawn(move || {
            let mut c = tls_client(side_addr, identity(), pk).unwrap();
            let _d = Deadline::arm(c.shutdown_handle(), T);
            send(&mut c, &frame(client_hello(ClientKind::Mobile))).unwrap();
            read_control(&mut c)
        });
        let a = accept_one(&side);
        let listen = &rig.listen;
        // The first unpaired one waits for its PairRequest: let it time
        // out on the client's side by never sending one.
        std::thread::scope(|sc| {
            sc.spawn(|| listen.serve_accepted(a, Origin::Broker));
            let got = client.join().unwrap();
            if i == 0 {
                assert!(
                    matches!(got, Some(ControlMsg::ServerHello { .. })),
                    "{got:?}"
                );
            } else {
                assert_eq!(got, None, "the second unpaired from the broker");
            }
        });
    }
}

#[test]
fn the_service_loads_the_key_only_when_enabled_and_applies_changes_live() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crabitty_config::services::{PublicBind, SessiondListen};

    use super::{ListenService, ServiceDeps};

    let loads = Arc::new(AtomicUsize::new(0));
    let daemon = identity();
    let (sink, served) = FakeSink::new();
    let devices = FakeDevices::accepting();
    let l = Arc::clone(&loads);
    let d = daemon.clone();
    let svc = ListenService::start(
        Arc::new(move || {
            l.fetch_add(1, Ordering::SeqCst);
            let k: Arc<dyn crabitty_crypto::KeySigner> = d.clone();
            Ok(k)
        }),
        ServiceDeps {
            devices: Some(devices.clone()),
            sink,
            access: None,
            alert: None,
            log: Arc::new(|_: &str| {}),
        },
        &SessiondListen::default(),
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(loads.load(Ordering::SeqCst), 0, "off: no key loaded");
    assert_eq!(svc.local_addr(), None);
    let free = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let on = SessiondListen {
        enabled: true,
        address: free.to_string(),
        allow_public_bind: PublicBind::Refuse,
    };
    svc.reconfigure(&on);
    assert!(wait_until(T, || svc.local_addr() == Some(free)));
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    let dev = identity();
    devices.add(&dev.public(), Role::ReadWrite, false);
    let _c = tls_client(free, dev.clone(), daemon.public()).unwrap();
    let _s = served.recv_timeout(T).unwrap();
    // A public address without the opt-in: refused, the listener stays.
    svc.reconfigure(&SessiondListen {
        address: "203.0.113.5:7443".into(),
        ..on.clone()
    });
    assert_eq!(svc.local_addr(), Some(free));
    assert!(svc.status().unwrap().contains("allow_public_bind"));
    // Off.
    svc.reconfigure(&SessiondListen::default());
    assert_eq!(svc.local_addr(), None);
    assert_eq!(svc.status(), None);
    svc.stop();
    assert_eq!(loads.load(Ordering::SeqCst), 1);

    // Without a registry it never listens and says why.
    let (sink, _served) = FakeSink::new();
    let svc = ListenService::start(
        Arc::new(|| Err("must not be asked".into())),
        ServiceDeps {
            devices: None,
            sink,
            access: None,
            alert: None,
            log: Arc::new(|_: &str| {}),
        },
        &on,
    );
    assert!(wait_until(T, || svc
        .status()
        .is_some_and(|s| s.contains("registry"))));
    assert_eq!(svc.local_addr(), None);
}

/// A key that did not load (a locked key store at start) and a taken
/// address (a live-upgraded daemon whose predecessor still holds the port)
/// are tried again on the retry timer.
#[test]
fn a_failed_key_load_and_a_taken_port_are_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crabitty_config::services::{PublicBind, SessiondListen};

    use super::{ListenService, ServiceDeps};

    let daemon = identity();
    let (sink, _served) = FakeSink::new();
    let devices = FakeDevices::accepting();
    let blocker = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = blocker.local_addr().unwrap();
    let loads = Arc::new(AtomicUsize::new(0));
    let l = Arc::clone(&loads);
    let d = daemon.clone();
    let svc = ListenService::start_with_retry(
        Arc::new(move || {
            // The first load fails (the key store was locked).
            if l.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("the key store is locked".into());
            }
            let k: Arc<dyn crabitty_crypto::KeySigner> = d.clone();
            Ok(k)
        }),
        ServiceDeps {
            devices: Some(devices),
            sink,
            access: None,
            alert: None,
            log: Arc::new(|_: &str| {}),
        },
        &SessiondListen {
            enabled: true,
            address: taken.to_string(),
            allow_public_bind: PublicBind::Refuse,
        },
        Duration::from_millis(100),
    );
    assert!(
        wait_until(T, || loads.load(Ordering::SeqCst) >= 2),
        "the key load was retried"
    );
    // Loaded, but the port is taken: not listening yet.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(svc.local_addr(), None);
    drop(blocker);
    assert!(
        wait_until(T, || svc.local_addr() == Some(taken)),
        "bound once free"
    );
    svc.stop();
}
