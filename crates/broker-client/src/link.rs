//! The daemon's broker link (spec 8.2 to 8.6; the Go broker's `WIRE.md`):
//! the standing control socket with registration (challenge and proof of
//! possession), pings and the silence rule, `deny`, the grant's expiry,
//! reconnection with backoff and jitter, and a data socket per rendezvous
//! handed to a [`RendezvousSink`].
//!
//! One thread runs the control socket. It blocks in a read with a timeout
//! of at most [`LinkTiming::poll`] (5 s by default: the daemon's idle
//! budget, spec 22, allows one wake-up a second in total), so a `deny`
//! reaches the broker within that time; [`DaemonLink::stop`] shuts the
//! socket down and returns at once (except while a TCP connect is in
//! progress, which ends within [`LinkTiming::connect`]). Each rendezvous
//! opens its data socket on a short-lived thread of its own (at most
//! [`MAX_OPENING`] at once), so a slow broker never holds the control
//! socket.
//!
//! Close codes (8.3): 4401 (`grant_expired`) and a `401` at the upgrade
//! leave the link in [`BrokerState::NeedsGrant`] until
//! [`DaemonLink::set_grant`] deposits a grant; 4409 (replaced by a newer
//! registration of the same key) waits the full backoff and does not
//! fight; `conflict` (1008) and `full` (1013) show as
//! [`BrokerState::Refused`] and retry with backoff; 1001 (silence) and
//! everything else reconnect with backoff. The backoff starts at 1 s,
//! doubles to 60 s, has ±20 % jitter and never exceeds 60 s; it restarts
//! after each successful registration.

use std::collections::{BTreeMap, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{KeySigner, context};
use crabitty_ws::{WsError, WsStream, WsText};

use crate::client::DATA_WRITE_TIMEOUT;
use crate::control::{b64, hex};
use crate::dial::{self, data_timeouts};
use crate::{
    AddressPolicy, BrokerError, BrokerState, BrokerUrl, CloseReason, ControlMsg, MAX_DENY,
};

/// Data sockets being opened at once (the broker's technical bound of
/// clients per routing id, 8.6).
pub const MAX_OPENING: usize = 64;
/// Ticket ids queued for `deny` and not yet sent (the broker holds at most
/// 1 024 per routing id, 8.5).
const MAX_DENY_QUEUE: usize = 1024;
/// The shortest socket read timeout the link sets.
const MIN_POLL: Duration = Duration::from_millis(10);

/// Where the daemon's data sockets go: the daemon serves each as a TLS
/// server connection (5.2, 8.4), usually through [`crate::duplex`]. Called
/// on a short-lived thread of the link; it may block.
pub trait RendezvousSink: Send + Sync {
    /// A data socket for one client.
    fn data_socket(&self, ws: WsStream);
}

/// The link's timers (8.2, 8.3, 8.4). [`Default`] is the specification's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkTiming {
    /// The first reconnection delay (1 s).
    pub backoff_min: Duration,
    /// The longest reconnection delay (60 s).
    pub backoff_max: Duration,
    /// Jitter on each delay, in percent either way (20).
    pub jitter_percent: u32,
    /// The control socket's ping interval (30 s).
    pub ping: Duration,
    /// Silence after which the link gives the control socket up (90 s).
    pub silence: Duration,
    /// The longest the link waits in a read before it looks at its queue
    /// (5 s): the latency of `deny` and of the ping timer.
    pub poll: Duration,
    /// Connect, outer TLS, upgrade, challenge and the registration's
    /// answer together (10 s).
    pub connect: Duration,
    /// Opening a data socket after a rendezvous (10 s, the broker's
    /// rendezvous wait).
    pub data_open: Duration,
}

impl Default for LinkTiming {
    fn default() -> Self {
        Self {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            jitter_percent: 20,
            ping: Duration::from_secs(30),
            silence: Duration::from_secs(90),
            poll: Duration::from_secs(5),
            connect: Duration::from_secs(10),
            data_open: Duration::from_secs(10),
        }
    }
}

/// Reconnection delays (8.3): `backoff_min` doubling to `backoff_max`,
/// each with ±`jitter_percent` and never above `backoff_max`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    jitter_percent: u32,
    next: Duration,
}

impl Backoff {
    /// The schedule of `t`.
    #[must_use]
    pub fn new(t: &LinkTiming) -> Self {
        Self {
            min: t.backoff_min,
            max: t.backoff_max.max(t.backoff_min),
            jitter_percent: t.jitter_percent.min(100),
            next: t.backoff_min,
        }
    }

