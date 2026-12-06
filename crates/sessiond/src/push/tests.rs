//! The `push` channel kind against the relay client's in-process fake
//! relay (`crates/relay-client/tests/support`) with its `fake` provider
//! (10.3): a device registers a push token, names its target on the
//! daemon, a delivery is sealed with `K_push` and opened by the device's
//! receiver with exactly the expected fields; `gone`, `503`, `lapsed`, a
//! rate limit, another relay and an unenrolled daemon.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

// The relay tests load the same fake in their own module (private there).
#[allow(clippy::duplicate_mod)]
#[path = "../../../relay-client/tests/support/mod.rs"]
mod fake;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crabitty_crypto::{Identity, KeyId, KeyStore as _, MemoryKeyStore, PublicKey};
use crabitty_grant::testing::FakeGrantService;
use crabitty_grant::{GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use crabitty_notify::{Delivery, Event, EventKind, HostRef, Origin, PaneRef, SessionRef, Template};
use crabitty_pairing::{DeviceEntry, Platform, PushEntry, Role};
use crabitty_relay_client::{
    Clock, HttpResponse, Intervals, PushOutcome, PushProvider, PushReceiver, PushToken, RelayAgent,
    RelayError, RelayUrl, Sequencer, SignedBy, register_push,
};

use super::*;
use crate::services::DeviceDirectory;

use fake::{FakeRelay, Shared};

/// 2026-01-01T00:00:00Z.
const T0: u64 = 1_767_225_600_000;

#[derive(Default)]
struct Directory {
    devices: Mutex<Vec<DeviceEntry>>,
}

impl DeviceDirectory for Directory {
    fn device(&self, id: &KeyId) -> Option<DeviceEntry> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.key_id() == *id)
            .cloned()
    }
    fn devices(&self) -> Vec<DeviceEntry> {
        self.devices.lock().unwrap().clone()
    }
    fn registered(&self, id: &KeyId) -> bool {
        self.device(id).is_some()
    }
    fn set_push(&self, id: &KeyId, push: Option<PushEntry>) -> Result<(), String> {
        let mut g = self.devices.lock().unwrap();
        let d = g.iter_mut().find(|d| d.key_id() == *id).ok_or("none")?;
        d.push = push;
        Ok(())
    }
    fn set_notify_epoch(&self, _id: &KeyId, _epoch: u32) -> Result<(), String> {
        Ok(())
    }
}

/// The daemon's relay link in the test: one `RelayAgent` behind a lock,
/// so the daemon key has one request in flight, as the daemon's agent
/// thread gives.
struct Link {
    agent: Mutex<RelayAgent>,
    ex: Shared,
    enrolled: bool,
}

impl RelayLink for Link {
    fn enrolled(&self) -> Option<String> {
        self.enrolled.then(|| fake::ORIGIN.to_owned())
    }
    fn send_push(
        &self,
        push_id: &[u8; 16],
        sealed: &[u8],
        collapse: Option<&[u8; 16]>,
    ) -> Result<PushOutcome, RelayError> {
        self.agent
            .lock()
            .unwrap()
            .send_push(&self.ex, push_id, sealed, collapse)
    }
    fn present_grant(&self, grant: &str) -> Result<(), RelayError> {
        self.agent.lock().unwrap().renew_grant(&self.ex, grant)
    }
    fn watch_paired(
        &self,
        _device: &PublicKey,
        _label: &str,
        _k_notify: &[u8; 32],
        _push: bool,
    ) -> Result<PairedWatch, String> {
        Err("not in this test".into())
    }
}

struct World {
    relay: Arc<FakeRelay>,
    grants: FakeGrantService,
    seqs: Arc<Sequencer>,
    store: Arc<MemoryKeyStore>,
    devices: Arc<Directory>,
    link: Arc<Link>,
    daemon: Arc<Identity>,
    phone: Arc<Identity>,
    k_notify: [u8; 32],
    push_id: [u8; 16],
    renewals: Arc<AtomicUsize>,
    push: PushService,
}

fn url() -> RelayUrl {
    RelayUrl::parse(fake::ORIGIN).unwrap()
}

impl World {
    fn new() -> Self {
        Self::with(true)
    }

    fn grant(&self, id: &Identity, class: SubjectClass) -> String {
        self.grants.set_now(Some(self.relay.clock.wall_ms() / 1000));
        let u = ServiceUrl::parse("http://127.0.0.1:9/", Service::Relay).unwrap();
        let out = crabitty_grant::request_grants(
            &self.grants,
            &u,
            &[Subject {
                key: id.public(),
                class,
                platform: crabitty_grant::Platform::Linux,
                install_id: [7; 16],
                name: None,
            }],
        )
        .unwrap();
        match out.into_iter().next().unwrap() {
            GrantOutcome::Granted(g) => g.raw().to_owned(),
            o => panic!("{o:?}"),
        }
    }

