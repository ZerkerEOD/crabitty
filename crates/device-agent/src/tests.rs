//! The agent against a fake daemon over real TLS 1.3 on loopback
//! (`testutil::FakeDaemon`): connect (routes, preference, pins, key
//! change, host names), pairing in both forms with `JoinFetch`, notices
//! (rotation accepted and refused, epochs), ticket renewal at 6 h. The
//! same flows against the real daemon are in `tests/daemon.rs` and, with
//! the Go broker, `tests/hosted.rs`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_broker_client::Ticket;
use crabitty_crypto::{Identity, KeyId, KeySigner, PublicKey};
use crabitty_pairing::{KnownDaemon, PairUri, Role, Secret};
use crabitty_session_client::{Connection, DaemonNotice};
use crabitty_session_proto::msg::{ControlMsg, DeviceRole, ErrorAbout, ErrorCode};

use super::*;
use crate::testutil::{FakeDaemon, Script, TestAgent, agent, agent_with_clock, hello, offered};

const T: Duration = Duration::from_secs(10);

fn soon() -> Instant {
    Instant::now() + T
}

fn now_ms() -> u64 {
    super::system_ms()
}

fn silent() -> Script {
    Arc::new(|_| Vec::new())
}

fn entry(key: &PublicKey, endpoints: &[String]) -> KnownDaemon {
    KnownDaemon {
        key: key.clone(),
        next_key: None,
        name: "host".into(),
        endpoints: endpoints.to_vec(),
        broker: None,
        role: Role::ReadWrite,
        notify_epoch: 1,
        key_changed: None,
        device_key: None,
    }
}

fn plant(t: &TestAgent, d: KnownDaemon) {
    t.agent.known.add(d).unwrap().unwrap();
}

/// A loopback port nothing listens on.
fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    drop(l);
    a.to_string()
}

fn ticket_for(k: &Identity, rid: [u8; 16], exp_ms: u64) -> Ticket {
    Ticket::sign(k, 0, rid, exp_ms).unwrap()
}

// ------------------------------------------------------------- connect

#[test]
fn connects_directly_with_the_pin_and_remembers_the_route() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k.clone(), offered(), silent());
    plant(&t, entry(&k.public(), &[closed_port(), fake.endpoint()]));
    let c = t
        .agent
        .connect(&k.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    assert_eq!(c.route, Route::Direct(fake.addr));
    assert_eq!(c.daemon_key, k.public());
    assert!(!format!("{c:?}").contains("exporter"));
    // The server saw this device's key; the exporters agree.
    let acc = fake.accepted.recv_timeout(T).unwrap();
    assert_eq!(acc.client_key, t.device.public());
    assert_eq!(
        acc.exporter.exporter("pair v1", None).unwrap(),
        c.exporter.exporter("pair v1", None).unwrap()
    );
    // The transport carries the session protocol.
    let conn = Connection::open(c.transport, hello()).unwrap();
    assert_eq!(conn.server().daemon_key_id, Some(k.key_id().0));
    drop(conn);
    // Remembered: tried first next time.
    assert_eq!(
        t.agent.last_route(&k.key_id()),
        Some(Route::Direct(fake.addr))
    );
    let c = t
        .agent
        .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
        .unwrap();
    assert_eq!(c.route, Route::Direct(fake.addr));
}

#[test]
fn host_names_are_resolved_for_direct_endpoints() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k.clone(), offered(), silent());
    plant(
        &t,
        entry(&k.public(), &[format!("localhost:{}", fake.addr.port())]),
    );
    let c = t
        .agent
        .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
        .unwrap();
    assert!(matches!(c.route, Route::Direct(a) if a.ip().is_loopback()));
}

