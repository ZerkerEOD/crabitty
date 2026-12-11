//! The relay agent and watchers (spec 15): enrolment, heartbeats, `bye`,
//! watches granted and held, and the watchers' `host.unreachable` and
//! `host.recovered` events; implements `msg::RelayPort`.
//!
//! Owner: WP-RELAYD (spec 26.3).
//!
//! Threads (spec 3.3): one relay-agent thread sends every request of the
//! daemon key (enrol, heartbeats on time from the injected clock, watches,
//! `bye`), one at a time; one watcher thread per watched relay origin
//! long-polls that relay's inbox for this daemon's device key and raises
//! events on the bus. Control requests ([`RelayService::answer`]) run on
//! the actor's request workers and hand the daemon key's requests to the
//! agent thread, waiting a bounded time for its answer; [`RelayPort::status`]
//! reads a snapshot and never blocks, because the actor calls it on every
//! tick. Every exchange is one `net-fetch` helper process under the relay
//! address policy ([`exchange`]).
//!
//! Untrusted input (threat model B5, B6, and B2 for a watched host's
//! grant): the relay's answers are capped and shape-checked by the relay
//! client; its notices raise nothing unless they open under a key this
//! daemon holds; a slow relay holds only its own thread (every exchange has
//! a deadline, the helper is killed past it, the command queues are
//! bounded); a watched host chooses its relay URL, which the user confirmed
//! (`ctl relay watch`) and which the address policy still applies to.
//!
//! The identity is created on first need and never read at start (a locked
//! keyring would hold the start): [`cached_key_id`] reads the key id this
//! module records in the state file, for the `ServerHello` and the events'
//! `host.id`.

mod agent;
pub mod exchange;
pub mod identity;
pub mod state;
mod watch;

#[cfg(all(test, unix))]
mod daemon_tests;
#[cfg(all(test, unix))]
mod go_tests;
#[cfg(all(test, unix))]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crabitty_crypto::PublicKey;
use crabitty_notify::HostRef;
use crabitty_relay_client::encoding::hex_encode;
use crabitty_relay_client::{
    Clock, EnrollToken, Exchange, Intervals, NotifyKey, RelayUrl, Sequencer,
};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, RelayStatusReply, WatchGranted, WatchRequest,
};
use crabitty_session_proto::text;

use crate::msg::{Bus, RelayMsg, RelayPort, RelayStatus};

pub use exchange::{
    AddressPolicy, Exchanges, HelperExchange, HelperExchanges, Resolve, SystemResolver,
};
pub use state::{STATE_FILE, StateFile};

/// Requests of the daemon key: their own deadline.
pub const AGENT_TIMEOUT: Duration = Duration::from_secs(20);
/// `bye` at a clean stop: the stop waits at most this for the relay.
pub const BYE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a control request waits for the agent thread (a heartbeat in
/// flight, then its own exchange), below the client's 60 s request timeout.
pub const REPLY_WAIT: Duration = Duration::from_secs(50);
/// Retry of an identity or watch key the key store could not give.
pub const KEY_RETRY_MS: u64 = 30_000;
/// Commands queued per thread (a full queue answers "busy").
pub const QUEUE: usize = 16;
/// Longest watcher label kept.
pub const WATCHER_LABEL_MAX: usize = 64;
/// Longest host label sealed or kept.
pub const HOST_LABEL_MAX: usize = 255;

/// The key-store service of watch keys (`K_notify`): `grant-<handle>` on the
/// watched host (to re-seal when its label changes), `held-<handle>` on the
/// watcher (18.3).
#[must_use]
pub fn watch_key_service() -> String {
    format!("{}.relay", crabitty_brand::APP_ID)
}

/// The test-only long-poll wait, `<ENV_PREFIX>_RELAY_POLL_WAIT` (0 to 25 s;
/// the exit tests shorten it with a short heartbeat interval).
#[must_use]
pub fn poll_wait_variable() -> String {
    format!("{}_RELAY_POLL_WAIT", crabitty_brand::ENV_PREFIX)
}

/// The identity key id recorded in the state file of `<state>/sessiond`
/// (`sessiond_dir`), for the `ServerHello`'s `daemon_key_id` and the
/// events' `host.id` (12.1): a file read, never the key store, so the
/// daemon's start never waits on a locked keyring. `None` until the relay
/// (enrolment, a watch, `IdentityRequest`) has loaded or created the key
/// once.
#[must_use]
pub fn cached_key_id(sessiond_dir: &Path) -> Option<[u8; 16]> {
    state::cached_key_id(sessiond_dir)
}

/// What the relay service needs.
#[derive(Clone)]
pub struct RelayOptions {
    /// `<state>/sessiond` (the state file lives here).
    pub sessiond_dir: PathBuf,
    /// The key store (identity, watch keys).
    pub key_store: Option<Arc<dyn crabitty_crypto::KeyStore>>,
    /// This daemon's host as its events name it (sealed into granted
    /// notices).
    pub host: HostRef,
    /// `[relay]`.
    pub config: crabitty_config::remote::Relay,
    /// The plugin tool (`net-fetch`); `None`: the one beside this
    /// executable.
    pub tool: Option<PathBuf>,
    /// The exchanges (`None`: `net-fetch` helpers; tests pass in-process
    /// relays).
    pub exchanges: Option<Arc<dyn Exchanges>>,
    /// The clock (system; tests move a manual one).
    pub clock: Arc<dyn Clock>,
    /// The bus the watchers raise on.
    pub bus: Option<Arc<dyn Bus>>,
    /// Messages to the actor.
    pub to_actor: Arc<dyn Fn(RelayMsg) + Send + Sync>,
    /// The inbox long-poll wait (25 s; [`poll_wait_variable`] in tests).
    pub poll_wait_s: u64,
    /// Longest real wait between clock checks of the relay threads (with
    /// the system clock the threads wake exactly when due; a manual clock
    /// is checked this often).
    pub max_wait: Duration,
}

impl std::fmt::Debug for RelayOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayOptions")
            .field("sessiond_dir", &self.sessiond_dir)
            .field("host", &self.host)
            .field("config", &self.config)
            .field("tool", &self.tool)
            .field("poll_wait_s", &self.poll_wait_s)
            .finish_non_exhaustive()
    }
}

