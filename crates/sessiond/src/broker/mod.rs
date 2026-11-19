//! The daemon's broker link (supporter-services spec 8.3 to 8.5): the
//! control socket with the deposited tunnel grant, data sockets served as
//! TLS server connections, tickets and `TicketRenew`, the deny list on
//! revocation, re-registration after a key rotation. It implements
//! `crate::msg::BrokerPort`.
//!
//! [`BrokerService`] runs one service thread that owns the link's life:
//!
//! - **Configuration** (`[broker]`, `[services] tunnel`, 19; live): the link
//!   runs while `broker.enabled` and a tunnel URL are set, the device
//!   registry is usable (a refused `devices.json` keeps it off, 4.2) and
//!   the daemon identity loads. The identity and the routing id are loaded
//!   on the service thread, never on the caller's (a locked keyring would
//!   hold it, 18.3 of the Phase 5 spec).
//! - **Registration** through the broker client crate's `DaemonLink`
//!   (registration with proof of possession, pings, the silence rule,
//!   reconnection with backoff 1 s doubling to 60 s with ±20 % jitter).
//! - **Grants** (9.4, 9.6): the link presents the tunnel grant the service
//!   agent holds (`ServicesPort::tunnel_grant`, for this daemon key and the
//!   `tunnel` service only). When the broker asks for a grant
//!   (`NeedsGrant`, a `401` or 4401), the service asks the service agent
//!   again at every tick and hands a new grant on; it never looks at a
//!   limit's value (the broker's `ok` limits are shown, never interpreted).
//! - **Deny list** (8.5; J2): the Go broker keeps denied ticket ids in
//!   memory only, so the service queues the registry's denied ids
//!   (`DevicesPort::denied_tickets`) and its own (tickets it issued for
//!   `TicketRenew` to a device revoked since, [`tickets::Book`]) at every
//!   start and before every reconnection; a `deny_full` refusal rotates the
//!   routing id (a new route starts with an empty list).
//! - **Data sockets** ([`serve`]): each is a TLS server connection of kind
//!   `Broker` handed to the listener's post-handshake path; the exporter
//!   reaches `ConnInfo.exporter` through the connection sink.
//! - **Tickets** (8.4): `ticket(device)` signs a 24 h multi-use ticket for a
//!   paired device and a 10-minute single-use one for an invitation (the
//!   all-zero key id), only while registered.
//! - **Daemon key switch** (7.7; [`BrokerService::daemon_switched`]): the
//!   link and the brokered connections of the old key end, a new link
//!   registers the same routing id with the new key (the broker then
//!   forgets the old key's deny list and the service sends it again).

pub mod link;
pub mod serve;
pub mod tickets;

#[cfg(test)]
mod hosted_tests;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_broker_client::{BrokerUrl, FLAG_SINGLE_USE, Ticket};
use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{KeyId, KeySigner};
use crabitty_grant::Service;
use crabitty_session_proto::msg::DaemonCounters;

use crate::listen::{AccessSink, ConnSink, KeyLoader, Listen, ListenDeps, NetLimits};
use crate::msg::{BrokerPort, BrokerState, DevicesPort, ServicesPort};

pub use link::{Connector, Link, LinkStart, ReconnectHook, SystemConnector};
pub use serve::ServeCounters;

/// How often a link that could not start (a locked key store, a failed
/// registry write) is tried again.
const RETRY_START: Duration = Duration::from_secs(60);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The daemon's broker routing id (8.3): 128 random bits kept in
/// `devices.json` by the device registry, its only owner (27.4).
pub trait RoutingIds: Send + Sync {
    /// The routing id, created and stored at first need.
    fn routing_id(&self) -> Result<[u8; 16], String>;
    /// A new routing id, stored (after a `deny_full`, 8.5; `devices
    /// rotate-route`, 8.3).
    fn rotate_routing_id(&self) -> Result<[u8; 16], String>;
}

/// What `[broker]` and `[services] tunnel` ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// The broker (the tunnel service's URL, without credential).
    pub url: BrokerUrl,
    /// `broker.allow_plain_private` (8.7).
    pub allow_plain_private: bool,
}

