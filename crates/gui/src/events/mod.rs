//! The GUI's local event bus (`docs/specs/remote-sessions.md` 12.3, 13,
//! 14; WP-GUIN): implements the core's
//! [`LocalEvents`](crabitty_core::notify::LocalEvents) with the `notify`
//! crate, so a user who never starts a daemon has the same rules, channels
//! and outbox the daemon uses.
//!
//! - **Raising** ([`raise`]): local panes' events become `notify` events
//!   with the daemon's types, fields and limits; `transport.lost` and
//!   `transport.restored` come from the session connector
//!   ([`GuiEvents::transport_lost`]); GUI plugins' `events2.emit` arrives
//!   as a `Plugin` local event.
//! - **Evaluating**: `[notify]`'s rules (13.1) with presence facts per
//!   window (12.4), cooldowns, triggers on completed lines (13.3), the
//!   event-rate gate into the bus (`sessiond.limits.event_rate` per second,
//!   as the daemon's), then the outbox's per-channel token buckets and caps
//!   (14.3): a program that floods notifications cannot flood channels.
//! - **Delivering**: the outbox journal ([`store`]: one per GUI process,
//!   survives restarts, never shared), four workers, and the channel kinds
//!   ([`channels`]): `desktop` is the window's Phase 3 path, so the
//!   built-in default rules (the Phase 3 triggers, shown inline by the
//!   window) are not delivered twice.
//!
//! Lazy: installing the bus and configuring it start nothing; the bus
//! thread, the workers and the files start with the first event (after
//! the first frame in practice, spec 12.3). Every entry point returns at
//! once: events go through a bounded queue ([`QUEUE`]) and are dropped and
//! counted when it is full.

pub mod channels;
mod raise;
pub mod store;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use crabitty_core::Waker;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::notify::{LocalEvents, RuleDesktop};
use crabitty_core::plugins::NotifyKinds;
use crabitty_core::session::{LocalEvent, LocalEventSink, Presence};
use crabitty_notify::{
    ChannelSink, Cooldowns, Delivery, DeliveryError, Diagnostic, Enqueued, Event, Facts, HostRef,
    RuleSet, Settlement,
};

pub use channels::{SecretLookup, channel_secret_service, test_channels_enabled};
pub use raise::{BELL_INTERVAL, plugin_event};

/// Events queued into the bus before it drops (our choice; the daemon's
/// per-pane line queue is 1024).
pub const QUEUE: usize = 4096;
/// Delivery workers (14.3).
pub const WORKERS: usize = 4;
/// Rule-made desktop deliveries held per window until it wakes.
pub const DESKTOP_MAX: usize = 64;
/// Panes remembered with their window (bounded).
const PANES_MAX: usize = 8192;
/// Longest a worker sleeps before looking again.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    ms(SystemTime::now())
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// What the bus reads of the configuration.
#[derive(Clone, Debug)]
struct BusConfig {
    rules: toml::Table,
    default_rules: bool,
    long_command: Duration,
    log_text: bool,
    event_rate: u32,
    host_label: String,
    host_tags: Vec<String>,
}

impl BusConfig {
    fn of(c: &crabitty_config::Config) -> Self {
        let mut rules = c.notify.rules_table();
        rules.insert(
            "default_rules".into(),
            toml::Value::Boolean(c.notify.default_rules),
        );
        Self {
            rules,
            default_rules: c.notify.default_rules,
            long_command: c.notify.long_command.as_std(),
            log_text: c.notify.log_text,
            event_rate: c.sessiond.limits.event_rate,
            host_label: c.sessiond.host_label.clone(),
            host_tags: c.sessiond.host_tags.clone(),
        }
    }
}

/// How the bus starts.
#[derive(Clone, Debug)]
pub struct Options {
    /// `<state>` (`AppDirs::state`); `None`: no journal, log or test
    /// files (deliveries are still evaluated and logged nowhere).
    pub state: Option<PathBuf>,
    /// `<ENV_PREFIX>_TEST_CHANNELS=1`.
    pub test_channels: bool,
    /// Delivery workers.
    pub workers: usize,
}

impl Options {
    /// From the process environment.
    pub fn from_env() -> Self {
        Self {
            state: crabitty_config::dirs::AppDirs::from_env().map(|d| d.state),
            test_channels: test_channels_enabled(&|k| std::env::var(k).ok()),
            workers: WORKERS,
        }
    }
}

