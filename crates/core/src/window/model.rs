//! The window's layout model (`docs/specs/remote-sessions.md` 5.1, 5.6;
//! WP-GUIA).
//!
//! A local window keeps its tabs, split trees (focus, focus history, zoom),
//! the active tab, the tab markers and the parked panes in a
//! [`SessionLayout`], the model the session daemon applies intents to, and
//! changes it with the same [`Intent`]s. [`Effect`]s come back as
//! instructions the window carries out on its panes (spawning, ending,
//! focus reports); the window never edits the model directly.
//!
//! This is the seam between "model" and "panes and rendering": everything
//! here is about the layout; engines, threads, selections, previews,
//! drawing and input stay in the rest of the window. A session window
//! (WP-GUIB) replaces [`Model::apply`] by sending the intent over its
//! `SessionLink` and replacing the layout with the daemon's document.
//!
//! What the window keeps beside the layout, because it is per view or not
//! expressible in session cells:
//! - the activity grace of hidden tabs as exact [`Instant`]s
//!   ([`Model::hidden_since`]); `SessionLayout` keeps its own in wall-clock
//!   milliseconds, which the window does not use, so a local window keeps
//!   exactly its Phase 3 rule;
//! - geometry: the window lays out in pixels (`splits.divider_width`, the
//!   cell size), the session layout in cells. Intents whose outcome depends
//!   on geometry (`Split` and `RestoreParked { how: Split }`'s minimum
//!   size, `FocusDirection`) are decided by the window on a copy of the
//!   tree in pixels and then sent in a form that does not depend on it
//!   (`FocusPane` for the found pane; `Split` against an unbounded area,
//!   which always yields the probed tree). `ResizePane` and `DragDivider`
//!   cannot be expressed that way; see the temporary shim below.
//!
//! # Temporary shim (until `SessionLayout` gains the API named in the
//! # WP-GUIA report)
//!
//! [`Model::set_tree`], [`Model::mark_card_seen`] and [`Model::from_tab`]
//! go through a layout document round trip (`to_doc` then `from_doc` with
//! the identity id mapping), the only public way to replace a tab's tree,
//! clear one card's unseen marker or start a layout from an existing tree.
//! What a round trip drops is restored or not used by local windows: the
//! rules are set again, the jobs tables are not used (they live in the
//! window's pane state), the Ctrl+Z undo slot is replaced by an equivalent
//! restore (see `ctrl_z` in `park.rs`), and the activity grace is the
//! window's own.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use hermitty_session_proto::ids as wire;
use hermitty_session_proto::intent::{Intent, Launch};
use hermitty_session_proto::layout::{
    ExitDoc, LayoutDoc, Node as DocNode, PaneFacts, Progress, TabDoc,
};

use super::PaneState;
use crate::jobs::{JobsToken, PaneJobs, TypingFacts};
use crate::layout::{Axis, Node, PaneId, SplitTree, TabId};
use crate::session_layout::{
    Effect, IdentityIds, IntentCtx, IntentError, LayoutRules, LayoutTab, SessionLayout, TrayCard,
};

/// Session size handed to the layout's intents: geometry is the window's
/// (decided in pixels before the intent is sent), so the layout's own
/// minimum-size checks in cells must never refuse what the window allowed.
const UNBOUNDED: u16 = u16::MAX;

/// The wire form of a pane id (local windows use the identity mapping).
pub(super) fn wp(p: PaneId) -> wire::PaneId {
    wire::PaneId(p.0)
}

/// The wire form of a tab id.
pub(super) fn wt(t: TabId) -> wire::TabId {
    wire::TabId(t.0)
}

/// A launch that names nothing: the window starts panes itself from its
/// own request (profile, directory, command), so the layout's spawn spec
/// is only a placeholder. Profiles are recorded with
/// [`SessionLayout::set_profile`] (sanitised) after the spawn.
pub(super) fn no_launch() -> Launch {
    Launch {
        profile: None,
        cwd: None,
        argv: None,
    }
}

/// The pane a `Spawn` effect started (the layout allocated its id).
pub(super) fn spawned(fx: &[Effect]) -> Option<PaneId> {
    fx.iter().find_map(|e| match e {
        Effect::Spawn { pane, .. } => Some(*pane),
        _ => None,
    })
}

/// The panes `End` effects name.
pub(super) fn ended(fx: &[Effect]) -> Vec<PaneId> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::End { pane } => Some(*pane),
            _ => None,
        })
        .collect()
}

