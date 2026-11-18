//! The hosted relay additions (supporter-services spec 10.1, 10.3; this
//! crate's `WIRE.md`) against the in-process fake relay (`support`) with
//! grants from the grant crate's fake grant service: grant enrolment,
//! renewal and `lapsed`, the inbox's `service_ends`, push registration and
//! sending, the payload's sealing and trial decryption with its bounds,
//! and the strictness of the answer additions.

mod support;

use std::sync::{Arc, Mutex};

use hermitty_crypto::{Identity, KeyId};
use hermitty_grant::testing::{Claims, FakeGrantService};
use hermitty_grant::{
    Grant, GrantOutcome, Platform, Service, ServiceUrl, Subject, SubjectClass, request_grants,
};
use hermitty_relay_client::answers::{parse_inbox, parse_push_registration};
use hermitty_relay_client::push::{MAX_AGE_MS, MAX_DAEMONS, MAX_FUTURE_MS, MAX_TRIAL_KEYS};
use hermitty_relay_client::{
    BeatResult, Clock, ErrorCode, Exchange, ExchangeError, HeldWatch, HttpRequest, HttpResponse,
    Intervals, ManualClock, Notice, NoticeHost, NoticeKind, NotifyKey, PushDelivery, PushOutcome,
    PushPayload, PushProvider, PushReceiver, PushToken, RelayAgent, RelayError, RelayUrl,
    Sequencer, SignedBy, Watcher, collapse_id, delete_push, enroll_with_grant, grant_header_name,
    k_push, open_push, open_push_indexed, public_key_header_name, register_push, seal_notice,
    seal_push, send_push,
};
use support::{FakeRelay, ORIGIN, Shared, kid};

const T0: u64 = 1_800_000_000_000;
const DAY_MS: u64 = 86_400_000;
const HANDLE: [u8; 16] = [0x5a; 16];
const HOST_ID: &str = "3f9c0a1e5b7d2c48";
const EVENT: &str = "01KAB3CDEFGHJKMNPQRSTVWXYZ";

fn url() -> RelayUrl {
    RelayUrl::parse(ORIGIN).unwrap()
}

/// Records every request (for header and redaction checks) and forwards
/// it to the shared fake relay.
struct Tap {
    inner: Shared,
    seen: Mutex<Vec<HttpRequest>>,
}

impl Exchange for Tap {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.seen.lock().unwrap().push(r.clone());
        self.inner.exchange(r)
    }
}

impl Tap {
    fn last(&self) -> HttpRequest {
        self.seen.lock().unwrap().last().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

struct World {
    relay: Arc<FakeRelay>,
    ex: Tap,
    grants: FakeGrantService,
    clock: Arc<ManualClock>,
    seqs: Arc<Sequencer>,
    host: Arc<Identity>,
    desk: Arc<Identity>,
    url: RelayUrl,
}

impl World {
    fn new() -> Self {
        let relay = FakeRelay::new(T0);
        let grants = FakeGrantService::new();
        grants.set_now(Some(T0 / 1000));
        relay.set_grant_key(grants.grant_key());
        Self {
            ex: Tap {
                inner: Shared(relay.clone()),
                seen: Mutex::new(Vec::new()),
            },
            relay,
            grants,
            clock: Arc::new(ManualClock::new(T0)),
            seqs: Arc::new(Sequencer::in_memory()),
            host: Arc::new(Identity::generate().unwrap()),
            desk: Arc::new(Identity::generate().unwrap()),
            url: url(),
        }
    }

    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
        self.relay.clock.advance(ms);
    }

    /// A relay grant for `id` from the fake grant service, through the
    /// grant crate's client (spec 9.3).
    fn grant(&self, id: &Identity, class: SubjectClass) -> Grant {
        self.grants.set_now(Some(self.clock.wall_ms() / 1000));
        let u = ServiceUrl::parse("http://127.0.0.1:9/", Service::Relay).unwrap();
        let out = request_grants(
            &self.grants,
            &u,
            &[Subject {
                key: id.public(),
                class,
                platform: Platform::Linux,
                install_id: [7; 16],
                name: None,
            }],
        )
        .unwrap();
        match out.into_iter().next().unwrap() {
            GrantOutcome::Granted(g) => g,
            o => panic!("{o:?}"),
        }
    }

    fn agent(&self) -> RelayAgent {
        RelayAgent::new(
            url(),
            self.host.clone(),
            self.seqs.clone(),
            self.clock.clone(),
            Intervals {
                interval_s: 60,
                deadline_s: 180,
            },
            false,
        )
        .unwrap()
    }

    fn device(&self) -> SignedBy<'_> {
        SignedBy {
            relay: &self.url,
            key: &*self.desk,
            seqs: &self.seqs,
            clock: &*self.clock,
        }
    }

