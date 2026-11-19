//! Dialling for local clients (supporter-services spec 6.5, 7.9, 13.2):
//! the device identity, the TLS client handshake over TCP or the broker,
//! the splice with the notice handling of 6.5, the 16-connection bound,
//! `PairVia` and the known-daemons file. It implements
//! `crate::msg::DialPort`; the connection layer hands it the local
//! connection on `Dial` (wired at the J3 integration pass).
//!
//! Owner: WP-DIAL (wave 3).
//!
//! # Shape
//! [`DialService::dial`] takes the local connection over right after the
//! connection layer read `Dial` (the outer hello is done). It answers on
//! that connection itself: `Error{Forbidden}` for a peer that is not
//! local (6.6), `Error{Limited}` beyond [`MAX_DIALLED`], `Error{Invalid}`
//! for a malformed target, `Error{Failed}` for an unreachable daemon, a
//! missing device identity or a "daemon key changed"; otherwise
//! `Dialed { daemon_key_id }` and then the splice ([`splice`]) until either
//! side ends. Each dial runs on its own thread and the splice adds one
//! more; nothing blocks the caller.
//!
//! # Stop
//! [`DialService::stop`] (the daemon's stop, before it waits for its
//! connections) refuses later `Dial` and `PairVia` requests, shuts every
//! live dial down on both sides (a dial still connecting lets its local
//! connection go at once and its TLS handshake ends; the TCP or broker
//! connect step before the handshake cannot be interrupted and ends at
//! [`DIAL_STEP`]), and waits for the dials' threads until a deadline.
//!
//! `DeviceProof` (7.4) is answered by the device registry
//! (`crate::devices`), which loads the same device identity.
//!
//! # Pins
//! A dial pins the key the client named, or, when the known-daemons file
//! holds a verified next key for that daemon, both (`Rotating`); a
//! handshake that presents the next key makes it the only pin (6.5 item
//! 3). `Dialed` carries the key id the client named when the daemon
//! presented that key's verified successor (the client holds no pins,
//! 13.2; see the module report). A failed rotation verification marks the
//! daemon: every later dial to it answers `Error{Failed, "daemon key
//! changed"}` until the user pairs again (in memory: a restart forgets the
//! mark, and the next connection to that daemon fails the same way).
//!
//! # Secrets
//! The device key, pairing secrets, proofs, tickets and `K_notify` never
//! reach a log, an answer, an error text or a `Debug` output. A `PairVia`
//! answers `PairedVia` (never a secret, 7.9 step 4).

mod connect;
pub mod known;
mod own_key;
mod pair;
pub mod splice;
mod wire;

#[cfg(all(test, unix))]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_broker_client::{AddressPolicy, BrokerUrl, Ticket};
use crabitty_crypto::{Identity, KeyId, KeySigner, KeyStore, PublicKey};
use crabitty_session_proto::msg::{ControlMsg, DialTarget, ErrorCode};
use crabitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport};

use crate::msg::DialPort;

pub use known::{KNOWN_FILE, KnownStore};
pub use own_key::NEXT_IDENTITY_NAME;
pub use splice::SpliceEnd;
#[doc(hidden)]
pub use wire::fuzz_splice_frames;

/// The most dialled connections the local daemon serves at once (6.5;
/// threat model G4 "D").
pub const MAX_DIALLED: usize = 16;
/// The device's state directory under `<state>` (17).
pub const DEVICE_DIR: &str = "device";
/// The device's install id file in `<state>/device` (4.1, 17).
pub const INSTALL_ID_FILE: &str = "install-id";
/// Each step of a dial (the TCP or broker connect, then the TLS handshake)
/// gets at most this long; the client's own limit is 30 s
/// (`session_client::DIAL_TIMEOUT`).
pub const DIAL_STEP: Duration = Duration::from_secs(10);
/// A whole `PairVia` (both connects, the hello, the proof's answer) ends
/// within this.
pub const PAIR_VIA_DEADLINE: Duration = Duration::from_secs(30);
/// How long the daemon's stop waits for its dials' threads
/// ([`DialService::stop`]).
pub const DIAL_STOP_WAIT: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key-store name of a daemon's `K_notify` on the device side (4.1):
/// `pair-<daemon key id>-<epoch>` under `<APP_ID>.relay`.
#[must_use]
pub fn notify_name(daemon: &KeyId, epoch: u32) -> String {
    format!("pair-{}-{epoch}", daemon.hex())
}

