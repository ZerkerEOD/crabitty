//! The device registry service (supporter-services spec 4): `devices.json`
//! (the only owner of the file, 27.4), the unpaired path and pairing (7.3),
//! the SSH bootstrap (7.4), roles into `PeerInfo` (4.3), revocation through
//! the actor (4.4), device and daemon key rotation (7.7), invitations and
//! their join wraps (7.1, 11.3), `DaemonInfo` and `IdentityRequest2`. It
//! implements `crate::msg::DevicesPort`.
//!
//! Owner: WP-DEVICES (wave 2).
//!
//! # Shape
//! [`DeviceService::start`] loads the registry through
//! `crabitty_pairing::Registry` (the 4.2 file discipline). A refused file
//! (damaged, planted, linked, foreign, wrong mode) is reported once at
//! start and never repaired: the service then answers every lookup with
//! "unknown" and refuses pairing and every registry change, and
//! [`DeviceService::refused`] says why, so the TLS listener and the broker
//! link stay off (4.2).
//!
//! Every registry change is made on a copy that is saved first and kept
//! only when the save succeeded, so memory and file never disagree.
//!
//! # What other packages read (they meet only through `msg::DevicesPort`;
//! the inherent methods here are what the WP-DEVICES report asks to add
//! to the port)
//! - after every handshake, [`DevicesPort::lookup`] (`None`: unpaired, the
//!   same for an unknown, revoked or expired key, 5.1);
//! - an unpaired connection's one `PairRequest`: [`DeviceService::pair`]
//!   with the key the handshake proved and the connection's exporter;
//! - [`DeviceService::refused`] before starting the listener or the
//!   broker link; [`DeviceService::denied_tickets`] for the broker's deny
//!   list after a reconnection;
//! - the revocation callbacks of [`DevicesPort::on_revoke`] (more than one
//!   may be registered; each runs before a revocation is answered).
//!
//! # Secrets
//! Invitation secrets, nonces, join wraps and keys never reach a log, an
//! access-log record, a `Debug` output or an error text. Every pairing
//! failure answers the same `Error{Forbidden, "pairing refused"}`.

mod log;
mod pairing;

#[cfg(test)]
mod leave_tests;
#[cfg(test)]
mod revoke_tests;
#[cfg(test)]
mod rotate_tests;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{Identity, KeySigner, KeyStore};
use crabitty_pairing::{DeviceEntry, Registry};
use crabitty_session_proto::msg::{
    BrokerState, ControlMsg, DaemonCounters, DeviceInfo, DeviceRole, ErrorAbout, ErrorCode,
    IdentityWhich, Platform, ProofPurpose, Role,
};
use crabitty_session_proto::text::{HOST_LABEL_MAX, NAME_MAX, sanitize};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind};

pub use log::{DeviceLog, DeviceLogKind, DeviceLogRecord, PersistLog, access_record};

use crate::msg::{BrokerPort, ConnId, DevicesPort, ExporterSource, KeyId, PublicKey};

/// The registry file in `<state>/sessiond` (4.2).
pub const DEVICES_FILE: &str = "devices.json";
/// The daemon's install id file in `<state>/sessiond` (4.1, 17).
pub const INSTALL_ID_FILE: &str = "install-id";
/// The key-store name of the device identity the local daemon holds
/// (4.1, 13.2); service `APP_ID`.
pub const DEVICE_IDENTITY_NAME: &str = "device-identity";
/// The key-store name of the next daemon identity during a rotation (7.7);
/// service `APP_ID`.
pub const NEXT_IDENTITY_NAME: &str = "sessiond-identity-next";
/// How often live devices are checked for expiry (4.4).
pub const EXPIRY_CHECK: Duration = Duration::from_secs(60);
/// How often pairing failures are summarised in the access log (6.3).
pub const SUMMARY_EVERY_MS: u64 = 10 * 60 * 1000;
/// After this long without any device acknowledging, a daemon key rotation
/// switches anyway (7.7).
pub const ROTATION_WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// An SSH bootstrap nonce lives this long (6.4).
pub const NONCE_TTL_MS: u64 = 60 * 1000;
/// The most bootstrap nonces outstanding at once (one per connection; the
/// oldest goes first).
pub const NONCES_MAX: usize = 64;
/// `last_seen_ms` is written at most this often per device.
const LAST_SEEN_EVERY_MS: u64 = 60 * 1000;

/// The daemon wall clock (Unix ms); tests move a manual one.
pub type WallClock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The system wall clock.
#[must_use]
pub fn system_clock() -> WallClock {
    Arc::new(crate::persist::now_ms)
}

/// The daemon identity as the registry uses it (`DaemonInfo`,
/// `IdentityRequest2`, invitations, the SSH bootstrap). The daemon should
/// pass the relay's cell (`crate::relay::identity::Identities`), so one key
/// is loaded once; [`StoreKeys`] is the stand-alone form.
pub trait DaemonKeys: Send + Sync {
    /// The identity, loaded or (with `create`) created. Blocks on the key
    /// store: never call it on the actor.
    ///
    /// # Errors
    /// No key store, a locked or failing one, or (without `create`) no
    /// identity yet.
    fn current(&self, create: bool) -> Result<Arc<Identity>, String>;
}

impl DaemonKeys for crate::relay::identity::Identities {
    fn current(&self, create: bool) -> Result<Arc<Identity>, String> {
        self.get(create)
    }
}

/// [`DaemonKeys`] straight over the key store (service `APP_ID`, name
/// `access_log::IDENTITY_NAME`), loaded once.
pub struct StoreKeys {
    store: Option<Arc<dyn KeyStore>>,
    cell: Mutex<Option<Arc<Identity>>>,
}

impl StoreKeys {
    /// Over `store`.
    #[must_use]
    pub fn new(store: Option<Arc<dyn KeyStore>>) -> Self {
        Self {
            store,
            cell: Mutex::new(None),
        }
    }

    /// Forgets the loaded key (after a daemon key switch).
    pub fn reload(&self) {
        *lock(&self.cell) = None;
    }
}

impl std::fmt::Debug for StoreKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreKeys")
            .field("store", &self.store.is_some())
            .finish_non_exhaustive()
    }
}

impl DaemonKeys for StoreKeys {
    fn current(&self, create: bool) -> Result<Arc<Identity>, String> {
        let mut cell = lock(&self.cell);
        if let Some(id) = cell.as_ref() {
            return Ok(Arc::clone(id));
        }
        let store = self
            .store
            .as_ref()
            .ok_or("this daemon has no key store for its identity")?;
        let id = load_identity(&**store, crate::access_log::IDENTITY_NAME, create)?
            .ok_or("this daemon has no identity yet")?;
        let id = Arc::new(id);
        *cell = Some(Arc::clone(&id));
        Ok(id)
    }
}

/// Loads `(APP_ID, name)` from `store`, or creates it with `create`
/// (reading back what the store kept, so a concurrent creator wins).
fn load_identity(
    store: &dyn KeyStore,
    name: &str,
    create: bool,
) -> Result<Option<Identity>, String> {
    let service = crate::access_log::identity_service();
    if create {
        let made = Identity::load_or_create(store, service, name).map_err(|e| format!("{e}"))?;
        return match store.get(service, name) {
            Ok(Some(der)) => {
                let der = Zeroizing::new(der);
                Identity::from_pkcs8(&der)
                    .map(Some)
                    .map_err(|e| format!("{e}"))
            }
            _ => Ok(Some(made)),
        };
    }
    match store.get(service, name).map_err(|e| format!("{e}"))? {
        Some(der) => {
            let der = Zeroizing::new(der);
            Identity::from_pkcs8(&der)
                .map(Some)
                .map_err(|e| format!("{e}"))
        }
        None => Ok(None),
    }
}

/// What the TLS listener tells `DaemonInfo` and invitations (WP-LISTEN
/// provides it).
pub trait ListenInfo: Send + Sync {
    /// The bound address (`ip:port`), when listening.
    fn address(&self) -> Option<String>;
    /// The endpoints an invitation offers (at most 4, `ip:port` or
    /// `[ipv6]:port`).
    fn endpoints(&self) -> Vec<String>;
    /// The listener's failure counters (6.3).
    fn counters(&self) -> DaemonCounters;
}

/// A TLS connection's exporter (`session-tls`'s handle) as an
/// [`ExporterSource`], for `ConnInfo.exporter`.
#[derive(Clone, Debug)]
pub struct TlsExporter(pub crabitty_session_tls::ExporterHandle);

