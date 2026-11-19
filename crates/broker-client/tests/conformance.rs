//! The broker conformance suite (spec 27.3 BROKERC; 8.3 to 8.7 and the Go
//! broker's `WIRE.md`): every case runs against the in-process fake broker
//! and, when the services checkout is present, against the real Go broker
//! built offline from it. The client side is the product code: the daemon
//! link (registration with proof of possession, rendezvous, data sockets,
//! deny, grants) and the device's `connect_client`, with the inner TLS of
//! section 5 over the data sockets split by `duplex` (plain `ws` and the
//! outer `wss` with a test CA).

mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crabitty_broker_client::{
    AddressPolicy, BrokerError, BrokerState, BrokerUrl, CloseReason, DaemonLink, FLAG_SINGLE_USE,
    LinkOptions, RendezvousSink, Ticket, connect_client, duplex,
};
use crabitty_crypto::Identity;
use crabitty_grant::Service;
use crabitty_grant::testing::{Claims, TestGrantKey};
use crabitty_session_tls::{ConnPolicy, PinnedKeys, TlsTransport, client_config, server_config};
use crabitty_session_transport::{PeerKind, Transport};
use crabitty_ws::WsStream;
use support::{
    FakeBroker, GoBroker, GoOptions, Script, TestCa, WAIT, eventually, go_broker_binary, now_ms,
    quick_timing, skip_go,
};

/// A broker under test.
enum Server {
    Fake(FakeBroker),
    Go(GoBroker),
}

impl Server {
    fn url(&self) -> BrokerUrl {
        match self {
            Self::Fake(f) => f.url(),
            Self::Go(g) => g.url(),
        }
    }

    fn is_go(&self) -> bool {
        matches!(self, Self::Go(_))
    }

    fn go_log(&self) -> String {
        match self {
            Self::Go(g) => g.log(),
            Self::Fake(_) => String::new(),
        }
    }
}

/// The fake, then the Go broker when present.
fn servers(
    test: &str,
    ca: Option<Arc<TestCa>>,
    grant_seed: Option<[u8; 32]>,
    fake: Script,
) -> Vec<Server> {
    let mut v = vec![Server::Fake(FakeBroker::start(
        ca.as_ref().map(|c| c.server_config()),
        fake,
    ))];
    match go_broker_binary() {
        Some(bin) => v.push(Server::Go(GoBroker::start(
            &bin,
            &GoOptions {
                grant_seed,
                tls: ca,
            },
        ))),
        None => skip_go(test),
    }
    v
}

/// The daemon's side of the data sockets: a TLS server (5.2) echoing what
/// it reads.
struct EchoSink {
    daemon: Arc<Identity>,
    served: Arc<AtomicUsize>,
}

impl RendezvousSink for EchoSink {
    fn data_socket(&self, ws: WsStream) {
        let cfg = server_config(self.daemon.clone()).unwrap();
        let served = self.served.clone();
        thread::spawn(move || {
            let Ok(d) = duplex(ws) else { return };
            let Ok(acc) = TlsTransport::accept_with(
                d,
                cfg,
                PeerKind::Broker,
                Instant::now() + WAIT,
                ConnPolicy::default(),
            ) else {
                return;
            };
            served.fetch_add(1, Ordering::SeqCst);
            let mut t = acc.transport;
            let Ok(mut w) = t.split_writer() else { return };
            let mut buf = vec![0u8; 16 << 10];
            loop {
                match t.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if w.write_all(&buf[..n]).and_then(|()| w.flush()).is_err() {
                            break;
                        }
                    }
                }
            }
            t.shutdown();
        });
    }
}

struct Daemon {
    key: Arc<Identity>,
    rid: [u8; 16],
    link: DaemonLink,
    served: Arc<AtomicUsize>,
}

fn daemon_with(
    url: &BrokerUrl,
    policy: &AddressPolicy,
    key: Arc<Identity>,
    rid: [u8; 16],
    grant: Option<String>,
) -> Daemon {
    let served = Arc::new(AtomicUsize::new(0));
    let mut o = LinkOptions::new(url.clone(), key.clone(), rid, grant, policy.clone());
    o.timing = quick_timing();
    let link = DaemonLink::start(
        o,
        Arc::new(EchoSink {
            daemon: key.clone(),
            served: served.clone(),
        }),
    );
    Daemon {
        key,
        rid,
        link,
        served,
    }
}

