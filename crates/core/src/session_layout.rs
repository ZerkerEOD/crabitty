//! The layout model of a window, shared by local windows, the session
//! daemon and session clients (`docs/specs/remote-sessions.md` 5.1, 5.3,
//! 5.6, 5.7; WP-LAYOUT).
//!
//! [`SessionLayout`] holds what daily-driver spec 3 and background-tasks
//! spec 3 to 6 decide: the tabs and their split trees, the active tab, the
//! tray of parked panes and the tab markers, and the pure parts of parking,
//! restoring, closing and splitting. `TerminalWindow` uses it for local
//! windows (WP-GUIA); the daemon applies intents to it and broadcasts its
//! document; a client rebuilds it from each received document.
//!
//! WP-0 skeleton: the types and signatures are fixed (spec 26.2). The
//! [`WireIds`] trait and [`IdentityIds`] are complete; everything else
//! answers "not implemented" until WP-LAYOUT fills it.

use hermitty_session_proto::intent::{Intent, Launch};
use hermitty_session_proto::layout::{LayoutDoc, PaneFacts};

use crate::layout::{Axis, PaneId, TabId};

/// A rectangle in session cells (spec 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellRect {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
}

/// What to start for a new pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnSpec {
    /// Profile, directory and argv asked for.
    pub launch: Launch,
    /// Inherit the working directory of this pane when `launch.cwd` is
    /// `None`.
    pub inherit_cwd_from: Option<PaneId>,
    /// Grid size in cells (columns, rows).
    pub size: (u16, u16),
}

/// Where a spawned pane goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// A new tab at this position.
    NewTab {
        /// 0-based position.
        index: usize,
    },
    /// A split of a pane.
    Split {
        /// The pane split.
        of: PaneId,
        /// Axis.
        axis: Axis,
    },
    /// In place of a pane (restore, respawn after park).
    Replace {
        /// The pane replaced.
        of: PaneId,
    },
}

/// A side effect the owner of the layout carries out after
/// [`SessionLayout::apply`] (spawning and ending processes, resizing
/// PTYs, typing job commands). The layout itself is already updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Start a pane.
    Spawn {
        /// Its id (already in the layout).
        pane: PaneId,
        /// What to run.
        spec: SpawnSpec,
        /// Where it went.
        place: Place,
    },
    /// End a pane's process and drop the pane.
    End {
        /// Pane.
        pane: PaneId,
    },
    /// The pane's grid size changed.
    Resize {
        /// Pane.
        pane: PaneId,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// The focused pane changed (focus reports, spec 5.5).
    FocusChanged {
        /// Previously focused.
        from: Option<PaneId>,
        /// Now focused.
        to: PaneId,
    },
    /// Type these bytes into the pane (`fg %N\r`, background-tasks 7).
    TypeJob {
        /// Pane.
        pane: PaneId,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// Respawn the pane's program in place.
    Respawn {
        /// Pane.
        pane: PaneId,
    },
}

/// What [`SessionLayout::apply`] needs to know about the panes.
pub struct IntentCtx<'a> {
    /// Session size in cells.
    pub cols: u16,
    /// Session size in cells.
    pub rows: u16,
    /// Wall clock in milliseconds since the Unix epoch (tray times).
    pub now_ms: u64,
    /// `program_running` of a pane (daily-driver 3.5).
    pub program_running: &'a dyn Fn(PaneId) -> Option<bool>,
    /// What the jobs rule needs to know before typing (background-tasks 7).
    pub jobs: &'a dyn Fn(PaneId) -> Option<crate::jobs::TypingFacts>,
}

/// Why an intent was not applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntentError {
    /// An id no longer exists.
    Stale,
    /// A running program needs confirmation (this text).
    NeedsConfirm(String),
    /// Refused (a limit, a rule; this text is shown).
    Refused(String),
}