impl ExporterSource for TlsExporter {
    fn exporter(&self, label_suffix: &str, context: Option<&[u8]>) -> Option<[u8; 32]> {
        self.0.exporter(label_suffix, context).ok()
    }
}

/// What the device registry needs.
#[derive(Clone)]
pub struct DeviceOptions {
    /// `<state>/sessiond` (`devices.json`, `install-id`).
    pub sessiond_dir: PathBuf,
    /// The key store (`K_notify`, the device identity, the next daemon
    /// identity).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The daemon identity.
    pub daemon_keys: Arc<dyn DaemonKeys>,
    /// The device identity this (local) daemon holds for its device (13.2;
    /// `None`: loaded or created from the key store at first need).
    pub device_key: Option<Arc<dyn KeySigner>>,
    /// The daemon's name as devices show it (the host label).
    pub daemon_name: String,
    /// This build's version (`DaemonInfo`).
    pub app_version: String,
    /// The access log.
    pub log: Option<Arc<dyn DeviceLog>>,
    /// The TLS listener's facts (LISTEN; `None`: not listening).
    pub listen: Option<Arc<dyn ListenInfo>>,
    /// The wall clock.
    pub clock: WallClock,
    /// How often the expiry and summary timer runs (`None`: no thread;
    /// tests call [`DeviceService::tick`]).
    pub tick: Option<Duration>,
}

impl DeviceOptions {
    /// The defaults for a daemon whose state is `sessiond_dir`: the system
    /// clock, the 60 s timer, the identity straight from `key_store`.
    #[must_use]
    pub fn new(sessiond_dir: PathBuf, key_store: Option<Arc<dyn KeyStore>>) -> Self {
        Self {
            sessiond_dir,
            daemon_keys: Arc::new(StoreKeys::new(key_store.clone())),
            key_store,
            device_key: None,
            daemon_name: String::new(),
            app_version: String::new(),
            log: None,
            listen: None,
            clock: system_clock(),
            tick: Some(EXPIRY_CHECK),
        }
    }
}

impl std::fmt::Debug for DeviceOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceOptions")
            .field("sessiond_dir", &self.sessiond_dir)
            .field("key_store", &self.key_store.is_some())
            .field("daemon_name", &self.daemon_name)
            .finish_non_exhaustive()
    }
}

/// What a revocation leaves to do after the unlock.
struct Revoked {
    /// The device's live broker ticket ids.
    tids: Vec<[u8; 16]>,
    /// Its `K_notify` epoch.
    epoch: u32,
    /// The entry removed (for `device.revoked`, 15).
    entry: DeviceEntry,
}

/// A revocation listener (4.4).
type RevokeFn = Arc<dyn Fn(KeyId) + Send + Sync>;

/// The mutable state, behind one lock.
struct State {
    registry: Registry,
    /// Why `devices.json` was refused (4.2), if it was.
    refused: Option<String>,
    invites: Vec<pairing::Invite>,
    joins: Vec<pairing::JoinSlot>,
    /// SSH bootstrap nonces by connection: `(conn, nonce, expires_ms)`.
    nonces: Vec<(ConnId, Zeroizing<[u8; 32]>, u64)>,
    /// Broker tickets issued in `Paired` per device: `(tid, exp_ms)`.
    tickets: HashMap<KeyId, Vec<([u8; 16], u64)>>,
    /// Pairing proofs refused since the last summary.
    pair_failures: u64,
    /// Pairing proofs refused in all (`DaemonInfo`).
    pair_failures_total: u64,
    last_summary_ms: u64,
}

struct Inner {
    o: DeviceOptions,
    state: Mutex<State>,
    revoke: Mutex<Vec<RevokeFn>>,
    switched: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    paired: Mutex<Vec<PairedFn>>,
    revoked: Mutex<Vec<RevokedFn>>,
    epochs: Mutex<Vec<EpochFn>>,
    join: OnceLock<Arc<dyn JoinSource>>,
    broker: OnceLock<Arc<dyn BrokerPort>>,
    device_key: Mutex<Option<Arc<dyn KeySigner>>>,
    stop: (Mutex<bool>, Condvar),
}

/// The device registry service; implements [`DevicesPort`].
pub struct DeviceService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for DeviceService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.state();
        f.debug_struct("DeviceService")
            .field("devices", &st.registry.devices.len())
            .field("invitations", &st.invites.len())
            .field("refused", &st.refused.is_some())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An error answer.
pub(crate) fn err(code: ErrorCode, message: &str) -> ControlMsg {
    ControlMsg::Error {
        code,
        message: message.into(),
        about: ErrorAbout::Request,
    }
}

/// A refusal inside a registry change (boxed: a `ControlMsg` is large).
pub(crate) type Fail = Box<ControlMsg>;

/// The message of a refusal (for the inherent methods that return text).
fn refusal_text(e: &ControlMsg) -> String {
    match e {
        ControlMsg::Error { message, .. } => message.clone(),
        _ => String::new(),
    }
}

/// A boxed error answer.
pub(crate) fn fail(code: ErrorCode, message: &str) -> Fail {
    Box::new(err(code, message))
}

/// The attach ceiling of a registry role (4.3: admin and read-write map to
/// read-write).
#[must_use]
pub fn ceiling(r: DeviceRole) -> Role {
    match r {
        DeviceRole::ReadOnly => Role::ReadOnly,
        DeviceRole::ReadWrite | DeviceRole::Admin => Role::ReadWrite,
    }
}

/// The `PeerInfo` of a connection authenticated by a registered device
/// (4.3, 5.2): `admin` for an admin device, the ceiling from its role.
/// `kind` and `bridge_addr` come from the connection.
#[must_use]
pub fn device_peer(kind: PeerKind, bridge_addr: Option<String>, e: &DeviceEntry) -> PeerInfo {
    PeerInfo {
        kind,
        admin: e.role == DeviceRole::Admin,
        pid: None,
        uid: None,
        bridge_addr,
        device: Some(DeviceRef {
            key_id: e.key_id().hex(),
        }),
        role_ceiling: ceiling(e.role),
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    }
}

/// Who holds `K_sync` on this machine (11.3): a join wrap of it for an
/// invitation (`(j, wrap)`; `j` goes only into the URI).
pub trait JoinSource: Send + Sync {
    /// The secret `j` and the wrap bound to `inv_id`.
    ///
    /// # Errors
    /// No sync key here, or no randomness.
    fn join_material(
        &self,
        inv_id: &[u8; 16],
    ) -> Result<(crabitty_crypto::zeroize::Zeroizing<[u8; 32]>, Vec<u8>), String>;
}

impl JoinSource for crate::sync::SyncService {
    fn join_material(
        &self,
        inv_id: &[u8; 16],
    ) -> Result<(crabitty_crypto::zeroize::Zeroizing<[u8; 32]>, Vec<u8>), String> {
        crate::sync::SyncService::join_material(self, inv_id)
    }
}

/// What runs after a device paired ([`DeviceService::on_paired`]).
pub type PairedFn = Arc<dyn Fn(&DeviceEntry) + Send + Sync>;

/// Why a device left the registry (`device.revoked`'s `by`, 15; mobile
/// spec 18.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeCause {
    /// `DeviceRevoke` by an admin (or the device itself).
    Revoked,
    /// Its `expires_ms` passed (4.4).
    Expired,
}

impl RevokeCause {
    /// The word event data uses (`by`).
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Revoked => "admin",
            Self::Expired => "expired",
        }
    }
}

/// What runs after the `K_notify` epoch a device is sealed with changed
/// ([`DeviceService::on_notify_epoch`]); the entry carries it.
pub type EpochFn = Arc<dyn Fn(&DeviceEntry) + Send + Sync>;

/// What runs after a device was removed ([`DeviceService::on_revoked`]).
pub type RevokedFn = Arc<dyn Fn(&DeviceEntry, RevokeCause) + Send + Sync>;

/// The role as event data and log text say it.
#[must_use]
pub fn role_word(r: DeviceRole) -> &'static str {
    match r {
        DeviceRole::ReadOnly => "read-only",
        DeviceRole::ReadWrite => "read-write",
        DeviceRole::Admin => "admin",
    }
}

fn rank(r: DeviceRole) -> u8 {
    match r {
        DeviceRole::ReadOnly => 0,
        DeviceRole::ReadWrite => 1,
        DeviceRole::Admin => 2,
    }
}

