//! The grant agent and service URLs (supporter-services spec 9.5,
//! 9.6): credentials in the key store, renewal, deposits, `GrantNeeds`,
//! `ServiceSet` only from local and SSH peers, credential wiping and
//! redaction, paired-device watches (`WatchPaired`, 10.2), push targets
//! (`PushTarget`, 10.3) and `K_notify` epochs. It implements
//! `crate::msg::ServicesPort`.
//!
//! Owner: WP-SERVICES (wave 3).
//!
//! # Shape
//! [`ServicesService::start`] never touches the key store or the network
//! on the calling thread. Requests ([`ServicesPort::answer`]) run on the
//! actor's request workers; the renewal thread ([`ServicesOptions::agent`])
//! requests grants for this daemon's subject (and for the desktop's
//! device subject, when this daemon holds one, 13.2) from every service it
//! holds a credential for, when less than two days remain (9.6), with
//! backoff on failure.
//!
//! # What never leaves this module
//! The credential: it is read from the key store into wiped buffers, sent
//! only as the bearer of `POST /v1/grant` and `/v1/deny` to the origin of
//! the URL it was set with (the exchange is pinned to it, 9.6), and never
//! appears in an answer, a log line, an event or `Debug` output. Grants
//! go to the key store only; their `lim` and `acct` are never read (9.2).
//! A refusal reaches clients only as its code with a fixed text of this
//! module ([`refusal_text`]); the service's own free-text reason is never
//! passed on (it could carry supporter, price or purchase wording into a
//! client that a phone build shares, threat model item 16). Local
//! failures are kept sanitised (at most 256 bytes) for the desktop's
//! services page (`ServiceStatusReply.reason`).

pub mod store;

#[cfg(all(test, unix))]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{Identity, KeyId, KeySigner, KeyStore};
use crabitty_grant::{Grant, GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use crabitty_pairing::{DeviceEntry, PushEntry};
use crabitty_relay_client::{Clock, RelayUrl};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, Platform, ServiceKind, ServiceState,
};
use crabitty_session_proto::text;
use crabitty_session_transport::{PeerInfo, PeerKind};

use crate::devices::DaemonKeys;
use crate::msg::{AccessAction, AccessRecord, ExporterSource, Persist, ServicesPort};
use crate::push::RelayLink;
use crate::relay::Exchanges;

pub use store::{SERVICES_FILE, credential_service, grant_name, grant_service};

/// Renewal starts when less than this remains (9.6).
pub const RENEW_BEFORE_MS: u64 = 2 * 86_400_000;
/// The first retry after a failed grant request (9.6: backoff).
pub const BACKOFF_MIN_MS: u64 = 60_000;
/// The longest wait between retries.
pub const BACKOFF_MAX_MS: u64 = 3_600_000;
/// A grant service exchange's deadline.
pub const GRANT_TIMEOUT: Duration = Duration::from_secs(20);
/// A new `K_notify` epoch on the first attach this long after the current
/// one began (10.2).
pub const EPOCH_MS: u64 = 30 * 86_400_000;
/// A refusal's reason as kept (9.3).
pub const MAX_REASON: usize = 256;

/// The device registry as the service agent and the push channel read and
/// change it (`crate::devices::DeviceService` is the only writer of
/// `devices.json`, 27.4).
pub trait DeviceDirectory: Send + Sync {
    /// A registered device's entry.
    fn device(&self, id: &KeyId) -> Option<DeviceEntry>;
    /// Every registered device.
    fn devices(&self) -> Vec<DeviceEntry>;
    /// Whether `id` is registered and unexpired.
    fn registered(&self, id: &KeyId) -> bool;
    /// Records a device's push target (`None` removes it).
    ///
    /// # Errors
    /// No such device, a URL the file refuses, or the file.
    fn set_push(&self, id: &KeyId, push: Option<PushEntry>) -> Result<(), String>;
    /// Records a device's new `K_notify` epoch (only forward; it starts
    /// unacknowledged).
    ///
    /// # Errors
    /// No such device, an epoch not above the current one, or the file.
    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String>;
    /// Records that the device acknowledged its current epoch
    /// (`NotifyEpochAck`, already checked against the connection's
    /// exporter); `Ok(false)` when nothing changed.
    ///
    /// # Errors
    /// No such device, or the file.
    fn ack_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<bool, String> {
        let _ = (id, epoch);
        Ok(false)
    }
}

impl DeviceDirectory for crate::devices::DeviceService {
    fn device(&self, id: &KeyId) -> Option<DeviceEntry> {
        if !self.is_registered(id) {
            return None;
        }
        self.registry().lookup(id).cloned()
    }

    fn devices(&self) -> Vec<DeviceEntry> {
        self.registry()
            .devices
            .into_iter()
            .filter(|d| self.is_registered(&d.key_id()))
            .collect()
    }

    fn registered(&self, id: &KeyId) -> bool {
        self.is_registered(id)
    }

    fn set_push(&self, id: &KeyId, push: Option<PushEntry>) -> Result<(), String> {
        Self::set_push(self, id, push)
    }

    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String> {
        Self::set_notify_epoch(self, id, epoch)
    }

    fn ack_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<bool, String> {
        Self::ack_notify_epoch(self, id, epoch)
    }
}

/// What the service agent tells the daemon's event bus (15: the event
/// types `service.ending` and `service.grant_failed`; the integration owner
/// maps them onto events once `crabitty_notify::EventKind` has them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceEvent {
    /// The service refused this daemon's subject (`not_entitled`, 9.8):
    /// what it holds ends at `ends_ms` (0: it holds nothing).
    Ending {
        /// The service.
        service: Service,
        /// When the current grant expires (Unix ms).
        ends_ms: u64,
    },
    /// A grant request failed (the first failure of a run).
    GrantFailed {
        /// The service.
        service: Service,
        /// The reason, sanitised (at most 256 bytes).
        reason: String,
    },
}

/// The base URLs the configuration names (`[relay] url`, `[services] sync`
/// and `tunnel`, 19) and the plain-address opt-ins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfiguredUrls {
    /// `[relay] url`.
    pub relay: String,
    /// `[services] sync`.
    pub sync: String,
    /// `[services] tunnel`.
    pub tunnel: String,
    /// `relay.allow_http_private`.
    pub relay_allow_http_private: bool,
    /// `broker.allow_plain_private` (8.7).
    pub broker_allow_plain_private: bool,
}