    fn watcher(&self, key: &NotifyKey) -> Watcher {
        let mut w = Watcher::new(
            url(),
            self.desk.clone(),
            self.seqs.clone(),
            self.clock.clone(),
        );
        w.set_wait(0);
        w.hold(HeldWatch {
            handle: HANDLE,
            key: key.clone(),
            host_id: HOST_ID.into(),
            host_label: "prod1".into(),
            deadline_s: 180,
        });
        w
    }
}

fn notice(kind: NoticeKind) -> Notice {
    Notice {
        kind,
        host: NoticeHost {
            id: HOST_ID.into(),
            label: "prod1".into(),
            tags: vec![],
        },
        prepared_at: T0,
    }
}

#[test]
fn grant_enrolment_renewal_lapse_and_service_ends_end_to_end() {
    let w = World::new();
    let mut a = w.agent();
    let g = w.grant(&w.host, SubjectClass::Daemon);
    let ans = a.enroll_with_grant(&w.ex, g.raw()).unwrap();
    assert_eq!(ans.daemon, w.host.key_id().0);
    assert!(a.is_enrolled() && !a.is_lapsed());

    // The request: the grant scheme, no token, the grant kept out of Debug.
    let r = w.ex.last();
    assert_eq!(
        r.header("authorization"),
        Some(format!("Grant {}", g.raw()).as_str())
    );
    assert!(!format!("{r:?}").contains(g.raw()));

    // Heartbeats and a watch, as in Phase 5.
    w.advance(60_000);
    assert_eq!(a.tick(&w.ex), Some(Ok(())));
    let key = NotifyKey::from_bytes([0x33; 32]);
    let u = seal_notice(&key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
    let rc = seal_notice(&key, &HANDLE, &notice(NoticeKind::Recovered)).unwrap();
    a.put_watch(&w.ex, &HANDLE, &w.desk.public(), &u, &rc)
        .unwrap();
    let mut watcher = w.watcher(&key);
    assert!(watcher.step(&w.ex).is_empty());
    assert!(watcher.service_ends().is_empty());
    assert_eq!(watcher.watches()[0].service_ends_ms, None);

    // From 24 h before the grant's expiry the watcher learns the end.
    let exp_ms = g.exp_s * 1000;
    w.advance(exp_ms - DAY_MS + 1000 - w.clock.wall_ms());
    assert_eq!(a.heartbeat(&w.ex), Ok(()));
    assert!(watcher.step(&w.ex).is_empty());
    assert_eq!(watcher.service_ends(), vec![(HANDLE, exp_ms)]);
    assert_eq!(watcher.watches()[0].service_ends_ms, Some(exp_ms));

    // Past the expiry without renewal: heartbeats answer `lapsed` and no
    // alarm fires for the daemon.
    let to_lapse = exp_ms + 1 - w.clock.wall_ms();
    w.advance(to_lapse);
    let e = a.heartbeat(&w.ex).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Lapsed));
    assert!(e.to_string().contains("lapsed"));
    assert!(a.is_lapsed());
    w.advance(10 * 60_000);
    w.relay.tick();
    assert!(
        watcher.step(&w.ex).is_empty(),
        "no notice for a lapsed daemon"
    );

    // A renewal (a fresh grant) ends the lapse; the next heartbeat is due
    // at once and the watcher's end disappears.
    let g2 = w.grant(&w.host, SubjectClass::Daemon);
    assert!(g2.exp_s > g.exp_s);
    a.renew_grant(&w.ex, g2.raw()).unwrap();
    let r = w.ex.last();
    assert_eq!((r.method.as_str(), r.target()), ("PUT", "/v1/daemon/grant"));
    assert_eq!(
        a.next_due_ms(),
        Some(w.clock.mono_ms()),
        "heartbeat due at once"
    );
    assert_eq!(a.tick(&w.ex), Some(Ok(())));
    assert!(!a.is_lapsed());
    assert!(matches!(a.last(), BeatResult::Ok { .. }));
    w.advance(5_000);
    let _ = watcher.step(&w.ex);
    assert!(watcher.service_ends().is_empty());
}

