//! The relay service against the relay client's in-process fake relay
//! (`crates/relay-client/tests/support`), with a manual clock: enrolment,
//! heartbeat timing, `bye`, the persistent seq store, the watch handshake
//! as the control requests carry it, the watcher's events, unwatching,
//! and a hostile or slow relay. The exchange's address policy and helper
//! handling are tested in `exchange_tests` below.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../../relay-client/tests/support/mod.rs"]
mod fake;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_crypto::{KeyStore as _, MemoryKeyStore};
use crabitty_notify::{Event, EventKind, HostRef};
use crabitty_relay_client::{
    Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, RelayUrl, Sequencer,
};
use crabitty_session_proto::msg::{ControlMsg, ErrorCode, HeartbeatResult, WatchRequest};

use super::exchange::{AddressPolicy, Exchanges, Resolve};
use super::state::{StateFile, StateSeqStore};
use super::{RelayOptions, RelayService, watch_key_service};
use crate::msg::{Bus, FactsUpdate, RelayMsg};

use fake::{FakeRelay, FakeState};

pub(super) struct TempDir(pub PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "sessiond-relay-{tag}-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Events raised, for the assertions.
#[derive(Default)]
pub(super) struct Captured(pub Mutex<Vec<Event>>);

impl Bus for Captured {
    fn raise(&self, e: Event) {
        self.0.lock().unwrap().push(e);
    }
    fn facts(&self, _: FactsUpdate) {}
}

impl Captured {
    pub(super) fn of(&self, k: EventKind) -> Vec<Event> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == k)
            .cloned()
            .collect()
    }
}

pub(super) fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {what}");
}

/// Every name resolves to loopback (the fake relays are in process).
struct Loopback;

impl Resolve for Loopback {
    fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    }
}

/// Fake relays by origin, behind the real address policy: a request goes
/// to the fake only after the policy passed it.
#[derive(Default)]
struct FakeNet {
    relays: Mutex<HashMap<String, Arc<FakeRelay>>>,
    allow_http_private: bool,
    /// Requests that reached a fake, as (origin pinned, url).
    seen: Mutex<Vec<(String, String)>>,
}

struct Pinned {
    net: Arc<FakeNet>,
    policy: AddressPolicy,
}

impl Exchange for Pinned {
    fn exchange(&self, mut r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.policy.check(&r.url)?;
        let origin = self.policy.origin.origin().to_string();
        let relay = self
            .net
            .relays
            .lock()
            .unwrap()
            .get(&origin)
            .cloned()
            .ok_or_else(|| ExchangeError::Transport("connection refused".into()))?;
        self.net
            .seen
            .lock()
            .unwrap()
            .push((origin.clone(), r.url.clone()));
        r.url = format!("{}{}", fake::ORIGIN, r.target());
        relay.exchange(r)
    }
}

struct NetExchanges(Arc<FakeNet>);

impl Exchanges for NetExchanges {
    fn pinned(&self, origin: &RelayUrl, _: Duration) -> Arc<dyn Exchange> {
        Arc::new(Pinned {
            net: Arc::clone(&self.0),
            policy: AddressPolicy {
                origin: origin.clone(),
                allow_http_private: self.0.allow_http_private,
                resolver: Arc::new(Loopback),
            },
        })
    }
}

const RELAY: &str = "http://relay.test";
const T0: u64 = 1_800_000_000_000;

/// One daemon's relay service with its own directory and key store.
struct Daemon {
    dir: PathBuf,
    store: Arc<MemoryKeyStore>,
    bus: Arc<Captured>,
    actor: Arc<Mutex<Vec<RelayMsg>>>,
    svc: Arc<RelayService>,
    host: HostRef,
}

struct Rig {
    _tmp: TempDir,
    clock: Arc<ManualClock>,
    net: Arc<FakeNet>,
    relay: Arc<FakeRelay>,
}

impl Rig {
    fn new() -> Self {
        let relay = FakeRelay::new(T0);
        relay.add_token("tok-1");
        let net = Arc::new(FakeNet::default());
        net.relays
            .lock()
            .unwrap()
            .insert(RELAY.into(), Arc::clone(&relay));
        Self {
            _tmp: TempDir::new("rig"),
            clock: Arc::new(ManualClock::new(T0)),
            net,
            relay,
        }
    }

    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
        self.relay.clock.advance(ms);
    }

    fn opts(&self, name: &str, store: &Arc<MemoryKeyStore>, host: &HostRef) -> RelayOptions {
        let dir = self._tmp.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let config = crabitty_config::remote::Relay {
            interval: crabitty_config::units::Duration::from_secs(60),
            deadline: crabitty_config::units::Duration::from_secs(180),
            ..Default::default()
        };
        let mut o = RelayOptions::new(
            dir,
            Some(Arc::clone(store) as Arc<dyn crabitty_crypto::KeyStore>),
            host.clone(),
            config,
        );
        o.exchanges = Some(Arc::new(NetExchanges(Arc::clone(&self.net))));
        o.clock = Arc::clone(&self.clock) as Arc<dyn crabitty_relay_client::Clock>;
        o.poll_wait_s = 0;
        o.max_wait = Duration::from_millis(5);
        o
    }

    fn daemon_with(&self, name: &str, f: impl FnOnce(&mut RelayOptions)) -> Daemon {
        self.daemon_in(name, Arc::new(MemoryKeyStore::default()), f)
    }

    fn daemon_in(
        &self,
        name: &str,
        store: Arc<MemoryKeyStore>,
        f: impl FnOnce(&mut RelayOptions),
    ) -> Daemon {
        let host = HostRef {
            id: format!("{:0>16}", name.len()),
            label: format!("{name}-label"),
            tags: vec!["prod".into()],
        };
        let bus = Arc::new(Captured::default());
        let actor = Arc::new(Mutex::new(Vec::new()));
        let mut o = self.opts(name, &store, &host);
        o.bus = Some(Arc::clone(&bus) as Arc<dyn Bus>);
        let a = Arc::clone(&actor);
        o.to_actor = Arc::new(move |m| a.lock().unwrap().push(m));
        f(&mut o);
        let dir = o.sessiond_dir.clone();
        let svc = RelayService::start(o).unwrap();
        Daemon {
            dir,
            store,
            bus,
            actor,
            svc,
            host,
        }
    }

    fn daemon(&self, name: &str) -> Daemon {
        self.daemon_with(name, |_| {})
    }

    fn beats(&self, key: &str) -> u64 {
        self.relay
            .state
            .lock()
            .unwrap()
            .daemons
            .get(key)
            .map_or(0, |d| d.beats)
    }
}

fn key_hex(d: &Daemon) -> String {
    d.svc.core().ids.loaded().unwrap().key_id().hex()
}

fn enroll(d: &Daemon) {
    let r = d.svc.answer(
        true,
        ControlMsg::RelayEnroll {
            url: RELAY.into(),
            token: "tok-1".into(),
        },
    );
    assert_eq!(r, ControlMsg::Done, "{r:?}");
}