/// The key-store name of a paired daemon's broker ticket on the device
/// side (17, J3): `ticket-<daemon key id>` under `<APP_ID>.relay`. Written
/// from `Paired`; a `DialTarget::Broker` with an empty ticket uses it.
#[must_use]
pub fn ticket_name(daemon: &KeyId) -> String {
    format!("ticket-{}", daemon.hex())
}

// ------------------------------------------------------------------ log

/// The target kind of an access-log `dial` record (6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    /// A direct endpoint.
    Tls,
    /// Through the broker.
    Broker,
}

impl TargetKind {
    /// The record's word.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls => "tls",
            Self::Broker => "broker",
        }
    }
}

/// The outcome of an access-log `dial` record (6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialOutcome {
    /// `Dialed` answered; the splice runs.
    Dialed,
    /// The splice ended.
    Closed,
    /// Refused before anything was dialled (a network peer, the bound, a
    /// malformed target, no device identity).
    Refused,
    /// Not reachable.
    Unreachable,
    /// The daemon presented a key other than the pinned one(s).
    KeyChanged,
    /// A `DaemonRotation` failed verification (6.5 item 3).
    RotationRefused,
    /// A `NotifyEpoch` not above the stored one (6.5 item 4).
    EpochRefused,
    /// The inner hello did not offer `DEVICES` (6.5 item 1).
    BadHello,
    /// `PairVia` paired this device (7.9).
    Paired,
    /// `PairVia` was refused by the daemon or failed.
    PairFailed,
}

impl DialOutcome {
    /// The record's words.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dialed => "dialed",
            Self::Closed => "closed",
            Self::Refused => "refused",
            Self::Unreachable => "unreachable",
            Self::KeyChanged => "daemon key changed",
            Self::RotationRefused => "rotation refused",
            Self::EpochRefused => "notify epoch refused",
            Self::BadHello => "inner hello without devices",
            Self::Paired => "paired",
            Self::PairFailed => "pairing failed",
        }
    }
}

/// One access-log `dial` record: target kind, daemon key id, outcome
/// (6.5). Never a secret, a URL or an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialLogRecord {
    /// Daemon wall clock (Unix ms).
    pub time_ms: u64,
    /// The local peer that asked.
    pub peer: PeerInfo,
    /// The target kind (`None` before the target parsed).
    pub target: Option<TargetKind>,
    /// The daemon key id (the pinned or presented one).
    pub daemon_key_id: Option<KeyId>,
    /// What happened.
    pub outcome: DialOutcome,
}

impl DialLogRecord {
    /// The record's detail text (at most 256 bytes).
    #[must_use]
    pub fn detail(&self) -> String {
        format!(
            "{} daemon {} {}",
            self.target.map_or("-", TargetKind::as_str),
            self.daemon_key_id
                .map_or_else(|| "-".to_owned(), |k| k.hex()),
            self.outcome.as_str()
        )
    }
}

/// Where the dialler writes its records (the daemon's access log as the
/// action `dial`, at integration).
pub trait DialLog: Send + Sync {
    /// Appends a record (never blocks for long).
    fn record(&self, r: DialLogRecord);
}

impl<F: Fn(DialLogRecord) + Send + Sync> DialLog for F {
    fn record(&self, r: DialLogRecord) {
        self(r);
    }
}

// ------------------------------------------------------------------ options

/// What the dialler needs.
#[derive(Clone)]
pub struct DialOptions {
    /// `<state>/device` (`daemons.json`, `install-id`).
    pub device_dir: PathBuf,
    /// The key store (the device identity, `K_notify`).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The device identity (13.2; `None`: loaded or created from the key
    /// store at first need, as the device registry does).
    pub device_key: Option<Arc<dyn KeySigner>>,
    /// The access log.
    pub log: Option<Arc<dyn DialLog>>,
    /// The outer broker connection's address policy and roots (8.7).
    pub broker_policy: AddressPolicy,
    /// `broker.allow_plain_private` (`ws://` to private addresses).
    pub allow_plain_private: bool,
    /// The wall clock (invitation expiry).
    pub clock: crate::devices::WallClock,
    /// Each connect step's limit ([`DIAL_STEP`]).
    pub step: Duration,
}

