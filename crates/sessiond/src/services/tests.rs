//! The service agent against the grant crate's in-process fake grant
//! service (`crabitty_grant::testing::FakeGrantService`, 9.7) with a
//! manual clock: `ServiceSet` and the credential's only places, renewal
//! and its backoff, `not_entitled` (9.8), deposits and their access-log
//! record, `GrantNeeds`, the state file's discipline (threat model
//! checklist 28), deny on revoke, push targets, paired-device watches and
//! `K_notify` epochs (10.2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crabitty_crypto::{Identity, KeyId, KeySigner, KeyStore as _, MemoryKeyStore, PublicKey};
use crabitty_grant::testing::{FakeGrantService, LoggedRequest};
use crabitty_grant::{Grant, Service};
use crabitty_pairing::{DeviceEntry, Platform, PushEntry, Role};
use crabitty_relay_client::{
    Clock, Exchange, ExchangeError, HttpRequest, HttpResponse, ManualClock, PushOutcome,
    RelayError, RelayUrl,
};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorCode, Role as AttachRole, ServiceKind, ServiceState,
};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind};

use super::*;
use crate::devices::DaemonKeys;
use crate::msg::{AccessAction, AccessRecord, ExporterSource, Persist, ServicesPort};
use crate::push::{PairedWatch, RelayLink};
use crate::relay::Exchanges;

/// 2026-01-01T00:00:00Z.
const T0: u64 = 1_767_225_600_000;
const DAY: u64 = 86_400_000;

pub(crate) struct TempDir(pub PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "sessiond-services-{tag}-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(p.join("sessiond")).unwrap();
        std::fs::create_dir_all(p.join("device")).unwrap();
        Self(p)
    }
    fn sessiond(&self) -> PathBuf {
        self.0.join("sessiond")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A credential for this run only (9.7: `TESTKEY-` and generated).
fn test_credential() -> String {
    let r: [u8; 12] = crabitty_crypto::random().unwrap();
    format!(
        "TESTKEY-{}",
        r.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

struct Keys(Arc<Identity>);

impl DaemonKeys for Keys {
    fn current(&self, _create: bool) -> Result<Arc<Identity>, String> {
        Ok(Arc::clone(&self.0))
    }
}

/// The fake grant service behind every pinned exchange, with the origins
/// asked for.
struct Grants {
    fake: Arc<FakeGrantService>,
    origins: Mutex<Vec<String>>,
}

struct Pinned(Arc<FakeGrantService>);

impl Exchange for Pinned {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.0.exchange(r)
    }
}

impl Exchanges for Grants {
    fn pinned(&self, origin: &RelayUrl, _timeout: Duration) -> Arc<dyn Exchange> {
        self.origins
            .lock()
            .unwrap()
            .push(origin.origin().to_owned());
        Arc::new(Pinned(Arc::clone(&self.fake)))
    }
}

/// The registry; with a clock, a new epoch records when it began.
#[derive(Default)]
struct Directory(Mutex<Vec<DeviceEntry>>, Mutex<Option<Arc<ManualClock>>>);

impl DeviceDirectory for Directory {
    fn device(&self, id: &KeyId) -> Option<DeviceEntry> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.key_id() == *id)
            .cloned()
    }
    fn devices(&self) -> Vec<DeviceEntry> {
        self.0.lock().unwrap().clone()
    }
    fn registered(&self, id: &KeyId) -> bool {
        self.device(id).is_some()
    }
    fn set_push(&self, id: &KeyId, push: Option<PushEntry>) -> Result<(), String> {
        let mut g = self.0.lock().unwrap();
        let d = g
            .iter_mut()
            .find(|d| d.key_id() == *id)
            .ok_or("no such device")?;
        d.push = push;
        Ok(())
    }
    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String> {
        let mut g = self.0.lock().unwrap();
        let d = g
            .iter_mut()
            .find(|d| d.key_id() == *id)
            .ok_or("no such device")?;
        if epoch <= d.notify_epoch {
            return Err("epochs only move forward".into());
        }
        d.notify_epoch = epoch;
        d.epoch_unacked = true;
        if let Some(c) = self.1.lock().unwrap().as_ref() {
            d.epoch_started_ms = c.wall_ms();
        }
        Ok(())
    }
    fn ack_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<bool, String> {
        let mut g = self.0.lock().unwrap();
        let d = g
            .iter_mut()
            .find(|d| d.key_id() == *id)
            .ok_or("no such device")?;
        if epoch != d.notify_epoch || !d.epoch_unacked {
            return Ok(false);
        }
        d.epoch_unacked = false;
        Ok(true)
    }
}

fn entry(key: PublicKey, epoch: u32, started_ms: u64) -> DeviceEntry {
    DeviceEntry {
        key,
        name: "phone".into(),
        platform: Platform::Android,
        role: Role::ReadOnly,
        added_by: "local".into(),
        added_ms: started_ms,
        expires_ms: None,
        last_seen_ms: None,
        install_id: [3; 16],
        notify_epoch: epoch,
        epoch_started_ms: started_ms,
        epoch_unacked: false,
        push: None,
        next_key: None,
    }
}

#[derive(Default)]
struct Relay {
    presented: Mutex<Vec<String>>,
    watched: Mutex<Vec<Watched>>,
}

/// A paired watch as the fake relay link saw it: device, label,
/// `K_notify`, push.
type Watched = (PublicKey, String, [u8; 32], bool);

impl RelayLink for Relay {
    fn enrolled(&self) -> Option<String> {
        Some("https://relay.example".into())
    }
    fn send_push(
        &self,
        _push_id: &[u8; 16],
        _sealed: &[u8],
        _collapse: Option<&[u8; 16]>,
    ) -> Result<PushOutcome, RelayError> {
        Err(RelayError::NotEnrolled)
    }
    fn present_grant(&self, grant: &str) -> Result<(), RelayError> {
        self.presented.lock().unwrap().push(grant.to_owned());
        Ok(())
    }
    fn watch_paired(
        &self,
        device: &PublicKey,
        label: &str,
        k_notify: &[u8; 32],
        push: bool,
    ) -> Result<PairedWatch, String> {
        self.watched
            .lock()
            .unwrap()
            .push((device.clone(), label.to_owned(), *k_notify, push));
        Ok(PairedWatch {
            handle: [9; 16],
            relay_url: "https://relay.example".into(),
            host_id: "0123456789abcdef".into(),
            deadline_s: 180,
        })
    }
}

