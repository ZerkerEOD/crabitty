//! Exit test 6, `exit_revocation` (supporter-services spec 23.5; first run
//! at J3, the direct-TLS half): two devices attached over real TLS to a
//! real daemon with its registry; revoking one closes its connection
//! within 100 ms and before the admin's `Done` (4.4), leaves the other
//! untouched, and the revoked key is only an unpaired peer afterwards
//! (anything but `PairRequest` is refused `Forbidden` and closes it, 7.3;
//! a resuming hello is refused `Forbidden`).
//!
//! Not here (EXIT6, wave 4): the device attached through the broker,
//! its tickets refused at the Go broker after the revocation, and
//! `POST /v1/deny` reaching the fake grant service (both need the Go
//! broker and the grant agent with a credential and in-process
//! exchanges in the test daemon).
//!
//! Linux only: whether a connection is still open is read from the
//! kernel's table of TCP connections, `/proc/net/tcp`.

#![cfg(target_os = "linux")]

mod exit6_common;

use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, ErrorCode, RefuseReason, Role, SessionTarget,
};
use crabitty_session_tls::PinnedKeys;
use exit6_common::{
    T, connect, daemon, daemon_key, fresh_device, invite, pair_by_uri, session, tcp_established,
};

#[test]
fn a_revoked_device_is_cut_off_before_done_and_the_other_stays() {
    let td = daemon();
    let admin = td.connect();
    let sid = session(&admin, "shared");
    let a = fresh_device();
    let b = fresh_device();
    let (mut na, _) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), &a);
    let (mut nb, _) = pair_by_uri(&td, &invite(&admin, DeviceRole::ReadWrite), &b);
    // Paired on these connections (the hello was before the proof).
    for n in [&mut na, &mut nb] {
        n.attach(SessionTarget::Id(sid));
    }

    // Revoke A: its connection is closed before the admin hears `Done`.
    assert!(tcp_established(na.local_addr), "A is connected before");
    assert!(tcp_established(nb.local_addr), "B is connected before");
    let start = Instant::now();
    admin.send(ControlMsg::DeviceRevoke {
        key_id: a.key_id().0,
    });
    admin.expect("Done", |m| matches!(m, ControlMsg::Done));
    let done_after = start.elapsed();
    // Read at the moment `Done` is in hand: the daemon's shutdown of A's
    // connection already reached A's socket (4.4: closed before the answer).
    assert!(
        !tcp_established(na.local_addr),
        "A's connection was still open when Done arrived"
    );
    assert!(
        tcp_established(nb.local_addr),
        "B's connection is untouched"
    );
    assert!(
        na.closed_within(Duration::from_millis(100)),
        "the revoked device's connection is closed"
    );
    assert!(
        start.elapsed() < done_after + Duration::from_millis(100),
        "closed within 100 ms"
    );

    // B is untouched: it still gets answers.
    nb.control(ControlMsg::DaemonInfo);
    nb.expect("DaemonInfoReply", |m| {
        matches!(m, ControlMsg::DaemonInfoReply { .. })
    });

    // A reconnects with the same key: the handshake proves the key, the
    // registry no longer knows it, and anything but `PairRequest` closes.
    let addr = td.tls_addr().expect("listener");
    let mut again = connect(addr, &a, PinnedKeys::One(daemon_key(&td))).expect("TLS");
    let (admin_flag, ceiling, _) = again.hello(ClientKind::Mobile);
    assert!(!admin_flag && ceiling == Role::ReadOnly, "unpaired");
    again.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: crabitty_sessiond::testing::attach_params(80, 24),
    });
    again.expect("Forbidden", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        )
    });
    assert!(again.closed_within(T), "an unpaired attach is closed");

    // A's reconnect (a resuming hello) is refused at the hello: the
    // client's link closes for good instead of retrying.
    let mut resumed = connect(addr, &a, PinnedKeys::One(daemon_key(&td))).expect("TLS");
    resumed.control(ControlMsg::ClientHello {
        magic: crabitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "exit6".into(),
        client_kind: ClientKind::Mobile,
        features: crabitty_session_proto::features::OFFERED
            & !crabitty_session_proto::features::ZSTD,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
        max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
        resume: true,
    });
    resumed.expect("Refused", |m| {
        matches!(
            m,
            ControlMsg::Refused {
                reason: RefuseReason::Forbidden,
                ..
            }
        )
    });
    assert!(resumed.closed_within(T), "a refused resume is closed");

    // The registry lists B only.
    admin.send(ControlMsg::DevicesList);
    match admin.expect("Devices", |m| matches!(m, ControlMsg::Devices { .. })) {
        ControlMsg::Devices { devices } => {
            let ids: Vec<[u8; 16]> = devices.iter().map(|d| d.key_id).collect();
            assert_eq!(ids, vec![b.key_id().0]);
        }
        _ => unreachable!(),
    }
}