/// `added_by` / the invitation's creator for a peer: its device key id,
/// or `local` / `ssh`. A shared peer never gets as far as a request that
/// records this (it is no admin); it is named for what it is all the same.
fn who(peer: &PeerInfo) -> String {
    match (&peer.device, peer.kind) {
        (Some(d), _) => d.key_id.clone(),
        (None, PeerKind::Ssh) => "ssh".into(),
        (None, PeerKind::Shared) => "shared".into(),
        (None, PeerKind::Local | PeerKind::Tls | PeerKind::Broker) => "local".into(),
    }
}

/// A peer that is not one of this machine's owner's own connections: a
/// network peer, or another account on the shared socket (which has no
/// device entry, so every rule below that asks for one refuses it).
fn network(p: &PeerInfo) -> bool {
    match p.kind {
        PeerKind::Tls | PeerKind::Broker | PeerKind::Shared => true,
        PeerKind::Local | PeerKind::Ssh => false,
    }
}

/// The `DeviceInfo` of an entry (`this_device`: it is the asker's own).
fn device_info(e: &DeviceEntry, this_device: bool) -> DeviceInfo {
    DeviceInfo {
        key_id: e.key_id().0,
        name: e.name.clone(),
        platform: e.platform,
        role: e.role,
        added_by: e.added_by.clone(),
        added_ms: e.added_ms,
        expires_ms: e.expires_ms,
        last_seen_ms: e.last_seen_ms,
        push: e.push.as_ref().is_some_and(|p| p.enabled),
        this_device,
    }
}

/// A peer's device key id (`DeviceRef.key_id`: 32 lowercase hex digits).
#[must_use]
pub fn peer_key_id(p: &PeerInfo) -> Option<KeyId> {
    let s = p.device.as_ref()?.key_id.as_bytes();
    if s.len() != 32 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = (digit(s[2 * i])? << 4) | digit(s[2 * i + 1])?;
    }
    Some(KeyId(id))
}

/// The `K_notify` key-store name of a device and epoch (4.1).
pub(crate) fn notify_name(device: &KeyId, epoch: u32) -> String {
    format!("pair-{}-{epoch}", device.hex())
}

impl DeviceService {
    /// Loads the registry and starts the expiry timer. A refused
    /// `devices.json` does not fail the start: the service runs refused
    /// (see the module documentation) and the reason is printed once.
    #[must_use]
    pub fn start(o: DeviceOptions) -> Arc<Self> {
        let path = o.sessiond_dir.join(DEVICES_FILE);
        let now = (o.clock)();
        let (mut registry, refused) = match Registry::load(&path) {
            Ok(r) => (r, None),
            Err(e) => {
                let why = e.to_string();
                eprintln!(
                    "{}: the device registry was refused, so the TLS listener and the broker link stay off: {why}",
                    crabitty_brand::SESSION_BINARY_NAME
                );
                (Registry::default(), Some(why))
            }
        };
        // 4.2 (J1): on every load, the burned ids older than a day go.
        registry.prune_burned(now);
        registry.prune_denied(now);
        let tick = o.tick;
        let inner = Arc::new(Inner {
            device_key: Mutex::new(o.device_key.clone()),
            o,
            state: Mutex::new(State {
                registry,
                refused,
                invites: Vec::new(),
                joins: Vec::new(),
                nonces: Vec::new(),
                tickets: HashMap::new(),
                pair_failures: 0,
                pair_failures_total: 0,
                last_summary_ms: now,
            }),
            revoke: Mutex::new(Vec::new()),
            switched: Mutex::new(Vec::new()),
            paired: Mutex::new(Vec::new()),
            revoked: Mutex::new(Vec::new()),
            epochs: Mutex::new(Vec::new()),
            join: OnceLock::new(),
            broker: OnceLock::new(),
            stop: (Mutex::new(false), Condvar::new()),
        });
        if let Some(every) = tick {
            let weak = Arc::downgrade(&inner);
            let spawned = std::thread::Builder::new()
                .name("sessiond-devices".into())
                .spawn(move || timer(&weak, every));
            if let Err(e) = spawned {
                eprintln!(
                    "{}: the device expiry timer did not start: {e}",
                    crabitty_brand::SESSION_BINARY_NAME
                );
            }
        }
        Arc::new(Self { inner })
    }

    /// Stops the timer thread (it also ends when the service is dropped).
    pub fn stop(&self) {
        *lock(&self.inner.stop.0) = true;
        self.inner.stop.1.notify_all();
    }

    /// Joins the broker link (BROKERD): tickets for `Paired` and
    /// invitations, and the deny list on revocation. Set once.
    pub fn set_broker(&self, b: Arc<dyn BrokerPort>) {
        let _ = self.inner.broker.set(b);
    }

    /// Registers what runs after a device paired (15: the daemon raises
    /// `device.paired`). Called on the pairing worker, after the entry is
    /// saved.
    pub fn on_paired(&self, f: PairedFn) {
        lock(&self.inner.paired).push(f);
    }

    /// Registers what runs after a device left the registry, revoked or
    /// expired (15: the daemon raises `device.revoked`). Called outside
    /// the state lock, after the registry is saved.
    pub fn on_revoked(&self, f: RevokedFn) {
        lock(&self.inner.revoked).push(f);
    }

    /// Registers what runs after the `K_notify` epoch a device's notices
    /// and pushes are sealed with changed ([`DeviceEntry::sealing_epoch`];
    /// mobile spec 18.3: the relay re-seals the watch granted to it with
    /// that epoch's key). A new epoch recorded while the previous one
    /// still seals changes nothing and runs nothing; its acknowledgement
    /// does. Called on the thread that recorded the change, after the
    /// registry is saved, outside the state lock.
    pub fn on_notify_epoch(&self, f: EpochFn) {
        lock(&self.inner.epochs).push(f);
    }

    fn fire_revoked(&self, e: &DeviceEntry, cause: RevokeCause) {
        let fs = lock(&self.inner.revoked).clone();
        for f in fs {
            f(e, cause);
        }
    }

    pub(crate) fn fire_paired(&self, e: &DeviceEntry) {
        let fs = lock(&self.inner.paired).clone();
        for f in fs {
            f(e);
        }
    }

    /// Registers what runs after the daemon key switched (7.7): the
    /// listener, the broker link and the relay reload the key.
    pub fn on_daemon_switch(&self, f: Arc<dyn Fn() + Send + Sync>) {
        lock(&self.inner.switched).push(f);
    }

    /// Why `devices.json` was refused (4.2); `Some` keeps the TLS listener
    /// and the broker link off.
    #[must_use]
    pub fn refused(&self) -> Option<String> {
        self.state().refused.clone()
    }

    /// The registry as it is now (a copy).
    #[must_use]
    pub fn registry(&self) -> Registry {
        self.state().registry.clone()
    }

    /// The denied ticket ids with their expiry (8.5), for the broker's deny
    /// list after a reconnection.
    #[must_use]
    pub fn denied_tickets(&self) -> Vec<([u8; 16], u64)> {
        let now = self.now();
        let mut st = self.state();
        st.registry.prune_denied(now);
        st.registry.denied_tickets.clone()
    }

    /// Whether a ticket id is on the daemon's deny list.
    #[must_use]
    pub fn ticket_denied(&self, tid: &[u8; 16]) -> bool {
        let now = self.now();
        self.state()
            .registry
            .denied_tickets
            .iter()
            .any(|(t, e)| *e > now && crabitty_crypto::ct_eq(t, tid))
    }

    /// Whether `id` is a registered, unexpired device.
    #[must_use]
    pub fn is_registered(&self, id: &KeyId) -> bool {
        let now = self.now();
        self.state()
            .registry
            .lookup(id)
            .is_some_and(|e| e.expires_ms.is_none_or(|x| x > now))
    }