impl RelayOptions {
    /// The daemon's options: system clock, `net-fetch` helpers, the long
    /// poll of 15.4 (or [`poll_wait_variable`] when set).
    #[must_use]
    pub fn new(
        sessiond_dir: PathBuf,
        key_store: Option<Arc<dyn crabitty_crypto::KeyStore>>,
        host: HostRef,
        config: crabitty_config::remote::Relay,
    ) -> Self {
        let poll = std::env::var(poll_wait_variable())
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(crabitty_relay_client::watcher::POLL_WAIT_S, |v| {
                v.min(crabitty_relay_client::watcher::POLL_WAIT_S)
            });
        Self {
            sessiond_dir,
            key_store,
            host,
            config,
            tool: None,
            exchanges: None,
            clock: Arc::new(crabitty_relay_client::SystemClock::new()),
            bus: None,
            to_actor: Arc::new(|_| {}),
            poll_wait_s: poll,
            max_wait: Duration::from_secs(60),
        }
    }

    /// The configured intervals in whole seconds (at least 1).
    #[must_use]
    pub fn intervals(&self) -> Intervals {
        intervals_of(&self.config)
    }
}

fn intervals_of(c: &crabitty_config::remote::Relay) -> Intervals {
    let s = |d: crabitty_config::units::Duration| d.as_millis().div_ceil(1000).max(1);
    Intervals {
        interval_s: s(c.interval),
        deadline_s: s(c.deadline),
    }
}

/// An exchange pinned to one origin that takes the current [`Exchanges`]
/// for every request, so a reloaded `relay.allow_http_private` applies to
/// the agent and the watchers without restarting them.
struct LivePinned {
    exchanges: Arc<Mutex<Arc<dyn Exchanges>>>,
    origin: RelayUrl,
    timeout: Duration,
}

impl crabitty_relay_client::Exchange for LivePinned {
    fn exchange(
        &self,
        r: crabitty_relay_client::HttpRequest,
    ) -> Result<crabitty_relay_client::HttpResponse, crabitty_relay_client::ExchangeError> {
        let ex = Arc::clone(&*lock(&self.exchanges));
        ex.pinned(&self.origin, self.timeout).exchange(r)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log(m: &str) {
    eprintln!("{}: relay: {m}", crabitty_brand::SESSION_BINARY_NAME);
}

/// A request's failure as the control reply carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// Code.
    pub code: ErrorCode,
    /// Message (sanitised before it is sent).
    pub message: String,
}

impl Refusal {
    fn new(code: ErrorCode, m: impl Into<String>) -> Self {
        Self {
            code,
            message: m.into(),
        }
    }
    fn failed(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Failed, m)
    }
    fn msg(&self) -> ControlMsg {
        ControlMsg::Error {
            code: self.code,
            message: text::sanitize(&self.message, text::MESSAGE_MAX),
            about: ErrorAbout::Request,
        }
    }
}

/// What the threads share.
pub(crate) struct Core {
    /// The options at start; `config` holds `[relay]` as last reloaded.
    pub opts: RelayOptions,
    pub config: Mutex<crabitty_config::remote::Relay>,
    pub state: Arc<StateFile>,
    pub ids: Arc<identity::Identities>,
    pub seqs: Arc<Sequencer>,
    exchanges: Arc<Mutex<Arc<dyn Exchanges>>>,
    pub status: Mutex<RelayStatusReply>,
    /// A problem the status shows when nothing else does.
    pub problem: Mutex<Option<String>>,
    /// The agent's last heartbeat result.
    pub last_beat: Mutex<crabitty_session_proto::msg::HeartbeatResult>,
    /// Devices whose paired watch still needs a re-seal after one failed
    /// (mobile spec 18.3), each with the mark's generation; tried again
    /// after each successful heartbeat. One mark per device, at most
    /// [`crabitty_pairing::MAX_DEVICES`] (the registry's own limit).
    pub reseal_due: Mutex<ResealMarks>,
    /// The device registry as it is now, for those retries.
    pub devices: Mutex<Option<DeviceLookup>>,
}