/// State shared by the entry points, the bus thread and the channels.
pub(crate) struct Shared {
    config: Mutex<Option<BusConfig>>,
    desktop: Mutex<HashMap<WindowId, VecDeque<RuleDesktop>>>,
    wakers: Mutex<HashMap<WindowId, Arc<dyn Waker>>>,
    panes: Mutex<channels::PaneWindows>,
    presence: Mutex<HashMap<WindowId, Presence>>,
    kinds: RwLock<Option<Arc<dyn NotifyKinds>>>,
    pub(crate) secrets: Option<Arc<dyn SecretLookup>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn default_rules(&self) -> bool {
        lock(&self.config).as_ref().is_none_or(|c| c.default_rules)
    }

    fn window_of(&self, pane: PaneId) -> Option<WindowId> {
        lock(&self.panes).get(&pane.0).copied()
    }

    /// A window to show an event about no pane (a plugin's, a
    /// transport's): a focused one first, at its first visible pane.
    fn any_window_pane(&self) -> Option<(WindowId, PaneId)> {
        let p = lock(&self.presence);
        let mut ws: Vec<_> = p.iter().collect();
        ws.sort_by_key(|(w, p)| (!p.focused, w.0));
        ws.into_iter()
            .find_map(|(w, p)| p.visible_panes.first().map(|pane| (*w, *pane)))
    }

    fn push_desktop(&self, d: RuleDesktop) {
        let w = d.window;
        {
            let mut m = lock(&self.desktop);
            let q = m.entry(w).or_default();
            if q.len() >= DESKTOP_MAX {
                q.pop_front();
            }
            q.push_back(d);
        }
        let waker = lock(&self.wakers).get(&w).cloned();
        if let Some(k) = waker {
            k.wake();
        }
    }

    fn notify_kinds(&self) -> Option<Arc<dyn NotifyKinds>> {
        self.kinds
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The facts of an event (12.4, for local panes): the pane's window is
    /// focused and shows it; some window shows it; a GUI is attached and
    /// running by definition; idle time as the windows report it.
    fn facts(&self, e: &Event) -> Facts {
        let p = lock(&self.presence);
        let pane = e.pane.as_ref().map(|x| PaneId(x.id));
        let shows = |w: &Presence| pane.is_some_and(|x| w.visible_panes.contains(&x));
        let idle = p.values().map(|w| w.idle_ms).min();
        Facts {
            session_focused: match pane {
                Some(_) => p.values().any(|w| w.focused && shows(w)),
                None => p.values().any(|w| w.focused),
            },
            pane_visible: p.values().any(shows),
            client_attached: true,
            app_running: true,
            idle_minutes: Some(idle.map_or(0, |ms| u32::try_from(ms / 60_000).unwrap_or(u32::MAX))),
        }
    }
}

enum Input {
    Local(Box<LocalEvent>),
    Event(Box<Event>),
    Configure,
    Sync(SyncSender<()>),
    Stop,
}

/// The outbox shared by the bus thread (which enqueues) and the workers.
struct Work {
    outbox: Mutex<Option<store::Journal>>,
    cv: Condvar,
    stop: AtomicBool,
}

struct Running {
    tx: SyncSender<Input>,
    work: Arc<Work>,
    threads: Vec<JoinHandle<()>>,
    host: HostRef,
}

/// The GUI's local event bus (module documentation).
pub struct GuiEvents {
    options: Options,
    shared: Arc<Shared>,
    running: Mutex<Option<Running>>,
    /// Events dropped because the queue was full.
    dropped: AtomicU64,
    started: AtomicBool,
}

impl std::fmt::Debug for GuiEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuiEvents")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

static INSTALLED: Mutex<Option<Arc<GuiEvents>>> = Mutex::new(None);

/// Creates the process's bus and hands it to the core
/// ([`crabitty_core::notify::set_local_events`]); starts nothing. The
/// executable also hands it to its session connector
/// (`connector::set_transport_events`) for `transport.*`. (This module is
/// compiled into the Windows shell too, so it names no sibling module.)
pub fn install(secrets: Option<Arc<dyn SecretLookup>>) -> Arc<GuiEvents> {
    let e = GuiEvents::new(Options::from_env(), secrets);
    crabitty_core::notify::set_local_events(e.clone());
    *lock(&INSTALLED) = Some(e.clone());
    e
}

/// The bus [`install`] created, if any (the session connector raises
/// `transport.*` on it).
pub fn installed() -> Option<Arc<GuiEvents>> {
    lock(&INSTALLED).clone()
}

impl GuiEvents {
    /// A bus (not started).
    pub fn new(options: Options, secrets: Option<Arc<dyn SecretLookup>>) -> Arc<Self> {
        Arc::new(Self {
            options,
            shared: Arc::new(Shared {
                config: Mutex::new(None),
                desktop: Mutex::new(HashMap::new()),
                wakers: Mutex::new(HashMap::new()),
                panes: Mutex::new(HashMap::new()),
                presence: Mutex::new(HashMap::new()),
                kinds: RwLock::new(None),
                secrets,
            }),
            running: Mutex::new(None),
            dropped: AtomicU64::new(0),
            started: AtomicBool::new(false),
        })
    }

