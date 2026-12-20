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
//! [`tab_drag_left`]: TerminalWindow::tab_drag_left

use super::TerminalWindow;
use crate::Host;
use crate::layout::WindowId;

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

impl TerminalWindow {
    /// A tab drag of this process is over this window at (`x`, `y`), in
    /// the units of pointer events. Shows where a drop would put the tab
    /// and returns whether a drop here would be taken.
    // r9c: D fills this
    pub fn tab_drag_over(&mut self, host: &mut dyn Host, x: f64, y: f64) -> bool {
        let _ = (host, x, y);
        false
    }

    /// The tab drag left this window (or ended): the mark goes.
    // r9c: D fills this
    pub fn tab_drag_left(&mut self, host: &mut dyn Host) {
        let _ = host;
    }

    /// Where a drop at (`x`, `y`) puts the tab among this window's tabs:
    /// `Some(i)` on the strip (before the tab that is `i`th now), `None`
    /// anywhere else (after the last tab).
    // r9c: D fills this
    #[must_use]
    pub fn tab_drop_index(&self, x: f64, y: f64) -> Option<usize> {
        let _ = (x, y);
        None
    }

    /// The tab drag that began in this window ended. Onto this window:
    /// the tab goes to `index` (on the strip) or stays. Onto another
    /// window: as `move_tab_to_window` with that window, then the tab goes
    /// to `index` there. Outside: as `move_tab_to_new_window`, unless it
    /// is the window's only tab. Cancelled: nothing changes.
    // r9c: D fills this
    pub fn tab_drag_ended(&mut self, host: &mut dyn Host, end: TabDragEnd) {
        if let TabDragEnd::Onto { window, index } = end
            && window != self.id
        {
            self.drop_tab_on_window(host, window, index);
        }
    }
}