/// A device's registry entry as it is now (`None`: not registered, for
/// instance revoked).
pub type DeviceLookup =
    Arc<dyn Fn(&crabitty_crypto::KeyId) -> Option<crabitty_pairing::DeviceEntry> + Send + Sync>;

/// The re-seal marks: device key id to the generation of its mark.
#[derive(Default)]
pub struct ResealMarks {
    marks: BTreeMap<[u8; 16], u64>,
    next: u64,
}

impl ResealMarks {
    /// Marks `id` (a new generation when already marked); refused beyond
    /// the registry's device limit.
    pub fn mark(&mut self, id: &crabitty_crypto::KeyId) {
        if self.marks.len() >= crabitty_pairing::MAX_DEVICES && !self.marks.contains_key(&id.0) {
            log("a paired watch re-seal could not be remembered: too many");
            return;
        }
        self.next = self.next.wrapping_add(1);
        self.marks.insert(id.0, self.next);
    }

    /// The marks as they are now.
    #[must_use]
    pub fn snapshot(&self) -> Vec<([u8; 16], u64)> {
        self.marks.iter().map(|(k, g)| (*k, *g)).collect()
    }

    /// Removes `id`'s mark if it is still `generation` (a mark made
    /// while a retry ran is kept for the next one).
    pub fn done(&mut self, id: &[u8; 16], generation: u64) {
        if self.marks.get(id) == Some(&generation) {
            self.marks.remove(id);
        }
    }

    /// The generation of `id`'s mark, if marked.
    #[must_use]
    pub fn generation(&self, id: &crabitty_crypto::KeyId) -> Option<u64> {
        self.marks.get(&id.0).copied()
    }

    /// Whether `id` is marked.
    #[must_use]
    pub fn contains(&self, id: &crabitty_crypto::KeyId) -> bool {
        self.marks.contains_key(&id.0)
    }
}

impl Core {
    /// `[relay]` as last reloaded.
    pub fn config(&self) -> crabitty_config::remote::Relay {
        lock(&self.config).clone()
    }

    /// The configured intervals as last reloaded.
    pub fn intervals(&self) -> Intervals {
        intervals_of(&lock(&self.config))
    }

    /// An exchange pinned to `origin` under the current address policy.
    pub fn pinned(&self, origin: &RelayUrl, timeout: Duration) -> Arc<dyn Exchange> {
        Arc::new(LivePinned {
            exchanges: Arc::clone(&self.exchanges),
            origin: origin.clone(),
            timeout,
        })
    }

    /// Writes a watch key to the key store.
    pub fn put_key(&self, name: &str, k: &NotifyKey) -> Result<(), String> {
        let store = self.ids.store().ok_or("this daemon has no key store")?;
        store
            .put(&watch_key_service(), name, k.bytes())
            .map_err(|e| format!("the key store refused the watch key: {e}"))
    }

    /// Reads a watch key from the key store.
    pub fn get_key(&self, name: &str) -> Result<NotifyKey, String> {
        let store = self.ids.store().ok_or("this daemon has no key store")?;
        let v = store
            .get(&watch_key_service(), name)
            .map_err(|e| format!("watch key: {e}"))?
            .ok_or("the watch key is missing from the key store")?;
        let v = crabitty_crypto::zeroize::Zeroizing::new(v);
        let k: [u8; 32] = v
            .as_slice()
            .try_into()
            .map_err(|_| "the stored watch key is not 32 bytes")?;
        Ok(NotifyKey::from_bytes(k))
    }

    /// Removes a watch key (best effort).
    pub fn delete_key(&self, name: &str) {
        if let Some(store) = self.ids.store()
            && let Err(e) = store.delete(&watch_key_service(), name)
        {
            log(&format!("cannot remove a watch key: {e}"));
        }
    }

    pub fn raise(&self, e: crabitty_notify::Event) {
        if let Some(b) = &self.opts.bus {
            b.raise(e);
        }
    }

    pub fn to_actor(&self, m: RelayMsg) {
        (self.opts.to_actor)(m);
    }
}

/// The relay agent and watchers of one daemon.
pub struct RelayService {
    core: Arc<Core>,
    /// The helper exchanges built at start (`None` when the options gave
    /// their own): rebuilt when `relay.allow_http_private` is reloaded.
    helper: Option<HelperExchanges>,
    agent: Mutex<Option<(SyncSender<agent::Cmd>, std::thread::JoinHandle<()>)>>,
    watchers: Mutex<HashMap<String, watch::Handle>>,
    cancel: Arc<AtomicBool>,
    stopped: AtomicBool,
}

