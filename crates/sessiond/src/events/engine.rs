//! The bus's state, driven by one thread (spec 3.3: "one bus thread with
//! delivery workers"): raising, the event-rate limit into the bus,
//! presence facts, rule evaluation with cooldowns, enqueueing into the
//! outbox, the event log, notices for subscribed clients and events for
//! plugins. Every call takes the time from its caller, so tests drive it
//! with scripted panes and a scripted clock.

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use crabitty_config::model::Notify;
use crabitty_notify::{
    Cooldowns, Delivery, Diagnostic, Enqueued, Event, EventKind, HostRef, RuleSet,
};
use crabitty_session_proto::ids::{PaneId, SessionId};

use super::facts::FactStore;
use super::log::EventLog;
use super::raise::{LongCommand, OutputClock, PaneInfo, PaneSignal, PaneTracker, ms};
use super::workers::Work;
use crate::commands::QuietEvent;
use crate::msg::{EventsMsg, FactsUpdate, PluginsPort};

/// Where the bus's results go besides the outbox.
#[derive(Clone)]
pub struct Outputs {
    /// To the actor (desktop deliveries and notices).
    pub to_actor: Arc<dyn Fn(EventsMsg) + Send + Sync>,
    /// Plugins that subscribed (`events2`; WP-PHOST).
    pub plugins: Arc<RwLock<Option<Arc<dyn PluginsPort>>>>,
}

impl std::fmt::Debug for Outputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outputs").finish_non_exhaustive()
    }
}

/// `[notify]` as a rule set: the raw arrays plus `default_rules`
/// ([`RuleSet::load`]).
#[must_use]
pub fn load_rules(n: &Notify) -> (RuleSet, Vec<Diagnostic>) {
    let mut t = n.rules_table();
    // A `toml::Value::Boolean` built through serde, so this crate needs no
    // direct `toml` dependency.
    if let Ok(v) = serde_json::from_value(serde_json::Value::Bool(n.default_rules)) {
        t.insert("default_rules".to_owned(), v);
    }
    RuleSet::load(&t)
}

/// The outcome of a hot reload of `[notify]` (13.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadOutcome {
    /// The new rule set is in use; `false`: some entries were invalid and
    /// the previous set stays.
    pub applied: bool,
    /// Entries left out.
    pub rejected: usize,
    /// Problems, for the settings screen and `events` diagnostics.
    pub diagnostics: Vec<Diagnostic>,
}

/// Token bucket for events into the bus (`sessiond.limits.event_rate`
/// per second, burst one second's worth).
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

    /// One unit is 1/1000 event: a millisecond adds `per_s` units.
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

