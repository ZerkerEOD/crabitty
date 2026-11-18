//! Exit test E2, `exit7_hosted_attach` (mobile spec 20.4, 7.3, 7.4): the
//! real phone core through the real Go broker (the services repository's
//! `cmd/broker` in its `brokertap` build, `--authorizer remote` against
//! the Go fake entitlement server; a `TestDaemon` whose broker link
//! registered with the tunnel grant obtained with a `TESTKEY-` credential):
//! - the phone pairs with an invitation that offers only the hosted
//!   channel, keeps the paired ticket, lists sessions, attaches through
//!   the broker (`Live { Hosted }`), types a canary and sees an output
//!   canary echoed;
//! - the broker is blind (Phase 6 exit test 1's check): no canary, nor its
//!   first 16 bytes, in any view (raw, base64, hex, zstd) of any message
//!   the broker forwarded, while the tap did record the session's traffic
//!   (positive control);
//! - ticket renewal on the phone's own clock (a `ManualClock` started at
//!   the real time): a connection with 7 h left renews nothing, a
//!   connection with 5 h left renews it (7.4: "after each connection,
//!   when less than 6 h are left");
//! - an expired ticket on a host without a direct route: the scheduled
//!   renewal counts it expired and raises `HostAlert::TicketExpired`.
//!
//! Not covered: the broker refusing a ticket that really expired (its
//! clock is the real one; a day's wait): the Phase 6 broker tests cover
//! it. Skips with a `skipping:` line without the services checkout or Go.

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::time::Duration;

use exit7_common::{
    Hosted, Phone, SLOW, Search, T, canaries, invite, last_pane, read_tap, session, until,
    until_some, wait,
};
use hermitty_mobile_core::api::rt::Clock as _;
use hermitty_mobile_core::testing::CoreEvent;
use hermitty_mobile_core::{AttachTarget, ConnState, DeviceRole, HostAlert, RouteKind};

const TEST: &str = "exit7_hosted_attach";
const HOUR: Duration = Duration::from_secs(3600);

#[test]
fn attaches_through_the_broker_which_stays_blind_and_renews_the_ticket_at_six_hours() {
    let Some(h) = Hosted::start(TEST, true, false) else {
        return;
    };
    session(&h.admin, "hosted");
    let pane = last_pane(&h.td);
    let c = canaries(2);
    let (typed, printed) = (
        String::from_utf8(c[0].clone()).unwrap(),
        String::from_utf8(c[1].clone()).unwrap(),
    );

    // Pairing through the broker.
    let inv = invite(&h.admin, DeviceRole::ReadWrite, false, true, false);
    let phone = Phone::with_manual_clock("e2 phone");
    let clock = phone.clock.clone().expect("a manual clock");
    let host = phone.pair(&inv.uri);
    assert_eq!(host.id, h.daemon_key.key_id().hex());
    assert!(host.hosted);
    assert!(host.endpoints.is_empty(), "the hosted channel only");
    let exp = host.ticket_expires_ms.expect("the paired ticket is kept");
    assert!(exp > clock.now_ms() + 23 * 3_600_000, "a fresh 24 h ticket");

    // Sessions and attach through the broker.
    let list = wait(phone.core.sessions(host.id.clone())).expect("sessions");
    let s = list.iter().find(|s| s.name == "hosted").expect("listed");
    let target = AttachTarget::Existing { id: s.id.clone() };
    let (t, _ev) = phone
        .attach(&host.id, target.clone(), false)
        .expect("attached through the broker");
    until("live through the broker", SLOW, || {
        t.state()
            == ConnState::Live {
                route: RouteKind::Hosted,
            }
    });
    // The pane is on screen before the user types (a key before the
    // first snapshot has no pane to go to).
    h.td.scripts().output(pane, b"prompt> ");
    until("the pane on screen", T, || {
        t.visible_text().contains("prompt>")
    });
    t.text(typed.clone());
    until("the typed canary at the program", T, || {
        String::from_utf8_lossy(&h.td.scripts().written(pane)).contains(&typed)
    });
    h.td.scripts()
        .output(pane, format!("out: {printed}\r\n").as_bytes());
    until("the printed canary on screen", T, || {
        t.visible_text().contains(&printed)
    });
    t.detach();

    // The broker forwarded the traffic and saw none of it.
    let tap = read_tap(&h.broker.dir.path("tap"));
    assert!(
        tap.iter().any(|m| m.to_daemon) && tap.iter().any(|m| !m.to_daemon),
        "the tap recorded both directions ({} messages)",
        tap.len()
    );
    let search = Search::new(&c);
    // Positive control: the search finds a canary in a message that
    // carries it in the clear.
    assert!(
        !search
            .scan(format!("x{typed}y").as_bytes(), "control")
            .is_empty()
    );
    for (i, m) in tap.iter().enumerate() {
        let hits = search.scan(&m.bytes, &format!("tap message {i}"));
        assert!(hits.is_empty(), "the broker saw {hits:?}");
    }

    // 7 h left on the phone's clock: a connection renews nothing.
    clock.advance(Duration::from_millis(exp - clock.now_ms()) - 7 * HOUR);
    let (t, _) = phone
        .attach(&host.id, target.clone(), false)
        .expect("again");
    until("live", SLOW, || matches!(t.state(), ConnState::Live { .. }));
    std::thread::sleep(Duration::from_millis(500));
    t.detach();
    assert_eq!(
        phone.core.host(host.id.clone()).unwrap().ticket_expires_ms,
        Some(exp),
        "nothing renewed with 7 h left"
    );

    // 5 h left: the connection renews the ticket.
    clock.advance(2 * HOUR);
    let (t, _) = phone.attach(&host.id, target, false).expect("again");
    until("live", SLOW, || matches!(t.state(), ConnState::Live { .. }));
    let renewed = until_some("the ticket renewed after the connection", T, || {
        phone
            .core
            .host(host.id.clone())
            .and_then(|s| s.ticket_expires_ms)
            .filter(|x| *x > exp)
    });
    t.detach();
    assert!(
        renewed <= exp + SLOW.as_millis() as u64 * 10,
        "{renewed} {exp}"
    );

    // Past the expiry, no direct route: the scheduled renewal reports it
    // expired and the shell hears `TicketExpired`.
    clock.advance(Duration::from_millis(renewed - clock.now_ms()) + HOUR);
    let report = wait(phone.core.renew_tickets()).expect("renewal pass");
    assert_eq!((report.renewed, report.expired), (0, 1), "{report:?}");
    phone
        .events
        .0
        .wait_for(T, |e| {
            *e == CoreEvent::HostAlert(host.id.clone(), HostAlert::TicketExpired)
        })
        .expect("the TicketExpired alert");
}