impl ConfiguredUrls {
    /// The configuration's part.
    #[must_use]
    pub fn of(c: &crabitty_config::Config) -> Self {
        Self {
            relay: c.relay.url.clone(),
            sync: c.services.sync.clone(),
            tunnel: c.services.tunnel.clone(),
            relay_allow_http_private: c.relay.allow_http_private,
            broker_allow_plain_private: c.broker.allow_plain_private,
        }
    }

    fn url(&self, s: Service) -> &str {
        match s {
            Service::Relay => &self.relay,
            Service::Sync => &self.sync,
            Service::Tunnel => &self.tunnel,
        }
    }

    fn allow_plain(&self, s: Service) -> bool {
        match s {
            Service::Relay => self.relay_allow_http_private,
            Service::Tunnel => self.broker_allow_plain_private,
            Service::Sync => false,
        }
    }
}

/// Loads the device identity this daemon holds for its device (13.2), if
/// one exists; `None` when there is none (the agent then asks for no
/// device grant; it never creates the identity, DEVICES does).
pub type DeviceKeyFn = Arc<dyn Fn() -> Option<Arc<dyn KeySigner>> + Send + Sync>;

/// What the service agent needs.
#[derive(Clone)]
pub struct ServicesOptions {
    /// `<state>/sessiond` (`services.json`, `install-id`).
    pub sessiond_dir: PathBuf,
    /// `<state>/device` (the device's `install-id`, 17); `None`: no device
    /// grant is asked for.
    pub device_dir: Option<PathBuf>,
    /// The key store (credentials, grants, `K_notify`).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The daemon identity (the relay's loader, 13.4).
    pub daemon_keys: Arc<dyn DaemonKeys>,
    /// The device identity this daemon holds (`None`: no device grants).
    pub device_key: Option<DeviceKeyFn>,
    /// The device registry.
    pub devices: Option<Arc<dyn DeviceDirectory>>,
    /// The relay this daemon is enrolled with.
    pub relay: Option<Arc<dyn RelayLink>>,
    /// Exchanges pinned to a service's origin (`None`: no network; grants
    /// arrive only by deposit).
    pub exchanges: Option<Arc<dyn Exchanges>>,
    /// The clock.
    pub clock: Arc<dyn Clock>,
    /// The access log (`GrantDeposit` records).
    pub persist: Option<Arc<dyn Persist>>,
    /// Where [`ServiceEvent`]s go.
    pub events: Option<Arc<dyn Fn(ServiceEvent) + Send + Sync>>,
    /// The configuration's URLs at start.
    pub config: ConfiguredUrls,
    /// Start the renewal thread (tests call [`ServicesService::renew_now`]).
    pub agent: bool,
    /// Longest real wait of the renewal thread between clock checks.
    pub max_wait: Duration,
}

impl std::fmt::Debug for ServicesOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServicesOptions")
            .field("sessiond_dir", &self.sessiond_dir)
            .field("key_store", &self.key_store.is_some())
            .field("relay", &self.relay.is_some())
            .field("exchanges", &self.exchanges.is_some())
            .field("config", &self.config)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

impl ServicesOptions {
    /// The daemon's defaults for `sessiond_dir`: the system clock, the
    /// renewal thread, the device identity read from the key store.
    #[must_use]
    pub fn new(
        sessiond_dir: PathBuf,
        key_store: Option<Arc<dyn KeyStore>>,
        daemon_keys: Arc<dyn DaemonKeys>,
    ) -> Self {
        let device_dir = sessiond_dir.parent().map(|p| p.join("device"));
        let device_key = key_store.clone().map(|s| -> DeviceKeyFn {
            Arc::new(move || {
                let der = s
                    .get(crabitty_brand::APP_ID, crate::devices::DEVICE_IDENTITY_NAME)
                    .ok()??;
                let der = Zeroizing::new(der);
                let id = Identity::from_pkcs8(&der).ok()?;
                Some(Arc::new(id) as Arc<dyn KeySigner>)
            })
        });
        Self {
            sessiond_dir,
            device_dir,
            key_store,
            daemon_keys,
            device_key,
            devices: None,
            relay: None,
            exchanges: None,
            clock: Arc::new(crabitty_relay_client::SystemClock::new()),
            persist: None,
            events: None,
            config: ConfiguredUrls::default(),
            agent: true,
            max_wait: Duration::from_secs(60),
        }
    }
}

/// One service's renewal state.
#[derive(Clone, Debug, Default)]
struct SvcState {
    /// The last failure or refusal, sanitised.
    last_error: Option<String>,
    /// The service said `not_entitled` for this daemon's subject (9.8).
    ending: bool,
    /// Failures in a row (the backoff).
    failures: u32,
    /// No request before this (monotonic ms).
    retry_at: u64,
}

fn idx(s: Service) -> usize {
    match s {
        Service::Relay => 0,
        Service::Sync => 1,
        Service::Tunnel => 2,
    }
}

fn service_of(k: ServiceKind) -> Service {
    match k {
        ServiceKind::Relay => Service::Relay,
        ServiceKind::Sync => Service::Sync,
        ServiceKind::Tunnel => Service::Tunnel,
    }
}

fn kind_of(s: Service) -> ServiceKind {
    match s {
        Service::Relay => ServiceKind::Relay,
        Service::Sync => ServiceKind::Sync,
        Service::Tunnel => ServiceKind::Tunnel,
    }
}

