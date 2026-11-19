//! The broker service's tests (supporter-services 27.3 BROKERD; 8.3 to
//! 8.5, 4.4, 6.3, 7.7, 9.6): with a fake link (no network), with an
//! in-process splice for the data path, and against the Go broker when the
//! services checkout is present.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_broker_client::{
    AddressPolicy, BrokerError, BrokerUrl, FLAG_SINGLE_USE, LinkTiming, Ticket, connect_client,
    duplex,
};
use crabitty_crypto::{Identity, KeyId, KeySigner};
use crabitty_grant::testing::TestGrantKey;
use crabitty_session_proto::msg::{ClientKind, ControlMsg};
use crabitty_session_tls::{ConnPolicy, PinnedKeys, TlsTransport, client_config};
use crabitty_session_transport::{PeerKind, Role};

use super::testkit::{
    Devices, FakeConnector, FakeRoutes, FakeServices, GoBroker, go_broker, skip_go, tunnel_grant,
    ws_pair,
};
use super::{BrokerOptions, BrokerService, SystemConnector, tickets, wanted};
use crate::listen::testkit::{
    FakeSink, Served, client_hello, frame, pair_request, read_control, send, wait_until,
};
use crate::listen::{NetLimits, Rate};
use crate::msg::{BrokerPort, BrokerState};

const WAIT: Duration = Duration::from_secs(10);

fn config(tunnel: Option<&str>) -> crabitty_config::Config {
    let mut c = crabitty_config::Config::default();
    if let Some(t) = tunnel {
        c.broker.enabled = true;
        c.services.tunnel = t.into();
    }
    c
}

fn relaxed() -> NetLimits {
    NetLimits {
        per_addr_handshakes: Rate {
            per_minute: 6000,
            burst: 100,
        },
        per_addr_unpaired: Rate {
            per_minute: 6000,
            burst: 100,
        },
        ..NetLimits::default()
    }
}

struct H {
    svc: Arc<BrokerService>,
    links: Arc<FakeConnector>,
    routes: Arc<FakeRoutes>,
    devices: Arc<Devices>,
    services: Arc<FakeServices>,
    key: Arc<Mutex<Arc<Identity>>>,
    served: Receiver<Served>,
    wall: Arc<AtomicU64>,
}

impl H {
    fn key(&self) -> Arc<Identity> {
        self.key.lock().unwrap().clone()
    }

    fn wait_links(&self, n: usize) {
        assert!(
            wait_until(WAIT, || self.links.count() >= n),
            "link {n} did not start"
        );
    }
}

fn harness_with(
    limits: NetLimits,
    connector: Option<Arc<dyn super::Connector>>,
) -> (H, BrokerOptions) {
    let key = Arc::new(Mutex::new(crate::listen::testkit::identity()));
    let links = Arc::new(FakeConnector::default());
    let routes = Arc::new(FakeRoutes::default());
    let devices = Devices::new();
    let services = Arc::new(FakeServices::default());
    let wall = Arc::new(AtomicU64::new(1_800_000_000_000));
    let k2 = Arc::clone(&key);
    let w2 = Arc::clone(&wall);
    let mut o = BrokerOptions::new(
        Arc::new(move || {
            let k: Arc<dyn KeySigner> = k2.lock().unwrap().clone();
            Ok(k)
        }),
        Some(devices.clone() as Arc<dyn crate::msg::DevicesPort>),
        Some(routes.clone() as Arc<dyn super::RoutingIds>),
        Arc::new(|_: &str| {}),
    );
    o.connector = connector.unwrap_or_else(|| links.clone());
    o.limits = limits;
    o.tick = Duration::from_millis(20);
    o.wall_ms = Arc::new(move || w2.load(Ordering::SeqCst));
    let (_, served) = std::sync::mpsc::channel();
    (
        H {
            svc: BrokerService::new(BrokerOptions::new(
                Arc::new(|| Err("unused".into())),
                None,
                None,
                Arc::new(|_: &str| {}),
            )),
            links,
            routes,
            devices,
            services,
            key,
            served,
            wall,
        },
        o,
    )
}

