//! The event bus (spec 12, 13, 14): daemon-raised events, monitors,
//! presence facts, triggers off the terminal lock, the outbox workers, the
//! desktop, `log`, `push` and `test` channels; implements [`msg::Bus`].
//!
//! Owner: WP-EVENTS (spec 26.3).
//!
//! # How the actor uses it
//! - [`Events::start`] once, with an [`EventsConfig`] and a function that
//!   posts [`EventsMsg`] to the actor's queue (desktop deliveries for
//!   clients, and every event's JSON for `events tail` subscribers, which
//!   the actor filters with [`TailFilter`]).
//! - [`Bus::raise`] for the events the actor raises itself (builders:
//!   [`session_created`], [`session_exited`], [`client_reattached`],
//!   [`client_detached`]; [`Events::host`] gives the envelope's host);
//!   [`Bus::facts`] on every presence change (12.4).
//! - [`Events::set_pane`] when a pane appears or its facts change (title,
//!   working directory, tab, parked, monitors), [`Events::pane_gone`]
//!   when it is gone; [`Events::pane_event`] for each core
//!   [`PaneEvent`](crabitty_core::PaneEvent) (bell, OSC 133, OSC 9/99/777,
//!   exit); [`Events::output_clock`] once per pane, touched by the pane's
//!   waker on output (one atomic swap), for `activity` and `silence`.
//! - Triggers (13.3): when [`Events::wants_lines`] says a trigger applies
//!   to the pane's session, subscribe the pane's completed lines with
//!   [`Events::line_sink`] (`PaneAccess::subscribe_output`). The pane's IO
//!   thread pushes lines after releasing the terminal lock into a bounded
//!   per-pane queue (1024, dropped and counted when full); matching runs on
//!   the bus thread.
//! - [`Events::reload`] on a config change: the new rules replace the old
//!   only when `RuleSet::rejected()` is zero (13.2).
//! - [`Events::set_plugins`] and [`Events::set_plugin_channels`] when the
//!   plugin host exists (WP-PHOST).
//!
//! Program-controlled text is untrusted end to end: it is clipped and
//! sanitised when raised, listed in the envelope's `untrusted`, rendered
//! as plain text, and kept out of the event log unless `notify.log_text`.

mod channels;
mod desktop;
/// A plugin channel's own endpoint (moved to the notify crate, shared with
/// the GUI).
pub use crabitty_notify::endpoint;
#[cfg(test)]
mod endpoint_tests;
mod engine;
mod facts;
mod log;
mod raise;
mod tail;
mod workers;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crabitty_config::model::{Notifications, Notify};
use crabitty_core::plugins::OutputSink;
use crabitty_notify::{ChannelSink, Event, HostRef, Outbox, RuleSet};
use crabitty_session_proto::ids::PaneId;

use crate::msg::{Bus, EventsMsg, FactsUpdate, PluginsPort};

pub use channels::{Router, test_channels_enabled};
pub use desktop::{
    DesktopChannel, HelperRunner, STALE_AFTER, ToolHelper, desktop_text, policy_wants,
    session_bus_reachable,
};
pub use engine::{Engine, Outputs, ReloadOutcome, TICK, load_rules};
pub use facts::FactStore;
pub use log::{EventLog, KEEP_FILES, ROTATE_BYTES};
pub use raise::{
    BELL_INTERVAL, DetachReason, LongCommand, OutputClock, PaneInfo, PaneSignal, PaneTracker,
    QUIET_FOR, SessionExitReason, client_detached, client_reattached, host_event, host_ref,
    pane_event, session_created, session_exited,
};
pub use tail::{TailFilter, tail_line};
pub use workers::{WORKERS, Work};

/// Completed lines queued per pane before the bus drains them (13.3).
pub const LINE_QUEUE: usize = 1024;

/// The rule name of the delivery `notify test` makes
/// ([`Events::test_channel`]); a channel may answer it more fully than an
/// ordinary delivery (the `push` channel says when no device would get it).
pub const NOTIFY_TEST_RULE: &str = "notify-test";