#[test]
fn another_key_is_a_key_change_kept_in_the_file() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k, offered(), silent());
    let pinned = Identity::generate().unwrap().public();
    plant(&t, entry(&pinned, &[fake.endpoint()]));
    assert_eq!(
        t.agent
            .connect(&pinned.key_id(), RoutePref::Auto, None, soon())
            .unwrap_err(),
        AgentError::KeyChanged
    );
    let d = t.agent.known().unwrap().daemons.remove(0);
    assert_eq!(
        d.key_changed.unwrap().presented,
        Some(fake.key.key_id()),
        "the mark names the presented key"
    );
    // Refused without dialling until paired again; a new agent (a
    // restart) reads the mark.
    drop(fake);
    let again = DeviceAgent::new(t.agent.config.clone(), t.device.clone(), t.keys.clone()).unwrap();
    assert_eq!(
        again
            .connect(&pinned.key_id(), RoutePref::Auto, None, soon())
            .unwrap_err(),
        AgentError::KeyChanged
    );
}

#[test]
fn unreachable_and_expired_routes() {
    let t = agent();
    let a = Identity::generate().unwrap().public();
    plant(&t, entry(&a, &[closed_port()]));
    assert!(matches!(
        t.agent.connect(&a.key_id(), RoutePref::Auto, None, soon()),
        Err(AgentError::Unreachable(_))
    ));
    // Hosted only, with no hosted route.
    assert!(matches!(
        t.agent
            .connect(&a.key_id(), RoutePref::HostedOnly, None, soon()),
        Err(AgentError::Unreachable(_))
    ));
    // A hosted route whose ticket is missing, then expired: "expired".
    let b = Identity::generate().unwrap();
    let mut d = entry(&b.public(), &[]);
    d.broker = Some(("http://127.0.0.1:9".into(), [7; 16]));
    plant(&t, d);
    assert_eq!(
        t.agent
            .connect(&b.key_id(), RoutePref::Auto, None, soon())
            .unwrap_err(),
        AgentError::Expired
    );
    let old = ticket_for(&b, [7; 16], now_ms() - 1);
    store::put_ticket(&*t.keys, &b.key_id(), &old.to_bytes()).unwrap();
    assert_eq!(
        t.agent
            .connect(&b.key_id(), RoutePref::HostedOnly, None, soon())
            .unwrap_err(),
        AgentError::Expired
    );
    assert_eq!(t.agent.ticket_expiry(&b.key_id()), Some(old.exp_ms));
    // Not paired at all.
    assert!(matches!(
        t.agent
            .connect(&KeyId([9; 16]), RoutePref::Auto, None, soon()),
        Err(AgentError::Invalid(_))
    ));
}

#[test]
fn a_live_ticket_dials_the_broker_after_the_direct_budget() {
    // The broker URL points at a closed loopback port: the attempt fails
    // as unreachable, after the direct endpoint was tried within 2 s.
    let t = agent();
    let b = Identity::generate().unwrap();
    let mut d = entry(&b.public(), &["192.0.2.1:7443".into()]);
    let broker = closed_port();
    // What the system takes to refuse a connection to that port: at once
    // on Linux; on Windows about two seconds, as it tries again after the
    // refusal. The dial to the broker pays it once on top of the budget.
    let refused = {
        let at = Instant::now();
        assert!(std::net::TcpStream::connect(&broker).is_err());
        at.elapsed()
    };
    d.broker = Some((format!("http://{broker}"), [7; 16]));
    plant(&t, d);
    let live = ticket_for(&b, [7; 16], now_ms() + 3_600_000);
    store::put_ticket(&*t.keys, &b.key_id(), &live.to_bytes()).unwrap();
    let start = Instant::now();
    let e = t
        .agent
        .connect(&b.key_id(), RoutePref::Auto, None, soon())
        .unwrap_err();
    assert!(matches!(e, AgentError::Unreachable(_)), "{e:?}");
    let took = start.elapsed();
    println!("OBSERVED: a refused connection took {refused:?}; the attempt took {took:?}");
    assert!(
        took < Duration::from_secs(4) + refused,
        "the 2 s budget: {took:?} (a refusal takes {refused:?})"
    );
}