/// The watch handshake of spec 15.2 as `ctl relay watch` drives it: the
/// watcher's device key, the host's grant, the watcher's install.
fn handshake(host: &Daemon, watcher: &Daemon) -> crabitty_session_proto::msg::WatchGranted {
    let ControlMsg::IdentityKey { key_id, public } =
        watcher.svc.answer(true, ControlMsg::IdentityRequest)
    else {
        panic!("no identity");
    };
    assert_eq!(public.len(), 65);
    assert_eq!(
        crabitty_crypto::PublicKey::from_sec1(&public)
            .unwrap()
            .key_id()
            .0,
        key_id
    );
    let ControlMsg::WatchGranted(g) = host.svc.answer(
        true,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: public,
            watcher_label: "desk\u{1b}[31m".into(),
        }),
    ) else {
        panic!("no grant");
    };
    assert_eq!(g.relay_url, RELAY);
    assert_eq!(g.host_id, host.host.id);
    assert_eq!(g.deadline_s, 180);
    let r = watcher
        .svc
        .answer(true, ControlMsg::WatchInstall { granted: g.clone() });
    assert_eq!(r, ControlMsg::Done, "{r:?}");
    g
}

#[test]
fn enrolment_records_the_relay_and_key_id_and_heartbeats_on_time() {
    let rig = Rig::new();
    let d = rig.daemon("host");
    assert_eq!(super::cached_key_id(&d.dir), None);
    assert!(d.svc.status_now().enrollment.is_none());
    enroll(&d);
    let key = key_hex(&d);
    // The key id is in the state file for the next start's hello and
    // host id, and the key itself only in the key store.
    let cached = super::cached_key_id(&d.dir).unwrap();
    assert_eq!(crabitty_relay_client::encoding::hex_encode(&cached), key);
    let text = std::fs::read_to_string(d.dir.join(super::STATE_FILE)).unwrap();
    assert!(text.contains(RELAY) && !text.contains("tok-1"), "{text}");
    assert!(
        d.store
            .get(crabitty_brand::APP_ID, crate::access_log::IDENTITY_NAME)
            .unwrap()
            .is_some()
    );
    let st = d.svc.status_now().enrollment.unwrap();
    assert_eq!(
        (st.url.as_str(), st.interval_s, st.deadline_s),
        (RELAY, 60, 180)
    );
    assert_eq!(st.key_id, key);
    // Exactly one interval after enrolment, not a millisecond before.
    rig.advance(59_999);
    d.svc.wake();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.beats(&key), 0);
    rig.advance(1);
    d.svc.wake();
    wait_for("the first heartbeat", Duration::from_secs(5), || {
        rig.beats(&key) == 1
    });
    rig.advance(60_000);
    d.svc.wake();
    wait_for("the second heartbeat", Duration::from_secs(5), || {
        rig.beats(&key) == 2
    });
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.beats(&key), 2);
    wait_for(
        "the heartbeat in the status",
        Duration::from_secs(5),
        || {
            matches!(
                d.svc.status_now().enrollment.map(|e| e.last),
                Some(HeartbeatResult::Ok { .. })
            )
        },
    );
    assert!(
        d.actor
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, RelayMsg::Heartbeat(HeartbeatResult::Ok { .. })))
    );
    // A clean stop sends `bye`: the relay pauses the daemon, no alarm.
    d.svc.stop(true);
    assert_eq!(rig.relay.daemon_state(&key), Some(FakeState::Paused));
    rig.advance(1_000_000);
    rig.relay.tick();
    assert_eq!(rig.relay.daemon_state(&key), Some(FakeState::Paused));
    assert_eq!(rig.relay.violations.load(Ordering::SeqCst), 0);
}

#[test]
fn alert_on_clean_stop_and_upgrades_send_no_bye() {
    let rig = Rig::new();
    let d = rig.daemon_with("host", |o| o.config.alert_on_clean_stop = true);
    enroll(&d);
    let key = key_hex(&d);
    d.svc.stop(true);
    assert_eq!(rig.relay.daemon_state(&key), Some(FakeState::Alive));
    let d2 = rig.daemon("other");
    enroll(&d2);
    let key2 = key_hex(&d2);
    d2.svc.stop(false);
    assert_eq!(rig.relay.daemon_state(&key2), Some(FakeState::Alive));
    // Without heartbeats the relay fires.
    rig.advance(181_000);
    rig.relay.tick();
    assert_eq!(rig.relay.daemon_state(&key), Some(FakeState::Unreachable));
}

#[test]
fn a_restarted_daemon_resumes_heartbeats_from_its_state_without_reading_keys_at_start() {
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let d = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&d);
    let key = key_hex(&d);
    d.svc.stop(false);
    // The second life: same directory and key store.
    let d = rig.daemon_in("host", Arc::clone(&store), |_| {});
    wait_for(
        "the identity loaded by the agent",
        Duration::from_secs(5),
        || d.svc.core().ids.loaded().is_some(),
    );
    assert_eq!(key_hex(&d), key);
    rig.advance(0);
    d.svc.wake();
    wait_for("a heartbeat at once", Duration::from_secs(5), || {
        rig.beats(&key) == 1
    });
    // Its seqs continue above the first life's (the relay would refuse a
    // replay otherwise; the fake checks seq per key).
    let seen = rig.relay.state.lock().unwrap().seen.clone();
    let seqs: Vec<u64> = seen.iter().filter_map(|s| s.2).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    d.svc.stop(false);
}

/// 10.4: a paired device's watch with `push` reaches the relay as
/// `"push": true`, the state file's grant record keeps the flag, and the
/// one-time re-seal of a later start (a new host label) registers the watch
/// again with it; a Phase 5 watch (`WatchRequest`) carries none.
#[test]
fn a_paired_watch_keeps_its_push_flag_across_a_reseal() {
    use crate::push::RelayLink as _;
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&host);
    let watcher = rig.daemon("watcher");
    let phase5 = handshake(&host, &watcher);
    let device = crabitty_crypto::Identity::generate().unwrap();
    let w = host
        .svc
        .watch_paired(&device.public(), "phone", &[0x5a; 32], true)
        .unwrap();
    let pushes = |h: &[u8; 16]| {
        rig.relay.state.lock().unwrap().watches[&crabitty_relay_client::encoding::hex_encode(h)]
            .push
    };
    assert!(pushes(&w.handle));
    assert!(!pushes(&phase5.handle));
    let file = || std::fs::read_to_string(host.dir.join(super::state::STATE_FILE)).unwrap();
    let text = file();
    assert_eq!(text.matches("\"push\": true").count(), 1, "{text}");
    assert!(!text.contains("\"push\": false"), "{text}");
    host.svc.stop(false);

    // The second life with another label: both watches are re-sealed, the
    // paired one still with push.
    let puts = || {
        rig.relay
            .state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|s| s.0 == "PUT" && s.1.starts_with("/v1/watch/"))
            .count()
    };
    let before = puts();
    let host = rig.daemon_in("host", Arc::clone(&store), |o| {
        o.host.label = "renamed".into();
    });
    rig.advance(0);
    host.svc.wake();
    wait_for("both watches re-sealed", Duration::from_secs(5), || {
        puts() == before + 2
    });
    assert!(pushes(&w.handle));
    assert!(!pushes(&phase5.handle));
    // The relay has a watch before the daemon has written it down: the
    // file is waited for (a run showed it read with one of the two).
    wait_for(
        "the state file names both re-sealed watches",
        Duration::from_secs(5),
        || file().matches("renamed").count() == 2,
    );
    let text = file();
    assert_eq!(text.matches("\"push\": true").count(), 1, "{text}");
    assert_eq!(text.matches("renamed").count(), 2, "{text}");
    host.svc.stop(false);
    watcher.svc.stop(false);
}

