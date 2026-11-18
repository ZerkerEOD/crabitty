//! Exit test 4, `exit_vpn_attach` (supporter-services spec 23.5; first run
//! at J2): the TLS listener on loopback of a real daemon with its registry;
//! devices paired by pairing URI as read-only, read-write and admin over
//! real TLS; the Phase 5 read-only enforcement points refuse input and
//! intents from the read-only device; admin-only requests (13.1, 4.3) are
//! refused for read-write; a revoked device's connection closes and it gets
//! nothing after; the public-bind refusal without the opt-in; `Dial` from a
//! GUI-kind client through its own local test daemon (6.5, EXIT6): the
//! local daemon pairs by the URI (`PairVia`), then splices a TLS
//! connection made with its device key, over which the client attaches
//! and types into the remote pane.
//!
//! Not here: channel data and grant prompts to a read-only device (the
//! plugin host in a test daemon has no plugin installed here; the
//! enforcement point is the Phase 5 one, unchanged, tested by
//! `exit_readonly_channel`).

#![cfg(unix)]

mod exit6_common;

use exit6_common::{
    T, connect, daemon, daemon_key, fresh_device, invite, pair_by_uri, session, wait_until,
};
use hermitty_session_proto::intent::Intent;
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, ErrorCode, InviteVia, Role, SessionTarget,
};
use hermitty_session_tls::PinnedKeys;
use hermitty_sessiond::listen::ListenConfig;
use hermitty_sessiond::testing::{TestDaemon, TestOptions};

fn forbidden(m: &ControlMsg) -> bool {
    matches!(
        m,
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    )
}

#[test]
fn roles_from_the_registry_bind_every_network_connection() {
    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "shared");
    // `DaemonInfo` names the listener's address for an admin (6.4, 13.4).
    admin.send(ControlMsg::DaemonInfo);
    match admin.expect("DaemonInfoReply", |m| {
        matches!(m, ControlMsg::DaemonInfoReply { .. })
    }) {
        ControlMsg::DaemonInfoReply {
            listen, counters, ..
        } => {
            assert_eq!(listen, td.tls_addr().map(|a| a.to_string()));
            assert!(counters.is_some());
        }
        _ => unreachable!(),
    }

    // Read-only: attaches and watches, never types or acts.
    let ro = fresh_device();
    let (mut n, role) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadOnly), &ro);
    assert_eq!(role, DeviceRole::ReadOnly);
    let pane = n.attach(SessionTarget::Id(sid));
    n.type_into(pane, b"rm -rf ~\r");
    n.control(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: Intent::ToggleTraySeen,
    });
    match n.expect("IntentResult", |m| {
        matches!(
            m,
            ControlMsg::IntentResult { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::IntentResult { outcome, .. } => assert_eq!(
            outcome,
            hermitty_session_proto::intent::IntentOutcome::Forbidden
        ),
        m => assert!(forbidden(&m), "{m:?}"),
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        td.scripts().written(pane).is_empty(),
        "no input from read-only"
    );
    // Its own registry entry only (4.3).
    n.control(ControlMsg::DevicesList);
    match n.expect("Devices", |m| matches!(m, ControlMsg::Devices { .. })) {
        ControlMsg::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert!(devices[0].this_device);
        }
        _ => unreachable!(),
    }

    // Read-write: types; admin-only requests are refused (13.1, 4.3).
    let rw = fresh_device();
    let (mut w, role) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), &rw);
    assert_eq!(role, DeviceRole::ReadWrite);
    let pane = w.attach(SessionTarget::Id(sid));
    w.type_into(pane, b"make\r");
    assert!(wait_until(|| td.scripts().written(pane) == b"make\r"));
    for c in [
        ControlMsg::InviteCreate {
            role: DeviceRole::ReadWrite,
            ttl_s: 60,
            via: InviteVia {
                tls: true,
                broker: false,
            },
            join: false,
        },
        ControlMsg::RelayStatus,
        ControlMsg::DeviceRevoke {
            key_id: ro.key_id().0,
        },
    ] {
        w.control(c.clone());
        let m = w.expect("an answer", |m| {
            matches!(
                m,
                ControlMsg::Error { .. }
                    | ControlMsg::Invitation { .. }
                    | ControlMsg::RelayStatusReply(_)
                    | ControlMsg::Done
            )
        });
        assert!(forbidden(&m), "{c:?}: {m:?}");
    }
    // `ServiceSet`, `EnrollNonce`, `RotateDaemonKey` never over a network
    // connection, whatever the role (6.6).

    // Admin: may invite.
    let ad = fresh_device();
    let (mut a, role) = pair_by_uri(&td, &invite(&admin, DeviceRole::Admin), &ad);
    assert_eq!(role, DeviceRole::Admin);
    a.control(ControlMsg::InviteCreate {
        role: DeviceRole::ReadOnly,
        ttl_s: 60,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    });
    assert!(matches!(
        a.expect("Invitation", |m| matches!(
            m,
            ControlMsg::Invitation { .. } | ControlMsg::Error { .. }
        )),
        ControlMsg::Invitation { .. }
    ));
    for c in [
        ControlMsg::EnrollNonce,
        ControlMsg::RotateDaemonKey {
            step: hermitty_session_proto::msg::RotationStep::Status,
        },
    ] {
        a.control(c.clone());
        let m = a.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
        assert!(forbidden(&m), "{c:?}: {m:?}");
    }

    // Revocation: the read-write device's connection closes before the
    // admin's `Done` reaches it, and it gets nothing after (4.4).
    admin.send(ControlMsg::DeviceRevoke {
        key_id: rw.key_id().0,
    });
    admin.expect("Done", |m| *m == ControlMsg::Done);
    assert!(w.closed_within(T));
    let mut again = connect(
        td.tls_addr().unwrap(),
        &rw,
        PinnedKeys::One(daemon_key(&td)),
    )
    .unwrap();
    let (adm, ceiling, _) = again.hello(ClientKind::Mobile);
    assert!(!adm && ceiling == Role::ReadOnly, "unpaired again");
    again.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: hermitty_sessiond::testing::attach_params(80, 24),
    });
    assert!(again.closed_within(T), "a revoked key gets nothing");
}

