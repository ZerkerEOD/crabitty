//! Exit test 6, `exit_revocation`, the hosted half (supporter-services
//! 4.4, 8.5, 23.5; the direct-TLS half is `exit6_revocation.rs`).
//!
//! Real components on 127.0.0.1: the fake entitlement server, the Go
//! broker with `--authorizer remote`, a test daemon with its registry,
//! loopback TLS listener and broker link (registered with the tunnel grant
//! a device obtained with the `TESTKEY-` credential and deposited). Device
//! A pairs and attaches over TLS; device B pairs through the broker,
//! attaches there, opens a second brokered connection with its own ticket
//! and renews a ticket (`TicketRenew`). Revoking both:
//!
//! - every connection of each device is closed within 100 ms of the
//!   admin's `Done` (the daemon closes them before it answers, 4.4);
//! - B's tickets (the one from `Paired` and the renewed one) are refused
//!   at the broker (`401`) once the daemon's `deny` reached it (8.5; the
//!   link sends it within its poll, 5 s);
//! - B reaching the daemon's TLS listener with its key is an unpaired
//!   peer (anything but `PairRequest` closes); A reconnecting over TLS and
//!   asking to resume its attachment is refused the same way;
//! - the registry lists neither.
//!
//! Not here: `POST /v1/deny` reaching the grant service (4.4, 9.3). The
//! daemon sends it only for services it holds a credential for, through
//! its exchanges, and the test daemon has none (`PortOptions.helper:
//! None`); the EXIT6 report carries the `TestOptions` change that lets this
//! test add it.

#![cfg(target_os = "linux")]

mod exit6_common;
mod exit6_go;

use std::time::{Duration, Instant};

use exit6_go::{Dev, Hosted, through_broker, wait_for};
use hermitty_broker_client::{AddressPolicy, BrokerError, Ticket, connect_client};
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, Resume, Role, SessionTarget,
};
use hermitty_session_tls::PinnedKeys;
use hermitty_sessiond::testing::attach_params;

const TEST: &str = "exit6_revocation_hosted";

/// Whether the broker refuses `t` with the same empty `401` as any bad
/// ticket.
fn refused(burl: &hermitty_broker_client::BrokerUrl, t: &Ticket) -> bool {
    matches!(
        connect_client(
            burl,
            t.routing_id,
            t,
            &AddressPolicy::default(),
            Instant::now() + Duration::from_secs(10)
        ),
        Err(BrokerError::Refused(401))
    )
}