/// A started service over the fake link, its connections into a
/// [`FakeSink`].
fn harness(tunnel: Option<&str>) -> H {
    let (mut h, o) = harness_with(relaxed(), None);
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.set_services(h.services.clone());
    h.svc.attach(sink, &config(tunnel));
    h
}

const URL: &str = "http://127.0.0.1:9";

#[test]
fn devices_get_the_service_url_form_of_the_broker() {
    for (configured, shown) in [
        (
            "https://Broker.Example/base/",
            "https://broker.example/base",
        ),
        ("wss://broker.example:8443", "https://broker.example:8443"),
        ("http://127.0.0.1:9", "http://127.0.0.1:9"),
        ("http://[::1]:9", "http://[::1]:9"),
    ] {
        let u = BrokerUrl::parse(configured, false).unwrap();
        let d = super::device_url(&u);
        assert_eq!(d, shown);
        // The broker client reads it back as the same broker, and the
        // pairing URI's service-URL check takes it (7.2).
        assert_eq!(BrokerUrl::parse(&d, false).unwrap(), u);
        assert!(
            crabitty_grant::ServiceUrl::parse_with(&d, crabitty_grant::Service::Tunnel, true)
                .is_ok(),
            "{d}"
        );
    }
}

#[test]
fn the_configuration_turns_the_link_on_and_off() {
    assert_eq!(wanted(&config(None)).unwrap(), None);
    let mut c = config(None);
    c.broker.enabled = true;
    assert!(wanted(&c).unwrap_err().contains("services.tunnel"));
    // A refused URL never quotes it (it may carry a credential).
    c.services.tunnel = "ws://TESTKEY-canary@8.8.8.8".into();
    assert!(!wanted(&c).unwrap_err().contains("TESTKEY"));
    // Plain ws to a private address needs the opt-in.
    c.services.tunnel = "http://192.168.1.2:80".into();
    assert!(wanted(&c).is_err());
    c.broker.allow_plain_private = true;
    assert!(wanted(&c).unwrap().unwrap().allow_plain_private);

    let h = harness(None);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.links.count(), 0);
    assert_eq!(h.svc.state(), BrokerState::Off);
    h.svc.reconfigure(&config(Some(URL)));
    h.wait_links(1);
    let l = h.links.last();
    assert_eq!(l.url, BrokerUrl::parse(URL, false).unwrap());
    assert_eq!(Some(l.rid), *h.routes.rid.lock().unwrap());
    assert_eq!(l.key, h.key().public());
    assert_eq!(h.svc.state(), BrokerState::Connecting);
    l.register();
    assert_eq!(h.svc.state(), BrokerState::Registered { routing_id: l.rid });
    // The same configuration again changes nothing.
    h.svc.reconfigure(&config(Some(URL)));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.links.count(), 1);
    // Another URL: a new link on the same route.
    h.svc.reconfigure(&config(Some("http://127.0.0.1:10")));
    h.wait_links(2);
    assert!(l.is_stopped());
    assert_eq!(h.links.last().rid, l.rid);
    // Off.
    h.svc.reconfigure(&config(None));
    assert!(wait_until(WAIT, || h.links.last().is_stopped()));
    assert_eq!(h.svc.state(), BrokerState::Off);
    h.svc.stop();
}

#[test]
fn a_refused_registry_keeps_the_link_off() {
    let (mut h, o) = harness_with(relaxed(), None);
    *h.devices.refused.lock().unwrap() = Some("planted".into());
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.attach(sink, &config(Some(URL)));
    assert!(wait_until(WAIT, || h
        .svc
        .last_error()
        .is_some_and(|e| e.contains("refused"))));
    assert_eq!(h.links.count(), 0);
    assert_eq!(h.svc.state(), BrokerState::Off);
}