/// Mobile spec 18.3: when a device's `K_notify` epoch rolls over, the
/// watch granted to it is sealed again with the new epoch's key under the
/// same handle, `push` as recorded: the relay's stored notices open with
/// the new key and no longer with the old one, the stored watch key is the
/// new one. A device without a granted watch is left alone.
#[test]
fn a_paired_watch_is_resealed_when_its_notify_epoch_rolls_over() {
    use crate::push::RelayLink as _;
    use crabitty_relay_client::{NotifyKey, open_notice};
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&host);
    let device = crabitty_crypto::Identity::generate().unwrap();
    let (k1, k2) = ([0x11; 32], [0x22; 32]);
    let w = host
        .svc
        .watch_paired(&device.public(), "phone", &k1, true)
        .unwrap();
    let hex = crabitty_relay_client::encoding::hex_encode(&w.handle);
    let sealed = || {
        let st = rig.relay.state.lock().unwrap();
        let x = &st.watches[&hex];
        (x.unreachable.clone(), x.recovered.clone(), x.push)
    };
    let (u, _, _) = sealed();
    assert!(open_notice(&NotifyKey::from_bytes(k1), &w.handle, &u).is_some());

    // The rollover as the registry reports it: the entry with the new
    // epoch, whose key the service agent stored first.
    let entry = crabitty_pairing::DeviceEntry {
        key: device.public(),
        name: "phone".into(),
        platform: crabitty_pairing::Platform::Android,
        role: crabitty_pairing::Role::ReadWrite,
        added_by: "local".into(),
        added_ms: 1,
        expires_ms: None,
        last_seen_ms: None,
        install_id: [0; 16],
        notify_epoch: 2,
        epoch_started_ms: T0,
        epoch_unacked: false,
        push: None,
        next_key: None,
    };
    store
        .put(
            &watch_key_service(),
            &format!("pair-{}-2", device.key_id().hex()),
            &k2,
        )
        .unwrap();
    host.svc.reseal_on_epoch(&entry);
    let (u, r, push) = sealed();
    let new = NotifyKey::from_bytes(k2);
    let n = open_notice(&new, &w.handle, &u).expect("unreachable opens with the new key");
    assert_eq!(n.host.id, host.host.id);
    assert!(open_notice(&new, &w.handle, &r).is_some());
    assert!(open_notice(&NotifyKey::from_bytes(k1), &w.handle, &u).is_none());
    assert!(push, "push kept as recorded");
    assert_eq!(
        store
            .get(&watch_key_service(), &format!("grant-{hex}"))
            .unwrap()
            .as_deref(),
        Some(&k2[..])
    );
    let st = host.svc.core().state.get();
    assert_eq!(st.grants.len(), 1);
    assert_eq!(st.grants[0].handle, hex);
    assert!(st.grants[0].push);

    // A device this daemon granted no watch: nothing to re-seal.
    let other = crabitty_crypto::Identity::generate().unwrap();
    assert_eq!(host.svc.reseal_paired(&other.public(), &k2), Ok(false));
    assert_eq!(host.svc.core().state.get().grants.len(), 1);
    host.svc.stop(false);
}

/// A paired device's registry entry at `epoch`, acknowledged (so its
/// sealing epoch is `epoch`).
fn paired_entry(device: &crabitty_crypto::Identity, epoch: u32) -> crabitty_pairing::DeviceEntry {
    crabitty_pairing::DeviceEntry {
        key: device.public(),
        name: "phone".into(),
        platform: crabitty_pairing::Platform::Android,
        role: crabitty_pairing::Role::ReadWrite,
        added_by: "local".into(),
        added_ms: 1,
        expires_ms: None,
        last_seen_ms: None,
        install_id: [0; 16],
        notify_epoch: epoch,
        epoch_started_ms: T0,
        epoch_unacked: false,
        push: None,
        next_key: None,
    }
}

/// The registry as the retries read it: the test changes the entry.
fn registry_of(
    host: &Daemon,
    entry: Option<crabitty_pairing::DeviceEntry>,
) -> Arc<Mutex<Option<crabitty_pairing::DeviceEntry>>> {
    let registry = Arc::new(Mutex::new(entry));
    let r = Arc::clone(&registry);
    host.svc
        .set_device_lookup(Arc::new(move |id: &crabitty_crypto::KeyId| {
            r.lock().unwrap().clone().filter(|e| e.key_id() == *id)
        }));
    registry
}

/// One successful heartbeat of `host` (whose daemon key is `key`) after
/// this point.
fn beat(rig: &Rig, host: &Daemon, key: &str) {
    let before = rig.beats(key);
    for _ in 0..10 {
        rig.advance(60_000);
        host.svc.wake();
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if rig.beats(key) > before {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    panic!("no successful heartbeat");
}

/// The watch `PUT`s the relay has seen.
fn watch_puts(rig: &Rig) -> usize {
    rig.relay
        .state
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|s| s.0 == "PUT" && s.1.starts_with("/v1/watch/"))
        .count()
}

/// Mobile spec 18.3, a re-seal that fails: broken, this shows a paired
/// watch left sealed with the old key after the relay was unreachable at
/// the moment of the change (nothing tries again), or a retry that seals
/// with the epoch remembered at the failure instead of the sealing epoch
/// the registry gives at the retry.
#[test]
fn a_failed_reseal_is_done_after_the_next_successful_heartbeat_with_the_epoch_then() {
    use crate::push::RelayLink as _;
    use crabitty_relay_client::{NotifyKey, open_notice};
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&host);
    let key = key_hex(&host);
    let device = crabitty_crypto::Identity::generate().unwrap();
    let id = device.key_id();
    let (k1, k2, k3) = ([0x11; 32], [0x22; 32], [0x33; 32]);
    let w = host
        .svc
        .watch_paired(&device.public(), "phone", &k1, true)
        .unwrap();
    let hex = crabitty_relay_client::encoding::hex_encode(&w.handle);
    for (e, k) in [(2, k2), (3, k3)] {
        store
            .put(&watch_key_service(), &format!("pair-{}-{e}", id.hex()), &k)
            .unwrap();
    }
    let registry = registry_of(&host, Some(paired_entry(&device, 2)));
    // The relay is unreachable when epoch 2 starts to seal: marked.
    let relay = rig.net.relays.lock().unwrap().remove(RELAY).unwrap();
    host.svc.reseal_on_epoch(&paired_entry(&device, 2));
    assert!(host.svc.reseal_pending(&id));
    // A failed heartbeat tries nothing.
    rig.advance(60_000);
    host.svc.wake();
    std::thread::sleep(Duration::from_millis(200));
    assert!(host.svc.reseal_pending(&id));
    // The registry moves on to epoch 3 meanwhile; the relay comes back.
    *registry.lock().unwrap() = Some(paired_entry(&device, 3));
    rig.net.relays.lock().unwrap().insert(RELAY.into(), relay);
    beat(&rig, &host, &key);
    wait_for("the re-seal tried again", Duration::from_secs(5), || {
        !host.svc.reseal_pending(&id)
    });
    let u = {
        let st = rig.relay.state.lock().unwrap();
        st.watches[&hex].unreachable.clone()
    };
    assert!(open_notice(&NotifyKey::from_bytes(k3), &w.handle, &u).is_some());
    assert!(open_notice(&NotifyKey::from_bytes(k2), &w.handle, &u).is_none());
    assert!(open_notice(&NotifyKey::from_bytes(k1), &w.handle, &u).is_none());
    host.svc.stop(false);
}

