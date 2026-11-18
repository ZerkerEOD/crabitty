//! The daemon key rotation trigger (supporter-services 7.7; decided at
//! J2): `RotateDaemonKey { Begin }` creates the next key and the actor sends
//! `DaemonRotation` to every connected device at once; each `RotationAck`
//! is recorded in `devices.json`; `Switch` happens only when every
//! registered device acknowledged (or the window passed), or when forced.
//! The request is refused on network connections.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, KeyStore, MemoryKeyStore};
use hermitty_session_proto::features;
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, ErrorCode, Message, Platform, RotationStep,
};
use hermitty_session_transport::PeerKind;

use super::*;
use crate::actor::Ports;
use crate::msg::{ActorMsg, ConnId, ConnInfo, ConnPort, DevicesPort, StreamCmd};
use crate::testing::{TestDaemon, TestOptions};

const WAIT: Duration = Duration::from_secs(10);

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

struct Rig {
    svc: Arc<DeviceService>,
    td: TestDaemon,
    dir: std::path::PathBuf,
}

fn rig() -> Rig {
    let dir = crate::testing::private_root().unwrap();
    let store = Arc::new(MemoryKeyStore::default());
    let mut o = DeviceOptions::new(dir.clone(), Some(store as Arc<dyn KeyStore>));
    o.daemon_name = "host".into();
    o.tick = None;
    let svc = DeviceService::start(o);
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            devices: Some(svc.clone() as Arc<dyn DevicesPort>),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    Rig { svc, td, dir }
}

/// Registers a device directly and connects it as a TLS peer (as LISTEN
/// hands it over): its id, connection and messages.
fn device(r: &Rig, name: &str) -> (Identity, ConnId, Receiver<Message>) {
    let dev = Identity::generate().unwrap();
    let admin = r.td.connect();
    admin.send(ControlMsg::DeviceAdd {
        public: dev.public().sec1().to_vec(),
        name: name.into(),
        platform: Platform::Linux,
        role: DeviceRole::ReadWrite,
    });
    admin.expect("Done", |m| *m == ControlMsg::Done);
    let entry = r.svc.registry().lookup(&dev.key_id()).unwrap().clone();
    let (tx, rx) = channel();
    let h = r.td.handle().clone();
    let conn = h.next_conn_id();
    h.register(
        conn,
        ConnInfo {
            port: Arc::new(Port {
                tx: Mutex::new(tx),
                closed: AtomicBool::new(false),
            }),
            kind: ClientKind::Mobile,
            features: features::OFFERED,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_version: hermitty_vt_core::snapshot::SAVED_STATE_VERSION,
            peer: device_peer(PeerKind::Tls, Some("100.64.0.9:5000".into()), &entry),
            exporter: None,
        },
    );
    (dev, conn, rx)
}

fn rotation(admin: &crate::testing::TestConn, step: RotationStep) -> ControlMsg {
    admin.send(ControlMsg::RotateDaemonKey { step });
    admin.expect("an answer", |m| {
        matches!(
            m,
            ControlMsg::DaemonKeyRotation { .. } | ControlMsg::Error { .. }
        )
    })
}