#[test]
fn denied_ids_are_queued_at_start_and_before_every_reconnection() {
    let (mut h, o) = harness_with(relaxed(), None);
    let now = h.wall.load(Ordering::SeqCst);
    *h.devices.denied.lock().unwrap() = vec![([1; 16], now + 1000), ([2; 16], now - 1)];
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.attach(sink, &config(Some(URL)));
    h.wait_links(1);
    let l = h.links.last();
    assert!(wait_until(WAIT, || l.denied() == vec![[1; 16]]));
    // A revoked device's renewed ticket joins the list.
    l.register();
    let dev = KeyId([9; 16]);
    let (t, _) = h.svc.ticket(&dev).unwrap();
    h.devices.revoke(dev);
    assert_eq!(l.denied(), vec![[1; 16], t.ticket_id]);
    // The broker forgets on restart: before the next registration the
    // whole list is queued again (the link's reconnection hook).
    h.devices.denied.lock().unwrap().push(([3; 16], now + 1000));
    (l.hook)();
    assert_eq!(
        l.denied(),
        vec![[1; 16], t.ticket_id, [1; 16], [3; 16], t.ticket_id]
    );
    // Expired ids are dropped.
    h.wall.store(now + 2000, Ordering::SeqCst);
    let before = l.denies.lock().unwrap().len();
    (l.hook)();
    let after = l.denies.lock().unwrap();
    assert_eq!(after.len(), before + 1, "the ticket still lives a day");
    assert_eq!(after.last().unwrap(), &vec![t.ticket_id]);
}

#[test]
fn tickets_have_two_forms_and_need_a_registration() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    let dev = KeyId([5; 16]);
    assert!(h.svc.ticket(&dev).is_none(), "not registered yet");
    l.register();
    let now = h.wall.load(Ordering::SeqCst);
    let key = h.key().public();
    let (t, url) = h.svc.ticket(&dev).unwrap();
    assert_eq!(url, URL);
    assert_eq!(t.flags, 0);
    assert_eq!(t.routing_id, l.rid);
    assert_eq!(t.exp_ms, now + tickets::DEVICE_TICKET_MS);
    assert!(t.verify(&key));
    let (i, _) = h.svc.ticket(&tickets::INVITATION).unwrap();
    assert_eq!(i.flags, FLAG_SINGLE_USE);
    assert_eq!(i.exp_ms, now + tickets::INVITATION_TICKET_MS);
    assert!(i.verify(&key));
    assert_ne!(i.ticket_id, t.ticket_id);
    // Round trip of the wire form.
    assert_eq!(Ticket::from_bytes(&t.to_bytes()).unwrap(), t);
}

#[test]
fn a_lowered_role_keeps_the_tickets_and_a_revocation_denies_them() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    l.register();
    let k = crate::listen::testkit::identity();
    h.devices.inner.add(&k.public(), Role::ReadOnly, false);
    let (t, _) = h.svc.ticket(&k.key_id()).unwrap();
    let base = l.denied().len();
    // Still registered (a lowered role fires the listeners too, 4.4).
    h.devices.revoke(k.key_id());
    assert_eq!(l.denied().len(), base);
    // An id never registered stands for a removed device.
    let gone = KeyId([7; 16]);
    let (t2, _) = h.svc.ticket(&gone).unwrap();
    h.devices.revoke(gone);
    assert_eq!(l.denied()[base..], [t2.ticket_id]);
    assert_ne!(t.ticket_id, t2.ticket_id);
    // The registry's own denials go straight through.
    h.svc.deny(vec![[4; 16]]);
    assert_eq!(l.denied().last(), Some(&[4; 16]));
}