    fn jittered(&self, base: Duration, jitter: f64) -> Duration {
        let j = if jitter.is_finite() {
            jitter.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let f = 1.0 + j * f64::from(self.jitter_percent) / 100.0;
        base.mul_f64(f).min(self.max)
    }

    /// The next delay; `jitter` is uniform in [-1, 1].
    pub fn next_delay(&mut self, jitter: f64) -> Duration {
        let base = self.next;
        self.next = self.next.saturating_mul(2).min(self.max);
        self.jittered(base, jitter)
    }

    /// The full delay (after 4409: never fight the newer registration),
    /// and the schedule stays at its top.
    pub fn full(&mut self, jitter: f64) -> Duration {
        self.next = self.max;
        self.jittered(self.max, jitter)
    }

    /// Back to the first delay (after a successful registration).
    pub fn reset(&mut self) {
        self.next = self.min;
    }
}

/// Wakes a sleeping link (a stop, a grant deposit, a deny).
#[derive(Debug, Default)]
pub struct LinkWake {
    pending: Mutex<bool>,
    cv: Condvar,
}

impl LinkWake {
    /// Waits up to `d`, or until woken (a wake that came first counts).
    pub fn wait_timeout(&self, d: Duration) {
        let g = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut g, _) = self
            .cv
            .wait_timeout_while(g, d, |p| !*p)
            .unwrap_or_else(PoisonError::into_inner);
        *g = false;
    }

    fn wake(&self) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }
}

/// The link's clock and randomness: the system's in the product, a fake
/// in tests (the backoff schedule is tested without waiting).
pub trait LinkClock: Send + Sync {
    /// Now.
    fn now(&self) -> Instant;
    /// Waits `d` or until `wake` is woken.
    fn sleep(&self, d: Duration, wake: &LinkWake);
    /// A uniform value in [-1, 1] (the backoff's jitter).
    fn jitter(&self) -> f64;
}

/// The system clock and the crypto crate's random bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemLinkClock;

impl LinkClock for SystemLinkClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, d: Duration, wake: &LinkWake) {
        wake.wait_timeout(d);
    }

    fn jitter(&self) -> f64 {
        let b: [u8; 8] = crabitty_crypto::random().unwrap_or([0x80; 8]);
        // 53 random bits in [0, 1), then to [-1, 1).
        let u = (u64::from_be_bytes(b) >> 11) as f64 / (1u64 << 53) as f64;
        2.0 * u - 1.0
    }
}

/// How the link runs.
#[derive(Clone)]
pub struct LinkOptions {
    /// The broker (without credential).
    pub url: BrokerUrl,
    /// The daemon identity (registration and tickets).
    pub daemon: Arc<dyn KeySigner>,
    /// The routing id (`devices.json`, 8.3).
    pub routing_id: [u8; 16],
    /// The deposited tunnel grant (`Authorization: Grant`), if the broker
    /// needs one. Taken over (and wiped on drop) by [`DaemonLink::start`].
    pub grant: Option<String>,
    /// The outer connection's address policy and trust anchors (8.7).
    pub policy: AddressPolicy,
    /// The timers ([`LinkTiming::default`] in the product).
    pub timing: LinkTiming,
    /// The clock ([`SystemLinkClock`] in the product).
    pub clock: Arc<dyn LinkClock>,
}

impl LinkOptions {
    /// Options with the specification's timers and the system clock.
    #[must_use]
    pub fn new(
        url: BrokerUrl,
        daemon: Arc<dyn KeySigner>,
        routing_id: [u8; 16],
        grant: Option<String>,
        policy: AddressPolicy,
    ) -> Self {
        Self {
            url,
            daemon,
            routing_id,
            grant,
            policy,
            timing: LinkTiming::default(),
            clock: Arc::new(SystemLinkClock),
        }
    }
}

impl std::fmt::Debug for LinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkOptions")
            .field("url", &self.url)
            .field("grant", &self.grant.as_ref().map(|_| "<grant>"))
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