/// A local window's layout model.
#[derive(Clone, Debug)]
pub(super) struct Model {
    layout: SessionLayout,
    /// When each hidden tab was hidden (activity grace, daily-driver 3.7).
    hidden_since: HashMap<TabId, Instant>,
    /// Origin of the millisecond clock handed to the layout (tray times).
    epoch: Instant,
}

impl Model {
    /// One tab holding `pane`.
    pub(super) fn new(pane: PaneId, tab: TabId) -> Self {
        Self {
            layout: SessionLayout::new(pane, tab),
            hidden_since: HashMap::new(),
            epoch: Instant::now(),
        }
    }

    /// One tab `tab` (named `name`) holding `tree` (a tab moved in from
    /// another window). Shim: see the module documentation.
    pub(super) fn from_tab(tab: TabId, name: Option<String>, tree: &SplitTree) -> Option<Self> {
        let mut panes = Vec::new();
        for p in tree.panes() {
            panes.push(facts_of(p));
        }
        let doc = LayoutDoc {
            rev: 0,
            daemon_now_ms: 0,
            session: wire::SessionId(0),
            name: DOC_NAME.into(),
            cols: DOC_SIZE,
            rows: DOC_SIZE,
            policy: Default::default(),
            tabs: vec![tab_doc(tab, name, tree, false, false, Progress::None)],
            active_tab: wt(tab),
            tray: Vec::new(),
            panes,
        };
        let layout = SessionLayout::from_doc(&doc, &mut IdentityIds).ok()?;
        Some(Self {
            layout,
            hidden_since: HashMap::new(),
            epoch: Instant::now(),
        })
    }

    // ------------------------------------------------------------ reading

    /// The layout itself (GUIB's session windows read the same type).
    pub(super) fn layout(&self) -> &SessionLayout {
        &self.layout
    }

    /// Tabs in strip order.
    pub(super) fn tabs(&self) -> &[LayoutTab] {
        self.layout.tabs()
    }

    /// Number of tabs.
    pub(super) fn len(&self) -> usize {
        self.layout.tabs().len()
    }

    /// The active tab's position.
    pub(super) fn active(&self) -> usize {
        self.layout.active_index()
    }

    /// The active tab.
    pub(super) fn active_tab(&self) -> &LayoutTab {
        &self.layout.tabs()[self.layout.active_index()]
    }

    /// A tab by id.
    pub(super) fn tab(&self, id: TabId) -> Option<&LayoutTab> {
        self.layout.tab(id)
    }

    /// A tab's position.
    pub(super) fn index_of(&self, id: TabId) -> Option<usize> {
        self.layout.tabs().iter().position(|t| t.id() == id)
    }

    /// The position of the tab holding `pane` (not for parked panes).
    pub(super) fn index_of_pane(&self, pane: PaneId) -> Option<usize> {
        self.layout
            .tabs()
            .iter()
            .position(|t| t.tree().contains(pane))
    }

    /// The active tab's focused pane.
    pub(super) fn focused(&self) -> PaneId {
        self.active_tab().tree().focused()
    }

    /// The parked tasks, oldest first.
    pub(super) fn tray(&self) -> &[TrayCard] {
        self.layout.tray()
    }

    /// Whether `pane` is parked.
    pub(super) fn is_parked(&self, pane: PaneId) -> bool {
        self.layout.tray_card(pane).is_some()
    }

    /// The window's monotonic clock in milliseconds, as the layout's tray
    /// times. Instants before the model was created count down from a
    /// large base, so the order of instants is kept.
    pub(super) fn ms(&self, now: Instant) -> u64 {
        const BASE: u64 = 1 << 40;
        match now.checked_duration_since(self.epoch) {
            Some(d) => BASE.saturating_add(millis(d)),
            None => BASE.saturating_sub(millis(self.epoch.duration_since(now))),
        }
    }

    /// When a hidden tab was hidden (`None`: shown, or hidden before the
    /// window knew; daily-driver 3.7).
    pub(super) fn hidden_since(&self, tab: TabId) -> Option<Instant> {
        self.hidden_since.get(&tab).copied()
    }

    /// Records a tab being hidden at `at` (`None`: shown).
    pub(super) fn set_hidden(&mut self, tab: TabId, at: Option<Instant>) {
        match at {
            Some(t) => {
                self.hidden_since.insert(tab, t);
            }
            None => {
                self.hidden_since.remove(&tab);
            }
        }
    }

    // ----------------------------------------------------------- changing

    /// The rules of the window's configuration (`tabs.new_tab_position`;
    /// the restore rule is decided by the window per call).
    pub(super) fn set_rules(&mut self, new_tab_after_current: bool, restore_close_idle: bool) {
        self.layout.set_rules(LayoutRules {
            new_tab_after_current,
            restore_close_idle,
            ..LayoutRules::default()
        });
    }