impl DialOptions {
    /// The defaults for a daemon whose state directory is `state`.
    #[must_use]
    pub fn new(state: &Path, key_store: Option<Arc<dyn KeyStore>>) -> Self {
        Self {
            device_dir: state.join(DEVICE_DIR),
            key_store,
            device_key: None,
            log: None,
            broker_policy: AddressPolicy::default(),
            allow_plain_private: false,
            clock: crate::devices::system_clock(),
            step: DIAL_STEP,
        }
    }
}

impl std::fmt::Debug for DialOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialOptions")
            .field("device_dir", &self.device_dir)
            .field("key_store", &self.key_store.is_some())
            .field("device_key", &self.device_key.is_some())
            .finish_non_exhaustive()
    }
}

// ------------------------------------------------------------------ service

struct Inner {
    o: DialOptions,
    plain_private: AtomicBool,
    device_key: Mutex<Option<Arc<dyn KeySigner>>>,
    known: Arc<KnownStore>,
    active: Arc<AtomicUsize>,
    pairing: AtomicBool,
    /// Daemons whose rotation statement failed verification (6.5 item 3).
    refused: Mutex<HashSet<KeyId>>,
    /// Where a join wrap fetched after pairing goes (11.3; the sync agent).
    join: std::sync::OnceLock<JoinSink>,
    /// The live dials, for the stop.
    dials: Mutex<Dials>,
    /// Signalled when a dial's thread ends.
    dial_ended: Condvar,
}

/// The live dials ([`DialService::stop`]).
#[derive(Default)]
struct Dials {
    /// The daemon stops: no new dial or pairing.
    stopped: bool,
    next: u64,
    live: HashMap<u64, LiveDial>,
}

/// What the stop needs of one dial.
#[derive(Default)]
struct LiveDial {
    /// The local connection while the dial connects: the stop takes it and
    /// closes it, so a dial blocked in its connect step lets the local
    /// endpoint go at once.
    parked: Option<Box<dyn Transport>>,
    /// Shut down the connections the dial holds (the outgoing stream from
    /// its handshake on, the local connection once spliced).
    stops: Vec<ShutdownHandle>,
    /// The dial's thread.
    thread: Option<JoinHandle<()>>,
}

/// Removes a dial from [`Dials`] when its thread ends.
struct DialGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for DialGuard {
    fn drop(&mut self) {
        lock(&self.inner.dials).live.remove(&self.id);
        self.inner.dial_ended.notify_all();
    }
}

/// Adopts a join wrap fetched right after pairing with an invitation that
/// carried `&j=` (11.3): `(j, inv_id, wrap)`.
pub type JoinSink = Arc<dyn Fn(&[u8; 32], &[u8; 16], &[u8]) -> Result<(), String> + Send + Sync>;

/// The dialler; implements [`DialPort`].
pub struct DialService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for DialService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialService")
            .field("active", &self.active())
            .finish_non_exhaustive()
    }
}

/// A dialled-connection slot (released on drop).
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What a dial target parsed into.
struct Target {
    kind: TargetKind,
    route: connect::Route,
    named: PublicKey,
}