fn daemon(url: &BrokerUrl, policy: &AddressPolicy) -> Daemon {
    daemon_with(
        url,
        policy,
        Arc::new(Identity::generate().unwrap()),
        crabitty_crypto::random().unwrap(),
        None,
    )
}

fn registered(d: &Daemon) {
    eventually("the daemon link registers", || {
        d.link.state() == BrokerState::Registered { routing_id: d.rid }
    });
}

fn ticket(d: &Daemon, flags: u8) -> Ticket {
    Ticket::sign(&*d.key, flags, d.rid, now_ms() + 600_000).unwrap()
}

/// A device's inner TLS client through the broker.
fn attach(
    url: &BrokerUrl,
    policy: &AddressPolicy,
    d: &Daemon,
    t: &Ticket,
) -> Result<TlsTransport, String> {
    let ws =
        connect_client(url, d.rid, t, policy, Instant::now() + WAIT).map_err(|e| e.to_string())?;
    let io = duplex(ws).map_err(|e| e.to_string())?;
    let device = Arc::new(Identity::generate().unwrap());
    let cfg = client_config(device, PinnedKeys::One(d.key.public())).unwrap();
    TlsTransport::connect_with(
        io,
        cfg,
        PeerKind::Broker,
        Instant::now() + WAIT,
        ConnPolicy::default(),
    )
    .map_err(|e| format!("{e:?}"))
}

/// Sends `n` bytes through the echo and reads them back, both at once.
fn echo(t: TlsTransport, n: usize) -> TlsTransport {
    let data: Vec<u8> = (0..n).map(|i| (i as u8).wrapping_mul(31)).collect();
    let mut w = t.split_writer().unwrap();
    let sent = data.clone();
    let writer = thread::spawn(move || {
        for c in sent.chunks(7_001) {
            w.write_all(c).unwrap();
        }
        w.flush().unwrap();
    });
    let mut t = t;
    let mut got = vec![0u8; n];
    t.read_exact(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == data, "the echoed bytes differ");
    t
}

fn plain() -> AddressPolicy {
    AddressPolicy::default()
}

#[test]
fn registration_rendezvous_and_inner_tls_through_the_broker() {
    for s in servers("registration_rendezvous", None, None, Script::default()) {
        let url = s.url();
        let d = daemon(&url, &plain());
        registered(&d);
        // `none` authorizer, no grant: no limits.
        assert_eq!(d.link.limits(), BTreeMap::new());
        let t = ticket(&d, 0);
        let tls = attach(&url, &plain(), &d, &t).unwrap();
        let tls = echo(tls, 300_000);
        assert_eq!(d.served.load(Ordering::SeqCst), 1);
        // A multi-use ticket works again, alongside the first.
        let tls2 = echo(attach(&url, &plain(), &d, &t).unwrap(), 70_000);
        tls.shutdown();
        tls2.shutdown();
        let (regs, failures) = d.link.counters();
        assert_eq!((regs, failures), (1, 0));
        // The broker's log holds no token (8.9; threat model).
        let log = s.go_log();
        assert!(
            !log.contains(&t.to_base64()),
            "the ticket is in the broker's log"
        );
        d.link.stop();
        assert_eq!(d.link.state(), BrokerState::Off);
    }
}