    /// Records a device's push target (10.3; `PushTarget`, answered by the
    /// service agent, which cannot write `devices.json` itself). `None`
    /// removes it.
    ///
    /// # Errors
    /// No such device, a relay URL the file refuses (with a credential, or
    /// not a service URL), or the file could not be written.
    pub fn set_push(
        &self,
        id: &KeyId,
        push: Option<crabitty_pairing::PushEntry>,
    ) -> Result<(), String> {
        let mut st = self.state();
        self.mutate(&mut st, |r| {
            let d = r
                .devices
                .iter_mut()
                .find(|d| d.key_id() == *id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "no such device"))?;
            d.push = push;
            Ok(())
        })
        .map_err(|e| refusal_text(&e))?;
        // `mutate` saved what `Registry::save` accepts; a refused URL
        // fails there and nothing changed.
        Ok(())
    }

    /// Records a device's new `K_notify` epoch and when it began (10.2: the
    /// service agent derives the key on the first attach after 30 days and
    /// announces `NotifyEpoch`). Epochs only move forward.
    ///
    /// # Errors
    /// No such device, an epoch not above the current one, or the file.
    pub fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String> {
        let now = self.now();
        let entry = {
            let mut st = self.state();
            self.mutate(&mut st, |r| {
                let d = r
                    .devices
                    .iter_mut()
                    .find(|d| d.key_id() == *id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "no such device"))?;
                if epoch <= d.notify_epoch {
                    return Err(fail(ErrorCode::Invalid, "epochs only move forward"));
                }
                let before = d.sealing_epoch();
                d.notify_epoch = epoch;
                d.epoch_started_ms = now;
                // 10.2 as amended in Phase 7: sealed with the previous
                // epoch until the device acknowledges this one.
                d.epoch_unacked = true;
                Ok((d.clone(), before))
            })
            .map_err(|e| refusal_text(&e))?
        };
        // From an acknowledged epoch the sealing epoch stays where it was:
        // nothing to re-seal, and the announcement does not wait for it.
        let (entry, before) = entry;
        if entry.sealing_epoch() != before {
            self.fire_epoch(&entry);
        }
        Ok(())
    }

    /// Records that a device acknowledged its current `K_notify` epoch
    /// (`NotifyEpochAck`, checked by the caller against this connection's
    /// exporter): from now on it is sealed with that epoch, and the watch
    /// granted to it is re-sealed. `Ok(false)`: not its current epoch, or
    /// already acknowledged (nothing changes).
    ///
    /// # Errors
    /// No such device, or the file.
    pub fn ack_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<bool, String> {
        let entry = {
            let mut st = self.state();
            self.mutate(&mut st, |r| {
                let d = r
                    .devices
                    .iter_mut()
                    .find(|d| d.key_id() == *id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "no such device"))?;
                if epoch != d.notify_epoch || !d.epoch_unacked {
                    return Ok(None);
                }
                let before = d.sealing_epoch();
                d.epoch_unacked = false;
                Ok(Some((d.clone(), before)))
            })
            .map_err(|e| refusal_text(&e))?
        };
        let Some((entry, before)) = entry else {
            return Ok(false);
        };
        if entry.sealing_epoch() != before {
            self.fire_epoch(&entry);
        }
        Ok(true)
    }

    /// Mobile spec 18.3: the watch granted to a device whose sealing epoch
    /// may have changed is re-sealed (off the lock: the relay is another
    /// thread's and the network's).
    fn fire_epoch(&self, entry: &DeviceEntry) {
        let fs = lock(&self.inner.epochs).clone();
        for f in fs {
            f(entry);
        }
    }

    /// The broker routing id (8.3), created (128 random bits) and saved
    /// at first need; with `rotate` always a new one (8.5 `deny_full`,
    /// `devices rotate-route`).
    ///
    /// # Errors
    /// A refused registry file, no randomness, or the file.
    pub fn routing_id(&self, rotate: bool) -> Result<[u8; 16], String> {
        let mut st = self.state();
        if !rotate && let Some(r) = st.registry.routing_id {
            return Ok(r);
        }
        let fresh: [u8; 16] = crabitty_crypto::random().map_err(|e| e.to_string())?;
        self.mutate(&mut st, |r| {
            r.routing_id = Some(fresh);
            Ok(())
        })
        .map_err(|e| refusal_text(&e))?;
        Ok(fresh)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.inner.state)
    }

    fn now(&self) -> u64 {
        (self.inner.o.clock)()
    }

    fn path(&self) -> PathBuf {
        self.inner.o.sessiond_dir.join(DEVICES_FILE)
    }

    fn log(&self, kind: DeviceLogKind, peer: Option<&PeerInfo>, detail: String) {
        if let Some(l) = &self.inner.o.log {
            l.record(DeviceLogRecord {
                time_ms: self.now(),
                kind,
                peer: peer.cloned(),
                detail,
            });
        }
    }

    /// Applies `f` to a copy of the registry, saves the copy and keeps it
    /// only when the save succeeded (memory never runs ahead of the file).
    /// Refused while the file is refused.
    fn mutate<T>(
        &self,
        st: &mut State,
        f: impl FnOnce(&mut Registry) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        if st.refused.is_some() {
            return Err(fail(
                ErrorCode::Failed,
                "the device registry file was refused at start; see the daemon's log",
            ));
        }
        let mut copy = st.registry.clone();
        let t = f(&mut copy)?;
        save(&copy, &self.path())?;
        st.registry = copy;
        Ok(t)
    }

    /// Runs the revocation listeners for `id` (outside the state lock).
    fn fire_revoke(&self, id: KeyId) {
        let fs: Vec<RevokeFn> = lock(&self.inner.revoke).clone();
        for f in fs {
            f(id);
        }
    }

    fn broker(&self) -> Option<&Arc<dyn BrokerPort>> {
        self.inner.broker.get()
    }

    /// The sync key's holder on this machine (7.5, 11.3; J3): with it, an
    /// invitation with `join` carries `&j=` and its wrap is deposited at
    /// once. Without it a client deposits with `JoinDeposit` itself.
    pub fn set_join_source(&self, s: Arc<dyn JoinSource>) {
        let _ = self.inner.join.set(s);
    }

    pub(crate) fn join_source(&self) -> Option<&Arc<dyn JoinSource>> {
        self.inner.join.get()
    }

    /// A broker ticket for a device when the daemon has a registration,
    /// remembered so a revocation can deny it (8.4, 8.5). Call it without
    /// the state lock (the broker port is another package's).
    fn ticket_for(&self, id: &KeyId) -> Option<Vec<u8>> {
        let b = self.broker()?;
        if !matches!(b.state(), BrokerState::Registered { .. }) {
            return None;
        }
        let (t, _) = b.ticket(id)?;
        let now = self.now();
        let mut st = self.state();
        let list = st.tickets.entry(*id).or_default();
        list.retain(|(_, e)| *e > now);
        list.push((t.ticket_id, t.exp_ms));
        Some(t.to_bytes().to_vec())
    }

    /// What a revocation does after the state lock is released (4.4): the
    /// broker's deny list and the `K_notify` purge (another package's port
    /// and the key store, which may block on a locked keyring).
    fn finish_revoke(&self, id: &KeyId, done: Revoked) {
        if !done.tids.is_empty()
            && let Some(b) = self.broker()
        {
            b.deny(done.tids);
        }
        if let Some(store) = &self.inner.o.key_store {
            let service = crate::relay::watch_key_service();
            for e in [done.epoch, done.epoch.saturating_sub(1)] {
                let _ = store.delete(&service, &notify_name(id, e));
            }
        }
    }

    /// The device identity this daemon holds for its device (13.2).
    fn device_signer(&self) -> Result<Arc<dyn KeySigner>, String> {
        let mut cell = lock(&self.inner.device_key);
        if let Some(k) = cell.as_ref() {
            return Ok(Arc::clone(k));
        }
        let store = self
            .inner
            .o
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store for the device identity")?;
        let id = load_identity(&**store, DEVICE_IDENTITY_NAME, true)?
            .ok_or("the device identity could not be created")?;
        let k: Arc<dyn KeySigner> = Arc::new(id);
        *cell = Some(Arc::clone(&k));
        Ok(k)
    }

    /// Whether `peer` may make an admin request: a local or SSH admin, or
    /// a network peer whose device is admin in the registry **now** (a role
    /// lowered while connected counts at once; the actor checks the
    /// connection's `PeerInfo` before this).
    fn is_admin(&self, st: &State, peer: &PeerInfo) -> bool {
        if !peer.admin || peer.role_ceiling != Role::ReadWrite {
            return false;
        }
        if !network(peer) {
            return true;
        }
        self.current_entry(st, peer)
            .is_some_and(|e| e.role == DeviceRole::Admin)
    }

    /// The registry entry of a network peer's device, if it is still
    /// registered and unexpired.
    fn current_entry<'a>(&self, st: &'a State, peer: &PeerInfo) -> Option<&'a DeviceEntry> {
        let id = peer_key_id(peer)?;
        let now = self.now();
        st.registry
            .lookup(&id)
            .filter(|e| e.expires_ms.is_none_or(|x| x > now))
    }

    // ------------------------------------------------------------- timer

    /// The periodic work (every 60 s in the daemon): expired devices are
    /// revoked (4.4), and pairing failures summarised every 10 minutes
    /// when non-zero (6.3). Tests call it with a moved clock.
    pub fn tick(&self) {
        let now = self.now();
        let mut expired = Vec::new();
        let mut summary = None;
        {
            let mut st = self.state();
            if st.refused.is_none() {
                let gone: Vec<KeyId> = st
                    .registry
                    .devices
                    .iter()
                    .filter(|e| e.expires_ms.is_some_and(|x| x <= now))
                    .map(DeviceEntry::key_id)
                    .collect();
                for id in gone {
                    if let Ok(r) = self.revoke_locked(&mut st, &id) {
                        expired.push((id, r));
                    }
                }
            }
            st.invites.retain(|i| i.expires_ms > now);
            st.joins.retain(|j| j.live(now));
            st.nonces.retain(|(_, _, e)| *e > now);
            if now.saturating_sub(st.last_summary_ms) >= SUMMARY_EVERY_MS {
                if st.pair_failures > 0 {
                    summary = Some(st.pair_failures);
                }
                st.pair_failures = 0;
                st.last_summary_ms = now;
            }
        }
        for (id, r) in expired {
            let entry = r.entry.clone();
            self.finish_revoke(&id, r);
            self.log(
                DeviceLogKind::Revoke,
                None,
                format!("{} (expired)", id.hex()),
            );
            self.fire_revoke(id);
            self.fire_revoked(&entry, RevokeCause::Expired);
        }
        if let Some(n) = summary {
            self.log(
                DeviceLogKind::AuthFailureSummary,
                None,
                format!("pairing proofs refused: {n}"),
            );
        }
    }

    // --------------------------------------------------------- requests

    fn devices_list(&self, peer: &PeerInfo) -> ControlMsg {
        let st = self.state();
        let own = peer_key_id(peer);
        let admin = self.is_admin(&st, peer);
        let devices = st
            .registry
            .devices
            .iter()
            .filter(|e| admin || own.is_some_and(|o| o == e.key_id()))
            .map(|e| device_info(e, own.is_some_and(|o| o == e.key_id())))
            .collect();
        ControlMsg::Devices { devices }
    }

    /// `DeviceLeave` (mobile spec 18.2): a paired device removes itself,
    /// handled as a revocation of the sender by itself (4.4): the entry
    /// and with it its push target go, its live broker tickets are
    /// denied, its `K_notify` entries are deleted, the revocation
    /// listeners run (the actor closes the device's connections other
    /// than the one asking before this returns), and the access log gets
    /// a `device_leave` record. `device.revoked` is not raised: the actor
    /// raises `device.left` instead.
    ///
    /// The answer to the actor (never sent as is): `Devices` with the
    /// removed entry, so the actor has its name for `device.left`; it
    /// writes `Done` to the device and then closes that connection.
    /// Local and SSH peers: `Error{Invalid, "not a paired device"}`.
    fn device_leave(&self, peer: &PeerInfo) -> ControlMsg {
        let Some(id) = peer_key_id(peer).filter(|_| network(peer)) else {
            return err(ErrorCode::Invalid, "not a paired device");
        };
        let r = {
            let mut st = self.state();
            self.revoke_locked(&mut st, &id)
        };
        match r {
            Ok(done) => {
                let entry = done.entry.clone();
                self.finish_revoke(&id, done);
                self.log(
                    DeviceLogKind::DeviceLeave,
                    Some(peer),
                    format!("{} (left)", id.hex()),
                );
                self.fire_revoke(id);
                ControlMsg::Devices {
                    devices: vec![device_info(&entry, true)],
                }
            }
            Err(e) => *e,
        }
    }

    fn device_add(
        &self,
        peer: &PeerInfo,
        public: &[u8],
        name: &str,
        platform: Platform,
        role: DeviceRole,
    ) -> ControlMsg {
        let Ok(key) = PublicKey::from_sec1(public) else {
            return err(ErrorCode::Invalid, "the device key is not a P-256 point");
        };
        let now = self.now();
        let e = DeviceEntry {
            key,
            name: sanitize(name, NAME_MAX),
            platform,
            role,
            added_by: who(peer),
            added_ms: now,
            expires_ms: None,
            last_seen_ms: None,
            install_id: [0; 16],
            notify_epoch: 0,
            epoch_started_ms: now,
            epoch_unacked: false,
            push: None,
            next_key: None,
        };
        let id = e.key_id();
        let detail = format!("{} {} by {}", id.hex(), role_word(role), e.added_by);
        let fired = e.clone();
        let mut st = self.state();
        let r = self.mutate(&mut st, |r| {
            if r.lookup(&id).is_some() {
                return Err(fail(ErrorCode::Exists, "that device is already registered"));
            }
            r.add(e)
                .map_err(|_| fail(ErrorCode::Limit, "the registry is full (64 devices)"))
        });
        drop(st);
        match r {
            Ok(()) => {
                self.log(DeviceLogKind::Pair, Some(peer), detail);
                // `device.paired` (15), as for the other ways in.
                self.fire_paired(&fired);
                ControlMsg::Done
            }
            Err(e) => *e,
        }
    }

    fn device_set(
        &self,
        peer: &PeerInfo,
        key_id: [u8; 16],
        name: Option<String>,
        role: Option<DeviceRole>,
        expires_ms: Option<Option<u64>>,
    ) -> ControlMsg {
        let id = KeyId(key_id);
        let now = self.now();
        let mut st = self.state();
        let r = self.mutate(&mut st, |r| {
            let d = r
                .devices
                .iter_mut()
                .find(|d| d.key_id() == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "no such device"))?;
            let mut changed = Vec::new();
            let mut close = false;
            if let Some(n) = &name {
                d.name = sanitize(n, NAME_MAX);
                changed.push("name".to_owned());
            }
            if let Some(new) = role {
                if rank(new) < rank(d.role) {
                    close = true;
                }
                changed.push(format!("role {} -> {}", role_word(d.role), role_word(new)));
                d.role = new;
            }
            if let Some(x) = expires_ms {
                if x.is_some_and(|x| x <= now) {
                    close = true;
                }
                d.expires_ms = x;
                changed.push(match x {
                    Some(x) => format!("expires {x}"),
                    None => "no expiry".into(),
                });
            }
            Ok((changed, close))
        });
        drop(st);
        match r {
            Ok((changed, close)) => {
                if !changed.is_empty() {
                    self.log(
                        DeviceLogKind::RoleChange,
                        Some(peer),
                        format!("{}: {}", id.hex(), changed.join(", ")),
                    );
                }
                // A lowered role or a past expiry takes effect on live
                // connections too: they close, and a reconnection gets the
                // registry's new ceiling (or none).
                if close {
                    self.fire_revoke(id);
                }
                ControlMsg::Done
            }
            Err(e) => *e,
        }
    }

    /// Removes a device and everything held for it (4.4), with the state
    /// locked; the caller runs [`Self::finish_revoke`], logs and runs the
    /// listeners after unlocking.
    fn revoke_locked(&self, st: &mut State, id: &KeyId) -> Result<Revoked, Fail> {
        let now = self.now();
        let tickets: Vec<([u8; 16], u64)> = st
            .tickets
            .get(id)
            .map(|l| l.iter().copied().filter(|(_, e)| *e > now).collect())
            .unwrap_or_default();
        let entry = self.mutate(st, |r| {
            let e = r
                .remove(id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "no such device"))?;
            if let Some(d) = &mut r.daemon_rotation {
                d.acked.retain(|a| a != id);
            }
            for (tid, exp) in &tickets {
                // A full deny list is reported, never silently ignored;
                // the device's sessions close anyway (8.5).
                if r.deny_ticket(*tid, *exp, now).is_err() {
                    eprintln!(
                        "{}: devices: the ticket deny list is full",
                        crabitty_brand::SESSION_BINARY_NAME
                    );
                }
            }
            Ok(e)
        })?;
        st.tickets.remove(id);
        st.joins.retain(|j| j.paired_by() != Some(*id));
        // Stop sealing for it: its `K_notify` entries go (4.4), after the
        // unlock.
        Ok(Revoked {
            tids: tickets.iter().map(|(t, _)| *t).collect(),
            epoch: entry.notify_epoch,
            entry,
        })
    }

    fn device_revoke(&self, peer: &PeerInfo, key_id: [u8; 16]) -> ControlMsg {
        let id = KeyId(key_id);
        let r = {
            let mut st = self.state();
            self.revoke_locked(&mut st, &id)
        };
        match r {
            Ok(done) => {
                let entry = done.entry.clone();
                self.finish_revoke(&id, done);
                self.log(DeviceLogKind::Revoke, Some(peer), id.hex());
                // Before the answer: the actor closes every connection of
                // that key (4.4).
                self.fire_revoke(id);
                self.fire_revoked(&entry, RevokeCause::Revoked);
                ControlMsg::Done
            }
            Err(e) => *e,
        }
    }

    fn enroll_nonce(&self, peer: &PeerInfo, conn: ConnId) -> ControlMsg {
        if !matches!(peer.kind, PeerKind::Local | PeerKind::Ssh) || !peer.admin {
            return err(ErrorCode::Forbidden, "not over a network connection");
        }
        // The client reads the daemon key id from `ServerHello`; make sure
        // the identity exists before the device signs over its id.
        if let Err(e) = self.inner.o.daemon_keys.current(true) {
            return err(ErrorCode::Failed, &format!("daemon identity: {e}"));
        }
        let Ok(nonce) = crabitty_crypto::random::<32>() else {
            return err(ErrorCode::Failed, "no random source");
        };
        let now = self.now();
        let mut st = self.state();
        st.nonces.retain(|(c, _, e)| *c != conn && *e > now);
        if st.nonces.len() >= NONCES_MAX {
            st.nonces.remove(0);
        }
        st.nonces
            .push((conn, Zeroizing::new(nonce), now + NONCE_TTL_MS));
        ControlMsg::Nonce { nonce }
    }

    #[allow(clippy::too_many_arguments)]
    fn enroll_over_ssh(
        &self,
        peer: &PeerInfo,
        conn: ConnId,
        public: &[u8],
        name: &str,
        platform: Platform,
        install_id: [u8; 16],
        sig: &[u8],
    ) -> ControlMsg {
        // The actor refuses network peers too (6.6); this check does not
        // rely on it.
        if !matches!(peer.kind, PeerKind::Local | PeerKind::Ssh) || !peer.admin {
            return err(ErrorCode::Forbidden, "not over a network connection");
        }
        let now = self.now();
        // Single use: the nonce goes whatever the outcome.
        let nonce = {
            let mut st = self.state();
            let i = st.nonces.iter().position(|(c, _, _)| *c == conn);
            i.map(|i| st.nonces.remove(i))
        };
        let Some((_, nonce, exp)) = nonce.filter(|(_, _, e)| *e > now) else {
            return err(
                ErrorCode::Forbidden,
                "no live enrolment nonce on this connection",
            );
        };
        let Ok(key) = PublicKey::from_sec1(public) else {
            return err(ErrorCode::Invalid, "the device key is not a P-256 point");
        };
        let _ = exp;
        let daemon = match self.inner.o.daemon_keys.current(false) {
            Ok(d) => d,
            Err(e) => return err(ErrorCode::Failed, &format!("daemon identity: {e}")),
        };
        if !crabitty_pairing::enroll_ssh_verify(&nonce, &daemon.key_id(), &key, sig) {
            return err(
                ErrorCode::Forbidden,
                "the enrolment signature does not verify",
            );
        }
        let id = key.key_id();
        let e = DeviceEntry {
            key,
            name: sanitize(name, NAME_MAX),
            platform,
            // Whoever can SSH in as this user owns the daemon (7.4).
            role: DeviceRole::Admin,
            added_by: if peer.kind == PeerKind::Ssh {
                "ssh".into()
            } else {
                "local".into()
            },
            added_ms: now,
            expires_ms: None,
            last_seen_ms: None,
            install_id,
            // No exporter over SSH, so no `K_notify` (wave-2 notes).
            notify_epoch: 0,
            epoch_started_ms: now,
            epoch_unacked: false,
            push: None,
            next_key: None,
        };
        let added_by = e.added_by.clone();
        let fired = e.clone();
        let mut st = self.state();
        let r = self.mutate(&mut st, |r| {
            // Enrolling a key again replaces its entry (it is admin either
            // way).
            r.remove(&id);
            r.add(e)
                .map_err(|_| fail(ErrorCode::Limit, "the registry is full (64 devices)"))
        });
        if let Err(e) = r {
            return *e;
        }
        drop(st);
        let ticket = self.ticket_for(&id);
        self.log(
            DeviceLogKind::Pair,
            Some(peer),
            format!("{} admin by {added_by}", id.hex()),
        );
        self.fire_paired(&fired);
        ControlMsg::Paired {
            role: DeviceRole::Admin,
            daemon_name: sanitize(&self.inner.o.daemon_name, HOST_LABEL_MAX),
            notify_epoch: 0,
            ticket,
        }
    }

    fn device_proof(&self, peer: &PeerInfo, purpose: ProofPurpose) -> ControlMsg {
        if peer.kind != PeerKind::Local || !peer.admin {
            return err(ErrorCode::Forbidden, "only from this machine's own clients");
        }
        let ProofPurpose::EnrollSsh {
            nonce,
            daemon_key_id,
        } = purpose;
        let k = match self.device_signer() {
            Ok(k) => k,
            Err(e) => return err(ErrorCode::Failed, &format!("device identity: {e}")),
        };
        // The signed bytes are built here from the typed fields: never an
        // oracle for arbitrary data (7.4).
        let m = crabitty_pairing::enroll_ssh_message(&nonce, &KeyId(daemon_key_id), &k.public());
        match k.sign(&m) {
            Ok(sig) => ControlMsg::Proof {
                device_key: k.public().sec1().to_vec(),
                sig: sig.to_vec(),
            },
            Err(e) => err(ErrorCode::Failed, &format!("device identity: {e}")),
        }
    }

    fn identity_request(&self, which: IdentityWhich) -> ControlMsg {
        let r = match which {
            IdentityWhich::Daemon => self
                .inner
                .o
                .daemon_keys
                .current(true)
                .map(|k| (k.key_id(), k.public())),
            IdentityWhich::Device => self.device_signer().map(|k| (k.key_id(), k.public())),
        };
        match r {
            Ok((id, public)) => ControlMsg::IdentityKey {
                key_id: id.0,
                public: public.sec1().to_vec(),
            },
            Err(e) => err(ErrorCode::Failed, &format!("identity: {e}")),
        }
    }

    fn daemon_info(&self, peer: &PeerInfo) -> ControlMsg {
        let o = &self.inner.o;
        let install_id = match crabitty_grant::install_id(&o.sessiond_dir.join(INSTALL_ID_FILE)) {
            Ok(id) => id,
            Err(e) => {
                eprintln!(
                    "{}: devices: the install id: {e}",
                    crabitty_brand::SESSION_BINARY_NAME
                );
                [0; 16]
            }
        };
        let daemon_key_id = o.daemon_keys.current(false).ok().map(|k| k.key_id().0);
        let (admin, failures) = {
            let st = self.state();
            (self.is_admin(&st, peer), st.pair_failures_total)
        };
        let (listen, broker, counters) = if admin {
            let mut c = o.listen.as_ref().map(|l| l.counters()).unwrap_or_default();
            c.auth_failures = c.auth_failures.saturating_add(failures);
            // The brokered path's counters too (6.3; J3).
            if let Some(b) = self.broker().map(|b| b.counters()) {
                c.auth_failures = c.auth_failures.saturating_add(b.auth_failures);
                c.rate_limited = c.rate_limited.saturating_add(b.rate_limited);
                c.unpaired_closed = c.unpaired_closed.saturating_add(b.unpaired_closed);
            }
            (
                o.listen
                    .as_ref()
                    .and_then(|l| l.address())
                    .map(|a| sanitize(&a, HOST_LABEL_MAX)),
                Some(self.broker().map_or(BrokerState::Off, |b| b.state())),
                Some(c),
            )
        } else {
            (None, None, None)
        };
        ControlMsg::DaemonInfoReply {
            app_version: sanitize(&o.app_version, NAME_MAX),
            daemon_key_id,
            install_id,
            listen,
            broker,
            counters,
        }
    }

    // ------------------------------------------------------ rotations

    /// `RotateDeviceKey` (7.7): the new key's signature over the daemon key
    /// id, the old key id, the new point and this connection's `rotate v1`
    /// exporter; the entry keeps its role and history.
    fn rotate_device_key(
        &self,
        peer: &PeerInfo,
        new_public: &[u8],
        sig_new: &[u8],
        tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg {
        let Some(old) = peer_key_id(peer).filter(|_| network(peer)) else {
            return err(ErrorCode::Forbidden, "only a paired device, for itself");
        };
        let Some(exporter) =
            tls.and_then(|t| t.exporter(crabitty_crypto::context::exporter::ROTATE, None))
        else {
            return err(
                ErrorCode::Forbidden,
                "only over the device's TLS connection",
            );
        };
        let Ok(new) = PublicKey::from_sec1(new_public) else {
            return err(ErrorCode::Invalid, "the new key is not a P-256 point");
        };
        let daemon = match self.inner.o.daemon_keys.current(false) {
            Ok(d) => d,
            Err(e) => return err(ErrorCode::Failed, &format!("daemon identity: {e}")),
        };
        if !crabitty_pairing::rotate_device_verify(&daemon.key_id(), &old, &new, &exporter, sig_new)
        {
            return err(
                ErrorCode::Forbidden,
                "the rotation signature does not verify",
            );
        }
        let new_id = new.key_id();
        let mut st = self.state();
        if self.current_entry(&st, peer).is_none() {
            return err(ErrorCode::Forbidden, "this device is not registered");
        }
        let epoch = match self.mutate(&mut st, |r| {
            let epoch = r.lookup(&old).map_or(0, |e| e.notify_epoch);
            r.rotate_key(&old, new)
                .map_err(|_| fail(ErrorCode::Exists, "the new key is already registered"))?;
            Ok(epoch)
        }) {
            Ok(e) => e,
            Err(e) => return *e,
        };
        if let Some(t) = st.tickets.remove(&old) {
            st.tickets.insert(new_id, t);
        }
        drop(st);
        // `K_notify` is named by the device key id: move it (4.1).
        if let Some(store) = &self.inner.o.key_store {
            let service = crate::relay::watch_key_service();
            for e in [epoch, epoch.saturating_sub(1)] {
                if let Ok(Some(k)) = store.get(&service, &notify_name(&old, e)) {
                    let k = Zeroizing::new(k);
                    if store.put(&service, &notify_name(&new_id, e), &k).is_ok() {
                        let _ = store.delete(&service, &notify_name(&old, e));
                    }
                }
            }
        }
        self.log(
            DeviceLogKind::DeviceKeyRotate,
            Some(peer),
            format!("{} -> {}", old.hex(), new_id.hex()),
        );
        ControlMsg::Done
    }

    /// Starts a daemon key rotation (7.7; `devices rotate-daemon-key`):
    /// creates `sessiond-identity-next` and records the announcement.
    /// Returns the next key's id.
    ///
    /// # Errors
    /// The key store, the registry file, or a rotation already running.
    pub fn rotate_daemon_begin(&self) -> Result<KeyId, String> {
        let store = self
            .inner
            .o
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store")?;
        let current = self.inner.o.daemon_keys.current(true)?;
        let next = load_identity(&**store, NEXT_IDENTITY_NAME, true)?
            .ok_or("the next identity could not be created")?;
        if next.key_id() == current.key_id() {
            return Err("the next identity equals the current one".into());
        }
        let next_id = next.key_id();
        let now = self.now();
        let mut st = self.state();
        self.mutate(&mut st, |r| {
            if let Some(d) = &r.daemon_rotation
                && d.next_key_id != next_id
            {
                return Err(fail(ErrorCode::Exists, "a rotation is already running"));
            }
            // Asking again for the same next key keeps the announcement
            // and the acknowledgements so far.
            if r.daemon_rotation.is_none() {
                r.daemon_rotation = Some(crabitty_pairing::DaemonRotation {
                    next_key_id: next_id,
                    announced_ms: now,
                    acked: Vec::new(),
                });
            }
            Ok(())
        })
        .map_err(|e| match *e {
            ControlMsg::Error { message, .. } => message,
            _ => String::new(),
        })?;
        drop(st);
        self.log(
            DeviceLogKind::DaemonKeyRotate,
            None,
            format!("announced {} -> {}", current.key_id().hex(), next_id.hex()),
        );
        Ok(next_id)
    }

    /// The `DaemonRotation` message to send to each device as it connects
    /// (7.7), both keys signing; `None` without a rotation in progress.
    #[must_use]
    pub fn daemon_rotation_message(&self) -> Option<ControlMsg> {
        let rot = self.state().registry.daemon_rotation.clone()?;
        let store = self.inner.o.key_store.as_ref()?;
        let current = self.inner.o.daemon_keys.current(false).ok()?;
        let next = load_identity(&**store, NEXT_IDENTITY_NAME, false).ok()??;
        if next.key_id() != rot.next_key_id {
            return None;
        }
        let m = crabitty_pairing::rotate_daemon_message(&current.key_id(), &next.key_id());
        let sig_old = KeySigner::sign(&*current, &m).ok()?;
        let sig_next = KeySigner::sign(&next, &m).ok()?;
        Some(ControlMsg::DaemonRotation {
            next_public: next.public().sec1().to_vec(),
            sig_old: sig_old.to_vec(),
            sig_next: sig_next.to_vec(),
        })
    }

    fn rotation_ack(&self, peer: &PeerInfo, next_key_id: [u8; 16]) -> ControlMsg {
        let Some(dev) = peer_key_id(peer) else {
            return err(ErrorCode::Forbidden, "only a paired device, for itself");
        };
        let mut st = self.state();
        let Some(rot) = st.registry.daemon_rotation.clone() else {
            return err(ErrorCode::NotFound, "no daemon key rotation is running");
        };
        if !crabitty_crypto::ct_eq(&rot.next_key_id.0, &next_key_id) {
            return err(ErrorCode::Invalid, "not the announced key");
        }
        if st.registry.lookup(&dev).is_none() {
            return err(ErrorCode::Forbidden, "this device is not registered");
        }
        // Recorded in `devices.json` (J2), so a restart does not ask again.
        let r = self.mutate(&mut st, |r| {
            if let Some(d) = &mut r.daemon_rotation
                && !d.acked.contains(&dev)
            {
                d.acked.push(dev);
            }
            Ok(())
        });
        match r {
            Ok(()) => ControlMsg::Done,
            Err(e) => *e,
        }
    }

    /// Whether the daemon key rotation may switch now (7.7): every
    /// registered device acknowledged, or the 30-day window passed.
    #[must_use]
    pub fn daemon_rotation_due(&self) -> bool {
        let now = self.now();
        let st = self.state();
        let Some(rot) = &st.registry.daemon_rotation else {
            return false;
        };
        now.saturating_sub(rot.announced_ms) >= ROTATION_WINDOW_MS
            || st
                .registry
                .devices
                .iter()
                .all(|d| rot.acked.contains(&d.key_id()))
    }

    /// Switches to the next daemon key (7.7): it replaces
    /// `sessiond-identity` in the key store, the rotation record goes, and
    /// the [`on_daemon_switch`](Self::on_daemon_switch) listeners reload.
    /// Devices that missed the window fail closed ("daemon key changed").
    ///
    /// # Errors
    /// No rotation, the key store or the registry file.
    pub fn rotate_daemon_switch(&self) -> Result<KeyId, String> {
        let store = self
            .inner
            .o
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store")?;
        let rot = self
            .state()
            .registry
            .daemon_rotation
            .clone()
            .ok_or("no daemon key rotation is running")?;
        let next = load_identity(&**store, NEXT_IDENTITY_NAME, false)?
            .ok_or("the next identity is missing")?;
        if next.key_id() != rot.next_key_id {
            return Err("the next identity does not match the announcement".into());
        }
        let service = crate::access_log::identity_service();
        let der = Zeroizing::new(next.pkcs8());
        store
            .put(service, crate::access_log::IDENTITY_NAME, &der)
            .map_err(|e| format!("{e}"))?;
        {
            let mut st = self.state();
            self.mutate(&mut st, |r| {
                r.daemon_rotation = None;
                Ok(())
            })
            .map_err(|_| "the registry file could not be written".to_owned())?;
        }
        let _ = store.delete(service, NEXT_IDENTITY_NAME);
        let fs: Vec<_> = lock(&self.inner.switched).clone();
        for f in fs {
            f();
        }
        self.log(
            DeviceLogKind::DaemonKeyRotate,
            None,
            format!("switched to {}", rot.next_key_id.hex()),
        );
        Ok(rot.next_key_id)
    }
}

