//! `DeviceLeave` (mobile spec 18.2, 18.3) against a real actor
//! (`TestDaemon`) with this service as its `DevicesPort`: the device that
//! asks gets `Done` and then its connection closes; its other connections
//! were closed before that `Done`; its key is unknown to the next
//! handshake, its broker tickets are denied, its `K_notify` entries are
//! gone; the access log has a `device_leave` record; `device.left` (not
//! `device.revoked`) is raised. Local and SSH peers are told they are not
//! a paired device. The device's connections are in-process `TLS` peers as
//! in `revoke_tests`. Also: `KnownDaemons` refused on network and SSH
//! peers (18.2).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_broker_client::Ticket;
use crabitty_crypto::{Identity, KeyStore, MemoryKeyStore};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    BrokerState, ClientKind, ControlMsg, ErrorCode, Message, Platform, Role,
};
use crabitty_session_transport::PeerKind;

use super::*;
use crate::actor::Ports;
use crate::msg::{ActorMsg, BrokerPort, ConnId, ConnInfo, ConnPort, DevicesPort, StreamCmd};
use crate::testing::{TestDaemon, TestOptions};

const WAIT: Duration = Duration::from_secs(10);

/// A device connection as the actor sees it; remembers whether the other
/// connection was already closed when this one got `Done`.
struct Port {
    tx: Mutex<Sender<Message>>,
    closed: AtomicBool,
}

impl Port {
    fn new() -> (Arc<Self>, Receiver<Message>) {
        let (tx, rx) = channel();
        (
            Arc::new(Self {
                tx: Mutex::new(tx),
                closed: AtomicBool::new(false),
            }),
            rx,
        )
    }
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl ConnPort for Port {
    fn send(&self, m: Message) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self
                .tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(m)
                .is_ok()
    }
    fn stream(&self, _c: StreamCmd) {}
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct Broker {
    key: Identity,
    denied: Mutex<Vec<[u8; 16]>>,
}

impl BrokerPort for Broker {
    fn state(&self) -> BrokerState {
        BrokerState::Registered {
            routing_id: [3; 16],
        }
    }
    fn ticket(&self, _d: &KeyId) -> Option<(Ticket, String)> {
        let exp = crate::persist::now_ms() + 3_600_000;
        Some((
            Ticket::sign(&self.key, 0, [3; 16], exp).ok()?,
            "https://broker.example".into(),
        ))
    }
    fn deny(&self, tids: Vec<[u8; 16]>) {
        self.denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(tids);
    }
    fn reconfigure(&self, _c: &crabitty_config::Config) {}
    fn stop(&self) {}
}

#[derive(Default)]
struct Log(Mutex<Vec<DeviceLogRecord>>);

impl DeviceLog for Log {
    fn record(&self, r: DeviceLogRecord) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(r);
    }
}

fn control(rx: &Receiver<Message>, what: &str) -> ControlMsg {
    let until = Instant::now() + WAIT;
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Message::Control(c)) => return c,
            Ok(_) => {}
            Err(_) => panic!("no {what}"),
        }
    }
}

fn events_log_has(path: &std::path::Path, ty: &str) -> bool {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .any(|l| l.contains(&format!("\"type\":\"{ty}\"")))
}

