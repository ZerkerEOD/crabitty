//! A tab dragged out of its strip: onto another window of this process
//! (it moves there), outside every window (it becomes a window of its
//! own), or cancelled.
//!
//! Inside the strip a drag reorders, as before. Once the pointer leaves
//! the strip the core asks the shell for the platform's drag
//! ([`Host::begin_tab_drag`]); from then on the shell reports where the
//! drag is ([`TerminalWindow::tab_drag_over`], [`tab_drag_left`] on the
//! window under the pointer) and how it ended
//! ([`TerminalWindow::tab_drag_ended`] on the window it began in).
//!
//! The pointer leaves the strip when, with the button held, it is more
//! than one strip height above or below the strip, or outside the
//! window. A plugin's page never leaves (it reorders as before), and a
//! shell without a platform drag answers `false`: the reorder goes on.
//!
//! [`tab_drag_left`]: TerminalWindow::tab_drag_left

use std::time::Instant;

use crabitty_config::ActionRef;

use super::{BannerKind, TerminalWindow};
use crate::action::ActionError;
use crate::layout::{TabId, WindowId};
use crate::{Host, TabDrag};

/// Longest tab title the picture under the pointer shows, in characters.
const DRAG_TITLE_CHARS: usize = 40;

/// How a tab drag that left its strip ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabDragEnd {
    /// Dropped on a window of this process (the one it began in included).
    /// `index`: the place among that window's tabs the drop pointed at
    /// ([`TerminalWindow::tab_drop_index`]); `None`: after its last tab.
    Onto {
        /// The window it was dropped on.
        window: WindowId,
        /// Where among its tabs.
        index: Option<usize>,
    },
    /// Released outside every window of this process.
    Outside,
    /// Cancelled (Escape, or the platform ended the drag).
    Cancelled,
}

/// Where a tab drag of this window stands (`MouseState::tab_drag_out`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DragOut {
    /// In the strip, or no drag: a drag reorders.
    #[default]
    Inside,
    /// It left the strip and the shell has no platform drag: the reorder
    /// goes on, and the shell is not asked again for this press.
    Refused,
    /// The platform's drag runs: the window waits for `tab_drag_ended`.
    Native,
}

impl TerminalWindow {
    /// A tab drag of this process is over this window at (`x`, `y`), in
    /// the units of pointer events. Shows where a drop would put the tab
    /// and returns whether a drop here would be taken.
    ///
    /// On the strip the mark stands between the two tabs the tab would go
    /// between; over the panes it stands after the last tab (in the window
    /// the drag began in, over its own panes, nothing is marked: a drop
    /// there leaves the tab where it is). A window that can take nothing
    /// now (it is handing over, ended, read only, a guest's) shows no mark
    /// and answers `false`.
    pub fn tab_drag_over(&mut self, host: &mut dyn Host, x: f64, y: f64) -> bool {
        let source = self.drag_source_tab().is_some();
        if !source && self.take_facts().refusal.is_some() {
            self.set_drop_mark(host, None);
            return false;
        }
        let mark = match self.drop_place(x, y) {
            Some((_, edge)) => Some(edge),
            None if source => None,
            None => self.end_edge(),
        };
        self.set_drop_mark(host, mark);
        true
    }

    /// The tab drag left this window (or ended): the mark goes.
    pub fn tab_drag_left(&mut self, host: &mut dyn Host) {
        self.set_drop_mark(host, None);
    }

    /// Where a drop at (`x`, `y`) puts the tab among this window's tabs:
    /// `Some(i)` on the strip, the place it then has (in the window the
    /// drag began in the dragged tab is not counted, so `i` is where it
    /// ends up); `None` anywhere else (after the last tab).
    #[must_use]
    pub fn tab_drop_index(&self, x: f64, y: f64) -> Option<usize> {
        self.drop_place(x, y).map(|(i, _)| i)
    }

    /// The tab drag that began in this window ended. Onto this window:
    /// the tab goes to `index` (on the strip) or stays. Onto another
    /// window: as `move_tab_to_window` with that window, then the tab goes
    /// to `index` there. Outside: as `move_tab_to_new_window`, unless it
    /// is the window's only tab. Cancelled: nothing changes. In every case
    /// the drag and any mark of this window are gone afterwards.
    pub fn tab_drag_ended(&mut self, host: &mut dyn Host, end: TabDragEnd) {
        let Some(tab) = self.drag_source_tab() else {
            // No drag of this window under way (a press ended it, or the
            // shell reports twice): nothing moves.
            self.set_drop_mark(host, None);
            return;
        };
        self.tab_drag_reset(host);
        let Some(at) = self.model.index_of(tab) else {
            // The tab closed while it was dragged.
            return;
        };
        match end {
            TabDragEnd::Cancelled => {}
            TabDragEnd::Onto { window, index } if window == self.id => {
                if let Some(to) = index
                    && to != at
                {
                    let index = u16::try_from(to).unwrap_or(u16::MAX);
                    let tab = super::model::wt(tab);
                    let mv = crabitty_session_proto::intent::Intent::MoveTab { tab, index };
                    let _ = self.apply_intent(&mv, Instant::now());
                    self.chrome_update(host);
                }
            }
            TabDragEnd::Onto { window, index } => {
                self.select_dragged(host, tab);
                self.drop_tab_on_window(host, window, index);
            }
            TabDragEnd::Outside => {
                // A window's only tab dropped outside: the window stays
                // where it is, without a word.
                if self.model.len() < 2 {
                    return;
                }
                self.select_dragged(host, tab);
                let action = ActionRef::parse("move_tab_to_new_window")
                    .unwrap_or_else(|_| ActionRef::none());
                if let Err(e) = self.perform(host, &action)
                    && !matches!(e, ActionError::NotImplemented)
                {
                    self.show_banner(e.to_string(), BannerKind::Warning);
                    host.request_redraw();
                }
            }
        }
    }