/// Saves `r` to `path`, as an error answer when it fails.
fn save(r: &Registry, path: &Path) -> Result<(), Fail> {
    r.save(path).map_err(|e| {
        eprintln!(
            "{}: devices: cannot write the registry: {e}",
            crabitty_brand::SESSION_BINARY_NAME
        );
        fail(
            ErrorCode::Failed,
            "the device registry could not be written",
        )
    })
}

/// The timer thread: [`DeviceService::tick`] every `every` until the
/// service stops or is dropped.
fn timer(weak: &Weak<Inner>, every: Duration) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        {
            let (m, cv) = &inner.stop;
            let stopped = lock(m);
            let (stopped, _) = cv
                .wait_timeout_while(stopped, every, |s| !*s)
                .unwrap_or_else(PoisonError::into_inner);
            if *stopped {
                return;
            }
        }
        DeviceService { inner }.tick();
    }
}

/// The broker link's routing id lives in `devices.json` (8.3), which only
/// the registry writes (27.4).
impl crate::broker::RoutingIds for DeviceService {
    fn routing_id(&self) -> Result<[u8; 16], String> {
        DeviceService::routing_id(self, false)
    }

    fn rotate_routing_id(&self) -> Result<[u8; 16], String> {
        DeviceService::routing_id(self, true)
    }
}