#[test]
fn every_ticket_failure_is_the_same_empty_401() {
    for s in servers("ticket_401", None, None, Script::default()) {
        let url = s.url();
        let d = daemon(&url, &plain());
        registered(&d);
        let other = Identity::generate().unwrap();
        let unknown: [u8; 16] = crabitty_crypto::random().unwrap();
        let now = now_ms();
        let cases: Vec<(&str, [u8; 16], Ticket)> = vec![
            (
                "unknown routing id",
                unknown,
                Ticket::sign(&*d.key, 0, unknown, now + 60_000).unwrap(),
            ),
            (
                "another key's signature",
                d.rid,
                Ticket::sign(&other, 0, d.rid, now + 60_000).unwrap(),
            ),
            (
                "expired",
                d.rid,
                Ticket::sign(&*d.key, 0, d.rid, now - 1).unwrap(),
            ),
            (
                "expiry beyond 24 h + 60 s",
                d.rid,
                Ticket::sign(&*d.key, 0, d.rid, now + 24 * 3_600_000 + 600_000).unwrap(),
            ),
        ];
        for (what, rid, t) in cases {
            match connect_client(&url, rid, &t, &plain(), Instant::now() + WAIT) {
                Err(BrokerError::Refused(401)) => {}
                Err(e) => panic!("{what}: {e}"),
                Ok(_) => panic!("{what}: accepted"),
            }
        }
        // A daemon that went away: the same 401.
        let t = ticket(&d, 0);
        d.link.stop();
        eventually("the broker drops the registration", || {
            matches!(
                connect_client(&url, d.rid, &t, &plain(), Instant::now() + WAIT),
                Err(BrokerError::Refused(401))
            )
        });
    }
}

#[test]
fn a_single_use_ticket_is_spent_when_accepted() {
    for s in servers("single_use", None, None, Script::default()) {
        let url = s.url();
        let d = daemon(&url, &plain());
        registered(&d);
        let t = ticket(&d, FLAG_SINGLE_USE);
        let tls = echo(attach(&url, &plain(), &d, &t).unwrap(), 1_000);
        match connect_client(&url, d.rid, &t, &plain(), Instant::now() + WAIT) {
            Err(BrokerError::Refused(401)) => {}
            other => panic!("a spent ticket: {:?}", other.err()),
        }
        tls.shutdown();
    }
}

#[test]
fn deny_closes_live_clients_and_refuses_the_ticket() {
    for s in servers("deny", None, None, Script::default()) {
        let url = s.url();
        let d = daemon(&url, &plain());
        registered(&d);
        let t = ticket(&d, 0);
        let mut tls = echo(attach(&url, &plain(), &d, &t).unwrap(), 1_000);
        d.link.deny(vec![t.ticket_id]);
        let mut b = [0u8; 16];
        let e = tls.read(&mut b);
        match e {
            Err(e) => assert_eq!(
                CloseReason::of_io(&e),
                Some(CloseReason::PolicyViolation),
                "{e}"
            ),
            Ok(n) => panic!("read {n} bytes after the deny"),
        }
        eventually("the denied ticket is refused", || {
            matches!(
                connect_client(&url, d.rid, &t, &plain(), Instant::now() + WAIT),
                Err(BrokerError::Refused(401))
            )
        });
        // Another ticket still works.
        let t2 = ticket(&d, 0);
        echo(attach(&url, &plain(), &d, &t2).unwrap(), 1_000).shutdown();
    }
}

#[test]
fn a_routing_id_held_by_another_key_is_a_conflict() {
    for s in servers("conflict", None, None, Script::default()) {
        let url = s.url();
        let a = daemon(&url, &plain());
        registered(&a);
        let b = daemon_with(
            &url,
            &plain(),
            Arc::new(Identity::generate().unwrap()),
            a.rid,
            None,
        );
        eventually("the second key is refused with conflict", || {
            b.link.state()
                == BrokerState::Refused {
                    reason: "conflict".into(),
                    limit: None,
                }
        });
        // The first registration is untouched.
        let tls = attach(&url, &plain(), &a, &ticket(&a, 0)).unwrap();
        echo(tls, 1_000).shutdown();
    }
}

#[test]
fn a_newer_registration_of_the_same_key_replaces_the_older() {
    for s in servers("replace", None, None, Script::default()) {
        let url = s.url();
        let a = daemon(&url, &plain());
        registered(&a);
        let b = daemon_with(&url, &plain(), a.key.clone(), a.rid, None);
        eventually("the older link sees 4409", || {
            a.link.state()
                == BrokerState::Refused {
                    reason: "replaced".into(),
                    limit: None,
                }
        });
        b.link.stop();
        // Without the newer one, the older registers again after its full
        // backoff.
        registered(&a);
    }
}

