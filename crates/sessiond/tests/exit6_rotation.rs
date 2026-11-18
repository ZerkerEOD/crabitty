//! Exit test 11, `exit_rotation` (supporter-services spec 23.5, 7.7 with
//! the J3 amendment on tickets): real daemons (`TestDaemon` with their
//! registries, identity loaders and TLS listeners on loopback), scripted
//! devices over real TLS 1.3, and the real Go broker for the hosted path.
//!
//! - **Device key rotation across two daemons.** Phase 6 has no
//!   `devices rotate-key` request (7.7, 16: "later"), so the test drives
//!   `RotateDeviceKey` **per daemon**, as the device, on a TLS connection
//!   authenticated by the old key to each daemon in turn; each registry
//!   then holds the new key with the same role, the old key is unpaired
//!   there, and the new key attaches and types.
//! - **Daemon key rotation.** `RotateDaemonKey { Begin }` from a local
//!   admin; the connected device verifies both signatures of the
//!   `DaemonRotation` and acknowledges; the other registered device never
//!   connects in the window; `Switch { force: false }` is refused,
//!   `Switch { force: true }` switches; the listener presents only the next
//!   key: the acknowledging device connects pinned to it, the device that
//!   missed the window fails closed ("daemon key changed").
//! - **The window runs out** (the registry's clock moved 30 days through
//!   `TestOptions.device_clock`): `Switch { force: false }` switches
//!   without every acknowledgement, and the device that never
//!   acknowledged fails closed.
//! - **The broker after the switch** (Go broker, `--authorizer static`):
//!   the link registers with a deposited tunnel grant for the old subject;
//!   a device's ticket works through the broker; after the switch every
//!   old ticket is refused, the link waits for a grant for the new
//!   subject, registers once one is deposited, and a ticket renewed over
//!   a direct connection (signed by the next key) reaches the daemon.
//!
//! Harness note: the test daemon's own TLS listener (`TestOptions::
//! tls_listen`) is built with a fixed key and is not rebuilt at a key
//! switch (`run_daemon` uses the reloading `ListenService`). So the daemon
//! key tests start a `ListenService` over the test daemon's actor, with the
//! daemon's one key loader, and register it as the wiring's listener: the
//! switch reloads it exactly as in the daemon. Pairing still goes through
//! the test daemon's own listener (both present the same key until the
//! switch).
//!
//! Not here: the device's own grants for the rotated subject (requested
//! by the grant agent of the desktop's daemon; covered by SERVICES' unit
//! tests); `RotationAck` through a dialled connection (DIAL's tests); the
//! relay re-enrolment after a switch (not built: spec 7.7 as amended at J4;
//! the relay has no route that moves an enrolment and its watches to a new
//! key).

#![cfg(unix)]

mod exit6_common;

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::{Duration, Instant};

use exit6_common::half_b::{self, GoProc, TempDir, Wire, hex, test_key, wait_for};
use exit6_common::{
    T, connect, daemon, daemon_key, fresh_device, invite, pair_by_uri, session, wait_until,
};
use hermitty_broker_client::{
    AddressPolicy, BrokerError, BrokerUrl, Ticket, connect_client, duplex,
};
use hermitty_crypto::{Identity, KeySigner, PublicKey};
use hermitty_grant::Service;
use hermitty_grant::testing::{Claims, TestGrantKey};
use hermitty_session_proto::msg::{
    BrokerState, ClientKind, ControlMsg, DeviceRole, ErrorCode, Role, RotationStep, ServiceKind,
    SessionTarget,
};
use hermitty_session_tls::{ConnPolicy, PinnedKeys, TlsError, TlsTransport};
use hermitty_session_transport::PeerKind;
use hermitty_sessiond::listen::{ActorSink, ListenService, ServiceDeps};
use hermitty_sessiond::msg::BrokerPort as _;
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions};

/// A free loopback port (the listener configuration cannot name port 0).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("a free port")
        .port()
}