impl std::fmt::Debug for RelayService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayService")
            .field("opts", &self.core.opts)
            .finish_non_exhaustive()
    }
}

fn hex16(s: &str) -> Option<[u8; 16]> {
    crabitty_relay_client::encoding::hex_decode::<16>(s)
}

impl RelayService {
    /// The daemon identity's one loader (supporter-services 13.4, J2): the
    /// relay agent, the device registry and the TLS listener share it, so
    /// the daemon signs and presents one key, and a daemon key switch (7.7)
    /// reloads it in one place ([`identity::Identities::reload`]).
    #[must_use]
    pub fn identities(&self) -> Arc<identity::Identities> {
        Arc::clone(&self.core.ids)
    }

    /// Opens the state file and starts the agent thread and a watcher
    /// thread per relay of the held watches. Never touches the key store
    /// or the network on the calling thread.
    ///
    /// # Errors
    /// The state file is unsafe or malformed (it is left as it is: the
    /// relay stays off rather than lose its seq counters), or no thread.
    pub fn start(opts: RelayOptions) -> Result<Arc<Self>, String> {
        let state = StateFile::open(&opts.sessiond_dir)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let helper = HelperExchanges {
            tool: opts.tool.clone().unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
                    .unwrap_or_else(|| PathBuf::from(crabitty_brand::PLUGIN_TOOL_BINARY_NAME))
            }),
            allow_http_private: opts.config.allow_http_private,
            resolver: Arc::new(SystemResolver),
            cancel: Arc::clone(&cancel),
        };
        let exchanges: Arc<dyn Exchanges> = match &opts.exchanges {
            Some(e) => Arc::clone(e),
            None => Arc::new(helper.clone()),
        };
        let helper = opts.exchanges.is_none().then_some(helper);
        let core = Arc::new(Core {
            ids: Arc::new(identity::Identities::new(
                opts.key_store.clone(),
                Arc::clone(&state),
            )),
            seqs: Arc::new(Sequencer::new(Box::new(state::StateSeqStore(Arc::clone(
                &state,
            ))))),
            exchanges: Arc::new(Mutex::new(exchanges)),
            status: Mutex::new(RelayStatusReply::default()),
            problem: Mutex::new(None),
            last_beat: Mutex::new(crabitty_session_proto::msg::HeartbeatResult::Never),
            reseal_due: Mutex::new(ResealMarks::default()),
            devices: Mutex::new(None),
            config: Mutex::new(opts.config.clone()),
            state,
            opts,
        });
        let svc = Arc::new(Self {
            helper,
            core: Arc::clone(&core),
            agent: Mutex::new(None),
            watchers: Mutex::new(HashMap::new()),
            cancel,
            stopped: AtomicBool::new(false),
        });
        svc.refresh_status();
        let (tx, rx) = sync_channel(QUEUE);
        let join = agent::spawn(Arc::clone(&core), rx)?;
        *lock(&svc.agent) = Some((tx, join));
        let held = core.state.get().held;
        for h in held {
            svc.watcher_for(&h.relay)?;
        }
        Ok(svc)
    }

    /// Rebuilds the status snapshot's enrolment and watch lists from the
    /// state (the threads update the live fields).
    fn refresh_status(&self) {
        watch::refresh_status(&self.core);
        agent::refresh_status(&self.core);
    }

    /// The watcher thread of an origin, started if needed.
    fn watcher_for(&self, origin: &str) -> Result<SyncSender<watch::Cmd>, String> {
        let mut w = lock(&self.watchers);
        if let Some(h) = w.get(origin)
            && !h.finished()
        {
            return Ok(h.tx.clone());
        }
        let relay = RelayUrl::parse(origin).map_err(|e| e.to_string())?;
        let h = watch::spawn(Arc::clone(&self.core), relay)?;
        let tx = h.tx.clone();
        w.insert(origin.to_string(), h);
        Ok(tx)
    }

    /// Sends a command to an origin's watcher thread; a thread that ended
    /// at that moment (its last watch went) is replaced.
    fn send_watch(&self, origin: &str, mut cmd: watch::Cmd) -> Result<(), Refusal> {
        use std::sync::mpsc::TrySendError;
        for _ in 0..3 {
            let tx = self.watcher_for(origin).map_err(Refusal::failed)?;
            match tx.try_send(cmd) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(_)) => {
                    return Err(Refusal::new(
                        ErrorCode::Limited,
                        "the watcher is busy; try again",
                    ));
                }
                Err(TrySendError::Disconnected(c)) => {
                    cmd = c;
                    if let Some(h) = lock(&self.watchers).remove(origin) {
                        let end = std::time::Instant::now() + Duration::from_secs(1);
                        while !h.finished() && std::time::Instant::now() < end {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        h.join_if_finished();
                    }
                }
            }
        }
        Err(Refusal::failed("the watcher thread did not start"))
    }

    fn agent_call<T: Send + 'static>(
        &self,
        make: impl FnOnce(SyncSender<Result<T, Refusal>>) -> agent::Cmd,
    ) -> Result<T, Refusal> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(Refusal::failed("the daemon is stopping"));
        }
        let tx = lock(&self.agent)
            .as_ref()
            .map(|(tx, _)| tx.clone())
            .ok_or_else(|| Refusal::failed("the relay agent is not running"))?;
        let (rtx, rrx) = sync_channel(1);
        tx.try_send(make(rtx))
            .map_err(|_| Refusal::new(ErrorCode::Limited, "the relay agent is busy; try again"))?;
        recv(&rrx)
    }

    /// Enrols with `url` using `token` (spec 15.2 step 2). The token is
    /// wiped when the exchange is done.
    ///
    /// # Errors
    /// The URL, the policy, the identity, the relay or the state file.
    pub fn enroll_with(&self, url: &str, token: &str) -> Result<(), Refusal> {
        let url =
            RelayUrl::parse(url).map_err(|e| Refusal::new(ErrorCode::Invalid, e.to_string()))?;
        let token = EnrollToken::parse(token)
            .map_err(|e| Refusal::new(ErrorCode::Invalid, e.to_string()))?;
        self.agent_call(|reply| agent::Cmd::Enroll { url, token, reply })
    }

    /// Grants a watch on this daemon (the watched host, spec 15.2 (b)).
    ///
    /// # Errors
    /// Not enrolled, a bad device key, the watch limit, the key store or
    /// the relay.
    pub fn grant(&self, r: &WatchRequest) -> Result<WatchGranted, Refusal> {
        let device = PublicKey::from_sec1(&r.device_key)
            .map_err(|_| Refusal::new(ErrorCode::Invalid, "the device key is not a P-256 point"))?;
        let label = text::sanitize(&r.watcher_label, WATCHER_LABEL_MAX);
        self.agent_call(|reply| agent::Cmd::Grant {
            device,
            label,
            reply,
        })
    }

    /// Removes a watch this daemon granted (`Unwatch`).
    ///
    /// # Errors
    /// Unknown handle, or the relay refused (the grant is kept so the
    /// removal can be retried).
    pub fn unwatch(&self, handle: [u8; 16]) -> Result<(), Refusal> {
        self.agent_call(|reply| agent::Cmd::Unwatch { handle, reply })
    }

    /// This daemon's (device) identity, created if needed
    /// (`IdentityRequest`). Blocks on the key store.
    ///
    /// # Errors
    /// The key store.
    pub fn identity(&self) -> Result<([u8; 16], Vec<u8>), Refusal> {
        let id = self.core.ids.get(true).map_err(Refusal::failed)?;
        Ok((id.key_id().0, id.public().sec1().to_vec()))
    }

    /// Installs a granted watch (the watcher, spec 15.2 (c)): its key goes
    /// to the key store, the watch to the state file, then the relay's
    /// watcher thread holds it. The user confirmed the relay's origin
    /// before (`ctl relay watch`); the address policy applies to it.
    ///
    /// # Errors
    /// A malformed grant, the watch limit, the key store or the state file.
    pub fn install_watch(&self, g: &WatchGranted) -> Result<(), Refusal> {
        let invalid = |m: &str| Refusal::new(ErrorCode::Invalid, m);
        let relay = RelayUrl::parse(&g.relay_url).map_err(|_| invalid("the relay URL"))?;
        let id_ok = g.host_id.len() == 16
            && g.host_id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        if !id_ok {
            return Err(invalid("the host id"));
        }
        if g.deadline_s == 0 {
            return Err(invalid("the deadline"));
        }
        let handle = hex_encode(&g.handle);
        let label = text::sanitize(&g.host_label, HOST_LABEL_MAX);
        let st = self.core.state.get();
        if st.held.len() >= state::MAX_HELD && !st.held.iter().any(|h| h.handle == handle) {
            return Err(Refusal::new(ErrorCode::Limit, "too many watches held"));
        }
        let key = NotifyKey::from_bytes(g.k_notify);
        let name = format!("held-{handle}");
        self.core.put_key(&name, &key).map_err(Refusal::failed)?;
        let held = state::Held {
            handle: handle.clone(),
            host_id: g.host_id.clone(),
            host_label: label.clone(),
            relay: relay.origin().to_string(),
            deadline_s: g.deadline_s,
            created_ms: self.core.opts.clock.wall_ms(),
        };
        let previous = self
            .core
            .state
            .update(|s| {
                let before = s
                    .held
                    .iter()
                    .position(|h| h.handle == handle)
                    .map(|i| s.held.remove(i));
                s.held.push(held.clone());
                before
            })
            .map_err(|e| {
                self.core.delete_key(&name);
                Refusal::failed(format!("the relay state could not be written: {e}"))
            })?;
        // A handle re-pointed at another relay leaves the old thread.
        if let Some(p) = previous
            && p.relay != held.relay
            && let Some(w) = lock(&self.watchers).get(&p.relay)
        {
            let _ = w.tx.try_send(watch::Cmd::Release(g.handle));
        }
        watch::refresh_status(&self.core);
        self.send_watch(
            relay.origin(),
            watch::Cmd::Hold(crabitty_relay_client::HeldWatch {
                handle: g.handle,
                key,
                host_id: g.host_id.clone(),
                host_label: label,
                deadline_s: g.deadline_s,
            }),
        )
    }

    /// Removes the watches held on a host (`UnwatchHost`).
    ///
    /// # Errors
    /// None held, or the state file.
    pub fn unwatch_host(&self, host_id: &str) -> Result<(), Refusal> {
        let removed = self
            .core
            .state
            .update(|s| {
                let (gone, keep): (Vec<_>, Vec<_>) =
                    s.held.drain(..).partition(|h| h.host_id == host_id);
                s.held = keep;
                gone
            })
            .map_err(|e| Refusal::failed(format!("the relay state could not be written: {e}")))?;
        if removed.is_empty() {
            return Err(Refusal::new(
                ErrorCode::NotFound,
                "no watch is held on that host",
            ));
        }
        for h in &removed {
            // A thread that already ended holds nothing; do not start one
            // just to release.
            if let Some(handle) = hex16(&h.handle)
                && let Some(w) = lock(&self.watchers).get(&h.relay)
            {
                let _ = w.tx.try_send(watch::Cmd::Release(handle));
            }
            self.core.delete_key(&format!("held-{}", h.handle));
        }
        watch::refresh_status(&self.core);
        Ok(())
    }

    /// Answers a relay control request of spec 6.4 (`IdentityRequest`,
    /// `WatchRequest`, `WatchInstall`, `Unwatch`, `UnwatchHost`,
    /// `RelayEnroll`, `RelayStatus`). Blocking: call it on a request
    /// worker, never the actor. `admin`: the peer is an admin with a
    /// read-write ceiling and no read-only attachment on that connection
    /// (every request but `RelayStatus` needs it, 6.4).
    #[must_use]
    pub fn answer(&self, admin: bool, c: ControlMsg) -> ControlMsg {
        let needs_admin = !matches!(c, ControlMsg::RelayStatus);
        if needs_admin && !admin {
            return Refusal::new(ErrorCode::Forbidden, "an admin request").msg();
        }
        let r = match c {
            ControlMsg::RelayStatus => Ok(ControlMsg::RelayStatusReply(self.status())),
            ControlMsg::IdentityRequest => self
                .identity()
                .map(|(key_id, public)| ControlMsg::IdentityKey { key_id, public }),
            ControlMsg::WatchRequest(r) => self.grant(&r).map(ControlMsg::WatchGranted),
            ControlMsg::WatchInstall { granted } => {
                self.install_watch(&granted).map(|()| ControlMsg::Done)
            }
            ControlMsg::Unwatch { handle } => self.unwatch(handle).map(|()| ControlMsg::Done),
            ControlMsg::UnwatchHost { host_id } => {
                self.unwatch_host(&host_id).map(|()| ControlMsg::Done)
            }
            ControlMsg::RelayEnroll { url, token } => {
                let token = crabitty_crypto::zeroize::Zeroizing::new(token);
                self.enroll_with(&url, &token).map(|()| ControlMsg::Done)
            }
            _ => Err(Refusal::new(ErrorCode::Invalid, "not a relay request")),
        };
        r.unwrap_or_else(|e| e.msg())
    }

    /// Stops the relay threads. `clean`: the daemon stops cleanly (not a
    /// live upgrade), so the agent sends `bye` (unless
    /// `relay.alert_on_clean_stop`). The stop never waits long for a relay:
    /// if the agent is still busy with an earlier exchange after
    /// [`BYE_TIMEOUT`] and the helper's slack, every exchange in flight is
    /// cancelled (its helper killed) and `bye` is given up (the relay will
    /// alert, as for any unclean stop); watcher threads are cancelled the
    /// same way.
    pub fn stop(&self, clean: bool) {
        use std::sync::mpsc::TrySendError;
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let agent = lock(&self.agent).take();
        if let Some((tx, join)) = agent {
            let bye = clean && !self.core.config().alert_on_clean_stop;
            let (rtx, rrx) = sync_channel(1);
            let sent = match tx.try_send(agent::Cmd::Stop { bye, reply: rtx }) {
                Ok(()) => true,
                Err(TrySendError::Full(cmd)) => {
                    // A full queue: cancel what is queued so it drains.
                    self.cancel.store(true, Ordering::Release);
                    tx.send(cmd).is_ok()
                }
                Err(TrySendError::Disconnected(_)) => false,
            };
            if sent {
                let patience = BYE_TIMEOUT + exchange::HELPER_SLACK + Duration::from_secs(1);
                if rrx.recv_timeout(patience).is_err() {
                    self.cancel.store(true, Ordering::Release);
                    let _ = rrx.recv_timeout(Duration::from_secs(1));
                }
            }
            drop(tx);
            if join.is_finished() {
                let _ = join.join();
            }
        }
        self.cancel.store(true, Ordering::Release);
        let watchers: Vec<watch::Handle> = lock(&self.watchers).drain().map(|(_, h)| h).collect();
        for h in &watchers {
            let _ = h.tx.try_send(watch::Cmd::Stop);
        }
        let end = std::time::Instant::now() + BYE_TIMEOUT;
        for h in watchers {
            while !h.finished() && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            h.join_if_finished();
        }
    }

    /// Takes a reloaded `[relay]` (hot reload, owner spec 5.4):
    /// `allow_http_private` applies to the next exchange of the agent and
    /// of every watcher; `alert_on_clean_stop` at the stop; `interval` and
    /// `deadline` travel with the next heartbeat (the relay confirms
    /// them); a changed `url` makes the agent check the recorded enrolment
    /// against it again, as at start (a mismatch stops the heartbeats with
    /// a status problem until the host enrols with that relay).
    pub fn reconfigure(&self, c: &crabitty_config::remote::Relay) {
        let old = std::mem::replace(&mut *lock(&self.core.config), c.clone());
        if old == *c {
            return;
        }
        if old.allow_http_private != c.allow_http_private
            && let Some(h) = &self.helper
        {
            let mut h = h.clone();
            h.allow_http_private = c.allow_http_private;
            *lock(&self.core.exchanges) = Arc::new(h);
        }
        // The agent compares the configuration it last took on every
        // turn of its loop; a full queue means it is turning anyway.
        if let Some((tx, _)) = lock(&self.agent).as_ref() {
            let _ = tx.try_send(agent::Cmd::Wake);
        }
    }

    /// The exchanges in use (supporter-services 9.6: the grant agent's
    /// requests go through the same `net-fetch` helper and address policy,
    /// pinned to each service's origin).
    #[must_use]
    pub fn exchanges(&self) -> Arc<dyn Exchanges> {
        Arc::clone(&*lock(&self.core.exchanges))
    }

    fn agent_send<T: Send + 'static>(
        &self,
        make: impl FnOnce(SyncSender<Result<T, crabitty_relay_client::RelayError>>) -> agent::Cmd,
    ) -> Result<T, crabitty_relay_client::RelayError> {
        use crabitty_relay_client::RelayError;
        if self.stopped.load(Ordering::Acquire) {
            return Err(RelayError::NotEnrolled);
        }
        let tx = lock(&self.agent)
            .as_ref()
            .map(|(tx, _)| tx.clone())
            .ok_or(RelayError::NotEnrolled)?;
        let (rtx, rrx) = sync_channel(1);
        tx.try_send(make(rtx)).map_err(|_| RelayError::Busy)?;
        rrx.recv_timeout(REPLY_WAIT)
            .unwrap_or(Err(RelayError::Exchange(
                crabitty_relay_client::ExchangeError::Timeout,
            )))
    }

    /// The seq store's view (tests; the relay tests are Unix only).
    #[cfg(all(test, unix))]
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// Wakes every relay thread (tests moving a manual clock).
    pub fn wake(&self) {
        if let Some((tx, _)) = lock(&self.agent).as_ref() {
            let _ = tx.try_send(agent::Cmd::Wake);
        }
        for h in lock(&self.watchers).values() {
            let _ = h.tx.try_send(watch::Cmd::Wake);
        }
    }
}