// ------------------------------------------------------------- pairing

fn invitation(fake: &FakeDaemon, join: bool, expires_ms: u64) -> PairUri {
    PairUri {
        daemon_key_id: fake.key.key_id(),
        daemon_name: "fake host".into(),
        endpoints: vec![fake.endpoint()],
        broker: None,
        inv_id: [4; 16],
        secret: Secret::new(&[5; 32]),
        expires_ms,
        role: Role::ReadWrite,
        join: join.then(|| Secret::new(&[6; 32])),
    }
}

fn pairing_script(rid: Option<([u8; 16], Arc<Identity>)>) -> Script {
    Arc::new(move |m| match m {
        ControlMsg::PairRequest { .. } => vec![ControlMsg::Paired {
            role: DeviceRole::Admin,
            daemon_name: "the host\u{7}".into(),
            notify_epoch: 1,
            ticket: rid
                .as_ref()
                .map(|(r, k)| ticket_for(k, *r, now_ms() + 86_400_000).to_bytes().to_vec()),
        }],
        ControlMsg::JoinFetch { .. } => vec![ControlMsg::JoinWrap {
            wrap: vec![0x77; crabitty_pairing::JOIN_WRAP_LEN],
        }],
        _ => vec![ControlMsg::Error {
            code: ErrorCode::Invalid,
            message: "no".into(),
            about: ErrorAbout::Request,
        }],
    })
}

#[test]
fn pairs_by_uri_stores_the_daemon_k_notify_and_the_join_wrap() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k.clone(), offered(), pairing_script(None));
    let uri = invitation(&fake, true, now_ms() + 120_000).to_string();
    let out = t.agent.pair_uri(&uri, true, soon()).unwrap();
    assert_eq!(out.role, Role::Admin);
    assert_eq!(out.daemon.key, k.public());
    assert_eq!(out.daemon.name, "the host", "sanitised");
    assert_eq!(out.daemon.endpoints, vec![fake.endpoint()]);
    let j = out.join.expect("the join wrap");
    assert_eq!(j.inv_id, [4; 16]);
    assert_eq!(j.j, Secret::new(&[6; 32]));
    assert_eq!(j.wrap.expose().len(), crabitty_pairing::JOIN_WRAP_LEN);
    // The proof was bound to this TLS session.
    let acc = fake.accepted.recv_timeout(T).unwrap();
    let got = fake.received.lock().unwrap().clone();
    let ControlMsg::PairRequest {
        inv_id,
        proof,
        name,
        platform,
        ..
    } = &got[0]
    else {
        panic!("{got:?}")
    };
    assert_eq!(*inv_id, [4; 16]);
    assert_eq!(name, "test phone");
    assert_eq!(*platform, Platform::Android);
    let x = acc.exporter.exporter("pair v1", None).unwrap();
    assert!(crabitty_pairing::pair_proof_verify(
        &[5; 32],
        &[4; 16],
        &t.device.public(),
        &x,
        proof
    ));
    assert!(matches!(got[1], ControlMsg::JoinFetch { inv_id } if inv_id == [4; 16]));
    // K_notify(1) is the server's own derivation.
    let kn = acc
        .exporter
        .exporter("notify v1", Some(&1u32.to_be_bytes()))
        .unwrap();
    assert_eq!(*t.agent.k_notify(&k.key_id(), 1).unwrap(), kn);
    // The file has it; connect works with it.
    assert_eq!(t.agent.known().unwrap().daemons, vec![out.daemon.clone()]);
    t.agent
        .connect(&k.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    // The install id file exists (0600, 32 hex digits and a newline).
    let id = std::fs::read_to_string(t.dir.0.join("device").join("install-id")).unwrap();
    assert_eq!(id.trim_end().len(), 32);
}