/// How the bus starts.
#[derive(Clone, Debug)]
pub struct EventsConfig {
    /// `<state>/sessiond` (the outbox, `events.log`, test channel files).
    pub state_dir: PathBuf,
    /// The envelope's host ([`host_ref`]).
    pub host: HostRef,
    /// `[notify]`.
    pub notify: Notify,
    /// `[notifications]` (the desktop channel's policy with no client).
    pub notifications: Notifications,
    /// `sessiond.limits.event_rate`.
    pub event_rate: u32,
    /// The plugin tool executable (for `notify-desktop`); `None`: desktop
    /// notifications with no client are dropped and logged.
    pub helper: Option<PathBuf>,
    /// `<ENV_PREFIX>_TEST_CHANNELS=1` ([`test_channels_enabled`]).
    pub test_channels: bool,
    /// Delivery workers ([`WORKERS`]).
    pub workers: usize,
    /// How often the monitors are checked ([`TICK`]).
    pub tick: Duration,
}

impl EventsConfig {
    /// From the daemon's configuration and process environment.
    #[must_use]
    pub fn new(
        state_dir: PathBuf,
        host: HostRef,
        config: &crabitty_config::Config,
        helper: Option<PathBuf>,
    ) -> Self {
        Self {
            state_dir,
            host,
            notify: config.notify.clone(),
            notifications: config.notifications.clone(),
            event_rate: config.sessiond.limits.event_rate,
            helper,
            test_channels: test_channels_enabled(&|k| std::env::var(k).ok()),
            workers: WORKERS,
            tick: TICK,
        }
    }
}

enum Input {
    Raise(Box<Event>),
    Facts(FactsUpdate),
    SetPane(Box<PaneInfo>),
    PaneGone(PaneId),
    Signal(PaneId, PaneSignal),
    Quiet(PaneId, Box<crate::commands::QuietEvent>),
    Lines,
    Reload(
        Box<(RuleSet, Vec<crabitty_notify::Diagnostic>)>,
        LongCommand,
        bool,
    ),
    Sync(std::sync::mpsc::SyncSender<()>),
    Stop,
}

/// Completed lines from pane IO threads, bounded per pane.
struct LineQueues {
    queues: Mutex<HashMap<u64, VecDeque<String>>>,
    lost: AtomicU64,
    tx: Mutex<Option<Sender<Input>>>,
}

impl OutputSink for LineQueues {
    fn lines(&self, pane: crabitty_core::layout::PaneId, lines: &[String]) {
        let was_empty = {
            let mut q = self
                .queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let was_empty = q.values().all(VecDeque::is_empty);
            let e = q.entry(pane.0).or_default();
            for l in lines {
                if e.len() >= LINE_QUEUE {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                } else {
                    e.push_back(l.clone());
                }
            }
            was_empty
        };
        if was_empty
            && let Some(tx) = self
                .tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
        {
            let _ = tx.send(Input::Lines);
        }
    }

    fn lost(&self, _pane: crabitty_core::layout::PaneId, count: u64) {
        self.lost.fetch_add(count, Ordering::Relaxed);
    }
}

impl LineQueues {
    fn drain(&self) -> Vec<(u64, Vec<String>)> {
        let mut q = self
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.iter_mut()
            .filter(|(_, v)| !v.is_empty())
            .map(|(p, v)| (*p, v.drain(..).collect()))
            .collect()
    }
}