fn recv<T>(rx: &Receiver<Result<T, Refusal>>) -> Result<T, Refusal> {
    rx.recv_timeout(REPLY_WAIT).unwrap_or_else(|_| {
        Err(Refusal::new(
            ErrorCode::Timeout,
            "the relay agent did not answer in time",
        ))
    })
}

impl RelayPort for RelayService {
    fn watch_request(&self, r: WatchRequest) -> Result<WatchGranted, String> {
        self.grant(&r).map_err(|e| e.message)
    }

    fn install(&self, g: WatchGranted) -> Result<(), String> {
        self.install_watch(&g).map_err(|e| e.message)
    }

    fn enroll(&self, url: &str, token: &str) -> Result<(), String> {
        self.enroll_with(url, token).map_err(|e| e.message)
    }

    fn status(&self) -> RelayStatus {
        lock(&self.core.status).clone()
    }

    fn answer(&self, admin: bool, c: ControlMsg) -> ControlMsg {
        Self::answer(self, admin, c)
    }

    fn stop(&self, clean: bool) {
        Self::stop(self, clean);
    }

    fn reconfigure(&self, relay: &crabitty_config::remote::Relay) {
        Self::reconfigure(self, relay);
    }
}

impl RelayService {
    /// Mobile spec 18.3: re-seals the watch this daemon granted to
    /// `device` with the key of its new `K_notify` epoch (`PUT
    /// /v1/watch/{handle}`, `push` kept as `relay.json` records it), so
    /// `unreachable` notices and pushes stay readable after the epoch
    /// rolled over. `Ok(false)`: no watch was granted to that device.
    /// Blocking (the relay): never on the actor.
    ///
    /// # Errors
    /// The relay agent is not running or busy, the relay refused, or the
    /// key store or the state file failed.
    pub fn reseal_paired(&self, device: &PublicKey, k_notify: &[u8; 32]) -> Result<bool, String> {
        let (device, key) = (device.clone(), NotifyKey::from_bytes(*k_notify));
        self.agent_call(|reply| agent::Cmd::Reseal { device, key, reply })
            .map_err(|e| e.message)
    }

