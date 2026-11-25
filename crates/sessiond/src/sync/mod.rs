//! The sync agent of a desktop's local daemon (supporter-services spec
//! 11): triggers, the `FileSet` over config, themes and plugin files,
//! conflicts, joins at pairing and by mailbox, rotation. It implements
//! `crate::msg::SyncPort`.
//!
//! Owner: WP-SYNCD (wave 3).
//!
//! - **Triggers** (11.5): a change of a synced file
//!   ([`SyncPort::config_changed`], debounced [`DEBOUNCE`]), every
//!   `sync.interval`, and `SyncNow`. One round at a time: the timer thread
//!   and request workers share one [`engine::Engine`] behind a mutex.
//! - **Requests** (6.4, J2): `SyncStatus`, `SyncNow` (a round, answered
//!   when it ends), `SyncRotate` and `SyncRecovery`. The actor refuses the
//!   last two on network peers and checks admin; this module refuses them
//!   on `Tls` and `Broker` peers again (the recovery code is `K_sync` in
//!   another form).
//! - **Network**: `Exchanges::pinned_sync` with the sync URL's origin
//!   pinned (answers up to 1,048,605 bytes); requests signed with the
//!   device identity and a persistent sequence counter ([`seq`]).
//! - **Grants**: the sync grant comes from the grant agent through
//!   [`SyncGrants`] (SERVICES owns it). After a `401 unauthorized` the
//!   agent asks for a new grant once per round and tries again; the grant
//!   endpoint's per-subject `not_entitled` (the 402 of the other
//!   services, 9.8 and 10.1) stops the round with the service's reason.
//! - **The sync server's three `400` cases** (`If-Version` on a route
//!   without it, a repeated signed or grant header, a body that is not
//!   `application/octet-stream`; the services' `internal/sync/WIRE.md`)
//!   cannot come from this client's requests; if one comes, the round
//!   stops with a "fault in this client" message and nothing is retried.
//! - **State** (11.2, 17): `<state>/device/sync.json` (the sync crate's
//!   file discipline) and `sync-seq.json`; `K_sync` in the key store,
//!   service `<APP_ID>.sync`, name `k-<epoch>`. A refused file or a
//!   missing key keeps sync off; nothing is repaired.
//! - A daemon that is not a desktop's local daemon has no `K_sync` and
//!   runs no agent (11.5): `sync.enabled` is off there by default and the
//!   agent does nothing until a key exists or sync is enabled.

pub mod engine;
pub mod files;
pub mod seq;

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod go_tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_crypto::{KeySigner, KeyStore};
use crabitty_grant::Grant;
use crabitty_relay_client::{Clock, Sequencer, SystemClock};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, SyncStatusInfo};
use crabitty_session_transport::{PeerInfo, PeerKind};

pub use engine::{ConflictFn, Ctx, Engine, KeyParts, RoundReport, Settings, key_name, key_service};
pub use files::{ConfigFiles, PluginSync};

use crate::msg::SyncPort;
use crate::relay::exchange::Exchanges;

/// A local change waits this long for more before a round (11.5).
pub const DEBOUNCE: Duration = Duration::from_secs(5);
/// `<state>/device`, the device-side state directory (spec 17).
pub const DEVICE_DIR: &str = "device";
/// Longest error text kept for `SyncStatus` (6.4: at most 1 KiB).
const MAX_ERROR: usize = 1024;

/// What a renewal of the sync grant gave.
#[derive(Clone, Debug)]
pub enum Renewal {
    /// A new grant.
    Renewed(Grant),
    /// The grant endpoint answered `not_entitled` for this subject (its
    /// sanitised reason, possibly empty).
    NotEntitled(String),
    /// No grant now (no credential, the service unreachable, …).
    Unavailable(String),
}

/// The device's sync grant, held by the grant agent (9.6; WP-SERVICES).
pub trait SyncGrants: Send + Sync {
    /// The current grant, if any.
    fn current(&self) -> Option<Grant>;
    /// Asks the grant endpoint for a new grant now (after a `401`).
    fn renew(&self) -> Renewal;
}