#[test]
fn without_join_no_join_fetch_and_the_ticket_is_kept() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(
        k.clone(),
        offered(),
        pairing_script(Some(([8; 16], k.clone()))),
    );
    let uri = invitation(&fake, true, now_ms() + 120_000).to_string();
    let out = t.agent.pair_uri(&uri, false, soon()).unwrap();
    assert!(out.join.is_none());
    assert!(
        !fake
            .received
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, ControlMsg::JoinFetch { .. }))
    );
    assert!(t.agent.ticket_expiry(&k.key_id()).is_some());
}

#[test]
fn pairing_refusals() {
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k.clone(), offered(), pairing_script(None));
    // Expired, by the agent's clock, before anything is dialled.
    let t = agent_with_clock(Some(|| u64::MAX / 2));
    let uri = invitation(&fake, false, now_ms() + 60_000).to_string();
    assert_eq!(
        t.agent.pair_uri(&uri, false, soon()).unwrap_err(),
        AgentError::Expired
    );
    assert!(fake.received.lock().unwrap().is_empty());
    // Malformed.
    let t = agent();
    assert!(matches!(
        t.agent.pair_uri("nonsense", false, soon()),
        Err(AgentError::Invalid(_))
    ));
    // Another key known at the same endpoint: nothing is sent.
    let other = Identity::generate().unwrap().public();
    plant(&t, entry(&other, &[fake.endpoint()]));
    assert_eq!(
        t.agent.pair_uri(&uri, false, soon()).unwrap_err(),
        AgentError::Exists
    );
    assert!(fake.received.lock().unwrap().is_empty());
    // The URI pins another key than the daemon presents.
    let t = agent();
    let mut u = invitation(&fake, false, now_ms() + 60_000);
    u.daemon_key_id = KeyId([1; 16]);
    assert_eq!(
        t.agent.pair_uri(&u.to_string(), false, soon()).unwrap_err(),
        AgentError::KeyChanged
    );
    // The daemon refuses the proof.
    let refusing = FakeDaemon::start(
        k,
        offered(),
        Arc::new(|_| {
            vec![ControlMsg::Error {
                code: ErrorCode::Forbidden,
                message: "DAEMON TEXT".into(),
                about: ErrorAbout::Request,
            }]
        }),
    );
    let e = t
        .agent
        .pair_uri(
            &invitation(&refusing, false, now_ms() + 60_000).to_string(),
            false,
            soon(),
        )
        .unwrap_err();
    assert_eq!(
        e,
        AgentError::Refused("the host refused the pairing".into())
    );
    assert!(t.agent.known().unwrap().daemons.is_empty());
}

#[test]
fn pairs_by_short_code_in_two_steps() {
    let t = agent();
    let k = Arc::new(Identity::generate().unwrap());
    let fake = FakeDaemon::start(k.clone(), offered(), pairing_script(None));
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[9; 16]);
    let typed = format!("localhost:{}", fake.addr.port());
    // Step 1: the key id, nothing sent.
    let id = t.agent.pair_check(&typed, &code, soon()).unwrap();
    assert_eq!(id, k.key_id().0);
    let _ = fake.accepted.recv_timeout(T).unwrap();
    // Step 2, pinned to the confirmed key.
    let out = t.agent.pair_short(&typed, &code, id, soon()).unwrap();
    assert_eq!(out.daemon.endpoints, vec![typed.clone()]);
    assert!(out.join.is_none());
    let acc = fake.accepted.recv_timeout(T).unwrap();
    let got = fake.received.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "step 1 sent nothing: {got:?}");
    let ControlMsg::PairRequest { inv_id, proof, .. } = &got[0] else {
        panic!("{got:?}")
    };
    assert_eq!(*inv_id, crabitty_pairing::short_inv_id([1, 2, 3, 4]));
    let x = acc.exporter.exporter("pair v1", None).unwrap();
    assert_eq!(
        *proof,
        crabitty_pairing::pair_proof_short(&[9; 16], [1, 2, 3, 4], &t.device.public(), &x)
    );
    // A key other than the confirmed one: nothing is sent.
    let t2 = agent();
    assert_eq!(
        t2.agent
            .pair_short(&typed, &code, [3; 16], soon())
            .unwrap_err(),
        AgentError::KeyChanged
    );
    assert!(matches!(
        t2.agent.pair_check(&typed, "bad code", soon()),
        Err(AgentError::Invalid(_))
    ));
    assert!(matches!(
        t2.agent.pair_check("no port", &code, soon()),
        Err(AgentError::Invalid(_))
    ));
    assert!(matches!(
        t2.agent.pair_check(&closed_port(), &code, soon()),
        Err(AgentError::Unreachable(_))
    ));
}

