//! Exit test 4, `exit_vpn_attach` (supporter-services spec 23.5; first run
//! at J2): the TLS listener on loopback of a real daemon with its registry;
//! devices paired by pairing URI as read-only, read-write and admin over
//! real TLS; the Phase 5 read-only enforcement points refuse input and
//! intents from the read-only device; admin-only requests (13.1, 4.3) are
//! refused for read-write; a revoked device's connection closes and it gets
//! nothing after; the public-bind refusal without the opt-in.
//!
//! Not here (wave 3): `Dial` from a GUI-kind client through the local test
//! daemon (DIAL), channel data and grant prompts to a read-only device
//! (the plugin host in a test daemon has no plugin installed here; the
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