fn proto_platform(p: crabitty_grant::Platform) -> Platform {
    match p {
        crabitty_grant::Platform::Linux => Platform::Linux,
        crabitty_grant::Platform::Windows => Platform::Windows,
        crabitty_grant::Platform::Macos => Platform::Macos,
        crabitty_grant::Platform::Ios => Platform::Ios,
        crabitty_grant::Platform::Android => Platform::Android,
        crabitty_grant::Platform::Other => Platform::Other,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log(m: &str) {
    eprintln!("{}: services: {m}", crabitty_brand::SESSION_BINARY_NAME);
}

fn err(code: ErrorCode, m: impl Into<String>) -> ControlMsg {
    ControlMsg::Error {
        code,
        message: text::sanitize(&m.into(), text::MESSAGE_MAX),
        about: ErrorAbout::Request,
    }
}

fn reason(s: &str) -> String {
    text::sanitize(s, MAX_REASON)
}

/// What a client is shown for a grant refusal (9.3): the code, when it is
/// a plain protocol token, with a fixed text of ours. The service's own
/// reason is never shown (threat model item 16).
pub(crate) fn refusal_text(code: &str) -> String {
    let plain = !code.is_empty()
        && code.len() <= 32
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    let what = match code {
        "not_entitled" => "the service does not cover this subject",
        "limited" => "a limit of the service was reached",
        "unavailable" => "the service could not answer now",
        _ => "the service refused the grant",
    };
    if plain {
        format!("refused: {code} ({what})")
    } else {
        format!("refused ({what})")
    }
}

/// A device reference's key id (32 lowercase hex digits).
fn peer_key_id(p: &PeerInfo) -> Option<KeyId> {
    let s = p.device.as_ref()?.key_id.as_str();
    crabitty_relay_client::encoding::hex_decode::<16>(s).map(KeyId)
}

struct Inner {
    o: ServicesOptions,
    files: store::FileStore,
    /// `services.json` as last read or written; `Err`: refused at start.
    file: Mutex<Result<store::ServicesFile, String>>,
    config: Mutex<ConfiguredUrls>,
    /// Grants held, by service and subject (loaded from the key store by
    /// the first request or renewal; never on the actor).
    grants: Mutex<HashMap<(Service, KeyId), Grant>>,
    loaded: Mutex<bool>,
    /// Whether a credential is held per service (`None`: not looked up).
    creds: Mutex<[Option<bool>; 3]>,
    state: Mutex<[SvcState; 3]>,
    /// The renewal thread's wake-ups: `(wake, stop)`.
    wake: (Mutex<(bool, bool)>, Condvar),
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Per device, the connection (its exporter, held weakly: alive while
    /// the connection is registered) that carries the last announcement
    /// of an unacknowledged epoch: one announcement in flight per device,
    /// so the key the device stores last is the key this daemon holds.
    announced: Mutex<HashMap<KeyId, std::sync::Weak<dyn ExporterSource>>>,
}

/// The service agent; implements [`ServicesPort`].
pub struct ServicesService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ServicesService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServicesService")
            .field("options", &self.inner.o)
            .finish_non_exhaustive()
    }
}

impl ServicesService {
    /// Reads `services.json` (a refused file is reported once and never
    /// repaired) and starts the renewal thread when asked.
    #[must_use]
    pub fn start(o: ServicesOptions) -> Arc<Self> {
        let files = store::FileStore::new(&o.sessiond_dir);
        let file = files.load();
        if let Err(e) = &file {
            log(&format!(
                "{e}: refused; service URLs set on this daemon are ignored until it is fixed or removed"
            ));
        }
        let inner = Arc::new(Inner {
            config: Mutex::new(o.config.clone()),
            files,
            file: Mutex::new(file),
            grants: Mutex::new(HashMap::new()),
            loaded: Mutex::new(false),
            creds: Mutex::new([None; 3]),
            state: Mutex::new(Default::default()),
            wake: (Mutex::new((false, false)), Condvar::new()),
            thread: Mutex::new(None),
            announced: Mutex::new(HashMap::new()),
            o,
        });
        let svc = Arc::new(Self {
            inner: Arc::clone(&inner),
        });
        if inner.o.agent {
            let weak = Arc::downgrade(&inner);
            match std::thread::Builder::new()
                .name("sessiond-services".into())
                .spawn(move || agent_loop(&weak))
            {
                Ok(h) => *lock(&inner.thread) = Some(h),
                Err(e) => log(&format!("no thread for grant renewal: {e}")),
            }
        }
        svc
    }

    /// One renewal pass now (tests; the thread runs it when due).
    pub fn renew_now(&self) {
        self.inner.renew_due();
    }

    /// Wakes the renewal thread.
    pub fn wake(&self) {
        self.inner.wake();
    }

    /// A revoked device (4.4; registered with `DevicesPort::on_revoke`):
    /// its subject goes to every service's deny list (`POST /v1/deny`, best
    /// effort, logged), on a thread of its own so the revocation is not
    /// held by the network. A device that is still registered (a lowered
    /// role or an expiry check) is left alone.
    pub fn on_revoke(&self, id: KeyId) {
        if self
            .inner
            .o
            .devices
            .as_ref()
            .is_some_and(|d| d.registered(&id))
        {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let r = std::thread::Builder::new()
            .name("sessiond-deny".into())
            .spawn(move || inner.deny(&id));
        if let Err(e) = r {
            log(&format!("no thread for the deny list: {e}"));
        }
    }

    /// Presents the stored relay grant of this daemon's subject to the
    /// relay again (the push channel after `lapsed`, 10.1); `true` when the
    /// relay took it. Blocking.
    #[must_use]
    pub fn present_relay_grant(&self) -> bool {
        self.inner.present_relay_grant().is_ok()
    }

    /// A device connected over TLS or the broker (10.2 as amended in
    /// Phase 7): on the first attach more than 30 days after its
    /// `K_notify` epoch began, the next epoch is derived from this
    /// connection's exporter, stored (the previous one is kept, the one
    /// before goes) and recorded as unacknowledged, and the `NotifyEpoch`
    /// to send on this connection is returned. On a connection granted
    /// `EPOCH_ACK` (`acks`), an epoch the device has not acknowledged is
    /// announced again (its key derived anew from this connection) unless
    /// another open connection of the device carries an announcement, and
    /// a rollover is not made until the device acknowledged its current
    /// epoch (the announcement is repeated instead). Blocking (the key
    /// store): never on the actor.
    pub fn notify_epoch_on_attach(
        &self,
        peer: &PeerInfo,
        tls: &Arc<dyn ExporterSource>,
        acks: bool,
    ) -> Option<ControlMsg> {
        self.inner.epoch_on_attach(peer, tls, acks)
    }

    /// `NotifyEpochAck { epoch }` from a device (10.2 as amended): taken
    /// when `epoch` is the device's unacknowledged current epoch and the
    /// key this connection's exporter gives for it is the one stored
    /// (the device derived the same key); from then on its notices and
    /// pushes are sealed with that epoch. `true` when taken. Blocking.
    pub fn notify_epoch_ack(&self, peer: &PeerInfo, epoch: u32, tls: &dyn ExporterSource) -> bool {
        self.inner.epoch_ack(peer, epoch, tls)
    }
}

impl Inner {
    fn now(&self) -> u64 {
        self.o.clock.wall_ms()
    }

    fn wake(&self) {
        let (m, c) = &self.wake;
        lock(m).0 = true;
        c.notify_all();
    }

    fn event(&self, e: ServiceEvent) {
        if let Some(f) = &self.o.events {
            f(e);
        }
    }

    /// The URL a service is set with on this daemon, and whether it came
    /// from `ServiceSet` (only such a URL is used with the credential).
    fn url(&self, s: Service) -> Option<(ServiceUrl, bool)> {
        let cfg = lock(&self.config).clone();
        let set = lock(&self.file)
            .as_ref()
            .ok()
            .and_then(|f| f.url(s).map(str::to_owned));
        let (raw, from_set) = match set {
            Some(u) => (u, true),
            None if !cfg.url(s).is_empty() => (cfg.url(s).to_owned(), false),
            None => return None,
        };
        ServiceUrl::parse_with(&raw, s, cfg.allow_plain(s))
            .ok()
            .map(|u| (u, from_set))
    }

    /// The credential of `s` from the key store (wiped on drop). Whether
    /// one is held is remembered, so the renewal thread does not ask the
    /// key store again for a service without one.
    fn credential(&self, s: Service) -> Option<Zeroizing<String>> {
        let c = (|| {
            let store = self.o.key_store.as_ref()?;
            let v = store.get(&credential_service(), s.as_str()).ok()??;
            let v = Zeroizing::new(v);
            std::str::from_utf8(&v)
                .ok()
                .map(|c| Zeroizing::new(c.to_owned()))
        })();
        lock(&self.creds)[idx(s)] = Some(c.is_some());
        c
    }

    /// Whether the agent may renew `s` itself: its URL was set here and a
    /// credential is (or may be: not looked up yet) held, and the daemon
    /// has a network path to the service.
    fn may_renew(&self, s: Service) -> bool {
        self.o.exchanges.is_some()
            && lock(&self.creds)[idx(s)] != Some(false)
            && self.url(s).is_some_and(|(_, from_set)| from_set)
    }

    /// The URL with its credential, when both were set with `ServiceSet`.
    fn credential_url(&self, s: Service) -> Option<ServiceUrl> {
        let (url, from_set) = self.url(s)?;
        if !from_set {
            return None;
        }
        let c = self.credential(s)?;
        url.with_credential(Some(&c))
    }

    fn daemon_id(&self, create: bool) -> Result<Arc<Identity>, String> {
        self.o.daemon_keys.current(create)
    }

    /// Loads the stored grants of this daemon's subject once.
    fn ensure_loaded(&self) {
        let mut loaded = lock(&self.loaded);
        if *loaded {
            return;
        }
        let (Some(store), Ok(id)) = (&self.o.key_store, self.daemon_id(false)) else {
            return;
        };
        let sub = id.key_id();
        for s in Service::ALL {
            if let Ok(Some(v)) = store.get(&grant_service(), &grant_name(s, &sub)) {
                let v = Zeroizing::new(v);
                match std::str::from_utf8(&v).ok().map(Grant::parse) {
                    Some(Ok(g)) if g.svc == s && g.sub == sub => {
                        lock(&self.grants).insert((s, sub), g);
                    }
                    _ => log(&format!(
                        "a stored {} grant is malformed; ignored",
                        s.as_str()
                    )),
                }
            }
        }
        *loaded = true;
    }

    fn grant(&self, s: Service, sub: &KeyId) -> Option<Grant> {
        lock(&self.grants).get(&(s, *sub)).cloned()
    }

    fn daemon_grant(&self, s: Service) -> Option<Grant> {
        let id = self.daemon_id(false).ok()?;
        self.ensure_loaded();
        self.grant(s, &id.key_id())
    }

    /// Stores a grant (key store, then memory).
    fn keep(&self, g: &Grant) -> Result<(), String> {
        let store = self
            .o
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store")?;
        store
            .put(
                &grant_service(),
                &grant_name(g.svc, &g.sub),
                g.raw().as_bytes(),
            )
            .map_err(|e| format!("the key store refused the grant: {e}"))?;
        lock(&self.grants).insert((g.svc, g.sub), g.clone());
        Ok(())
    }

    fn due(&self, g: Option<&Grant>) -> bool {
        g.is_none_or(|g| g.exp_s.saturating_mul(1000) < self.now().saturating_add(RENEW_BEFORE_MS))
    }

    fn valid(&self, g: &Grant) -> bool {
        g.exp_s.saturating_mul(1000) > self.now()
    }

    fn present_relay_grant(&self) -> Result<(), String> {
        let relay = self.o.relay.as_ref().ok_or("no relay agent")?;
        let g = self
            .daemon_grant(Service::Relay)
            .ok_or("no relay grant is held")?;
        if !self.valid(&g) {
            return Err("the relay grant expired".into());
        }
        relay.present_grant(g.raw()).map_err(|e| {
            let m = format!("the relay refused the grant: {e}");
            lock(&self.state)[idx(Service::Relay)].last_error = Some(reason(&m));
            m
        })
    }

    // ------------------------------------------------------------ renewal

    /// The subjects of a grant request: this daemon, and the device this
    /// daemon holds when there is one (9.6).
    fn subjects(&self, daemon: &Identity) -> Result<Vec<Subject>, String> {
        let platform = crabitty_grant::Platform::current();
        if platform == crabitty_grant::Platform::Other {
            return Err("this platform cannot be named to a grant service".into());
        }
        let install =
            crabitty_grant::install_id(&self.o.sessiond_dir.join(crate::devices::INSTALL_ID_FILE))
                .map_err(|e| format!("the install id: {e}"))?;
        let mut out = vec![Subject {
            key: daemon.public(),
            class: SubjectClass::Daemon,
            platform,
            install_id: install,
            name: None,
        }];
        if let (Some(f), Some(dir)) = (&self.o.device_key, &self.o.device_dir)
            && let Some(dev) = f()
            && dev.key_id() != daemon.key_id()
        {
            match crabitty_grant::install_id(&dir.join("install-id")) {
                Ok(install_id) => out.push(Subject {
                    key: dev.public(),
                    class: SubjectClass::Device,
                    platform,
                    install_id,
                    name: None,
                }),
                Err(e) => log(&format!("the device's install id: {e}; no device grant")),
            }
        }
        Ok(out)
    }

    fn failed(&self, s: Service, m: &str) {
        let first = {
            let mut st = lock(&self.state);
            let e = &mut st[idx(s)];
            e.failures = e.failures.saturating_add(1);
            let back = BACKOFF_MIN_MS
                .saturating_mul(1u64 << e.failures.saturating_sub(1).min(16))
                .min(BACKOFF_MAX_MS);
            e.retry_at = self.o.clock.mono_ms().saturating_add(back);
            e.last_error = Some(reason(m));
            e.failures == 1
        };
        log(&format!("{}: {m}", s.as_str()));
        if first {
            self.event(ServiceEvent::GrantFailed {
                service: s,
                reason: reason(m),
            });
        }
    }

    /// One pass: every service with a credential whose grant is due and
    /// whose backoff has passed.
    fn renew_due(&self) {
        self.ensure_loaded();
        for s in Service::ALL {
            if !self.may_renew(s) {
                continue;
            }
            let Some(url) = self.credential_url(s) else {
                continue;
            };
            let retry_at = lock(&self.state)[idx(s)].retry_at;
            if self.o.clock.mono_ms() < retry_at {
                continue;
            }
            let daemon = match self.daemon_id(true) {
                Ok(d) => d,
                Err(e) => {
                    self.failed(s, &format!("the daemon identity: {e}"));
                    continue;
                }
            };
            if !self.due(self.grant(s, &daemon.key_id()).as_ref()) {
                continue;
            }
            let _ = self.request(s, &url, &daemon);
        }
    }

    /// One grant request for every subject (9.6); the refusals, by
    /// subject (their codes; the service's reasons are not kept).
    fn request(&self, s: Service, url: &ServiceUrl, daemon: &Identity) -> Vec<(KeyId, String)> {
        let mut refused = Vec::new();
        let Some(exchanges) = &self.o.exchanges else {
            return refused;
        };
        let subjects = match self.subjects(daemon) {
            Ok(v) => v,
            Err(e) => {
                self.failed(s, &e);
                return refused;
            }
        };
        let origin = match RelayUrl::parse(&url.origin()) {
            Ok(o) => o,
            Err(e) => {
                self.failed(s, &format!("the service address: {e}"));
                return refused;
            }
        };
        let ex = exchanges.pinned(&origin, GRANT_TIMEOUT);
        let outcomes = match crabitty_grant::request_grants(&*ex, url, &subjects) {
            Ok(o) => o,
            Err(e) => {
                self.failed(s, &e.to_string());
                return refused;
            }
        };
        let me = daemon.key_id();
        let mut ok = true;
        for (subject, out) in subjects.iter().zip(outcomes) {
            let sub = subject.key.key_id();
            match out {
                GrantOutcome::Granted(g) if g.svc == s && g.sub == sub => {
                    if let Err(e) = self.keep(&g) {
                        ok = false;
                        self.failed(s, &e);
                        continue;
                    }
                    if sub == me && s == Service::Relay && self.o.relay.is_some() {
                        let _ = self.present_relay_grant();
                    }
                }
                GrantOutcome::Granted(_) => {
                    ok = false;
                    self.failed(s, "the service answered a grant for another subject");
                }
                GrantOutcome::Refused { code, .. } => {
                    refused.push((sub, code.clone()));
                    if sub != me {
                        log(&format!(
                            "{}: the device's grant was refused ({code})",
                            s.as_str()
                        ));
                        continue;
                    }
                    ok = false;
                    let m = refusal_text(&code);
                    if code == "not_entitled" {
                        self.ending(s, &m, &me);
                    } else {
                        self.failed(s, &m);
                    }
                }
            }
        }
        if ok {
            let mut st = lock(&self.state);
            st[idx(s)] = SvcState::default();
        }
        refused
    }

    /// The device subject this daemon holds (13.2), if any.
    fn device_key_id(&self) -> Option<KeyId> {
        let f = self.o.device_key.as_ref()?;
        f().map(|k| k.key_id())
    }

    /// The device subject's grant of `s` (memory, then the key store).
    fn device_grant(&self, s: Service) -> Option<Grant> {
        let dev = self.device_key_id()?;
        if let Some(g) = self.grant(s, &dev) {
            return Some(g);
        }
        let store = self.o.key_store.as_ref()?;
        let v = Zeroizing::new(store.get(&grant_service(), &grant_name(s, &dev)).ok()??);
        let g = Grant::parse(std::str::from_utf8(&v).ok()?).ok()?;
        if g.svc != s || g.sub != dev {
            return None;
        }
        lock(&self.grants).insert((s, dev), g.clone());
        Some(g)
    }

    /// A grant request now for the device subject's grant of `s` (11.4:
    /// after a sync `401`); `not_entitled` for that subject is reported as
    /// such (the request-level outcome is the daemon subject's).
    fn renew_device(&self, s: Service) -> crate::sync::Renewal {
        use crate::sync::Renewal;
        let Some(dev) = self.device_key_id() else {
            return Renewal::Unavailable("this daemon holds no device identity".into());
        };
        let Some(url) = self.credential_url(s) else {
            return Renewal::Unavailable(format!(
                "no credential is set for the {} service here",
                s.as_str()
            ));
        };
        let daemon = match self.daemon_id(true) {
            Ok(d) => d,
            Err(e) => return Renewal::Unavailable(reason(&format!("the daemon identity: {e}"))),
        };
        let refused = self.request(s, &url, &daemon);
        if let Some((_, code)) = refused.iter().find(|(k, _)| *k == dev) {
            return if code == "not_entitled" {
                Renewal::NotEntitled(refusal_text(code))
            } else {
                Renewal::Unavailable(refusal_text(code))
            };
        }
        match self.grant(s, &dev) {
            Some(g) if self.valid(&g) => Renewal::Renewed(g),
            _ => Renewal::Unavailable(
                lock(&self.state)[idx(s)]
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "no grant was issued".into()),
            ),
        }
    }

    /// 9.8: the service refused this daemon's subject; what it holds keeps
    /// working until it expires, and the user learns when it ends.
    fn ending(&self, s: Service, m: &str, me: &KeyId) {
        let was = {
            let mut st = lock(&self.state);
            let e = &mut st[idx(s)];
            let was = e.ending;
            e.ending = true;
            e.last_error = Some(reason(m));
            e.failures = e.failures.saturating_add(1);
            e.retry_at = self.o.clock.mono_ms().saturating_add(BACKOFF_MAX_MS);
            was
        };
        log(&format!("{}: {m}", s.as_str()));
        if !was {
            let ends_ms = self
                .grant(s, me)
                .map_or(0, |g| g.exp_s.saturating_mul(1000));
            self.event(ServiceEvent::Ending {
                service: s,
                ends_ms,
            });
        }
    }

    fn deny(&self, id: &KeyId) {
        let Some(exchanges) = &self.o.exchanges else {
            return;
        };
        for s in Service::ALL {
            let Some(url) = self.credential_url(s) else {
                continue;
            };
            let Ok(origin) = RelayUrl::parse(&url.origin()) else {
                continue;
            };
            let ex = exchanges.pinned(&origin, GRANT_TIMEOUT);
            match crabitty_grant::deny(&*ex, &url, &[*id]) {
                Ok(()) => log(&format!("{}: denied a revoked device's grants", s.as_str())),
                Err(e) => log(&format!(
                    "{}: the deny list was not reached ({e}); the device's grants run out by themselves",
                    s.as_str()
                )),
            }
        }
    }

    /// When the renewal thread should look again (monotonic ms).
    fn next_due(&self) -> u64 {
        let now_wall = self.now();
        let now = self.o.clock.mono_ms();
        let st = lock(&self.state).clone();
        let mut next = u64::MAX;
        for s in Service::ALL {
            if !self.may_renew(s) {
                continue;
            }
            let e = &st[idx(s)];
            let at = match self.daemon_grant_cached(s) {
                Some(g) => {
                    let due_wall = g.exp_s.saturating_mul(1000).saturating_sub(RENEW_BEFORE_MS);
                    now.saturating_add(due_wall.saturating_sub(now_wall))
                }
                None => now,
            };
            next = next.min(at.max(e.retry_at));
        }
        next
    }

    fn daemon_grant_cached(&self, s: Service) -> Option<Grant> {
        let id = self.o.daemon_keys.current(false).ok()?;
        self.grant(s, &id.key_id())
    }

    // ------------------------------------------------------------ requests

    fn service_set(&self, peer: &PeerInfo, s: Service, url: &str) -> ControlMsg {
        if matches!(
            peer.kind,
            PeerKind::Tls | PeerKind::Broker | PeerKind::Shared
        ) {
            // The actor refuses it first (6.6); kept here as well.
            return err(ErrorCode::Forbidden, "not over a network connection");
        }
        let allow = lock(&self.config).allow_plain(s);
        let Ok(u) = ServiceUrl::parse_with(url, s, allow) else {
            return err(ErrorCode::Invalid, "not a service URL for this service");
        };
        let Some(store) = &self.o.key_store else {
            return err(ErrorCode::Failed, "this daemon has no key store");
        };
        let mut file = lock(&self.file);
        let Ok(current) = file.as_ref() else {
            return err(
                ErrorCode::Failed,
                format!("{SERVICES_FILE} was refused; fix or remove it first"),
            );
        };
        let r = match u.credential() {
            Some(c) => store.put(&credential_service(), s.as_str(), c.as_bytes()),
            None => store.delete(&credential_service(), s.as_str()),
        };
        if let Err(e) = r {
            return err(ErrorCode::Failed, format!("the key store: {e}"));
        }
        let mut next = current.clone();
        next.urls.insert(s.as_str().to_owned(), u.base());
        if let Err(e) = self.files.save(&next) {
            let _ = store.delete(&credential_service(), s.as_str());
            return err(ErrorCode::Failed, format!("{SERVICES_FILE}: {e}"));
        }
        *file = Ok(next);
        drop(file);
        lock(&self.creds)[idx(s)] = Some(u.credential().is_some());
        lock(&self.state)[idx(s)] = SvcState::default();
        self.wake();
        ControlMsg::Done
    }

    fn service_clear(&self, s: Service) -> ControlMsg {
        if let Some(store) = &self.o.key_store
            && let Err(e) = store.delete(&credential_service(), s.as_str())
        {
            return err(ErrorCode::Failed, format!("the key store: {e}"));
        }
        let mut file = lock(&self.file);
        if let Ok(current) = file.as_ref()
            && current.url(s).is_some()
        {
            let mut next = current.clone();
            next.urls.remove(s.as_str());
            if let Err(e) = self.files.save(&next) {
                return err(ErrorCode::Failed, format!("{SERVICES_FILE}: {e}"));
            }
            *file = Ok(next);
        }
        drop(file);
        lock(&self.creds)[idx(s)] = Some(false);
        lock(&self.state)[idx(s)] = SvcState::default();
        ControlMsg::Done
    }

    fn service_status(&self, s: Service) -> ControlMsg {
        let Some((url, from_set)) = self.url(s) else {
            return ControlMsg::ServiceStatusReply {
                url_redacted: String::new(),
                grant_exp_ms: None,
                state: ServiceState::Unconfigured,
                reason: None,
            };
        };
        let has_credential = from_set && self.credential(s).is_some();
        let url_redacted = if has_credential {
            url.with_credential(Some("x"))
                .map_or_else(|| url.base(), |u| u.redacted())
        } else {
            url.base()
        };
        let grant = self.daemon_grant(s);
        let st = lock(&self.state)[idx(s)].clone();
        let valid = grant.as_ref().is_some_and(|g| self.valid(g));
        let state = if st.ending {
            ServiceState::Ending
        } else if st.last_error.is_some() && !valid {
            ServiceState::Failed
        } else if valid && (!self.due(grant.as_ref()) || !has_credential) {
            ServiceState::Ready
        } else if has_credential {
            ServiceState::Renewing
        } else {
            ServiceState::NoGrant
        };
        // 9.6: a daemon without a credential cannot renew.
        let why = st.last_error.or_else(|| {
            (!has_credential && grant.is_some()).then(|| {
                "this daemon holds no credential: connecting from a device with the service \
                 set up renews its grant"
                    .to_owned()
            })
        });
        ControlMsg::ServiceStatusReply {
            url_redacted,
            grant_exp_ms: grant.map(|g| g.exp_s.saturating_mul(1000)),
            state,
            reason: why.map(|r| reason(&r)),
        }
    }

    fn grant_deposit(&self, peer: &PeerInfo, s: Service, raw: &str) -> ControlMsg {
        let Ok(g) = Grant::parse(raw) else {
            return err(ErrorCode::Invalid, "not a grant");
        };
        if g.svc != s {
            return err(ErrorCode::Invalid, "the grant is for another service");
        }
        let me = match self.daemon_id(false) {
            Ok(id) => id.key_id(),
            Err(_) => {
                return err(
                    ErrorCode::Invalid,
                    "this daemon has no identity yet: ask what it needs (GrantNeeds) first",
                );
            }
        };
        if g.sub != me {
            return err(ErrorCode::Invalid, "the grant names another subject");
        }
        if !self.valid(&g) {
            return err(ErrorCode::Invalid, "the grant has expired");
        }
        self.ensure_loaded();
        let newer = self.grant(s, &me).is_none_or(|old| g.exp_s >= old.exp_s);
        if newer && let Err(e) = self.keep(&g) {
            return err(ErrorCode::Failed, e);
        }
        if let Some(p) = &self.o.persist {
            p.access(AccessRecord {
                time_ms: self.now(),
                action: AccessAction::GrantDeposit,
                session: None,
                client_kind: None,
                role: Some(peer.role_ceiling),
                transport: peer.kind,
                pid: peer.pid,
                uid: peer.uid,
                bridge_addr: peer.bridge_addr.clone(),
                detail: Some(format!(
                    "{} grant until {}",
                    s.as_str(),
                    crabitty_notify::format_rfc3339(g.exp_s.saturating_mul(1000))
                )),
                control: None,
            });
        }
        {
            let mut st = lock(&self.state);
            st[idx(s)].ending = false;
            st[idx(s)].last_error = None;
        }
        if newer && s == Service::Relay && self.o.relay.is_some() {
            // The relay learns it at once; a failure shows in the status
            // and the deposit itself stands.
            if let Err(e) = self.present_relay_grant() {
                log(&e);
            }
        }
        ControlMsg::Done
    }

    fn grant_needs(&self) -> ControlMsg {
        let daemon = match self.daemon_id(true) {
            Ok(d) => d,
            Err(e) => return err(ErrorCode::Failed, format!("the daemon identity: {e}")),
        };
        let install_id = match crabitty_grant::install_id(
            &self.o.sessiond_dir.join(crate::devices::INSTALL_ID_FILE),
        ) {
            Ok(i) => i,
            Err(e) => return err(ErrorCode::Failed, format!("the install id: {e}")),
        };
        self.ensure_loaded();
        let me = daemon.key_id();
        let wanted = Service::ALL
            .into_iter()
            .filter(|s| self.url(*s).is_some() && self.due(self.grant(*s, &me).as_ref()))
            .map(kind_of)
            .collect();
        ControlMsg::GrantNeedsReply {
            install_id,
            daemon_key: daemon.public().sec1().to_vec(),
            platform: proto_platform(crabitty_grant::Platform::current()),
            wanted,
        }
    }

    fn watch_paired(&self, peer: &PeerInfo, push: bool) -> ControlMsg {
        let Some(id) = peer_key_id(peer) else {
            return err(ErrorCode::Forbidden, "only a paired device, for itself");
        };
        let (Some(devices), Some(relay), Some(store)) =
            (&self.o.devices, &self.o.relay, &self.o.key_store)
        else {
            return err(ErrorCode::Unsupported, "this daemon has no relay agent");
        };
        let Some(entry) = devices.device(&id) else {
            return err(ErrorCode::Forbidden, "only a paired device, for itself");
        };
        if entry.notify_epoch == 0 {
            return err(
                ErrorCode::Invalid,
                "this device was paired without a notify key (over SSH): use a relay watch",
            );
        }
        // 10.2 as amended: the epoch the device acknowledged (or the
        // previous one, which both ends keep).
        let epoch = entry.sealing_epoch();
        let k = match crate::push::load_k_notify(&**store, &id, epoch) {
            Ok(k) => k,
            Err(e) => return err(ErrorCode::Failed, e),
        };
        match relay.watch_paired(&entry.key, &entry.name, &k, push) {
            Ok(w) => ControlMsg::WatchPairedGranted {
                handle: w.handle,
                relay_url: w.relay_url,
                host_id: w.host_id,
                deadline_s: w.deadline_s,
                epoch,
            },
            Err(e) => err(ErrorCode::Failed, e),
        }
    }

    fn push_target(
        &self,
        peer: &PeerInfo,
        push_id: [u8; 16],
        relay_url: &str,
        enabled: bool,
    ) -> ControlMsg {
        let Some(id) = peer_key_id(peer) else {
            return err(ErrorCode::Forbidden, "only a paired device, for itself");
        };
        let Some(devices) = &self.o.devices else {
            return err(ErrorCode::Unsupported, "this daemon has no device registry");
        };
        let Ok(u) = ServiceUrl::parse_with(relay_url, Service::Relay, true) else {
            return err(
                ErrorCode::Invalid,
                "the push target's relay URL is not a service URL",
            );
        };
        if u.credential().is_some() {
            return err(
                ErrorCode::Invalid,
                "a push target's relay URL carries no credential",
            );
        }
        let push = PushEntry {
            push_id,
            relay_url: u.base(),
            enabled,
        };
        match devices.set_push(&id, Some(push)) {
            Ok(()) => ControlMsg::Done,
            Err(e) => err(ErrorCode::Failed, e),
        }
    }

    fn epoch_on_attach(
        &self,
        peer: &PeerInfo,
        tls: &Arc<dyn ExporterSource>,
        acks: bool,
    ) -> Option<ControlMsg> {
        if !matches!(peer.kind, PeerKind::Tls | PeerKind::Broker) {
            return None;
        }
        let id = peer_key_id(peer)?;
        let devices = self.o.devices.as_ref()?;
        let store = self.o.key_store.as_ref()?;
        // One announcement at a time per device (the key it stores last
        // is the key held here); also serialises two attaches at once.
        let mut announced = lock(&self.announced);
        announced.retain(|_, w| w.strong_count() > 0);
        let entry = devices.device(&id)?;
        if entry.notify_epoch == 0 {
            return None;
        }
        let due = self.now() >= entry.epoch_started_ms.saturating_add(EPOCH_MS);
        // A device that acknowledges never moves past an epoch it has not
        // acknowledged: a due rollover repeats the current epoch instead,
        // so the epoch its pushes are sealed with is always one it holds.
        // The rollover follows at a later connection once it acknowledged.
        let holding = acks && entry.epoch_unacked;
        let advance = due && !holding;
        // A device that acknowledges, has not acknowledged its epoch, and
        // no open connection of it carries the announcement: again.
        let again = holding && !announced.contains_key(&id);
        if !advance && !again {
            return None;
        }
        let epoch = if advance {
            entry.notify_epoch.checked_add(1)?
        } else {
            entry.notify_epoch
        };
        let k = Zeroizing::new(tls.exporter(
            crabitty_crypto::context::exporter::NOTIFY,
            Some(&epoch.to_be_bytes()),
        )?);
        let service = crate::relay::watch_key_service();
        let name = |e: u32| format!("pair-{}-{e}", id.hex());
        if !advance {
            // The device did not take it up: the key of this connection
            // replaces it (nothing is sealed with an unacknowledged epoch).
            if let Err(e) = store.put(&service, &name(epoch), &*k) {
                log(&format!("the notify key was not stored again: {e}"));
                return None;
            }
            announced.insert(id, Arc::downgrade(tls));
            return Some(ControlMsg::NotifyEpoch { epoch });
        }
        if let Err(e) = store.put(&service, &name(epoch), &*k) {
            log(&format!("the next notify key was not stored: {e}"));
            return None;
        }
        if let Err(e) = devices.set_notify_epoch(&id, epoch) {
            log(&format!("the next notify epoch was not recorded: {e}"));
            let _ = store.delete(&service, &name(epoch));
            return None;
        }
        // Both ends keep the current and the previous epoch (10.2); until
        // the device acknowledges the new one, the previous one seals.
        if let Some(old) = entry.notify_epoch.checked_sub(1).filter(|e| *e > 0) {
            let _ = store.delete(&service, &name(old));
        }
        if acks {
            announced.insert(id, Arc::downgrade(tls));
        }
        Some(ControlMsg::NotifyEpoch { epoch })
    }

    fn epoch_ack(&self, peer: &PeerInfo, epoch: u32, tls: &dyn ExporterSource) -> bool {
        if !matches!(peer.kind, PeerKind::Tls | PeerKind::Broker) {
            return false;
        }
        let (Some(id), Some(devices), Some(store)) =
            (peer_key_id(peer), &self.o.devices, &self.o.key_store)
        else {
            return false;
        };
        let Some(entry) = devices.device(&id) else {
            return false;
        };
        if !entry.epoch_unacked || entry.notify_epoch != epoch {
            return false;
        }
        let (Ok(held), Some(k)) = (
            crate::push::load_k_notify(&**store, &id, epoch),
            tls.exporter(
                crabitty_crypto::context::exporter::NOTIFY,
                Some(&epoch.to_be_bytes()),
            ),
        ) else {
            return false;
        };
        let k = Zeroizing::new(k);
        // Derived on another connection than the stored key's: the device
        // holds another key; the next announcement corrects it.
        if !crabitty_crypto::ct_eq(&*k, &*held) {
            return false;
        }
        match devices.ack_notify_epoch(&id, epoch) {
            Ok(taken) => {
                lock(&self.announced).remove(&id);
                taken
            }
            Err(e) => {
                log(&format!(
                    "a notify epoch acknowledgement was not recorded: {e}"
                ));
                false
            }
        }
    }

    fn reconfigure(&self, c: ConfiguredUrls) {
        let old = std::mem::replace(&mut *lock(&self.config), c.clone());
        if old != c {
            self.wake();
        }
    }
}

fn agent_loop(weak: &std::sync::Weak<Inner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let now = inner.o.clock.mono_ms();
        let next = inner.next_due();
        if next <= now {
            inner.renew_due();
        }
        let wait = inner
            .next_due()
            .saturating_sub(inner.o.clock.mono_ms())
            .min(u64::try_from(inner.o.max_wait.as_millis()).unwrap_or(u64::MAX))
            .max(1000);
        let (m, c) = &inner.wake;
        let mut g = lock(m);
        if !g.0 && !g.1 {
            g = c
                .wait_timeout(g, Duration::from_millis(wait))
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        if g.1 {
            return;
        }
        let woken = std::mem::take(&mut g.0);
        drop(g);
        if woken {
            inner.renew_due();
        }
    }
}

impl ServicesPort for ServicesService {
    fn answer(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        let i = &self.inner;
        match c {
            ControlMsg::ServiceSet { service, url } => {
                let url = Zeroizing::new(url);
                i.service_set(peer, service_of(service), &url)
            }
            ControlMsg::ServiceClear { service } => i.service_clear(service_of(service)),
            ControlMsg::ServiceStatus { service } => i.service_status(service_of(service)),
            ControlMsg::GrantDeposit { service, grant } => {
                let grant = Zeroizing::new(grant);
                i.grant_deposit(peer, service_of(service), &grant)
            }
            ControlMsg::GrantNeeds => i.grant_needs(),
            ControlMsg::WatchPaired { push } => i.watch_paired(peer, push),
            ControlMsg::PushTarget {
                push_id,
                relay_url,
                enabled,
            } => i.push_target(peer, push_id, &relay_url, enabled),
            _ => err(ErrorCode::Invalid, "not a service request"),
        }
    }

    fn tunnel_grant(&self) -> Option<Grant> {
        let g = self.inner.daemon_grant_cached(Service::Tunnel)?;
        self.inner.valid(&g).then_some(g)
    }

    fn sync_grant(&self) -> Option<Grant> {
        let g = self.inner.device_grant(Service::Sync)?;
        self.inner.valid(&g).then_some(g)
    }

    fn renew_sync_grant(&self) -> crate::sync::Renewal {
        self.inner.renew_device(Service::Sync)
    }

    fn notify_epoch_on_attach(
        &self,
        peer: &PeerInfo,
        tls: &Arc<dyn ExporterSource>,
        acks: bool,
    ) -> Option<ControlMsg> {
        self.inner.epoch_on_attach(peer, tls, acks)
    }

    fn notify_epoch_ack(&self, peer: &PeerInfo, epoch: u32, tls: &dyn ExporterSource) {
        let _ = self.inner.epoch_ack(peer, epoch, tls);
    }

    fn reconfigure(&self, cfg: &crabitty_config::Config) {
        self.inner.reconfigure(ConfiguredUrls::of(cfg));
    }

    fn stop(&self) {
        let (m, c) = &self.inner.wake;
        lock(m).1 = true;
        c.notify_all();
        if let Some(h) = lock(&self.inner.thread).take()
            && h.is_finished()
        {
            let _ = h.join();
        }
    }
}

impl Drop for ServicesService {
    fn drop(&mut self) {
        let (m, c) = &self.inner.wake;
        lock(m).1 = true;
        c.notify_all();
    }
}
