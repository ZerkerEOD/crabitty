//! Local panes' events for the GUI's rule engine
//! (`docs/specs/remote-sessions.md` 12.2, 12.3, 14.4; WP-GUIN).
//!
//! A local (direct-PTY) pane raises the event types of 12.2 through the
//! process's [`LocalEvents`] (the GUI executable's bus over the `notify`
//! crate; the core links no `notify`): `pane.exited`, `command.finished`
//! (the bus applies `notify.long_command`), `bell`, `osc.notify`,
//! `activity` and `silence` (the profile's `monitor` table), and completed
//! output lines for the bus's triggers (`output.matched`). GUI plugins'
//! `events2.emit` becomes a `plugin:<id>/<name>` event (`plugins`).
//!
//! Session panes raise nothing here: the daemon raises their events and a
//! session window only shows the deliveries it is sent (10.1, 12.3).
//!
//! The Phase 3 notifications are the built-in default rules
//! ([`crate::notify::BUILTIN_DESKTOP_RULES`]) and the window carries them
//! out inline through the Phase 3 path, unchanged; the bus never delivers
//! them to `desktop` again. With `notify.default_rules = false` the inline
//! path is off for them and a user rule naming `desktop` reaches the window
//! through [`LocalEvents::take_desktop`], shown through the same policy and
//! process-wide limiter.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Host;
use crate::layout::PaneId;
use crate::notify::LocalEvents;
use crate::plugins::{OUTPUT_LINE_BYTES, OutputSink};
use crate::session::{LocalEvent, LocalEventKind, Presence};

use super::TerminalWindow;

/// `activity` needs at least this much silence before the output (12.2's
/// `monitor.quiet_for`; the daemon's constant, `events::QUIET_FOR`).
pub(super) const QUIET_FOR: Duration = Duration::from_secs(10);

/// One local pane's monitors (the profile's `monitor` table, 12.2).
#[derive(Clone, Copy, Debug)]
struct Monitor {
    activity: bool,
    silence_s: u32,
    /// Last time the pane's engine changed (its output).
    last_output: Instant,
    /// `silence` was raised for the stretch that started at
    /// `last_output`.
    silence_raised: bool,
}

/// What the window keeps for its local events.
pub(crate) struct LocalState {
    events: Option<Arc<dyn LocalEvents>>,
    /// The bus has this window's configuration and waker (the window's
    /// id, to unregister it when the window goes).
    registered: Option<crate::layout::WindowId>,
    /// The presence last reported.
    presence: Option<Presence>,
    monitors: HashMap<PaneId, Monitor>,
    /// Panes whose completed lines feed the bus's triggers.
    lines: HashMap<PaneId, Arc<LineTap>>,
    /// Panes looked at for monitors (so a pane gets its profile's table
    /// once).
    seen: HashSet<PaneId>,
    /// The plugin host epoch whose notification kinds the bus has, and
    /// whether it got some.
    kinds: Option<(u64, bool)>,
}

impl LocalState {
    pub(crate) fn new(events: Option<Arc<dyn LocalEvents>>) -> Self {
        Self {
            events,
            registered: None,
            presence: None,
            monitors: HashMap::new(),
            lines: HashMap::new(),
            seen: HashSet::new(),
            kinds: None,
        }
    }
}

impl Drop for LocalState {
    /// The window is gone: the bus forgets its waker, presence and pending
    /// desktop deliveries.
    fn drop(&mut self) {
        if let (Some(e), Some(w)) = (&self.events, self.registered) {
            e.window_waker(w, None);
        }
    }
}

/// Completed lines of one local pane, forwarded to the bus as
/// [`LocalEventKind::OutputLine`] from the pane's IO thread. The bus's
/// `raise` never blocks (a full queue drops).
pub(super) struct LineTap {
    events: Arc<dyn LocalEvents>,
    /// The event fields other than the kind, refreshed by the window.
    template: Mutex<LocalEvent>,
}

impl OutputSink for LineTap {
    fn lines(&self, _pane: PaneId, lines: &[String]) {
        let t = self
            .template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for l in lines {
            let mut e = t.clone();
            e.kind = LocalEventKind::OutputLine(crate::plugins::clip_to(l, OUTPUT_LINE_BYTES));
            self.events.raise(e);
        }
    }
}

