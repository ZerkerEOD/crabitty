//! Exit test 5, `exit_pairing` (supporter-services spec 23.5; first run at
//! J2): a real daemon with its device registry (`devices.json`) and TLS
//! listener on loopback, and scripted devices over real TLS 1.3 with
//! mutual raw public keys:
//! - pairing by the pairing URI (key-id pin, proof bound to the TLS
//!   exporter) and by the short code (the fingerprint learned on a first
//!   connection that sends nothing, then the key-id pin and the short-form
//!   proof), each continuing as an attach connection that types into a
//!   pane and detaches;
//! - SSH-bootstrap pairing through the Phase 5 bridge preamble on the
//!   daemon's own socket registers an admin device;
//! - five wrong proofs burn the invitation; a proof replayed on another
//!   TLS connection fails (exporter binding); an unpaired connection that
//!   sends anything but `PairRequest` is closed;
//! - a wrong pin fails the handshake ("daemon key changed");
//! - an expired invitation pairs nothing over TLS (EXIT6: the daemon's
//!   real clock; the test waits for the invitation's own expiry, 30 s, the
//!   shortest `ttl_s`);
//! - an invitation with `join` end to end (EXIT6): the showing daemon's
//!   sync agent holds `K_sync` (a first round against an in-process sync
//!   server); the new desktop's local daemon pairs through `PairVia` with
//!   the URI, fetches the wrap on that connection and adopts the key; its
//!   next round brings the showing device's settings.

#![cfg(unix)]

mod exit6_common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use exit6_common::{
    T, connect, daemon, daemon_key, fresh_device, invite, pair_by_uri, session, wait_until,
};
use hermitty_session_client::fingerprint;
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, ErrorCode, Platform, Role, SessionTarget,
};
use hermitty_session_proto::{Decoder, Encoder, Limits, Message, features};
use hermitty_session_tls::{PinnedKeys, TlsError};
use hermitty_sessiond::testing::{TestDaemon, TestOptions};

#[test]
fn pairing_by_uri_attaches_types_and_detaches() {
    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "work");
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let dev = fresh_device();
    let (mut net, role) = pair_by_uri(&td, &inv, &dev);
    assert_eq!(role, DeviceRole::ReadWrite);
    // The registry holds it (4.2), written to `devices.json`.
    let reg = td.device_service().expect("registry").registry();
    let e = reg.lookup(&dev.key_id()).expect("registered");
    assert_eq!(e.role, DeviceRole::ReadWrite);
    assert_eq!(e.platform, Platform::Android);
    // The connection goes on as an attach connection.
    let pane = net.attach(SessionTarget::Id(sid));
    net.type_into(pane, b"echo paired\r");
    assert!(wait_until(|| td.scripts().written(pane) == b"echo paired\r"));
    net.control(ControlMsg::Detach);
    net.control(ControlMsg::Bye {
        reason: hermitty_session_proto::msg::ByeReason::Detach,
    });
    assert!(net.closed_within(T));
    // The invitation is burned: the same URI pairs nothing again.
    let other = fresh_device();
    let uri = hermitty_pairing::PairUri::parse(&inv.uri).unwrap();
    let mut n = connect(
        td.tls_addr().unwrap(),
        &other,
        PinnedKeys::KeyId(uri.daemon_key_id),
    )
    .unwrap();
    n.hello(ClientKind::Mobile);
    let proof = hermitty_pairing::pair_proof(
        uri.secret.as_bytes(),
        &uri.inv_id,
        &other.public(),
        &n.pair_exporter(),
    );
    assert!(matches!(
        n.pair_request(uri.inv_id, proof),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(n.closed_within(T));
}

#[test]
fn pairing_by_short_code_shows_the_fingerprint_first() {
    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "work");
    let inv = invite(&admin, DeviceRole::ReadWrite);
    // What the daemon shows: the short code and its key's fingerprint.
    let (prefix, secret16) = hermitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = hermitty_pairing::short_code_encode(prefix, &secret16);
    let shown = fingerprint(&daemon_key(&td).key_id().0);
    // The user types the code and the address.
    let (p, s) = hermitty_pairing::short_code_decode(&code).unwrap();
    let addr = td.tls_addr().unwrap();
    let dev = fresh_device();
    // First connection: learn the key, send nothing, close.
    let learned = {
        let n = connect(addr, &dev, PinnedKeys::Learn).unwrap();
        n.peer_key.key_id()
    };
    assert_eq!(fingerprint(&learned.0), shown, "the user compares");
    // Second connection: pinned by the confirmed key id; the short proof.
    let mut n = connect(addr, &dev, PinnedKeys::KeyId(learned)).unwrap();
    n.hello(ClientKind::Gui);
    let proof = hermitty_pairing::pair_proof_short(&s, p, &dev.public(), &n.pair_exporter());
    match n.pair_request(hermitty_pairing::short_inv_id(p), proof) {
        ControlMsg::Paired { role, .. } => assert_eq!(role, DeviceRole::ReadWrite),
        m => panic!("{m:?}"),
    }
    let pane = n.attach(SessionTarget::Id(sid));
    n.type_into(pane, b"ls\r");
    assert!(wait_until(|| td.scripts().written(pane) == b"ls\r"));
    n.control(ControlMsg::Detach);
}

