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
//! - A's TLS socket is no longer established at the moment the admin's
//!   `Done` is read (the daemon shuts it down before it answers, 4.4);
//!   B's brokered connections are closed within 100 ms of `Done` (the
//!   broker relays the daemon's close to B asynchronously, so the order
//!   is shown on the direct connection);
//! - B's tickets (the one from `Paired` and the renewed one) are refused
//!   at the broker (`401`) once the daemon's `deny` reached it (8.5; the
//!   link sends it within its poll, 5 s);
//! - B reaching the daemon's TLS listener with its key is an unpaired
//!   peer (anything but `PairRequest` closes); A reconnecting over TLS and
//!   asking to resume its attachment is refused the same way;
//! - the registry lists neither.
//!
//! `a_revocation_deny_lists_the_device_at_the_grant_service`: a daemon
//! holding the tunnel credential (its grant agent's exchanges reach the Go
//! broker's grant endpoint) sends `POST /v1/deny` at the revocation, and
//! the grant service then refuses the device's subject (4.4, 9.3).

#![cfg(target_os = "linux")]
// Both helper modules load the sync suite's loopback HTTP client (each is
// also used alone by other exit tests), so this binary has it twice.
#![allow(clippy::duplicate_mod)]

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
    // At the moment `Done` is in hand, the daemon's shutdown already
    // reached A's socket (4.4: closed before the answer).
    assert!(
        !exit6_common::tcp_established(na.local_addr),
        "A's TLS connection was still open when Done arrived"
    );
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
    let mut nb =
        exit6_common::connect(addr, &b, PinnedKeys::One(h.daemon_key.clone())).expect("TLS");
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

/// The grant agent's network in this test: every exchange to the broker
/// (its grant endpoint) over loopback HTTP.
struct ToBroker(String);

impl hermitty_sessiond::relay::exchange::Exchanges for ToBroker {
    fn pinned(
        &self,
        _origin: &hermitty_relay_client::RelayUrl,
        _t: Duration,
    ) -> std::sync::Arc<dyn hermitty_relay_client::Exchange> {
        std::sync::Arc::new(exit6_go::http::Http {
            addr: self.0.clone(),
        })
    }
}

/// 4.4, 9.3: a daemon that holds the tunnel credential asks the grant
/// service to deny-list a revoked device's subject (`POST /v1/deny`); the
/// broker's grant endpoint then refuses that subject a new grant.
#[test]
fn a_revocation_deny_lists_the_device_at_the_grant_service() {
    let bins = exit6_go::broker_bin(false).and_then(|b| Ok((b, exit6_go::fake_bin()?)));
    let (broker_bin, fake_bin) = match bins {
        Ok(b) => b,
        Err(why) => {
            hermitty_sessiond::testing::skip("exit6_revocation_hosted (deny)", &why);
            return;
        }
    };
    let fake = exit6_go::Fake::start(&fake_bin);
    let broker = exit6_go::start_broker(&broker_bin, &fake.authorizer(), false);
    let td = hermitty_sessiond::testing::TestDaemon::start_with(
        hermitty_sessiond::testing::TestOptions {
            scripted: true,
            services: true,
            net_limits: Some(exit6_go::relaxed()),
            config_toml: format!(
                "[services]\ntunnel = \"{0}\"\n\n[broker]\nenabled = true\nallow_plain_private = true\n",
                broker.url()
            ),
            broker_url: Some(broker.url()),
            service_exchanges: Some(std::sync::Arc::new(ToBroker(broker.addr.to_string()))),
            ..hermitty_sessiond::testing::TestOptions::default()
        },
    )
    .expect("test daemon");
    let admin = td.connect();
    // The daemon holds the credential: its own grant agent gets the tunnel
    // grant (9.6) and the link registers with it.
    admin.send(ControlMsg::ServiceSet {
        service: hermitty_session_proto::msg::ServiceKind::Tunnel,
        url: format!("http://{}@{}", fake.key, broker.addr),
    });
    assert_eq!(
        admin.expect("Done", |m| matches!(
            m,
            ControlMsg::Done | ControlMsg::Error { .. }
        )),
        ControlMsg::Done
    );
    exit6_go::wait_registered(&td, &broker);

    // A device paired through the broker, holding a tunnel grant of its own
    // issued under the same credential.
    let dev = exit6_common::fresh_device();
    let uri = exit6_go::invite_broker(&admin, DeviceRole::ReadWrite, false);
    let (d, _, _, _) = exit6_go::pair_through_broker(&uri, &dev);
    let ask = || {
        hermitty_grant::request_grants(
            &broker.http(),
            &hermitty_grant::ServiceUrl::parse(
                &format!("http://{}@{}", fake.key, broker.addr),
                hermitty_grant::Service::Tunnel,
            )
            .expect("URL"),
            &[hermitty_grant::Subject {
                key: dev.public(),
                class: hermitty_grant::SubjectClass::Device,
                platform: hermitty_grant::Platform::Android,
                install_id: [0x42; 16],
                name: None,
            }],
        )
        .expect("POST /v1/grant")
    };
    assert!(
        matches!(ask().as_slice(), [hermitty_grant::GrantOutcome::Granted(_)]),
        "the device's subject is granted before"
    );

    admin.send(ControlMsg::DeviceRevoke {
        key_id: dev.key_id().0,
    });
    admin.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert!(d.closed_within(Duration::from_millis(100)), "closed");
    assert!(
        wait_for(exit6_go::SLOW, || matches!(
            ask().as_slice(),
            [hermitty_grant::GrantOutcome::Refused { code, .. }] if code == "not_entitled"
        )),
        "the grant service deny-listed the revoked device\n{}",
        broker.log_text()
    );
}