    fn with(enrolled: bool) -> Self {
        let relay = FakeRelay::new(T0);
        let grants = FakeGrantService::new();
        relay.set_grant_key(grants.grant_key());
        let seqs = Arc::new(Sequencer::in_memory());
        let daemon = Arc::new(Identity::generate().unwrap());
        let phone = Arc::new(Identity::generate().unwrap());
        let agent = RelayAgent::new(
            url(),
            Arc::clone(&daemon),
            Arc::clone(&seqs),
            relay.clock.clone(),
            Intervals {
                interval_s: 60,
                deadline_s: 180,
            },
            false,
        )
        .unwrap();
        let link = Arc::new(Link {
            agent: Mutex::new(agent),
            ex: Shared(relay.clone()),
            enrolled,
        });
        let store = Arc::new(MemoryKeyStore::default());
        let devices = Arc::new(Directory::default());
        let renewals = Arc::new(AtomicUsize::new(0));
        let mut w = Self {
            push: PushService::new(PushOptions {
                key_store: store.clone(),
                devices: devices.clone(),
                relay: link.clone(),
                renew: None,
            }),
            relay,
            grants,
            seqs,
            store,
            devices,
            link,
            daemon,
            phone,
            k_notify: [0x33; 32],
            push_id: [0; 16],
            renewals,
        };
        if enrolled {
            let g = w.grant(&w.daemon, SubjectClass::Daemon);
            w.link
                .agent
                .lock()
                .unwrap()
                .enroll_with_grant(&w.link.ex, &g)
                .unwrap();
        }
        // The phone registers its token with the relay (10.3) ...
        let by = SignedBy {
            relay: &url(),
            key: &*w.phone,
            seqs: &w.seqs,
            clock: &*w.relay.clock,
        };
        let token = PushToken::parse(&format!("fake:{}", w.phone.key_id().hex())).unwrap();
        w.push_id = register_push(&w.link.ex, &by, None, PushProvider::Fake, &token).unwrap();
        // ... and is paired, with K_notify(epoch 1) and an enabled target.
        w.store
            .put(
                &crate::relay::watch_key_service(),
                &format!("pair-{}-1", w.phone.key_id().hex()),
                &w.k_notify,
            )
            .unwrap();
        w.devices.devices.lock().unwrap().push(DeviceEntry {
            key: w.phone.public(),
            name: "phone".into(),
            platform: Platform::Android,
            role: Role::ReadOnly,
            added_by: "local".into(),
            added_ms: T0,
            expires_ms: None,
            last_seen_ms: None,
            install_id: [3; 16],
            notify_epoch: 1,
            epoch_started_ms: T0,
            epoch_unacked: false,
            push: Some(PushEntry {
                push_id: w.push_id,
                relay_url: format!("{}/", fake::ORIGIN),
                enabled: true,
            }),
            next_key: None,
        });
        let renewals = Arc::clone(&w.renewals);
        let link: Arc<dyn RelayLink> = w.link.clone();
        let daemon = Arc::clone(&w.daemon);
        let fresh = w.grant(&daemon, SubjectClass::Daemon);
        w.push = PushService::new(PushOptions {
            key_store: w.store.clone(),
            devices: w.devices.clone(),
            relay: w.link.clone(),
            renew: Some(Arc::new(move || {
                renewals.fetch_add(1, Ordering::SeqCst);
                link.present_grant(&fresh).is_ok()
            })),
        });
        w
    }

    fn receiver(&self) -> PushReceiver {
        let mut r = PushReceiver::new();
        r.set_key(self.daemon.key_id(), 1, &self.k_notify).unwrap();
        r
    }
}

const CANARY_COMMAND: &str = "CANARYCMD-make-secret";
const CANARY_OUTPUT: &str = "CANARYOUT-excerpt";

