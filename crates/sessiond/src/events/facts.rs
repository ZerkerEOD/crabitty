//! Presence facts for rules (spec 12.4): the actor sends one
//! [`FactsUpdate`] per session on change (and one with `session: None`
//! for daemon-wide facts); the bus derives [`Facts`] per event. Presence
//! is never logged and never leaves the daemon.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crabitty_notify::{Event, Facts};
use crabitty_session_proto::ids::PaneId;

use crate::msg::FactsUpdate;

/// The latest presence facts.
#[derive(Debug, Default)]
pub struct FactStore {
    sessions: HashMap<u64, FactsUpdate>,
    /// Any client connected to this daemon (shared with the desktop
    /// channel, which picks clients or the helper by it).
    app_running: Arc<AtomicBool>,
}

impl FactStore {
    /// Empty: no client connected.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The `app_running` flag the desktop channel reads.
    #[must_use]
    pub fn app_running_flag(&self) -> Arc<AtomicBool> {
        self.app_running.clone()
    }

    /// Applies an update. `app_running` is daemon-wide: the latest update
    /// of any session sets it.
    pub fn update(&mut self, f: FactsUpdate) {
        self.app_running.store(f.app_running, Ordering::Release);
        if let Some(s) = f.session {
            if f.client_attached || !f.visible_panes.is_empty() || !f.focused_panes.is_empty() {
                self.sessions.insert(s.0, f);
            } else {
                self.sessions.remove(&s.0);
            }
        }
    }

    /// A session ended.
    pub fn forget_session(&mut self, s: u64) {
        self.sessions.remove(&s);
    }

    /// The facts an event is evaluated with.
    #[must_use]
    pub fn for_event(&self, e: &Event) -> Facts {
        let app_running = self.app_running.load(Ordering::Acquire);
        let Some(f) = e.session.as_ref().and_then(|s| self.sessions.get(&s.id)) else {
            return Facts {
                app_running,
                ..Facts::default()
            };
        };
        let pane = e.pane.as_ref().map(|p| p.id);
        let shows = |list: &[PaneId]| pane.is_some_and(|p| list.iter().any(|x| x.0 == p));
        Facts {
            session_focused: shows(&f.focused_panes),
            pane_visible: shows(&f.visible_panes),
            client_attached: f.client_attached,
            app_running,
            idle_minutes: if f.client_attached {
                f.idle_minutes
            } else {
                None
            },
        }
    }
}