/// The link the configuration asks for: `None` when `[broker]` is off or no
/// tunnel URL is set; an error for an unusable URL or `enabled` without
/// one (the link is then off).
pub fn wanted(c: &crabitty_config::Config) -> Result<Option<Wanted>, String> {
    if !c.broker.enabled {
        return Ok(None);
    }
    let t = c.services.tunnel.trim();
    if t.is_empty() {
        return Err("broker.enabled is set without services.tunnel".into());
    }
    let url = BrokerUrl::parse(t, c.broker.allow_plain_private)?;
    Ok(Some(Wanted {
        url,
        allow_plain_private: c.broker.allow_plain_private,
    }))
}

/// The broker's URL as devices get it (`TicketIssued`, the pairing URI's
/// `b`): the service-URL form `https://host[:port][/path]` (`http://` for a
/// plain broker), which both the pairing URI's check (`ServiceUrl`, 7.2)
/// and the broker client's parser (`BrokerUrl`, which also takes it) accept.
/// `BrokerUrl`'s own `Display` writes `wss://`, which the pairing URI
/// refuses.
#[must_use]
pub fn device_url(u: &BrokerUrl) -> String {
    let scheme = if u.is_tls() { "https" } else { "http" };
    format!("{scheme}://{}{}", u.host_header(), u.endpoint(""))
}

/// Everything the service needs.
pub struct BrokerOptions {
    /// The daemon identity's one loader (13.4; may block).
    pub keys: KeyLoader,
    /// The device registry (lookup, the unpaired path, revocations, the
    /// denied ticket ids); `None` keeps the link off.
    pub devices: Option<Arc<dyn DevicesPort>>,
    /// The routing id's store (the registry); `None` keeps the link off.
    pub routes: Option<Arc<dyn RoutingIds>>,
    /// Starts links ([`SystemConnector`] in the product).
    pub connector: Arc<dyn Connector>,
    /// The access log (the listener's failure summaries only).
    pub access: Option<AccessSink>,
    /// The listener's failure summaries as events (`device.auth_failed`).
    pub alert: Option<crate::listen::AlertSink>,
    /// The daemon's log.
    pub log: crate::conn::LogSink,
    /// The pre-authentication, unpaired and per-device bounds (6.3).
    pub limits: NetLimits,
    /// How often the service looks at the link (grants, `deny_full`): 5 s
    /// in the product, the link's own poll.
    pub tick: Duration,
    /// Wall time, Unix ms (ticket expiries).
    pub wall_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The rate buckets' clock.
    pub clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl std::fmt::Debug for BrokerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerOptions")
            .field("limits", &self.limits)
            .field("tick", &self.tick)
            .finish_non_exhaustive()
    }
}

impl BrokerOptions {
    /// The product's options: the system connector, the specification's
    /// bounds and timers, the system clocks.
    #[must_use]
    pub fn new(
        keys: KeyLoader,
        devices: Option<Arc<dyn DevicesPort>>,
        routes: Option<Arc<dyn RoutingIds>>,
        log: crate::conn::LogSink,
    ) -> Self {
        Self {
            keys,
            devices,
            routes,
            connector: Arc::new(SystemConnector::default()),
            access: None,
            alert: None,
            log,
            limits: NetLimits::default(),
            tick: Duration::from_secs(5),
            wall_ms: Arc::new(crate::persist::now_ms),
            clock: Arc::new(Instant::now),
        }
    }
}

/// One running link with what belongs to it.
struct Running {
    wanted: Wanted,
    key: Arc<dyn KeySigner>,
    link: Arc<dyn Link>,
    sink: Arc<serve::GenSink>,
    listen: Arc<Listen>,
    /// The grant the link holds (wiped when dropped).
    grant: Option<Zeroizing<String>>,
    generation: u64,
}

impl Running {
    /// Ends it: no new data socket is served, the link stops (its thread
    /// ends) and every brokered connection of this generation closes. Never
    /// called with the state lock held (the link's reconnection hook takes
    /// it).
    fn end(self) {
        self.sink.set(None);
        self.link.stop();
        self.listen.stop();
    }
}

#[derive(Default)]
struct State {
    /// The sink of accepted connections (set once by `attach`).
    sink: Option<Arc<dyn ConnSink>>,
    /// The service agent (the tunnel grant).
    services: Option<Arc<dyn ServicesPort>>,
    wanted: Option<Wanted>,
    /// Why the link is not running as configured.
    error: Option<String>,
    /// The daemon key switched or the routing id must change.
    restart: bool,
    rotate: bool,
    stopped: bool,
    /// The service thread has something to do now.
    dirty: bool,
    running: Option<RunningInfo>,
    book: tickets::Book,
    generation: u64,
}