/// The plugin files to sync (11.5): read at each round, so an installed
/// or removed plugin counts at once.
pub type PluginFilesFn = Arc<dyn Fn() -> Vec<PluginSync> + Send + Sync>;

/// How the agent is built.
pub struct SyncOptions {
    /// `<state>` (the agent uses `<state>/device`).
    pub state_dir: PathBuf,
    /// The configuration files (the user file is the synced `config`; the
    /// theme directory beside it).
    pub sources: crabitty_config::Sources,
    /// The configuration as loaded at start.
    pub config: crabitty_config::Config,
    /// The key store (`K_sync`, the device identity).
    pub key_store: Option<Arc<dyn KeyStore>>,
    /// The device identity (`None`: from the key store, as DEVICES loads
    /// it).
    pub device_key: Option<Arc<dyn KeySigner>>,
    /// The network (`None`: no request is ever made).
    pub exchanges: Option<Arc<dyn Exchanges>>,
    /// The sync grant (`None`: requests carry no grant, as under the
    /// `none` authorizer).
    pub grants: Option<Arc<dyn SyncGrants>>,
    /// Signing time and conflict-copy names.
    pub clock: Arc<dyn Clock>,
    /// Told of each conflict copy (logical name, copy path): the
    /// `sync.conflict` event (15).
    pub on_conflict: Option<ConflictFn>,
    /// The plugin files (`None`: none; no bundled plugin declares any).
    pub plugin_files: Option<PluginFilesFn>,
    /// Run the timer thread (`false` in unit tests that drive rounds).
    pub background: bool,
    /// The debounce after a local change.
    pub debounce: Duration,
}

impl SyncOptions {
    /// Options with the system clock, the timer on, and no network,
    /// grants, conflict hook or plugin files.
    #[must_use]
    pub fn new(
        state_dir: PathBuf,
        sources: crabitty_config::Sources,
        config: crabitty_config::Config,
        key_store: Option<Arc<dyn KeyStore>>,
    ) -> Self {
        Self {
            state_dir,
            sources,
            config,
            key_store,
            device_key: None,
            exchanges: None,
            grants: None,
            clock: Arc::new(SystemClock::new()),
            on_conflict: None,
            plugin_files: None,
            background: true,
            debounce: DEBOUNCE,
        }
    }
}

/// The engine's facts as last seen.
#[derive(Clone, Default)]
struct Facts {
    enabled: bool,
    epoch: Option<u32>,
    blobs: u32,
    refused: Option<String>,
}

#[derive(Default)]
struct Status {
    last_sync_ms: Option<u64>,
    conflicts: u32,
    error: Option<String>,
    facts: Facts,
}

#[derive(Default)]
struct Wake {
    /// A local change waiting for its debounce.
    changed: Option<Instant>,
    /// A round is wanted now.
    now: bool,
}

struct Inner {
    ctx: Ctx,
    sources: crabitty_config::Sources,
    plugin_files: Option<PluginFilesFn>,
    debounce: Duration,
    engine: Mutex<Engine>,
    status: Mutex<Status>,
    wake: Mutex<Wake>,
    cv: Condvar,
    stop: AtomicBool,
}

/// The sync agent.
pub struct SyncService {
    inner: Arc<Inner>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for SyncService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncService").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn error(code: ErrorCode, message: impl Into<String>) -> ControlMsg {
    ControlMsg::Error {
        code,
        message: message.into(),
        about: ErrorAbout::Request,
    }
}

/// Keeps an error printable and at most [`MAX_ERROR`] bytes.
fn clip(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_ERROR {
            break;
        }
        out.push(c);
    }
    out
}

