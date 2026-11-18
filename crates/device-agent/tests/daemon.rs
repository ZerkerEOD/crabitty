//! The device agent against the real daemon (mobile spec 20.1):
//! `sessiond`'s `TestDaemon` with its device registry and its TLS listener
//! on loopback, real TLS 1.3 with raw public keys. Pairing by URI and by
//! short code (with a host name for the address, 7.2), connecting and
//! listing sessions over the session-client library, a wrong code, a key
//! known at the endpoint under another key (`Exists`), a key change kept
//! in the file.
//!
//! `TestDaemon` is a dev-dependency only: the phone library's graph
//! (`cargo tree -e normal,build` of the mobile core crate) does not reach
//! sessiond.

#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, KeyId, KeySigner, MemoryKeyStore};
use hermitty_device_agent::{AgentConfig, AgentError, DeviceAgent, Route, RoutePref};
use hermitty_pairing::{KnownDaemon, KnownDaemons, Platform, Role};
use hermitty_session_client::{Connection, HelloOptions};
use hermitty_session_proto::msg::{ClientKind, ControlMsg, DeviceRole, InviteVia};
use hermitty_sessiond::listen::{NetLimits, Rate};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, private_root};

const T: Duration = Duration::from_secs(20);

fn soon() -> Instant {
    Instant::now() + T
}

fn daemon() -> TestDaemon {
    let r = Rate {
        per_minute: 600,
        burst: 200,
    };
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(NetLimits {
            per_addr_handshakes: r,
            per_addr_unpaired: r,
            ..NetLimits::default()
        }),
        ..TestOptions::default()
    })
    .expect("test daemon")
}

struct Inv {
    inv_id: [u8; 16],
    secret: [u8; 32],
    uri: String,
}

fn invite(admin: &TestConn, role: DeviceRole) -> Inv {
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
            ..
        } => Inv {
            inv_id,
            secret,
            uri,
        },
        m => panic!("{m:?}"),
    }
}

struct Phone {
    agent: DeviceAgent,
    device: Arc<Identity>,
    state: PathBuf,
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.state);
    }
}

fn phone() -> Phone {
    let state = private_root().expect("state directory");
    let device = Arc::new(Identity::generate().expect("device key"));
    let agent = DeviceAgent::new(
        AgentConfig {
            state_dir: state.clone(),
            platform: Platform::Android,
            device_name: "agent phone".into(),
            broker_policy: hermitty_broker_client::AddressPolicy::default(),
            connect_step: Duration::from_secs(4),
        },
        device.clone() as Arc<dyn KeySigner>,
        Arc::new(MemoryKeyStore::default()),
    )
    .expect("agent");
    Phone {
        agent,
        device,
        state,
    }
}

fn mobile_hello() -> HelloOptions {
    HelloOptions::new(ClientKind::Mobile, "agent test")
}

#[test]
fn pairs_by_uri_then_connects_and_lists_sessions() {
    let td = daemon();
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let p = phone();
    let out = p.agent.pair_uri(&inv.uri, true, soon()).expect("paired");
    assert_eq!(out.role, Role::ReadWrite);
    assert!(out.join.is_none(), "the invitation had no j");
    let key = td.tls_key().expect("listener key");
    assert_eq!(out.daemon.key, key);
    // The daemon's registry has this device with its name and platform.
    let reg = td.device_service().expect("registry").registry();
    let e = reg.lookup(&p.device.key_id()).expect("registered");
    assert_eq!((e.platform, e.role), (Platform::Android, Role::ReadWrite));
    assert_eq!(e.name, "agent phone");
    // K_notify of the pairing epoch is stored; no hosted route, no ticket.
    assert!(
        p.agent
            .k_notify(&key.key_id(), out.daemon.notify_epoch)
            .is_some()
    );
    assert_eq!(p.agent.ticket_expiry(&key.key_id()), None);
    // Connect and use it as an ordinary paired connection.
    let c = p
        .agent
        .connect(&key.key_id(), RoutePref::Auto, None, soon())
        .expect("connected");
    assert_eq!(c.route, Route::Direct(td.tls_addr().unwrap()));
    let mut conn = Connection::open(c.transport, mobile_hello()).expect("hello");
    assert!(conn.list(false).expect("sessions").is_empty());
    // Nothing to renew without a hosted route.
    assert!(
        !p.agent
            .renew_ticket_if_due(&key.key_id(), &mut conn, 0)
            .unwrap()
    );
    drop(conn);
    // The invitation is burned: the same URI pairs nothing again.
    let q = phone();
    assert!(matches!(
        q.agent.pair_uri(&inv.uri, false, soon()),
        Err(AgentError::Refused(_))
    ));
}