/// What other threads read of the running link (the link itself and its
/// key; the generation's resources stay with the service thread).
#[derive(Clone)]
struct RunningInfo {
    key: Arc<dyn KeySigner>,
    rid: [u8; 16],
    link: Arc<dyn Link>,
    url: BrokerUrl,
    generation: u64,
    /// The generation's listener (its unpaired and authentication
    /// counters, `DaemonInfo`).
    listen: Arc<Listen>,
}

struct Inner {
    o: BrokerOptions,
    gates: Arc<serve::Gates>,
    state: Mutex<State>,
    cv: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Set by the service thread when it has ended.
    done: (Mutex<bool>, Condvar),
}

/// The broker link service; implements [`BrokerPort`].
pub struct BrokerService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for BrokerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerService")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl BrokerService {
    /// The service, not running yet ([`BrokerService::attach`] starts it
    /// once the connection layer exists). Registers the revocation
    /// listener with the registry.
    #[must_use]
    pub fn new(o: BrokerOptions) -> Arc<Self> {
        let gates = Arc::new(serve::Gates::new(o.limits, Arc::clone(&o.clock)));
        let inner = Arc::new(Inner {
            o,
            gates,
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            thread: Mutex::new(None),
            done: (Mutex::new(false), Condvar::new()),
        });
        if let Some(d) = &inner.o.devices {
            let weak = Arc::downgrade(&inner);
            d.on_revoke(Box::new(move |id| {
                if let Some(i) = weak.upgrade() {
                    i.revoked(id);
                }
            }));
        }
        Arc::new(Self { inner })
    }

    /// Joins the service agent (the tunnel grant, 9.6). Set at most once;
    /// a later call replaces it.
    pub fn set_services(&self, s: Arc<dyn ServicesPort>) {
        let mut st = lock(&self.inner.state);
        st.services = Some(s);
        st.dirty = true;
        drop(st);
        self.inner.cv.notify_all();
    }

    /// Starts the service thread with the connection layer and the
    /// configuration at start. Idempotent (a second call only reconfigures).
    pub fn attach(&self, sink: Arc<dyn ConnSink>, c: &crabitty_config::Config) {
        {
            let mut st = lock(&self.inner.state);
            if st.stopped {
                return;
            }
            st.sink = Some(sink);
        }
        self.apply(c);
        let mut t = lock(&self.inner.thread);
        if t.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        match std::thread::Builder::new()
            .name("broker-service".into())
            .spawn(move || run(&weak))
        {
            Ok(h) => *t = Some(h),
            Err(e) => {
                let why = format!("the broker service did not start: {e}");
                (self.inner.o.log)(&why);
                lock(&self.inner.state).error = Some(why);
            }
        }
    }

    /// After a daemon key switch (7.7): the link and the brokered
    /// connections of the old key end and a new link registers with the
    /// new key (`DeviceService::on_daemon_switch`).
    pub fn daemon_switched(&self) {
        let mut st = lock(&self.inner.state);
        st.restart = true;
        st.dirty = true;
        drop(st);
        self.inner.cv.notify_all();
    }

    /// A new routing id (8.3, `devices rotate-route`): the link registers
    /// it; every device then needs a ticket for the new route.
    pub fn rotate_route(&self) {
        let mut st = lock(&self.inner.state);
        st.rotate = true;
        st.dirty = true;
        drop(st);
        self.inner.cv.notify_all();
    }

    /// Why the link is not running as configured, if it is not.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        lock(&self.inner.state).error.clone()
    }

    /// The named limits the broker said it enforces (shown, never
    /// interpreted; 9.4).
    #[must_use]
    pub fn limits(&self) -> BTreeMap<String, u64> {
        self.link().map(|l| l.limits()).unwrap_or_default()
    }

    /// The latest refusal that did not end the registration.
    #[must_use]
    pub fn last_refusal(&self) -> Option<(String, Option<String>)> {
        self.link().and_then(|l| l.last_refusal())
    }

    /// The failure counters of the brokered path (6.3): before the
    /// handshake, and the running link's unpaired and authentication
    /// counters (J3: into `DaemonInfo`).
    #[must_use]
    pub fn counters(&self) -> DaemonCounters {
        let mut c = self.inner.gates.counters.snapshot();
        if let Some(l) = lock(&self.inner.state)
            .running
            .as_ref()
            .map(|r| r.listen.counters())
        {
            c.auth_failures = c.auth_failures.saturating_add(l.auth_failures);
            c.rate_limited = c.rate_limited.saturating_add(l.rate_limited);
            c.unpaired_closed = c.unpaired_closed.saturating_add(l.unpaired_closed);
        }
        c
    }

    /// Brokered handshakes that completed.
    #[must_use]
    pub fn served(&self) -> u64 {
        self.inner.gates.counters.served()
    }

    /// The routing id the link registers, while one runs.
    #[must_use]
    pub fn routing_id(&self) -> Option<[u8; 16]> {
        lock(&self.inner.state).running.as_ref().map(|r| r.rid)
    }

    fn link(&self) -> Option<Arc<dyn Link>> {
        lock(&self.inner.state)
            .running
            .as_ref()
            .map(|r| Arc::clone(&r.link))
    }

    fn apply(&self, c: &crabitty_config::Config) {
        let (w, err) = match wanted(c) {
            Ok(w) => (w, None),
            Err(e) => {
                (self.inner.o.log)(&format!("broker link: {e}; it is off"));
                (None, Some(e))
            }
        };
        let mut st = lock(&self.inner.state);
        st.wanted = w;
        st.error = err;
        st.dirty = true;
        drop(st);
        self.inner.cv.notify_all();
    }
}