#[test]
fn five_wrong_proofs_burn_the_invitation_and_proofs_are_bound_to_their_session() {
    let td = daemon();
    let admin = td.connect();
    let addr = td.tls_addr().unwrap();
    let pin = PinnedKeys::One(daemon_key(&td));

    // A proof computed on one TLS connection fails on another (7.3: the
    // exporter binds it); the invitation survives one failure.
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let dev = fresh_device();
    let a = connect(addr, &dev, pin.clone()).unwrap();
    let replayed =
        hermitty_pairing::pair_proof(&inv.secret, &inv.inv_id, &dev.public(), &a.pair_exporter());
    let mut b = connect(addr, &dev, pin.clone()).unwrap();
    b.hello(ClientKind::Mobile);
    assert!(matches!(
        b.pair_request(inv.inv_id, replayed),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(b.closed_within(T));
    drop(a);
    // Still pairable with a proof of its own session.
    let mut c = connect(addr, &dev, pin.clone()).unwrap();
    c.hello(ClientKind::Mobile);
    let good =
        hermitty_pairing::pair_proof(&inv.secret, &inv.inv_id, &dev.public(), &c.pair_exporter());
    assert!(matches!(
        c.pair_request(inv.inv_id, good),
        ControlMsg::Paired { .. }
    ));

    // Five wrong proofs burn a fresh invitation: the right proof then
    // fails too.
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let dev = fresh_device();
    for _ in 0..5 {
        let mut n = connect(addr, &dev, pin.clone()).unwrap();
        n.hello(ClientKind::Mobile);
        assert!(matches!(
            n.pair_request(inv.inv_id, [0x55; 32]),
            ControlMsg::Error { .. }
        ));
        assert!(n.closed_within(T));
    }
    let mut n = connect(addr, &dev, pin).unwrap();
    n.hello(ClientKind::Mobile);
    let good =
        hermitty_pairing::pair_proof(&inv.secret, &inv.inv_id, &dev.public(), &n.pair_exporter());
    assert!(matches!(
        n.pair_request(inv.inv_id, good),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(
        td.device_service()
            .unwrap()
            .registry()
            .lookup(&dev.key_id())
            .is_none()
    );
}

#[test]
fn an_unpaired_connection_may_send_only_pair_request() {
    let td = daemon();
    let addr = td.tls_addr().unwrap();
    let pin = PinnedKeys::One(daemon_key(&td));
    for c in [
        ControlMsg::DevicesList,
        ControlMsg::ListSessions { dormant: false },
        ControlMsg::DaemonInfo,
        ControlMsg::EnrollNonce,
    ] {
        let mut n = connect(addr, &fresh_device(), pin.clone()).unwrap();
        let (admin, ceiling, _) = n.hello(ClientKind::Mobile);
        assert!(!admin && ceiling == Role::ReadOnly);
        n.control(c.clone());
        assert!(n.closed_within(T), "{c:?}");
    }
}

#[test]
fn a_wrong_pin_fails_the_handshake() {
    let td = daemon();
    let addr = td.tls_addr().unwrap();
    let other = fresh_device().public();
    match connect(addr, &fresh_device(), PinnedKeys::One(other.clone())) {
        Err(TlsError::KeyChanged { pinned, presented }) => {
            assert_eq!(pinned, other.key_id());
            assert_eq!(presented, daemon_key(&td).key_id());
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("a wrong pin connected"),
    }
    assert!(matches!(
        connect(addr, &fresh_device(), PinnedKeys::KeyId(other.key_id())),
        Err(TlsError::KeyChanged { .. })
    ));
}

/// The SSH bootstrap (7.4) through the Phase 5 bridge: the bridge preamble
/// on the daemon's own socket makes the peer an SSH peer; the device signs
/// the enrolment nonce and is registered as admin, and its TLS connection
/// is then an admin connection.
#[test]
fn the_ssh_bootstrap_registers_an_admin_device() {
    let td = daemon();
    let dev = fresh_device();
    let mut s = UnixStream::connect(&td.socket).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let mut out =
        hermitty_session_transport::preamble::encode(Some("203.0.113.5 50000 192.0.2.1 22"))
            .to_vec();
    let mut enc = Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false);
    enc.encode(
        &Message::Control(ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit6".into(),
            client_kind: ClientKind::Ctl,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: hermitty_session_proto::DEFAULT_MAX_FRAME,
            resume: false,
        }),
        &mut out,
    )
    .unwrap();
    s.write_all(&out).unwrap();
    let mut dec = Decoder::new(Limits::default());
    assert!(matches!(
        next(&mut s, &mut dec),
        ControlMsg::ServerHello { admin: true, .. }
    ));
    // The daemon key, as the Phase 5 SSH client reads it.
    send(&mut s, ControlMsg::IdentityRequest);
    let ControlMsg::IdentityKey { key_id, .. } = next(&mut s, &mut dec) else {
        panic!("identity")
    };
    send(&mut s, ControlMsg::EnrollNonce);
    let ControlMsg::Nonce { nonce } = next(&mut s, &mut dec) else {
        panic!("nonce")
    };
    assert_eq!(key_id, daemon_key(&td).key_id().0);
    let m = hermitty_pairing::enroll_ssh_message(
        &nonce,
        &hermitty_crypto::KeyId(key_id),
        &dev.public(),
    );
    send(
        &mut s,
        ControlMsg::EnrollOverSsh {
            public: dev.public().sec1().to_vec(),
            name: "laptop".into(),
            platform: Platform::Linux,
            install_id: [3; 16],
            sig: dev.sign(&m).to_vec(),
        },
    );
    match next(&mut s, &mut dec) {
        ControlMsg::Paired { role, .. } => assert_eq!(role, DeviceRole::Admin),
        m => panic!("{m:?}"),
    }
    // Over TLS it is now an admin connection.
    let mut n = connect(
        td.tls_addr().unwrap(),
        &dev,
        PinnedKeys::One(daemon_key(&td)),
    )
    .unwrap();
    let (admin, ceiling, _) = n.hello(ClientKind::Gui);
    assert!(admin && ceiling == Role::ReadWrite);
    n.control(ControlMsg::DevicesList);
    match n.expect("Devices", |m| matches!(m, ControlMsg::Devices { .. })) {
        ControlMsg::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert!(devices[0].this_device);
        }
        _ => unreachable!(),
    }
}

fn next(s: &mut UnixStream, dec: &mut Decoder) -> ControlMsg {
    let mut b = [0u8; 65536];
    loop {
        if let Ok(Some(Message::Control(c))) = dec.next() {
            if let ControlMsg::ServerHello { features, .. } = &c {
                dec.set_features(*features);
            }
            return c;
        }
        let n = s.read(&mut b).expect("daemon answers");
        assert!(n > 0, "closed");
        dec.push(&b[..n]).unwrap();
    }
}

fn send(s: &mut UnixStream, c: ControlMsg) {
    let mut out = Vec::new();
    Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
        .encode(&Message::Control(c), &mut out)
        .unwrap();
    s.write_all(&out).unwrap();
}

/// An expired invitation (7.1) over TLS: after its `expires_ms` the right
/// proof on a fresh connection is refused and nothing is registered.
#[test]
fn an_expired_invitation_pairs_nothing() {
    use exit6_common::half_b::now_ms;
    let td = daemon();
    let admin = td.connect();
    admin.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s: 30,
        via: hermitty_session_proto::msg::InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    });
    let (inv_id, secret, expires_ms) = match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation {
            inv_id,
            secret,
            expires_ms,
            ..
        } => (inv_id, secret, expires_ms),
        m => panic!("{m:?}"),
    };
    assert!(expires_ms > now_ms() && expires_ms <= now_ms() + 30_000);
    // Wait for the invitation's own expiry (the daemon's clock is the
    // system clock): a deadline, not a guess.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while now_ms() <= expires_ms + 100 {
        assert!(
            std::time::Instant::now() < end,
            "the clock did not pass the expiry"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let dev = fresh_device();
    let mut n = connect(
        td.tls_addr().unwrap(),
        &dev,
        PinnedKeys::One(daemon_key(&td)),
    )
    .unwrap();
    n.hello(ClientKind::Mobile);
    let proof = hermitty_pairing::pair_proof(&secret, &inv_id, &dev.public(), &n.pair_exporter());
    assert!(matches!(
        n.pair_request(inv_id, proof),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(n.closed_within(T));
    assert!(
        td.device_service()
            .unwrap()
            .registry()
            .lookup(&dev.key_id())
            .is_none()
    );
}

/// An invitation with `join` (7.5, 11.3) end to end: the showing daemon's
/// sync agent holds `K_sync`; its invitation's URI carries `&j=`; the new
/// desktop's local daemon pairs with that URI through `PairVia`, fetches
/// the join wrap on the pairing connection and adopts the key (same
/// epoch); its next round applies the showing device's synced settings.
/// The sync server is the sync crate's in-process fake (the Go server runs
/// in exit test 9).
#[test]
fn an_invitation_with_join_hands_the_sync_key_to_the_new_desktop() {
    use std::sync::Arc;

    use exit6_common::half_b::SharedExchanges;
    use hermitty_crypto::KeySigner;
    use hermitty_session_client::{Connection, HelloOptions, PairTarget, PairedVia, SecretText};
    use hermitty_session_transport::{Autostart, connect_local};
    use hermitty_sync::testing::{Authorizer, FakeSyncServer};

    let server = Arc::new(FakeSyncServer::new(
        Arc::new(hermitty_relay_client::SystemClock::new()),
        Authorizer::None,
    ));
    let ex: Arc<dyn hermitty_sessiond::relay::Exchanges> = Arc::new(SharedExchanges(
        server.clone() as Arc<dyn hermitty_relay_client::Exchange>,
    ));
    let sync_cfg = "sync.enabled = true\nservices.sync = \"http://127.0.0.1:9\"\nnotify.default_rules = false\n";
    let shower = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().unwrap()),
        net_limits: Some(exit6_common::relaxed()),
        device_key: Some(fresh_device() as Arc<dyn KeySigner>),
        sync_exchanges: Some(ex.clone()),
        config_toml: format!("{sync_cfg}notify.long_command = \"17s\"\n"),
        ..TestOptions::default()
    })
    .expect("showing daemon");
    let admin = shower.connect();
    admin.send(ControlMsg::SyncNow);
    let m = admin.expect("SyncNow answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done, "the first round makes K_sync");
    admin.send(ControlMsg::SyncStatus);
    let epoch = match admin.expect("SyncStatusReply", |m| {
        matches!(m, ControlMsg::SyncStatusReply(_))
    }) {
        ControlMsg::SyncStatusReply(s) => s.epoch.expect("a key"),
        _ => unreachable!(),
    };
    admin.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s: 120,
        via: hermitty_session_proto::msg::InviteVia {
            tls: true,
            broker: false,
        },
        join: true,
    });
    let uri = match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation { uri, .. } => uri,
        m => panic!("{m:?}"),
    };
    let parsed = hermitty_pairing::PairUri::parse(&uri).expect("URI");
    assert!(parsed.join.is_some(), "the URI carries j");

    // The new desktop: its local daemon holds its device key.
    let joiner_key = fresh_device();
    let joiner = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        device_key: Some(joiner_key.clone() as Arc<dyn KeySigner>),
        sync_exchanges: Some(ex),
        config_toml: sync_cfg.into(),
        ..TestOptions::default()
    })
    .expect("joining daemon");
    let mut c = Connection::open(
        connect_local(&joiner.endpoint(), Autostart::Never).expect("local socket"),
        HelloOptions::new(ClientKind::Gui, "exit6"),
    )
    .expect("local hello");
    let paired = c
        .pair_via(
            &PairTarget::Uri(SecretText(uri)),
            "new desk",
            Platform::Linux,
            None,
        )
        .expect("paired via the local daemon");
    assert!(matches!(paired, PairedVia::Paired { .. }), "{paired:?}");
    assert!(
        shower
            .device_service()
            .unwrap()
            .registry()
            .lookup(&joiner_key.key_id())
            .is_some()
    );
    // The joiner holds the same key epoch, and its round brings the
    // showing device's settings.
    // (`SyncStatus` answers the last look's facts while a round runs, so
    // the check waits for the joiner's round to end.)
    let local = joiner.connect();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        local.send(ControlMsg::SyncStatus);
        let s = match local.expect("SyncStatusReply", |m| {
            matches!(m, ControlMsg::SyncStatusReply(_))
        }) {
            ControlMsg::SyncStatusReply(s) => s,
            _ => unreachable!(),
        };
        if s.epoch == Some(epoch) {
            break;
        }
        assert!(std::time::Instant::now() < end, "{s:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    local.send(ControlMsg::SyncNow);
    let m = local.expect("SyncNow answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
    let text = std::fs::read_to_string(joiner.root.join("config.toml")).unwrap();
    assert!(
        text.contains("17s"),
        "the shower's settings arrived: {text}"
    );
}