#[test]
fn grant_enrolment_refusals() {
    let w = World::new();
    let mut a = w.agent();
    // A grant for another subject, for another service, or not a grant.
    let other = w.grant(&w.desk, SubjectClass::Device);
    let e = a.enroll_with_grant(&w.ex, other.raw()).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Unauthorized));
    assert!(!e.to_string().contains(other.raw()));
    let sync = w.grants.key().sign(&Claims {
        svc: Service::Sync,
        sub: w.host.key_id(),
        acct: [0; 16],
        iat: T0 / 1000,
        exp: T0 / 1000 + 3600,
        lim: Default::default(),
    });
    assert_eq!(
        a.enroll_with_grant(&w.ex, &sync).unwrap_err().code(),
        Some(ErrorCode::Unauthorized)
    );
    // Malformed grants are refused before anything is sent.
    let n = w.ex.count();
    for bad in [
        "",
        "nodot",
        "a.b.c",
        "a b.c",
        &format!("{}.x", "a".repeat(2047)),
    ] {
        let e = a.enroll_with_grant(&w.ex, bad).unwrap_err();
        assert!(matches!(e, RelayError::Invalid(_)), "{bad}");
    }
    assert_eq!(w.ex.count(), n);
    assert!(!a.is_enrolled());
    // The free function does the same and checks the answer's key id.
    let g = w.grant(&w.host, SubjectClass::Daemon);
    let ans = enroll_with_grant(&w.ex, &url(), &*w.host, g.raw(), Intervals::default()).unwrap();
    assert_eq!(ans.daemon, w.host.key_id().0);
    // Renewal needs an enrolment and a grant for the daemon.
    assert_eq!(a.renew_grant(&w.ex, g.raw()), Err(RelayError::NotEnrolled));
    a.enroll_with_grant(&w.ex, g.raw()).unwrap();
    assert_eq!(
        a.renew_grant(&w.ex, other.raw()).unwrap_err().code(),
        Some(ErrorCode::Unauthorized)
    );
    // A Phase 5 token enrolment still works next to it (static authorizer).
    w.relay.add_token("enrol-token 2026");
    let mut b = RelayAgent::new(
        url(),
        Arc::new(Identity::generate().unwrap()),
        w.seqs.clone(),
        w.clock.clone(),
        Intervals::default(),
        false,
    )
    .unwrap();
    b.enroll(
        &w.ex,
        &hermitty_relay_client::EnrollToken::parse("enrol-token 2026").unwrap(),
    )
    .unwrap();
}

fn payload(id: &str, session: &str, at_ms: u64) -> PushPayload {
    PushPayload::new(id, "command.finished", session, "make finished", at_ms).unwrap()
}