/// Broken, this shows a revoked device's failed re-seal tried again (a
/// request for a device that is gone, kept for ever if it kept failing).
#[test]
fn a_revoked_devices_reseal_mark_is_dropped() {
    use crate::push::RelayLink as _;
    use crabitty_relay_client::{NotifyKey, open_notice};
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&host);
    let key = key_hex(&host);
    let device = crabitty_crypto::Identity::generate().unwrap();
    let id = device.key_id();
    let (k1, k2) = ([0x11; 32], [0x22; 32]);
    let w = host
        .svc
        .watch_paired(&device.public(), "phone", &k1, true)
        .unwrap();
    let hex = crabitty_relay_client::encoding::hex_encode(&w.handle);
    store
        .put(&watch_key_service(), &format!("pair-{}-2", id.hex()), &k2)
        .unwrap();
    let registry = registry_of(&host, Some(paired_entry(&device, 2)));
    let relay = rig.net.relays.lock().unwrap().remove(RELAY).unwrap();
    host.svc.reseal_on_epoch(&paired_entry(&device, 2));
    assert!(host.svc.reseal_pending(&id));
    // Revoked before the relay comes back.
    *registry.lock().unwrap() = None;
    rig.net.relays.lock().unwrap().insert(RELAY.into(), relay);
    let before = watch_puts(&rig);
    beat(&rig, &host, &key);
    wait_for("the mark dropped", Duration::from_secs(5), || {
        !host.svc.reseal_pending(&id)
    });
    beat(&rig, &host, &key);
    assert_eq!(watch_puts(&rig), before, "no re-seal for a revoked device");
    let u = {
        let st = rig.relay.state.lock().unwrap();
        st.watches[&hex].unreachable.clone()
    };
    assert!(open_notice(&NotifyKey::from_bytes(k1), &w.handle, &u).is_some());
    host.svc.stop(false);
}

/// Broken, this shows re-seal requests sent at heartbeats when no re-seal
/// failed: beyond the one sweep of a start (a device sealed above its
/// pairing epoch, re-sealed once in case a failure before the start was
/// forgotten), nothing is sent, and a device at its pairing epoch is
/// never re-sealed.
#[test]
fn nothing_is_resealed_again_when_nothing_failed() {
    use crate::push::RelayLink as _;
    use crabitty_relay_client::{NotifyKey, open_notice};
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&host);
    let key = key_hex(&host);
    let first = crabitty_crypto::Identity::generate().unwrap();
    let later = crabitty_crypto::Identity::generate().unwrap();
    let (k1, k2) = ([0x11; 32], [0x22; 32]);
    let _first_watch = host
        .svc
        .watch_paired(&first.public(), "phone", &k1, true)
        .unwrap();
    let w = host
        .svc
        .watch_paired(&later.public(), "tablet", &k2, true)
        .unwrap();
    store
        .put(
            &watch_key_service(),
            &format!("pair-{}-1", first.key_id().hex()),
            &k1,
        )
        .unwrap();
    store
        .put(
            &watch_key_service(),
            &format!("pair-{}-2", later.key_id().hex()),
            &k2,
        )
        .unwrap();
    let entries = vec![paired_entry(&first, 1), paired_entry(&later, 2)];
    host.svc
        .set_device_lookup(Arc::new(move |id: &crabitty_crypto::KeyId| {
            entries.iter().find(|e| e.key_id() == *id).cloned()
        }));
    let before = watch_puts(&rig);
    beat(&rig, &host, &key);
    wait_for("the start's one sweep", Duration::from_secs(5), || {
        watch_puts(&rig) == before + 1
    });
    for _ in 0..3 {
        beat(&rig, &host, &key);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(watch_puts(&rig), before + 1);
    assert!(!host.svc.reseal_pending(&first.key_id()));
    assert!(!host.svc.reseal_pending(&later.key_id()));
    let hex = crabitty_relay_client::encoding::hex_encode(&w.handle);
    let u = {
        let st = rig.relay.state.lock().unwrap();
        st.watches[&hex].unreachable.clone()
    };
    assert!(open_notice(&NotifyKey::from_bytes(k2), &w.handle, &u).is_some());
    host.svc.stop(false);
}

/// A key store that refuses everything, as a locked keyring does.
struct Locked;

impl crabitty_crypto::KeyStore for Locked {
    fn get(&self, _: &str, _: &str) -> Result<Option<Vec<u8>>, crabitty_crypto::CryptoError> {
        Err(crabitty_crypto::CryptoError::Store("locked".into()))
    }
    fn put(&self, _: &str, _: &str, _: &[u8]) -> Result<(), crabitty_crypto::CryptoError> {
        Err(crabitty_crypto::CryptoError::Store("locked".into()))
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), crabitty_crypto::CryptoError> {
        Err(crabitty_crypto::CryptoError::Store("locked".into()))
    }
}

#[test]
fn a_locked_key_store_never_blocks_start_or_status() {
    let rig = Rig::new();
    let store = Arc::new(MemoryKeyStore::default());
    let d = rig.daemon_in("host", Arc::clone(&store), |_| {});
    enroll(&d);
    d.svc.stop(false);
    let mut o = rig.opts("host", &store, &d.host);
    o.key_store = Some(Arc::new(Locked));
    let started = Instant::now();
    let svc = RelayService::start(o).unwrap();
    let status = svc.status_now();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(status.enrollment.is_some());
    wait_for("the reason in the status", Duration::from_secs(5), || {
        matches!(
            svc.status_now().enrollment.map(|e| e.last),
            Some(HeartbeatResult::Failed { message, .. }) if message.contains("locked")
        )
    });
    let r = svc.answer(true, ControlMsg::IdentityRequest);
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Failed,
                ..
            }
        ),
        "{r:?}"
    );
    svc.stop(false);
}

