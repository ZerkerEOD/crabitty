//! The window's side of the calm rules (`crate::calm`): the hold of the
//! programs mark and the room each status pill keeps.
//!
//! Both are brought up to date with a time at every wake
//! ([`TerminalWindow::calm_wake`]) and every frame (`render`), and when a
//! new list of programs arrives (`controls`). Each asks for a wake at the
//! moment something may change by time alone: the hold's end, a slot that
//! may shrink. `chrome_model` reads them and stays free of the clock.

use std::time::Instant;

use crabitty_config::model::StatusPills;

use super::TerminalWindow;
use crate::Host;
use crate::calm::{HeldMark, PillKey, ProgramsHold, SlotMemory};
use crate::chrome::pill_width;
use crate::session::controls::may_type;

/// The calm rules' memory of one window.
#[derive(Debug, Default)]
pub(super) struct CalmState {
    /// The programs mark's hold.
    pub(super) hold: ProgramsHold,
    /// What the mark shows, as of the last update.
    pub(super) held: Option<HeldMark>,
    /// The room each pill keeps.
    pub(super) slots: SlotMemory,
    /// What the rooms were measured for: the scale's bits and the pills'
    /// form. Another one forgets them (a pill that shows words now is not
    /// held as wide as its icon).
    measured: Option<(u32, StatusPills)>,
}

impl TerminalWindow {
    /// Whether the pills show icons in place of words where all is well
    /// (`tabs.status_pills`).
    pub(super) fn icons(&self) -> bool {
        self.config.tabs.status_pills == StatusPills::Icons
    }

    /// The hold follows the session's programs as of `now`. A plain
    /// window, another account's session and a link that ended hold
    /// nothing.
    pub(super) fn hold_observe(&mut self, now: Instant) {
        let attached = match &self.session {
            Some(s) if s.end.is_none() && s.link.guest_of().is_none() => {
                Some((s.controls.len(), s.controls.iter().any(may_type)))
            }
            _ => None,
        };
        match attached {
            Some((n, can_type)) => self.calm.hold.observe(now, n, can_type),
            None => self.calm.hold.clear(),
        }
        self.calm.held = self.calm.hold.mark(now);
    }

    /// Brings the hold and the pills' rooms up to `now`. Returns whether
    /// the strip changed (the mark, or a room that shrank) and when it may
    /// change next by time alone.
    pub(super) fn calm_update(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let before = self.calm.held;
        self.hold_observe(now);
        let mut changed = before != self.calm.held;
        let scale = self.renderer.geometry().surface.scale.0;
        let form = (scale.to_bits(), self.config.tabs.status_pills);
        if self.calm.measured != Some(form) {
            self.calm.slots.clear();
            self.calm.measured = Some(form);
        }
        let pills: Vec<(PillKey, u32)> = self
            .chrome_model()
            .status
            .iter()
            .filter_map(|s| {
                let width = pill_width(s, scale, &|t| self.renderer.chrome_text_width(t));
                s.key.clone().map(|k| (k, width))
            })
            .collect();
        changed |= self.calm.slots.update(now, pills);
        let next = [
            self.calm.hold.next_change(now),
            self.calm.slots.next_change(),
        ]
        .into_iter()
        .flatten()
        .min();
        (changed, next)
    }

    /// At every wake: [`calm_update`](Self::calm_update), and a wake at the
    /// next moment the mark or a room may change. Returns whether to draw.
    pub(super) fn calm_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let (changed, next) = self.calm_update(now);
        if let Some(at) = next {
            host.schedule_wake(at);
        }
        changed
    }

    /// The room `key` keeps now (0: none).
    pub(super) fn pill_room(&self, key: Option<&PillKey>) -> u32 {
        key.map_or(0, |k| self.calm.slots.width(k))
    }
}