struct Inner {
    state: BrokerState,
    limits: BTreeMap<String, u64>,
    /// The latest refusal that did not end the registration (a client at
    /// a named limit, `deny_full`).
    last_refusal: Option<(String, Option<String>)>,
    grant: Option<Zeroizing<String>>,
    /// Counts grant deposits (a link waiting for a grant retries when it
    /// changes).
    grant_epoch: u64,
    deny: VecDeque<[u8; 16]>,
    stop: bool,
    /// The live control socket (shut down by `stop`).
    sock: Option<TcpStream>,
    opening: usize,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: LinkWake,
    registrations: AtomicU64,
    data_failures: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        self.lock().stop
    }

    fn set_state(&self, s: BrokerState) {
        self.lock().state = s;
    }
}

/// Printable ASCII only, at most 256 bytes (a refusal's reason is shown to
/// the user, `BrokerState::Refused`).
fn sanitise(s: &str) -> String {
    s.chars()
        .take(256)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// How one control connection ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Stopped,
    NeedsGrant,
    Replaced,
    Refused(String, Option<String>),
    Retry,
}

/// The running link.
pub struct DaemonLink {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for DaemonLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonLink")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl DaemonLink {
    /// Starts the link on its own thread.
    #[must_use]
    pub fn start(mut o: LinkOptions, sink: Arc<dyn RendezvousSink>) -> Self {
        let grant = o.grant.take().map(Zeroizing::new);
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                state: BrokerState::Connecting,
                limits: BTreeMap::new(),
                last_refusal: None,
                grant,
                grant_epoch: 0,
                deny: VecDeque::new(),
                stop: false,
                sock: None,
                opening: 0,
            }),
            wake: LinkWake::default(),
            registrations: AtomicU64::new(0),
            data_failures: AtomicU64::new(0),
        });
        let sh = shared.clone();
        let thread = thread::Builder::new()
            .name("broker-link".into())
            .spawn(move || run(&o, &sink, &sh))
            .ok();
        if thread.is_none() {
            shared.set_state(BrokerState::Off);
        }
        Self {
            shared,
            thread: Mutex::new(thread),
        }
    }

    /// Queues ticket ids for `deny` (8.5); they are sent in messages of at
    /// most 64 once registered (within [`LinkTiming::poll`]), and kept
    /// across reconnections until sent. Ids beyond 1 024 queued are
    /// dropped and reported as a `deny_full` refusal.
    pub fn deny(&self, tids: Vec<[u8; 16]>) {
        let mut g = self.shared.lock();
        for t in tids {
            if g.deny.contains(&t) {
                continue;
            }
            if g.deny.len() >= MAX_DENY_QUEUE {
                g.last_refusal = Some(("deny_full".into(), None));
                break;
            }
            g.deny.push_back(t);
        }
        drop(g);
        self.shared.wake.wake();
    }

    /// Deposits a tunnel grant (or removes it); a link waiting for one
    /// ([`BrokerState::NeedsGrant`]) retries at once. The next
    /// registration uses it.
    pub fn set_grant(&self, grant: Option<String>) {
        let mut g = self.shared.lock();
        g.grant = grant.map(Zeroizing::new);
        g.grant_epoch += 1;
        drop(g);
        self.shared.wake.wake();
    }

    /// Stops the link and closes its control socket; idempotent. Data
    /// sockets already handed over are the sink's.
    pub fn stop(&self) {
        {
            let mut g = self.shared.lock();
            g.stop = true;
            if let Some(s) = g.sock.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        self.shared.wake.wake();
        let h = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = h
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }

    /// Its state.
    #[must_use]
    pub fn state(&self) -> BrokerState {
        self.shared.lock().state.clone()
    }

    /// The named limits the broker said it enforces (`ok`, 8.3; `tunnel.*`
    /// only).
    #[must_use]
    pub fn limits(&self) -> BTreeMap<String, u64> {
        self.shared.lock().limits.clone()
    }

    /// The latest refusal that did not end the registration: a client
    /// refused at a named limit (`limit`, with the limit's name) or a
    /// `deny` refused whole (`deny_full`: rotate the routing id).
    #[must_use]
    pub fn last_refusal(&self) -> Option<(String, Option<String>)> {
        self.shared.lock().last_refusal.clone()
    }

    /// Successful registrations so far, and data sockets that failed to
    /// open (for status and tests).
    #[must_use]
    pub fn counters(&self) -> (u64, u64) {
        (
            self.shared.registrations.load(Ordering::Relaxed),
            self.shared.data_failures.load(Ordering::Relaxed),
        )
    }
}