#[test]
fn revoked_devices_are_cut_off_over_tls_and_at_the_broker() {
    let Some(h) = Hosted::start(TEST, false, true) else {
        return;
    };
    let sid = exit6_common::session(&h.admin, "shared");

    // A: paired and attached over TLS.
    let a = exit6_common::fresh_device();
    let (mut na, _) = exit6_common::pair_by_uri(
        &h.td,
        &exit6_common::invite(&h.admin, DeviceRole::ReadWrite),
        &a,
    );
    na.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    let a_client = match na.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { client_id, .. } => client_id,
        m => panic!("{m:?}"),
    };

    // B: paired through the broker and attached there; a second brokered
    // connection with its own ticket, which renews one.
    let b = exit6_common::fresh_device();
    let uri = exit6_go::invite_broker(&h.admin, DeviceRole::ReadWrite, false);
    let (mut b1, _, b_ticket, burl) = exit6_go::pair_through_broker(&uri, &b);
    b1.attach(SessionTarget::Id(sid), attach_params(80, 24));
    let mut b2 = Dev::new(
        through_broker(&burl, &b_ticket, &b, PinnedKeys::One(h.daemon_key.clone()))
            .expect("with the paired ticket"),
    );
    assert!(matches!(b2.hello(false), ControlMsg::ServerHello { .. }));
    b2.attach(SessionTarget::Id(sid), attach_params(80, 24));
    b2.control(ControlMsg::TicketRenew);
    let renewed = match b2.expect("TicketIssued", |m| {
        matches!(
            m,
            ControlMsg::TicketIssued { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::TicketIssued { ticket, .. } => Ticket::from_bytes(&ticket).expect("ticket"),
        m => panic!("{m:?}"),
    };
    assert!(!refused(&burl, &renewed), "the renewed ticket works before");

    // Revoke A: its TLS connection is closed by the time `Done` is read.
    h.admin.send(ControlMsg::DeviceRevoke {
        key_id: a.key_id().0,
    });
    h.admin.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert!(
        na.closed_within(Duration::from_millis(100)),
        "A's TLS connection is closed within 100 ms of Done"
    );
    // B is untouched by A's revocation.
    b1.control(ControlMsg::DaemonInfo);
    b1.expect("DaemonInfoReply", |m| {
        matches!(m, ControlMsg::DaemonInfoReply { .. })
    });

    // Revoke B: both brokered connections closed.
    h.admin.send(ControlMsg::DeviceRevoke {
        key_id: b.key_id().0,
    });
    h.admin.expect("Done", |m| matches!(m, ControlMsg::Done));
    let done = Instant::now();
    assert!(
        b1.closed_within(Duration::from_millis(100)),
        "B's first brokered connection is closed within 100 ms of Done"
    );
    assert!(
        b2.closed_within(Duration::from_millis(100).saturating_sub(done.elapsed())),
        "B's second brokered connection is closed within 100 ms of Done"
    );

    // B's tickets are refused at the broker once the deny reached it.
    for (what, t) in [("Paired", &b_ticket), ("renewed", &renewed)] {
        assert!(
            wait_for(Duration::from_secs(15), || refused(&burl, t)),
            "B's {what} ticket still reaches the daemon\n{}",
            h.broker.log_text()
        );
    }

    // B over the TLS listener: unpaired.
    let addr = h.td.tls_addr().expect("listener");
    let mut nb = exit6_common::connect(addr, &b, PinnedKeys::One(h.daemon_key.clone()))
        .expect("TLS");
    let (admin_flag, ceiling, _) = nb.hello(ClientKind::Mobile);
    assert!(!admin_flag && ceiling == Role::ReadOnly, "B is unpaired");
    nb.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    assert!(nb.closed_within(exit6_common::T), "B's attach is closed");

    // A reconnects over TLS and asks to resume: unpaired, closed.
    let mut again =
        exit6_common::connect(addr, &a, PinnedKeys::One(h.daemon_key.clone())).expect("TLS");
    again.control(ControlMsg::ClientHello {
        magic: hermitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "exit6".into(),
        client_kind: ClientKind::Mobile,
        features: hermitty_session_proto::features::OFFERED
            & !hermitty_session_proto::features::ZSTD,
        conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
        saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
        max_frame: hermitty_session_proto::DEFAULT_MAX_FRAME,
        resume: true,
    });
    let epoch = match again.expect("ServerHello", |m| {
        matches!(
            m,
            ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
        )
    }) {
        ControlMsg::ServerHello {
            daemon_epoch,
            admin,
            role_ceiling,
            ..
        } => {
            assert!(!admin && role_ceiling == Role::ReadOnly, "A is unpaired");
            daemon_epoch
        }
        m => panic!("{m:?}"),
    };
    let mut params = attach_params(80, 24);
    params.resume = Some(Resume {
        daemon_epoch: epoch,
        client: a_client,
        panes: Vec::new(),
        input_seq: 0,
    });
    again.control(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params,
    });
    assert!(again.closed_within(exit6_common::T), "A's resume is closed");

    // The registry lists neither.
    h.admin.send(ControlMsg::DevicesList);
    match h
        .admin
        .expect("Devices", |m| matches!(m, ControlMsg::Devices { .. }))
    {
        ControlMsg::Devices { devices } => assert!(devices.is_empty(), "{devices:?}"),
        _ => unreachable!(),
    }
}
