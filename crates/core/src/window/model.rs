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
//!   cell size), the session layout in cells. `ResizePane`, `DragDivider`
//!   and `RestoreParked { how: Split }` (beside the focused pane, along
//!   its longer side in pixels, cells of aspect (1, 1)) are applied in the
//!   window's pixels with [`Model::apply_in`]. `Split` and
//!   `FocusDirection` are decided by the window on a copy of the tree in
//!   pixels and then sent in a form that does not depend on it
//!   (`FocusPane` for the found pane; `Split` against an unbounded area,
//!   which always yields the probed tree).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::{Intent, Launch};

use super::PaneState;
use crate::jobs::TypingFacts;
use crate::layout::{Direction, LayoutParams, PaneId, Rect, SplitTree, TabId};
use crate::session_layout::{
    Effect, IntentCtx, IntentError, LayoutRules, LayoutTab, MoveCtx, MovedPane, MovedSession,
    MovedTab, SessionLayout, TrayCard,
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

/// The wire form of a direction.
pub(super) fn wdir(d: Direction) -> crabitty_session_proto::intent::Dir {
    use crabitty_session_proto::intent::Dir;
    match d {
        Direction::Left => Dir::Left,
        Direction::Right => Dir::Right,
        Direction::Up => Dir::Up,
        Direction::Down => Dir::Down,
    }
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
    /// another window); `None` when the tree is beyond the layout's limits
    /// (the caller keeps its focused pane instead).
    pub(super) fn from_tab(tab: TabId, name: Option<String>, tree: &SplitTree) -> Option<Self> {
        if tree.pane_count() > LayoutRules::default().max_panes {
            return None;
        }
        let layout = SessionLayout::from_tab(tab, name, tree.clone());
        layout.check().ok()?;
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

    /// The rules of the window's configuration (`tabs.new_tab_position`).
    /// The window lays out in pixels, so its cells' aspect is (1, 1).
    pub(super) fn set_rules(&mut self, new_tab_after_current: bool) {
        self.layout.set_rules(LayoutRules {
            new_tab_after_current,
            cell_aspect: (1, 1),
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
        self.apply_with(i, panes, now, None)
    }

    /// [`apply`](Self::apply) with the geometry the window lays out in
    /// (`bounds` and `params` in pixels): `ResizePane` moves a divider by
    /// one cell of the window's font, `DragDivider` takes a pixel position.
    pub(super) fn apply_in(
        &mut self,
        i: &Intent,
        panes: &HashMap<PaneId, PaneState>,
        now: Instant,
        bounds: Rect,
        params: &LayoutParams,
    ) -> Result<Vec<Effect>, IntentError> {
        self.apply_with(i, panes, now, Some((bounds, params)))
    }

    fn apply_with(
        &mut self,
        i: &Intent,
        panes: &HashMap<PaneId, PaneState>,
        now: Instant,
        geometry: Option<(Rect, &LayoutParams)>,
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
        let fx = match geometry {
            Some((bounds, params)) => self.layout.apply_in(i, &ctx, bounds, params)?,
            None => self.layout.apply(i, &ctx)?,
        };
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

    /// Replaces the layout with an earlier copy of itself (an intent whose
    /// pane did not start, a tab handed back by the shell).
    pub(super) fn restore(&mut self, saved: Model) {
        *self = saved;
    }

    /// A session window's layout: the daemon's document replaces the
    /// model whole (`docs/specs/remote-sessions.md` 5.6, 10.1). The
    /// window's own activity grace of tabs that still exist is kept; the
    /// layout's rules are the window's (they only matter for the local
    /// navigation of an independent view).
    pub(super) fn replace_layout(&mut self, mut layout: SessionLayout) {
        layout.set_rules(self.layout.rules());
        let live: Vec<TabId> = layout.tabs().iter().map(LayoutTab::id).collect();
        self.hidden_since.retain(|t, _| live.contains(t));
        self.layout = layout;
    }

    // ------------------------------------------------------------ moving

    /// What a move between this layout and another one needs to know: the
    /// window lays out in pixels, so the session size never refuses.
    fn move_ctx(&self, now: Instant) -> MoveCtx {
        MoveCtx {
            cols: UNBOUNDED,
            rows: UNBOUNDED,
            now_ms: self.ms(now),
        }
    }

    /// Takes tab `tab` out with its records, for another window (no pane
    /// ends). The last tab of a window that has parked panes is refused:
    /// the whole window goes with [`take_all`](Self::take_all). On an
    /// error nothing changed.
    pub(super) fn take_tab(&mut self, tab: TabId, now: Instant) -> Result<MovedTab, IntentError> {
        let cx = self.move_ctx(now);
        let (moved, _) = self.layout.take_tab(tab, cx)?;
        self.hidden_since.remove(&tab);
        Ok(moved)
    }

    /// Takes the shown pane `pane` out with its record, for another window
    /// (its program runs on; its neighbours take its room). On an error
    /// nothing changed.
    pub(super) fn take_pane(
        &mut self,
        pane: PaneId,
        now: Instant,
    ) -> Result<MovedPane, IntentError> {
        let cx = self.move_ctx(now);
        let (moved, _) = self.layout.take_pane(pane, cx)?;
        let live: Vec<TabId> = self.layout.tabs().iter().map(LayoutTab::id).collect();
        self.hidden_since.retain(|t, _| live.contains(t));
        Ok(moved)
    }

    /// Takes every tab and parked pane: the window's whole content goes to
    /// another window. The layout is left ended: the caller replaces it
    /// before anything reads it again.
    pub(super) fn take_all(&mut self) -> MovedSession {
        self.hidden_since.clear();
        self.layout.take_all()
    }

    /// Puts tabs and parked panes taken from another window after this
    /// one's tabs, all or nothing; with `select` the first of them becomes
    /// the active tab. On an error nothing changed.
    pub(super) fn put_session(
        &mut self,
        moved: MovedSession,
        select: bool,
        now: Instant,
    ) -> Result<(), IntentError> {
        let cx = self.move_ctx(now);
        self.layout.put_session(moved, select, cx).map(|_| ())
    }

    /// Clears one parked task's unseen marker (a desktop notification about
    /// it was clicked; background-tasks 4.3).
    pub(super) fn mark_card_seen(&mut self, pane: PaneId) -> bool {
        self.layout.mark_card_seen(pane)
    }

    /// Replaces tab `tab`'s tree. A test helper only: the window moves
    /// dividers with `ResizePane` and `DragDivider` in its own geometry
    /// ([`apply_in`](Self::apply_in)), which keeps the Ctrl+Z undo slot;
    /// this goes through a layout document, which does not.
    #[cfg(test)]
    pub(super) fn set_tree(&mut self, tab: TabId, tree: &SplitTree) -> bool {
        use crate::session_layout::IdentityIds;
        let facts = |p: PaneId| crabitty_session_proto::layout::PaneFacts {
            pane: wp(p),
            instance: wire::Instance(0),
            profile: None,
            program: String::new(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        };
        let mut doc = self.layout.to_doc(&IdentityIds, &facts);
        doc.name = "local".into();
        doc.cols = 80;
        doc.rows = 80;
        let one = SessionLayout::from_tab(tab, None, tree.clone()).to_doc(&IdentityIds, &facts);
        let Some(t) = doc.tabs.iter_mut().find(|t| t.id == wt(tab)) else {
            return false;
        };
        let new = &one.tabs[0];
        t.root = new.root.clone();
        t.focused = new.focused;
        t.zoomed = new.zoomed;
        t.history.clone_from(&new.history);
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

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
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
                    axis: crabitty_session_proto::intent::Axis::Horizontal,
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