#[test]
fn push_register_send_open_gone_and_delete_end_to_end() {
    let w = World::new();
    let mut a = w.agent();
    let g = w.grant(&w.host, SubjectClass::Daemon);
    a.enroll_with_grant(&w.ex, g.raw()).unwrap();

    // The device registers (a `static`/`remote` relay needs its grant).
    w.relay.state.lock().unwrap().require_device_grant = true;
    let token = PushToken::parse(&format!("fake:{}", w.desk.key_id().hex())).unwrap();
    let dev = w.device();
    let e = register_push(&w.ex, &dev, None, PushProvider::Fake, &token).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Unauthorized));
    let dg = w.grant(&w.desk, SubjectClass::Device);
    let push_id = register_push(&w.ex, &dev, Some(dg.raw()), PushProvider::Fake, &token).unwrap();
    let r = w.ex.last();
    assert_eq!((r.method.as_str(), r.target()), ("POST", "/v1/push"));
    assert_eq!(r.header(&grant_header_name()), Some(dg.raw()));
    assert_eq!(
        r.header(&public_key_header_name()),
        Some(hermitty_relay_client::encoding::b64_encode(&w.desk.public().sec1()).as_str())
    );
    let shown = format!("{r:?}");
    assert!(!shown.contains(dg.raw()), "grant header redacted");
    assert_eq!(
        w.relay.state.lock().unwrap().pushes[&kid_hex(&push_id)].device,
        kid(&w.desk)
    );

    // The daemon seals with K_push of the pairing's K_notify and sends.
    let k_notify = [0x77; 32];
    let p = payload(EVENT, "build", T0);
    let sealed = seal_push(&k_push(&k_notify), &push_id, &p).unwrap();
    let collapse = collapse_id(&k_notify, "session-1");
    assert_eq!(
        a.send_push(&w.ex, &push_id, &sealed, Some(&collapse)),
        Ok(PushOutcome::Accepted)
    );
    let d = w.relay.delivered();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].sealed, sealed);
    assert_eq!(
        d[0].collapse.as_deref(),
        Some(hermitty_relay_client::encoding::hex_encode(&collapse).as_str())
    );

    // The device opens it with its receiver, once.
    let mut rx = PushReceiver::new();
    rx.set_key(w.host.key_id(), 1, &k_notify).unwrap();
    let got = rx.receive(&push_id, &d[0].sealed, T0 + 1000).unwrap();
    assert_eq!(
        (got.daemon, got.epoch, &got.payload),
        (w.host.key_id(), 1, &p)
    );
    assert_eq!(rx.receive(&push_id, &d[0].sealed, T0 + 2000), None);
    assert_eq!(
        PushDelivery::parse(&d[0].sealed),
        Some(PushDelivery::Payload(sealed.clone()))
    );

    // The free function without a collapse id; rate limited; malformed.
    let by = SignedBy {
        relay: &url(),
        key: &*w.host,
        seqs: &w.seqs,
        clock: &*w.clock,
    };
    let s2 = seal_push(&k_push(&k_notify), &push_id, &payload(EVENT, "b", T0)).unwrap();
    assert_eq!(
        send_push(&w.ex, &by, &push_id, &s2, None),
        Ok(PushOutcome::Accepted)
    );
    assert_eq!(w.relay.delivered()[1].collapse, None);
    w.relay.state.lock().unwrap().push_limited = true;
    assert_eq!(
        send_push(&w.ex, &by, &push_id, &s2, None)
            .unwrap_err()
            .code(),
        Some(ErrorCode::Limited)
    );
    w.relay.state.lock().unwrap().push_limited = false;
    let n = w.ex.count();
    for bad in [&[][..], &[2; 64][..], &[1; 641][..], &[1; 28][..]] {
        assert!(matches!(
            send_push(&w.ex, &by, &push_id, bad, None),
            Err(RelayError::Invalid(_))
        ));
    }
    assert_eq!(w.ex.count(), n, "nothing sent");

    // The provider says the token is dead: `gone`, and the target goes.
    w.relay.state.lock().unwrap().gone.insert(kid_hex(&push_id));
    assert_eq!(
        send_push(&w.ex, &by, &push_id, &s2, None),
        Ok(PushOutcome::Gone)
    );
    assert_eq!(
        send_push(&w.ex, &by, &push_id, &s2, None)
            .unwrap_err()
            .code(),
        Some(ErrorCode::NotFound)
    );

    // Delete (and a repeated delete counts as done).
    w.relay.state.lock().unwrap().gone.clear();
    let id2 = register_push(&w.ex, &dev, Some(dg.raw()), PushProvider::Fake, &token).unwrap();
    assert_ne!(id2, push_id);
    delete_push(&w.ex, &dev, Some(dg.raw()), &id2).unwrap();
    assert_eq!(w.ex.last().target(), format!("/v1/push/{}", kid_hex(&id2)));
    delete_push(&w.ex, &dev, Some(dg.raw()), &id2).unwrap();
    assert!(w.relay.state.lock().unwrap().pushes.is_empty());

    // A lapsed daemon cannot send.
    let exp_ms = g.exp_s * 1000;
    w.advance(exp_ms + 1 - w.clock.wall_ms());
    let dg3 = w.grant(&w.desk, SubjectClass::Device);
    let id3 = register_push(&w.ex, &dev, Some(dg3.raw()), PushProvider::Fake, &token).unwrap();
    assert_eq!(
        a.send_push(&w.ex, &id3, &s2, None).unwrap_err().code(),
        Some(ErrorCode::Lapsed)
    );
}