impl DevicesPort for DeviceService {
    fn lookup(&self, key: &PublicKey) -> Option<(Role, bool)> {
        let id = key.key_id();
        let now = self.now();
        let mut st = self.state();
        if st.refused.is_some() {
            return None;
        }
        let e = st.registry.lookup(&id)?;
        // An expired guest is treated as revoked at the next check (4.4).
        if e.expires_ms.is_some_and(|x| x <= now) {
            return None;
        }
        let answer = (ceiling(e.role), e.role == DeviceRole::Admin);
        if e.last_seen_ms
            .is_none_or(|s| now.saturating_sub(s) >= LAST_SEEN_EVERY_MS)
        {
            // Best effort: a failed write only loses the time.
            let _ = self.mutate(&mut st, |r| {
                if let Some(d) = r.devices.iter_mut().find(|d| d.key_id() == id) {
                    d.last_seen_ms = Some(now);
                }
                Ok(())
            });
        }
        Some(answer)
    }

    fn answer(
        &self,
        peer: &PeerInfo,
        conn: ConnId,
        c: ControlMsg,
        tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg {
        use ControlMsg as C;
        // The unpaired path needs the key the handshake proved
        // (`DeviceService::pair`); never answered here.
        if matches!(c, C::PairRequest { .. }) {
            return err(ErrorCode::Forbidden, "pairing refused");
        }
        // A network peer must still be registered: a revoked device's
        // request still in flight is refused here too.
        if network(peer) && self.current_entry(&self.state(), peer).is_none() {
            return err(ErrorCode::Forbidden, "this device is not registered");
        }
        let admin_kind = matches!(
            c,
            C::InviteCreate { .. }
                | C::InviteCancel { .. }
                | C::JoinDeposit { .. }
                | C::DeviceAdd { .. }
                | C::DeviceProof { .. }
                | C::DeviceSet { .. }
                | C::DeviceRevoke { .. }
                | C::IdentityRequest2 { .. }
        );
        if admin_kind && !self.is_admin(&self.state(), peer) {
            return err(ErrorCode::Forbidden, "an admin request");
        }
        match c {
            C::InviteCreate {
                role,
                ttl_s,
                via,
                join,
            } => self.invite_create(peer, role, ttl_s, via, join),
            C::InviteCancel { inv_id } => self.invite_cancel(peer, inv_id),
            C::JoinDeposit { inv_id, wrap } => self.join_deposit(inv_id, wrap),
            C::JoinFetch { inv_id } => self.join_fetch(peer, inv_id, tls),
            C::DeviceAdd {
                public,
                name,
                platform,
                role,
            } => self.device_add(peer, &public, &name, platform, role),
            C::DeviceProof { purpose } => self.device_proof(peer, purpose),
            C::DevicesList => self.devices_list(peer),
            C::DeviceSet {
                key_id,
                name,
                role,
                expires_ms,
            } => self.device_set(peer, key_id, name, role, expires_ms),
            C::DeviceRevoke { key_id } => self.device_revoke(peer, key_id),
            C::DeviceLeave => self.device_leave(peer),
            C::EnrollNonce => self.enroll_nonce(peer, conn),
            C::EnrollOverSsh {
                public,
                name,
                platform,
                install_id,
                sig,
            } => self.enroll_over_ssh(peer, conn, &public, &name, platform, install_id, &sig),
            C::RotateDeviceKey {
                new_public,
                sig_new,
            } => self.rotate_device_key(peer, &new_public, &sig_new, tls),
            C::RotationAck { next_key_id } => self.rotation_ack(peer, next_key_id),
            C::IdentityRequest2 { which } => self.identity_request(which),
            C::DaemonInfo => self.daemon_info(peer),
            _ => err(ErrorCode::Invalid, "not a device request"),
        }
    }

    fn on_revoke(&self, f: Box<dyn Fn(KeyId) + Send + Sync>) {
        lock(&self.inner.revoke).push(Arc::from(f));
    }

    fn pair(
        &self,
        key: &PublicKey,
        peer: &PeerInfo,
        c: ControlMsg,
        tls: &dyn ExporterSource,
    ) -> (ControlMsg, Option<PeerInfo>) {
        DeviceService::pair(self, key, peer, c, tls)
    }

    fn refused(&self) -> Option<String> {
        DeviceService::refused(self)
    }

    fn registered(&self, id: &KeyId) -> bool {
        self.is_registered(id)
    }

    fn device_name(&self, id: &KeyId) -> Option<String> {
        self.state().registry.lookup(id).map(|e| e.name.clone())
    }

    fn denied_tickets(&self) -> Vec<([u8; 16], u64)> {
        DeviceService::denied_tickets(self)
    }

    fn daemon_rotation(&self) -> Option<ControlMsg> {
        self.daemon_rotation_message()
    }

    fn set_push(
        &self,
        id: &KeyId,
        push: Option<crabitty_pairing::PushEntry>,
    ) -> Result<(), String> {
        DeviceService::set_push(self, id, push)
    }

    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String> {
        DeviceService::set_notify_epoch(self, id, epoch)
    }

    fn rotate_daemon(&self, step: crabitty_session_proto::msg::RotationStep) -> ControlMsg {
        self.rotate_daemon_step(step)
    }
}

impl DeviceService {
    /// The daemon key rotation's state (`DaemonKeyRotation`, 7.7).
    fn rotation_status(&self) -> ControlMsg {
        let current = match self.inner.o.daemon_keys.current(true) {
            Ok(k) => k.key_id().0,
            Err(e) => return err(ErrorCode::Failed, &format!("identity: {e}")),
        };
        let due = self.daemon_rotation_due();
        let st = self.state();
        let rot = st.registry.daemon_rotation.as_ref();
        let devices = &st.registry.devices;
        let acked = rot.map_or(0, |r| {
            devices
                .iter()
                .filter(|d| r.acked.contains(&d.key_id()))
                .count()
        });
        ControlMsg::DaemonKeyRotation {
            current_key_id: current,
            next_key_id: rot.map(|r| r.next_key_id.0),
            announced_ms: rot.map(|r| r.announced_ms),
            acked: u32::try_from(acked).unwrap_or(u32::MAX),
            devices: u32::try_from(devices.len()).unwrap_or(u32::MAX),
            due,
        }
    }

