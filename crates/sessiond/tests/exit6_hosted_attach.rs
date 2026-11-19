//! Exit test 1, `exit_hosted_attach` (supporter-services 1.2 and 23.5):
//! a session is reachable through the hosted channel.
//!
//! Real components only, all on 127.0.0.1: the fake entitlement server
//! (`cmd/fake-entitlement`, a fixture with one per-run `TESTKEY-` key),
//! the Go broker with `--authorizer remote` against it, and a test daemon
//! (`TestDaemon` with its own registry, grant agent and broker link). The
//! grant flow of 9.6 as a device holding the credential runs it:
//! `GrantNeeds` on the daemon, `POST /v1/grant` to the broker's grant
//! endpoint with the `TESTKEY-` credential (the broker asks the fake),
//! `GrantDeposit`; the daemon's link registers with the deposited grant. A
//! device then pairs through the broker with an invitation offering the
//! hosted channel, and the real client library (session-client) attaches
//! through the broker with the device's ticket, types, detaches and
//! reattaches; the Phase 5 equality checks hold (every pane's full saved
//! state, history paged in, equals the daemon's; the client's layout
//! document equals the daemon's). The fake's request log shows what the
//! supporter service learned (14.5).
//!
//! Not here: the desktop daemon's own grant agent making the request (the
//! test daemon has no network exchanges, `PortOptions.helper: None`), so
//! the device does what that agent would; the GUI's dialled path (`Dial`
//! through a local daemon, exit test 4); outer `wss` (the broker listens
//! on plain loopback, `ws://`, as 8.7 allows).

#![cfg(target_os = "linux")]

mod exit6_go;

use std::sync::Arc;

use crabitty_crypto::Identity;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, DeviceRole};
use exit6_go::{BrokerDialer, Hosted, Remote, assert_layout_equal, assert_pane_equal, wait_for};

const TEST: &str = "exit6_hosted_attach";

fn corpus(from: usize, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in from..from + n {
        out.extend_from_slice(
            format!(
                "\x1b[3{}mrow {i}\x1b[m \x1b[1;4mbold\x1b[m \x1b]8;;https://e.x/{i}\x07link\x1b]8;;\x07 \u{65e5}\u{672c}\r\n",
                i % 8
            )
            .as_bytes(),
        );
    }
    out
}

#[test]
fn a_device_attaches_types_detaches_and_reattaches_through_the_hosted_channel() {
    let Some(h) = Hosted::start(TEST, false, false) else {
        return;
    };

    // What the supporter service learned (9.7, 14.5): one request for the
    // daemon's tunnel grant, by key hash, nothing else.
    let reqs = h.fake.requests();
    assert!(
        reqs.iter()
            .any(|r| r["key_sha256"] == h.fake.key_hash().as_str()
                && r["service"] == "tunnel"
                && r["class"] == "daemon"
                && r["status"] == 200),
        "the fake answered the tunnel grant's entitlement check: {reqs:?}"
    );
    for r in &reqs {
        let mut keys: Vec<&str> = r
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "app",
                "class",
                "key_sha256",
                "platform",
                "service",
                "status"
            ],
            "the request log holds these fields only"
        );
    }

    // A session with one scripted pane and some history.
    let sid = {
        h.admin.send(ControlMsg::NewSession {
            name: Some("hosted".into()),
            launch: crabitty_session_proto::intent::Launch::default(),
            size: None,
            attach: None,
        });
        match h
            .admin
            .expect("Created", |m| matches!(m, ControlMsg::Created { .. }))
        {
            ControlMsg::Created { session, .. } => session,
            _ => unreachable!(),
        }
    };
    let _ = sid;
    let p = *h.td.scripts().started().last().expect("a pane");
    h.td.scripts().output(p, &corpus(0, 300));

    // Pairing through the broker (7.3 over 8.4).
    let dev = Arc::new(Identity::generate().expect("key"));
    let uri = exit6_go::invite_broker(&h.admin, DeviceRole::ReadWrite, false);
    let (pairing, role, ticket, burl) = exit6_go::pair_through_broker(&uri, &dev);
    assert_eq!(role, DeviceRole::ReadWrite);
    drop(pairing);

    // The real client library through the broker, with the device's
    // ticket and the daemon pinned.
    let dialer = Arc::new(BrokerDialer {
        url: burl,
        ticket,
        dev,
        daemon: h.daemon_key.clone(),
        dials: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut a = Remote::attach(dialer.clone(), ClientKind::Mobile, "hosted", 100, 30);
    assert_pane_equal(&h.td, &mut a, p, "client A");
    assert_layout_equal(&h.td, &mut a, "hosted", "client A's layout");

    // Typing through the broker reaches the program.
    a.type_into(p, b"echo through the broker\r");
    assert!(
        wait_for(exit6_go::SLOW, || exit6_go::contains(
            &h.td.scripts().written(p),
            b"echo through the broker\r"
        )),
        "the typed bytes reached the program: {:?}",
        String::from_utf8_lossy(&h.td.scripts().written(p))
    );
    h.td.scripts()
        .output(p, b"echo through the broker\r\nthrough the broker\r\n");
    assert_pane_equal(&h.td, &mut a, p, "client A after typing");

    // Detach; more output and a title while nobody is attached.
    drop(a);
    h.td.scripts().output(p, &corpus(300, 120));
    h.td.scripts()
        .output(p, b"\x1b]2;after the detach\x07\x1b[31mred\x1b[m\r\n");

    // Reattach through the broker with the same ticket.
    let mut b = Remote::attach(dialer.clone(), ClientKind::Mobile, "hosted", 120, 40);
    assert_pane_equal(&h.td, &mut b, p, "client B (reattached)");
    assert_layout_equal(&h.td, &mut b, "hosted", "client B's layout");
    b.type_into(p, b"x");
    assert!(
        wait_for(exit6_go::SLOW, || h.td.scripts().written(p).ends_with(b"x")),
        "the reattached client's input reached the program"
    );
    assert!(
        dialer.dials.load(std::sync::atomic::Ordering::Relaxed) >= 2,
        "both attachments dialled through the broker"
    );
    // Still registered after all of it.
    assert!(matches!(
        h.link_state(),
        crabitty_session_proto::msg::BrokerState::Registered { .. }
    ));
}