impl Drop for BrokerService {
    fn drop(&mut self) {
        self.stop_now(Duration::from_secs(10));
    }
}

impl BrokerService {
    /// Stops the service and waits for its thread at most `wait`.
    fn stop_now(&self, wait: Duration) {
        {
            let mut st = lock(&self.inner.state);
            st.stopped = true;
            st.dirty = true;
        }
        self.inner.cv.notify_all();
        let h = lock(&self.inner.thread).take();
        let Some(h) = h else { return };
        let (m, cv) = &self.inner.done;
        let g = lock(m);
        let (g, _) = cv
            .wait_timeout_while(g, wait, |d| !*d)
            .unwrap_or_else(PoisonError::into_inner);
        if *g && h.thread().id() != std::thread::current().id() {
            drop(g);
            let _ = h.join();
        }
    }
}

impl BrokerPort for BrokerService {
    fn state(&self) -> BrokerState {
        self.link().map_or(BrokerState::Off, |l| l.state())
    }

    fn ticket(&self, device: &KeyId) -> Option<(Ticket, String)> {
        let r = lock(&self.inner.state).running.clone()?;
        if !matches!(r.link.state(), BrokerState::Registered { .. }) {
            return None;
        }
        let now = (self.inner.o.wall_ms)();
        let invitation = *device == tickets::INVITATION;
        let (flags, life) = if invitation {
            (FLAG_SINGLE_USE, tickets::INVITATION_TICKET_MS)
        } else {
            (0, tickets::DEVICE_TICKET_MS)
        };
        let t = Ticket::sign(&*r.key, flags, r.rid, now.saturating_add(life)).ok()?;
        let mut st = lock(&self.inner.state);
        // The link may have been replaced meanwhile: the ticket names the
        // old route or key and is still recorded under it.
        st.book.issued(
            tickets::Issued {
                device: *device,
                tid: t.ticket_id,
                exp_ms: t.exp_ms,
                rid: t.routing_id,
            },
            now,
        );
        drop(st);
        Some((t, device_url(&r.url)))
    }

    fn counters(&self) -> DaemonCounters {
        Self::counters(self)
    }

    fn limits(&self) -> BTreeMap<String, u64> {
        Self::limits(self)
    }

    fn last_refusal(&self) -> Option<(String, Option<String>)> {
        Self::last_refusal(self)
    }

    fn last_error(&self) -> Option<String> {
        Self::last_error(self)
    }

    fn rotate_route(&self) -> Result<(), String> {
        if lock(&self.inner.state).running.is_none() {
            return Err("the broker link is off ([broker] and services.tunnel)".into());
        }
        Self::rotate_route(self);
        Ok(())
    }

