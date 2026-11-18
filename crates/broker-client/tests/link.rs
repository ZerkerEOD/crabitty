//! The daemon link's timers and close-code handling against the
//! in-process fake broker (spec 8.2, 8.3, 8.5): the reconnection backoff
//! with a fake clock, waiting for a grant, 4401, 4409, refusals, pings and
//! the 90 s silence rule (with shortened timers), deny batching, a prompt
//! stop, the address policy and secrets kept out of `Debug` and errors.
//! The same behaviours against the Go broker are in `conformance.rs`.

mod support;

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use hermitty_broker_client::{
    AddressPolicy, BrokerError, BrokerState, BrokerUrl, DaemonLink, LinkOptions, LinkTiming,
    RendezvousSink, Ticket, connect_client,
};
use hermitty_crypto::Identity;
use hermitty_ws::WsStream;
use support::{FakeBroker, FakeClock, Script, WAIT, eventually, now_ms, quick_timing};

struct NoSink;

impl RendezvousSink for NoSink {
    fn data_socket(&self, _ws: WsStream) {}
}

fn link(
    b: &FakeBroker,
    timing: LinkTiming,
    clock: Option<Arc<FakeClock>>,
) -> (DaemonLink, [u8; 16]) {
    let rid: [u8; 16] = hermitty_crypto::random().unwrap();
    let mut o = LinkOptions::new(
        b.url(),
        Arc::new(Identity::generate().unwrap()),
        rid,
        None,
        AddressPolicy::default(),
    );
    o.timing = timing;
    if let Some(c) = clock {
        o.clock = c;
    }
    (DaemonLink::start(o, Arc::new(NoSink)), rid)
}

#[test]
fn reconnect_backoff_follows_the_schedule_with_a_fake_clock() {
    let b = FakeBroker::start(
        None,
        Script {
            refuse_daemon_upgrade: Some(503),
            ..Script::default()
        },
    );
    let clock = Arc::new(FakeClock::new(
        vec![0.0, 1.0, -1.0, 0.5, 0.0, 0.0, 0.0, 1.0, -1.0],
        9,
    ));
    let (l, _) = link(&b, LinkTiming::default(), Some(clock.clone()));
    eventually("nine sleeps", || clock.sleeps.lock().unwrap().len() >= 9);
    let s = clock.sleeps.lock().unwrap().clone();
    let ms = |m: u64| Duration::from_millis(m);
    // 1 s doubling to 60 s, ±20 %, never above 60 s.
    assert_eq!(
        &s[..9],
        &[
            ms(1_000),
            ms(2_400),
            ms(3_200),
            ms(8_800),
            ms(16_000),
            ms(32_000),
            ms(60_000),
            ms(60_000),
            ms(48_000)
        ]
    );
    assert_eq!(l.state(), BrokerState::Connecting);
    // Each sleep followed one refused attempt (no busy loop).
    assert_eq!(b.observed(|o| o.daemon_upgrades), 9);
    let t = Instant::now();
    l.stop();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "stop waits for the sleep"
    );
    assert_eq!(l.state(), BrokerState::Off);
}

#[test]
fn a_401_waits_for_a_grant_deposit_without_retrying() {
    let b = FakeBroker::start(
        None,
        Script {
            require_grant: Some("good.grant".into()),
            ..Script::default()
        },
    );
    let (l, rid) = link(&b, quick_timing(), None);
    eventually("needs a grant", || l.state() == BrokerState::NeedsGrant);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        b.observed(|o| o.daemon_upgrades),
        1,
        "retried without a grant"
    );
    l.set_grant(Some("good.grant".into()));
    eventually("registered with the grant", || {
        l.state() == BrokerState::Registered { routing_id: rid }
    });
    assert_eq!(
        b.observed(|o| o.grants_seen.clone()),
        vec![None, Some("good.grant".to_owned())]
    );
}