#[test]
fn the_seq_store_persists_reserves_ahead_and_ignores_replay() {
    let tmp = TempDir::new("seq");
    let key = crabitty_crypto::KeyId([7; 16]);
    let used = {
        let st = StateFile::open(&tmp.0).unwrap();
        let s = Sequencer::new(Box::new(StateSeqStore(Arc::clone(&st))));
        let mut last = 0;
        for _ in 0..40 {
            last = s
                .begin(key, crabitty_relay_client::Role::Daemon, RELAY)
                .unwrap()
                .seq();
        }
        last
    };
    assert_eq!(used, 40);
    // A second life starts above every seq sent (stored before sending).
    let st = StateFile::open(&tmp.0).unwrap();
    let s = Sequencer::new(Box::new(StateSeqStore(Arc::clone(&st))));
    let next = s
        .begin(key, crabitty_relay_client::Role::Device, RELAY)
        .unwrap()
        .seq();
    assert!(next > used, "{next} after {used}");
    // A relay's `replay` answer does not move the counter.
    let rig = Rig::new();
    let d = rig.daemon("host");
    enroll(&d);
    let k = key_hex(&d);
    let before = rig.relay.state.lock().unwrap().daemons[&k].last_seq;
    rig.relay.inject.lock().unwrap().push_back(Ok(HttpResponse {
        status: 409,
        headers: vec![],
        body: br#"{"error":"replay"}"#.to_vec(),
    }));
    rig.advance(60_000);
    d.svc.wake();
    wait_for("the refused heartbeat", Duration::from_secs(5), || {
        matches!(
            d.svc.status_now().enrollment.map(|e| e.last),
            Some(HeartbeatResult::Failed { .. })
        )
    });
    rig.advance(60_000);
    d.svc.wake();
    wait_for("the next heartbeat", Duration::from_secs(5), || {
        rig.beats(&k) == 1
    });
    let after = rig.relay.state.lock().unwrap().daemons[&k].last_seq;
    assert!(after <= before + 2, "{before} -> {after}");
    d.svc.stop(false);
    // A damaged state file is refused, not overwritten.
    let bad = TempDir::new("bad");
    std::fs::write(bad.0.join(super::STATE_FILE), b"{\"v\":9}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            bad.0.join(super::STATE_FILE),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    assert!(StateFile::open(&bad.0).is_err());
    assert_eq!(
        std::fs::read(bad.0.join(super::STATE_FILE)).unwrap(),
        b"{\"v\":9}"
    );
}

#[test]
fn watch_handshake_then_unreachable_and_recovered_on_the_watchers_bus() {
    let rig = Rig::new();
    let host_store = Arc::new(MemoryKeyStore::default());
    let host = rig.daemon_in("host", Arc::clone(&host_store), |_| {});
    let watcher = rig.daemon("watcher");
    enroll(&host);
    let g = handshake(&host, &watcher);
    let hex = crabitty_relay_client::encoding::hex_encode(&g.handle);
    // K_notify is in both key stores, never in a state file.
    let svc = watch_key_service();
    assert_eq!(
        host.store
            .get(&svc, &format!("grant-{hex}"))
            .unwrap()
            .unwrap(),
        g.k_notify
    );
    assert_eq!(
        watcher
            .store
            .get(&svc, &format!("held-{hex}"))
            .unwrap()
            .unwrap(),
        g.k_notify
    );
    for d in [&host, &watcher] {
        let text = std::fs::read_to_string(d.dir.join(super::STATE_FILE)).unwrap();
        let k = crabitty_relay_client::encoding::b64_encode(&g.k_notify);
        let kh = crabitty_relay_client::encoding::hex_encode(&g.k_notify);
        assert!(!text.contains(&k) && !text.contains(&kh));
    }
    let hs = host.svc.status_now().enrollment.unwrap();
    assert_eq!(hs.watchers, 1);
    let ws = watcher.svc.status_now().watching;
    assert_eq!(ws.len(), 1);
    assert_eq!(
        (ws[0].host_id.as_str(), ws[0].relay_origin.as_str()),
        (host.host.id.as_str(), RELAY)
    );
    // The watcher polls an empty inbox meanwhile.
    rig.advance(10_000);
    watcher.svc.wake();
    wait_for("a poll", Duration::from_secs(5), || {
        watcher.svc.status_now().watching[0].last_poll_ms.is_some()
    });
    // The host goes silent (no bye) past its deadline.
    host.svc.stop(false);
    rig.advance(181_000);
    rig.relay.tick();
    watcher.svc.wake();
    wait_for("host.unreachable", Duration::from_secs(5), || {
        !watcher.bus.of(EventKind::HostUnreachable).is_empty()
    });
    let e = &watcher.bus.of(EventKind::HostUnreachable)[0];
    assert_eq!(e.origin, crabitty_notify::Origin::Relay);
    assert_eq!(e.host.id, host.host.id);
    assert_eq!(e.host.label, "host-label");
    assert_eq!(e.host.tags, vec!["prod".to_string()]);
    assert_eq!(e.data["deadline_s"], 180);
    let fired = e.data["fired_at"].as_u64().unwrap();
    assert!(watcher.svc.status_now().watching[0].unreachable);
    assert!(watcher.actor.lock().unwrap().iter().any(|m| matches!(
        m,
        RelayMsg::Watch {
            unreachable: true,
            ..
        }
    )));
    // Polling on does not raise it again.
    for _ in 0..3 {
        rig.advance(6_000);
        watcher.svc.wake();
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(watcher.bus.of(EventKind::HostUnreachable).len(), 1);
    // The host comes back (its next life heartbeats at once).
    let host = rig.daemon_in("host", host_store, |_| {});
    rig.advance(5_000);
    host.svc.wake();
    wait_for("host.recovered", Duration::from_secs(5), || {
        watcher.svc.wake();
        rig.advance(1_000);
        !watcher.bus.of(EventKind::HostRecovered).is_empty()
    });
    let r = &watcher.bus.of(EventKind::HostRecovered)[0];
    assert_eq!(r.host.id, host.host.id);
    let down = r.data["down_ms"].as_u64().unwrap();
    assert!(down >= 5_000, "{down}");
    assert!(r.data["fired_at"].as_u64().unwrap() > fired);
    assert_ne!(r.id, e.id);
    assert_eq!(rig.relay.violations.load(Ordering::SeqCst), 0);
    host.svc.stop(false);
    watcher.svc.stop(false);
}

#[test]
fn unwatch_on_both_sides_and_unknown_handles() {
    let rig = Rig::new();
    let host = rig.daemon("host");
    let watcher = rig.daemon("watcher");
    enroll(&host);
    let g = handshake(&host, &watcher);
    // Asking again (same device) replaces the watch under the same handle.
    let g2 = handshake(&host, &watcher);
    assert_eq!(g2.handle, g.handle);
    assert_ne!(g2.k_notify, g.k_notify);
    assert_eq!(rig.relay.state.lock().unwrap().watches.len(), 1);
    let r = host
        .svc
        .answer(true, ControlMsg::Unwatch { handle: [9; 16] });
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(
        host.svc
            .answer(true, ControlMsg::Unwatch { handle: g.handle }),
        ControlMsg::Done
    );
    assert!(rig.relay.state.lock().unwrap().watches.is_empty());
    assert_eq!(host.svc.status_now().enrollment.unwrap().watchers, 0);
    let hex = crabitty_relay_client::encoding::hex_encode(&g.handle);
    assert!(
        host.store
            .get(&watch_key_service(), &format!("grant-{hex}"))
            .unwrap()
            .is_none()
    );
    let r = watcher.svc.answer(
        true,
        ControlMsg::UnwatchHost {
            host_id: "ffffffffffffffff".into(),
        },
    );
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(
        watcher.svc.answer(
            true,
            ControlMsg::UnwatchHost {
                host_id: host.host.id.clone()
            }
        ),
        ControlMsg::Done
    );
    assert!(watcher.svc.status_now().watching.is_empty());
    assert!(
        watcher
            .store
            .get(&watch_key_service(), &format!("held-{hex}"))
            .unwrap()
            .is_none()
    );
    host.svc.stop(false);
    watcher.svc.stop(false);
}

#[test]
fn requests_need_an_admin_and_are_checked() {
    let rig = Rig::new();
    let d = rig.daemon("host");
    for c in [
        ControlMsg::IdentityRequest,
        ControlMsg::RelayEnroll {
            url: RELAY.into(),
            token: "tok-1".into(),
        },
        ControlMsg::UnwatchHost {
            host_id: "0".repeat(16),
        },
    ] {
        let r = d.svc.answer(false, c);
        assert!(
            matches!(
                r,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{r:?}"
        );
    }
    assert!(matches!(
        d.svc.answer(false, ControlMsg::RelayStatus),
        ControlMsg::RelayStatusReply(_)
    ));
    // Not enrolled: no grant.
    let id = crabitty_crypto::Identity::generate().unwrap();
    let r = d.svc.answer(
        true,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: id.public().sec1().to_vec(),
            watcher_label: "x".into(),
        }),
    );
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    enroll(&d);
    // A device key that is not a point.
    let r = d.svc.answer(
        true,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: vec![4; 65],
            watcher_label: "x".into(),
        }),
    );
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    // Bad tokens and URLs never reach the relay.
    for (url, token) in [("ftp://x", "t"), (RELAY, ""), (RELAY, "a\tb")] {
        let r = d.svc.answer(
            true,
            ControlMsg::RelayEnroll {
                url: url.into(),
                token: token.into(),
            },
        );
        assert!(
            matches!(
                r,
                ControlMsg::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "{r:?}"
        );
    }
    // A wrong token: the relay's refusal, without its text.
    let r = d.svc.answer(
        true,
        ControlMsg::RelayEnroll {
            url: RELAY.into(),
            token: "wrong".into(),
        },
    );
    assert!(
        matches!(&r, ControlMsg::Error { code: ErrorCode::Failed, message, .. } if message.contains("unauthorized")),
        "{r:?}"
    );
    // Malformed grants are refused by the watcher.
    let w = rig.daemon("watcher");
    let mut g = crabitty_session_proto::msg::WatchGranted {
        handle: [1; 16],
        k_notify: [2; 32],
        relay_url: "http://relay.test/path".into(),
        host_id: "0123456789abcdef".into(),
        host_label: "h".into(),
        deadline_s: 180,
    };
    let r = w
        .svc
        .answer(true, ControlMsg::WatchInstall { granted: g.clone() });
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    g.relay_url = RELAY.into();
    g.host_id = "0123456789ABCDEF".into();
    let r = w.svc.answer(true, ControlMsg::WatchInstall { granted: g });
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    d.svc.stop(false);
    w.svc.stop(false);
}