#[derive(Default)]
struct Log(Mutex<Vec<AccessRecord>>);

impl Persist for Log {
    fn layout_changed(
        &self,
        _s: crabitty_session_proto::ids::SessionId,
        _doc: &crabitty_session_proto::layout::LayoutDoc,
        _launch: &[crate::msg::LaunchFacts],
    ) {
    }
    fn access(&self, r: AccessRecord) {
        self.0.lock().unwrap().push(r);
    }
}

struct World {
    dir: TempDir,
    store: Arc<MemoryKeyStore>,
    fake: Arc<FakeGrantService>,
    grants: Arc<Grants>,
    clock: Arc<ManualClock>,
    daemon: Arc<Identity>,
    devices: Arc<Directory>,
    relay: Arc<Relay>,
    log: Arc<Log>,
    events: Arc<Mutex<Vec<ServiceEvent>>>,
    svc: Arc<ServicesService>,
}

impl World {
    fn new(tag: &str) -> Self {
        Self::with(tag, |_| {})
    }

    fn with(tag: &str, f: impl FnOnce(&mut ServicesOptions)) -> Self {
        let dir = TempDir::new(tag);
        let store = Arc::new(MemoryKeyStore::default());
        let fake = Arc::new(FakeGrantService::new());
        fake.set_now(Some(T0 / 1000));
        let grants = Arc::new(Grants {
            fake: Arc::clone(&fake),
            origins: Mutex::new(Vec::new()),
        });
        let clock = Arc::new(ManualClock::new(T0));
        let daemon = Arc::new(Identity::generate().unwrap());
        let devices = Arc::new(Directory::default());
        *devices.1.lock().unwrap() = Some(clock.clone());
        let relay = Arc::new(Relay::default());
        let log = Arc::new(Log::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut o = ServicesOptions::new(
            dir.sessiond(),
            Some(store.clone() as Arc<dyn crabitty_crypto::KeyStore>),
            Arc::new(Keys(Arc::clone(&daemon))),
        );
        o.agent = false;
        o.device_key = None;
        o.clock = clock.clone();
        o.exchanges = Some(grants.clone());
        o.devices = Some(devices.clone());
        o.relay = Some(relay.clone());
        o.persist = Some(log.clone());
        let ev = Arc::clone(&events);
        o.events = Some(Arc::new(move |e| ev.lock().unwrap().push(e)));
        f(&mut o);
        let svc = ServicesService::start(o);
        Self {
            dir,
            store,
            fake,
            grants,
            clock,
            daemon,
            devices,
            relay,
            log,
            events,
            svc,
        }
    }

    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
        self.fake.set_now(Some(self.clock.wall_ms() / 1000));
    }

    fn ask(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        self.svc.answer(peer, c)
    }

    fn status(&self, s: ServiceKind) -> ControlMsg {
        self.ask(&local(), ControlMsg::ServiceStatus { service: s })
    }

    fn grant_requests(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|r| matches!(r, LoggedRequest::Grant { .. }))
            .count()
    }

    fn set(&self, s: ServiceKind, url: &str) {
        let r = self.ask(
            &local(),
            ControlMsg::ServiceSet {
                service: s,
                url: url.into(),
            },
        );
        assert_eq!(r, ControlMsg::Done, "{r:?}");
    }
}

fn peer(kind: PeerKind, device: Option<&KeyId>) -> PeerInfo {
    PeerInfo {
        kind,
        admin: true,
        pid: Some(4242),
        uid: Some(1000),
        bridge_addr: None,
        device: device.map(|k| DeviceRef { key_id: k.hex() }),
        role_ceiling: AttachRole::ReadWrite,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: Some(crabitty_session_transport::AccountId::Uid(1000)),
        integrity: None,
    }
}

fn local() -> PeerInfo {
    peer(PeerKind::Local, None)
}

fn state_of(m: &ControlMsg) -> ServiceState {
    match m {
        ControlMsg::ServiceStatusReply { state, .. } => *state,
        other => panic!("{other:?}"),
    }
}