    /// `transport.lost` of a session window's connection (12.3: the
    /// client raises it and evaluates it with its own rules).
    pub fn transport_lost(&self, transport: &str, alias: Option<&str>) {
        if let Some(host) = self.host() {
            let e = raise::transport_lost(&host, transport, alias, now_ms());
            self.send(Input::Event(Box::new(e)));
        }
    }

    /// `transport.restored`.
    pub fn transport_restored(&self, down_ms: u64) {
        if let Some(host) = self.host() {
            let e = raise::transport_restored(&host, down_ms, now_ms());
            self.send(Input::Event(Box::new(e)));
        }
    }

    /// Events dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Waits until the bus thread handled everything sent before (tests).
    pub fn sync(&self, timeout: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let Some(t) = lock(&self.running).as_ref().map(|r| r.tx.clone()) else {
            return false;
        };
        t.send(Input::Sync(tx)).is_ok() && rx.recv_timeout(timeout).is_ok()
    }

    /// Waits until the outbox holds nothing pending or in flight (tests).
    pub fn drain(&self, timeout: Duration) -> bool {
        let end = std::time::Instant::now() + timeout;
        loop {
            let pending = lock(&self.running).as_ref().and_then(|r| {
                lock(&r.work.outbox)
                    .as_ref()
                    .map(|j| j.outbox.stats().pending)
            });
            if pending.is_none_or(|p| p == 0) {
                return true;
            }
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops the bus and the workers (deliveries in flight finish; pending
    /// ones stay journalled for the next start). The journal's lock goes.
    pub fn shutdown(&self) {
        let Some(r) = lock(&self.running).take() else {
            return;
        };
        let _ = r.tx.send(Input::Stop);
        r.work.stop.store(true, Ordering::Release);
        r.work.cv.notify_all();
        for t in r.threads {
            let _ = t.join();
        }
        *lock(&r.work.outbox) = None;
        self.started.store(false, Ordering::Release);
    }

    fn host(&self) -> Option<HostRef> {
        self.ensure_started();
        lock(&self.running).as_ref().map(|r| r.host.clone())
    }

    fn send(&self, i: Input) {
        self.ensure_started();
        let tx = lock(&self.running).as_ref().map(|r| r.tx.clone());
        if let Some(tx) = tx {
            match tx.try_send(i) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
    }

    /// Starts the bus thread and the workers, opens the files (once).
    fn ensure_started(&self) {
        let mut running = lock(&self.running);
        if running.is_some() {
            return;
        }
        self.started.store(true, Ordering::Release);
        let dir = self
            .options
            .state
            .as_deref()
            .map(|s| store::events_dir(s).map(|d| (s.to_path_buf(), d)));
        let (dir, mut notes) = match dir {
            Some(Ok(d)) => (Some(d), Vec::new()),
            Some(Err(e)) => (None, vec![e]),
            None => (None, Vec::new()),
        };
        let cfg = lock(&self.shared.config)
            .clone()
            .unwrap_or_else(|| BusConfig::of(&crabitty_config::Config::default()));
        let host_id = dir
            .as_ref()
            .map_or_else(|| "0".repeat(16), |(state, own)| store::host_id(state, own));
        let host = HostRef {
            id: host_id,
            label: crabitty_notify::sanitize(
                &if cfg.host_label.is_empty() {
                    host_name()
                } else {
                    cfg.host_label.clone()
                },
                255,
            ),
            tags: cfg.host_tags.clone(),
        };
        let now = SystemTime::now();
        let journal = dir.as_ref().map(|(_, d)| store::open_journal(d, now));
        // The journal keeps its slot's lock for as long as it lives (in
        // `Work`, until `shutdown`).
        let journal = match journal {
            Some(Ok(j)) => {
                if j.adopted > 0 {
                    notes.push(format!(
                        "{} pending deliveries taken over from another process's outbox",
                        j.adopted
                    ));
                }
                Some(j)
            }
            Some(Err(e)) => {
                notes.push(format!("deliveries are not journalled: {e}"));
                None
            }
            None => None,
        };
        let log = Arc::new(Mutex::new(store::EventLog::open(
            dir.as_ref().map(|(_, d)| d.join("events.log")),
            cfg.log_text,
        )));
        for n in &notes {
            lock(&log).note("start", n);
        }
        let (rules, diags) = RuleSet::load(&cfg.rules);
        if !diags.is_empty() {
            let mut log = lock(&log);
            log.note("rules", &format!("{} problems in [notify]", diags.len()));
            // Each problem in words, as the session daemon notes them at
            // its start (a channel of the removed kind `email` says why).
            for d in &diags {
                log.note("rules", &format!("config: {}", problem_sentence(d)));
            }
        }
        let rules = Arc::new(RwLock::new(Arc::new(rules)));
        let work = Arc::new(Work {
            outbox: Mutex::new(journal),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        if let Some(o) = lock(&work.outbox).as_mut().map(|j| &mut j.outbox) {
            o.configure(
                rules
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .channels(),
            );
        }
        let router: Arc<dyn ChannelSink> = Arc::new(channels::Router {
            shared: self.shared.clone(),
            rules: rules.clone(),
            log: log.clone(),
            test_channels: self.options.test_channels,
            test_dir: dir.as_ref().map(|(_, d)| d.join("test-channels")),
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
        let mut threads = Vec::new();
        let mut engine = Engine {
            host: host.clone(),
            rules,
            cooldowns: Cooldowns::default(),
            raiser: raise::Raiser::default(),
            gate: RateGate::new(cfg.event_rate),
            cfg,
            shared: self.shared.clone(),
            log: log.clone(),
            work: work.clone(),
        };
        if let Ok(t) = std::thread::Builder::new()
            .name("gui-events".into())
            .spawn(move || bus_loop(&mut engine, &rx))
        {
            threads.push(t);
        }
        for i in 0..self.options.workers.max(1) {
            let (work, sink, log) = (work.clone(), router.clone(), log.clone());
            if let Ok(t) = std::thread::Builder::new()
                .name(format!("gui-events-delivery-{i}"))
                .spawn(move || worker(&work, sink.as_ref(), &log))
            {
                threads.push(t);
            }
        }
        *running = Some(Running {
            tx,
            work,
            threads,
            host,
        });
    }
}

impl crabitty_session_client::TransportEvents for GuiEvents {
    fn lost(&self, transport: &str, host_alias: Option<&str>) {
        self.transport_lost(transport, host_alias);
    }
    fn restored(&self, down_ms: u64) {
        self.transport_restored(down_ms);
    }
}

impl Drop for GuiEvents {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl LocalEventSink for GuiEvents {
    fn raise(&self, e: LocalEvent) {
        {
            let mut p = lock(&self.shared.panes);
            if p.len() >= PANES_MAX && !p.contains_key(&e.pane.0) {
                p.clear();
            }
            p.insert(e.pane.0, e.window);
        }
        self.send(Input::Local(Box::new(e)));
    }

    fn presence(&self, p: Presence) {
        self.window_presence(WindowId(0), p);
    }

    fn notify_problems(&self, config: &crabitty_config::Config) -> Vec<String> {
        diagnostics(config).iter().map(problem_sentence).collect()
    }
}

impl LocalEvents for GuiEvents {
    fn configure(&self, config: &crabitty_config::Config) {
        *lock(&self.shared.config) = Some(BusConfig::of(config));
        if self.started.load(Ordering::Acquire) {
            self.send(Input::Configure);
        }
    }

    fn window_presence(&self, window: WindowId, p: Presence) {
        lock(&self.shared.presence).insert(window, p);
    }

    fn window_waker(&self, window: WindowId, waker: Option<Arc<dyn Waker>>) {
        match waker {
            Some(w) => {
                lock(&self.shared.wakers).insert(window, w);
            }
            None => {
                lock(&self.shared.wakers).remove(&window);
                lock(&self.shared.presence).remove(&window);
                lock(&self.shared.desktop).remove(&window);
            }
        }
    }

    fn set_notify_kinds(&self, k: Option<Arc<dyn NotifyKinds>>) {
        *self
            .shared
            .kinds
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = k;
    }

    fn take_desktop(&self, window: WindowId) -> Vec<RuleDesktop> {
        lock(&self.shared.desktop)
            .get_mut(&window)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

/// Token bucket for events into the bus (`sessiond.limits.event_rate`
/// per second, burst one second's worth; the daemon's gate).
#[derive(Debug)]
struct RateGate {
    per_s: u32,
    units: u64,
    last: u64,
    dropped: u64,
    dropping: bool,
}

impl RateGate {
    fn new(per_s: u32) -> Self {
        let per_s = per_s.max(1);
        Self {
            per_s,
            units: u64::from(per_s) * 1000,
            last: 0,
            dropped: 0,
            dropping: false,
        }
    }

    fn allow(&mut self, now_ms: u64) -> bool {
        let cap = u64::from(self.per_s) * 1000;
        if now_ms > self.last {
            self.units = (self.units + (now_ms - self.last) * u64::from(self.per_s)).min(cap);
        }
        self.last = now_ms;
        if self.units >= 1000 {
            self.units -= 1000;
            true
        } else {
            false
        }
    }
}

struct Engine {
    host: HostRef,
    rules: Arc<RwLock<Arc<RuleSet>>>,
    cooldowns: Cooldowns,
    raiser: raise::Raiser,
    gate: RateGate,
    cfg: BusConfig,
    shared: Arc<Shared>,
    log: Arc<Mutex<store::EventLog>>,
    work: Arc<Work>,
}

impl Engine {
    fn rules(&self) -> Arc<RuleSet> {
        self.rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A new configuration: the rules replace the old ones only when none
    /// was rejected (13.2).
    fn reconfigure(&mut self) {
        let Some(cfg) = lock(&self.shared.config).clone() else {
            return;
        };
        let (set, diags) = RuleSet::load(&cfg.rules);
        let mut log = lock(&self.log);
        log.set_log_text(cfg.log_text);
        if set.rejected() == 0 {
            if let Some(j) = lock(&self.work.outbox).as_mut() {
                j.outbox.configure(set.channels());
            }
            *self
                .rules
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(set);
            log.note(
                "reload",
                &format!("rules reloaded ({} problems)", diags.len()),
            );
        } else {
            log.note(
                "reload",
                &format!(
                    "{} invalid notify entries: the previous rules stay in use",
                    set.rejected()
                ),
            );
        }
        if self.gate.per_s != cfg.event_rate.max(1) {
            self.gate = RateGate::new(cfg.event_rate);
        }
        self.cfg = cfg;
    }

    fn local(&mut self, e: &LocalEvent, now: SystemTime) {
        if let crabitty_core::session::LocalEventKind::PaneExited { .. } = e.kind {
            self.raiser.forget(e.pane.0);
        }
        let rules = self.rules();
        let events = self.raiser.raise(
            &self.host,
            e,
            self.cfg.long_command,
            rules.triggers(),
            &mut self.cooldowns,
            now,
        );
        for ev in events {
            self.evaluate(ev, now);
        }
    }

    /// Rate gate, rules, outbox, log (the daemon's `Engine::raise`).
    fn evaluate(&mut self, e: Event, now: SystemTime) -> Vec<Delivery> {
        if !self.gate.allow(ms(now)) {
            self.gate.dropped += 1;
            if !self.gate.dropping {
                self.gate.dropping = true;
                lock(&self.log).note(
                    "dropped",
                    "events dropped: more than `sessiond.limits.event_rate` per second",
                );
            }
            return Vec::new();
        }
        self.gate.dropping = false;
        let rules = self.rules();
        let facts = self.shared.facts(&e);
        let deliveries = rules.evaluate(&e, &facts, now, &mut self.cooldowns);
        let mut matched: Vec<String> = Vec::new();
        for d in &deliveries {
            if !matched.contains(&d.rule) {
                matched.push(d.rule.clone());
            }
        }
        let mut log = lock(&self.log);
        log.event(&e, &matched);
        let mut queued = Vec::new();
        {
            let mut o = lock(&self.work.outbox);
            let Some(o) = o.as_mut().map(|j| &mut j.outbox) else {
                if !deliveries.is_empty() {
                    log.note("outbox", "no journal: deliveries dropped");
                }
                return Vec::new();
            };
            for d in deliveries {
                match o.enqueue(d.clone(), now) {
                    Ok(Enqueued::Queued(_)) => queued.push(d),
                    Ok(Enqueued::Duplicate) => {}
                    Ok(Enqueued::Dropped { reason, first }) => {
                        if first {
                            log.note(
                                "dropped",
                                &format!(
                                    "deliveries dropped ({}) starting with channel `{}`",
                                    match reason {
                                        crabitty_notify::DropReason::RateLimited => "rate limit",
                                        crabitty_notify::DropReason::Full => "outbox full",
                                    },
                                    d.channel
                                ),
                            );
                        }
                    }
                    Err(m) => log.note("outbox", &m),
                }
            }
        }
        if !queued.is_empty() {
            self.work.cv.notify_all();
        }
        queued
    }
}

fn bus_loop(engine: &mut Engine, rx: &Receiver<Input>) {
    loop {
        let input = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(i) => i,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let now = SystemTime::now();
        match input {
            Input::Stop => return,
            Input::Local(e) => engine.local(&e, now),
            Input::Event(e) => {
                engine.evaluate(*e, now);
            }
            Input::Configure => engine.reconfigure(),
            Input::Sync(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

fn worker(work: &Work, sink: &dyn ChannelSink, log: &Mutex<store::EventLog>) {
    loop {
        let lease = {
            let mut g = lock(&work.outbox);
            loop {
                if work.stop.load(Ordering::Acquire) {
                    return;
                }
                let now = SystemTime::now();
                let Some(o) = g.as_mut().map(|j| &mut j.outbox) else {
                    return;
                };
                if let Some(l) = o.take_due(now, 1).pop() {
                    break l;
                }
                let wait = o
                    .next_due()
                    .and_then(|t| t.duration_since(now).ok())
                    .map_or(IDLE_WAIT, |d| d.min(IDLE_WAIT));
                g = work
                    .cv
                    .wait_timeout(g, wait.max(Duration::from_millis(1)))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sink.deliver(&lease.delivery)
        }))
        .unwrap_or_else(|_| {
            Err(DeliveryError {
                retryable: false,
                message: "the channel failed (panic)".into(),
            })
        });
        let s = lock(&work.outbox)
            .as_mut()
            .map(|j| j.outbox.complete(lease.seq, &r, SystemTime::now()));
        let d = &lease.delivery;
        let msg = r.as_ref().err().map(|e| e.message.as_str());
        let mut log = lock(log);
        match s {
            Some(Ok(Settlement::Delivered)) => log.delivery(d, "delivered", None),
            Some(Ok(Settlement::Retry { .. })) => log.delivery(d, "retry", msg),
            Some(Ok(Settlement::Failed { gave_up: true })) => log.delivery(d, "gave-up", msg),
            Some(Ok(Settlement::Failed { gave_up: false })) => log.delivery(d, "failed", msg),
            Some(Err(e)) => log.note("outbox", &e),
            _ => {}
        }
    }
}

/// The host name for the envelope's label (the daemon's rule).
fn host_name() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    for v in ["HOSTNAME", "COMPUTERNAME"] {
        if let Some(s) = std::env::var_os(v).and_then(|s| s.into_string().ok())
            && !s.is_empty()
        {
            return s;
        }
    }
    "localhost".into()
}

/// The diagnostics of `[notify]` as the GUI loads it (the settings screen
/// shows them through [`LocalEventSink::notify_problems`]; tests).
pub fn diagnostics(c: &crabitty_config::Config) -> Vec<Diagnostic> {
    RuleSet::load(&BusConfig::of(c).rules).1
}

/// The most characters of one problem's sentence.
pub const PROBLEM_MAX: usize = 512;

/// One problem of `[notify]` in words, as the session daemon writes it to
/// its event log (`[notify] <rule, channel or trigger>: <what is wrong>`),
/// cleaned and bounded: the names are the config file's.
pub fn problem_sentence(d: &Diagnostic) -> String {
    crabitty_notify::sanitize(
        &format!(
            "[notify] {}: {}",
            d.item.as_deref().unwrap_or("-"),
            d.message
        ),
        PROBLEM_MAX,
    )
}

#[cfg(test)]
mod tests;