#[test]
fn one_pairing_at_a_time() {
    let t = agent();
    t.agent
        .pairing
        .store(true, std::sync::atomic::Ordering::Release);
    let code = crabitty_pairing::short_code_encode([1, 2, 3, 4], &[9; 16]);
    assert_eq!(
        t.agent
            .pair_check("127.0.0.1:1", &code, soon())
            .unwrap_err(),
        AgentError::Limited
    );
}

// ------------------------------------------------------------- notices

fn rotation(old: &Identity, next: &Identity) -> DaemonNotice {
    let m = crabitty_pairing::rotate_daemon_message(&old.key_id(), &next.key_id());
    DaemonNotice::Rotation {
        next_public: next.public().sec1(),
        sig_old: old.sign(&m),
        sig_next: next.sign(&m),
    }
}

#[test]
fn a_verified_rotation_is_acked_and_the_next_key_promoted_on_connect() {
    let t = agent();
    let a = Arc::new(Identity::generate().unwrap());
    let b = Arc::new(Identity::generate().unwrap());
    let fa = FakeDaemon::start(a.clone(), offered(), silent());
    plant(&t, entry(&a.public(), &[fa.endpoint()]));
    let c = t
        .agent
        .connect(&a.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    store::put_ticket(&*t.keys, &a.key_id(), &[1; 106]).unwrap();
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, rotation(&a, &b)),
        NoticeAction::Ack {
            next_key_id: b.key_id().0
        }
    );
    let d = t.agent.known().unwrap().daemons.remove(0);
    assert_eq!(d.next_key, Some(b.public()));
    // The same notice again: still acknowledged, nothing changes.
    assert!(matches!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, rotation(&a, &b)),
        NoticeAction::Ack { .. }
    ));
    // The daemon switched: the endpoint presents the next key. The pins
    // accept it, it becomes the only key, the secrets move with it.
    drop(fa);
    let fb = FakeDaemon::start(b.clone(), offered(), silent());
    let mut d = t.agent.known().unwrap().daemons.remove(0);
    d.endpoints = vec![fb.endpoint()];
    t.agent.known.add(d).unwrap().unwrap();
    let c = t
        .agent
        .connect(&a.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    assert_eq!(c.daemon_key, b.public());
    let d = t.agent.known().unwrap().daemons.remove(0);
    assert_eq!((d.key.clone(), d.next_key), (b.public(), None));
    assert!(
        t.agent.k_notify(&b.key_id(), 1).is_none(),
        "none was stored"
    );
    assert!(
        t.keys
            .get(&store::service(), &store::ticket_name(&b.key_id()))
            .unwrap()
            .is_some()
    );
    assert!(
        t.agent
            .connect(&b.key_id(), RoutePref::Auto, None, soon())
            .is_ok()
    );
}

