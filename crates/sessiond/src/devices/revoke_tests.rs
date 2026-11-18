//! The revocation property (supporter-services spec 23.2 and 4.4; the
//! WP-DEVICES exit evidence): for random interleavings of attach, input,
//! other requests and `DeviceRevoke`, once the revocation is acknowledged
//! (`Done` reaches the admin) no input from the revoked device reaches a
//! pane, no request of it is processed, its connection is closed, its key
//! is unknown to the next handshake and its broker tickets are denied.
//!
//! Runs against a real actor (`TestDaemon` with scripted panes) with this
//! service as its `DevicesPort`, so the revocation callback is the one the
//! actor registers (`ActorMsg::DeviceRevoked`). The device's connection is
//! an in-process `TLS` peer (no socket: what LISTEN would register after a
//! handshake, without the exporter).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_broker_client::Ticket;
use hermitty_crypto::{Identity, KeyStore, MemoryKeyStore};
use hermitty_session_proto::features;
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{
    BrokerState, ClientKind, ControlMsg, Message, Platform, SessionTarget,
};
use hermitty_session_transport::PeerKind;

use super::*;
use crate::actor::Ports;
use crate::msg::{ActorMsg, BrokerPort, ConnId, ConnInfo, ConnPort, DevicesPort, StreamCmd};
use crate::testing::{TestDaemon, TestOptions, attach_params};

const WAIT: Duration = Duration::from_secs(10);

/// The device's connection as the actor sees it.
struct Port {
    tx: Mutex<Sender<Message>>,
    closed: AtomicBool,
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
    fn reconfigure(&self, _c: &hermitty_config::Config) {}
    fn stop(&self) {}
}

/// A small deterministic generator for the interleavings.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn wait_for(rx: &Receiver<Message>, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
    let until = Instant::now() + WAIT;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Message::Control(c)) if f(&c) => return c,
            Ok(_) => {}
            Err(_) => panic!("no {what}"),
        }
    }
}

/// The tokens `<n>` found in a pane's input.
fn tokens(b: &[u8]) -> Vec<u64> {
    String::from_utf8_lossy(b)
        .split('<')
        .filter_map(|t| t.strip_suffix('>').and_then(|n| n.parse().ok()))
        .collect()
}