impl DialService {
    /// The dialler with these options.
    #[must_use]
    pub fn start(o: DialOptions) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Inner {
                plain_private: AtomicBool::new(o.allow_plain_private),
                device_key: Mutex::new(o.device_key.clone()),
                known: Arc::new(KnownStore::new(o.device_dir.clone())),
                active: Arc::new(AtomicUsize::new(0)),
                pairing: AtomicBool::new(false),
                refused: Mutex::new(HashSet::new()),
                join: std::sync::OnceLock::new(),
                dials: Mutex::new(Dials::default()),
                dial_ended: Condvar::new(),
                o,
            }),
        })
    }

    /// Dialled connections now (being dialled or spliced).
    #[must_use]
    pub fn active(&self) -> usize {
        self.inner.active.load(Ordering::Acquire)
    }

    /// The known-daemons file.
    #[must_use]
    pub fn known(&self) -> &KnownStore {
        &self.inner.known
    }

    /// Whether dials to the daemon with this key id answer "daemon key
    /// changed" (a refused rotation statement, 6.5 item 3).
    #[must_use]
    pub fn key_changed(&self, id: &KeyId) -> bool {
        lock(&self.inner.refused).contains(id)
            || matches!(self.inner.known.lookup(id), Ok(Some(d)) if d.key_changed.is_some())
    }

    /// The known daemons as `KnownDaemonsReply` reports them (6.5, 15
    /// "Connect"): the file's entries, each with its "daemon key changed"
    /// mark (from the file, or held in memory for a refused rotation).
    ///
    /// # Errors
    /// The known-daemons file was refused (damaged, planted, foreign).
    pub fn known_list(&self) -> Result<Vec<crabitty_session_proto::msg::KnownDaemonInfo>, String> {
        use crabitty_session_proto::msg::KnownDaemonInfo;
        use crabitty_session_proto::text::sanitize;
        let k = self.inner.known.load().map_err(|e| e.to_string())?;
        let refused = lock(&self.inner.refused).clone();
        let store = self.inner.o.key_store.clone();
        Ok(k.daemons
            .into_iter()
            .map(|d| {
                let id = d.key.key_id();
                // The kept ticket's expiry only, never the ticket.
                let ticket_exp_ms = store
                    .as_ref()
                    .and_then(|s| {
                        s.get(&crate::relay::watch_key_service(), &ticket_name(&id))
                            .ok()
                            .flatten()
                    })
                    .and_then(|b| crabitty_broker_client::Ticket::from_bytes(&b).ok())
                    .map(|t| t.exp_ms);
                KnownDaemonInfo {
                    key_id: id.0,
                    name: sanitize(&d.name, 255),
                    endpoints: d.endpoints,
                    broker_url: d.broker.map(|(url, _)| url),
                    role: d.role,
                    notify_epoch: d.notify_epoch,
                    rotating: d.next_key.is_some(),
                    key_changed: d.key_changed.is_some() || refused.contains(&id),
                    ticket_exp_ms,
                }
            })
            .collect())
    }

    /// The sync agent that adopts a join wrap after pairing (11.3; J3).
    pub fn set_join_sink(&self, f: JoinSink) {
        let _ = self.inner.join.set(f);
    }

    /// The configuration was reloaded (`broker.allow_plain_private`).
    pub fn reconfigure(&self, cfg: &crabitty_config::Config) {
        self.inner
            .plain_private
            .store(cfg.broker.allow_plain_private, Ordering::Release);
    }

    /// The daemon stops: later `Dial` and `PairVia` requests are refused,
    /// every live dial is shut down on both sides, and its thread is
    /// waited for until `deadline`. `true` when every dial ended in time
    /// (its local and its outgoing connection closed, its threads
    /// joined). Idempotent.
    pub fn stop(&self, deadline: Instant) -> bool {
        let (parked, stops, threads) = {
            let mut d = lock(&self.inner.dials);
            d.stopped = true;
            let mut parked = Vec::new();
            let mut stops = Vec::new();
            let mut threads = Vec::new();
            for l in d.live.values_mut() {
                parked.extend(l.parked.take());
                stops.extend(l.stops.iter().cloned());
                threads.extend(l.thread.take());
            }
            (parked, stops, threads)
        };
        for t in parked {
            t.shutdown();
        }
        for s in stops {
            s.shutdown();
        }
        let mut d = lock(&self.inner.dials);
        while !d.live.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            d = self
                .inner
                .dial_ended
                .wait_timeout(d, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(d);
        // Each thread removed its entry as its last step.
        for t in threads {
            let _ = t.join();
        }
        true
    }
}

impl Inner {
    fn now(&self) -> u64 {
        (self.o.clock)()
    }

    fn log(&self, peer: &PeerInfo, target: Option<TargetKind>, key: Option<KeyId>, o: DialOutcome) {
        if let Some(l) = &self.o.log {
            l.record(DialLogRecord {
                time_ms: self.now(),
                peer: peer.clone(),
                target,
                daemon_key_id: key,
                outcome: o,
            });
        }
    }

    /// The device identity this daemon holds for its device (13.2), loaded
    /// or created in the key store as the device registry does.
    fn signer(&self) -> Result<Arc<dyn KeySigner>, String> {
        let mut cell = lock(&self.device_key);
        if let Some(k) = cell.as_ref() {
            return Ok(Arc::clone(k));
        }
        let store = self
            .o
            .key_store
            .as_ref()
            .ok_or("this daemon has no key store for the device identity")?;
        let service = crate::access_log::identity_service();
        let name = crate::devices::DEVICE_IDENTITY_NAME;
        let made = Identity::load_or_create(&**store, service, name).map_err(|e| e.to_string())?;
        // Read back: when another loader created it at the same time, the
        // stored key wins (one device identity).
        let id = match store.get(service, name) {
            Ok(Some(der)) => {
                let der = crabitty_crypto::zeroize::Zeroizing::new(der);
                Identity::from_pkcs8(&der).map_err(|e| e.to_string())?
            }
            _ => made,
        };
        let k: Arc<dyn KeySigner> = Arc::new(id);
        *cell = Some(Arc::clone(&k));
        Ok(k)
    }