#[test]
fn the_listener_refuses_public_addresses_without_the_opt_in() {
    let td = daemon();
    let l = td.tls_listener_ref().expect("listener");
    let before = l.local_addr();
    for public in ["203.0.113.5:7443", "0.0.0.0:7443"] {
        let e = l
            .reconfigure(&ListenConfig {
                address: Some(public.parse().unwrap()),
                allow_public: false,
            })
            .unwrap_err();
        assert!(e.contains("allow_public_bind"), "{public}: {e}");
    }
    assert_eq!(l.local_addr(), before, "the loopback listener stays");
    // The configuration path says the same.
    use hermitty_config::services::{PublicBind, SessiondListen};
    let c = SessiondListen {
        enabled: true,
        address: "0.0.0.0:7443".into(),
        allow_public_bind: PublicBind::Refuse,
    };
    let w = ListenConfig::from_config(&c);
    assert!(
        w.is_err()
            || hermitty_session_transport::check_bind(w.unwrap().address.unwrap(), false).is_err()
    );
}

/// `Dial` from a GUI-kind client through its local daemon (6.5): the
/// client's local daemon (holding the device identity, 13.2) pairs with
/// the remote daemon by the pairing URI (`PairVia`), then dials it over
/// TLS; on the splice the client says its own hello to the remote daemon,
/// which sees the paired device (read-write, not admin), and attaches and
/// types into the remote pane. The splice is a network connection to the
/// remote daemon: `Dial` on it is refused.
#[test]
fn a_gui_client_dials_through_its_local_daemon() {
    use std::sync::Arc;

    use exit6_common::half_b::Wire;
    use hermitty_crypto::KeySigner;
    use hermitty_session_client::{
        Connection, DialDialer, HelloOptions, PairTarget, PairedVia, SecretText,
    };
    use hermitty_session_proto::msg::{DialTarget, Platform};
    use hermitty_session_transport::{Autostart, PeerKind, connect_local};

    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "dialled");
    let inv = invite(&admin, DeviceRole::ReadWrite);
    let rkey = daemon_key(&td);
    let dev = fresh_device();
    let local = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        device_key: Some(dev.clone() as Arc<dyn KeySigner>),
        ..TestOptions::default()
    })
    .expect("local daemon");
    // The GUI pairs through its local daemon (7.9).
    let mut c = Connection::open(
        connect_local(&local.endpoint(), Autostart::Never).expect("local socket"),
        HelloOptions::new(ClientKind::Gui, "exit6"),
    )
    .expect("local hello");
    let paired = c
        .pair_via(
            &PairTarget::Uri(SecretText(inv.uri.clone())),
            "desk",
            Platform::Linux,
            None,
        )
        .expect("paired via the local daemon");
    assert!(
        matches!(paired, PairedVia::Paired { daemon_key_id, .. } if daemon_key_id == rkey.key_id().0),
        "{paired:?}"
    );
    let e = td
        .device_service()
        .unwrap()
        .registry()
        .lookup(&dev.key_id())
        .cloned()
        .expect("the local daemon's device key is registered");
    assert_eq!(e.role, DeviceRole::ReadWrite);
    assert_eq!(e.platform, Platform::Linux);

    // Dial: the local daemon makes the TLS connection with the device key
    // and splices it to the client.
    let target = DialTarget::Tls {
        addr: hermitty_session_transport::format_endpoint(td.tls_addr().unwrap()),
        daemon_key: rkey.sec1().to_vec(),
    };
    let dialer = DialDialer {
        local: local.endpoint(),
        target: target.clone(),
    };
    let spliced = dialer
        .dial_through(connect_local(&local.endpoint(), Autostart::Never).expect("local socket"))
        .expect("dialled through the local daemon");
    assert_eq!(spliced.peer().kind, PeerKind::Tls);
    let mut w = Wire::over(spliced);
    let (adm, ceiling, f) = w.hello(ClientKind::Gui);
    assert!(!adm, "a read-write device is no admin");
    assert_eq!(ceiling, Role::ReadWrite);
    assert_ne!(f & hermitty_session_proto::features::DEVICES, 0);
    let pane = w.attach(SessionTarget::Id(sid));
    w.type_into(pane, b"echo dialled\r");
    assert!(wait_until(
        || td.scripts().written(pane) == b"echo dialled\r"
    ));
    // The splice is a network connection at the remote daemon: no `Dial`
    // from there (6.6).
    w.control(ControlMsg::Dial { target });
    let m = w.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(forbidden(&m), "{m:?}");
    // The local daemon's own connection is unaffected.
    assert!(c.list(false).is_ok());
}