/// Every file below `dir`, read whole.
fn files_under(dir: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

// ------------------------------------------------------------ ServiceSet

/// 9.5: the credential goes to the key store only; the file holds the
/// base URL; the status shows the URL redacted; nothing the daemon
/// answers or writes carries the credential.
#[test]
fn a_set_credential_lives_only_in_the_key_store() {
    let w = World::new("set");
    let c = test_credential();
    w.set(
        ServiceKind::Relay,
        &format!("https://{c}@grants.example/relay"),
    );
    assert_eq!(
        w.store
            .get(&credential_service(), "relay")
            .unwrap()
            .as_deref(),
        Some(c.as_bytes())
    );
    for (p, b) in files_under(&w.dir.0) {
        assert!(!contains(&b, &c), "{} holds the credential", p.display());
    }
    let f = std::fs::read_to_string(w.dir.sessiond().join(SERVICES_FILE)).unwrap();
    assert!(f.contains("https://grants.example/relay"), "{f}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let m = std::fs::metadata(w.dir.sessiond().join(SERVICES_FILE)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
    }
    let st = w.status(ServiceKind::Relay);
    let shown = format!("{st:?}");
    assert!(!shown.contains(&c), "{shown}");
    match &st {
        ControlMsg::ServiceStatusReply { url_redacted, .. } => {
            assert_eq!(
                url_redacted,
                "https://\u{2022}\u{2022}\u{2022}\u{2022}@grants.example/relay"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!format!("{:?}", w.svc).contains(&c));
    // Clearing removes both.
    assert_eq!(
        w.ask(
            &local(),
            ControlMsg::ServiceClear {
                service: ServiceKind::Relay
            }
        ),
        ControlMsg::Done
    );
    assert_eq!(w.store.get(&credential_service(), "relay").unwrap(), None);
    assert_eq!(
        state_of(&w.status(ServiceKind::Relay)),
        ServiceState::Unconfigured
    );
}

/// 6.6: `ServiceSet` never over a network connection (the actor refuses
/// it first; the agent refuses it too), and a malformed URL is refused
/// without echoing it.
#[test]
fn service_set_is_refused_on_network_peers_and_for_bad_urls() {
    let w = World::new("set-refused");
    let c = test_credential();
    for kind in [PeerKind::Tls, PeerKind::Broker] {
        let r = w.ask(
            &peer(kind, Some(&KeyId([1; 16]))),
            ControlMsg::ServiceSet {
                service: ServiceKind::Sync,
                url: format!("https://{c}@sync.example"),
            },
        );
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
    assert_eq!(w.store.get(&credential_service(), "sync").unwrap(), None);
    let bad = format!("ftp://{c}@sync.example");
    let r = w.ask(
        &local(),
        ControlMsg::ServiceSet {
            service: ServiceKind::Sync,
            url: bad,
        },
    );
    assert!(
        matches!(
            &r,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        ),
        "{r:?}"
    );
    assert!(!format!("{r:?}").contains(&c));
    // An SSH peer may set it (9.5).
    let r = w.ask(
        &peer(PeerKind::Ssh, None),
        ControlMsg::ServiceSet {
            service: ServiceKind::Sync,
            url: format!("https://{c}@sync.example"),
        },
    );
    assert_eq!(r, ControlMsg::Done);
}

/// Threat model checklist 28: a planted, linked, loose or damaged
/// `services.json` is refused, never repaired or overwritten.
#[test]
fn a_bad_state_file_is_refused_and_left_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    type Plant = Box<dyn Fn(&std::path::Path)>;
    let cases: Vec<(&str, Plant)> = vec![
        (
            "damaged",
            Box::new(|p: &std::path::Path| {
                std::fs::write(p, b"{\"v\":1,\"urls\":{").unwrap();
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
            }),
        ),
        (
            "repeated",
            Box::new(|p: &std::path::Path| {
                std::fs::write(
                    p,
                    br#"{"v":1,"urls":{"sync":"https://a.example","sync":"https://b.example"}}"#,
                )
                .unwrap();
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
            }),
        ),
        (
            "credential",
            Box::new(|p: &std::path::Path| {
                std::fs::write(p, br#"{"v":1,"urls":{"sync":"https://k@a.example"}}"#).unwrap();
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
            }),
        ),
        (
            "loose",
            Box::new(|p: &std::path::Path| {
                std::fs::write(p, br#"{"v":1,"urls":{}}"#).unwrap();
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
            }),
        ),
        (
            "linked",
            Box::new(|p: &std::path::Path| {
                let target = p.with_file_name("elsewhere.json");
                std::fs::write(&target, br#"{"v":1,"urls":{}}"#).unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
                std::os::unix::fs::symlink(&target, p).unwrap();
            }),
        ),
    ];
    for (tag, plant) in cases {
        let dir = TempDir::new(tag);
        let path = dir.sessiond().join(SERVICES_FILE);
        plant(&path);
        let before = std::fs::symlink_metadata(&path).unwrap();
        let before_bytes = std::fs::read(&path).ok();
        let mut o = ServicesOptions::new(
            dir.sessiond(),
            Some(Arc::new(MemoryKeyStore::default())),
            Arc::new(Keys(Arc::new(Identity::generate().unwrap()))),
        );
        o.agent = false;
        let svc = ServicesService::start(o);
        let r = svc.answer(
            &local(),
            ControlMsg::ServiceSet {
                service: ServiceKind::Sync,
                url: "https://sync.example".into(),
            },
        );
        assert!(
            matches!(
                r,
                ControlMsg::Error {
                    code: ErrorCode::Failed,
                    ..
                }
            ),
            "{tag}: {r:?}"
        );
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            before.file_type().is_symlink(),
            after.file_type().is_symlink(),
            "{tag}"
        );
        assert_eq!(
            before.permissions().mode(),
            after.permissions().mode(),
            "{tag}"
        );
        assert_eq!(before_bytes, std::fs::read(&path).ok(), "{tag}");
    }
}

/// The state file's parser takes untrusted bytes: truncations and byte
/// flips of a valid file never panic, and only well-formed files load.
#[test]
fn the_state_file_parser_survives_mangled_input() {
    let good =
        br#"{"v":1,"urls":{"relay":"https://relay.example/base","tunnel":"http://127.0.0.1:9"}}"#;
    let f = store::ServicesFile::parse(good).unwrap();
    assert_eq!(f.url(Service::Relay), Some("https://relay.example/base"));
    for cut in 0..good.len() {
        assert!(store::ServicesFile::parse(&good[..cut]).is_err());
    }
    for i in 0..good.len() {
        for b in [0u8, b'"', b'{', b'-', b'.', 0xff, b'@'] {
            let mut m = good.to_vec();
            m[i] = b;
            let _ = store::ServicesFile::parse(&m);
        }
    }
    for bad in [
        &br#"{"v":2,"urls":{}}"#[..],
        br#"{"v":1,"urls":{"mail":"https://a.example"}}"#,
        br#"{"v":1,"urls":{},"x":1}"#,
        br#"{"v":1,"v":1,"urls":{}}"#,
        br#"{"v":1,"urls":{"sync":"https://a.example?q"}}"#,
    ] {
        assert!(
            store::ServicesFile::parse(bad).is_err(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

// ------------------------------------------------------------ renewal

/// 9.6: with a credential the agent asks for the daemon's grant (and the
/// device's when it holds one), keeps them in the key store only, renews
/// when less than two days remain, and presents the relay grant to the
/// relay.
#[test]
fn the_agent_requests_keeps_and_renews_grants() {
    let device = Arc::new(Identity::generate().unwrap());
    let dev = Arc::clone(&device);
    let w = World::with("renew", move |o| {
        o.device_key = Some(Arc::new(move || {
            Some(Arc::clone(&dev) as Arc<dyn KeySigner>)
        }));
    });
    let c = test_credential();
    w.fake.require_credential(&c);
    w.fake.set_lifetime_s(7 * 86_400);
    w.set(ServiceKind::Relay, &format!("http://{c}@127.0.0.1:9/relay"));
    assert_eq!(
        state_of(&w.status(ServiceKind::Relay)),
        ServiceState::Renewing
    );
    w.svc.renew_now();
    assert_eq!(w.grant_requests(), 1);
    let me = w.daemon.key_id();
    let stored = w
        .store
        .get(&grant_service(), &grant_name(Service::Relay, &me))
        .unwrap()
        .unwrap();
    let g = Grant::parse(std::str::from_utf8(&stored).unwrap()).unwrap();
    assert_eq!((g.svc, g.sub), (Service::Relay, me));
    assert!(w.fake.verifies(g.raw()));
    // The device subject too, with its own install id file.
    assert!(
        w.store
            .get(
                &grant_service(),
                &grant_name(Service::Relay, &device.key_id())
            )
            .unwrap()
            .is_some()
    );
    match &w.fake.log()[0] {
        LoggedRequest::Grant {
            bearer, subjects, ..
        } => {
            assert!(*bearer);
            assert_eq!(subjects.len(), 2);
            assert_eq!(subjects[0].class, "daemon");
            assert_eq!(subjects[1].class, "device");
            assert_ne!(subjects[0].install_id, subjects[1].install_id);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(*w.relay.presented.lock().unwrap(), vec![g.raw().to_owned()]);
    match w.status(ServiceKind::Relay) {
        ControlMsg::ServiceStatusReply {
            state,
            grant_exp_ms,
            reason,
            ..
        } => {
            assert_eq!(state, ServiceState::Ready);
            assert_eq!(grant_exp_ms, Some(g.exp_s * 1000));
            assert_eq!(reason, None);
        }
        other => panic!("{other:?}"),
    }
    // Only to the origin of the URL it was set with.
    assert_eq!(
        *w.grants.origins.lock().unwrap(),
        vec!["http://127.0.0.1:9".to_owned()]
    );
    // Not due: nothing asked.
    w.advance(4 * DAY);
    w.svc.renew_now();
    assert_eq!(w.grant_requests(), 1);
    // Less than two days left: renewed.
    w.advance(DAY + 1000);
    w.svc.renew_now();
    assert_eq!(w.grant_requests(), 2);
    match w.status(ServiceKind::Relay) {
        ControlMsg::ServiceStatusReply { grant_exp_ms, .. } => {
            assert!(grant_exp_ms.unwrap() > g.exp_s * 1000);
        }
        other => panic!("{other:?}"),
    }
    // The credential is in no file, and no grant either.
    for (p, b) in files_under(&w.dir.0) {
        assert!(!contains(&b, &c), "{}", p.display());
        assert!(!contains(&b, g.raw()), "{}", p.display());
    }
}

/// The renewal thread: a `ServiceSet` wakes it and it asks at once;
/// `stop` ends it.
#[test]
fn the_renewal_thread_asks_after_a_service_set() {
    let w = World::with("thread", |o| o.agent = true);
    let c = test_credential();
    w.fake.require_credential(&c);
    w.set(ServiceKind::Sync, &format!("http://{c}@127.0.0.1:9/sync"));
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while w.grant_requests() == 0 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(w.grant_requests(), 1);
    w.svc.stop();
    assert_eq!(state_of(&w.status(ServiceKind::Sync)), ServiceState::Ready);
}

/// 9.1: a credential is sent only to the URL it was set with; a URL that
/// only the configuration names gets no bearer (and so no request).
#[test]
fn a_configured_url_alone_never_receives_the_credential() {
    let w = World::with("config-only", |o| {
        o.config.sync = "http://127.0.0.1:9/sync".into();
    });
    let c = test_credential();
    w.store
        .put(&credential_service(), "sync", c.as_bytes())
        .unwrap();
    w.svc.renew_now();
    assert_eq!(w.grant_requests(), 0);
    assert_eq!(
        state_of(&w.status(ServiceKind::Sync)),
        ServiceState::NoGrant
    );
}

/// 9.6: a failed request backs off; the status says why.
#[test]
fn a_failed_request_backs_off() {
    let w = World::new("backoff");
    let c = test_credential();
    w.fake.require_credential(&c);
    w.set(ServiceKind::Sync, &format!("http://{c}@127.0.0.1:9/sync"));
    w.fake.fail_next(503, "unavailable");
    let asked = || w.grants.origins.lock().unwrap().len();
    w.svc.renew_now();
    assert_eq!(asked(), 1);
    match w.status(ServiceKind::Sync) {
        ControlMsg::ServiceStatusReply { state, reason, .. } => {
            assert_eq!(state, ServiceState::Failed);
            let r = reason.unwrap();
            assert!(r.contains("503"), "{r}");
            assert!(!r.contains(&c));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        w.events.lock().unwrap().as_slice(),
        [ServiceEvent::GrantFailed {
            service: Service::Sync,
            ..
        }]
    ));
    w.svc.renew_now();
    assert_eq!(asked(), 1, "inside the backoff");
    w.clock.advance(BACKOFF_MIN_MS);
    w.svc.renew_now();
    assert_eq!(asked(), 2);
    assert_eq!(w.grant_requests(), 1);
    assert_eq!(state_of(&w.status(ServiceKind::Sync)), ServiceState::Ready);
}

/// 9.8: `not_entitled` for this daemon's subject: the state is `Ending`,
/// the event fires once, the reason is shown sanitised, and nothing of
/// the grant's limits or the reason's numbers is interpreted.
#[test]
fn not_entitled_ends_the_service_once() {
    let w = World::new("ending");
    let c = test_credential();
    w.fake.require_credential(&c);
    let mut lim = BTreeMap::new();
    lim.insert("example.limit".to_owned(), 987_654_321);
    w.fake.set_limits(lim);
    w.set(
        ServiceKind::Tunnel,
        &format!("http://{c}@127.0.0.1:9/tunnel"),
    );
    w.svc.renew_now();
    let first = w.svc.tunnel_grant().unwrap();
    assert_eq!(first.sub, w.daemon.key_id());
    w.advance(6 * DAY);
    w.fake.refuse(
        w.daemon.key_id(),
        "not_entitled",
        "no active entitlement\u{1b}[31m",
    );
    w.svc.renew_now();
    w.clock.advance(BACKOFF_MAX_MS);
    w.svc.renew_now();
    let st = w.status(ServiceKind::Tunnel);
    match &st {
        ControlMsg::ServiceStatusReply {
            state,
            reason,
            grant_exp_ms,
            ..
        } => {
            assert_eq!(*state, ServiceState::Ending);
            let r = reason.as_deref().unwrap();
            assert!(r.contains("not_entitled") && !r.contains('\u{1b}'), "{r}");
            assert_eq!(*grant_exp_ms, Some(first.exp_s * 1000));
        }
        other => panic!("{other:?}"),
    }
    let endings: Vec<_> = w
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, ServiceEvent::Ending { .. }))
        .cloned()
        .collect();
    assert_eq!(
        endings,
        vec![ServiceEvent::Ending {
            service: Service::Tunnel,
            ends_ms: first.exp_s * 1000
        }]
    );
    // An unexpired grant keeps working (9.8).
    assert!(w.svc.tunnel_grant().is_some());
    // No limit value reaches an answer or a file of the client.
    assert!(!format!("{st:?}").contains("987654321"));
    for (p, b) in files_under(&w.dir.0) {
        assert!(!contains(&b, "987654321"), "{}", p.display());
    }
}

// ------------------------------------------------------------ deposits

fn mint(w: &World, svc: Service, sub: KeyId, exp_ms: u64) -> String {
    w.fake.key().sign(&crabitty_grant::testing::Claims {
        svc,
        sub,
        acct: [0; 16],
        iat: w.clock.wall_ms() / 1000,
        exp: exp_ms / 1000,
        lim: BTreeMap::new(),
    })
}

/// 6.4: a deposit is checked (service, subject, expiry), kept in the key
/// store, logged as `GrantDeposit` without the grant, offered to the relay
/// for a relay grant, and the tunnel grant reaches the broker link.
#[test]
fn deposits_are_checked_kept_and_logged() {
    let w = World::new("deposit");
    let me = w.daemon.key_id();
    let exp = T0 + 3 * DAY;
    let good = mint(&w, Service::Tunnel, me, exp);
    let refused = [
        (ServiceKind::Relay, good.clone(), "another service"),
        (
            ServiceKind::Tunnel,
            mint(&w, Service::Tunnel, KeyId([7; 16]), exp),
            "another subject",
        ),
        (ServiceKind::Tunnel, "not.a-grant".into(), "not a grant"),
    ];
    for (s, g, why) in refused {
        let r = w.ask(
            &local(),
            ControlMsg::GrantDeposit {
                service: s,
                grant: g.clone(),
            },
        );
        assert!(
            matches!(
                &r,
                ControlMsg::Error {
                    code: ErrorCode::Invalid,
                    ..
                }
            ),
            "{why}: {r:?}"
        );
        assert!(!format!("{r:?}").contains(&g), "{why}");
    }
    assert!(w.svc.tunnel_grant().is_none());
    let tls = peer(PeerKind::Tls, Some(&KeyId([5; 16])));
    assert_eq!(
        w.ask(
            &tls,
            ControlMsg::GrantDeposit {
                service: ServiceKind::Tunnel,
                grant: good.clone()
            }
        ),
        ControlMsg::Done
    );
    assert_eq!(w.svc.tunnel_grant().unwrap().raw(), good);
    let recs = w.log.0.lock().unwrap().clone();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].action, AccessAction::GrantDeposit);
    assert_eq!(recs[0].transport, PeerKind::Tls);
    assert!(!format!("{:?}", recs[0]).contains(&good));
    // A relay grant goes to the relay at once.
    let rg = mint(&w, Service::Relay, me, exp);
    assert_eq!(
        w.ask(
            &local(),
            ControlMsg::GrantDeposit {
                service: ServiceKind::Relay,
                grant: rg.clone()
            }
        ),
        ControlMsg::Done
    );
    assert_eq!(*w.relay.presented.lock().unwrap(), vec![rg.clone()]);
    assert!(w.svc.present_relay_grant());
    // Without a credential the status says how it renews (9.6).
    w.ask(
        &local(),
        ControlMsg::ServiceSet {
            service: ServiceKind::Tunnel,
            url: "https://tunnel.example".into(),
        },
    );
    match w.status(ServiceKind::Tunnel) {
        ControlMsg::ServiceStatusReply {
            state,
            reason,
            grant_exp_ms,
            ..
        } => {
            assert_eq!(state, ServiceState::Ready);
            assert_eq!(grant_exp_ms, Some(exp / 1000 * 1000));
            assert!(reason.unwrap().contains("connecting from a device"));
        }
        other => panic!("{other:?}"),
    }
    // Expired: refused; the tunnel grant is withdrawn once it expires.
    w.advance(4 * DAY);
    assert!(w.svc.tunnel_grant().is_none());
    let late = mint(&w, Service::Tunnel, me, w.clock.wall_ms() - 1000);
    let r = w.ask(
        &local(),
        ControlMsg::GrantDeposit {
            service: ServiceKind::Tunnel,
            grant: late,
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

/// 9.6: `GrantNeeds` names the daemon key, the install id (created 0600
/// at first need) and the services it lacks a grant for.
#[test]
fn grant_needs_names_what_is_missing() {
    let w = World::with("needs", |o| {
        o.config.relay = "https://relay.example".into();
        o.config.tunnel = "https://tunnel.example".into();
    });
    let r = w.ask(&local(), ControlMsg::GrantNeeds);
    let ControlMsg::GrantNeedsReply {
        install_id,
        daemon_key,
        wanted,
        ..
    } = r
    else {
        panic!("{r:?}");
    };
    assert_eq!(daemon_key, w.daemon.public().sec1().to_vec());
    assert_eq!(wanted, vec![ServiceKind::Relay, ServiceKind::Tunnel]);
    let on_disk = std::fs::read_to_string(w.dir.sessiond().join("install-id")).unwrap();
    assert_eq!(
        on_disk.trim(),
        crabitty_relay_client::encoding::hex_encode(&install_id)
    );
    let g = mint(&w, Service::Tunnel, w.daemon.key_id(), T0 + 6 * DAY);
    w.ask(
        &local(),
        ControlMsg::GrantDeposit {
            service: ServiceKind::Tunnel,
            grant: g,
        },
    );
    match w.ask(&local(), ControlMsg::GrantNeeds) {
        ControlMsg::GrantNeedsReply { wanted, .. } => assert_eq!(wanted, vec![ServiceKind::Relay]),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------ revocation

/// 4.4: a revoked device's subject reaches every service's deny list;
/// a device still registered (a lowered role) does not.
#[test]
fn a_revoked_device_is_denied() {
    let w = World::new("deny");
    let c = test_credential();
    w.fake.require_credential(&c);
    w.set(ServiceKind::Relay, &format!("http://{c}@127.0.0.1:9/relay"));
    let kept = Identity::generate().unwrap();
    w.devices
        .0
        .lock()
        .unwrap()
        .push(entry(kept.public(), 1, T0));
    w.svc.on_revoke(kept.key_id());
    let gone = KeyId([0x42; 16]);
    w.svc.on_revoke(gone);
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while w.fake.denied().is_empty() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(w.fake.denied().into_iter().collect::<Vec<_>>(), vec![gone]);
}

// ------------------------------------------------------------ push targets, watches, epochs

/// 10.3: a paired device's push target is stored with its registry entry
/// (the actor has checked the relay); a credential in the URL is refused.
#[test]
fn push_targets_are_stored_for_the_device_itself() {
    let w = World::new("target");
    let dev = Identity::generate().unwrap();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 1, T0));
    let me = peer(PeerKind::Tls, Some(&dev.key_id()));
    let r = w.ask(
        &me,
        ControlMsg::PushTarget {
            push_id: [6; 16],
            relay_url: "https://relay.example/".into(),
            enabled: true,
        },
    );
    assert_eq!(r, ControlMsg::Done);
    assert_eq!(
        w.devices.device(&dev.key_id()).unwrap().push,
        Some(PushEntry {
            push_id: [6; 16],
            relay_url: "https://relay.example/".into(),
            enabled: true
        })
    );
    let r = w.ask(
        &me,
        ControlMsg::PushTarget {
            push_id: [6; 16],
            relay_url: "https://k@relay.example".into(),
            enabled: true,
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
    let r = w.ask(
        &local(),
        ControlMsg::PushTarget {
            push_id: [6; 16],
            relay_url: "https://relay.example".into(),
            enabled: true,
        },
    );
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

/// 10.2: `WatchPaired` seals with the device's own `K_notify` of its
/// current epoch (no key travels) and answers that epoch.
#[test]
fn a_paired_watch_uses_the_devices_notify_key() {
    let w = World::new("watch");
    let dev = Identity::generate().unwrap();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 2, T0));
    let k = [0x5a; 32];
    w.store
        .put(
            &crate::relay::watch_key_service(),
            &format!("pair-{}-2", dev.key_id().hex()),
            &k,
        )
        .unwrap();
    let r = w.ask(
        &peer(PeerKind::Broker, Some(&dev.key_id())),
        ControlMsg::WatchPaired { push: true },
    );
    assert_eq!(
        r,
        ControlMsg::WatchPairedGranted {
            handle: [9; 16],
            relay_url: "https://relay.example".into(),
            host_id: "0123456789abcdef".into(),
            deadline_s: 180,
            epoch: 2,
        }
    );
    let watched = w.relay.watched.lock().unwrap().clone();
    // 10.4: the push flag reaches the relay link.
    assert_eq!(watched, vec![(dev.public(), "phone".to_owned(), k, true)]);
    // Paired over SSH: no exporter key.
    let ssh = Identity::generate().unwrap();
    w.devices.0.lock().unwrap().push(entry(ssh.public(), 0, T0));
    let r = w.ask(
        &peer(PeerKind::Ssh, Some(&ssh.key_id())),
        ControlMsg::WatchPaired { push: false },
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

/// A connection's exporter: the context, then the connection's tag (two
/// connections give two keys for the same epoch, as TLS does).
struct Exporter(u8);

impl ExporterSource for Exporter {
    fn exporter(&self, label: &str, context: Option<&[u8]>) -> Option<[u8; 32]> {
        assert_eq!(label, "notify v1");
        let mut k = [self.0; 32];
        k[..4].copy_from_slice(context.unwrap());
        Some(k)
    }
}

/// A connection (its exporter, alive while the connection is).
fn conn(tag: u8) -> Arc<dyn ExporterSource> {
    Arc::new(Exporter(tag))
}

/// What `conn(tag)` derives for `epoch`.
fn key_of(tag: u8, epoch: u32) -> Vec<u8> {
    let mut k = [tag; 32];
    k[..4].copy_from_slice(&epoch.to_be_bytes());
    k.to_vec()
}

/// 10.2: on the first attach more than 30 days after the epoch began, the
/// next epoch's key comes from this connection's exporter (context: the
/// epoch, u32 big-endian), the current and previous keys stay, the one
/// before goes, and `NotifyEpoch` is announced.
#[test]
fn a_new_notify_epoch_on_the_first_attach_after_thirty_days() {
    let w = World::new("epoch");
    let dev = Identity::generate().unwrap();
    let id = dev.key_id();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 2, T0));
    let svc_name = crate::relay::watch_key_service();
    let name = |e: u32| format!("pair-{}-{e}", id.hex());
    for e in [1, 2] {
        w.store.put(&svc_name, &name(e), &[e as u8; 32]).unwrap();
    }
    let p = peer(PeerKind::Tls, Some(&id));
    assert_eq!(w.svc.notify_epoch_on_attach(&p, &conn(0), false), None);
    w.clock.advance(30 * DAY + 1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&local(), &conn(0), false),
        None,
        "local peers have no exporter"
    );
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &conn(0), false),
        Some(ControlMsg::NotifyEpoch { epoch: 3 })
    );
    assert_eq!(
        w.store.get(&svc_name, &name(3)).unwrap().unwrap(),
        key_of(0, 3)
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_some());
    assert!(w.store.get(&svc_name, &name(1)).unwrap().is_none());
    let e = w.devices.device(&id).unwrap();
    assert_eq!(
        (e.notify_epoch, e.epoch_unacked, e.sealing_epoch()),
        (3, true, 2)
    );
}

/// The epoch a `WatchPairedGranted` names and the key the relay link was
/// given for it.
fn watch_epoch(w: &World, p: &PeerInfo) -> (u32, [u8; 32]) {
    let r = w.ask(p, ControlMsg::WatchPaired { push: true });
    let ControlMsg::WatchPairedGranted { epoch, .. } = r else {
        panic!("{r:?}");
    };
    let k = w.relay.watched.lock().unwrap().last().unwrap().2;
    (epoch, k)
}

/// Supporter-services 10.2 as amended in Phase 7, a device that
/// acknowledges (`EPOCH_ACK`): until it does, the watch is sealed with
/// the previous epoch; the announcement is repeated on its next connection
/// (not while another open connection carries one), its key derived anew
/// from that connection; an acknowledgement counts only on the connection
/// whose key is held; after it, the new epoch seals and nothing is
/// announced again.
#[test]
fn an_unacknowledged_epoch_is_announced_again_until_the_device_acknowledges_it() {
    let w = World::new("epoch-ack");
    let dev = Identity::generate().unwrap();
    let id = dev.key_id();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 2, T0));
    let svc_name = crate::relay::watch_key_service();
    let name = |e: u32| format!("pair-{}-{e}", id.hex());
    for e in [1, 2] {
        w.store.put(&svc_name, &name(e), &[e as u8; 32]).unwrap();
    }
    let p = peer(PeerKind::Broker, Some(&id));
    w.clock.advance(30 * DAY + 1);
    let a = conn(1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &a, true),
        Some(ControlMsg::NotifyEpoch { epoch: 3 })
    );
    // Not acknowledged: the watch stays on epoch 2's key.
    assert_eq!(watch_epoch(&w, &p), (2, [2; 32]));
    // Another connection while `a` is open: no second announcement.
    let b = conn(2);
    assert_eq!(w.svc.notify_epoch_on_attach(&p, &b, true), None);
    // `a` closed without the device taking it up: `b`'s turn.
    drop(a);
    let c = conn(3);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &c, true),
        Some(ControlMsg::NotifyEpoch { epoch: 3 })
    );
    assert_eq!(
        w.store.get(&svc_name, &name(3)).unwrap().unwrap(),
        key_of(3, 3)
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_some(), "kept");
    let e = w.devices.device(&id).unwrap();
    assert_eq!((e.notify_epoch, e.epoch_unacked), (3, true));
    // An acknowledgement from a connection whose key is not the one held,
    // for another epoch, or from a local peer: ignored.
    assert!(!w.svc.notify_epoch_ack(&p, 3, &Exporter(1)));
    assert!(!w.svc.notify_epoch_ack(&p, 2, &Exporter(3)));
    assert!(!w.svc.notify_epoch_ack(&local(), 3, &Exporter(3)));
    assert!(w.devices.device(&id).unwrap().epoch_unacked);
    // The connection that carried the held key.
    assert!(w.svc.notify_epoch_ack(&p, 3, &Exporter(3)));
    let e = w.devices.device(&id).unwrap();
    assert_eq!((e.epoch_unacked, e.sealing_epoch()), (false, 3));
    let mut k3 = [3u8; 32];
    k3[..4].copy_from_slice(&3u32.to_be_bytes());
    assert_eq!(watch_epoch(&w, &p), (3, k3));
    drop(c);
    assert_eq!(w.svc.notify_epoch_on_attach(&p, &conn(4), true), None);
    // The following rollover: epoch 2's key goes, 3 stays, 4 is new and
    // unacknowledged (3 seals until the device acknowledges 4).
    w.clock.advance(30 * DAY + 1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &conn(5), true),
        Some(ControlMsg::NotifyEpoch { epoch: 4 })
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_none());
    assert!(w.store.get(&svc_name, &name(3)).unwrap().is_some());
    assert_eq!(w.devices.device(&id).unwrap().sealing_epoch(), 3);
}

/// Supporter-services 10.2 as amended: a client without `EPOCH_ACK` (a
/// Phase 6 desktop's dialler) gets the one announcement it always got,
/// never a repeat (it would close on an epoch not above its own); the
/// watch stays readable for it (it keeps the previous epoch too), and the
/// following rollover still moves on and deletes the key before.
#[test]
fn a_client_that_never_acknowledges_gets_one_announcement_per_rollover() {
    let w = World::new("epoch-old");
    let dev = Identity::generate().unwrap();
    let id = dev.key_id();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 2, T0));
    let svc_name = crate::relay::watch_key_service();
    let name = |e: u32| format!("pair-{}-{e}", id.hex());
    for e in [1, 2] {
        w.store.put(&svc_name, &name(e), &[e as u8; 32]).unwrap();
    }
    let p = peer(PeerKind::Tls, Some(&id));
    w.clock.advance(30 * DAY + 1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &conn(1), false),
        Some(ControlMsg::NotifyEpoch { epoch: 3 })
    );
    for t in 2..5 {
        assert_eq!(w.svc.notify_epoch_on_attach(&p, &conn(t), false), None);
    }
    // Sealed with epoch 2, which that client keeps besides 3.
    assert_eq!(watch_epoch(&w, &p), (2, [2; 32]));
    w.clock.advance(30 * DAY + 1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &conn(6), false),
        Some(ControlMsg::NotifyEpoch { epoch: 4 })
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_none());
    // Epoch 3 (held by the client: it took the first announcement) seals.
    let mut k3 = [1u8; 32];
    k3[..4].copy_from_slice(&3u32.to_be_bytes());
    assert_eq!(watch_epoch(&w, &p), (3, k3));
}