impl SyncService {
    /// Builds the agent; with `o.background` its timer thread starts.
    #[must_use]
    pub fn start(o: SyncOptions) -> Arc<Self> {
        let device_dir = o.state_dir.join(DEVICE_DIR);
        let seq = Arc::new(Sequencer::new(Box::new(seq::FileSeqStore::new(
            device_dir.clone(),
        ))));
        let files = Self::file_set(&o.sources, o.plugin_files.as_ref());
        let settings = Settings::of(&o.config);
        // A first round shortly after start (the debounce) when sync is
        // on; while it is off nothing wakes the agent but a change.
        let first = settings.enabled.then(Instant::now);
        let engine = Engine::new(settings, files, seq);
        let inner = Arc::new(Inner {
            ctx: Ctx {
                device_dir,
                key_store: o.key_store,
                device_key: o.device_key,
                exchanges: o.exchanges,
                grants: o.grants,
                clock: o.clock,
                on_conflict: o.on_conflict,
            },
            sources: o.sources,
            plugin_files: o.plugin_files,
            debounce: o.debounce,
            engine: Mutex::new(engine),
            status: Mutex::new(Status::default()),
            wake: Mutex::new(Wake {
                changed: first,
                now: false,
            }),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let thread = o.background.then(|| {
            let i = Arc::clone(&inner);
            std::thread::Builder::new()
                .name("sync-agent".into())
                .spawn(move || timer(&i))
                .ok()
        });
        Arc::new(Self {
            inner,
            thread: Mutex::new(thread.flatten()),
        })
    }

    fn file_set(
        sources: &crabitty_config::Sources,
        plugins: Option<&PluginFilesFn>,
    ) -> ConfigFiles {
        let f = ConfigFiles::new(sources);
        match plugins {
            Some(p) => f.with_plugins(p()),
            None => f,
        }
    }

    /// Runs `f` on the engine (one at a time).
    pub fn with_engine<T>(&self, f: impl FnOnce(&mut Engine, &Ctx) -> T) -> T {
        let mut e = lock(&self.inner.engine);
        e.set_files(Self::file_set(
            &self.inner.sources,
            self.inner.plugin_files.as_ref(),
        ));
        f(&mut e, &self.inner.ctx)
    }

    /// One round now; the status records its outcome.
    pub fn round(&self) -> Result<RoundReport, String> {
        run_round(&self.inner)
    }

    /// Re-reads `[sync]` and `[services] sync` (a configuration change).
    fn reload_settings(&self) {
        if let Ok(l) = crabitty_config::load(&self.inner.sources) {
            lock(&self.inner.engine).settings = Settings::of(&l.config);
        }
    }

    /// The status for `SyncStatus`; the conflict count restarts ("since
    /// the last look", 6.4).
    /// While a round runs (it may wait on the network), the engine's facts
    /// come from the last look instead of waiting for it.
    #[must_use]
    pub fn status(&self) -> SyncStatusInfo {
        let fresh = match self.inner.engine.try_lock() {
            Ok(mut e) => {
                e.load(&self.inner.ctx);
                Some(Facts {
                    enabled: e.settings.enabled,
                    epoch: e.epoch(),
                    blobs: u32::try_from(e.blobs()).unwrap_or(u32::MAX),
                    refused: e.refused().map(str::to_owned),
                })
            }
            Err(std::sync::TryLockError::Poisoned(p)) => {
                let e = p.into_inner();
                Some(Facts {
                    enabled: e.settings.enabled,
                    epoch: e.epoch(),
                    blobs: u32::try_from(e.blobs()).unwrap_or(u32::MAX),
                    refused: e.refused().map(str::to_owned),
                })
            }
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        let mut s = lock(&self.inner.status);
        if let Some(f) = fresh {
            s.facts = f;
        }
        let Facts {
            enabled,
            epoch,
            blobs,
            refused,
        } = s.facts.clone();
        let conflicts = std::mem::take(&mut s.conflicts);
        SyncStatusInfo {
            enabled,
            epoch,
            blobs,
            last_sync_ms: s.last_sync_ms,
            conflicts,
            error: refused.or_else(|| s.error.clone()).map(|e| clip(&e)),
        }
    }

    /// The recovery code of the current key (11.3). A secret: never
    /// logged.
    pub fn recovery_code(&self) -> Result<crabitty_crypto::zeroize::Zeroizing<String>, String> {
        self.with_engine(|e, ctx| {
            e.load(ctx);
            let (ns, epoch, k) = e.key_parts()?;
            Ok(crabitty_pairing::recovery_code_encode(&ns, epoch, &k))
        })
    }

    /// `sync rotate` (11.3).
    pub fn rotate(&self) -> Result<(), String> {
        let r = self.with_engine(|e, ctx| e.rotate(ctx));
        let mut s = lock(&self.inner.status);
        match &r {
            Ok(()) => {
                s.last_sync_ms = Some(self.inner.ctx.clock.wall_ms());
                s.error = None;
            }
            Err(m) => s.error = Some(m.clone()),
        }
        r
    }

    /// The join material for an invitation with `join` (7.5, 11.3): the
    /// secret `j` for the URI and the wrap for `JoinDeposit`.
    pub fn join_material(
        &self,
        inv_id: &[u8; 16],
    ) -> Result<(crabitty_crypto::zeroize::Zeroizing<[u8; 32]>, Vec<u8>), String> {
        self.with_engine(|e, ctx| e.join_material(ctx, inv_id))
    }

    /// Adopts the key in a `JoinWrap` fetched right after pairing with an
    /// invitation that carried `j` (11.3).
    pub fn adopt_join_wrap(
        &self,
        j: &[u8; 32],
        inv_id: &[u8; 16],
        wrap: &[u8],
    ) -> Result<(), String> {
        self.with_engine(|e, ctx| e.adopt_wrap(ctx, j, inv_id, wrap))?;
        self.wake_now();
        Ok(())
    }

    /// `sync invite` (11.3): the re-join URI (a secret: shown, never
    /// logged).
    pub fn invite(&self) -> Result<crabitty_pairing::JoinUri, String> {
        self.with_engine(|e, ctx| e.invite(ctx))
    }

    /// `sync join` with a re-join URI (11.3).
    pub fn join(&self, uri: &crabitty_pairing::JoinUri) -> Result<(), String> {
        self.with_engine(|e, ctx| e.join(ctx, uri))?;
        self.wake_now();
        Ok(())
    }

    /// Adopts the key in a recovery code (11.3).
    pub fn recover(&self, code: &str) -> Result<(), String> {
        self.with_engine(|e, ctx| e.recover(ctx, code))?;
        self.wake_now();
        Ok(())
    }

    fn wake_now(&self) {
        lock(&self.inner.wake).now = true;
        self.inner.cv.notify_all();
    }
}

fn run_round(inner: &Inner) -> Result<RoundReport, String> {
    let r = {
        let mut e = lock(&inner.engine);
        let files = match &inner.plugin_files {
            Some(p) => ConfigFiles::new(&inner.sources).with_plugins(p()),
            None => ConfigFiles::new(&inner.sources),
        };
        e.set_files(files);
        e.round(&inner.ctx)
    };
    let mut s = lock(&inner.status);
    match &r {
        Ok(rep) => {
            s.last_sync_ms = Some(inner.ctx.clock.wall_ms());
            s.conflicts = s.conflicts.saturating_add(rep.conflicts);
            s.error = rep.problems.first().cloned();
        }
        Err(m) => s.error = Some(m.clone()),
    }
    r
}

/// The timer: a round every `sync.interval`, `debounce` after a local
/// change, and when woken for one.
fn timer(inner: &Arc<Inner>) {
    let mut last = Instant::now();
    loop {
        let (interval, enabled) = {
            let e = lock(&inner.engine);
            (
                e.settings.interval.max(Duration::from_secs(60)),
                e.settings.enabled,
            )
        };
        let mut w = lock(&inner.wake);
        loop {
            if inner.stop.load(Ordering::SeqCst) {
                return;
            }
            let now = Instant::now();
            let due_change = w.changed.is_some_and(|c| now >= c + inner.debounce);
            if w.now || due_change || (enabled && now >= last + interval) {
                break;
            }
            // Sync off: no interval timer (an idle daemon does not wake for
            // it); a configuration change or a request wakes the agent.
            let mut until = enabled.then_some(last + interval);
            if let Some(c) = w.changed {
                let d = c + inner.debounce;
                until = Some(until.map_or(d, |u| u.min(d)));
            }
            w = match until {
                Some(u) => {
                    let wait = u.saturating_duration_since(now);
                    inner
                        .cv
                        .wait_timeout(w, wait)
                        .map_or_else(|p| p.into_inner().0, |(g, _)| g)
                }
                None => inner
                    .cv
                    .wait(w)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            };
        }
        w.now = false;
        w.changed = None;
        drop(w);
        last = Instant::now();
        let enabled = lock(&inner.engine).settings.enabled;
        if enabled {
            let _ = run_round(inner);
        }
    }
}

/// Whether a peer reached this daemon over a network path, or is another
/// account on the shared socket: the sync key goes to neither.
fn network(peer: &PeerInfo) -> bool {
    match peer.kind {
        PeerKind::Tls | PeerKind::Broker | PeerKind::Shared => true,
        PeerKind::Local | PeerKind::Ssh => false,
    }
}

impl SyncPort for SyncService {
    fn answer(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        match c {
            ControlMsg::SyncStatus => ControlMsg::SyncStatusReply(self.status()),
            ControlMsg::SyncNow => match self.round() {
                Ok(_) => ControlMsg::Done,
                Err(m) => error(ErrorCode::Failed, clip(&m)),
            },
            // `pair -H HOST --join` (7.5, 11.3): the wrap for another
            // host's invitation, for this machine's own clients only (the
            // actor checks it too).
            ControlMsg::JoinMint { inv_id } if peer.kind == PeerKind::Local => {
                match self.join_material(&inv_id) {
                    Ok((j, wrap)) => ControlMsg::JoinMinted {
                        secret: j.to_vec(),
                        wrap,
                    },
                    Err(m) => error(ErrorCode::Failed, clip(&m)),
                }
            }
            ControlMsg::JoinMint { .. } => {
                error(ErrorCode::Forbidden, "only from this machine's own clients")
            }
            ControlMsg::SyncRotate
            | ControlMsg::SyncRecovery
            | ControlMsg::SyncInvite
            | ControlMsg::SyncJoin { .. }
                if network(peer) =>
            {
                error(
                    ErrorCode::Forbidden,
                    "only on this machine or over SSH: the sync key never crosses a network connection",
                )
            }
            // `sync invite` and `sync join` (11.3; J3): the URI is a secret
            // (never logged).
            ControlMsg::SyncInvite => match self.invite() {
                Ok(u) => ControlMsg::SyncInviteUri { uri: u.to_string() },
                Err(m) => error(ErrorCode::Failed, clip(&m)),
            },
            ControlMsg::SyncJoin { uri } => {
                let uri = crabitty_crypto::zeroize::Zeroizing::new(uri);
                match crabitty_pairing::JoinUri::parse(uri.trim()) {
                    Ok(u) => match self.join(&u) {
                        Ok(()) => ControlMsg::Done,
                        Err(m) => error(ErrorCode::Failed, clip(&m)),
                    },
                    Err(_) => error(ErrorCode::Invalid, "a malformed join URI"),
                }
            }
            ControlMsg::SyncRotate => match self.rotate() {
                Ok(()) => ControlMsg::Done,
                Err(m) => error(ErrorCode::Failed, clip(&m)),
            },
            ControlMsg::SyncRecovery => match self.recovery_code() {
                Ok(code) => ControlMsg::RecoveryCode {
                    recovery_code: (*code).clone(),
                },
                Err(m) => error(ErrorCode::NotFound, clip(&m)),
            },
            _ => error(ErrorCode::Protocol, "not a sync request"),
        }
    }

    fn config_changed(&self) {
        self.reload_settings();
        let mut w = lock(&self.inner.wake);
        w.changed = Some(Instant::now());
        drop(w);
        self.inner.cv.notify_all();
    }

    fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.cv.notify_all();
        // Not joined: a round in progress may wait on the network for up
        // to its request timeout, and the daemon's stop must not.
        drop(lock(&self.thread).take());
    }
}