    // ------------------------------------------------------- inside

    /// Whether this window's tab drag is the platform's now.
    pub(super) fn tab_drag_native(&self) -> bool {
        self.mouse.tab_drag.is_some() && self.mouse.tab_drag_out == DragOut::Native
    }

    /// The tab of this window the platform's drag carries.
    fn drag_source_tab(&self) -> Option<TabId> {
        self.mouse
            .tab_drag
            .filter(|_| self.mouse.tab_drag_out == DragOut::Native)
    }

    /// Ends this window's tab drag here, whatever its state: no drag, no
    /// mark, nothing pressed in the strip.
    pub(super) fn tab_drag_reset(&mut self, host: &mut dyn Host) {
        self.mouse.tab_drag = None;
        self.mouse.tab_drag_out = DragOut::Inside;
        self.chrome_state.pressed = None;
        self.set_drop_mark(host, None);
        host.request_redraw();
    }

    /// A motion of a tab drag that is still the strip's: when it takes the
    /// pointer out of the strip, the shell is asked once for the
    /// platform's drag. Returns whether that drag runs now (the motion is
    /// then not a reorder).
    pub(super) fn tab_drag_leaves(
        &mut self,
        host: &mut dyn Host,
        dragged: TabId,
        x: f64,
        y: f64,
    ) -> bool {
        if self.mouse.tab_drag_out != DragOut::Inside || !self.out_of_strip(x, y) {
            return false;
        }
        // A plugin's page stays in its window: it is not in the layout,
        // and its tab is selected (`views`).
        if self.model.index_of(dragged).is_none() || self.views.active().is_some() {
            return false;
        }
        let title = self.tab_title(dragged).unwrap_or_default();
        let drag = TabDrag {
            tab: dragged,
            title: crate::notify::sanitize(&title, DRAG_TITLE_CHARS * 4)
                .chars()
                .take(DRAG_TITLE_CHARS)
                .collect(),
            x,
            y,
        };
        if !host.begin_tab_drag(&drag) {
            self.mouse.tab_drag_out = DragOut::Refused;
            return false;
        }
        self.mouse.tab_drag_out = DragOut::Native;
        self.chrome_state.pressed = None;
        if self.chrome_state.hover.take().is_some() {
            host.set_tooltip(None);
        }
        host.request_redraw();
        true
    }

    /// Whether (`x`, `y`) is out of the strip for a tab drag: outside the
    /// window, or more than one strip height above or below the strip.
    fn out_of_strip(&self, x: f64, y: f64) -> bool {
        let strip = self.strip_layout();
        let h = f64::from(strip.height());
        if h <= 0.0 {
            return false;
        }
        let surface = self.renderer.geometry().surface;
        let (w, sh) = (f64::from(surface.width), f64::from(surface.height));
        if x < 0.0 || y < 0.0 || x >= w || y >= sh {
            return true;
        }
        let top = f64::from(strip.strip[1]);
        y < top - h || y > top + 2.0 * h
    }

    /// The tab selected, so that what moves it moves this one.
    fn select_dragged(&mut self, host: &mut dyn Host, tab: TabId) {
        if self.active_tab() != tab {
            self.select_tab_id(host, tab);
        }
    }

    // ------------------------------------------------------- the mark

    /// Shows the mark at `x` in the strip, or none; a redraw when it
    /// moves.
    fn set_drop_mark(&mut self, host: &mut dyn Host, x: Option<u32>) {
        if self.mouse.drop_mark != x {
            self.mouse.drop_mark = x;
            host.request_redraw();
        }
    }

    /// Where a drop at (`x`, `y`) on the strip goes: the place among this
    /// window's tabs and the x of the mark (the edge it goes before, or
    /// the end of the last tab). The dragged tab of this window is not
    /// counted, and plugin pages are not places. `None` off the strip.
    fn drop_place(&self, x: f64, y: f64) -> Option<(usize, u32)> {
        let strip = self.strip_layout();
        let [sx, sy, sw, sh] = strip.strip.map(f64::from);
        if strip.height() == 0 || x < sx || y < sy || x >= sx + sw || y >= sy + sh {
            return None;
        }
        let skip = self.drag_source_tab();
        let dragged_at = skip.and_then(|t| self.model.index_of(t));
        // The place a tab at `i` now has once the dragged one is out.
        let place = |i: usize| match dragged_at {
            Some(d) if d < i => i - 1,
            _ => i,
        };
        let shown: Vec<(usize, [u32; 4])> = strip
            .tabs
            .iter()
            .filter(|(id, _, _)| Some(*id) != skip)
            .filter_map(|(id, r, _)| self.model.index_of(*id).map(|i| (i, *r)))
            .collect();
        for (i, r) in &shown {
            if x < f64::from(r[0]) + f64::from(r[2]) / 2.0 {
                return Some((place(*i), r[0]));
            }
        }
        Some(match shown.last() {
            Some((i, r)) => (place(*i) + 1, r[0] + r[2]),
            // Only the dragged tab itself: it stays first.
            None => (0, strip.tabs.first().map_or(0, |(_, r, _)| r[0])),
        })
    }

    /// The x after this window's last shown tab (plugin pages aside).
    fn end_edge(&self) -> Option<u32> {
        self.strip_layout()
            .tabs
            .iter()
            .filter(|(id, _, _)| self.model.index_of(*id).is_some())
            .map(|(_, r, _)| r[0] + r[2])
            .next_back()
    }
}