/// Broken, this shows a device that acknowledges, missed epoch 3 and comes
/// back after the rollover is due again being moved on to epoch 4: the
/// daemon would then seal with epoch 3, which that device never held, so
/// its pushes and notices could not be opened. As built, the due rollover
/// repeats epoch 3 (its key derived anew from this connection) and the
/// sealing epoch stays 2; once the device acknowledges 3, the next
/// connection makes the rollover to 4 and 3 seals. Both clocks are the
/// same manual one (the registry's and the rollover's).
#[test]
fn a_due_rollover_repeats_an_unacknowledged_epoch_and_advances_after_the_acknowledgement() {
    let w = World::new("epoch-hold");
    let dev = Identity::generate().unwrap();
    let id = dev.key_id();
    w.devices.0.lock().unwrap().push(entry(dev.public(), 2, T0));
    let svc_name = crate::relay::watch_key_service();
    let name = |e: u32| format!("pair-{}-{e}", id.hex());
    for e in [1, 2] {
        w.store.put(&svc_name, &name(e), &[e as u8; 32]).unwrap();
    }
    let p = peer(PeerKind::Tls, Some(&id));
    w.clock.advance(30 * DAY + 1);
    // Epoch 3 is announced on a connection the device closes unread.
    let a = conn(1);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &a, true),
        Some(ControlMsg::NotifyEpoch { epoch: 3 })
    );
    drop(a);
    // The device stays away until epoch 3 is due to roll over too.
    w.clock.advance(30 * DAY + 1);
    let b = conn(2);
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &b, true),
        Some(ControlMsg::NotifyEpoch { epoch: 3 }),
        "the current epoch again, not epoch 4"
    );
    let e = w.devices.device(&id).unwrap();
    assert_eq!(
        (e.notify_epoch, e.epoch_unacked, e.sealing_epoch()),
        (3, true, 2)
    );
    assert_eq!(
        w.store.get(&svc_name, &name(3)).unwrap().unwrap(),
        key_of(2, 3)
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_some(), "kept");
    assert_eq!(watch_epoch(&w, &p), (2, [2; 32]));
    // Another connection while `b` is open: nothing, and no rollover.
    assert_eq!(w.svc.notify_epoch_on_attach(&p, &conn(3), true), None);
    assert_eq!(w.devices.device(&id).unwrap().notify_epoch, 3);
    // The device acknowledges 3 on `b`: 3 seals.
    assert!(w.svc.notify_epoch_ack(&p, 3, &Exporter(2)));
    assert_eq!(w.devices.device(&id).unwrap().sealing_epoch(), 3);
    drop(b);
    // Still due: the next connection makes the rollover to 4; 3 seals
    // until 4 is acknowledged, and 2's key goes.
    assert_eq!(
        w.svc.notify_epoch_on_attach(&p, &conn(4), true),
        Some(ControlMsg::NotifyEpoch { epoch: 4 })
    );
    let e = w.devices.device(&id).unwrap();
    assert_eq!(
        (e.notify_epoch, e.epoch_unacked, e.sealing_epoch()),
        (4, true, 3)
    );
    assert!(w.store.get(&svc_name, &name(2)).unwrap().is_none());
    assert!(w.store.get(&svc_name, &name(3)).unwrap().is_some());
}