fn case(seed: u64, strict: bool) {
    let dir = crate::testing::private_root().unwrap();
    let store = Arc::new(MemoryKeyStore::default());
    let clock = Arc::new(AtomicU64::new(crate::persist::now_ms()));
    let mut o = DeviceOptions::new(dir.clone(), Some(store as Arc<dyn KeyStore>));
    o.daemon_name = "host".into();
    o.tick = None;
    o.clock = {
        let c = clock.clone();
        Arc::new(move || c.load(Ordering::SeqCst))
    };
    let svc = DeviceService::start(o);
    let broker = Arc::new(Broker {
        key: Identity::generate().unwrap(),
        denied: Mutex::new(Vec::new()),
    });
    svc.set_broker(broker.clone());
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            devices: Some(svc.clone() as Arc<dyn DevicesPort>),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    let admin = td.connect();

    // The device enrols over SSH (its `Paired` carries a broker ticket).
    let dev = Identity::generate().unwrap();
    let ssh = hermitty_session_transport::PeerInfo {
        kind: PeerKind::Ssh,
        admin: true,
        pid: None,
        uid: None,
        bridge_addr: None,
        device: None,
        role_ceiling: hermitty_session_proto::msg::Role::ReadWrite,
    };
    let ControlMsg::Nonce { nonce } =
        svc.answer(&ssh, ConnId(u64::MAX), ControlMsg::EnrollNonce, None)
    else {
        panic!("nonce")
    };
    let daemon_id = svc.inner.o.daemon_keys.current(false).unwrap().key_id();
    let m = hermitty_pairing::enroll_ssh_message(&nonce, &daemon_id, &dev.public());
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

    // A session for the device to type into.
    admin.send(ControlMsg::NewSession {
        name: Some("s".into()),
        launch: Launch::default(),
        size: None,
        attach: None,
    });
    let ControlMsg::Created { session, .. } =
        admin.expect("Created", |m| matches!(m, ControlMsg::Created { .. }))
    else {
        unreachable!()
    };

    // The device's TLS connection, as LISTEN registers it after the
    // handshake and the registry lookup.
    assert!(svc.lookup(&dev.public()).is_some());
    let entry = svc.registry().lookup(&dev.key_id()).unwrap().clone();
    let (tx, rx) = channel();
    let port = Arc::new(Port {
        tx: Mutex::new(tx),
        closed: AtomicBool::new(false),
    });
    let h = td.handle().clone();
    let conn = h.next_conn_id();
    h.register(
        conn,
        ConnInfo {
            port: port.clone(),
            kind: ClientKind::Mobile,
            features: features::OFFERED,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_version: hermitty_vt_core::snapshot::SAVED_STATE_VERSION,
            peer: device_peer(PeerKind::Tls, Some("100.64.0.9:5000".into()), &entry),
            exporter: None,
        },
    );

    let mut rng = Rng(seed | 1);
    let revoke_at = 1 + rng.below(30);
    let mut attached = false;
    let mut pane = None;
    let mut accepted = Vec::new();
    let mut sent = false;
    let mut done = false;
    let mut step = 0u64;
    while step < 60 || !done {
        assert!(step < 100_000, "no Done for the revoke");
        if step == revoke_at {
            admin.send(ControlMsg::DeviceRevoke {
                key_id: dev.key_id().0,
            });
            sent = true;
        }
        if sent && !done {
            while let Some(c) = admin.recv_control(Duration::ZERO) {
                if c == ControlMsg::Done {
                    done = true;
                }
            }
        }
        match rng.below(4) {
            0 if !attached => {
                h.post(ActorMsg::Control(
                    conn,
                    ControlMsg::Attach {
                        target: SessionTarget::Id(session),
                        params: attach_params(80, 24),
                    },
                ));
                attached = true;
                if !sent || step < revoke_at {
                    // Before the revoke: the attach must succeed.
                    if let ControlMsg::Attached { panes, .. } = wait_for(&rx, "Attached", |m| {
                        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
                    }) {
                        pane = Some(panes[0].pane);
                    }
                }
            }
            0 | 1 => {
                if let Some(p) = pane {
                    let ok = match h.input_target(conn, p) {
                        Ok(target) => {
                            h.note_input(conn);
                            target.write(format!("<{step}>").into_bytes());
                            true
                        }
                        Err(_) => false,
                    };
                    assert!(
                        !(strict && ok && done),
                        "seed {seed}: input accepted after the revoke's Done"
                    );
                    if ok {
                        accepted.push(step);
                    }
                }
            }
            2 => {
                h.post(ActorMsg::Control(
                    conn,
                    ControlMsg::ListSessions { dormant: false },
                ));
            }
            _ => std::thread::sleep(Duration::from_micros(rng.below(2000))),
        }
        step += 1;
    }

    // After the acknowledgement: nothing from the device is processed.
    assert!(
        port.closed.load(Ordering::Acquire),
        "seed {seed}: still open"
    );
    if let Some(p) = pane
        && strict
    {
        assert!(h.input_target(conn, p).is_err());
    }
    h.post(ActorMsg::Control(
        conn,
        ControlMsg::NewSession {
            name: Some("after".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        },
    ));
    std::thread::sleep(Duration::from_millis(200));
    admin.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } = admin.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    if strict {
        assert_eq!(
            sessions.len(),
            1,
            "seed {seed}: a revoked device's request ran"
        );
    }
    if let Some(p) = pane
        && strict
    {
        let seen = tokens(&td.scripts().written(p));
        assert!(
            seen.iter().all(|n| accepted.contains(n)),
            "seed {seed}: input that was never accepted reached the pane"
        );
    }
    // The next handshake finds no key; its ticket is denied.
    assert_eq!(svc.lookup(&dev.public()), None);
    assert!(svc.ticket_denied(&ticket.ticket_id));
    assert!(
        broker
            .denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&ticket.ticket_id)
    );
    drop(admin);
    td.stop();
    let _ = std::fs::remove_dir_all(dir);
}

fn cases(strict: bool) {
    let base: u64 = u64::from_le_bytes(hermitty_crypto::random().unwrap());
    eprintln!("revocation property: base seed {base}");
    for i in 0..24u64 {
        case(
            base.wrapping_add(i.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
            strict,
        );
    }
}

/// What holds with the actor as WP-0 built it: before the revoke is
/// answered the device's connection is closed, its key is unknown to the
/// next handshake and its tickets are denied.
#[test]
fn a_revoke_closes_forgets_and_denies_before_it_is_answered() {
    cases(false);
}

/// The full property of 23.2 (the WP-DEVICES exit evidence). It needs
/// the actor to forget the device's connections when it closes them
/// (`device_revoked` calling `conn_closed`), and the connection reader to
/// re-check its route under the table's lock before writing input: the
/// two diffs of the WP-DEVICES report (`actor-revoke.diff`,
/// `conn-input-after-revoke.diff`). Without them the actor still runs a
/// request the device's reader had decoded, and still routes its input,
/// after the admin got `Done`.
#[test]
#[ignore = "needs the actor change requested in the WP-DEVICES report"]
fn after_a_revoke_is_acknowledged_nothing_from_the_device_is_processed() {
    cases(true);
}
