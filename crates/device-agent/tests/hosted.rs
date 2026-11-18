//! The device agent through the real Go broker (mobile spec 7.3, 7.4,
//! 20.1): the Phase 6 exit tests' world (the fake entitlement server, the
//! broker with `--authorizer remote`, a `TestDaemon` whose broker link
//! registered with a deposited tunnel grant; `sessiond/tests/exit6_go`),
//! a phone that pairs with an invitation offering only the hosted channel,
//! connects through the broker (`HostedOnly`, then `Auto` preferring the
//! broker route), and renews its ticket over that connection when less
//! than 6 h are left (a fake clock).
//!
//! Skips with a `skipping:` line without the services checkout or Go
//! (`<ENV_PREFIX>_SERVICES_REPO`). The broker listens on plain loopback
//! (`http://`), as Phase 6 spec 8.7 allows.

#![cfg(target_os = "linux")]

#[allow(unused_imports)]
#[path = "../../sessiond/tests/exit6_go/mod.rs"]
mod exit6_go;

use std::sync::Arc;
use std::time::{Duration, Instant};

use exit6_go::{Hosted, invite_broker};
use hermitty_crypto::{Identity, KeySigner, MemoryKeyStore};
use hermitty_device_agent::{AgentConfig, DeviceAgent, Route, RoutePref};
use hermitty_pairing::{Platform, Role};
use hermitty_session_client::{Connection, HelloOptions};
use hermitty_session_proto::msg::{ClientKind, DeviceRole};

const TEST: &str = "device_agent_hosted";
const HOUR_MS: u64 = 3_600_000;

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

#[test]
fn pairs_connects_and_renews_through_the_broker() {
    let Some(h) = Hosted::start(TEST, false, false) else {
        return;
    };
    let state = hermitty_sessiond::testing::private_root().expect("state");
    let device = Arc::new(Identity::generate().expect("device key"));
    let agent = DeviceAgent::new(
        AgentConfig {
            state_dir: state.clone(),
            platform: Platform::Ios,
            device_name: "hosted phone".into(),
            broker_policy: hermitty_broker_client::AddressPolicy::default(),
            connect_step: Duration::from_secs(4),
        },
        device.clone() as Arc<dyn KeySigner>,
        Arc::new(MemoryKeyStore::default()),
    )
    .expect("agent");

    // Pairing through the broker with the invitation's single-use ticket.
    let uri = invite_broker(&h.admin, DeviceRole::ReadWrite, false);
    let out = agent.pair_uri(&uri, false, soon()).expect("paired");
    assert_eq!(out.role, Role::ReadWrite);
    assert!(out.daemon.endpoints.is_empty());
    let (url, rid) = out.daemon.broker.clone().expect("a hosted route");
    assert_eq!(url, h.broker.url());
    let id = h.daemon_key.key_id();
    let exp = agent.ticket_expiry(&id).expect("the paired ticket is kept");

    // Connect through the broker and list sessions.
    let c = agent
        .connect(&id, RoutePref::HostedOnly, None, soon())
        .expect("through the broker");
    assert!(matches!(&c.route, Route::Broker { routing_id, .. } if *routing_id == rid));
    let mut conn = Connection::open(c.transport, HelloOptions::new(ClientKind::Mobile, "t"))
        .expect("hello through the broker");
    conn.list(false).expect("sessions");

    // 7 h left on the fake clock: nothing renewed.
    assert!(
        !agent
            .renew_ticket_if_due(&id, &mut conn, exp - 7 * HOUR_MS)
            .unwrap()
    );
    assert_eq!(agent.ticket_expiry(&id), Some(exp));
    // 5 h left: `TicketRenew` over this connection, checked and stored.
    assert!(
        agent
            .renew_ticket_if_due(&id, &mut conn, exp - 5 * HOUR_MS)
            .expect("renewed")
    );
    let renewed = agent.ticket_expiry(&id).expect("a ticket");
    assert!(renewed >= exp, "a fresh ticket: {renewed} after {exp}");
    drop(conn);

    // The renewed ticket opens the hosted route; `Auto` preferring it.
    let prefer = Route::Broker {
        url: hermitty_broker_client::BrokerUrl::parse(&url, false).expect("URL"),
        routing_id: rid,
    };
    let c = agent
        .connect(&id, RoutePref::Auto, Some(&prefer), soon())
        .expect("again through the broker");
    assert_eq!(c.route, prefer);
    drop(c);
    let _ = std::fs::remove_dir_all(state);
}
