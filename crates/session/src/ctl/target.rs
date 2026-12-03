//! Pane targets (session-control 9.2): positions resolved against the
//! layout a control attachment opened with, by one walk of each tab's
//! split tree that `ls --panes` uses too, so both name the same positions.
//! A position can name another pane when the layout changed a moment
//! before; a script that must be exact uses `%ID`.
//!
//! Session targets: `NAME` (the exact name, else the one name that starts
//! with it), `=NAME` (that name only) and `$ID` (the session's id), on
//! every `-t` that names a session and as the session part of a pane
//! target. [`SessionSel`] and [`resolve_session`] live in the launcher's
//! crate, because the window's attach resolves with them too; every
//! command here resolves through them (`resolve_target` reads the text
//! form).

use crabitty_core::launch::control::{PaneSel, TabSel, Target};
#[allow(unused_imports)] // for the commands that resolve a selector
pub(crate) use crabitty_core::launch::{SessionSel, resolve_session};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::{LayoutDoc, Node};
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::text::sanitize;

use super::control::CtlError;

/// Whether `t` names a tab or a pane by its id alone (`@ID`, `@ID.PANE`,
/// `%ID`), without a session: such an id is the service's own, so it names
/// its tab or pane in whichever session has it.
pub(crate) fn is_bare_id(t: &Target) -> bool {
    t.session.is_none()
        && matches!(
            (t.tab, t.pane),
            (Some(TabSel::Id(_)), _) | (None, Some(PaneSel::Id(_)))
        )
}

/// The session that holds the tab or pane a bare id names
/// ([`is_bare_id`]), among `sessions`: the sessions the service listed for
/// this connection, so only ones the caller could have named. `None` when
/// `t` is not a bare id; "not found" when no session has it. Every command
/// that takes a target resolves a bare id here.
pub(crate) fn session_of_id(
    sessions: &[TreeSession],
    t: &Target,
) -> Option<Result<SessionId, CtlError>> {
    if !is_bare_id(t) {
        return None;
    }
    let has_tab = |s: &TreeSession, id: u64| s.tabs.iter().any(|x| x.tab.0 == id);
    let has_pane = |s: &TreeSession, id: u64| {
        s.tabs
            .iter()
            .flat_map(|x| x.panes.iter())
            .chain(s.parked.iter())
            .any(|p| p.pane.0 == id)
    };
    let (found, what) = match (t.tab, t.pane) {
        (Some(TabSel::Id(id)), _) => (
            sessions.iter().find(|s| has_tab(s, id)),
            format!("no tab @{id}"),
        ),
        (_, Some(PaneSel::Id(id))) => (
            sessions.iter().find(|s| has_pane(s, id)),
            format!("no pane %{id}"),
        ),
        _ => return None,
    };
    Some(
        found
            .map(|s| s.info.id)
            .ok_or_else(|| CtlError::NotFound(format!("{what} in any session"))),
    )
}

/// Where a pane sits in a session's layout: its tab's position and id,
/// its own position in the tab, and its id. Positions count from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanePos {
    /// The tab's position in the order of the tabs.
    pub tab: u32,
    /// The tab's id.
    pub tab_id: u64,
    /// The pane's position in the order a walk of the tab's split tree
    /// meets the panes, first child first.
    pub pane: u32,
    /// The pane's id.
    pub id: PaneId,
}

/// Every pane of the session's tabs, in tab order and, within a tab, in
/// the order of the walk. The one walk `ls --panes` and every target use,
/// so both name the same positions.
pub(crate) fn walk(layout: &LayoutDoc) -> Vec<PanePos> {
    fn leaves(n: &Node, out: &mut Vec<PaneId>) {
        match n {
            Node::Leaf(p) => out.push(*p),
            Node::Split { first, second, .. } => {
                leaves(first, out);
                leaves(second, out);
            }
        }
    }
    number(layout.tabs.iter().map(|tab| {
        let mut panes = Vec::new();
        leaves(&tab.root, &mut panes);
        (tab.id.0, panes)
    }))
}

/// The positions of the panes of `tabs`, given in the order of the tabs
/// as their ids and their panes in the order of the walk: what [`walk`]
/// numbers, for a list of the tabs that is not a layout (the tree of
/// `ls --panes`, whose panes come in the same order).
pub(crate) fn number(tabs: impl IntoIterator<Item = (u64, Vec<PaneId>)>) -> Vec<PanePos> {
    let mut out = Vec::new();
    for (ti, (tab_id, panes)) in tabs.into_iter().enumerate() {
        for (pi, p) in panes.into_iter().enumerate() {
            out.push(PanePos {
                tab: u32::try_from(ti + 1).unwrap_or(u32::MAX),
                tab_id,
                pane: u32::try_from(pi + 1).unwrap_or(u32::MAX),
                id: p,
            });
        }
    }
    out
}

/// The pane `target` names in `layout`. `inside`: the pane this process
/// runs in, which a target without tab and pane names when the session is
/// the default one.
pub(crate) fn resolve_pane(
    layout: &LayoutDoc,
    target: Option<&Target>,
    inside: Option<PaneId>,
) -> Result<PaneId, CtlError> {
    let name = sanitize(&layout.name, 69);
    let gone = |what: String| CtlError::NotFound(format!("no {what} in session {name}"));
    let all = walk(layout);
    let (tab, pane) = match target {
        Some(t) => (t.tab, t.pane),
        None => (None, None),
    };
    if tab.is_none()
        && pane.is_none()
        && let Some(p) = inside.filter(|_| target.is_none_or(|t| t.session.is_none()))
    {
        return if layout.panes.iter().any(|f| f.pane == p) {
            Ok(p)
        } else {
            Err(gone(format!("pane %{}", p.0)))
        };
    }
    let tab_doc = match tab {
        None => {
            if let (None, Some(PaneSel::Id(id))) = (tab, pane) {
                // A pane id alone may name any pane of the session, a
                // parked one too.
                return if layout.panes.iter().any(|f| f.pane.0 == id) {
                    Ok(PaneId(id))
                } else {
                    Err(gone(format!("pane %{id}")))
                };
            }
            layout
                .tabs
                .iter()
                .find(|t| t.id == layout.active_tab)
                .ok_or_else(|| gone("active tab".into()))?
        }
        Some(TabSel::Position(n)) => layout
            .tabs
            .get(usize::try_from(n).unwrap_or(usize::MAX).saturating_sub(1))
            .ok_or_else(|| gone(format!("tab {n}")))?,
        Some(TabSel::Id(id)) => layout
            .tabs
            .iter()
            .find(|t| t.id.0 == id)
            .ok_or_else(|| gone(format!("tab @{id}")))?,
    };
    let in_tab: Vec<&PanePos> = all.iter().filter(|p| p.tab_id == tab_doc.id.0).collect();
    match pane {
        None => Ok(tab_doc.focused),
        Some(PaneSel::Position(n)) => in_tab
            .iter()
            .find(|p| p.pane == n)
            .map(|p| p.id)
            .ok_or_else(|| gone(format!("pane {n} in that tab"))),
        Some(PaneSel::Id(id)) => in_tab
            .iter()
            .find(|p| p.id.0 == id)
            .map(|p| p.id)
            .ok_or_else(|| gone(format!("pane %{id} in that tab"))),
    }
}