    /// `RotateDaemonKey` (7.7, decided at J2): `Status` reports; `Begin`
    /// creates and announces the next key (the actor then sends
    /// `DaemonRotation` to the connected devices); `Switch` presents the
    /// next key from now on, only when every registered device acknowledged
    /// or the 30-day window passed, or when forced (the devices that did not
    /// acknowledge then fail closed with "daemon key changed" and pair
    /// again).
    pub fn rotate_daemon_step(
        &self,
        step: crabitty_session_proto::msg::RotationStep,
    ) -> ControlMsg {
        use crabitty_session_proto::msg::RotationStep as S;
        match step {
            S::Status => {}
            S::Begin => {
                if let Err(e) = self.rotate_daemon_begin() {
                    return err(ErrorCode::Failed, &e);
                }
            }
            S::Switch { force } => {
                if self.state().registry.daemon_rotation.is_none() {
                    return err(ErrorCode::NotFound, "no daemon key rotation is running");
                }
                if !force && !self.daemon_rotation_due() {
                    return err(
                        ErrorCode::Invalid,
                        "not every device acknowledged the next key and the 30-day window has not \
                         ended; switch with force to make the others pair again",
                    );
                }
                if let Err(e) = self.rotate_daemon_switch() {
                    return err(ErrorCode::Failed, &e);
                }
            }
        }
        self.rotation_status()
    }
}