/// The running bus.
pub struct Events {
    tx: Sender<Input>,
    host: HostRef,
    rules: Arc<RwLock<Arc<RuleSet>>>,
    clocks: raise::Clocks,
    lines: Arc<LineQueues>,
    router: Arc<Router>,
    plugins: Arc<RwLock<Option<Arc<dyn PluginsPort>>>>,
    work: Arc<Work>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Events {
    /// Opens the outbox (resuming unsettled deliveries) and the event log,
    /// loads the rules (a rule set with invalid entries is still used at
    /// start: there is no previous one; the problems are logged) and
    /// starts the bus thread and the delivery workers.
    pub fn start(
        cfg: EventsConfig,
        to_actor: Arc<dyn Fn(EventsMsg) + Send + Sync>,
    ) -> Result<Arc<Self>, String> {
        let helper = cfg.helper.clone().map(|program| {
            Box::new(ToolHelper {
                program,
                timeout: desktop::HELPER_TIMEOUT,
            }) as Box<dyn HelperRunner>
        });
        let bus: Box<dyn Fn() -> bool + Send + Sync> =
            Box::new(|| session_bus_reachable(&|k| std::env::var(k).ok()));
        Self::start_with(cfg, to_actor, helper, bus)
    }

    /// [`Events::start`] with an explicit helper and session-bus check
    /// (tests: a fake helper, never the user's bus).
    pub fn start_with(
        cfg: EventsConfig,
        to_actor: Arc<dyn Fn(EventsMsg) + Send + Sync>,
        helper: Option<Box<dyn HelperRunner>>,
        bus: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&cfg.state_dir)
            .map_err(|e| format!("creating {}: {e}", cfg.state_dir.display()))?;
        let outbox = Outbox::open(&cfg.state_dir.join("outbox"))?;
        let log = Arc::new(Mutex::new(EventLog::open(
            &cfg.state_dir.join("events.log"),
            cfg.notify.log_text,
        )));
        let (rules, diags) = load_rules(&cfg.notify);
        if !diags.is_empty() {
            let mut l = log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            l.note("rules", &format!("{} problems in [notify]", diags.len()));
            // Each problem in words, as a reload prints them: a channel
            // left out (such as one of the removed kind `email`) says why
            // from the first start, not only after the file changes.
            for d in &diags {
                let line = format!(
                    "config: [notify] {}: {}",
                    d.item.as_deref().unwrap_or("-"),
                    d.message
                );
                l.note("rules", &line);
                eprintln!("{}: {line}", crabitty_brand::SESSION_BINARY_NAME);
            }
        }
        let work = Work::new(outbox);
        let facts = FactStore::new();
        let plugins: Arc<RwLock<Option<Arc<dyn PluginsPort>>>> = Arc::new(RwLock::new(None));
        let out = Outputs {
            to_actor: to_actor.clone(),
            plugins: plugins.clone(),
        };
        let app_running = facts.app_running_flag();
        let mut engine = Engine::new(
            cfg.host.clone(),
            rules,
            LongCommand(cfg.notify.long_command.as_std()),
            cfg.event_rate,
            log.clone(),
            work.clone(),
            out,
            facts,
        );
        let rules = engine.rules_handle();
        let router = Arc::new(Router {
            desktop: DesktopChannel {
                app_running,
                to_actor,
                policy: Mutex::new(cfg.notifications.clone()),
                limiter: Mutex::default(),
                helper,
                bus,
                now_ms: Box::new(log::now_ms),
            },
            log: log.clone(),
            test_channels: cfg.test_channels,
            test_dir: cfg.state_dir.join("test-channels"),
            rules: rules.clone(),
            plugins: RwLock::new(None),
            push: RwLock::new(None),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let lines = Arc::new(LineQueues {
            queues: Mutex::default(),
            lost: AtomicU64::new(0),
            tx: Mutex::new(Some(tx.clone())),
        });
        let clocks = engine.clocks();
        let mut threads = Vec::new();
        let (l2, tick) = (lines.clone(), cfg.tick);
        threads.push(
            std::thread::Builder::new()
                .name("events-bus".into())
                .spawn(move || bus_loop(&mut engine, &rx, &l2, tick))
                .map_err(|e| format!("starting the bus thread: {e}"))?,
        );
        let sink: Arc<dyn ChannelSink> = router.clone();
        threads.extend(workers::spawn(cfg.workers.max(1), &work, &sink, &log));
        Ok(Arc::new(Self {
            tx,
            host: cfg.host,
            rules,
            clocks,
            lines,
            router,
            plugins,
            work,
            threads: Mutex::new(threads),
        }))
    }

    /// The envelope's host for events the actor raises.
    #[must_use]
    pub fn host(&self) -> &HostRef {
        &self.host
    }

    /// A pane appeared or its facts changed.
    pub fn set_pane(&self, info: PaneInfo) {
        let _ = self.tx.send(Input::SetPane(Box::new(info)));
    }

    /// A pane is gone (after its exit was reported).
    pub fn pane_gone(&self, pane: PaneId) {
        let _ = self.tx.send(Input::PaneGone(pane));
    }

    /// A core pane event (only bell, OSC 133, program notifications and
    /// exit concern the bus).
    pub fn pane_event(&self, pane: PaneId, e: &crabitty_core::PaneEvent) {
        if let Some(s) = PaneSignal::from_pane_event(e) {
            self.signal(pane, s);
        }
    }

    /// A pane signal (when the actor builds it itself, for example a
    /// prompt mark with the command text read at `C`).
    pub fn signal(&self, pane: PaneId, s: PaneSignal) {
        let _ = self.tx.send(Input::Signal(pane, s));
    }

    /// A quiet event of a pane's command records (session-control spec
    /// 3): to tail subscribers and plugins only, never to a rule, the
    /// outbox or the event log.
    pub fn quiet(&self, pane: PaneId, q: crate::commands::QuietEvent) {
        let _ = self.tx.send(Input::Quiet(pane, Box::new(q)));
    }

    /// The pane's output clock; the daemon touches it on output.
    #[must_use]
    pub fn output_clock(&self, pane: PaneId) -> Arc<OutputClock> {
        raise::clock_of(&self.clocks, pane, log::now_ms())
    }

    /// Whether a trigger applies to panes of this session (subscribe the
    /// pane's lines then).
    #[must_use]
    pub fn wants_lines(&self, session_name: &str) -> bool {
        self.rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .triggers()
            .applies(session_name)
    }

    /// The sink for completed lines (`PaneAccess::subscribe_output`).
    #[must_use]
    pub fn line_sink(&self) -> Arc<dyn OutputSink> {
        self.lines.clone()
    }

    /// Lines dropped because a pane's queue was full.
    #[must_use]
    pub fn lines_lost(&self) -> u64 {
        self.lines.lost.load(Ordering::Relaxed)
    }

    /// Hot reload of `[notify]` and `[notifications]`: the new rules are
    /// used only when no entry was rejected (13.2); the policy always.
    pub fn reload(&self, notify: &Notify, notifications: &Notifications) -> ReloadOutcome {
        *self
            .router
            .desktop
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = notifications.clone();
        let (set, diagnostics) = load_rules(notify);
        let outcome = ReloadOutcome {
            applied: set.rejected() == 0,
            rejected: set.rejected(),
            diagnostics: diagnostics.clone(),
        };
        let _ = self.tx.send(Input::Reload(
            Box::new((set, diagnostics)),
            LongCommand(notify.long_command.as_std()),
            notify.log_text,
        ));
        outcome
    }

    /// The configured channel named `name` (`[[notify.channel]]`).
    #[must_use]
    pub fn channel(&self, name: &str) -> Option<crabitty_notify::ChannelSpec> {
        self.rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .channel(name)
            .cloned()
    }

    /// `notify test CHANNEL` (spec 8.1): one test notification through a
    /// configured channel, now, past the rules, cooldowns and the outbox
    /// (so an error is reported to the caller). Blocks for the channel's
    /// delivery (at most its 10 s budget): call it off the actor's thread.
    pub fn test_channel(&self, channel: &str) -> Result<(), String> {
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if rules.is_removed_email(channel) {
            return Err(crabitty_notify::REMOVED_EMAIL.to_owned());
        }
        let Some(spec) = rules.channel(channel) else {
            return Err(format!("no channel named `{channel}` in [notify]"));
        };
        let now = log::now_ms();
        let mut event = Event::new(
            crabitty_notify::EventKind::OscNotify,
            crabitty_notify::Origin::Daemon,
            self.host.clone(),
            now,
        );
        event
            .data
            .insert("title".into(), "Test notification".into());
        event.data.insert(
            "body".into(),
            format!("A test of the channel `{}`", spec.name).into(),
        );
        let d = crabitty_notify::Delivery {
            event,
            channel: spec.name.clone(),
            kind: spec.kind.clone(),
            rule: NOTIFY_TEST_RULE.into(),
            template: spec.template,
            include_command: false,
            attempt: 0,
        };
        self.router.deliver(&d).map_err(|e| e.message)
    }

    /// Events for subscribed plugins (`events2`).
    pub fn set_plugins(&self, p: Arc<dyn PluginsPort>) {
        *self
            .plugins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(p);
    }

    /// Delivery for plugin channel kinds.
    pub fn set_plugin_channels(&self, s: Arc<dyn ChannelSink>) {
        *self
            .router
            .plugins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(s);
    }

    /// Delivery for the built-in `push` kind (supporter-services 10.3).
    pub fn set_push(&self, p: Arc<dyn crate::msg::PushPort>) {
        *self
            .router
            .push
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(p);
    }

    /// Waits until the bus thread has handled everything sent before
    /// (tests; `false` after a stop).
    pub fn sync(&self, timeout: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.tx.send(Input::Sync(tx)).is_ok() && rx.recv_timeout(timeout).is_ok()
    }

    /// Pending deliveries in the outbox (including in flight).
    #[must_use]
    pub fn pending(&self) -> usize {
        self.work.lock().stats().pending
    }

    /// Stops the bus thread and the workers (deliveries in flight finish;
    /// pending ones stay journalled for the next start).
    pub fn shutdown(&self) {
        let _ = self.tx.send(Input::Stop);
        *self
            .lines
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.work.stop.store(true, Ordering::Release);
        self.work.wake();
        let threads = std::mem::take(
            &mut *self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for t in threads {
            let _ = t.join();
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Bus for Events {
    fn raise(&self, e: Event) {
        let _ = self.tx.send(Input::Raise(Box::new(e)));
    }

    fn facts(&self, f: FactsUpdate) {
        let _ = self.tx.send(Input::Facts(f));
    }
}

fn bus_loop(engine: &mut Engine, rx: &Receiver<Input>, lines: &LineQueues, tick: Duration) {
    let mut next_tick = Instant::now() + tick;
    let mut lost_seen = 0;
    loop {
        // The monitors' tick runs only while a pane is monitored; otherwise
        // the bus waits for input (spec 22 idle budget).
        let input = if engine.needs_tick() {
            let wait = next_tick.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(i) => Some(i),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(i) => Some(i),
                Err(_) => return,
            }
        };
        let now = SystemTime::now();
        match input {
            None => {}
            Some(Input::Stop) => return,
            Some(Input::Raise(e)) => {
                engine.raise(*e, now);
            }
            Some(Input::Facts(f)) => engine.facts(f),
            Some(Input::SetPane(p)) => engine.set_pane(*p, now),
            Some(Input::PaneGone(p)) => engine.pane_gone(p),
            Some(Input::Signal(p, s)) => engine.signal(p, s, now),
            Some(Input::Quiet(p, q)) => engine.quiet(p, &q, now),
            Some(Input::Lines) => {
                for (p, l) in lines.drain() {
                    engine.lines(PaneId(p), &l, now);
                }
                let lost = lines.lost.load(Ordering::Relaxed);
                if lost > lost_seen {
                    engine.note(
                        "lines-lost",
                        &format!("{} output lines dropped (queue full)", lost - lost_seen),
                    );
                    lost_seen = lost;
                }
            }
            Some(Input::Reload(b, long, log_text)) => {
                let (set, diags) = *b;
                engine.reload(set, diags, long, log_text);
            }
            Some(Input::Sync(tx)) => {
                let _ = tx.send(());
            }
        }
        if Instant::now() >= next_tick {
            engine.tick(SystemTime::now());
            next_tick = Instant::now() + tick;
        }
    }
}