    /// [`RelayService::reseal_paired`] for a registry entry whose sealing
    /// epoch just changed: its `K_notify` of that epoch comes from the key
    /// store (the service agent stored it before recording the epoch).
    /// A failure is logged and the device marked: the agent thread tries
    /// again after the relay's next successful heartbeat, with the
    /// device's entry as it is then.
    pub fn reseal_on_epoch(&self, e: &crabitty_pairing::DeviceEntry) {
        let id = e.key_id();
        let generation = lock(&self.core.reseal_due).generation(&id);
        let Some(store) = self.core.ids.store() else {
            return;
        };
        // 10.2 as amended: the epoch notices are sealed with (the
        // acknowledged one, else the previous).
        let k = match crate::push::load_k_notify(&**store, &id, e.sealing_epoch()) {
            Ok(k) => k,
            Err(m) => {
                log(&format!("cannot re-seal a paired watch: {m}"));
                lock(&self.core.reseal_due).mark(&id);
                return;
            }
        };
        match self.reseal_paired(&e.key, &k) {
            // Sealed with this entry's epoch (or no watch): an older
            // failure's mark is settled.
            Ok(_) => {
                if let Some(g) = generation {
                    lock(&self.core.reseal_due).done(&id.0, g);
                }
            }
            Err(m) => {
                log(&format!("cannot re-seal a paired watch: {m}"));
                lock(&self.core.reseal_due).mark(&id);
            }
        }
    }