/// A `ListenService` over the test daemon's actor with the daemon's one
/// key loader, registered as the wiring's listener so a key switch
/// rebuilds it with the next key (7.7), as `run_daemon` wires it.
fn reloading_listener(td: &TestDaemon) -> (Arc<ListenService>, SocketAddr) {
    let w = td.phase6().expect("wiring");
    let port = free_port();
    let svc = Arc::new(ListenService::start(
        w.key_loader(),
        ServiceDeps {
            devices: td.ports().devices.clone(),
            sink: Arc::new(ActorSink {
                handle: td.handle().clone(),
                server: Arc::new(hermitty_sessiond::conn::StreamServer::new(64)),
            }),
            access: None,
            alert: None,
            log: Arc::new(|_: &str| {}),
        },
        &hermitty_config::services::SessiondListen {
            enabled: true,
            address: format!("127.0.0.1:{port}"),
            ..Default::default()
        },
    ));
    assert!(w.listen.set(Arc::clone(&svc)).is_ok(), "no listener yet");
    let addr = wait_for("the reloading listener", T, || svc.local_addr());
    (svc, addr)
}

fn rotation(admin: &TestConn, step: RotationStep) -> ControlMsg {
    admin.send(ControlMsg::RotateDaemonKey { step });
    admin.expect("an answer", |m| {
        matches!(
            m,
            ControlMsg::DaemonKeyRotation { .. } | ControlMsg::Error { .. }
        )
    })
}