    fn slot(&self) -> Option<Slot> {
        let a = &self.active;
        let mut n = a.load(Ordering::Acquire);
        loop {
            if n >= MAX_DIALLED {
                return None;
            }
            match a.compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Slot(Arc::clone(a))),
                Err(m) => n = m,
            }
        }
    }

    fn broker_url(&self, url: &str) -> Result<BrokerUrl, String> {
        BrokerUrl::parse(url, self.plain_private.load(Ordering::Acquire))
    }

    fn parse_target(&self, t: &DialTarget) -> Result<Target, &'static str> {
        match t {
            DialTarget::Tls { addr, daemon_key } => {
                let a = crabitty_session_transport::parse_endpoint(addr)?;
                let named = PublicKey::from_sec1(daemon_key)
                    .map_err(|_| "the daemon key is not a P-256 key")?;
                Ok(Target {
                    kind: TargetKind::Tls,
                    route: connect::Route::Tls(a),
                    named,
                })
            }
            DialTarget::Broker {
                url,
                routing_id,
                daemon_key,
                ticket,
            } => {
                let named = PublicKey::from_sec1(daemon_key)
                    .map_err(|_| "the daemon key is not a P-256 key")?;
                let url = self
                    .broker_url(url)
                    .map_err(|_| "the broker URL is not allowed")?;
                // An empty ticket: the one stored at pairing (17, J3).
                let stored;
                let ticket: &[u8] = if ticket.is_empty() {
                    stored = self
                        .o
                        .key_store
                        .as_ref()
                        .and_then(|s| {
                            s.get(
                                &crate::relay::watch_key_service(),
                                &ticket_name(&named.key_id()),
                            )
                            .ok()
                            .flatten()
                        })
                        .ok_or("no broker ticket is stored for this daemon")?;
                    &stored
                } else {
                    ticket
                };
                let ticket = Ticket::from_bytes(ticket).map_err(|_| "the ticket is malformed")?;
                if ticket.routing_id != *routing_id {
                    return Err("the ticket is for another routing id");
                }
                Ok(Target {
                    kind: TargetKind::Broker,
                    route: connect::Route::Broker {
                        url,
                        routing_id: *routing_id,
                        ticket,
                    },
                    named,
                })
            }
        }
    }

    /// One dial, on its own thread: connect, answer, splice.
    fn run_dial(
        &self,
        id: u64,
        peer: &PeerInfo,
        target: &DialTarget,
        mut local: Box<dyn Transport>,
    ) {
        let fail = |local: &mut Box<dyn Transport>, code, msg: &str| {
            let _ = wire::send(&mut **local, wire::error(code, msg));
            local.shutdown();
        };
        let t = match self.parse_target(target) {
            Ok(t) => t,
            Err(why) => {
                fail(&mut local, ErrorCode::Invalid, why);
                self.log(peer, None, None, DialOutcome::Refused);
                return;
            }
        };
        let named_id = t.named.key_id();
        let pins = self.known.pins(&t.named);
        let current = match &pins {
            crabitty_session_tls::PinnedKeys::Rotating { current, .. } => current.key_id(),
            _ => named_id,
        };
        let marked = matches!(
            self.known.lookup(&named_id),
            Ok(Some(d)) if d.key_changed.is_some()
        );
        if marked || self.is_refused(&named_id) || self.is_refused(&current) {
            fail(&mut local, ErrorCode::Failed, "daemon key changed");
            self.log(peer, Some(t.kind), Some(named_id), DialOutcome::KeyChanged);
            return;
        }
        // The pending next key for a daemon that took it (7.7).
        let device = match self.signer_for(&current) {
            Ok(d) => d,
            Err(_) => {
                fail(
                    &mut local,
                    ErrorCode::Failed,
                    "this daemon has no device identity",
                );
                self.log(peer, Some(t.kind), Some(named_id), DialOutcome::Refused);
                return;
            }
        };
        // The stop may take the local connection while the dial connects.
        self.park(id, local);
        let connected = connect::connect(
            &t.route,
            device,
            pins.clone(),
            &self.o.broker_policy,
            self.o.step,
            &|h| {
                self.hold(id, h);
            },
        );
        let Some(mut local) = self.unpark(id) else {
            if let Ok(tls) = &connected {
                Transport::shutdown(tls);
            }
            self.log(peer, Some(t.kind), Some(named_id), DialOutcome::Closed);
            return;
        };
        let tls = match connected {
            Ok(tls) => tls,
            Err(connect::ConnectError::KeyChanged { presented, .. }) => {
                // Kept in the known-daemons file: every later dial fails
                // the same way until the user pairs again (7.7).
                let _ = self
                    .known
                    .mark_key_changed(&current, Some(presented), self.now());
                fail(&mut local, ErrorCode::Failed, "daemon key changed");
                self.log(peer, Some(t.kind), Some(named_id), DialOutcome::KeyChanged);
                return;
            }
            Err(e) => {
                fail(
                    &mut local,
                    ErrorCode::Failed,
                    &format!("the daemon is unreachable: {e}"),
                );
                self.log(peer, Some(t.kind), Some(named_id), DialOutcome::Unreachable);
                return;
            }
        };
        let presented = tls.peer_key();
        if !(self.hold(id, local.shutdown_handle()) && self.hold(id, tls.shutdown_handle())) {
            local.shutdown();
            Transport::shutdown(&tls);
            self.log(peer, Some(t.kind), Some(named_id), DialOutcome::Closed);
            return;
        }
        if let crabitty_session_tls::PinnedKeys::Rotating { next, .. } = &pins
            && *next == presented
        {
            // The daemon switched: its next key is the only pin from now on.
            let _ = self.known.promote(&presented);
        }
        // The key the client named (13.2: the client holds no pin; the
        // local daemon verified the successor itself).
        if wire::send(
            &mut *local,
            ControlMsg::Dialed {
                daemon_key_id: named_id.0,
            },
        )
        .is_err()
        {
            local.shutdown();
            Transport::shutdown(&tls);
            self.log(
                peer,
                Some(t.kind),
                Some(presented.key_id()),
                DialOutcome::Closed,
            );
            return;
        }
        self.log(
            peer,
            Some(t.kind),
            Some(presented.key_id()),
            DialOutcome::Dialed,
        );
        let ctx = splice::SpliceCtx {
            pinned: presented.clone(),
            exporter: tls.exporter_handle(),
            known: Arc::clone(&self.known),
            key_store: self.o.key_store.clone(),
            renew: self.renewal(&presented),
        };
        let end = splice::run(local, Box::new(tls), &ctx);
        let outcome = match end {
            SpliceEnd::Closed | SpliceEnd::Protocol(_) => DialOutcome::Closed,
            SpliceEnd::BadHello(_) => DialOutcome::BadHello,
            SpliceEnd::RotationRefused => {
                let mut r = lock(&self.refused);
                r.insert(presented.key_id());
                r.insert(named_id);
                drop(r);
                // Kept in the file as well, so a restart does not forget it.
                let _ = self
                    .known
                    .mark_key_changed(&presented.key_id(), None, self.now());
                DialOutcome::RotationRefused
            }
            SpliceEnd::EpochRefused => DialOutcome::EpochRefused,
        };
        self.log(peer, Some(t.kind), Some(presented.key_id()), outcome);
    }

    /// The ticket renewal a dial to the daemon presenting `presented`
    /// carries out (8.4): when the known-daemons file has a hosted route
    /// for it and the ticket kept for it is missing or has less than 6 h
    /// left.
    fn renewal(&self, presented: &PublicKey) -> Option<splice::Renew> {
        let store = self.o.key_store.as_ref()?;
        let d = self.known.lookup(&presented.key_id()).ok()??;
        let (_, routing_id) = d.broker?;
        let daemon = d.key.key_id();
        let stored = store
            .get(&crate::relay::watch_key_service(), &ticket_name(&daemon))
            .ok()
            .flatten();
        let now_ms = self.now();
        let stored_exp_ms = stored
            .as_deref()
            .and_then(|b| crabitty_broker_client::Ticket::from_bytes(b).ok())
            .map(|t| t.exp_ms);
        let mut keys = vec![d.key.clone()];
        keys.extend(d.next_key.clone());
        splice::renewal_due(stored.as_deref(), now_ms).then_some(splice::Renew {
            daemon,
            routing_id,
            keys,
            stored_exp_ms,
            now_ms,
        })
    }

    fn is_refused(&self, id: &KeyId) -> bool {
        lock(&self.refused).contains(id)
    }

    /// Whether the daemon stops (no new dial or pairing).
    fn stopping(&self) -> bool {
        lock(&self.dials).stopped
    }

    /// Keeps the local connection where the stop finds it while the dial
    /// connects.
    fn park(&self, id: u64, local: Box<dyn Transport>) {
        let mut d = lock(&self.dials);
        let stopped = d.stopped;
        match d.live.get_mut(&id) {
            Some(l) if !stopped => l.parked = Some(local),
            _ => {
                drop(d);
                local.shutdown();
            }
        }
    }

    /// Takes the parked local connection back; `None` when the stop took
    /// it.
    fn unpark(&self, id: u64) -> Option<Box<dyn Transport>> {
        lock(&self.dials)
            .live
            .get_mut(&id)
            .and_then(|l| l.parked.take())
    }

    /// Records the shutdown of a connection the dial holds; when the
    /// daemon already stops it runs at once and `false` comes back.
    fn hold(&self, id: u64, h: ShutdownHandle) -> bool {
        let mut d = lock(&self.dials);
        let stopped = d.stopped;
        match d.live.get_mut(&id) {
            Some(l) if !stopped => {
                l.stops.push(h);
                true
            }
            _ => {
                drop(d);
                h.shutdown();
                false
            }
        }
    }
}