    /// Applies an intent with the window's pane facts. On an error nothing
    /// changed.
    pub(super) fn apply(
        &mut self,
        i: &Intent,
        panes: &HashMap<PaneId, PaneState>,
        now: Instant,
    ) -> Result<Vec<Effect>, IntentError> {
        let running = |p: PaneId| {
            panes
                .get(&p)
                .filter(|s| s.exited.is_none())
                .and_then(|s| s.pane.program_running())
        };
        let jobs = |p: PaneId| {
            panes.get(&p).map(|s| TypingFacts {
                cursor: (0, 0),
                alternate_screen: false,
                exited: s.exited.is_some(),
            })
        };
        let ctx = IntentCtx {
            cols: UNBOUNDED,
            rows: UNBOUNDED,
            now_ms: self.ms(now),
            program_running: &running,
            jobs: &jobs,
        };
        let fx = self.layout.apply(i, &ctx)?;
        let live: Vec<TabId> = self.layout.tabs().iter().map(LayoutTab::id).collect();
        self.hidden_since.retain(|t, _| live.contains(t));
        Ok(fx)
    }

    /// Records the profile a pane was started with (sanitised by the
    /// layout).
    pub(super) fn set_profile(&mut self, pane: PaneId, profile: Option<String>) {
        self.layout.set_profile(pane, profile);
    }

    /// A pane rang the bell: its card's or its hidden tab's marker.
    pub(super) fn note_bell(&mut self, pane: PaneId) -> bool {
        self.layout.note_bell(pane)
    }

    /// A pane printed: its card's marker, or its hidden tab's (the window
    /// checked the activity grace itself).
    pub(super) fn note_activity(&mut self, pane: PaneId) -> bool {
        self.layout.note_activity(pane, u64::MAX)
    }

    /// A parked task's state (and the start of its running command).
    pub(super) fn set_task_state(
        &mut self,
        pane: PaneId,
        state: crate::park::TaskState,
        started: Option<Instant>,
    ) -> bool {
        let started = started.map(|s| self.ms(s));
        self.layout.set_task_state(
            pane,
            crate::session_layout::task_state_to_doc(state),
            started,
        )
    }

    /// A parked task's card title.
    pub(super) fn set_task_title(&mut self, pane: PaneId, title: &str) -> bool {
        self.layout.set_task_title(pane, title)
    }

    /// Makes the layout's restore rule close `place` (an idle shell, as the
    /// window decided with facts the intent context does not carry:
    /// background-tasks 5). Shim: the layout decides idleness from its jobs
    /// table, which local windows do not keep there.
    pub(super) fn force_idle(&mut self, place: PaneId) {
        if let Some(j) = self.layout.jobs_mut(place) {
            *j = PaneJobs {
                token: JobsToken::from_text(&"0".repeat(32)),
                at_prompt: true,
                ..PaneJobs::default()
            };
        }
    }

    /// Forgets what [`force_idle`](Self::force_idle) set (when `place`
    /// stayed, parked).
    pub(super) fn clear_idle(&mut self, place: PaneId) {
        if let Some(j) = self.layout.jobs_mut(place) {
            *j = PaneJobs::default();
        }
    }

    /// Replaces the layout with an earlier copy of itself (an intent whose
    /// pane did not start, a tab handed back by the shell).
    pub(super) fn restore(&mut self, saved: Model) {
        *self = saved;
    }

    // -------------------------------------------------------------- shim

    /// Replaces tab `tab`'s tree (a divider resize or drag decided in
    /// pixels). Shim: see the module documentation. Returns whether it was
    /// replaced.
    pub(super) fn set_tree(&mut self, tab: TabId, tree: &SplitTree) -> bool {
        self.edit_doc(|doc| {
            let Some(t) = doc.tabs.iter_mut().find(|t| t.id == wt(tab)) else {
                return false;
            };
            *t = tab_doc(tab, t.name.clone(), tree, t.bell, t.activity, t.progress);
            true
        })
    }

    /// Clears one parked task's unseen marker (a desktop notification about
    /// it was clicked; background-tasks 4.3). Shim: see the module
    /// documentation.
    pub(super) fn mark_card_seen(&mut self, pane: PaneId) -> bool {
        self.edit_doc(|doc| {
            let Some(c) = doc.tray.iter_mut().find(|c| c.pane == wp(pane)) else {
                return false;
            };
            if !c.unseen {
                return false;
            }
            c.unseen = false;
            true
        })
    }