fn kid_hex(id: &[u8; 16]) -> String {
    hermitty_relay_client::encoding::hex_encode(id)
}

#[test]
fn trial_decryption_is_bounded_to_128_keys() {
    let push_id = [9; 16];
    let notify = |i: usize, epoch: u32| -> [u8; 32] {
        let mut k = [0; 32];
        k[..8].copy_from_slice(&(i as u64).to_be_bytes());
        k[8..12].copy_from_slice(&epoch.to_be_bytes());
        k
    };
    let mut rx = PushReceiver::new();
    for i in 0..MAX_DAEMONS {
        rx.set_key(KeyId([i as u8; 16]), 1, &notify(i, 1)).unwrap();
        rx.set_key(KeyId([i as u8; 16]), 2, &notify(i, 2)).unwrap();
    }
    assert_eq!(rx.key_count(), MAX_TRIAL_KEYS);
    assert!(
        rx.set_key(KeyId([0xff; 16]), 1, &[0; 32]).is_err(),
        "a 65th daemon is refused"
    );
    // The last key tried: the last daemon's previous epoch.
    let last = MAX_DAEMONS - 1;
    let s = seal_push(
        &k_push(&notify(last, 1)),
        &push_id,
        &payload(EVENT, "s", T0),
    )
    .unwrap();
    let got = rx.receive(&push_id, &s, T0).unwrap();
    assert_eq!((got.daemon, got.epoch), (KeyId([last as u8; 16]), 1));

    // open_push stops after 128 keys.
    let mut keys: Vec<[u8; 32]> = (0..=MAX_TRIAL_KEYS).map(|i| [i as u8; 32]).collect();
    keys[MAX_TRIAL_KEYS] = k_push(&notify(1, 1));
    let s = seal_push(&k_push(&notify(1, 1)), &push_id, &payload(EVENT, "s", T0)).unwrap();
    assert_eq!(
        open_push(&keys, &push_id, &s),
        None,
        "key 129 is never tried"
    );
    keys.swap(MAX_TRIAL_KEYS - 1, MAX_TRIAL_KEYS);
    assert_eq!(
        open_push_indexed(&keys, &push_id, &s).map(|(i, _)| i),
        Some(MAX_TRIAL_KEYS - 1)
    );

    // Epochs: a third epoch drops the first.
    rx.set_key(KeyId([0; 16]), 3, &notify(0, 3)).unwrap();
    let e1 = seal_push(
        &k_push(&notify(0, 1)),
        &push_id,
        &payload("01KAB3CDEFGHJKMNPQRSTVWXY0", "s", T0),
    )
    .unwrap();
    let e2 = seal_push(
        &k_push(&notify(0, 2)),
        &push_id,
        &payload("01KAB3CDEFGHJKMNPQRSTVWXY1", "s", T0),
    )
    .unwrap();
    assert_eq!(rx.receive(&push_id, &e1, T0), None);
    // An older epoch arriving late does not push out the newer previous one.
    rx.set_key(KeyId([0; 16]), 1, &notify(0, 1)).unwrap();
    assert_eq!(rx.receive(&push_id, &e1, T0), None);
    assert_eq!(rx.receive(&push_id, &e2, T0).unwrap().epoch, 2);
    assert!(rx.remove(&KeyId([0; 16])));
    assert_eq!(rx.key_count(), MAX_TRIAL_KEYS - 2);
}