#[test]
fn a_rotation_that_fails_verification_closes_and_marks_the_host() {
    let t = agent();
    let a = Arc::new(Identity::generate().unwrap());
    let b = Identity::generate().unwrap();
    let mallory = Identity::generate().unwrap();
    let fa = FakeDaemon::start(a.clone(), offered(), silent());
    plant(&t, entry(&a.public(), &[fa.endpoint()]));
    let c = t
        .agent
        .connect(&a.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    // Signed by the next key and someone else, not by the pinned key.
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, rotation(&mallory, &b)),
        NoticeAction::Close { key_changed: true }
    );
    let d = t.agent.known().unwrap().daemons.remove(0);
    assert!(d.key_changed.is_some() && d.next_key.is_none());
    assert_eq!(
        t.agent
            .connect(&a.key_id(), RoutePref::Auto, None, soon())
            .unwrap_err(),
        AgentError::KeyChanged
    );
    // A notice from a daemon this device does not know: nothing to do.
    assert_eq!(
        t.agent
            .on_notice(&KeyId([2; 16]), &c.exporter, rotation(&a, &b)),
        NoticeAction::Forward
    );
}

#[test]
fn epochs_go_forward_with_k_notify_from_this_connection() {
    let t = agent();
    let a = Arc::new(Identity::generate().unwrap());
    let fa = FakeDaemon::start(a.clone(), offered(), silent());
    plant(&t, entry(&a.public(), &[fa.endpoint()]));
    store::put_k_notify(&*t.keys, &a.key_id(), 1, &[1; 32]).unwrap();
    let c = t
        .agent
        .connect(&a.key_id(), RoutePref::Auto, None, soon())
        .unwrap();
    let acc = fa.accepted.recv_timeout(T).unwrap();
    let want = |e: u32| {
        acc.exporter
            .exporter("notify v1", Some(&e.to_be_bytes()))
            .unwrap()
    };
    // Below the stored epoch: close.
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, DaemonNotice::NotifyEpoch(0)),
        NoticeAction::Close { key_changed: false }
    );
    // The stored epoch again (10.2 as amended in Phase 7: a daemon repeats
    // an epoch the device has not acknowledged): this connection's key
    // replaces it and it is acknowledged.
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, DaemonNotice::NotifyEpoch(1)),
        NoticeAction::AckEpoch { epoch: 1 }
    );
    assert_eq!(*t.agent.k_notify(&a.key_id(), 1).unwrap(), want(1));
    assert_eq!(t.agent.known().unwrap().daemons[0].notify_epoch, 1);
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, DaemonNotice::NotifyEpoch(2)),
        NoticeAction::AckEpoch { epoch: 2 }
    );
    assert_eq!(
        t.agent
            .on_notice(&a.key_id(), &c.exporter, DaemonNotice::NotifyEpoch(3)),
        NoticeAction::AckEpoch { epoch: 3 }
    );
    assert_eq!(*t.agent.k_notify(&a.key_id(), 3).unwrap(), want(3));
    assert_eq!(*t.agent.k_notify(&a.key_id(), 2).unwrap(), want(2));
    assert!(
        t.agent.k_notify(&a.key_id(), 1).is_none(),
        "older epochs go"
    );
    assert_eq!(t.agent.known().unwrap().daemons[0].notify_epoch, 3);
    // Forget removes the entry and its secrets.
    store::put_ticket(&*t.keys, &a.key_id(), &[1; 106]).unwrap();
    t.agent.forget(&a.key_id()).unwrap();
    assert!(t.agent.known().unwrap().daemons.is_empty());
    assert!(t.agent.k_notify(&a.key_id(), 3).is_none());
    assert!(t.agent.k_notify(&a.key_id(), 2).is_none());
    assert!(
        t.keys
            .get(&store::service(), &store::ticket_name(&a.key_id()))
            .unwrap()
            .is_none()
    );
    t.agent.forget(&a.key_id()).unwrap();
}

// ------------------------------------------------------------- tickets

/// A daemon that answers `TicketRenew` with `answer`.
fn renewing(k: Arc<Identity>, answer: Arc<dyn Fn() -> ControlMsg + Send + Sync>) -> FakeDaemon {
    FakeDaemon::start(
        k,
        offered(),
        Arc::new(move |m| match m {
            ControlMsg::TicketRenew => vec![answer()],
            _ => Vec::new(),
        }),
    )
}