#[test]
fn a_configured_relay_url_pins_enrolment() {
    let rig = Rig::new();
    let d = rig.daemon_with("host", |o| o.config.url = "https://other.example".into());
    let r = d.svc.answer(
        true,
        ControlMsg::RelayEnroll {
            url: RELAY.into(),
            token: "tok-1".into(),
        },
    );
    assert!(
        matches!(
            r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    assert!(rig.net.seen.lock().unwrap().is_empty());
    d.svc.stop(false);
}

/// A watched host's grant names a relay; the watcher's exchanges go to that
/// origin only, under the address policy: plain http to a public address
/// is refused before anything is sent.
#[test]
fn a_hostile_grant_relay_url_is_held_to_the_address_policy() {
    let rig = Rig::new();
    let w = rig.daemon("watcher");
    let _ = w.svc.answer(true, ControlMsg::IdentityRequest);
    struct Public;
    impl Resolve for Public {
        fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
            Ok(vec![SocketAddr::from(([93, 184, 216, 34], port))])
        }
    }
    let p = AddressPolicy {
        origin: RelayUrl::parse("http://evil.example").unwrap(),
        allow_http_private: true,
        resolver: Arc::new(Public),
    };
    assert!(matches!(
        p.check("http://evil.example/v1/inbox?after=0&wait=0"),
        Err(ExchangeError::Policy(_))
    ));
    // Installing it is allowed (the user confirmed the origin); polling
    // it fails without reaching any relay.
    let g = crabitty_session_proto::msg::WatchGranted {
        handle: [1; 16],
        k_notify: [2; 32],
        relay_url: "http://evil.example".into(),
        host_id: "0123456789abcdef".into(),
        host_label: "h".into(),
        deadline_s: 180,
    };
    assert_eq!(
        w.svc.answer(true, ControlMsg::WatchInstall { granted: g }),
        ControlMsg::Done
    );
    for _ in 0..3 {
        rig.advance(70_000);
        w.svc.wake();
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(rig.net.seen.lock().unwrap().iter().all(|(o, _)| o == RELAY));
    assert!(w.bus.0.lock().unwrap().is_empty());
    w.svc.stop(false);
}

#[test]
fn a_slow_relay_never_blocks_status_and_queues_are_bounded() {
    let rig = Rig::new();
    let d = rig.daemon("host");
    enroll(&d);
    let key = key_hex(&d);
    *rig.relay.delay.lock().unwrap() = Duration::from_millis(400);
    rig.advance(60_000);
    d.svc.wake();
    std::thread::sleep(Duration::from_millis(50));
    // The heartbeat is in flight; the actor's status read is immediate.
    let started = Instant::now();
    for _ in 0..100 {
        let _ = crate::msg::RelayPort::status(&*d.svc);
    }
    assert!(started.elapsed() < Duration::from_millis(100));
    // Requests pile up only to the queue's size; the rest are refused.
    let id = crabitty_crypto::Identity::generate().unwrap();
    let svc = Arc::clone(&d.svc);
    let point = id.public().sec1().to_vec();
    let workers: Vec<_> = (0..super::QUEUE + 8)
        .map(|_| {
            let svc = Arc::clone(&svc);
            let point = point.clone();
            std::thread::spawn(move || {
                svc.answer(
                    true,
                    ControlMsg::WatchRequest(WatchRequest {
                        device_key: point,
                        watcher_label: "w".into(),
                    }),
                )
            })
        })
        .collect();
    let answers: Vec<ControlMsg> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    assert!(
        answers.iter().any(|a| matches!(
            a,
            ControlMsg::Error {
                code: ErrorCode::Limited,
                ..
            }
        )),
        "{answers:?}"
    );
    *rig.relay.delay.lock().unwrap() = Duration::ZERO;
    wait_for("the heartbeat", Duration::from_secs(10), || {
        rig.beats(&key) == 1
    });
    assert_eq!(rig.relay.violations.load(Ordering::SeqCst), 0);
    d.svc.stop(false);
}

#[test]
fn notices_the_watcher_does_not_hold_or_cannot_open_raise_nothing() {
    let rig = Rig::new();
    let host = rig.daemon("host");
    let watcher = rig.daemon("watcher");
    enroll(&host);
    let g = handshake(&host, &watcher);
    let device = watcher.svc.core().ids.loaded().unwrap().key_id().hex();
    let real = rig.relay.state.lock().unwrap().watches
        [&crabitty_relay_client::encoding::hex_encode(&g.handle)]
        .unreachable
        .clone();
    // A foreign handle, a forged blob, and a real blob under the wrong kind.
    {
        let mut st = rig.relay.state.lock().unwrap();
        let ib = st.inbox.entry(device.clone()).or_default();
        let mut forged = real.clone();
        let n = forged.len();
        forged[n - 1] ^= 1;
        for (cursor, handle, kind, sealed) in [
            (1, "ab".repeat(16), "unreachable", real.clone()),
            (
                2,
                crabitty_relay_client::encoding::hex_encode(&g.handle),
                "unreachable",
                forged,
            ),
            (
                3,
                crabitty_relay_client::encoding::hex_encode(&g.handle),
                "recovered",
                real,
            ),
        ] {
            ib.push(fake::Notice {
                cursor,
                handle,
                kind,
                sealed,
                fired_at: T0 + cursor,
            });
        }
        st.cursors.insert(device.clone(), 3);
    }
    for _ in 0..3 {
        rig.advance(6_000);
        watcher.svc.wake();
        std::thread::sleep(Duration::from_millis(30));
    }
    wait_for(
        "the inbox read and acknowledged",
        Duration::from_secs(5),
        || rig.relay.inbox_len(&device) == 0,
    );
    assert!(watcher.bus.0.lock().unwrap().is_empty());
    host.svc.stop(false);
    watcher.svc.stop(false);
}

#[test]
fn a_relay_down_for_ten_minutes_is_a_local_diagnostic_not_a_host_event() {
    let rig = Rig::new();
    let host = rig.daemon("host");
    let watcher = rig.daemon("watcher");
    enroll(&host);
    let _ = handshake(&host, &watcher);
    host.svc.stop(true);
    rig.relay.down.store(true, Ordering::SeqCst);
    for _ in 0..30 {
        rig.advance(60_000);
        watcher.svc.wake();
        std::thread::sleep(Duration::from_millis(15));
    }
    wait_for("the diagnostic", Duration::from_secs(5), || {
        watcher
            .actor
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, RelayMsg::Diagnostic(t) if t.contains(RELAY)))
    });
    assert!(
        watcher.svc.status_now().watching[0]
            .relay_down_since_ms
            .is_some()
    );
    assert!(watcher.bus.0.lock().unwrap().is_empty());
    watcher.svc.stop(false);
}