#[test]
fn the_receiver_drops_old_future_and_repeated_events() {
    let push_id = [4; 16];
    let k = [0x21; 32];
    let mut rx = PushReceiver::new();
    rx.set_key(KeyId([1; 16]), 1, &k).unwrap();
    let seal = |id: &str, at: u64| seal_push(&k_push(&k), &push_id, &payload(id, "s", at)).unwrap();
    let now = T0 + 2 * DAY_MS;
    assert_eq!(
        rx.receive(
            &push_id,
            &seal("01KAB3CDEFGHJKMNPQRSTVWXY0", now - MAX_AGE_MS - 1),
            now
        ),
        None
    );
    assert!(
        rx.receive(
            &push_id,
            &seal("01KAB3CDEFGHJKMNPQRSTVWXY1", now - MAX_AGE_MS),
            now
        )
        .is_some()
    );
    assert_eq!(
        rx.receive(
            &push_id,
            &seal("01KAB3CDEFGHJKMNPQRSTVWXY2", now + MAX_FUTURE_MS + 1),
            now
        ),
        None
    );
    assert!(
        rx.receive(
            &push_id,
            &seal("01KAB3CDEFGHJKMNPQRSTVWXY3", now + MAX_FUTURE_MS),
            now
        )
        .is_some()
    );
    // The same event id again, even re-sealed with a new nonce.
    assert_eq!(
        rx.receive(&push_id, &seal("01KAB3CDEFGHJKMNPQRSTVWXY3", now), now),
        None
    );
    // Another push_id (another registration's) does not open.
    let other = seal_push(
        &k_push(&k),
        &[5; 16],
        &payload("01KAB3CDEFGHJKMNPQRSTVWXY4", "s", now),
    )
    .unwrap();
    assert_eq!(rx.receive(&push_id, &other, now), None);
    // Nothing of the keys in Debug.
    assert!(!format!("{rx:?}").contains("21"));
}

