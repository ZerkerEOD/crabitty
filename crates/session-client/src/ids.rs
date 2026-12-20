//! Wire ids to this process's ids (spec 3.4): a client allocates fresh
//! `core::layout` ids for wire ids it has not seen, and maps intents,
//! presence and pane references both ways.

use std::collections::BTreeMap;

use crabitty_core::layout::{PaneId, TabId};
use crabitty_core::session_layout::WireIds;
use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::{Intent, TaskSelector};

/// The mapping of one attachment. Wire ids are daemon-scoped, so a new
/// daemon epoch starts a new map ([`IdMap::clear`]).
#[derive(Debug, Default)]
pub struct IdMap {
    panes: BTreeMap<u64, PaneId>,
    panes_back: BTreeMap<PaneId, u64>,
    tabs: BTreeMap<u64, TabId>,
    tabs_back: BTreeMap<TabId, u64>,
}

impl IdMap {
    /// This process's id of a wire pane already seen.
    #[must_use]
    pub fn known_pane(&self, w: wire::PaneId) -> Option<PaneId> {
        self.panes.get(&w.0).copied()
    }

    /// This process's id of a wire tab already seen.
    #[must_use]
    pub fn known_tab(&self, w: wire::TabId) -> Option<TabId> {
        self.tabs.get(&w.0).copied()
    }

    /// The wire id of a pane of this process, if it belongs to the session.
    #[must_use]
    pub fn wire_pane_of(&self, p: PaneId) -> Option<wire::PaneId> {
        self.panes_back.get(&p).map(|w| wire::PaneId(*w))
    }

    /// The wire id of a tab of this process, if it belongs to the session.
    #[must_use]
    pub fn wire_tab_of(&self, t: TabId) -> Option<wire::TabId> {
        self.tabs_back.get(&t).map(|w| wire::TabId(*w))
    }

    /// Forgets every id (a new daemon epoch).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// An intent carrying this process's ids (in the wire types, as
    /// `SessionLink::send_intent` takes them) with wire ids instead.
    /// `None` when it names a pane or tab this session does not have.
    #[must_use]
    pub fn intent_to_wire(&self, i: &Intent) -> Option<Intent> {
        let p = |x: &mut wire::PaneId| -> Option<()> {
            *x = self.wire_pane_of(PaneId(x.0))?;
            Some(())
        };
        let t = |x: &mut wire::TabId| -> Option<()> {
            *x = self.wire_tab_of(TabId(x.0))?;
            Some(())
        };
        let mut i = i.clone();
        match &mut i {
            Intent::CloseTab { tab, .. }
            | Intent::GotoTab { tab }
            | Intent::MoveTab { tab, .. }
            | Intent::RenameTab { tab, .. }
            | Intent::DuplicateTab { tab }
            | Intent::DragDivider { tab, .. }
            | Intent::Equalize { tab }
            | Intent::ToggleZoom { tab } => t(tab)?,
            Intent::Split { pane, .. }
            | Intent::ClosePane { pane, .. }
            | Intent::FocusPane { pane }
            | Intent::Park { pane, .. }
            | Intent::DismissParked { pane }
            | Intent::UndoPark { pane }
            | Intent::Job { pane, .. }
            | Intent::RespawnPane { pane }
            | Intent::SetMonitor { pane, .. }
            | Intent::PaneToTab { pane }
            | Intent::SwapPane { pane, .. } => p(pane)?,
            Intent::JoinPane {
                pane, tab, beside, ..
            } => {
                p(pane)?;
                t(tab)?;
                if let Some(b) = beside {
                    p(b)?;
                }
            }
            Intent::RestoreParked { selector, .. } => {
                if let TaskSelector::Pane(pane) = selector {
                    p(pane)?;
                }
            }
            Intent::NewTab(_)
            | Intent::FocusDirection { .. }
            | Intent::CyclePane { .. }
            | Intent::ResizePane { .. }
            | Intent::ToggleTraySeen
            | Intent::RenameSession { .. }
            | Intent::SetSizePolicy { .. } => {}
        }
        Some(i)
    }
}

impl WireIds for IdMap {
    fn pane(&mut self, w: u64) -> PaneId {
        if let Some(p) = self.panes.get(&w) {
            return *p;
        }
        let p = PaneId::next();
        self.panes.insert(w, p);
        self.panes_back.insert(p, w);
        p
    }

    fn tab(&mut self, w: u64) -> TabId {
        if let Some(t) = self.tabs.get(&w) {
            return *t;
        }
        let t = TabId::next();
        self.tabs.insert(w, t);
        self.tabs_back.insert(t, w);
        t
    }

    fn wire_pane(&self, p: PaneId) -> u64 {
        // Only called for ids this map produced (`SessionLayout::to_doc`);
        // an unknown one maps to 0, which no daemon assigns.
        self.panes_back.get(&p).copied().unwrap_or(0)
    }

    fn wire_tab(&self, t: TabId) -> u64 {
        self.tabs_back.get(&t).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::intent::{Launch, RestoreHow};

    #[test]
    fn fresh_ids_are_stable_and_map_back() {
        let mut m = IdMap::default();
        let a = m.pane(7);
        assert_eq!(m.pane(7), a);
        assert_ne!(m.pane(8), a);
        assert_eq!(m.wire_pane(a), 7);
        let t = m.tab(3);
        assert_eq!(m.wire_tab(t), 3);
        assert_eq!(m.known_pane(wire::PaneId(7)), Some(a));
        assert_eq!(m.known_pane(wire::PaneId(9)), None);
    }

    #[test]
    fn intents_are_mapped_and_foreign_ids_refused() {
        let mut m = IdMap::default();
        let a = m.pane(70);
        let t = m.tab(30);
        let i = Intent::Split {
            pane: wire::PaneId(a.0),
            axis: crabitty_session_proto::intent::Axis::Vertical,
            launch: Launch::default(),
        };
        let Some(Intent::Split { pane, .. }) = m.intent_to_wire(&i) else {
            panic!("mapped");
        };
        assert_eq!(pane, wire::PaneId(70));
        let i = Intent::ToggleZoom {
            tab: wire::TabId(t.0),
        };
        assert_eq!(
            m.intent_to_wire(&i),
            Some(Intent::ToggleZoom {
                tab: wire::TabId(30)
            })
        );
        let i = Intent::RestoreParked {
            selector: TaskSelector::Pane(wire::PaneId(u64::MAX)),
            how: RestoreHow::Tab,
        };
        assert_eq!(m.intent_to_wire(&i), None);
        assert_eq!(
            m.intent_to_wire(&Intent::ToggleTraySeen),
            Some(Intent::ToggleTraySeen)
        );
    }
}