#[test]
fn outer_wss_with_a_test_ca() {
    let ca = Arc::new(TestCa::new());
    for s in servers("wss", Some(ca.clone()), None, Script::default()) {
        let url = s.url();
        assert!(url.is_tls());
        let policy = ca.policy();
        let d = daemon(&url, &policy);
        registered(&d);
        let t = ticket(&d, 0);
        // Full duplex through the split outer TLS on both ends.
        let tls = echo(attach(&url, &policy, &d, &t).unwrap(), 400_000);
        tls.shutdown();
        // Another CA, or the system's roots: refused before any upgrade.
        let other = TestCa::new().policy();
        for p in [other, AddressPolicy::default()] {
            match connect_client(&url, d.rid, &t, &p, Instant::now() + WAIT) {
                Err(BrokerError::Tls(_)) => {}
                r => panic!("an untrusted certificate: {:?}", r.err()),
            }
        }
        // `localhost` resolves to loopback and matches the certificate's
        // name.
        let by_name = BrokerUrl::parse(&format!("wss://localhost:{}", url.port()), false).unwrap();
        echo(attach(&by_name, &policy, &d, &t).unwrap(), 1_000).shutdown();
        d.link.stop();
    }
}

#[test]
fn grants_needed_deposited_and_named_limits() {
    let seed: [u8; 32] = crabitty_crypto::random().unwrap();
    let gk = TestGrantKey::from_seed(&seed);
    let key = Arc::new(Identity::generate().unwrap());
    let now_s = now_ms() / 1000;
    let mint = |k: &TestGrantKey, svc: Service| {
        k.sign(&Claims {
            svc,
            sub: key.key_id(),
            acct: [7; 16],
            iat: now_s,
            exp: now_s + 3600,
            lim: BTreeMap::from([
                ("tunnel.clients".to_owned(), 1),
                ("other.name".to_owned(), 5),
            ]),
        })
    };
    let good = mint(&gk, Service::Tunnel);
    let wrong_key = mint(&TestGrantKey::generate(), Service::Tunnel);
    let wrong_svc = mint(&gk, Service::Sync);
    let fake = Script {
        require_grant: Some(good.clone()),
        limits: BTreeMap::from([("tunnel.clients".to_owned(), 1)]),
        ..Script::default()
    };
    for s in servers("grants", None, Some(seed), fake) {
        let url = s.url();
        let rid: [u8; 16] = crabitty_crypto::random().unwrap();
        let d = daemon_with(&url, &plain(), key.clone(), rid, None);
        eventually("no grant: needs one", || {
            d.link.state() == BrokerState::NeedsGrant
        });
        for bad in [&wrong_key, &wrong_svc] {
            d.link.set_grant(Some(bad.clone()));
            thread::sleep(Duration::from_millis(300));
            eventually("a bad grant: needs one", || {
                d.link.state() == BrokerState::NeedsGrant
            });
        }
        d.link.set_grant(Some(good.clone()));
        registered(&d);
        // Only the broker's `tunnel.*` names come back.
        assert_eq!(
            d.link.limits(),
            BTreeMap::from([("tunnel.clients".to_owned(), 1)])
        );
        let t = ticket(&d, 0);
        let first = echo(attach(&url, &plain(), &d, &t).unwrap(), 1_000);
        if s.is_go() {
            // A second client at `tunnel.clients` = 1: upgraded, then
            // closed 4429; the daemon hears `refused` `limit`.
            let mut ws = connect_client(&url, d.rid, &t, &plain(), Instant::now() + WAIT).unwrap();
            let mut b = [0u8; 1];
            let e = ws.read(&mut b).unwrap_err();
            assert_eq!(CloseReason::of_io(&e), Some(CloseReason::Limit), "{e}");
            eventually("the daemon hears the limit refusal", || {
                d.link.last_refusal() == Some(("limit".into(), Some("tunnel.clients".into())))
            });
            let log = s.go_log();
            assert!(!log.contains(&good), "the grant is in the broker's log");
        }
        first.shutdown();
    }
}