#[test]
fn pairs_by_short_code_with_a_host_name() {
    let td = daemon();
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadOnly);
    let (prefix, secret16) = hermitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = hermitty_pairing::short_code_encode(prefix, &secret16);
    let addr = td.tls_addr().expect("listener");
    let typed = format!("localhost:{}", addr.port());
    let p = phone();
    // Step 1: the fingerprint the user compares; the daemon learns nothing.
    let id = p.agent.pair_check(&typed, &code, soon()).expect("checked");
    assert_eq!(KeyId(id), td.tls_key().unwrap().key_id());
    let reg = td.device_service().expect("registry");
    assert!(reg.registry().lookup(&p.device.key_id()).is_none());
    // Step 2.
    let out = p
        .agent
        .pair_short(&typed, &code, id, soon())
        .expect("paired");
    assert_eq!(out.role, Role::ReadOnly);
    assert_eq!(out.daemon.endpoints, vec![typed]);
    assert!(reg.registry().lookup(&p.device.key_id()).is_some());
    let c = p
        .agent
        .connect(&KeyId(id), RoutePref::DirectOnly, None, soon())
        .expect("connected by name");
    let conn = Connection::open(c.transport, mobile_hello()).expect("hello");
    assert_eq!(
        conn.server().role_ceiling,
        hermitty_session_proto::msg::Role::ReadOnly
    );
}

#[test]
fn a_wrong_short_code_is_refused() {
    let td = daemon();
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let (prefix, _) = hermitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = hermitty_pairing::short_code_encode(prefix, &[0x11; 16]);
    let addr = td.tls_addr().unwrap().to_string();
    let p = phone();
    let id = p.agent.pair_check(&addr, &code, soon()).unwrap();
    assert_eq!(
        p.agent.pair_short(&addr, &code, id, soon()).unwrap_err(),
        AgentError::Refused("the host refused the pairing".into())
    );
    assert!(p.agent.known().unwrap().daemons.is_empty());
}

/// Writes a known-daemons file naming `key` at `endpoint`.
fn plant(p: &Phone, key: &hermitty_crypto::PublicKey, endpoint: String) {
    let mut d = KnownDaemon::new(key.clone(), "planted".into(), Role::ReadWrite);
    d.endpoints = vec![endpoint];
    d.notify_epoch = 1;
    KnownDaemons { daemons: vec![d] }
        .save(&p.state.join("device").join("daemons.json"))
        .expect("planted file");
}

#[test]
fn a_daemon_known_under_another_key_is_exists_and_a_changed_key_is_kept() {
    let td = daemon();
    let admin = td.connect();
    let addr = td.tls_addr().unwrap().to_string();
    let p = phone();
    let other = Identity::generate().unwrap().public();
    plant(&p, &other, addr.clone());
    // Pairing with the daemon now at that endpoint: refused before the
    // proof is sent.
    let inv = invite(&admin, DeviceRole::ReadWrite);
    assert_eq!(
        p.agent.pair_uri(&inv.uri, false, soon()).unwrap_err(),
        AgentError::Exists
    );
    let reg = td.device_service().expect("registry").registry();
    assert!(reg.lookup(&p.device.key_id()).is_none());
    // Connecting to the planted key: the daemon presents its own key.
    assert_eq!(
        p.agent
            .connect(&other.key_id(), RoutePref::Auto, None, soon())
            .unwrap_err(),
        AgentError::KeyChanged
    );
    let d = p.agent.known().unwrap().daemons.remove(0);
    let mark = d.key_changed.expect("marked in the file");
    assert_eq!(mark.presented, Some(td.tls_key().unwrap().key_id()));
    // Forgetting it lets the user pair again.
    p.agent.forget(&other.key_id()).unwrap();
    let inv = invite(&admin, DeviceRole::ReadWrite);
    p.agent.pair_uri(&inv.uri, false, soon()).expect("paired");
}