impl TerminalWindow {
    /// Replaces the window's local event bus (the GUI executable installs
    /// one process-wide with [`crate::notify::set_local_events`] before
    /// windows open; tests give each window its own). `None`: no local
    /// events.
    pub fn set_local_events(&mut self, events: Option<Arc<dyn LocalEvents>>) {
        for (id, tap) in std::mem::take(&mut self.local.lines) {
            if let Some(st) = self.panes.get(&id) {
                st.pane.set_output_lines(id, None);
            }
            drop(tap);
        }
        self.local = LocalState::new(events);
    }

    /// Raises a local pane's event (nothing for a session window's panes,
    /// spec 12.3, or without a bus).
    pub(super) fn local_event(&self, pane: PaneId, kind: LocalEventKind) {
        if !self.local_triggers() {
            return;
        }
        let Some(events) = &self.local.events else {
            return;
        };
        if let Some(e) = self.local_event_of(pane, kind) {
            events.raise(e);
        }
    }

    /// A GUI plugin's `events2.emit` (spec 12.2 `plugin:<id>/<name>`): the
    /// GUI's own event, raised whatever window drained it; it is about no
    /// pane (the bus attaches none, as the daemon's would not).
    pub(super) fn local_plugin_event(&self, plugin: String, name: String, data_json: String) {
        let Some(events) = &self.local.events else {
            return;
        };
        events.raise(LocalEvent {
            kind: LocalEventKind::Plugin {
                plugin,
                name,
                data_json,
            },
            window: self.id,
            tab: None,
            pane: self.focused_pane(),
            tab_title: String::new(),
            pane_title: String::new(),
            cwd: None,
            parked: false,
        });
    }

    /// The event for `pane` with its tab, titles, directory and parked
    /// flag; `None` for a pane this window does not hold.
    fn local_event_of(&self, pane: PaneId, kind: LocalEventKind) -> Option<LocalEvent> {
        let st = self.panes.get(&pane)?;
        let parked = self.model.is_parked(pane);
        let tab = match self.tab_index_of_pane(pane) {
            Some(i) => Some(self.model.tabs()[i].id()),
            None => self.tray.get(pane).map(|t| t.from_tab),
        };
        let tab_title = tab.and_then(|t| self.tab_title(t)).unwrap_or_default();
        Some(LocalEvent {
            kind,
            window: self.id,
            tab,
            pane,
            tab_title,
            pane_title: st.title.clone(),
            cwd: st.cwd.as_ref().map(|w| w.path.clone()),
            parked,
        })
    }

    /// Whether a Phase 3 trigger of this kind is shown inline: the
    /// built-in default rules (spec 21) are on.
    pub(super) fn inline_default_rules(&self) -> bool {
        self.config.notify.default_rules
    }