#[test]
fn only_a_tunnel_grant_for_this_key_reaches_the_link() {
    let gk = TestGrantKey::generate();
    let (mut h, o) = harness_with(relaxed(), None);
    // A grant for another subject is not presented.
    *h.services.grant.lock().unwrap() = Some(tunnel_grant(&gk, KeyId([1; 16])));
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.set_services(h.services.clone());
    h.svc.attach(sink, &config(Some(URL)));
    h.wait_links(1);
    let l = h.links.last();
    assert_eq!(l.start_grant, None);
    // The service agent gets one for this daemon key: the link has it at
    // the next tick, and the deny list is queued before it reconnects.
    let g = tunnel_grant(&gk, h.key().key_id());
    *h.services.grant.lock().unwrap() = Some(g.clone());
    assert!(wait_until(WAIT, || l.grants.lock().unwrap().last()
        == Some(&Some(g.clone()))));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        l.grants.lock().unwrap().len(),
        1,
        "an unchanged grant is not re-sent"
    );
    // The broker asks for a grant (expired): the service asks the agent at
    // every tick and passes the renewed one on.
    *l.state.lock().unwrap() = BrokerState::NeedsGrant;
    let asked = h.services.asked.load(Ordering::SeqCst);
    assert!(wait_until(WAIT, || h.services.asked.load(Ordering::SeqCst) > asked + 2));
    // A renewed grant (another expiry, so another token).
    let now = crate::persist::now_ms() / 1000;
    let g2 = gk.sign(&crabitty_grant::testing::Claims {
        svc: crabitty_grant::Service::Tunnel,
        sub: h.key().key_id(),
        acct: [0; 16],
        iat: now,
        exp: now + 7200,
        lim: std::collections::BTreeMap::new(),
    });
    assert_ne!(g2, g);
    *h.services.grant.lock().unwrap() = Some(g2.clone());
    assert!(wait_until(WAIT, || l.grants.lock().unwrap().last()
        == Some(&Some(g2.clone()))));
    // A relay grant is not a tunnel grant.
    let now = crate::persist::now_ms() / 1000;
    let relay = gk.sign(&crabitty_grant::testing::Claims {
        svc: crabitty_grant::Service::Relay,
        sub: h.key().key_id(),
        acct: [0; 16],
        iat: now,
        exp: now + 3600,
        lim: std::collections::BTreeMap::new(),
    });
    *h.services.grant.lock().unwrap() = Some(relay);
    assert!(wait_until(WAIT, || l.grants.lock().unwrap().last() == Some(&None)));
}

#[test]
fn deny_full_rotates_the_routing_id() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    l.register();
    let (old, _) = h.svc.ticket(&KeyId([8; 16])).unwrap();
    h.svc.deny(vec![[6; 16]]);
    *l.refusal.lock().unwrap() = Some(("deny_full".into(), None));
    h.wait_links(2);
    assert!(l.is_stopped());
    let n = h.links.last();
    assert_ne!(n.rid, l.rid);
    assert_eq!(h.routes.rotations.load(Ordering::SeqCst), 1);
    assert_eq!(h.svc.routing_id(), Some(n.rid));
    // Old-route tickets are not sent to the new route.
    h.devices.revoke(KeyId([8; 16]));
    (n.hook)();
    assert!(!n.denied().contains(&old.ticket_id));
    // Explicit rotation (`devices rotate-route`).
    h.svc.rotate_route();
    h.wait_links(3);
    assert_ne!(h.links.last().rid, n.rid);
}

#[test]
fn a_daemon_key_switch_registers_the_new_key_on_the_same_route() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    l.register();
    let old = h.key().public();
    let next = crate::listen::testkit::identity();
    *h.key.lock().unwrap() = next.clone();
    h.svc.daemon_switched();
    h.wait_links(2);
    assert!(l.is_stopped());
    let n = h.links.last();
    assert_eq!(n.key, next.public());
    assert_ne!(n.key, old);
    assert_eq!(n.rid, l.rid);
    n.register();
    let (t, _) = h.svc.ticket(&KeyId([3; 16])).unwrap();
    assert!(t.verify(&next.public()) && !t.verify(&old));
}

