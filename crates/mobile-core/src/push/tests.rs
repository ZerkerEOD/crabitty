//! The push module against fakes (mobile spec 8.2, 8.3, 20.1): an
//! in-process relay that checks every signed request, and scripted hosts.
//! The Go relay run is in `go_relay.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeyId, PublicKey};
use crabitty_mobile_push::open::state::PushFile;
use crabitty_pairing::{KnownDaemon, KnownDaemons, Role};
use crabitty_relay_client::encoding::{b64_decode, b64_encode, hex_encode};
use crabitty_relay_client::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, Notice, NoticeHost, NoticeKind, NotifyKey,
    RelayUrl, header_names, public_key_header_name, seal_notice, signed_bytes,
};
use crabitty_session_client::WatchPairedGrant;

use super::*;
use crate::api::{MobileCore, PushProvider, PushRegistration, PushState};
use crate::testing::{
    CoreEvent, ManualClock, MemoryKeyStore, RecordingCoreEvents, SoftwareSigner, TestTrust, config,
};

const NOW: u64 = 1_800_000_000_000;
const RELAY: &str = "https://relay.example";

// ------------------------------------------------------------ fake relay

#[derive(Default)]
pub(super) struct RelayLog {
    pub requests: Vec<(String, String, Vec<u8>)>,
    pub registrations: BTreeMap<String, (String, String)>,
    pub next_id: u8,
    pub seqs: Vec<u64>,
}

/// One inbox entry of the fake relay: cursor, handle, sealed notice.
pub(super) type InboxItem = (u64, [u8; 16], Vec<u8>);

/// An in-process relay: checks each signed request's signature against
/// the public-key header, answers the push routes and the inbox.
pub(super) struct FakeRelay {
    pub log: Mutex<RelayLog>,
    pub providers: Option<Vec<&'static str>>,
    pub vapid: Option<String>,
    pub inbox: Mutex<Vec<InboxItem>>,
    pub refuse_register: Option<(u16, &'static str)>,
}

impl FakeRelay {
    pub fn new(providers: Option<Vec<&'static str>>) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(RelayLog::default()),
            providers,
            vapid: Some(b64_encode(&[4; 65])),
            inbox: Mutex::new(Vec::new()),
            refuse_register: None,
        })
    }

    fn answer(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn verify(&self, r: &HttpRequest) -> bool {
        let [k, s, t, g] = header_names();
        let (Some(key), Some(seq), Some(time), Some(sig), Some(public)) = (
            r.header(&k),
            r.header(&s),
            r.header(&t),
            r.header(&g),
            r.header(&public_key_header_name()),
        ) else {
            return false;
        };
        let Some(public) = b64_decode(public).and_then(|p| PublicKey::from_sec1(&p).ok()) else {
            return false;
        };
        let (Ok(seq), Ok(time)) = (seq.parse::<u64>(), time.parse::<u64>()) else {
            return false;
        };
        let Some(sig) = b64_decode(sig).and_then(|s| <[u8; 64]>::try_from(s).ok()) else {
            return false;
        };
        let mut log = self.log.lock().unwrap();
        if log.seqs.last().is_some_and(|l| *l >= seq) {
            return false;
        }
        log.seqs.push(seq);
        public.key_id().hex() == key
            && crabitty_crypto::verify(
                &public,
                &signed_bytes(&r.method, r.target(), seq, time, &r.body),
                &sig,
            )
    }
}