/// 11.4 (J3): the sync agent's grant is the device subject's; a renewal
/// after a sync `401` reports that subject's `not_entitled` as such while
/// the daemon's own subject keeps its grant.
#[test]
fn the_sync_grant_is_the_device_subjects_and_its_refusal_is_reported() {
    use crate::sync::Renewal;
    let device = Arc::new(Identity::generate().unwrap());
    let dev = Arc::clone(&device);
    let w = World::with("sync-grant", move |o| {
        o.device_key = Some(Arc::new(move || {
            Some(Arc::clone(&dev) as Arc<dyn KeySigner>)
        }));
    });
    let c = test_credential();
    w.fake.require_credential(&c);
    assert!(w.svc.sync_grant().is_none());
    assert!(matches!(w.svc.renew_sync_grant(), Renewal::Unavailable(_)));
    w.set(ServiceKind::Sync, &format!("http://{c}@127.0.0.1:9/sync"));
    match w.svc.renew_sync_grant() {
        Renewal::Renewed(g) => assert_eq!((g.svc, g.sub), (Service::Sync, device.key_id())),
        other => panic!("{other:?}"),
    }
    assert_eq!(w.svc.sync_grant().unwrap().sub, device.key_id());
    w.fake
        .refuse(device.key_id(), "not_entitled", "no sync for this device");
    match w.svc.renew_sync_grant() {
        // The code with our own text; the service's words are not passed
        // on (threat model item 16).
        Renewal::NotEntitled(r) => {
            assert!(r.contains("not_entitled"), "{r}");
            assert!(!r.contains("no sync for this device"), "{r}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        state_of(&w.status(ServiceKind::Sync)),
        ServiceState::Ready,
        "the daemon's subject is still served"
    );
    // A daemon without a device identity has no sync grant to give.
    let w2 = World::new("sync-grant-none");
    assert!(matches!(w2.svc.renew_sync_grant(), Renewal::Unavailable(_)));
}