/// The device's side of a brokered connection over `ws`.
fn device_tls(ws: crabitty_ws::WsStream, device: Arc<Identity>, daemon: &Identity) -> TlsTransport {
    let cfg = client_config(device, PinnedKeys::One(daemon.public())).unwrap();
    TlsTransport::connect_with(
        duplex(ws).unwrap(),
        cfg,
        PeerKind::Broker,
        Instant::now() + WAIT,
        ConnPolicy::default(),
    )
    .unwrap()
}

#[test]
fn data_sockets_are_served_as_broker_peers_with_their_exporter() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    let device = crate::listen::testkit::identity();
    h.devices.inner.add(&device.public(), Role::ReadWrite, true);
    let (d, c) = ws_pair();
    let sink = Arc::clone(&l.sink);
    std::thread::spawn(move || sink.data_socket(d));
    let client = device_tls(c, device.clone(), &h.key());
    let s = h.served.recv_timeout(WAIT).expect("served");
    let p = s.t.peer();
    assert_eq!(p.kind, PeerKind::Broker);
    assert_eq!(p.bridge_addr, None, "the daemon sees only the broker (6.2)");
    assert_eq!(p.device.as_ref().unwrap().key_id, device.key_id().hex());
    assert!(p.admin);
    assert_eq!(p.role_ceiling, Role::ReadWrite);
    // The exporter reaches the connection layer: equal on both ends.
    assert_eq!(
        s.exporter.exporter("pair v1", None),
        Some(client.exporter("pair v1", None).unwrap())
    );
    assert_eq!(h.svc.served(), 1);
}

#[test]
fn an_unknown_key_over_the_broker_takes_the_pairing_path() {
    let h = harness(Some(URL));
    h.wait_links(1);
    let l = h.links.last();
    let device = crate::listen::testkit::identity();
    let (d, c) = ws_pair();
    let sink = Arc::clone(&l.sink);
    std::thread::spawn(move || sink.data_socket(d));
    let mut client = device_tls(c, device.clone(), &h.key());
    send(&mut client, &frame(client_hello(ClientKind::Mobile))).unwrap();
    assert!(matches!(
        read_control(&mut client),
        Some(ControlMsg::ServerHello { .. })
    ));
    send(&mut client, &frame(pair_request())).unwrap();
    assert!(matches!(
        read_control(&mut client),
        Some(ControlMsg::Paired { .. })
    ));
    let seen = h.devices.inner.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].peer.kind, PeerKind::Broker);
    assert_eq!(
        seen[0].exporter,
        Some(client.exporter("pair v1", None).unwrap())
    );
    // Then it continues as an attach connection.
    let s = h.served.recv_timeout(WAIT).expect("served after pairing");
    assert_eq!(s.t.peer().kind, PeerKind::Broker);
}

#[test]
fn pre_handshake_bounds_close_sockets_and_count() {
    let limits = NetLimits {
        per_addr_handshakes: Rate {
            per_minute: 1,
            burst: 1,
        },
        handshake_timeout: Duration::from_millis(200),
        ..relaxed()
    };
    let (mut h, o) = harness_with(limits, None);
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.attach(sink, &config(Some(URL)));
    h.wait_links(1);
    let l = h.links.last();
    // A client that never speaks: the handshake times out.
    let (d1, _c1) = ws_pair();
    l.sink.data_socket(d1);
    assert_eq!(h.svc.counters().auth_failures, 1);
    // The broker as one source: the rate is spent.
    let (d2, c2) = ws_pair();
    let start = Instant::now();
    l.sink.data_socket(d2);
    assert!(
        start.elapsed() < Duration::from_millis(150),
        "refused at once"
    );
    assert_eq!(h.svc.counters().rate_limited, 1);
    assert!(crate::listen::testkit::closed_within(c2, WAIT));
}

// ------------------------------------------------------------ the Go broker

fn quick() -> LinkTiming {
    LinkTiming {
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        poll: Duration::from_millis(100),
        connect: Duration::from_secs(5),
        data_open: Duration::from_secs(5),
        ..LinkTiming::default()
    }
}