impl RelayService {
    fn status_now(&self) -> crabitty_session_proto::msg::RelayStatusReply {
        crate::msg::RelayPort::status(self)
    }
}

#[test]
fn a_hung_relay_cannot_hold_the_daemons_stop() {
    let rig = Rig::new();
    let d = rig.daemon("host");
    enroll(&d);
    *rig.relay.delay.lock().unwrap() = Duration::from_secs(60);
    rig.advance(60_000);
    d.svc.wake();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    d.svc.stop(true);
    let took = started.elapsed();
    let bound = super::BYE_TIMEOUT
        + super::exchange::HELPER_SLACK
        + Duration::from_secs(1)
        + Duration::from_secs(2);
    assert!(took < bound, "{took:?}");
}

// ---------------------------------------------------------------- the exchange

mod exchange_tests {
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, TcpListener};
    use std::sync::atomic::AtomicBool;

    use crabitty_plugin_host::net_helper::{HelperRequest, HelperResponse};

    use super::super::exchange::{HelperExchange, check_addr, wipe_headers};
    use super::*;

    fn policy(origin: &str, private: bool, addrs: Vec<IpAddr>) -> AddressPolicy {
        struct Fixed(Vec<IpAddr>);
        impl Resolve for Fixed {
            fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
                if self.0.is_empty() {
                    return Err(std::io::Error::other("no such host"));
                }
                Ok(self.0.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
            }
        }
        AddressPolicy {
            origin: RelayUrl::parse(origin).unwrap(),
            allow_http_private: private,
            resolver: Arc::new(Fixed(addrs)),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn origin_pinning() {
        let p = policy("https://relay.example", false, vec![ip("93.184.216.34")]);
        assert_eq!(
            p.check("https://relay.example/v1/heartbeat").unwrap(),
            vec![SocketAddr::from(([93, 184, 216, 34], 443))]
        );
        assert!(p.check("HTTPS://Relay.Example:443/v1/status").is_ok());
        for bad in [
            "http://relay.example/v1/heartbeat",
            "https://relay.example:8443/v1/heartbeat",
            "https://other.example/v1/heartbeat",
            "https://relay.example.evil/v1/heartbeat",
            "https://user@relay.example/v1/heartbeat",
            "https://relay.example/v1/a b",
            "https://relay.example",
        ] {
            assert!(
                matches!(p.check(bad), Err(ExchangeError::Policy(_))),
                "{bad}"
            );
        }
        let unresolved = policy("https://relay.example", false, vec![]);
        assert!(matches!(
            unresolved.check("https://relay.example/v1/status"),
            Err(ExchangeError::Transport(_))
        ));
    }

    #[test]
    fn address_rules() {
        for (a, https, private, ok) in [
            ("93.184.216.34", true, false, true),
            ("192.168.1.10", true, false, true),
            ("127.0.0.1", true, false, true),
            ("127.0.0.1", false, false, true),
            ("::1", false, false, true),
            ("192.168.1.10", false, false, false),
            ("192.168.1.10", false, true, true),
            ("10.0.0.1", false, true, true),
            ("169.254.1.1", false, true, true),
            ("fd00::1", false, true, true),
            ("fe80::1", false, true, true),
            ("::ffff:192.168.1.1", false, true, true),
            ("93.184.216.34", false, true, false),
            ("::ffff:8.8.8.8", false, true, false),
            ("100.64.0.1", false, true, false),
            ("0.0.0.0", true, true, false),
            ("::", true, true, false),
            ("224.0.0.1", true, true, false),
            ("ff02::1", true, true, false),
            ("255.255.255.255", true, true, false),
        ] {
            assert_eq!(
                check_addr(ip(a), https, private).is_ok(),
                ok,
                "{a} {https} {private}"
            );
        }
        // Every resolved address must pass: one public address among
        // private ones refuses plain http.
        let p = policy(
            "http://lan.relay:8787",
            true,
            vec![ip("192.168.1.10"), ip("93.184.216.34")],
        );
        assert!(matches!(
            p.check("http://lan.relay:8787/v1/heartbeat"),
            Err(ExchangeError::Policy(_))
        ));
        // IPv6 literals are used as given, never resolved.
        let p = policy("http://[::1]:8787", false, vec![]);
        assert_eq!(
            p.check("http://[::1]:8787/v1/status").unwrap(),
            vec!["[::1]:8787".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn header_values_are_wiped() {
        let mut h = vec![("Authorization".to_string(), "Bearer secret".to_string())];
        wipe_headers(&mut h);
        assert!(h.is_empty());
    }

    /// A fake `net-fetch`: a shell script that keeps its request, records
    /// its process id and answers a prepared response (or sleeps).
    fn fake_tool(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let p = dir.join("tool");
        std::fs::write(
            &p,
            format!("#!/bin/sh\necho $$ > \"{0}/pid\"\n{body}\n", dir.display()),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    fn exchange(tool: PathBuf, origin: &str, private: bool, timeout: Duration) -> HelperExchange {
        HelperExchange {
            tool,
            policy: AddressPolicy {
                origin: RelayUrl::parse(origin).unwrap(),
                allow_http_private: private,
                resolver: Arc::new(Loopback),
            },
            timeout,
            cancel: Arc::new(AtomicBool::new(false)),
            max_body: crate::relay::exchange::MAX_ANSWER_BODY,
        }
    }

    fn req(url: &str) -> HttpRequest {
        HttpRequest {
            method: "POST".into(),
            url: url.into(),
            headers: vec![("Authorization".into(), "Bearer tok-1".into())],
            body: b"{}".to_vec(),
        }
    }

    #[test]
    fn the_helper_gets_the_checked_addresses_and_redirects_are_refused() {
        let tmp = TempDir::new("tool");
        let answer = |status| {
            HelperResponse::Ok {
                status,
                headers: vec![],
                body: b"x".to_vec(),
            }
            .encode()
        };
        std::fs::write(tmp.0.join("resp"), answer(302)).unwrap();
        let tool = fake_tool(
            &tmp.0,
            &format!("cat > \"{0}/req\"\ncat \"{0}/resp\"", tmp.0.display()),
        );
        let ex = exchange(
            tool.clone(),
            "http://relay.lan:8787",
            true,
            Duration::from_secs(5),
        );
        let r = ex.exchange(req("http://relay.lan:8787/v1/enroll"));
        assert!(
            matches!(r, Err(ExchangeError::Policy(ref m)) if m.contains("redirect")),
            "{r:?}"
        );
        let sent = HelperRequest::decode(&std::fs::read(tmp.0.join("req")).unwrap()).unwrap();
        assert_eq!(sent.addrs, vec![SocketAddr::from(([127, 0, 0, 1], 8787))]);
        assert_eq!(sent.url, "http://relay.lan:8787/v1/enroll");
        // Loopback needs no private flag.
        assert!(!sent.plain_http_private);
        assert_eq!(sent.headers[0].1, "Bearer tok-1");
        std::fs::write(tmp.0.join("resp"), answer(204)).unwrap();
        let r = ex
            .exchange(req("http://relay.lan:8787/v1/heartbeat"))
            .unwrap();
        assert_eq!(r.status, 204);
        // Another origin never starts the helper.
        std::fs::remove_file(tmp.0.join("pid")).unwrap();
        assert!(matches!(
            ex.exchange(req("http://other.lan:8787/v1/heartbeat")),
            Err(ExchangeError::Policy(_))
        ));
        assert!(!tmp.0.join("pid").exists());
        // A helper answering garbage is a failure, not a response.
        std::fs::write(tmp.0.join("resp"), b"HNR1garbage").unwrap();
        assert!(matches!(
            ex.exchange(req("http://relay.lan:8787/v1/heartbeat")),
            Err(ExchangeError::Transport(_))
        ));
    }

    #[test]
    fn a_helper_past_its_deadline_is_killed_and_reaped() {
        let tmp = TempDir::new("slow");
        let tool = fake_tool(&tmp.0, "exec sleep 30");
        let ex = exchange(
            tool,
            "http://127.0.0.1:9",
            false,
            Duration::from_millis(100),
        );
        let started = Instant::now();
        let r = ex.exchange(req("http://127.0.0.1:9/v1/heartbeat"));
        let took = started.elapsed();
        assert_eq!(r, Err(ExchangeError::Timeout));
        assert!(
            took < Duration::from_millis(100)
                + super::super::exchange::HELPER_SLACK
                + Duration::from_secs(1),
            "{took:?}"
        );
        let pid = std::fs::read_to_string(tmp.0.join("pid")).unwrap();
        assert!(
            !Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "pid {pid}"
        );
        // Cancelled (daemon stop): killed at once.
        let tool = fake_tool(&tmp.0, "exec sleep 30");
        let ex = exchange(tool, "http://127.0.0.1:9", false, Duration::from_secs(20));
        let cancel = Arc::clone(&ex.cancel);
        let t = std::thread::spawn(move || ex.exchange(req("http://127.0.0.1:9/v1/heartbeat")));
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            t.join().unwrap(),
            Err(ExchangeError::Transport(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    fn plugin_tool() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let p = exe
            .parent()?
            .parent()?
            .join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
        p.is_file().then_some(p)
    }

    /// The real helper against a loopback server: an answer goes through;
    /// a redirect is refused and not followed.
    #[test]
    fn the_real_helper_over_loopback() {
        let Some(tool) = plugin_tool() else {
            eprintln!(
                "skipped: {} is not built beside the tests (`cargo build --bins`)",
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME
            );
            return;
        };
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut heads = Vec::new();
            for answer in [
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/x\r\nContent-Length: 0\r\n\r\n",
            ] {
                let (mut s, _) = l.accept().unwrap();
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).unwrap();
                heads.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                s.write_all(answer.as_bytes()).unwrap();
            }
            heads
        });
        let origin = format!("http://127.0.0.1:{port}");
        let ex = exchange(tool, &origin, false, Duration::from_secs(10));
        let r = ex.exchange(req(&format!("{origin}/v1/status"))).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"{}".as_slice()));
        let r = ex.exchange(req(&format!("{origin}/v1/status")));
        assert!(
            matches!(r, Err(ExchangeError::Policy(ref m)) if m.contains("redirect")),
            "{r:?}"
        );
        let heads = server.join().unwrap();
        assert!(
            heads[0].starts_with("POST /v1/status HTTP/1.1\r\n"),
            "{}",
            heads[0]
        );
    }
}

/// Threat-model item 35: after an enrolment the token is in no file the
/// daemon wrote (relay state, logs, anything under its directory), in no
/// key-store entry, in no event raised or message to the actor, and in no
/// debug output of the service or its status.
#[test]
fn the_enrolment_token_is_stored_and_shown_nowhere() {
    const TOKEN: &str = "enrol-6f1c9e2a7b40d3";
    let rig = Rig::new();
    rig.relay.add_token(TOKEN);
    let d = rig.daemon("host");
    let r = d.svc.answer(
        true,
        ControlMsg::RelayEnroll {
            url: RELAY.into(),
            token: TOKEN.into(),
        },
    );
    assert_eq!(r, ControlMsg::Done, "{r:?}");
    // A heartbeat after the enrolment writes the state again.
    rig.advance(60_000);
    d.svc.wake();
    std::thread::sleep(Duration::from_millis(200));
    fn files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut all = Vec::new();
    files(&rig._tmp.0, &mut all);
    assert!(
        all.iter().any(|p| p.ends_with(super::state::STATE_FILE)),
        "the state was written: {all:?}"
    );
    for p in &all {
        let b = std::fs::read(p).unwrap_or_default();
        assert!(
            !b.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()),
            "{} holds the token",
            p.display()
        );
    }
    assert!(!d.store.any_value_contains(TOKEN.as_bytes()));
    for text in [
        format!("{:?}", d.svc),
        format!("{:?}", crate::msg::RelayPort::status(d.svc.as_ref())),
        format!("{:?}", d.actor.lock().unwrap()),
        format!("{:?}", d.bus.0.lock().unwrap()),
    ] {
        assert!(!text.contains(TOKEN), "{text}");
    }
    d.svc.stop(false);
}