fn hosted_entry(k: &Identity, fake: &FakeDaemon) -> KnownDaemon {
    let mut d = entry(&k.public(), &[fake.endpoint()]);
    d.broker = Some(("http://127.0.0.1:9".into(), [7; 16]));
    d
}

#[test]
fn a_ticket_is_renewed_below_six_hours_and_checked() {
    let now = now_ms();
    let k = Arc::new(Identity::generate().unwrap());
    let issued = ticket_for(&k, [8; 16], now + 86_400_000);
    let answer = {
        let b = issued.to_bytes().to_vec();
        Arc::new(move || ControlMsg::TicketIssued {
            ticket: b.clone(),
            broker_url: "http://127.0.0.1:10".into(),
        })
    };
    let fake = renewing(k.clone(), answer);
    let t = agent();
    plant(&t, hosted_entry(&k, &fake));
    let open = || {
        let c = t
            .agent
            .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
            .unwrap();
        Connection::open(c.transport, hello()).unwrap()
    };
    // 7 h left: not due, nothing sent.
    let held = ticket_for(&k, [7; 16], now + 7 * 3_600_000);
    store::put_ticket(&*t.keys, &k.key_id(), &held.to_bytes()).unwrap();
    let mut conn = open();
    assert!(
        !t.agent
            .renew_ticket_if_due(&k.key_id(), &mut conn, now)
            .unwrap()
    );
    assert!(fake.received.lock().unwrap().is_empty());
    // An hour later, less than 6 h: renewed; the new routing id and URL
    // are recorded (the daemon took a new route).
    assert!(
        t.agent
            .renew_ticket_if_due(&k.key_id(), &mut conn, now + 3_600_001)
            .unwrap()
    );
    assert_eq!(t.agent.ticket_expiry(&k.key_id()), Some(issued.exp_ms));
    let d = t.agent.known().unwrap().daemons.remove(0);
    assert_eq!(d.broker, Some(("http://127.0.0.1:10".into(), [8; 16])));
    // A host without a hosted route has nothing to renew.
    let plain = Identity::generate().unwrap();
    plant(&t, entry(&plain.public(), &["127.0.0.1:2".into()]));
    assert!(
        !t.agent
            .renew_ticket_if_due(&plain.key_id(), &mut conn, now)
            .unwrap()
    );
}

#[test]
fn a_renewed_ticket_that_fails_its_checks_is_refused() {
    let now = now_ms();
    let k = Arc::new(Identity::generate().unwrap());
    let stranger = Identity::generate().unwrap();
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "too long",
            ticket_for(&k, [7; 16], now + 2 * 86_400_000)
                .to_bytes()
                .to_vec(),
            "http://127.0.0.1:9",
        ),
        (
            "already expired",
            ticket_for(&k, [7; 16], now - 1).to_bytes().to_vec(),
            "http://127.0.0.1:9",
        ),
        (
            "not the daemon's",
            ticket_for(&stranger, [7; 16], now + 3_600_000)
                .to_bytes()
                .to_vec(),
            "http://127.0.0.1:9",
        ),
        (
            "single use",
            Ticket::sign(
                &*k,
                crabitty_broker_client::FLAG_SINGLE_USE,
                [7; 16],
                now + 3_600_000,
            )
            .unwrap()
            .to_bytes()
            .to_vec(),
            "http://127.0.0.1:9",
        ),
        (
            "bad URL",
            ticket_for(&k, [7; 16], now + 3_600_000).to_bytes().to_vec(),
            "ftp://x",
        ),
    ];
    for (what, bytes, url) in cases {
        let url = url.to_owned();
        let fake = renewing(
            k.clone(),
            Arc::new(move || ControlMsg::TicketIssued {
                ticket: bytes.clone(),
                broker_url: url.clone(),
            }),
        );
        let t = agent();
        plant(&t, hosted_entry(&k, &fake));
        let c = t
            .agent
            .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
            .unwrap();
        let mut conn = Connection::open(c.transport, hello()).unwrap();
        assert!(
            matches!(
                t.agent.renew_ticket_if_due(&k.key_id(), &mut conn, now),
                Err(AgentError::Refused(_))
            ),
            "{what}"
        );
        assert_eq!(t.agent.ticket_expiry(&k.key_id()), None, "{what}");
    }
    // A daemon without a broker registration: nothing renewed, no error.
    let fake = renewing(
        k.clone(),
        Arc::new(|| ControlMsg::Error {
            code: ErrorCode::Unsupported,
            message: "this daemon has no broker registration".into(),
            about: ErrorAbout::Request,
        }),
    );
    let t = agent();
    plant(&t, hosted_entry(&k, &fake));
    let c = t
        .agent
        .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
        .unwrap();
    let mut conn = Connection::open(c.transport, hello()).unwrap();
    assert!(
        !t.agent
            .renew_ticket_if_due(&k.key_id(), &mut conn, now)
            .unwrap()
    );
}