#[test]
fn device_leave_answers_done_closes_denies_and_raises_device_left() {
    let dir = crate::testing::private_root().unwrap();
    let store = Arc::new(MemoryKeyStore::default());
    let log = Arc::new(Log::default());
    let mut o = DeviceOptions::new(
        dir.join("sessiond"),
        Some(store.clone() as Arc<dyn KeyStore>),
    );
    o.daemon_name = "host".into();
    o.tick = None;
    o.log = Some(log.clone());
    let svc = DeviceService::start(o);
    let broker = Arc::new(Broker {
        key: Identity::generate().unwrap(),
        denied: Mutex::new(Vec::new()),
    });
    svc.set_broker(broker.clone());
    let events_dir = dir.join("events");
    let events = crate::events::Events::start_with(
        crate::events::EventsConfig::new(
            events_dir.clone(),
            crabitty_notify::HostRef {
                id: "3f9c0a1e5b7d2c48".into(),
                label: "host".into(),
                tags: Vec::new(),
            },
            &crabitty_config::Config::default(),
            None,
        ),
        Arc::new(|_| {}),
        None,
        Box::new(|| false),
    )
    .unwrap();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            devices: Some(svc.clone() as Arc<dyn DevicesPort>),
            events: Some(events.clone()),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();

    // The device enrols over SSH (its `Paired` carries a broker ticket).
    let dev = Identity::generate().unwrap();
    let ssh = crabitty_session_transport::PeerInfo {
        kind: PeerKind::Ssh,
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
    };
    let ControlMsg::Nonce { nonce } =
        svc.answer(&ssh, ConnId(u64::MAX), ControlMsg::EnrollNonce, None)
    else {
        panic!("nonce")
    };
    let daemon_id = svc.inner.o.daemon_keys.current(false).unwrap().key_id();
    let m = crabitty_pairing::enroll_ssh_message(&nonce, &daemon_id, &dev.public());
    let paired = svc.answer(
        &ssh,
        ConnId(u64::MAX),
        ControlMsg::EnrollOverSsh {
            public: dev.public().sec1().to_vec(),
            name: "phone".into(),
            platform: Platform::Android,
            install_id: [1; 16],
            sig: dev.sign(&m).to_vec(),
        },
        None,
    );
    let ControlMsg::Paired {
        ticket: Some(ticket),
        ..
    } = paired
    else {
        panic!("{paired:?}")
    };
    let ticket = Ticket::from_bytes(&ticket).unwrap();
    let entry = svc.registry().lookup(&dev.key_id()).unwrap().clone();
    // A `K_notify` entry of its current epoch (10.2).
    let service = crate::relay::watch_key_service();
    let k_name = notify_name(&dev.key_id(), entry.notify_epoch);
    store.put(&service, &k_name, &[7; 32]).unwrap();

    // Two connections of the device, as LISTEN registers them.
    let h = td.handle().clone();
    let register = |port: Arc<Port>| {
        let conn = h.next_conn_id();
        h.register(
            conn,
            ConnInfo {
                port,
                kind: ClientKind::Mobile,
                features: features::OFFERED,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: device_peer(PeerKind::Tls, Some("100.64.0.9:5000".into()), &entry),
                exporter: None,
            },
        );
        conn
    };
    let (leaver, leaver_rx) = Port::new();
    let (other, _other_rx) = Port::new();
    let a = register(leaver.clone());
    let _b = register(other.clone());

    // A local client is not a paired device.
    let admin = td.connect();
    admin.send(ControlMsg::DeviceLeave);
    let refusal = admin.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            &refusal,
            ControlMsg::Error { code: ErrorCode::Invalid, message, .. }
                if message == "not a paired device"
        ),
        "{refusal:?}"
    );
    // Nor is an SSH peer (the registry's own refusal).
    assert!(matches!(
        svc.answer(&ssh, ConnId(u64::MAX), ControlMsg::DeviceLeave, None),
        ControlMsg::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    assert!(svc.lookup(&dev.public()).is_some(), "nothing was removed");

    // The device leaves on `a`.
    h.post(ActorMsg::Control(a, ControlMsg::DeviceLeave));
    let done = control(&leaver_rx, "Done");
    assert_eq!(done, ControlMsg::Done);
    // Its other connection was closed before this `Done` was written.
    assert!(other.is_closed(), "the other connection is still open");
    // This one closes right after.
    let until = Instant::now() + WAIT;
    while !leaver.is_closed() {
        assert!(Instant::now() < until, "the leaving connection stays open");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Nothing more reaches the device.
    assert!(
        leaver_rx
            .recv_timeout(Duration::from_millis(100))
            .map_or(true, |m| !matches!(m, Message::Control(ControlMsg::Done))),
        "a second Done"
    );

    // Forgotten, denied, purged, logged.
    assert_eq!(svc.lookup(&dev.public()), None);
    assert!(!svc.is_registered(&dev.key_id()));
    assert!(svc.ticket_denied(&ticket.ticket_id));
    assert!(
        broker
            .denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&ticket.ticket_id)
    );
    assert_eq!(store.get(&service, &k_name).unwrap(), None);
    let kinds: Vec<DeviceLogKind> = log
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|r| r.kind)
        .collect();
    assert!(kinds.contains(&DeviceLogKind::DeviceLeave), "{kinds:?}");
    assert!(!kinds.contains(&DeviceLogKind::Revoke), "{kinds:?}");
    assert_eq!(DeviceLogKind::DeviceLeave.as_str(), "device_leave");

    // `device.left`, never `device.revoked`.
    let events_log = events_dir.join("events.log");
    let until = Instant::now() + WAIT;
    while !events_log_has(&events_log, "device.left") {
        assert!(Instant::now() < until, "no device.left in the event log");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!events_log_has(&events_log, "device.revoked"));

    // A second leave from a forgotten connection changes nothing.
    h.post(ActorMsg::Control(a, ControlMsg::DeviceLeave));
    std::thread::sleep(Duration::from_millis(100));
    drop(admin);
    td.stop();
    events.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// Mobile spec 18.2: `KnownDaemons` is a local peer's request only; TLS,
/// broker and SSH connections are refused before any port is asked, and a
/// local client of a daemon with no dialler is told so (`Unsupported`).
#[test]
fn known_daemons_is_refused_on_network_and_ssh_peers() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .unwrap();
    let h = td.handle().clone();
    for (kind, device) in [
        (PeerKind::Tls, Some("ab".repeat(16))),
        (PeerKind::Broker, Some("cd".repeat(16))),
        (PeerKind::Ssh, None),
    ] {
        let (port, rx) = Port::new();
        let conn = h.next_conn_id();
        h.register(
            conn,
            ConnInfo {
                port,
                kind: ClientKind::Gui,
                features: features::OFFERED,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: crabitty_session_transport::PeerInfo {
                    kind,
                    admin: true,
                    pid: None,
                    uid: None,
                    bridge_addr: None,
                    device: device.map(|key_id| crabitty_session_transport::DeviceRef { key_id }),
                    role_ceiling: Role::ReadWrite,
                    scope: crabitty_session_transport::Scope::All,
                    account: None,
                    account_id: None,
                    integrity: None,
                },
                exporter: None,
            },
        );
        h.post(ActorMsg::Control(conn, ControlMsg::KnownDaemons));
        let answer = control(&rx, "the refusal");
        assert!(
            matches!(
                &answer,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{kind:?}: {answer:?}"
        );
    }
    let local = td.connect();
    local.send(ControlMsg::KnownDaemons);
    let answer = local.expect("an answer", |m| {
        matches!(
            m,
            ControlMsg::Error { .. } | ControlMsg::KnownDaemonsReply { .. }
        )
    });
    assert!(
        matches!(
            answer,
            ControlMsg::Error {
                code: ErrorCode::Unsupported,
                ..
            }
        ),
        "{answer:?}"
    );
    drop(local);
    td.stop();
}