#[test]
fn grant_expired_after_ok_waits_for_a_fresh_grant() {
    let b = FakeBroker::start(
        None,
        Script {
            end_after_ok: Some((
                Some(r#"{"t":"refused","reason":"grant_expired"}"#.into()),
                4401,
            )),
            ..Script::default()
        },
    );
    let (l, _) = link(&b, quick_timing(), None);
    eventually("needs a grant after 4401", || {
        l.state() == BrokerState::NeedsGrant
    });
    thread::sleep(Duration::from_millis(400));
    assert_eq!(b.observed(|o| o.daemon_upgrades), 1);
    // A deposit retries at once.
    l.set_grant(Some("fresh".into()));
    eventually("a retry after the deposit", || {
        b.observed(|o| o.daemon_upgrades) == 2
    });
}

#[test]
fn replaced_waits_the_full_backoff() {
    let b = FakeBroker::start(
        None,
        Script {
            end_after_ok: Some((None, 4409)),
            ..Script::default()
        },
    );
    let clock = Arc::new(FakeClock::new(vec![0.0, 0.0], 2));
    let (l, _) = link(&b, LinkTiming::default(), Some(clock.clone()));
    eventually("a sleep after 4409", || {
        !clock.sleeps.lock().unwrap().is_empty()
    });
    assert_eq!(clock.sleeps.lock().unwrap()[0], Duration::from_secs(60));
    eventually("refused: replaced", || {
        l.state()
            == BrokerState::Refused {
                reason: "replaced".into(),
                limit: None,
            }
    });
}

#[test]
fn refusals_show_their_reason_and_retry() {
    for (text, code, reason) in [
        (r#"{"t":"refused","reason":"full"}"#, 1013, "full"),
        (r#"{"t":"refused","reason":"conflict"}"#, 1008, "conflict"),
    ] {
        let b = FakeBroker::start(
            None,
            Script {
                refuse_registration: Some((Some(text.into()), code)),
                ..Script::default()
            },
        );
        let (l, _) = link(&b, quick_timing(), None);
        eventually("refused", || {
            l.state()
                == BrokerState::Refused {
                    reason: reason.into(),
                    limit: None,
                }
        });
        eventually("retried", || b.observed(|o| o.daemon_upgrades) >= 3);
    }
    // A bad signature's 1008 without `refused`.
    let b = FakeBroker::start(
        None,
        Script {
            refuse_registration: Some((None, 1008)),
            ..Script::default()
        },
    );
    let (l, _) = link(&b, quick_timing(), None);
    eventually("refused without a reason", || {
        matches!(l.state(), BrokerState::Refused { .. })
    });
}

#[test]
fn pings_keep_the_link_and_silence_ends_it() {
    let timing = LinkTiming {
        ping: Duration::from_millis(100),
        silence: Duration::from_millis(500),
        ..quick_timing()
    };
    let b = FakeBroker::start(None, Script::default());
    let (l, rid) = link(&b, timing, None);
    eventually("registered", || {
        l.state() == BrokerState::Registered { routing_id: rid }
    });
    thread::sleep(Duration::from_millis(1_500));
    assert!(b.observed(|o| o.pings) >= 5, "pings at the interval");
    assert_eq!(l.counters().0, 1, "answered pings keep one registration");

    let b = FakeBroker::start(
        None,
        Script {
            ignore_pings: true,
            ..Script::default()
        },
    );
    let (l, _) = link(&b, timing, None);
    eventually("a silent broker is left and re-registered", || {
        l.counters().0 >= 2
    });
}

#[test]
fn deny_is_sent_in_messages_of_at_most_64() {
    let b = FakeBroker::start(None, Script::default());
    let (l, rid) = link(&b, quick_timing(), None);
    // Queued before the registration: sent once registered.
    let ids: Vec<[u8; 16]> = (0..130u8).map(|i| [i; 16]).collect();
    l.deny(ids.clone());
    l.deny(vec![[0; 16]]); // a duplicate is not queued twice
    eventually("registered", || {
        l.state() == BrokerState::Registered { routing_id: rid }
    });
    eventually("all denies sent", || {
        b.observed(|o| o.denies.iter().map(Vec::len).sum::<usize>()) == 130
    });
    let sizes = b.observed(|o| o.denies.iter().map(Vec::len).collect::<Vec<_>>());
    assert_eq!(sizes, vec![64, 64, 2]);
    let sent: Vec<[u8; 16]> = b.observed(|o| o.denies.concat());
    assert_eq!(sent, ids);
}

#[test]
fn stop_is_prompt_while_registered() {
    let b = FakeBroker::start(None, Script::default());
    let (l, rid) = link(&b, LinkTiming::default(), None);
    eventually("registered", || {
        l.state() == BrokerState::Registered { routing_id: rid }
    });
    let t = Instant::now();
    l.stop();
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(l.state(), BrokerState::Off);
    l.stop();
}

#[test]
fn a_broker_kick_reconnects() {
    let b = FakeBroker::start(None, Script::default());
    let (l, _) = link(&b, quick_timing(), None);
    eventually("registered", || l.counters().0 == 1);
    b.kick_daemons(1001);
    eventually("registered again", || l.counters().0 == 2);
}

#[test]
fn plain_ws_only_where_the_policy_allows() {
    let id = Identity::generate().unwrap();
    let rid = [1; 16];
    let t = Ticket::sign(&id, 0, rid, now_ms() + 60_000).unwrap();
    // Parsed with the opt-in, dialled without it: refused before any
    // connection.
    let u = BrokerUrl::parse("ws://192.168.77.1:9", true).unwrap();
    match connect_client(
        &u,
        rid,
        &t,
        &AddressPolicy::default(),
        Instant::now() + WAIT,
    ) {
        Err(BrokerError::Policy(_)) => {}
        r => panic!("{:?}", r.err()),
    }
    assert!(BrokerUrl::parse("ws://192.168.77.1:9", false).is_err());
    assert!(BrokerUrl::parse("ws://broker.example", true).is_err());
    // A ticket for another route is refused locally.
    let b = FakeBroker::start(None, Script::default());
    match connect_client(
        &b.url(),
        [2; 16],
        &t,
        &AddressPolicy::default(),
        Instant::now() + WAIT,
    ) {
        Err(BrokerError::Malformed(_)) => {}
        r => panic!("{:?}", r.err()),
    }
    // `ws://localhost` resolves to loopback and is dialled.
    let by_name = BrokerUrl::parse(&format!("ws://localhost:{}", b.addr.port()), false).unwrap();
    match connect_client(
        &by_name,
        rid,
        &t,
        &AddressPolicy::default(),
        Instant::now() + WAIT,
    ) {
        Err(BrokerError::Refused(401)) => {}
        r => panic!("{:?}", r.err()),
    }
}

#[test]
fn secrets_stay_out_of_debug_and_errors() {
    let id = Arc::new(Identity::generate().unwrap());
    let b = FakeBroker::start(None, Script::default());
    let grant = "secret-grant-token".to_owned();
    let o = LinkOptions::new(
        b.url(),
        id.clone(),
        [3; 16],
        Some(grant.clone()),
        AddressPolicy::default(),
    );
    assert!(!format!("{o:?}").contains(&grant));
    let t = Ticket::sign(&*id, 0, [3; 16], now_ms() + 60_000).unwrap();
    let b64 = t.to_base64();
    assert!(!format!("{t:?}").contains(&b64[..20]));
    let e = connect_client(
        &b.url(),
        [3; 16],
        &t,
        &AddressPolicy::default(),
        Instant::now() + WAIT,
    )
    .err()
    .unwrap();
    assert!(!format!("{e} {e:?}").contains(&b64[..20]));
    let l = DaemonLink::start(o, Arc::new(NoSink));
    assert!(!format!("{l:?}").contains(&grant));
}