    fn deny(&self, tids: Vec<[u8; 16]>) {
        if let Some(l) = self.link() {
            l.deny(tids);
        }
    }

    fn reconfigure(&self, cfg: &crabitty_config::Config) {
        self.apply(cfg);
    }

    fn stop(&self) {
        // On the actor while the daemon stops: waits a little for the
        // control socket to close, never for long.
        self.stop_now(Duration::from_secs(2));
    }
}

impl Inner {
    fn now_ms(&self) -> u64 {
        (self.o.wall_ms)()
    }

    /// A device left the registry (4.4): the tickets the service issued
    /// for it are denied at the broker. A lowered role or a device still
    /// registered keeps them.
    fn revoked(&self, id: KeyId) {
        if self.o.devices.as_ref().is_some_and(|d| d.registered(&id)) {
            return;
        }
        let now = self.now_ms();
        let (tids, link) = {
            let mut st = lock(&self.state);
            let running = st.running.as_ref().map(|r| (r.rid, Arc::clone(&r.link)));
            // Without a running link the ids are only recorded: the next
            // start queues them.
            let rid = running.as_ref().map_or([0; 16], |r| r.0);
            (st.book.revoke(&id, &rid, now), running.map(|r| r.1))
        };
        if let (false, Some(l)) = (tids.is_empty(), link) {
            l.deny(tids);
        }
    }

    /// Queues the whole deny list on the link of `generation` (at its
    /// start and before each reconnection).
    fn queue_denies(&self, generation: u64) {
        let registry = self
            .o
            .devices
            .as_ref()
            .map(|d| d.denied_tickets())
            .unwrap_or_default();
        let now = self.now_ms();
        let (tids, link) = {
            let mut st = lock(&self.state);
            let Some(r) = st.running.as_ref().filter(|r| r.generation == generation) else {
                return;
            };
            let (rid, link) = (r.rid, Arc::clone(&r.link));
            (st.book.deny_list(&registry, &rid, now), link)
        };
        if !tids.is_empty() {
            link.deny(tids);
        }
    }

    /// The tunnel grant for `key` from the service agent, if it has one
    /// (9.6): the `tunnel` service and this daemon key's subject only.
    fn grant_for(&self, key: &dyn KeySigner) -> Option<Zeroizing<String>> {
        let s = lock(&self.state).services.clone()?;
        let g = s.tunnel_grant()?;
        (g.svc == Service::Tunnel && g.sub == key.key_id()).then(|| Zeroizing::new(g.raw().into()))
    }
}