    /// Where the retries of failed re-seals read a device's entry (the
    /// device registry; set once at start).
    pub fn set_device_lookup(&self, f: DeviceLookup) {
        *lock(&self.core.devices) = Some(f);
    }

    /// Whether a re-seal for `id` is still to be tried again (tests; the
    /// relay tests are Unix only).
    #[cfg(all(test, unix))]
    pub(crate) fn reseal_pending(&self, id: &crabitty_crypto::KeyId) -> bool {
        lock(&self.core.reseal_due).contains(id)
    }
}

/// Supporter-services 10.1 to 10.3: every request of the daemon key goes
/// through the agent thread, so the key has one request in flight.
impl crate::push::RelayLink for RelayService {
    fn enrolled(&self) -> Option<String> {
        self.status().enrollment.map(|e| e.url)
    }

    fn send_push(
        &self,
        push_id: &[u8; 16],
        sealed: &[u8],
        collapse: Option<&[u8; 16]>,
    ) -> Result<crabitty_relay_client::PushOutcome, crabitty_relay_client::RelayError> {
        let (push_id, sealed, collapse) = (*push_id, sealed.to_vec(), collapse.copied());
        self.agent_send(|reply| agent::Cmd::SendPush {
            push_id,
            sealed,
            collapse,
            reply,
        })
    }

    fn present_grant(&self, grant: &str) -> Result<(), crabitty_relay_client::RelayError> {
        let grant = crabitty_crypto::zeroize::Zeroizing::new(grant.to_owned());
        self.agent_send(|reply| agent::Cmd::PresentGrant { grant, reply })
    }

    fn watch_paired(
        &self,
        device: &PublicKey,
        label: &str,
        k_notify: &[u8; 32],
        push: bool,
    ) -> Result<crate::push::PairedWatch, String> {
        let (device, key) = (device.clone(), NotifyKey::from_bytes(*k_notify));
        let label = text::sanitize(label, WATCHER_LABEL_MAX);
        let g = self
            .agent_call(|reply| agent::Cmd::GrantKeyed {
                device,
                label,
                key,
                push,
                reply,
            })
            .map_err(|e| e.message)?;
        Ok(crate::push::PairedWatch {
            handle: g.handle,
            relay_url: g.relay_url,
            host_id: g.host_id,
            deadline_s: g.deadline_s,
        })
    }
}

impl Drop for RelayService {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