fn delivery() -> Delivery {
    let mut e = Event::new(
        EventKind::CommandFinished,
        Origin::Daemon,
        HostRef {
            id: "0123456789abcdef".into(),
            label: "build-box".into(),
            tags: vec![],
        },
        T0 + 1000,
    );
    e.session = Some(SessionRef {
        id: 7,
        name: "build".into(),
    });
    e.pane = Some(PaneRef {
        id: 3,
        title: "make".into(),
        cwd: Some("/home/u/src".into()),
        parked: false,
    });
    e.data.insert("command".into(), CANARY_COMMAND.into());
    e.data.insert("excerpt".into(), CANARY_OUTPUT.into());
    e.data.insert("exit_code".into(), 0.into());
    Delivery {
        event: e,
        channel: "phone".into(),
        kind: "push".into(),
        rule: "builds".into(),
        template: Template::Full,
        include_command: true,
        attempt: 0,
    }
}

/// 10.3 end to end: exactly one sealed payload reaches the device's
/// provider; the device opens it with its `K_notify` and sees the event's
/// id, type, session, title and time, and no command or output text; the
/// collapse id is the session's HMAC under `K_collapse`.
#[test]
fn a_delivery_reaches_the_device_sealed_and_opens_with_the_expected_fields() {
    let w = World::new();
    let d = delivery();
    w.push.deliver(&d).unwrap();
    let sent = w.relay.delivered();
    assert_eq!(sent.len(), 1);
    let mut r = w.receiver();
    let got = r
        .receive(&w.push_id, &sent[0].sealed, T0 + 2000)
        .expect("the device opens it");
    assert_eq!(got.daemon, w.daemon.key_id());
    assert_eq!(got.epoch, 1);
    assert_eq!(got.payload.id, d.event.id);
    assert_eq!(got.payload.kind, "command.finished");
    assert_eq!(got.payload.session, "build");
    assert_eq!(got.payload.title, "make");
    assert_eq!(got.payload.at_ms, T0 + 1000);
    let json = String::from_utf8(got.payload.to_json().unwrap().to_vec()).unwrap();
    for canary in [CANARY_COMMAND, CANARY_OUTPUT, "/home/u/src"] {
        assert!(!json.contains(canary), "{json}");
    }
    let want = crabitty_relay_client::encoding::hex_encode(&collapse_id(&w.k_notify, "7"));
    assert_eq!(sent[0].collapse.as_deref(), Some(want.as_str()));
    // Nothing in what the relay holds carries the session name or title
    // in clear (10.5).
    let st = format!("{:?}", w.relay.state.lock().unwrap().delivered);
    assert!(!st.contains("build") && !st.contains("make"), "{st}");
}

/// A device without an enabled target, or never pushed to, gets nothing;
/// with no targets at all the delivery succeeds without the relay.
#[test]
fn disabled_targets_get_nothing() {
    let w = World::new();
    {
        let mut g = w.devices.devices.lock().unwrap();
        g[0].push.as_mut().unwrap().enabled = false;
    }
    w.push.deliver(&delivery()).unwrap();
    assert!(w.relay.delivered().is_empty());
}

/// `notify test push` with no device that turned pushes on says so in one
/// sentence instead of reporting success; an ordinary delivery in the same
/// state is still done without a word (a rule may name the built-in
/// channel before any device is paired). If the test answered `Ok`, the
/// person would believe a push was sent.
#[test]
fn a_test_with_no_push_device_says_so() {
    let w = World::new();
    {
        let mut g = w.devices.devices.lock().unwrap();
        g[0].push.as_mut().unwrap().enabled = false;
    }
    let mut d = delivery();
    d.rule = crate::events::NOTIFY_TEST_RULE.into();
    let e = w.push.deliver(&d).unwrap_err();
    assert!(!e.retryable);
    assert_eq!(e.message, NO_PUSH_DEVICE);
    w.push.deliver(&delivery()).unwrap();
    assert!(w.relay.delivered().is_empty());
    // With the target on again, the test goes out.
    {
        let mut g = w.devices.devices.lock().unwrap();
        g[0].push.as_mut().unwrap().enabled = true;
    }
    w.push.deliver(&d).unwrap();
    assert_eq!(w.relay.delivered().len(), 1);
}

/// 10.3: `410 gone` drops the target; the delivery itself is done.
#[test]
fn gone_drops_the_target() {
    let w = World::new();
    w.relay
        .state
        .lock()
        .unwrap()
        .gone
        .insert(crabitty_relay_client::encoding::hex_encode(&w.push_id));
    w.push.deliver(&delivery()).unwrap();
    assert_eq!(w.devices.device(&w.phone.key_id()).unwrap().push, None);
}

fn canned(status: u16, body: &str) -> Result<HttpResponse, crabitty_relay_client::ExchangeError> {
    Ok(HttpResponse {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
    })
}