    /// Edits the layout through its document; `f` returns whether it
    /// changed anything. The rules are kept; a refused document changes
    /// nothing.
    fn edit_doc(&mut self, f: impl FnOnce(&mut LayoutDoc) -> bool) -> bool {
        let mut doc = self.layout.to_doc(&IdentityIds, &|p| facts_of(p));
        doc.name = DOC_NAME.into();
        doc.cols = DOC_SIZE;
        doc.rows = DOC_SIZE;
        if !f(&mut doc) {
            return false;
        }
        match SessionLayout::from_doc(&doc, &mut IdentityIds) {
            Ok(mut l) => {
                l.set_rules(self.layout.rules());
                self.layout = l;
                true
            }
            Err(_) => false,
        }
    }
}

/// Name and size of the documents of the shim (any valid values).
const DOC_NAME: &str = "local";
const DOC_SIZE: u16 = 80;

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Placeholder facts for a document of the shim (the layout keeps the
/// profile and monitors itself; nothing else is read back).
fn facts_of(p: PaneId) -> PaneFacts {
    PaneFacts {
        pane: wp(p),
        instance: wire::Instance(0),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None::<ExitDoc>,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    }
}

fn tab_doc(
    tab: TabId,
    name: Option<String>,
    tree: &SplitTree,
    bell: bool,
    activity: bool,
    progress: Progress,
) -> TabDoc {
    TabDoc {
        id: wt(tab),
        name,
        root: node_doc(tree.root()),
        focused: wp(tree.focused()),
        zoomed: tree.zoomed().map(wp),
        // Most recent last in documents (spec 5.1).
        history: tree.history().iter().rev().map(|p| wp(*p)).collect(),
        bell,
        activity,
        progress,
    }
}

fn node_doc(n: &Node) -> DocNode {
    match n {
        Node::Leaf(p) => DocNode::Leaf(wp(*p)),
        Node::Split {
            axis,
            ratio,
            first,
            second,
        } => DocNode::Split {
            axis: match axis {
                Axis::Horizontal => hermitty_session_proto::intent::Axis::Horizontal,
                Axis::Vertical => hermitty_session_proto::intent::Axis::Vertical,
            },
            ratio_bits: ratio.to_bits(),
            first: Box::new(node_doc(first)),
            second: Box::new(node_doc(second)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{LayoutParams, MIN_CELLS};

    const PX: LayoutParams = LayoutParams {
        divider: 1,
        cell: (9, 18),
        min_cells: MIN_CELLS,
    };

    fn split_model() -> (Model, TabId, PaneId, PaneId) {
        let a = PaneId::next();
        let tab = TabId::next();
        let mut m = Model::new(a, tab);
        let fx = m
            .apply(
                &Intent::Split {
                    pane: wp(a),
                    axis: hermitty_session_proto::intent::Axis::Horizontal,
                    launch: no_launch(),
                },
                &HashMap::new(),
                Instant::now(),
            )
            .unwrap();
        let b = spawned(&fx).unwrap();
        (m, tab, a, b)
    }

    #[test]
    fn set_tree_keeps_everything_else() {
        let (mut m, tab, a, b) = split_model();
        let mut tree = m.tab(tab).unwrap().tree().clone();
        let bounds = [0, 0, 800, 600];
        tree.drag_divider(&crate::layout::SplitPath(vec![]), 200, bounds, &PX)
            .unwrap();
        assert_ne!(&tree, m.tab(tab).unwrap().tree());
        let before = m.layout().clone();
        assert!(m.set_tree(tab, &tree));
        assert_eq!(m.tab(tab).unwrap().tree(), &tree);
        assert_eq!(m.layout().rules(), before.rules());
        assert_eq!(m.layout().pane_ids(), vec![a, b]);
        assert_eq!(m.layout().check(), Ok(()));
    }

    #[test]
    fn from_tab_keeps_the_tree() {
        let (m, tab, _, _) = split_model();
        let tree = m.tab(tab).unwrap().tree().clone();
        let n = Model::from_tab(tab, Some("named".into()), &tree).unwrap();
        assert_eq!(n.tabs().len(), 1);
        assert_eq!(n.tab(tab).unwrap().tree(), &tree);
        assert_eq!(n.tab(tab).unwrap().name(), Some("named"));
    }

    #[test]
    fn clock_keeps_order_before_the_epoch() {
        let early = Instant::now();
        let m = Model::new(PaneId::next(), TabId::next());
        let late = early + Duration::from_millis(5000);
        assert!(m.ms(early) <= m.ms(m.epoch));
        assert!(m.ms(late) > m.ms(early));
    }
}