    /// Once per wake, after the panes' events: registers the window with
    /// the bus (configuration and waker; registering loads nothing: the
    /// bus starts its threads and reads its files at its first event,
    /// spec 12.3), shows rule-made desktop deliveries,
    /// checks the monitors, keeps the trigger taps and reports presence.
    /// Returns whether a redraw is needed.
    pub(super) fn local_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some(events) = self.local.events.clone() else {
            return false;
        };
        if self.local.registered.is_none() {
            self.local.registered = Some(self.id);
            events.configure(&self.config);
            events.window_waker(self.id, Some(self.pane().waker().clone()));
        }
        // The plugin host's channel kinds, once per host start (14.1).
        let epoch = self.process.plugin_rt().epoch();
        if self.local.kinds.is_none_or(|(e, got)| e != epoch || !got) {
            let kinds = self
                .process
                .with_plugin_bridge(|b| b.notify_kinds())
                .flatten();
            let got = kinds.is_some();
            if self.local.kinds.is_none_or(|(e, g)| e != epoch || g != got) {
                events.set_notify_kinds(kinds);
            }
            self.local.kinds = Some((epoch, got));
        }
        let mut redraw = false;
        for d in events.take_desktop(self.id) {
            if self.panes.contains_key(&d.pane) {
                redraw |= self.notify_trigger(host, d.pane, d.trigger, now);
            }
        }
        if !self.local_triggers() {
            return redraw;
        }
        self.local_monitors(host, &events, now);
        self.local_line_taps(&events);
        let presence = Presence {
            focused: self.focused,
            idle_ms: 0,
            visible_panes: self.visible_panes(),
            tray_expanded: self.tray.expanded && !self.tray.is_empty(),
        };
        if self.local.presence.as_ref() != Some(&presence) {
            events.window_presence(self.id, presence.clone());
            self.local.presence = Some(presence);
        }
        redraw
    }

    /// `activity` and `silence` for panes whose profile monitors them
    /// (12.2). A pane's engine changing is its output; a timed wake
    /// checks silence.
    fn local_monitors(&mut self, host: &mut dyn Host, events: &Arc<dyn LocalEvents>, now: Instant) {
        let mut ids = self.pane_ids();
        ids.extend(self.tray.panes());
        let mut raise = Vec::new();
        for id in ids {
            let Some(st) = self.panes.get(&id) else {
                continue;
            };
            if self.local.seen.insert(id) {
                let m = st
                    .profile
                    .as_deref()
                    .and_then(|p| self.config.profile.get(p))
                    .map(|p| p.monitor.clone())
                    .unwrap_or_default();
                if m.activity || m.silence > 0 {
                    self.local.monitors.insert(
                        id,
                        Monitor {
                            activity: m.activity,
                            silence_s: m.silence,
                            last_output: now,
                            silence_raised: false,
                        },
                    );
                }
            }
            let Some(m) = self.local.monitors.get_mut(&id) else {
                continue;
            };
            if st.pane.is_dirty() {
                let quiet = now.saturating_duration_since(m.last_output);
                if m.activity && quiet >= QUIET_FOR {
                    raise.push((
                        id,
                        LocalEventKind::Activity {
                            quiet_ms: u64::try_from(quiet.as_millis()).unwrap_or(u64::MAX),
                        },
                    ));
                }
                m.last_output = now;
                m.silence_raised = false;
            }
            if m.silence_s > 0 && !m.silence_raised {
                let at = m.last_output + Duration::from_secs(u64::from(m.silence_s));
                if now >= at {
                    m.silence_raised = true;
                    raise.push((
                        id,
                        LocalEventKind::Silence {
                            seconds: m.silence_s,
                        },
                    ));
                } else {
                    host.schedule_wake(at);
                }
            }
        }
        for (id, kind) in raise {
            if let Some(e) = self.local_event_of(id, kind) {
                events.raise(e);
            }
        }
    }

    /// Completed lines of local panes for the bus's triggers (13.3), while
    /// `[[notify.trigger]]` entries exist.
    ///
    /// SEAM(GUIN, tap): a pane has one line subscriber
    /// (`Pane::set_output_lines`: a new one replaces the old) and the GUI's
    /// plugin host uses it for plugins' `output` events (`pane_access.rs`).
    /// Until the tap gains a second subscriber for the core's own triggers
    /// (the change is in the WP-GUIN report, for `crates/core/src/tap.rs`
    /// and `pane.rs`), local triggers tap panes only while plugins are off
    /// (`plugins.enabled = false`), so they never take a plugin's lines.
    fn local_line_taps(&mut self, events: &Arc<dyn LocalEvents>) {
        let want = !self.config.notify.trigger.0.is_empty() && !self.config.plugins.enabled;
        let mut ids = self.pane_ids();
        ids.extend(self.tray.panes());
        if !want {
            for (id, _) in std::mem::take(&mut self.local.lines) {
                if let Some(st) = self.panes.get(&id) {
                    st.pane.set_output_lines(id, None);
                }
            }
            return;
        }
        self.local.lines.retain(|id, _| ids.contains(id));
        for id in ids {
            let Some(template) = self.local_event_of(id, LocalEventKind::Bell) else {
                continue;
            };
            match self.local.lines.get(&id) {
                Some(tap) => {
                    *tap.template
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = template;
                }
                None => {
                    let tap = Arc::new(LineTap {
                        events: events.clone(),
                        template: Mutex::new(template),
                    });
                    if let Some(st) = self.panes.get(&id) {
                        st.pane
                            .set_output_lines(id, Some(tap.clone() as Arc<dyn OutputSink>));
                    }
                    self.local.lines.insert(id, tap);
                }
            }
        }
    }

    /// A pane is gone: its monitor and tap go.
    pub(super) fn local_pane_gone(&mut self, id: PaneId) {
        self.local.monitors.remove(&id);
        self.local.seen.remove(&id);
        self.local.lines.remove(&id);
    }

    /// A configuration reload reaches the bus (`[notify]`,
    /// `[notifications]`; spec 13.2) and the monitors of panes opened
    /// later.
    pub(super) fn local_config_reloaded(&mut self) {
        if let Some(e) = &self.local.events
            && self.local.registered.is_some()
        {
            e.configure(&self.config);
        }
    }
}