/// `Forbidden` to `TicketRenew` is the unpaired path's answer (the key is
/// not, or no longer, registered): the refusal says so in the one text a
/// caller can match on; any other refusal says the ticket was not renewed.
#[test]
fn a_renewal_refused_forbidden_says_not_paired() {
    let now = now_ms();
    let k = Arc::new(Identity::generate().unwrap());
    for (code, want) in [
        (ErrorCode::Forbidden, crate::NOT_PAIRED),
        (ErrorCode::Failed, "the host did not renew the ticket"),
    ] {
        let fake = renewing(
            k.clone(),
            Arc::new(move || ControlMsg::Error {
                code,
                message: "no".into(),
                about: ErrorAbout::Request,
            }),
        );
        let t = agent();
        plant(&t, hosted_entry(&k, &fake));
        let c = t
            .agent
            .connect(&k.key_id(), RoutePref::DirectOnly, None, soon())
            .unwrap();
        let mut conn = Connection::open(c.transport, hello()).unwrap();
        match t.agent.renew_ticket_if_due(&k.key_id(), &mut conn, now) {
            Err(AgentError::Refused(m)) => assert_eq!(m, want, "{code:?}"),
            r => panic!("{code:?}: {r:?}"),
        }
    }
}

#[test]
fn errors_and_debug_never_show_secrets() {
    let t = agent();
    let dbg = format!("{:?}", t.agent);
    assert!(dbg.contains("DeviceAgent") && !dbg.contains("keys"));
    let uri = PairUri {
        daemon_key_id: KeyId([1; 16]),
        daemon_name: "h".into(),
        endpoints: vec![closed_port()],
        broker: None,
        inv_id: [4; 16],
        secret: Secret::new(&[0x5a; 32]),
        expires_ms: now_ms() + 60_000,
        role: Role::ReadWrite,
        join: None,
    }
    .to_string();
    let e = t.agent.pair_uri(&uri, false, soon()).unwrap_err();
    let secret_b64 = &uri[uri.find("&s=").unwrap() + 3..uri.find("&x=").unwrap()];
    assert!(!e.to_string().contains(secret_b64));
    assert!(!format!("{e:?}").contains(secret_b64));
}

#[test]
fn a_missing_state_directory_is_an_empty_list() {
    let t = agent();
    assert!(t.agent.known().unwrap().daemons.is_empty());
    assert_eq!(t.agent.ticket_expiry(&KeyId([0; 16])), None);
    assert!(t.agent.k_notify(&KeyId([0; 16]), 1).is_none());
    t.agent.forget(&KeyId([0; 16])).unwrap();
}

#[test]
fn the_agent_is_send_and_sync() {
    fn f<T: Send + Sync>() {}
    f::<DeviceAgent>();
    let _ = Arc::new(Identity::generate().unwrap()) as Arc<dyn KeySigner>;
}