/// The bus's state.
pub struct Engine {
    host: HostRef,
    rules: Arc<RwLock<Arc<RuleSet>>>,
    cooldowns: Cooldowns,
    facts: FactStore,
    panes: PaneTracker,
    long: LongCommand,
    gate: RateGate,
    log: Arc<Mutex<EventLog>>,
    work: Arc<Work>,
    out: Outputs,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// A bus over an opened outbox.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: HostRef,
        rules: RuleSet,
        long: LongCommand,
        event_rate: u32,
        log: Arc<Mutex<EventLog>>,
        work: Arc<Work>,
        out: Outputs,
        facts: FactStore,
    ) -> Self {
        work.lock().configure(rules.channels());
        Self {
            host,
            rules: Arc::new(RwLock::new(Arc::new(rules))),
            cooldowns: Cooldowns::default(),
            facts,
            panes: PaneTracker::new(),
            long,
            gate: RateGate::new(event_rate),
            log,
            work,
            out,
        }
    }

    /// The host of this daemon's events.
    #[must_use]
    pub fn host(&self) -> &HostRef {
        &self.host
    }

    /// The shared current rule set (the channel router and the trigger
    /// check read it).
    #[must_use]
    pub fn rules_handle(&self) -> Arc<RwLock<Arc<RuleSet>>> {
        self.rules.clone()
    }

    /// The current rule set.
    #[must_use]
    pub fn rules(&self) -> Arc<RuleSet> {
        self.rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The pane tracker's shared clocks.
    #[must_use]
    pub fn clocks(&self) -> super::raise::Clocks {
        self.panes.clocks()
    }

    /// Installs a rule set whose load rejected nothing, or keeps the
    /// previous one (13.2); the outcome is logged.
    pub fn reload(
        &mut self,
        new: RuleSet,
        diagnostics: Vec<Diagnostic>,
        long: LongCommand,
        log_text: bool,
    ) -> ReloadOutcome {
        self.long = long;
        let rejected = new.rejected();
        let mut log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        log.set_log_text(log_text);
        let applied = rejected == 0;
        if applied {
            self.work.lock().configure(new.channels());
            *self
                .rules
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(new);
            log.note(
                "reload",
                &format!("rules reloaded ({} problems)", diagnostics.len()),
            );
        } else {
            log.note(
                "reload",
                &format!("{rejected} invalid notify entries: the previous rules stay in use"),
            );
        }
        ReloadOutcome {
            applied,
            rejected,
            diagnostics,
        }
    }

    /// Presence facts (12.4).
    pub fn facts(&mut self, f: FactsUpdate) {
        self.facts.update(f);
    }

    /// A pane's facts changed (or it is new).
    pub fn set_pane(&mut self, info: PaneInfo, now: SystemTime) {
        self.panes.set(info, ms(now));
    }

    /// A pane is gone.
    pub fn pane_gone(&mut self, pane: PaneId) {
        self.panes.remove(pane);
    }

    /// A pane's output clock.
    pub fn clock(&mut self, pane: PaneId, now: SystemTime) -> Arc<OutputClock> {
        self.panes.clock(pane, ms(now))
    }

    /// The pane's facts, if known.
    #[must_use]
    pub fn pane(&self, pane: PaneId) -> Option<&PaneInfo> {
        self.panes.info(pane)
    }

    /// A pane signal (bell, OSC 133 mark, program notification, exit).
    pub fn signal(&mut self, pane: PaneId, sig: PaneSignal, now: SystemTime) {
        if let Some(e) = self.panes.signal(&self.host, pane, sig, self.long, ms(now)) {
            self.raise(e, now);
        }
    }

    /// Completed output lines of a pane (triggers, 13.3).
    pub fn lines(&mut self, pane: PaneId, lines: &[String], now: SystemTime) {
        let rules = self.rules();
        if rules.triggers().is_empty() {
            return;
        }
        let events = self.panes.lines(
            &self.host,
            rules.triggers(),
            &mut self.cooldowns,
            pane,
            lines,
            now,
        );
        for e in events {
            self.raise(e, now);
        }
    }

    /// Whether [`Engine::tick`] has anything to do (a monitored pane).
    #[must_use]
    pub fn needs_tick(&self) -> bool {
        self.panes.monitored()
    }

    /// The monitors (activity, silence).
    pub fn tick(&mut self, now: SystemTime) {
        for e in self.panes.tick(&self.host, ms(now)) {
            self.raise(e, now);
        }
    }

    /// Notes something in the event log.
    pub fn note(&self, what: &str, message: &str) {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note(what, message);
    }

    /// Evaluates one event: rate gate, rules, outbox, log, notices,
    /// plugins. Returns the deliveries journalled.
    pub fn raise(&mut self, e: Event, now: SystemTime) -> Vec<Delivery> {
        let now_ms = ms(now);
        if !self.gate.allow(now_ms) {
            self.gate.dropped += 1;
            if !self.gate.dropping {
                self.gate.dropping = true;
                self.note(
                    "dropped",
                    "events dropped: more than `sessiond.limits.event_rate` per second",
                );
            }
            return Vec::new();
        }
        self.gate.dropping = false;
        if let (EventKind::SessionExited, Some(s)) = (&e.kind, &e.session) {
            self.facts.forget_session(s.id);
        }
        let rules = self.rules();
        let facts = self.facts.for_event(&e);
        let deliveries = rules.evaluate(&e, &facts, now, &mut self.cooldowns);
        let mut matched: Vec<String> = Vec::new();
        for d in &deliveries {
            if !matched.contains(&d.rule) {
                matched.push(d.rule.clone());
            }
        }
        let mut queued = Vec::new();
        {
            let mut log = self
                .log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            log.event(&e, &matched);
            let mut o = self.work.lock();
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
            self.work.wake();
        }
        self.notice(&e);
        queued
    }

    /// A quiet event of a pane (session-control spec 3): one for every
    /// prompt and command, so it takes none of [`raise`](Self::raise)'s
    /// steps but the last. No rate gate of the bus (the pane's records
    /// have their own), no rule, no outbox, no `events.log`: tail
    /// subscribers and plugins only. A pane the bus does not know raises
    /// nothing.
    pub fn quiet(&mut self, pane: PaneId, q: &QuietEvent, now: SystemTime) {
        let Some(info) = self.panes.info(pane) else {
            return;
        };
        let (kind, data) = super::raise::quiet(q);
        let e = super::raise::pane_event(&self.host, info, kind, data, ms(now));
        self.notice(&e);
    }

    /// Hands an event to the actor (for `events tail`) and to the plugins.
    fn notice(&self, e: &Event) {
        (self.out.to_actor)(EventsMsg::Notice {
            session: e.session.as_ref().map(|s| SessionId(s.id)),
            kind: e.kind.as_type(),
            json: e.to_json(),
        });
        let plugins = self
            .out
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(p) = plugins {
            p.bus_events(std::slice::from_ref(e));
        }
    }

    /// Events dropped by the rate gate so far.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.gate.dropped
    }
}

/// Bus thread tick: how often the monitors are checked.
pub const TICK: Duration = Duration::from_millis(500);