/// 10.3 (J2): `503 unavailable` keeps the target and the delivery is
/// retried; a rate limit drops this push without a retry.
#[test]
fn unavailable_is_retried_and_keeps_the_target() {
    let w = World::new();
    w.relay
        .inject
        .lock()
        .unwrap()
        .push_back(canned(503, r#"{"error":"unavailable"}"#));
    let e = w.push.deliver(&delivery()).unwrap_err();
    assert!(e.retryable, "{e:?}");
    assert!(w.devices.device(&w.phone.key_id()).unwrap().push.is_some());
    w.push.deliver(&delivery()).unwrap();
    assert_eq!(w.relay.delivered().len(), 1);
    w.relay.state.lock().unwrap().push_limited = true;
    let e = w.push.deliver(&delivery()).unwrap_err();
    assert!(!e.retryable, "{e:?}");
}

/// 10.1: a `lapsed` answer presents a fresh relay grant and retries once.
#[test]
fn lapsed_renews_and_retries_once() {
    let w = World::new();
    w.relay
        .inject
        .lock()
        .unwrap()
        .push_back(canned(402, r#"{"error":"lapsed"}"#));
    w.push.deliver(&delivery()).unwrap();
    assert_eq!(w.renewals.load(Ordering::SeqCst), 1);
    assert_eq!(w.relay.delivered().len(), 1);
    // Lapsed twice: retryable, renewed only once per target.
    for _ in 0..2 {
        w.relay
            .inject
            .lock()
            .unwrap()
            .push_back(canned(402, r#"{"error":"lapsed"}"#));
    }
    let e = w.push.deliver(&delivery()).unwrap_err();
    assert!(e.retryable);
    assert_eq!(w.renewals.load(Ordering::SeqCst), 2);
}

/// 10.3 (J2): a target on another relay is never sent to; an unenrolled
/// daemon cannot push.
#[test]
fn other_relays_and_unenrolled_daemons_send_nothing() {
    let w = World::new();
    {
        let mut g = w.devices.devices.lock().unwrap();
        g[0].push.as_mut().unwrap().relay_url = "https://other.example".into();
    }
    w.push.deliver(&delivery()).unwrap();
    assert!(w.relay.delivered().is_empty());
    let u = World::with(false);
    let e = u.push.deliver(&delivery()).unwrap_err();
    assert!(!e.retryable);
    assert!(u.relay.delivered().is_empty());
}

#[test]
fn relay_urls_compare_by_origin_and_path() {
    assert!(same_relay("https://r.example", "HTTPS://R.EXAMPLE:443/"));
    assert!(same_relay("http://relay.test/", "http://relay.test"));
    assert!(!same_relay("https://r.example/a", "https://r.example/b"));
    assert!(!same_relay("https://r.example:8443", "https://r.example"));
    assert!(!same_relay("not a url", "not a url"));
}

/// Supporter-services 10.2 as amended in Phase 7: after a rollover the
/// device has not acknowledged, pushes are sealed with the previous
/// epoch's key, so a device that dropped the announcement still opens
/// them; once it acknowledged, they are sealed with the new epoch's key.
#[test]
fn an_unacknowledged_epoch_seals_with_the_previous_key_until_acknowledged() {
    let w = World::new();
    let k2 = [0x5A; 32];
    w.store
        .put(
            &crate::relay::watch_key_service(),
            &format!("pair-{}-2", w.phone.key_id().hex()),
            &k2,
        )
        .unwrap();
    let set = |unacked: bool| {
        let mut g = w.devices.devices.lock().unwrap();
        g[0].notify_epoch = 2;
        g[0].epoch_unacked = unacked;
    };
    set(true);
    w.push.deliver(&delivery()).unwrap();
    let sent = w.relay.delivered();
    assert_eq!(sent.len(), 1);
    // The device holds epoch 1 only (it dropped the announcement).
    let got = w
        .receiver()
        .receive(&w.push_id, &sent[0].sealed, T0 + 2000)
        .expect("sealed with the previous epoch");
    assert_eq!(got.epoch, 1);
    set(false);
    w.push.deliver(&delivery()).unwrap();
    let sent = w.relay.delivered();
    assert_eq!(sent.len(), 2);
    assert!(
        w.receiver()
            .receive(&w.push_id, &sent[1].sealed, T0 + 2000)
            .is_none(),
        "sealed with the acknowledged epoch, not the previous one"
    );
    let mut r = PushReceiver::new();
    r.set_key(w.daemon.key_id(), 2, &k2).unwrap();
    let got = r
        .receive(&w.push_id, &sent[1].sealed, T0 + 2000)
        .expect("the device that took the epoch opens it");
    assert_eq!(got.epoch, 2);
}
