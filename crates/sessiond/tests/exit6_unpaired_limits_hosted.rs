//! Exit test 12, `exit_unpaired_limits`, the broker path's counters
//! (supporter-services 6.3, 8.4, 23.5; the listener's limits are
//! `exit6_unpaired_limits.rs`): a test daemon whose broker link registered
//! with the Go broker (`--authorizer none`, 127.0.0.1). Through the broker
//! with invitation tickets: a device that completes the TLS handshake with
//! an unknown key and then sends anything but `PairRequest` is closed and
//! counted as an unpaired close; a client that sends bytes that are not a
//! TLS ClientHello is counted as an authentication failure. Both reach
//! the admin's `DaemonInfo` counters (the listener's and the broker path's
//! summed).
//!
//! Not here: the broker path's rate limits (the broker's own per-address
//! bounds are the Go broker's tests'; the daemon-side gates have unit
//! tests in `broker::tests`).

#![cfg(target_os = "linux")]

mod exit6_go;

use std::io::Write as _;
use std::time::{Duration, Instant};

use exit6_go::{Authorizer, Dev, SLOW, through_broker, wait_for};
use hermitty_broker_client::{AddressPolicy, BrokerUrl, connect_client, duplex};
use hermitty_session_proto::msg::{ControlMsg, DaemonCounters, DeviceRole, SessionTarget};
use hermitty_session_tls::PinnedKeys;
use hermitty_sessiond::testing::{TestConn, attach_params};

const TEST: &str = "exit6_unpaired_limits_hosted";

fn counters(admin: &TestConn) -> DaemonCounters {
    admin.send(ControlMsg::DaemonInfo);
    match admin.expect("DaemonInfoReply", |m| {
        matches!(m, ControlMsg::DaemonInfoReply { .. })
    }) {
        ControlMsg::DaemonInfoReply { counters, .. } => counters.expect("admin counters"),
        _ => unreachable!(),
    }
}

/// An invitation's broker route: the URL and its single-use ticket.
fn route(
    admin: &TestConn,
) -> (
    BrokerUrl,
    hermitty_broker_client::Ticket,
    hermitty_crypto::KeyId,
) {
    let uri = exit6_go::invite_broker(admin, DeviceRole::ReadOnly, false);
    let uri = hermitty_pairing::PairUri::parse(&uri).expect("pairing URI");
    let (url, t) = uri.broker.expect("a broker route");
    (
        BrokerUrl::parse(&url, false).expect("broker URL"),
        t,
        uri.daemon_key_id,
    )
}

#[test]
fn the_broker_paths_failures_reach_the_daemon_counters() {
    let bin = match exit6_go::broker_bin(false) {
        Ok(b) => b,
        Err(why) => {
            hermitty_sessiond::testing::skip(TEST, &why);
            return;
        }
    };
    let broker = exit6_go::start_broker(&bin, &Authorizer::None, false);
    let td = exit6_go::broker_daemon(&broker, false);
    exit6_go::wait_registered(&td, &broker);
    let admin = td.connect();
    let before = counters(&admin);

    // An unknown key through the broker that does not pair: closed.
    let (url, t, key_id) = route(&admin);
    let dev = std::sync::Arc::new(hermitty_crypto::Identity::generate().expect("key"));
    let mut d = Dev::new(
        through_broker(&url, &t, &dev, PinnedKeys::KeyId(key_id)).expect("through the broker"),
    );
    assert!(matches!(d.hello(false), ControlMsg::ServerHello { .. }));
    d.control(ControlMsg::Attach {
        target: SessionTarget::Name("nothing".into()),
        params: attach_params(80, 24),
    });
    assert!(d.closed_within(SLOW), "an unpaired attach is closed");
    assert!(
        wait_for(SLOW, || counters(&admin).unpaired_closed
            > before.unpaired_closed),
        "the unpaired close is counted: {:?}",
        counters(&admin)
    );

    // Not TLS at all through the broker: an authentication failure.
    let (url, t, _) = route(&admin);
    let ws = connect_client(
        &url,
        t.routing_id,
        &t,
        &AddressPolicy::default(),
        Instant::now() + Duration::from_secs(10),
    )
    .expect("through the broker");
    let mut raw = duplex(ws).expect("duplex");
    raw.writer
        .write_all(b"GET / HTTP/1.1\r\nHost: not tls\r\n\r\n")
        .and_then(|()| raw.writer.flush())
        .expect("send");
    assert!(
        wait_for(SLOW, || counters(&admin).auth_failures
            > before.auth_failures),
        "the failed handshake is counted: {:?}",
        counters(&admin)
    );
    drop(raw);
}