/// The service thread.
fn run(weak: &Weak<Inner>) {
    let mut cur: Option<Running> = None;
    loop {
        let Some(inner) = weak.upgrade() else { break };
        let (stopped, wanted, restart, rotate, sink) = {
            let mut st = lock(&inner.state);
            if !st.dirty && !st.stopped {
                let timeout = if cur.is_some() {
                    inner.o.tick
                } else if st.wanted.is_some() && st.error.is_some() {
                    // A key store that was locked, a registry write that
                    // failed: try again now and then.
                    RETRY_START
                } else {
                    Duration::from_secs(3600)
                };
                st = inner
                    .cv
                    .wait_timeout_while(st, timeout, |s| !s.dirty && !s.stopped)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            st.dirty = false;
            (
                st.stopped,
                st.wanted.clone(),
                std::mem::take(&mut st.restart),
                std::mem::take(&mut st.rotate),
                st.sink.clone(),
            )
        };
        if stopped {
            end(&inner, &mut cur);
            break;
        }
        // A `deny_full` refusal: a new routing id (8.5).
        let deny_full = cur.as_ref().is_some_and(|r| {
            r.link
                .last_refusal()
                .is_some_and(|(reason, _)| reason == "deny_full")
        });
        let same = cur.as_ref().map(|r| Some(&r.wanted) == wanted.as_ref());
        if restart || rotate || deny_full || same == Some(false) {
            end(&inner, &mut cur);
        }
        if cur.is_none()
            && let (Some(w), Some(sink)) = (wanted, sink)
        {
            match start(&inner, w, sink, rotate || deny_full) {
                Ok(r) => {
                    lock(&inner.state).error = None;
                    let generation = r.generation;
                    cur = Some(r);
                    inner.queue_denies(generation);
                }
                Err(e) => {
                    (inner.o.log)(&format!("broker link: {e}"));
                    lock(&inner.state).error = Some(e);
                }
            }
        }
        if let Some(r) = cur.as_mut() {
            check_grant(&inner, r);
        }
        drop(inner);
    }
    if let Some(inner) = weak.upgrade() {
        let (m, cv) = &inner.done;
        *lock(m) = true;
        cv.notify_all();
    }
}

/// Ends the running generation, if any.
fn end(inner: &Inner, cur: &mut Option<Running>) {
    let Some(r) = cur.take() else { return };
    {
        let mut st = lock(&inner.state);
        if st
            .running
            .as_ref()
            .is_some_and(|x| x.generation == r.generation)
        {
            st.running = None;
        }
    }
    r.end();
}

/// Starts a generation: the key, the routing id (a new one when
/// `rotate`), the listener path for its data sockets, the link.
fn start(
    inner: &Arc<Inner>,
    w: Wanted,
    sink: Arc<dyn ConnSink>,
    rotate: bool,
) -> Result<Running, String> {
    let devices = inner
        .o
        .devices
        .clone()
        .ok_or("no device registry; the broker link stays off")?;
    if let Some(why) = devices.refused() {
        return Err(format!(
            "the device registry was refused ({why}); the broker link stays off"
        ));
    }
    let routes = inner
        .o
        .routes
        .clone()
        .ok_or("no routing id store; the broker link stays off")?;
    let key = (inner.o.keys)()?;
    let rid = if rotate {
        let r = routes.rotate_routing_id()?;
        lock(&inner.state).book.rotated();
        (inner.o.log)("broker link: the broker's deny list is full; a new routing id is in use");
        r
    } else {
        routes.routing_id()?
    };
    let listen = Arc::new(Listen::new(ListenDeps {
        daemon_key: Arc::clone(&key),
        devices,
        sink,
        access: inner.o.access.clone(),
        alert: inner.o.alert.clone(),
        log: Arc::clone(&inner.o.log),
        limits: inner.o.limits,
        clock: Arc::clone(&inner.o.clock),
    })?);
    let data = Arc::new(serve::DataSink {
        gates: Arc::clone(&inner.gates),
        accept: serve::accept_fn(Arc::clone(&key))?,
        listen: Arc::clone(&listen),
    });
    let gen_sink = Arc::new(serve::GenSink::default());
    gen_sink.set(Some(data));
    let generation = {
        let mut st = lock(&inner.state);
        st.generation += 1;
        st.generation
    };
    let grant = inner.grant_for(&*key);
    let hook: ReconnectHook = {
        let weak = Arc::downgrade(inner);
        Arc::new(move || {
            if let Some(i) = weak.upgrade() {
                i.queue_denies(generation);
            }
        })
    };
    let link = inner.o.connector.start(LinkStart {
        url: w.url.clone(),
        allow_plain_private: w.allow_plain_private,
        key: Arc::clone(&key),
        routing_id: rid,
        grant: grant.as_ref().map(|g| String::from(g.as_str())),
        before_reconnect: hook,
        sink: gen_sink.clone(),
    });
    lock(&inner.state).running = Some(RunningInfo {
        key: Arc::clone(&key),
        rid,
        link: Arc::clone(&link),
        url: w.url.clone(),
        generation,
        listen: Arc::clone(&listen),
    });
    Ok(Running {
        wanted: w,
        key,
        link,
        sink: gen_sink,
        listen,
        grant,
        generation,
    })
}

/// Hands the service agent's current tunnel grant to the link when it
/// changed (a deposit, a renewal, the answer to `NeedsGrant`). The deny
/// list is queued first: a link waiting for a grant reconnects at once,
/// without the reconnection hook.
fn check_grant(inner: &Inner, r: &mut Running) {
    let g = inner.grant_for(&*r.key);
    let same = match (&g, &r.grant) {
        (Some(a), Some(b)) => crabitty_crypto::ct_eq(a.as_bytes(), b.as_bytes()),
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    inner.queue_denies(r.generation);
    r.link
        .set_grant(g.as_ref().map(|s| String::from(s.as_str())));
    r.grant = g;
}