fn attach_through(
    url: &BrokerUrl,
    rid: [u8; 16],
    t: &Ticket,
) -> Result<crabitty_ws::WsStream, BrokerError> {
    connect_client(
        url,
        rid,
        t,
        &AddressPolicy::default(),
        Instant::now() + WAIT,
    )
}

#[test]
fn go_broker_registration_tickets_and_the_deny_list_across_a_restart() {
    let Some(bin) = go_broker() else {
        skip_go("go_broker_registration_tickets_and_the_deny_list_across_a_restart");
        return;
    };
    let go = GoBroker::start(&bin, "127.0.0.1:0");
    let addr = go.addr;
    let connector = Arc::new(SystemConnector {
        policy: AddressPolicy::default(),
        timing: quick(),
    });
    let (mut h, mut o) = harness_with(relaxed(), Some(connector));
    o.wall_ms = Arc::new(crate::persist::now_ms);
    let (sink, rx) = FakeSink::new();
    h.svc = BrokerService::new(o);
    h.served = rx;
    h.svc.attach(sink, &config(Some(&go.url())));
    assert!(
        wait_until(WAIT, || matches!(
            h.svc.state(),
            BrokerState::Registered { .. }
        )),
        "registered: {:?}",
        h.svc.state()
    );
    let rid = h.svc.routing_id().unwrap();
    let url = BrokerUrl::parse(&go.url(), false).unwrap();
    // A paired device attaches through the broker with its ticket.
    let device = crate::listen::testkit::identity();
    h.devices
        .inner
        .add(&device.public(), Role::ReadWrite, false);
    let (t, turl) = h.svc.ticket(&device.key_id()).unwrap();
    assert_eq!(BrokerUrl::parse(&turl, false).unwrap(), url);
    let ws = attach_through(&url, rid, &t).unwrap();
    let client = device_tls(ws, device.clone(), &h.key());
    let s = h.served.recv_timeout(WAIT).expect("served");
    assert_eq!(s.t.peer().kind, PeerKind::Broker);
    assert_eq!(
        s.exporter.exporter("pair v1", None),
        Some(client.exporter("pair v1", None).unwrap())
    );
    // A removed device's renewed ticket is refused once denied.
    let gone = KeyId([0x42; 16]);
    let (tg, _) = h.svc.ticket(&gone).unwrap();
    assert!(attach_through(&url, rid, &tg).is_ok());
    h.devices.revoke(gone);
    assert!(wait_until(WAIT, || matches!(
        attach_through(&url, rid, &tg),
        Err(BrokerError::Refused(401))
    )));
    // An id the registry denied while the link was up (not sent yet: the
    // registry's own `deny` call is not made here).
    let (tr, _) = h.svc.ticket(&KeyId([0x43; 16])).unwrap();
    h.devices
        .denied
        .lock()
        .unwrap()
        .push((tr.ticket_id, tr.exp_ms));
    // The broker restarts and forgets its deny list (8.5): the link
    // reconnects, registers again and sends the list again.
    let regs = h.svc.link().unwrap().counters().0;
    drop(go);
    let go = GoBroker::start(&bin, &addr.to_string());
    assert!(
        wait_until(Duration::from_secs(20), || h.svc.link().is_some_and(|l| l
            .counters()
            .0
            > regs
            && matches!(l.state(), BrokerState::Registered { .. }))),
        "registered again: {:?}",
        h.svc.state()
    );
    for denied in [&tg, &tr] {
        assert!(
            wait_until(WAIT, || matches!(
                attach_through(&url, rid, denied),
                Err(BrokerError::Refused(401))
            )),
            "a denied ticket works after the broker's restart"
        );
    }
    // A fresh ticket still works.
    let (t2, _) = h.svc.ticket(&device.key_id()).unwrap();
    let ws = attach_through(&url, rid, &t2).unwrap();
    let _client = device_tls(ws, device, &h.key());
    assert!(h.served.recv_timeout(WAIT).is_ok());
    h.svc.stop();
    drop(go);
}