impl Drop for DaemonLink {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(o: &LinkOptions, sink: &Arc<dyn RendezvousSink>, sh: &Arc<Shared>) {
    let mut backoff = Backoff::new(&o.timing);
    while !sh.stopped() {
        let (grant, epoch) = {
            let g = sh.lock();
            (g.grant.clone(), g.grant_epoch)
        };
        sh.set_state(BrokerState::Connecting);
        let end = session(
            o,
            sink,
            sh,
            grant.as_deref().map(String::as_str),
            &mut backoff,
        );
        let delay = match end {
            End::Stopped => break,
            End::NeedsGrant => {
                sh.set_state(BrokerState::NeedsGrant);
                // Until a deposit (or a stop): no retry with the same grant.
                loop {
                    let g = sh.lock();
                    if g.stop || g.grant_epoch != epoch {
                        break;
                    }
                    drop(g);
                    sh.wake.wait_timeout(Duration::from_secs(3600));
                }
                continue;
            }
            End::Replaced => {
                sh.set_state(BrokerState::Refused {
                    reason: "replaced".into(),
                    limit: None,
                });
                backoff.full(o.clock.jitter())
            }
            End::Refused(reason, limit) => {
                sh.set_state(BrokerState::Refused { reason, limit });
                backoff.next_delay(o.clock.jitter())
            }
            End::Retry => backoff.next_delay(o.clock.jitter()),
        };
        if sh.stopped() {
            break;
        }
        o.clock.sleep(delay, &sh.wake);
    }
    let mut g = sh.lock();
    g.state = BrokerState::Off;
    g.sock = None;
}

fn is_timeout(e: &WsError) -> bool {
    matches!(e, WsError::Io(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
}

/// The next control message before `deadline` (a timed-out read is
/// retried), or how the connection ended.
fn recv_until(
    text: &mut WsText,
    sh: &Shared,
    deadline: Instant,
) -> Result<String, Result<u16, ()>> {
    loop {
        if sh.stopped() || Instant::now() >= deadline {
            return Err(Err(()));
        }
        match text.recv() {
            Ok(s) => return Ok(s),
            Err(e) if is_timeout(&e) => {}
            Err(WsError::Closed(c)) => return Err(Ok(c)),
            Err(_) => return Err(Err(())),
        }
    }
}

/// How a close with `code` ends the connection, given a `refused` that
/// came before it.
fn end_of(code: u16, refused: Option<(String, Option<String>)>) -> End {
    match CloseReason::from_code(code) {
        CloseReason::GrantExpired => End::NeedsGrant,
        CloseReason::Replaced => End::Replaced,
        CloseReason::PolicyViolation | CloseReason::TryAgain => match refused {
            Some((r, l)) => End::Refused(r, l),
            None if code == 1008 => End::Refused("key or signature refused".into(), None),
            None => End::Retry,
        },
        _ => End::Retry,
    }
}

/// One control connection: connect, register, serve until it ends.
fn session(
    o: &LinkOptions,
    sink: &Arc<dyn RendezvousSink>,
    sh: &Arc<Shared>,
    grant: Option<&str>,
    backoff: &mut Backoff,
) -> End {
    let deadline = Instant::now() + o.timing.connect;
    let mark = Arc::new(Mutex::new(None));
    let clock = o.clock.clone();
    let now_fn: Arc<dyn Fn() -> Instant + Send + Sync> = Arc::new(move || clock.now());
    let opened = match dial::open(
        &o.url,
        &o.policy,
        "/v1/daemon",
        grant.map(|g| ("Grant", g)),
        deadline,
        Some((mark.clone(), now_fn)),
    ) {
        Ok(x) => x,
        // Every grant failure is the same 401 (8.3): a fresh grant is
        // needed (or one at all).
        Err(BrokerError::Refused(401)) => return End::NeedsGrant,
        Err(BrokerError::Malformed(_)) if grant.is_some() => return End::NeedsGrant,
        Err(_) => return End::Retry,
    };
    let sock = opened.sock;
    {
        let mut g = sh.lock();
        if g.stop {
            let _ = sock.shutdown(Shutdown::Both);
            return End::Stopped;
        }
        g.sock = sock.try_clone().ok();
    }
    let end = serve(o, sink, sh, opened.ws, &sock, &mark, deadline, backoff);
    sh.lock().sock = None;
    let _ = sock.shutdown(Shutdown::Both);
    if sh.stopped() { End::Stopped } else { end }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    o: &LinkOptions,
    sink: &Arc<dyn RendezvousSink>,
    sh: &Arc<Shared>,
    ws: WsStream,
    sock: &TcpStream,
    mark: &Mutex<Option<Instant>>,
    deadline: Instant,
    backoff: &mut Backoff,
) -> End {
    let Ok(mut text) = ws.into_text() else {
        return End::Retry;
    };
    // 1. The challenge.
    let nonce = match recv_until(&mut text, sh, deadline) {
        Ok(s) => match ControlMsg::parse(&s) {
            Ok(ControlMsg::Challenge { nonce, .. }) => nonce,
            _ => {
                let _ = text.close(1002);
                return End::Retry;
            }
        },
        Err(Ok(c)) => return end_of(c, None),
        Err(Err(())) => return End::Retry,
    };
    // 2. The registration: the daemon key's signature over the context,
    //    the nonce and the raw routing id (8.3).
    let mut m = context::ctx(context::sig::BROKER_REGISTER);
    m.push(0);
    m.extend_from_slice(&nonce);
    m.extend_from_slice(&o.routing_id);
    let Ok(sig) = o.daemon.sign(&m) else {
        let _ = text.close(1000);
        return End::Retry;
    };
    let reg = ControlMsg::Register {
        key: o.daemon.public().sec1(),
        routing_id: o.routing_id,
        sig,
    };
    if text.send(&reg.to_json()).is_err() {
        return End::Retry;
    }
    // 3. `ok`, or a refusal and a close.
    let mut refused = None;
    let limits = loop {
        match recv_until(&mut text, sh, deadline) {
            Ok(s) => match ControlMsg::parse(&s) {
                Ok(ControlMsg::Ok { limits }) => break limits,
                Ok(ControlMsg::Refused { reason, limit }) => {
                    if reason == "grant_expired" {
                        return End::NeedsGrant;
                    }
                    refused = Some((sanitise(&reason), limit.map(|l| sanitise(&l))));
                }
                _ => {
                    let _ = text.close(1002);
                    return End::Retry;
                }
            },
            Err(Ok(c)) => return end_of(c, refused),
            Err(Err(())) => return End::Retry,
        }
    };
    {
        let mut g = sh.lock();
        g.state = BrokerState::Registered {
            routing_id: o.routing_id,
        };
        g.limits = limits;
    }
    sh.registrations.fetch_add(1, Ordering::Relaxed);
    backoff.reset();
    // Writes (pings, denies) give up as a data socket's do; the handshake's
    // write timeout was only what was left of the connect deadline.
    if sock.set_write_timeout(Some(DATA_WRITE_TIMEOUT)).is_err() {
        return End::Retry;
    }
    // 4. Serve: pings, denies, rendezvous, the silence rule.
    let t = &o.timing;
    let mut next_ping = o.clock.now() + t.ping;
    let registered_at = o.clock.now();
    let mut grant_expired = false;
    loop {
        if sh.stopped() {
            let _ = text.close(1000);
            return End::Stopped;
        }
        loop {
            let chunk: Vec<[u8; 16]> = {
                let mut g = sh.lock();
                let n = g.deny.len().min(MAX_DENY);
                g.deny.drain(..n).collect()
            };
            if chunk.is_empty() {
                break;
            }
            if text
                .send(
                    &ControlMsg::Deny {
                        tids: chunk.clone(),
                    }
                    .to_json(),
                )
                .is_err()
            {
                let mut g = sh.lock();
                for t in chunk.into_iter().rev() {
                    g.deny.push_front(t);
                }
                return End::Retry;
            }
        }
        let now = o.clock.now();
        if now >= next_ping {
            if text.ping().is_err() {
                return End::Retry;
            }
            next_ping = now + t.ping;
        }
        let last = mark
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or(registered_at)
            .max(registered_at);
        let quiet_until = last + t.silence;
        if now >= quiet_until {
            let _ = text.close(1001);
            return End::Retry;
        }
        let wait = t
            .poll
            .min(next_ping.saturating_duration_since(now))
            .min(quiet_until.saturating_duration_since(now))
            .max(MIN_POLL);
        if sock.set_read_timeout(Some(wait)).is_err() {
            return End::Retry;
        }
        match text.recv() {
            Ok(s) => match ControlMsg::parse(&s) {
                Ok(ControlMsg::Rendezvous { conn, accept }) => open_data(o, sink, sh, conn, accept),
                Ok(ControlMsg::Refused { reason, limit }) => {
                    if reason == "grant_expired" {
                        grant_expired = true;
                    } else {
                        sh.lock().last_refusal =
                            Some((sanitise(&reason), limit.map(|l| sanitise(&l))));
                    }
                }
                _ => {
                    let _ = text.close(1002);
                    return End::Retry;
                }
            },
            Err(e) if is_timeout(&e) => {}
            Err(WsError::Closed(c)) => {
                if grant_expired {
                    return End::NeedsGrant;
                }
                return end_of(c, None);
            }
            Err(_) => {
                return if grant_expired {
                    End::NeedsGrant
                } else {
                    End::Retry
                };
            }
        }
    }
}

/// Opens `/v1/d/<conn>` with `Authorization: Accept <accept>` on a thread
/// of its own and hands the socket to the sink (8.4).
fn open_data(
    o: &LinkOptions,
    sink: &Arc<dyn RendezvousSink>,
    sh: &Arc<Shared>,
    conn: [u8; 16],
    accept: [u8; 16],
) {
    {
        let mut g = sh.lock();
        if g.opening >= MAX_OPENING {
            // The broker closes the client with 1013 after its wait.
            drop(g);
            sh.data_failures.fetch_add(1, Ordering::Relaxed);
            return;
        }
        g.opening += 1;
    }
    let url = o.url.clone();
    let policy = o.policy.clone();
    let wait = o.timing.data_open;
    let sink = sink.clone();
    let sh2 = sh.clone();
    let spawned = thread::Builder::new()
        .name("broker-data".into())
        .spawn(move || {
            let token = Zeroizing::new(b64(&accept));
            let r = dial::open(
                &url,
                &policy,
                &format!("/v1/d/{}", hex(&conn)),
                Some(("Accept", token.as_str())),
                Instant::now() + wait,
                None,
            )
            .and_then(|op| data_timeouts(&op.sock, DATA_WRITE_TIMEOUT).map(|()| op.ws));
            let stopped = {
                let mut g = sh2.lock();
                g.opening -= 1;
                g.stop
            };
            match r {
                Ok(ws) if !stopped => sink.data_socket(ws),
                Ok(_) => {}
                Err(_) => {
                    sh2.data_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    if spawned.is_err() {
        sh.lock().opening -= 1;
        sh.data_failures.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_the_cap_with_bounded_jitter() {
        let t = LinkTiming::default();
        let mut b = Backoff::new(&t);
        let want = [1, 2, 4, 8, 16, 32, 60, 60, 60];
        for w in want {
            assert_eq!(b.next_delay(0.0), Duration::from_secs(w));
        }
        b.reset();
        assert_eq!(b.next_delay(-1.0), Duration::from_millis(800));
        assert_eq!(b.next_delay(1.0), Duration::from_millis(2400));
        assert_eq!(b.next_delay(5.0), Duration::from_millis(4800));
        assert_eq!(b.next_delay(f64::NAN), Duration::from_secs(8));
        for _ in 0..10 {
            let d = b.next_delay(1.0);
            assert!(d <= Duration::from_secs(60), "{d:?}");
        }
        assert_eq!(b.next_delay(-1.0), Duration::from_secs(48));
        b.reset();
        assert_eq!(b.full(0.0), Duration::from_secs(60));
        assert_eq!(b.next_delay(0.0), Duration::from_secs(60));
    }

    #[test]
    fn close_codes_map_to_ends() {
        assert_eq!(end_of(4401, None), End::NeedsGrant);
        assert_eq!(end_of(4409, None), End::Replaced);
        assert_eq!(
            end_of(1008, Some(("conflict".into(), None))),
            End::Refused("conflict".into(), None)
        );
        assert_eq!(
            end_of(1013, Some(("full".into(), None))),
            End::Refused("full".into(), None)
        );
        assert!(matches!(end_of(1008, None), End::Refused(..)));
        assert_eq!(end_of(1013, None), End::Retry);
        assert_eq!(end_of(1001, None), End::Retry);
        assert_eq!(end_of(1002, None), End::Retry);
    }

    #[test]
    fn system_jitter_is_in_range() {
        for _ in 0..100 {
            let j = SystemLinkClock.jitter();
            assert!((-1.0..=1.0).contains(&j));
        }
    }

    #[test]
    fn sanitise_keeps_printable_ascii() {
        assert_eq!(sanitise("a\u{1b}[31mb\u{e9}"), "a?[31mb?");
        assert_eq!(sanitise(&"x".repeat(300)).len(), 256);
    }
}