#[test]
fn begin_announces_acks_are_kept_and_switch_waits_unless_forced() {
    let r = rig();
    let admin = r.td.connect();
    let (_a, conn_a, rx_a) = device(&r, "a");
    let (_b, conn_b, rx_b) = device(&r, "b");
    let before = match rotation(&admin, RotationStep::Status) {
        ControlMsg::DaemonKeyRotation {
            current_key_id,
            next_key_id: None,
            devices: 2,
            due: false,
            ..
        } => current_key_id,
        m => panic!("{m:?}"),
    };

    // Begin: both connected devices get the DaemonRotation at once.
    let next = match rotation(&admin, RotationStep::Begin) {
        ControlMsg::DaemonKeyRotation {
            next_key_id: Some(n),
            acked: 0,
            due: false,
            ..
        } => n,
        m => panic!("{m:?}"),
    };
    let mut announced = None;
    for rx in [&rx_a, &rx_b] {
        let m = wait_for(rx, "DaemonRotation", |m| {
            matches!(m, ControlMsg::DaemonRotation { .. })
        });
        let ControlMsg::DaemonRotation { next_public, .. } = &m else {
            unreachable!()
        };
        let k = hermitty_crypto::PublicKey::from_sec1(next_public).unwrap();
        assert_eq!(k.key_id().0, next);
        announced = Some(m);
    }
    // Both keys signed it (7.7).
    let Some(ControlMsg::DaemonRotation {
        next_public,
        sig_old,
        sig_next,
    }) = announced
    else {
        unreachable!()
    };
    let old = r.svc.inner.o.daemon_keys.current(false).unwrap();
    assert!(hermitty_pairing::daemon_rotation_verify(
        &old.public(),
        &hermitty_crypto::PublicKey::from_sec1(&next_public).unwrap(),
        &sig_old,
        &sig_next
    ));

    // One device acknowledges: recorded in the file.
    let h = r.td.handle().clone();
    h.post(ActorMsg::Control(
        conn_a,
        ControlMsg::RotationAck { next_key_id: next },
    ));
    // `RotationAck` has no answer (6.4, 7.7; J3): the file shows it.
    let acked = |n: usize| {
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            let reg = hermitty_pairing::Registry::load(&r.dir.join(DEVICES_FILE)).unwrap();
            if reg.daemon_rotation.is_some_and(|d| d.acked.len() == n) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    assert!(acked(1), "the first acknowledgement is recorded");
    let reg = hermitty_pairing::Registry::load(&r.dir.join(DEVICES_FILE)).unwrap();
    assert_eq!(reg.daemon_rotation.unwrap().acked, vec![_a.key_id()]);
    while let Ok(m) = rx_a.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(
                m,
                Message::Control(ControlMsg::Done | ControlMsg::Error { .. })
            ),
            "no answer to RotationAck: {m:?}"
        );
    }
    assert!(matches!(
        rotation(&admin, RotationStep::Status),
        ControlMsg::DaemonKeyRotation {
            acked: 1,
            devices: 2,
            due: false,
            ..
        }
    ));

    // Not due: a switch without force is refused and changes nothing.
    assert!(matches!(
        rotation(&admin, RotationStep::Switch { force: false }),
        ControlMsg::Error {
            code: ErrorCode::Invalid,
            ..
        }
    ));
    // The other acknowledges: due; the switch goes through without force.
    h.post(ActorMsg::Control(
        conn_b,
        ControlMsg::RotationAck { next_key_id: next },
    ));
    assert!(acked(2), "the second acknowledgement is recorded");
    assert!(matches!(
        rotation(&admin, RotationStep::Status),
        ControlMsg::DaemonKeyRotation {
            acked: 2,
            due: true,
            ..
        }
    ));
    match rotation(&admin, RotationStep::Switch { force: false }) {
        ControlMsg::DaemonKeyRotation {
            next_key_id: None, ..
        } => {}
        m => panic!("{m:?}"),
    }
    // The key store now holds the next key as the identity.
    r.svc.inner.o.daemon_keys.current(false).unwrap();
    let stored = crate::devices::StoreKeys::new(r.svc.inner.o.key_store.clone())
        .current(false)
        .unwrap();
    assert_eq!(stored.key_id().0, next);
    assert_ne!(stored.key_id().0, before);
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn a_forced_switch_goes_through_before_every_device_acknowledged() {
    let r = rig();
    let admin = r.td.connect();
    let (_a, _conn, _rx) = device(&r, "a");
    let ControlMsg::DaemonKeyRotation {
        next_key_id: Some(next),
        ..
    } = rotation(&admin, RotationStep::Begin)
    else {
        panic!("begin")
    };
    // A second Begin for the same rotation keeps it.
    assert!(matches!(
        rotation(&admin, RotationStep::Begin),
        ControlMsg::DaemonKeyRotation { next_key_id: Some(n), .. } if n == next
    ));
    assert!(matches!(
        rotation(&admin, RotationStep::Switch { force: true }),
        ControlMsg::DaemonKeyRotation {
            next_key_id: None,
            ..
        }
    ));
    // Nothing to switch any more.
    assert!(matches!(
        rotation(&admin, RotationStep::Switch { force: true }),
        ControlMsg::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn a_device_connecting_during_a_rotation_gets_the_announcement() {
    let r = rig();
    let admin = r.td.connect();
    let ControlMsg::DaemonKeyRotation { .. } = rotation(&admin, RotationStep::Begin) else {
        panic!("begin")
    };
    let (_d, _conn, rx) = device(&r, "late");
    // The registration above is what LISTEN does after the handshake; the
    // actor's `Accepted` sends the announcement.
    wait_for(&rx, "DaemonRotation", |m| {
        matches!(m, ControlMsg::DaemonRotation { .. })
    });
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[test]
fn a_network_peer_cannot_rotate_the_daemon_key() {
    let r = rig();
    let (_d, conn, rx) = device(&r, "admin-phone");
    r.td.handle().post(ActorMsg::Control(
        conn,
        ControlMsg::RotateDaemonKey {
            step: RotationStep::Begin,
        },
    ));
    assert!(matches!(
        wait_for(&rx, "Error", |m| matches!(m, ControlMsg::Error { .. })),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(r.svc.state().registry.daemon_rotation.is_none());
    let _ = std::fs::remove_dir_all(&r.dir);
}