impl DialPort for DialService {
    fn dial(&self, peer: &PeerInfo, target: DialTarget, mut local: Box<dyn Transport>) {
        let refuse = |local: &mut Box<dyn Transport>, code, msg: &str| {
            let _ = wire::send(&mut **local, wire::error(code, msg));
            local.shutdown();
        };
        // 6.6: a remote peer may not make this daemon dial out for it (no
        // pivoting). The actor checks it too; this is the last word.
        if peer.kind != PeerKind::Local {
            refuse(
                &mut local,
                ErrorCode::Forbidden,
                "Dial is for local clients only",
            );
            self.inner.log(peer, None, None, DialOutcome::Refused);
            return;
        }
        // Registered and started under the lock, so the stop sees every
        // dial it did not refuse.
        let mut d = lock(&self.inner.dials);
        if d.stopped {
            drop(d);
            refuse(&mut local, ErrorCode::Failed, "the daemon is stopping");
            self.inner.log(peer, None, None, DialOutcome::Refused);
            return;
        }
        let Some(slot) = self.inner.slot() else {
            drop(d);
            refuse(
                &mut local,
                ErrorCode::Limited,
                "at most 16 dialled connections at once",
            );
            self.inner.log(peer, None, None, DialOutcome::Refused);
            return;
        };
        let id = d.next;
        d.next += 1;
        d.live.insert(id, LiveDial::default());
        let guard = DialGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let inner = Arc::clone(&self.inner);
        let peer = peer.clone();
        let spawned = std::thread::Builder::new()
            .name("dial".into())
            .spawn(move || {
                let _guard = guard;
                let _slot = slot;
                inner.run_dial(id, &peer, &target, local);
            });
        match spawned {
            Ok(j) => {
                if let Some(l) = d.live.get_mut(&id) {
                    l.thread = Some(j);
                }
            }
            Err(_) => {
                // The closure (the local connection and the guard with it)
                // was dropped: the client reads the end of the stream.
                drop(d);
                eprintln!(
                    "{}: a dial thread did not start",
                    crabitty_brand::SESSION_BINARY_NAME
                );
            }
        }
    }

    fn pair_via(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        if self.inner.stopping() {
            return wire::error(ErrorCode::Failed, "the daemon is stopping");
        }
        pair::pair_via(&self.inner, peer, c)
    }

    fn rotate_own_key(&self, finish: bool) -> ControlMsg {
        if self.inner.stopping() {
            return wire::error(ErrorCode::Failed, "the daemon is stopping");
        }
        own_key::rotate(&self.inner, finish)
    }

    fn known_daemons(&self) -> ControlMsg {
        match self.known_list() {
            Ok(daemons) => ControlMsg::KnownDaemonsReply { daemons },
            Err(e) => wire::error(
                ErrorCode::Failed,
                &crabitty_session_proto::text::sanitize(&e, 256),
            ),
        }
    }

    fn stop(&self, deadline: Instant) -> bool {
        DialService::stop(self, deadline)
    }
}