#[test]
fn the_answer_additions_are_strict() {
    let h = "0123456789abcdef0123456789abcdef";
    let ok =
        format!(r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{h}","ends_ms":5}}]}}"#);
    let p = parse_inbox(ok.as_bytes(), 0).unwrap();
    assert_eq!(p.service_ends.len(), 1);
    assert_eq!(p.service_ends[0].ends_ms, 5);
    assert!(
        parse_inbox(br#"{"notices":[],"next":0,"service_ends":[]}"#, 0)
            .unwrap()
            .service_ends
            .is_empty()
    );
    assert!(
        parse_inbox(br#"{"notices":[],"next":0}"#, 0)
            .unwrap()
            .service_ends
            .is_empty()
    );
    let many: Vec<String> = (0..257)
        .map(|i: u32| format!(r#"{{"handle":"{:032x}","ends_ms":1}}"#, i))
        .collect();
    let too_many = format!(
        r#"{{"notices":[],"next":0,"service_ends":[{}]}}"#,
        many.join(",")
    );
    let at_cap = format!(
        r#"{{"notices":[],"next":0,"service_ends":[{}]}}"#,
        many[..256].join(",")
    );
    assert!(parse_inbox(at_cap.as_bytes(), 0).is_ok());
    for bad in [
        r#"{"notices":[],"next":0,"service_ends":null}"#.to_string(),
        r#"{"notices":[],"next":0,"service_ends":[{"handle":"0123","ends_ms":5}]}"#.into(),
        format!(
            r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{}","ends_ms":5}}]}}"#,
            h.to_uppercase()
        ),
        format!(r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{h}","ends_ms":-5}}]}}"#),
        format!(
            r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{h}","ends_ms":5,"x":1}}]}}"#
        ),
        format!(r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{h}"}}]}}"#),
        format!(
            r#"{{"notices":[],"next":0,"service_ends":[{{"handle":"{h}","ends_ms":5}},{{"handle":"{h}","ends_ms":6}}]}}"#
        ),
        too_many,
    ] {
        assert!(parse_inbox(bad.as_bytes(), 0).is_err(), "{bad}");
    }
    assert_eq!(
        parse_push_registration(format!(r#"{{"push_id":"{h}"}}"#).as_bytes()).unwrap(),
        hermitty_relay_client::encoding::hex_decode::<16>(h).unwrap()
    );
    for bad in [
        r#"{"push_id":"0123"}"#,
        r#"{"push_id":null}"#,
        r#"{"push_id":"0123456789abcdef0123456789abcdef","x":1}"#,
        r#"{}"#,
    ] {
        assert!(parse_push_registration(bad.as_bytes()).is_err(), "{bad}");
    }
    use hermitty_relay_client::answers::error_code;
    assert_eq!(error_code(br#"{"error":"lapsed"}"#), ErrorCode::Lapsed);
    assert_eq!(
        error_code(br#"{"error":"not_entitled"}"#),
        ErrorCode::NotEntitled
    );
    assert_eq!(error_code(br#"{"error":"gone"}"#), ErrorCode::Gone);
}

/// Scripted answers for the hosted calls.
struct Canned(Mutex<Vec<HttpResponse>>);

impl Exchange for Canned {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.lock().unwrap().pop().ok_or(ExchangeError::Timeout)
    }
}

fn canned(status: u16, body: &str) -> Canned {
    Canned(Mutex::new(vec![HttpResponse {
        status,
        headers: vec![],
        body: body.as_bytes().to_vec(),
    }]))
}

#[test]
fn hostile_answers_to_the_hosted_calls_never_echo_relay_text() {
    let id = Identity::generate().unwrap();
    let seqs = Sequencer::in_memory();
    let clock = ManualClock::new(T0);
    let u = url();
    let by = SignedBy {
        relay: &u,
        key: &id,
        seqs: &seqs,
        clock: &clock,
    };
    let sealed = [1; 64];
    // A 410 without the `gone` code is an error, not a dead target.
    let e = send_push(&canned(410, "pwned"), &by, &[0; 16], &sealed, None).unwrap_err();
    assert!(!e.to_string().contains("pwned"));
    // 200 instead of 202; a redirect.
    assert!(send_push(&canned(200, ""), &by, &[0; 16], &sealed, None).is_err());
    assert!(send_push(&canned(302, ""), &by, &[0; 16], &sealed, None).is_err());
    let t = PushToken::parse("fake:x").unwrap();
    for (s, b) in [
        (201, r#"{"push_id":"pwned"}"#),
        (200, r#"{"push_id":"0123456789abcdef0123456789abcdef"}"#),
        (400, r#"{"error":"pwned"}"#),
    ] {
        let e = register_push(&canned(s, b), &by, None, PushProvider::UnifiedPush, &t).unwrap_err();
        assert!(!e.to_string().contains("pwned"), "{e}");
    }
    let e = enroll_with_grant(
        &canned(
            201,
            r#"{"daemon":"00000000000000000000000000000000","min_interval_s":1,"relay_time":1}"#,
        ),
        &u,
        &id,
        "a.b",
        Intervals::default(),
    )
    .unwrap_err();
    assert!(matches!(e, RelayError::Malformed(_)), "another key id: {e}");
    assert!(format!("{by:?}").contains(&id.key_id().hex()));
}