/// Waits until `Status` reports `n` acknowledgements.
fn wait_acked(admin: &TestConn, n: u32) {
    let end = Instant::now() + T;
    loop {
        if let ControlMsg::DaemonKeyRotation { acked, .. } = rotation(admin, RotationStep::Status)
            && acked == n
        {
            return;
        }
        assert!(Instant::now() < end, "no {n} acknowledgements");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Connects `dev` pinned to `pin`, retrying while the listener is being
/// rebuilt (a refused connection or the old key still answering), at most
/// [`T`].
fn connect_when_ready(addr: SocketAddr, dev: &Arc<Identity>, pin: &PublicKey) -> exit6_common::Net {
    let end = Instant::now() + T;
    loop {
        match connect(addr, dev, PinnedKeys::One(pin.clone())) {
            Ok(n) => return n,
            Err(e) => assert!(Instant::now() < end, "no connection to the next key: {e}"),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Begins a daemon key rotation; `n` (connected over `addr`'s listener)
/// verifies the announcement against `old` and acknowledges it. Returns
/// the next key.
fn begin_and_ack(admin: &TestConn, n: &mut exit6_common::Net, old: &PublicKey) -> PublicKey {
    let next_id = match rotation(admin, RotationStep::Begin) {
        ControlMsg::DaemonKeyRotation {
            current_key_id,
            next_key_id: Some(next),
            acked: 0,
            due: false,
            ..
        } => {
            assert_eq!(current_key_id, old.key_id().0);
            next
        }
        m => panic!("{m:?}"),
    };
    let (next_public, sig_old, sig_next) = match n.expect("DaemonRotation", |m| {
        matches!(m, ControlMsg::DaemonRotation { .. })
    }) {
        ControlMsg::DaemonRotation {
            next_public,
            sig_old,
            sig_next,
        } => (next_public, sig_old, sig_next),
        _ => unreachable!(),
    };
    let next = PublicKey::from_sec1(&next_public).expect("a P-256 point");
    assert_eq!(next.key_id().0, next_id);
    assert!(
        hermitty_pairing::daemon_rotation_verify(old, &next, &sig_old, &sig_next),
        "both keys signed the announcement"
    );
    assert!(!hermitty_pairing::daemon_rotation_verify(
        &next, old, &sig_old, &sig_next
    ));
    // The device keeps the next key as a second pin and says so.
    n.control(ControlMsg::RotationAck {
        next_key_id: next_id,
    });
    wait_acked(admin, 1);
    next
}

/// Device key rotation across two daemons. No single request rotates a
/// device's key on every daemon in Phase 6 (7.7: `devices rotate-key` is
/// left for later), so the device drives `RotateDeviceKey` per daemon on a
/// TLS connection its old key authenticates, with the new key's signature
/// over that daemon's key id, the old key id, the new point and this
/// connection's `rotate v1` exporter.
#[test]
fn a_device_key_rotates_on_each_daemon_it_is_paired_with() {
    let daemons = [daemon(), daemon()];
    let old = fresh_device();
    let new = fresh_device();
    let mut sessions = Vec::new();
    for (i, td) in daemons.iter().enumerate() {
        let admin = td.connect();
        let sid = session(&admin, &format!("work{i}"));
        let role = if i == 0 {
            DeviceRole::ReadWrite
        } else {
            DeviceRole::Admin
        };
        let (mut n, got) = pair_by_uri(td, &invite(&admin, role), &old);
        assert_eq!(got, role);
        // A signature for another daemon's key does not verify here.
        let exp = n
            .tls_exporter
            .exporter("rotate v1", None)
            .expect("exporter");
        let other = daemons[1 - i].tls_key().unwrap().key_id();
        let wrong =
            hermitty_pairing::rotate_device_message(&other, &old.key_id(), &new.public(), &exp);
        n.control(ControlMsg::RotateDeviceKey {
            new_public: new.public().sec1().to_vec(),
            sig_new: new.sign(&wrong).to_vec(),
        });
        let m = n.expect("an answer", |m| {
            matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
        });
        assert!(
            matches!(
                m,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{m:?}"
        );
        // The right one.
        let msg = hermitty_pairing::rotate_device_message(
            &n.peer_key.key_id(),
            &old.key_id(),
            &new.public(),
            &exp,
        );
        n.control(ControlMsg::RotateDeviceKey {
            new_public: new.public().sec1().to_vec(),
            sig_new: new.sign(&msg).to_vec(),
        });
        let m = n.expect("an answer", |m| {
            matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
        });
        assert_eq!(m, ControlMsg::Done, "daemon {i}");
        sessions.push((sid, role));
    }
    for (td, (sid, role)) in daemons.iter().zip(sessions) {
        // The registry swapped the entry: same role, new key only.
        let reg = td.device_service().unwrap().registry();
        assert_eq!(reg.lookup(&new.key_id()).map(|e| e.role), Some(role));
        assert!(reg.lookup(&old.key_id()).is_none());
        // The old key is an unpaired peer now.
        let addr = td.tls_addr().unwrap();
        let mut o = connect(addr, &old, PinnedKeys::One(daemon_key(td))).unwrap();
        let (adm, ceiling, _) = o.hello(ClientKind::Mobile);
        assert!(!adm && ceiling == Role::ReadOnly, "the old key is unpaired");
        o.control(ControlMsg::Attach {
            target: SessionTarget::Id(sid),
            params: hermitty_sessiond::testing::attach_params(80, 24),
        });
        assert!(o.closed_within(T), "the old key gets nothing");
        // The new key attaches and types.
        let mut n = connect(addr, &new, PinnedKeys::One(daemon_key(td))).unwrap();
        let (adm, ceiling, _) = n.hello(ClientKind::Mobile);
        assert_eq!(adm, role == DeviceRole::Admin);
        assert_eq!(ceiling, Role::ReadWrite);
        let pane = n.attach(SessionTarget::Id(sid));
        n.type_into(pane, b"rotated\r");
        assert!(wait_until(|| td.scripts().written(pane) == b"rotated\r"));
    }
}

/// Daemon key rotation (7.7): one device acknowledges the announced key
/// and is switched; the other registered device misses the window and
/// fails closed with "daemon key changed".
#[test]
fn a_daemon_key_switch_keeps_the_acknowledging_device_and_fails_the_other_closed() {
    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "rotate");
    let (_listen, addr) = reloading_listener(&td);
    let old = daemon_key(&td);
    let acker = fresh_device();
    let misser = fresh_device();
    for d in [&acker, &misser] {
        let (n, role) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), d);
        assert_eq!(role, DeviceRole::ReadWrite);
        drop(n);
    }
    // The acknowledging device is connected when the rotation begins.
    let mut n = connect(addr, &acker, PinnedKeys::One(old.clone())).unwrap();
    n.hello(ClientKind::Mobile);
    let next = begin_and_ack(&admin, &mut n, &old);
    // Not every registered device acknowledged: no switch without force.
    assert!(matches!(
        rotation(&admin, RotationStep::Switch { force: false }),
        ControlMsg::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    match rotation(&admin, RotationStep::Switch { force: true }) {
        ControlMsg::DaemonKeyRotation {
            current_key_id,
            next_key_id: None,
            ..
        } => assert_eq!(current_key_id, next.key_id().0),
        m => panic!("{m:?}"),
    }
    // The listener was rebuilt: its connections closed.
    assert!(n.closed_within(T), "the old key's connections close");
    // The acknowledging device reaches the next key (its second pin).
    let mut n = connect_when_ready(addr, &acker, &next);
    assert_eq!(n.peer_key, next);
    let (_, ceiling, _) = n.hello(ClientKind::Mobile);
    assert_eq!(ceiling, Role::ReadWrite, "still paired");
    let pane = n.attach(SessionTarget::Id(sid));
    n.type_into(pane, b"after switch\r");
    assert!(wait_until(
        || td.scripts().written(pane) == b"after switch\r"
    ));
    // The device that missed the window fails closed: never auto-accepted.
    match connect(addr, &misser, PinnedKeys::One(old.clone())) {
        Err(TlsError::KeyChanged { pinned, presented }) => {
            assert_eq!(pinned, old.key_id());
            assert_eq!(presented, next.key_id());
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("the old pin connected after the switch"),
    }
    match connect(addr, &misser, PinnedKeys::KeyId(old.key_id())) {
        Err(TlsError::KeyChanged { .. }) => {}
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("the old key id connected after the switch"),
    }
}

/// 7.7: the window runs out. With the registry's clock moved past the
/// 30-day window, `Switch { force: false }` switches although a registered
/// device never acknowledged, and that device fails closed with "daemon
/// key changed".
#[test]
fn a_daemon_key_switch_after_the_window_needs_no_force_and_the_misser_fails_closed() {
    let now = Arc::new(std::sync::atomic::AtomicU64::new(
        u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_millis(),
        )
        .expect("ms"),
    ));
    let clock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
    };
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(exit6_common::relaxed()),
        device_clock: Some(clock),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let admin = td.connect();
    let (_listen, addr) = reloading_listener(&td);
    let old = daemon_key(&td);
    let misser = fresh_device();
    let (n, _) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), &misser);
    drop(n);
    let next = match rotation(&admin, RotationStep::Begin) {
        ControlMsg::DaemonKeyRotation {
            next_key_id: Some(next),
            due: false,
            ..
        } => next,
        m => panic!("{m:?}"),
    };
    assert!(matches!(
        rotation(&admin, RotationStep::Switch { force: false }),
        ControlMsg::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    // Thirty days later.
    now.fetch_add(
        hermitty_sessiond::devices::ROTATION_WINDOW_MS,
        std::sync::atomic::Ordering::SeqCst,
    );
    assert!(matches!(
        rotation(&admin, RotationStep::Status),
        ControlMsg::DaemonKeyRotation { due: true, .. }
    ));
    match rotation(&admin, RotationStep::Switch { force: false }) {
        ControlMsg::DaemonKeyRotation {
            current_key_id,
            next_key_id: None,
            ..
        } => assert_eq!(current_key_id, next),
        m => panic!("{m:?}"),
    }
    let end = Instant::now() + T;
    loop {
        match connect(addr, &misser, PinnedKeys::One(old.clone())) {
            Err(TlsError::KeyChanged { pinned, presented }) => {
                assert_eq!(pinned, old.key_id());
                assert_eq!(presented.0, next);
                break;
            }
            // The listener is being rebuilt with the next key.
            Ok(_) | Err(_) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(_) => panic!("the old pin still connects after the switch"),
            Err(e) => panic!("{e}"),
        }
    }
}

// ------------------------------------------------------------- the broker

/// The Go broker with the `static` authorizer: registrations need a
/// tunnel grant signed by the returned key.
fn static_broker(test: &str) -> Option<(GoProc, TestGrantKey)> {
    let bin = match half_b::go_binary("broker") {
        Ok(b) => b,
        Err(why) => {
            half_b::skip(test, &why);
            return None;
        }
    };
    let dir = TempDir::new();
    let (seed, key) = half_b::grant_key_file(&dir.0);
    let creds = dir.0.join("credentials");
    half_b::write_private(
        &creds,
        format!(
            "{} exit6-rotation\n",
            hex(&hermitty_crypto::sha256(test_key().as_bytes()))
        )
        .as_bytes(),
    );
    let ready = dir.0.join("ready");
    let args = vec![
        "serve".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--grant-key".into(),
        key.into_os_string(),
        "--ready-file".into(),
        ready.clone().into_os_string(),
        "--log-ip=false".into(),
        "--upgrades-per-minute".into(),
        "0".into(),
        "--authorizer".into(),
        "static".into(),
        "--credentials".into(),
        creds.into_os_string(),
    ];
    Some((
        GoProc::start(&bin, args, dir, &ready),
        TestGrantKey::from_seed(&seed),
    ))
}

/// A tunnel grant for `sub`, valid for an hour.
fn tunnel_grant(k: &TestGrantKey, sub: &PublicKey) -> String {
    let now = half_b::now_ms() / 1000;
    k.sign(&Claims {
        svc: Service::Tunnel,
        sub: sub.key_id(),
        acct: [0x5e; 16],
        iat: now - 10,
        exp: now + 3600,
        lim: std::collections::BTreeMap::new(),
    })
}

/// `GrantNeeds` (the daemon key the grant must name) and the deposit.
fn deposit_tunnel_grant(admin: &TestConn, k: &TestGrantKey) -> PublicKey {
    admin.send(ControlMsg::GrantNeeds);
    let key = match admin.expect("GrantNeedsReply", |m| {
        matches!(
            m,
            ControlMsg::GrantNeedsReply { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::GrantNeedsReply { daemon_key, .. } => {
            PublicKey::from_sec1(&daemon_key).expect("daemon key")
        }
        m => panic!("{m:?}"),
    };
    admin.send(ControlMsg::GrantDeposit {
        service: ServiceKind::Tunnel,
        grant: tunnel_grant(k, &key),
    });
    let m = admin.expect("Done", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
    key
}

/// `TicketRenew` on a paired device's direct connection.
fn renew_ticket(n: &mut exit6_common::Net) -> (Ticket, BrokerUrl) {
    n.control(ControlMsg::TicketRenew);
    match n.expect("TicketIssued", |m| {
        matches!(
            m,
            ControlMsg::TicketIssued { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::TicketIssued { ticket, broker_url } => (
            Ticket::from_bytes(&ticket).expect("ticket"),
            BrokerUrl::parse(&broker_url, false).expect("broker URL"),
        ),
        m => panic!("{m:?}"),
    }
}

/// Whether the broker forwards `t` (the data socket is dropped).
fn broker_connect(url: &BrokerUrl, t: &Ticket) -> Result<(), BrokerError> {
    connect_client(
        url,
        t.routing_id,
        t,
        &AddressPolicy::default(),
        Instant::now() + T,
    )
    .map(drop)
}

/// The device's attach connection through the broker with `t`.
fn via_broker(url: &BrokerUrl, t: &Ticket, dev: &Arc<Identity>, pin: &PublicKey) -> Wire {
    let ws = connect_client(
        url,
        t.routing_id,
        t,
        &AddressPolicy::default(),
        Instant::now() + T,
    )
    .expect("the broker forwards the ticket");
    let cfg = hermitty_session_tls::client_config(
        dev.clone() as Arc<dyn KeySigner>,
        PinnedKeys::One(pin.clone()),
    )
    .expect("client config");
    let tls = TlsTransport::connect_with(
        duplex(ws).expect("duplex"),
        cfg,
        PeerKind::Broker,
        Instant::now() + T,
        ConnPolicy::default(),
    )
    .expect("inner TLS through the broker");
    Wire::over(Box::new(tls))
}

/// After a daemon key switch the broker link registers again (7.7, 8.3):
/// with a grant-checking broker it needs a tunnel grant for the new
/// subject, every ticket signed by the old key is refused, and a ticket
/// renewed after the switch reaches the daemon presenting the next key.
#[test]
fn the_broker_link_re_registers_with_a_new_grant_after_a_daemon_key_switch() {
    const TEST: &str = "the_broker_link_re_registers_with_a_new_grant_after_a_daemon_key_switch";
    let Some((go, grant_key)) = static_broker(TEST) else {
        return;
    };
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().unwrap()),
        net_limits: Some(exit6_common::relaxed()),
        broker_url: Some(go.url()),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let admin = td.connect();
    let sid = session(&admin, "hosted");
    let (_listen, addr) = reloading_listener(&td);
    let broker = td.phase6().unwrap().broker.clone().expect("broker link");
    // Registration with a tunnel grant for the current subject.
    let old = deposit_tunnel_grant(&admin, &grant_key);
    assert_eq!(old, daemon_key(&td));
    let rid = wait_for("registered with the old key's grant", T, || {
        match broker.state() {
            BrokerState::Registered { routing_id } => Some(routing_id),
            _ => None,
        }
    });
    let dev = fresh_device();
    let (n, _) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), &dev);
    drop(n);
    let mut n = connect(addr, &dev, PinnedKeys::One(old.clone())).unwrap();
    n.hello(ClientKind::Mobile);
    let (old_ticket, burl) = renew_ticket(&mut n);
    assert_eq!(old_ticket.routing_id, rid);
    assert!(old_ticket.verify(&old));
    {
        // The ticket works before the switch.
        let mut w = via_broker(&burl, &old_ticket, &dev, &old);
        w.hello(ClientKind::Mobile);
    }

    // Rotate and switch (the device acknowledges; it is the only one).
    let next = begin_and_ack(&admin, &mut n, &old);
    match rotation(&admin, RotationStep::Switch { force: false }) {
        ControlMsg::DaemonKeyRotation {
            current_key_id,
            next_key_id: None,
            ..
        } => assert_eq!(current_key_id, next.key_id().0),
        m => panic!("{m:?}"),
    }
    // No grant for the new subject yet: the link waits for one, and the
    // old key's ticket is refused.
    wait_for("the link waits for a grant for the new key", T, || {
        matches!(
            broker.state(),
            BrokerState::NeedsGrant | BrokerState::Refused { .. }
        )
        .then_some(())
    });
    assert!(
        broker_connect(&burl, &old_ticket).is_err(),
        "an old ticket reached the daemon"
    );
    // The grant for the new subject: the link registers again.
    let now_key = deposit_tunnel_grant(&admin, &grant_key);
    assert_eq!(now_key, next, "the grant agent names the new subject");
    wait_for("registered with the next key's grant", T, || {
        matches!(broker.state(), BrokerState::Registered { .. }).then_some(())
    });
    // Every ticket signed by the old key stays refused (7.7, J3).
    let refused = wait_for("the old ticket refused", T, || {
        match broker_connect(&burl, &old_ticket) {
            Err(BrokerError::Refused(s)) => Some(s),
            _ => None,
        }
    });
    assert_eq!(refused, 401);
    // A ticket renewed over a direct connection after the switch is
    // signed by the next key and reaches the daemon through the broker.
    let mut n = connect_when_ready(addr, &dev, &next);
    n.hello(ClientKind::Mobile);
    let (ticket, burl2) = renew_ticket(&mut n);
    assert_eq!(burl2, burl);
    assert!(ticket.verify(&next) && !ticket.verify(&old));
    let mut w = via_broker(&burl, &ticket, &dev, &next);
    let (_, ceiling, _) = w.hello(ClientKind::Mobile);
    assert_eq!(ceiling, Role::ReadWrite);
    let pane = w.attach(SessionTarget::Id(sid));
    w.type_into(pane, b"hosted after switch\r");
    assert!(wait_until(
        || td.scripts().written(pane) == b"hosted after switch\r"
    ));
    drop(w);
    drop(td);
    drop(go);
}