impl Exchange for FakeRelay {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let target = r.target().to_owned();
        self.log
            .lock()
            .unwrap()
            .requests
            .push((r.method.clone(), target.clone(), r.body.clone()));
        match (r.method.as_str(), target.as_str()) {
            ("GET", "/v1/push/providers") => Ok(match &self.providers {
                Some(p) => Self::answer(
                    200,
                    &format!(
                        r#"{{"providers":[{}]}}"#,
                        p.iter()
                            .map(|n| format!("\"{n}\""))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                ),
                None => Self::answer(404, r#"{"error":"not_found"}"#),
            }),
            ("GET", "/v1/push/vapid") => Ok(match &self.vapid {
                Some(k) => Self::answer(200, &format!(r#"{{"key":"{k}"}}"#)),
                None => Self::answer(404, r#"{"error":"not_found"}"#),
            }),
            _ if !self.verify(&r) => Ok(Self::answer(401, r#"{"error":"unauthorized"}"#)),
            ("POST", "/v1/push") => {
                if let Some((s, c)) = self.refuse_register {
                    return Ok(Self::answer(s, &format!(r#"{{"error":"{c}"}}"#)));
                }
                let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                let mut log = self.log.lock().unwrap();
                log.next_id += 1;
                let id = hex_encode(&[log.next_id; 16]);
                log.registrations.insert(
                    id.clone(),
                    (
                        v["provider"].as_str().unwrap().into(),
                        v["token"].as_str().unwrap().into(),
                    ),
                );
                Ok(Self::answer(201, &format!(r#"{{"push_id":"{id}"}}"#)))
            }
            ("DELETE", t) if t.starts_with("/v1/push/") => {
                let id = &t["/v1/push/".len()..];
                let found = self.log.lock().unwrap().registrations.remove(id).is_some();
                Ok(if found {
                    Self::answer(204, "")
                } else {
                    Self::answer(404, r#"{"error":"not_found"}"#)
                })
            }
            ("GET", t) if t.starts_with("/v1/inbox?after=") => {
                let after: u64 = t["/v1/inbox?after=".len()..]
                    .split('&')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let items: Vec<String> = self
                    .inbox
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(c, _, _)| *c > after)
                    .map(|(c, h, s)| {
                        format!(
                            r#"{{"cursor":{c},"handle":"{}","kind":"unreachable","sealed":"{}","fired_at":{NOW}}}"#,
                            hex_encode(h),
                            b64_encode(s)
                        )
                    })
                    .collect();
                let next = self
                    .inbox
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(c, _, _)| *c)
                    .filter(|c| *c > after)
                    .max()
                    .unwrap_or(after);
                Ok(Self::answer(
                    200,
                    &format!(r#"{{"notices":[{}],"next":{next}}}"#, items.join(",")),
                ))
            }
            _ => Ok(Self::answer(400, r#"{"error":"bad_request"}"#)),
        }
    }
}

struct Shared(Arc<FakeRelay>);

impl Exchange for Shared {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.exchange(r)
    }
}

// ------------------------------------------------------------ fake hosts

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HostCall {
    Watch(bool),
    Target([u8; 16], String, bool),
}

#[derive(Clone)]
pub(super) struct HostScript {
    pub relay_url: String,
    pub handle: [u8; 16],
    pub epoch: u32,
    pub unreachable: bool,
    pub another_relay: bool,
}

pub(super) struct FakeBackend {
    pub relay: Arc<FakeRelay>,
    pub hosts: Mutex<BTreeMap<String, HostScript>>,
    pub calls: Arc<Mutex<Vec<(String, HostCall)>>>,
}

struct FakeLink {
    host: String,
    script: HostScript,
    calls: Arc<Mutex<Vec<(String, HostCall)>>>,
}

impl HostLink for FakeLink {
    fn watch_paired(&mut self, push: bool) -> Result<WatchPairedGrant, LinkError> {
        self.calls
            .lock()
            .unwrap()
            .push((self.host.clone(), HostCall::Watch(push)));
        Ok(WatchPairedGrant {
            handle: self.script.handle,
            relay_url: self.script.relay_url.clone(),
            host_id: "0123456789abcdef".into(),
            deadline_s: 300,
            epoch: self.script.epoch,
        })
    }

    fn push_target(&mut self, id: [u8; 16], url: &str, on: bool) -> Result<(), LinkError> {
        self.calls
            .lock()
            .unwrap()
            .push((self.host.clone(), HostCall::Target(id, url.into(), on)));
        if self.script.another_relay {
            return Err(LinkError::AnotherRelay);
        }
        Ok(())
    }
}

impl Backend for FakeBackend {
    fn link(&self, _: &Arc<Ctx>, host: &KeyId) -> Result<Box<dyn HostLink>, LinkError> {
        let script = self
            .hosts
            .lock()
            .unwrap()
            .get(&host.hex())
            .cloned()
            .ok_or_else(|| LinkError::Unreachable("unknown".into()))?;
        if script.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        Ok(Box::new(FakeLink {
            host: host.hex(),
            script,
            calls: Arc::clone(&self.calls),
        }))
    }

    fn exchange(&self, _: &Arc<Ctx>, origin: &RelayUrl) -> Box<dyn Exchange> {
        assert_eq!(origin.origin(), RELAY, "pinned to the watch's relay");
        Box::new(Shared(Arc::clone(&self.relay)))
    }
}

// ------------------------------------------------------------- the world

pub(super) struct World {
    pub core: Arc<MobileCore>,
    pub dir: PathBuf,
    pub store: Arc<MemoryKeyStore>,
    pub events: Arc<RecordingCoreEvents>,
    pub backend: Arc<FakeBackend>,
    pub hosts: Vec<String>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn write_daemons(state: &Path, names: &[&str]) -> Vec<String> {
    let mut known = KnownDaemons::default();
    let mut ids = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let id = Identity::generate().unwrap();
        let mut d = KnownDaemon::new(id.public(), (*n).into(), Role::ReadWrite);
        d.notify_epoch = u32::try_from(i).unwrap() + 1;
        ids.push(id.key_id().hex());
        known.daemons.push(d);
    }
    let dir = state.join("device");
    std::fs::create_dir_all(&dir).unwrap();
    known.save(&dir.join("daemons.json")).unwrap();
    ids
}

pub(super) fn world(tag: &str, relay: Arc<FakeRelay>, names: &[&str]) -> World {
    world_at(tag, relay, names, NOW)
}

/// [`world`] with the core's wall clock at `wall_ms` (the Go relay checks
/// request times against its own clock).
pub(super) fn world_at(tag: &str, relay: Arc<FakeRelay>, names: &[&str], wall_ms: u64) -> World {
    let dir = std::env::temp_dir().join(format!("mpush-core-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = config(&dir);
    let hosts = write_daemons(Path::new(&cfg.state_dir), names);
    let store = Arc::new(MemoryKeyStore::default());
    let events = Arc::new(RecordingCoreEvents::default());
    let core = MobileCore::with_clock(
        cfg,
        Arc::new(SoftwareSigner::default()),
        store.clone(),
        Arc::new(TestTrust::new(&[])),
        events.clone(),
        Arc::new(ManualClock::new(wall_ms)),
    )
    .unwrap();
    let backend = Arc::new(FakeBackend {
        relay,
        hosts: Mutex::new(
            hosts
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    (
                        h.clone(),
                        HostScript {
                            relay_url: RELAY.into(),
                            handle: [u8::try_from(i).unwrap() + 1; 16],
                            epoch: u32::try_from(i).unwrap() + 1,
                            unreachable: false,
                            another_relay: false,
                        },
                    )
                })
                .collect(),
        ),
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    set_backend(core.ctx(), backend.clone());
    // 8.2: registration follows the setting (`push_is_off_*` turns it off).
    set_push_enabled(&core, true);
    World {
        core,
        dir,
        store,
        events,
        backend,
        hosts,
    }
}

const WAIT: Duration = Duration::from_secs(10);

fn set_push_enabled(core: &MobileCore, on: bool) {
    let mut s = crate::hosts::settings(core.ctx());
    s.push_enabled = on;
    crate::hosts::update_settings(core.ctx(), s).unwrap();
}

fn register(w: &World, provider: PushProvider, token: &str) -> Result<(), CoreError> {
    push_register(
        w.core.ctx(),
        PushRegistration {
            provider,
            token: token.into(),
        },
    )
    .wait(WAIT)
}

fn file(w: &World) -> PushFile {
    index::load(w.core.ctx()).unwrap()
}

fn state(w: &World, i: usize) -> PushState {
    host_push_state(w.core.ctx(), &w.hosts[i])
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn posts(r: &FakeRelay) -> usize {
    r.log
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, t, _)| m == "POST" && t == "/v1/push")
        .count()
}

// ------------------------------------------------------------- the tests

#[test]
fn registration_reaches_the_relay_and_every_host() {
    let relay = FakeRelay::new(Some(vec!["fake", "fcm"]));
    let w = world("reg", relay.clone(), &["one", "two"]);
    assert_eq!(state(&w, 0), PushState::Off);
    register(&w, PushProvider::Fake, "fake:0123").unwrap();
    // One registration at the relay, shared by both hosts.
    assert_eq!(posts(&relay), 1);
    let (provider, token) = relay
        .log
        .lock()
        .unwrap()
        .registrations
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!((provider.as_str(), token.as_str()), ("fake", "fake:0123"));
    let f = file(&w);
    assert_eq!(f.relays.len(), 1);
    let r = &f.relays[0];
    assert_eq!(r.url, RELAY);
    let mut told = r.told.clone();
    told.sort();
    let mut hosts = w.hosts.clone();
    hosts.sort();
    assert_eq!(told, hosts);
    let push_id: [u8; 16] = crabitty_relay_client::encoding::hex_decode(&r.push_id).unwrap();
    let calls = w.backend.calls.lock().unwrap().clone();
    for h in &w.hosts {
        assert!(calls.contains(&(h.clone(), HostCall::Watch(true))));
        assert!(calls.contains(&(h.clone(), HostCall::Target(push_id, RELAY.into(), true))));
    }
    // The index follows daemons.json and the watches.
    let h0 = f.host(&w.hosts[0]).unwrap();
    assert_eq!(
        (h0.name.as_str(), h0.epoch, h0.watch.clone()),
        ("one", 1, Some(hex_encode(&[1; 16])))
    );
    assert_eq!(state(&w, 0), PushState::On);
    assert_eq!(state(&w, 1), PushState::On);
    // No secret in push.json: the token only as its SHA-256.
    let raw = std::fs::read_to_string(crabitty_mobile_push::open::state_path(
        &w.dir.join("state"),
        "push.json",
    ))
    .unwrap();
    assert!(!raw.contains("fake:0123"));
    assert!(raw.contains(&hex_encode(&crabitty_crypto::sha256(b"fake:0123"))));
    assert!(w.events.0.snapshot().contains(&CoreEvent::HostsChanged));
}

#[test]
fn the_same_token_is_not_registered_twice_and_a_new_one_replaces_it() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("token", relay.clone(), &["one"]);
    register(&w, PushProvider::Fake, "fake:a").unwrap();
    register(&w, PushProvider::Fake, "fake:a").unwrap();
    assert_eq!(posts(&relay), 1);
    let old = file(&w).relays[0].push_id.clone();
    register(&w, PushProvider::Fake, "fake:b").unwrap();
    assert_eq!(posts(&relay), 2);
    let log = relay.log.lock().unwrap();
    assert!(
        log.requests
            .iter()
            .any(|(m, t, _)| m == "DELETE" && *t == format!("/v1/push/{old}"))
    );
    assert_eq!(
        log.registrations.len(),
        1,
        "the old registration was deleted"
    );
    drop(log);
    assert_ne!(file(&w).relays[0].push_id, old);
    assert_eq!(state(&w, 0), PushState::On);
    // The seq grew with every signed request and is kept in push.json.
    assert!(file(&w).seq >= 3);
}

#[test]
fn web_push_registers_the_compact_json_token_with_this_phones_keys() {
    let relay = FakeRelay::new(Some(vec!["webpush"]));
    let w = world("webpush", relay.clone(), &["one"]);
    let keys = webpush_keys(w.core.ctx()).unwrap();
    assert_eq!(
        webpush_keys(w.core.ctx()).unwrap(),
        keys,
        "kept, not remade"
    );
    assert_eq!(b64_decode(&keys.p256dh).unwrap().len(), 65);
    assert_eq!(b64_decode(&keys.auth).unwrap().len(), 16);
    register(
        &w,
        PushProvider::WebPush,
        "https://push.example/ep/TESTKEY-1",
    )
    .unwrap();
    let (provider, token) = relay
        .log
        .lock()
        .unwrap()
        .registrations
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(provider, "webpush");
    assert_eq!(
        token,
        format!(
            r#"{{"endpoint":"https://push.example/ep/TESTKEY-1","p256dh":"{}","auth":"{}"}}"#,
            keys.p256dh, keys.auth
        )
    );
    assert_eq!(
        vapid_key(w.core.ctx(), &w.hosts[0]),
        Some(b64_encode(&[4; 65]))
    );
    // A JSON token with our keys is the same registration; foreign keys,
    // and a plain-http endpoint, are refused.
    register(&w, PushProvider::WebPush, &token).unwrap();
    assert_eq!(posts(&relay), 1);
    let foreign = token.replace(&keys.auth, "AAAAAAAAAAAAAAAAAAAAAA");
    assert!(matches!(
        register(&w, PushProvider::WebPush, &foreign),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        register(&w, PushProvider::WebPush, "http://push.example/ep"),
        Err(CoreError::Invalid { .. })
    ));
}

#[test]
fn a_relay_without_the_provider_fails_with_a_fixed_text() {
    let relay = FakeRelay::new(Some(vec!["apns"]));
    let w = world("noprov", relay.clone(), &["one"]);
    register(&w, PushProvider::Fcm, "fcm-token").unwrap();
    assert_eq!(posts(&relay), 0);
    assert_eq!(
        state(&w, 0),
        PushState::Failed {
            reason: failure_text(FAIL_PROVIDER).into()
        }
    );
    assert!(w.events.0.snapshot().iter().any(|e| matches!(
        e,
        CoreEvent::HostAlert(h, HostAlert::PushFailed { reason }) if *h == w.hosts[0] && reason == failure_text(FAIL_PROVIDER)
    )));
}

#[test]
fn an_old_relay_without_the_routes_still_takes_the_registration() {
    let relay = FakeRelay::new(None);
    let w = world("oldrelay", relay.clone(), &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    assert_eq!(posts(&relay), 1);
    assert_eq!(state(&w, 0), PushState::On);
}

#[test]
fn relay_refusals_never_show_the_relays_words() {
    let mut r = FakeRelay::new(Some(vec!["fake"]));
    Arc::get_mut(&mut r).unwrap().refuse_register = Some((402, "not_entitled"));
    let w = world("refused", r, &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    assert_eq!(
        state(&w, 0),
        PushState::Failed {
            reason: failure_text(FAIL_RELAY_REFUSED).into()
        }
    );
}

#[test]
fn a_host_on_another_relay_and_an_unreachable_host() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("hosts", relay, &["one", "two"]);
    {
        let mut h = w.backend.hosts.lock().unwrap();
        h.get_mut(&w.hosts[0]).unwrap().another_relay = true;
        h.get_mut(&w.hosts[1]).unwrap().unreachable = true;
    }
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    assert_eq!(
        state(&w, 0),
        PushState::Failed {
            reason: "push not set up: the host uses another relay".into()
        }
    );
    assert_eq!(
        state(&w, 1),
        PushState::Pending,
        "tried again at the next connection"
    );
    // The host comes back: its connection sets it up.
    w.backend
        .hosts
        .lock()
        .unwrap()
        .get_mut(&w.hosts[1])
        .unwrap()
        .unreachable = false;
    w.core.ctx().broadcast(&Signal::HostConnected {
        host: w.hosts[1].clone(),
    });
    wait_until("the host set up", || state(&w, 1) == PushState::On);
}

#[test]
fn turning_a_host_off_tells_it_and_deletes_an_unused_registration() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("off", relay.clone(), &["one", "two"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    let push_id: [u8; 16] =
        crabitty_relay_client::encoding::hex_decode(&file(&w).relays[0].push_id).unwrap();
    set_host_push(w.core.ctx(), w.hosts[0].clone(), false).unwrap();
    assert_eq!(state(&w, 0), PushState::Off);
    let target_off = (
        w.hosts[0].clone(),
        HostCall::Target(push_id, RELAY.into(), false),
    );
    wait_until("the target off", || {
        w.backend.calls.lock().unwrap().contains(&target_off)
    });
    wait_until("told list updated", || {
        file(&w).relays[0].told == vec![w.hosts[1].clone()]
    });
    assert_eq!(
        relay.log.lock().unwrap().registrations.len(),
        1,
        "still used by host two"
    );
    set_host_push(w.core.ctx(), w.hosts[1].clone(), false).unwrap();
    wait_until("the registration deleted", || file(&w).relays.is_empty());
    assert!(relay.log.lock().unwrap().registrations.is_empty());
    // Back on: registered again.
    set_host_push(w.core.ctx(), w.hosts[1].clone(), true).unwrap();
    wait_until("on again", || state(&w, 1) == PushState::On);
    assert_eq!(
        set_host_push(w.core.ctx(), "f".repeat(32), true),
        Err(CoreError::NotPaired {
            host: "f".repeat(32)
        })
    );
}

#[test]
fn unregistering_tells_the_hosts_and_deletes_everything() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("unreg", relay.clone(), &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    push_unregister(w.core.ctx()).wait(WAIT).unwrap();
    assert!(relay.log.lock().unwrap().registrations.is_empty());
    let f = file(&w);
    assert!(f.relays.is_empty() && f.current.is_none());
    assert_eq!(state(&w, 0), PushState::Off);
    assert!(
        w.backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(_, c)| matches!(c, HostCall::Target(_, _, false)))
    );
    assert_eq!(registration(w.core.ctx()).map(|r| r.provider), None);
}

/// 8.2: registration follows `Settings.push_enabled`: a token handed over
/// while push is off is kept but reaches no relay and no host; turning it
/// on registers and sets the hosts up; turning it off tells the hosts and
/// deletes the relay registration, keeping the token for the next time.
#[test]
fn push_is_off_registers_nothing_until_turned_on_and_off_withdraws() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("setting", relay.clone(), &["one"]);
    set_push_enabled(&w.core, false);
    wait_until("the setting applied", || file(&w).current.is_none());
    register(&w, PushProvider::Fake, "fake:off").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(posts(&relay), 0, "nothing reaches the relay");
    assert!(w.backend.calls.lock().unwrap().is_empty(), "nor a host");
    assert_eq!(state(&w, 0), PushState::Off);
    assert!(file(&w).current.is_none());
    assert_eq!(
        registration(w.core.ctx()).map(|r| r.provider),
        Some(PushProvider::Fake),
        "the token is kept"
    );
    // A host turned on while push is off sets nothing up either.
    set_host_push(w.core.ctx(), w.hosts[0].clone(), true).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(w.backend.calls.lock().unwrap().is_empty());
    // On: registered, the host set up.
    set_push_enabled(&w.core, true);
    wait_until("registered", || state(&w, 0) == PushState::On);
    assert_eq!(posts(&relay), 1);
    let push_id: [u8; 16] =
        crabitty_relay_client::encoding::hex_decode(&file(&w).relays[0].push_id).unwrap();
    // Off: the host told, the registration deleted, the token kept.
    set_push_enabled(&w.core, false);
    // The registrations go first and the record of the token in use
    // last: withdrawn is both.
    wait_until("withdrawn", || {
        let f = file(&w);
        f.relays.is_empty() && f.current.is_none()
    });
    assert!(relay.log.lock().unwrap().registrations.is_empty());
    assert!(w.backend.calls.lock().unwrap().contains(&(
        w.hosts[0].clone(),
        HostCall::Target(push_id, RELAY.into(), false)
    )));
    assert_eq!(state(&w, 0), PushState::Off);
    assert!(registration(w.core.ctx()).is_some());
    // A new token while off: kept, still nothing registered.
    register(&w, PushProvider::Fake, "fake:off2").unwrap();
    assert_eq!(posts(&relay), 1);
}

#[test]
fn the_registration_survives_a_restart_through_the_key_store() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("restart", relay.clone(), &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    // A fresh view of the module state reads it back.
    *lock(&w.core.ctx().push.reg) = None;
    let r = registration(w.core.ctx()).unwrap();
    assert_eq!(
        (r.provider, r.token.as_str()),
        (PushProvider::Fake, "fake:x")
    );
    assert!(
        !format!("{r:?}").contains("fake:x"),
        "Debug hides the token"
    );
}

#[test]
fn the_hosts_index_follows_daemons_json() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("index", relay, &["one", "two"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    // Host two is forgotten: daemons.json keeps only host one.
    let state_dir = w.dir.join("state");
    let path = state_dir.join("device").join("daemons.json");
    let mut known = KnownDaemons::load(&path).unwrap();
    known.daemons.retain(|d| d.key.key_id().hex() == w.hosts[0]);
    known.daemons[0].notify_epoch = 7;
    known.daemons[0].name = "renamed".into();
    known.save(&path).unwrap();
    w.core.ctx().broadcast(&Signal::HostForgotten {
        host: w.hosts[1].clone(),
    });
    wait_until("the index synced", || file(&w).hosts.len() == 1);
    let f = file(&w);
    assert_eq!(f.hosts[0].epoch, 7);
    assert_eq!(f.hosts[0].name, "renamed");
    assert_eq!(f.relays[0].told, vec![w.hosts[0].clone()]);
    w.core.ctx().broadcast(&Signal::NotifyEpoch {
        host: w.hosts[0].clone(),
        epoch: 9,
    });
    wait_until("the epoch", || file(&w).hosts[0].epoch == 9);
}

fn put_k_notify(w: &World, host: &str, epoch: u32, k: &[u8; 32]) {
    w.core
        .ctx()
        .keys
        .put(
            &crabitty_mobile_push::open::relay_service(),
            &crabitty_mobile_push::open::k_notify_name(host, epoch),
            k,
        )
        .unwrap();
}

#[test]
fn a_sealed_push_opens_in_the_app_process_with_the_core_store() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("open", relay, &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    let k = [9u8; 32];
    put_k_notify(&w, &w.hosts[0], 1, &k);
    let push_id: [u8; 16] =
        crabitty_relay_client::encoding::hex_decode(&file(&w).relays[0].push_id).unwrap();
    let p = crabitty_relay_client::PushPayload::new(
        "01KAB3CDEFGHJKMNPQRSTVWXYZ",
        "session.exited",
        "main",
        "done",
        NOW,
    )
    .unwrap();
    let sealed =
        crabitty_relay_client::seal_push(&crabitty_relay_client::k_push(&k), &push_id, &p).unwrap();
    let dir = w.dir.join("state").to_string_lossy().into_owned();
    let store: Arc<dyn PlatformKeyStore> = w.store.clone();
    match crate::api::open_push(dir.clone(), Arc::clone(&store), sealed.clone(), NOW) {
        PushOpen::Notification { content } => {
            assert_eq!(content.host, w.hosts[0]);
            assert_eq!(content.host_name, "one");
            assert_eq!(content.headline, "Session ended");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        crate::api::open_push(dir, store, sealed, NOW),
        PushOpen::Duplicate
    );
}

#[test]
fn missed_alerts_read_each_relay_inbox_once() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("inbox", relay.clone(), &["one"]);
    register(&w, PushProvider::Fake, "fake:x").unwrap();
    let k = [5u8; 32];
    put_k_notify(&w, &w.hosts[0], 1, &k);
    let notice = Notice {
        kind: NoticeKind::Unreachable,
        host: NoticeHost {
            id: "0123456789abcdef".into(),
            label: "one".into(),
            tags: vec![],
        },
        prepared_at: 1,
    };
    let sealed = seal_notice(&NotifyKey::from_bytes(k), &[1; 16], &notice).unwrap();
    relay
        .inbox
        .lock()
        .unwrap()
        .push((3, [1; 16], sealed.clone()));
    let got = missed_alerts(w.core.ctx()).wait(WAIT).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, "host.unreachable");
    assert_eq!(got[0].host, w.hosts[0]);
    assert_eq!(file(&w).relays[0].inbox_after, 3);
    assert!(missed_alerts(w.core.ctx()).wait(WAIT).unwrap().is_empty());
    // The same notice pushed later is a duplicate of the one shown.
    let json = format!(
        r#"{{"v":1,"notice":"{}","handle":"{}"}}"#,
        b64_encode(&sealed),
        hex_encode(&[1; 16])
    );
    let dir = w.dir.join("state").to_string_lossy().into_owned();
    assert_eq!(
        crate::api::open_push(dir, w.store.clone(), json.into_bytes(), NOW),
        PushOpen::Duplicate
    );
}

#[test]
fn a_damaged_push_json_is_refused_not_repaired() {
    let relay = FakeRelay::new(Some(vec!["fake"]));
    let w = world("damaged", relay, &["one"]);
    let p = crabitty_mobile_push::open::state_path(&w.dir.join("state"), "push.json");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, b"{not json").unwrap();
    assert!(matches!(
        register(&w, PushProvider::Fake, "fake:x"),
        Err(CoreError::Storage { .. })
    ));
    assert!(matches!(
        set_host_push(w.core.ctx(), w.hosts[0].clone(), true),
        Err(CoreError::Storage { .. })
    ));
    assert!(matches!(state(&w, 0), PushState::Failed { .. }));
    assert_eq!(std::fs::read(&p).unwrap(), b"{not json");
}

#[test]
fn failure_texts_are_fixed_and_distinct() {
    // The wording itself is checked by `just mobile-guards`.
    let codes = [
        FAIL_ANOTHER_RELAY,
        FAIL_PROVIDER,
        FAIL_RELAY_UNREACHABLE,
        FAIL_RELAY_REFUSED,
        FAIL_RELAY_BUSY,
        FAIL_BAD_TOKEN,
        FAIL_CLOCK,
        FAIL_HOST_REFUSED,
    ];
    let mut texts: Vec<&str> = codes.iter().map(|c| failure_text(c)).collect();
    assert!(texts.iter().all(|t| t.starts_with("push not set up: ")));
    texts.sort_unstable();
    texts.dedup();
    assert_eq!(texts.len(), codes.len());
    assert_eq!(
        failure_text("anything else"),
        failure_text(FAIL_RELAY_REFUSED)
    );
}