/// Why a layout document could not become a [`SessionLayout`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The document failed validation.
    Invalid(hermitty_session_proto::ProtoError),
    /// Not implemented by this build (WP-0 skeleton).
    Unimplemented,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(e) => e.fmt(f),
            Self::Unimplemented => f.write_str("session layouts are not implemented yet"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Maps wire ids (spec 3.4) to this process's `core::layout` ids and back.
/// A client allocates fresh ids for wire ids it has not seen; the daemon
/// uses [`IdentityIds`].
pub trait WireIds {
    /// This process's id for a wire pane id (allocated on first sight).
    fn pane(&mut self, w: u64) -> PaneId;
    /// This process's id for a wire tab id (allocated on first sight).
    fn tab(&mut self, w: u64) -> TabId;
    /// The wire id of a pane of this process.
    fn wire_pane(&self, p: PaneId) -> u64;
    /// The wire id of a tab of this process.
    fn wire_tab(&self, t: TabId) -> u64;
}

/// The daemon's mapping: a wire id is the core id (spec 3.4). Complete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdentityIds;

impl WireIds for IdentityIds {
    fn pane(&mut self, w: u64) -> PaneId {
        PaneId(w)
    }
    fn tab(&mut self, w: u64) -> TabId {
        TabId(w)
    }
    fn wire_pane(&self, p: PaneId) -> u64 {
        p.0
    }
    fn wire_tab(&self, t: TabId) -> u64 {
        t.0
    }
}

/// Tabs, active tab, tray and markers of one window or session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionLayout {
    _skeleton: (),
}

impl SessionLayout {
    /// Applies an intent (ids are this process's ids; spec 5.6) and returns
    /// the effects to carry out.
    ///
    /// WP-0 skeleton: refuses every intent (WP-LAYOUT).
    pub fn apply(&mut self, i: &Intent, ctx: &IntentCtx<'_>) -> Result<Vec<Effect>, IntentError> {
        let _ = (i, ctx);
        Err(IntentError::Refused(
            "session layouts are not implemented yet".into(),
        ))
    }

    /// Every visible pane's rectangle for a session of `cols × rows` cells
    /// (`SplitTree::layout` with one-cell dividers, spec 5.3).
    ///
    /// WP-0 skeleton: empty (WP-LAYOUT).
    #[must_use]
    pub fn cell_layout(&self, cols: u16, rows: u16) -> Vec<(PaneId, CellRect)> {
        let _ = (cols, rows);
        Vec::new()
    }

    /// The document of this layout (`rev`, `daemon_now_ms`, session id,
    /// name, size and policy are filled in by the caller).
    ///
    /// WP-0 skeleton: an empty document (WP-LAYOUT).
    #[must_use]
    pub fn to_doc(&self, ids: &dyn WireIds, meta: &dyn Fn(PaneId) -> PaneFacts) -> LayoutDoc {
        let _ = (ids, meta);
        LayoutDoc {
            rev: 0,
            daemon_now_ms: 0,
            session: hermitty_session_proto::ids::SessionId(0),
            name: String::new(),
            cols: 0,
            rows: 0,
            policy: Default::default(),
            tabs: Vec::new(),
            active_tab: hermitty_session_proto::ids::TabId(0),
            tray: Vec::new(),
            panes: Vec::new(),
        }
    }

    /// Rebuilds a layout from a received document, validating it first
    /// (`LayoutDoc::validate`, `SplitTree::check`); refused whole if
    /// invalid.
    ///
    /// WP-0 skeleton: validates, then answers
    /// [`LayoutError::Unimplemented`] (WP-LAYOUT).
    pub fn from_doc(doc: &LayoutDoc, ids: &mut dyn WireIds) -> Result<Self, LayoutError> {
        let _ = ids;
        doc.validate(&hermitty_session_proto::Limits::default())
            .map_err(LayoutError::Invalid)?;
        Err(LayoutError::Unimplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_ids_are_the_identity() {
        let mut ids = IdentityIds;
        assert_eq!(ids.pane(7), PaneId(7));
        assert_eq!(ids.tab(9), TabId(9));
        assert_eq!(ids.wire_pane(PaneId(7)), 7);
        assert_eq!(ids.wire_tab(TabId(9)), 9);
    }
}
