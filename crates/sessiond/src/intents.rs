//! Applying layout intents with `core::session_layout` and carrying out their effects (spec 5.6): spawns, ends, resizes, job typing, broadcasts.
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! Order for one intent from a client: refusals first (not attached,
//! read-only: `Forbidden`; over 50 per second: `Limited`; an independent
//! client's navigation, which stays local: `Forbidden`; a daemon-wide pane
//! limit: `Failed` with the reason), then `SessionLayout::apply`, then
//! `IntentResult { Applied { rev } }`, the new `LayoutUpdate` at that
//! revision, `PaneMeta` for new panes, and stream changes. The layout
//! refuses per-session limits itself (its rules carry them). A navigation
//! intent that leaves the layout as it was is answered `Applied` at the
//! current revision, and nothing is published.

use std::time::Instant;

use crabitty_core::jobs::TypingFacts;
use crabitty_core::layout::PaneId as CorePane;
use crabitty_core::session_layout::{Effect, IntentCtx, IntentError, LayoutRules, SessionLayout};
use crabitty_session_proto::ids::{IntentId, PaneId, SessionId};
use crabitty_session_proto::intent::{Intent, IntentOutcome, RestoreHow};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, ViewMode};
use crabitty_vt_core::Screen;

use crate::actor::{Actor, wire_pane};
use crate::clients::StreamCmd;
use crate::msg::{AccessAction, ConnId};

/// Navigation an independent client keeps to itself (spec 5.5): its tab
/// switches and focus moves never change the session.
#[must_use]
pub fn is_navigation(i: &Intent) -> bool {
    matches!(
        i,
        Intent::GotoTab { .. }
            | Intent::FocusPane { .. }
            | Intent::FocusDirection { .. }
            | Intent::CyclePane { .. }
    )
}

/// Whether a client must be an admin to send this intent: the session's
/// name and its size policy are managed like the session itself.
#[must_use]
pub fn needs_admin(i: &Intent) -> bool {
    matches!(
        i,
        Intent::RenameSession { .. } | Intent::SetSizePolicy { .. }
    )
}

/// Whether a read-write peer from another account may send this intent:
/// the layout of the session it shares (tabs, panes, focus, sizes, the
/// tray, jobs), and nothing about the session itself. An allow list:
/// every intent is named, and a new one does not compile until it is
/// placed. Place it under `false` unless there is a reason and a test
/// for the other.
#[must_use]
pub fn guest_intent_allowed(i: &Intent) -> bool {
    match i {
        Intent::NewTab(_)
        | Intent::Split { .. }
        | Intent::DuplicateTab { .. }
        | Intent::CloseTab { .. }
        | Intent::ClosePane { .. }
        | Intent::GotoTab { .. }
        | Intent::MoveTab { .. }
        | Intent::RenameTab { .. }
        | Intent::FocusPane { .. }
        | Intent::FocusDirection { .. }
        | Intent::CyclePane { .. }
        | Intent::ResizePane { .. }
        | Intent::DragDivider { .. }
        | Intent::Equalize { .. }
        | Intent::ToggleZoom { .. }
        | Intent::Park { .. }
        | Intent::RestoreParked { .. }
        | Intent::DismissParked { .. }
        | Intent::UndoPark { .. }
        | Intent::ToggleTraySeen
        | Intent::Job { .. }
        | Intent::RespawnPane { .. }
        | Intent::SetMonitor { .. }
        // Moving a pane inside the shared session (to a tab of its own,
        // into another tab, or swapped with a neighbour) changes its
        // layout as moving a tab or parking a pane does; no program ends.
        | Intent::PaneToTab { .. }
        | Intent::JoinPane { .. }
        | Intent::SwapPane { .. } => true,
        Intent::RenameSession { .. } | Intent::SetSizePolicy { .. } => false,
    }
}

/// The cell aspect the layout splits by (width, height): the session's
/// cell size in pixels, or (1, 2) when a component is not known (0).
#[must_use]
pub fn cell_aspect(cell_px: (u16, u16)) -> (u16, u16) {
    if cell_px.0 == 0 || cell_px.1 == 0 {
        (1, 2)
    } else {
        cell_px
    }
}

/// The most panes an intent can add (for the daemon-wide limit, spec 4.5;
/// checked before applying, so nothing is ever evicted). A park adds a
/// pane only when it parks the last pane of its tab; 1 is its bound.
#[must_use]
pub fn new_panes_upper_bound(i: &Intent, panes_in_tab: &dyn Fn(u64) -> usize) -> usize {
    match i {
        Intent::NewTab(_) | Intent::Split { .. } | Intent::Park { .. } => 1,
        Intent::DuplicateTab { tab } => panes_in_tab(tab.0),
        Intent::RestoreParked {
            how: RestoreHow::Replace | RestoreHow::Split | RestoreHow::Tab,
            ..
        } => 0,
        // A pane moved inside its session keeps its id: nothing is added.
        Intent::PaneToTab { .. } | Intent::JoinPane { .. } | Intent::SwapPane { .. } => 0,
        _ => 0,
    }
}

impl Actor {
    fn intent_result(&self, conn: ConnId, id: IntentId, outcome: IntentOutcome) {
        self.send(conn, ControlMsg::IntentResult { id, outcome });
    }

    /// An intent from a client (spec 5.6).
    pub(crate) fn intent(&mut self, conn: ConnId, id: IntentId, rev: u64, intent: &Intent) {
        let _ = rev; // Ids decide staleness; last writer wins (spec 5.6).
        let Some(cid) = self.attached_client(conn) else {
            self.error(
                conn,
                ErrorCode::Invalid,
                "intents need an attached session",
                ErrorAbout::Request,
            );
            return;
        };
        let now = Instant::now();
        let Some(slot) = self.clients.get_mut(&cid) else {
            return;
        };
        if !slot.read_write() {
            self.intent_result(conn, id, IntentOutcome::Forbidden);
            // Noted in the owner's log when the client is another account's.
            self.share_refusal(conn, crate::actor::INTENT_REFUSED);
            return;
        }
        // After the role: a guest's intents are the listed ones only, and
        // the session's name and size policy take an admin from anybody.
        let guest = slot.guest;
        if (guest && !guest_intent_allowed(intent))
            || (needs_admin(intent) && !self.may_manage(conn))
        {
            self.intent_result(conn, id, IntentOutcome::Forbidden);
            self.share_refusal(conn, crate::actor::INTENT_REFUSED);
            return;
        }
        let Some(slot) = self.clients.get_mut(&cid) else {
            return;
        };
        if !slot.intents.allow(now) {
            self.intent_result(conn, id, IntentOutcome::Limited);
            return;
        }
        if slot.view == ViewMode::Independent && is_navigation(intent) {
            self.intent_result(conn, id, IntentOutcome::Forbidden);
            return;
        }
        let sid = slot.session;
        // An adopted tmux session's intents become tmux commands (spec
        // 11.2); the result comes back from the adoption.
        if self.tmux_intent(conn, id, sid, intent) {
            return;
        }
        match intent {
            Intent::RenameSession { name } => {
                let r = self.rename_for_intent(sid, name);
                match r {
                    Ok(()) => {
                        self.access(Some(conn), AccessAction::Rename, Some(sid), None);
                        self.applied(conn, id, sid, Vec::new());
                    }
                    Err(m) => self.intent_result(conn, id, IntentOutcome::Failed(m)),
                }
                return;
            }
            Intent::SetSizePolicy { policy } => {
                match self.set_policy(sid, *policy) {
                    Ok(()) => self.applied(conn, id, sid, Vec::new()),
                    Err(m) => self.intent_result(conn, id, IntentOutcome::Failed(m)),
                }
                return;
            }
            _ => {}
        }
        if let Err(m) = self.check_pane_limit(sid, intent) {
            self.intent_result(conn, id, IntentOutcome::Failed(m));
            return;
        }
        // A navigation may change nothing (the focused pane focused again,
        // the active tab chosen again): kept to compare after applying.
        let before = if is_navigation(intent) {
            self.sessions.get(&sid).map(|s| s.layout.clone())
        } else {
            None
        };
        match self.apply_layout(sid, intent) {
            Ok(fx) if fx.is_empty() && self.layout_unchanged(sid, before.as_ref()) => {
                self.unchanged(conn, id, sid);
            }
            Ok(fx) => {
                let new = self.carry_out(sid, fx);
                if let Intent::SetMonitor { pane, .. } = intent {
                    // The bus raises `activity`/`silence` from its copy
                    // of the pane's facts (spec 12.2).
                    self.bus_pane(*pane);
                }
                self.applied(conn, id, sid, new);
            }
            Err(e) => self.intent_result(conn, id, e.outcome()),
        }
    }

    fn rename_for_intent(&mut self, sid: SessionId, name: &str) -> Result<(), String> {
        crate::sessions::validate_name(name)?;
        if self
            .sessions
            .values()
            .any(|s| s.name == name && s.id != sid)
        {
            return Err(format!("a session named {name:?} exists"));
        }
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.name = name.to_owned();
        }
        // Before the new name is published: a guest that may not see it
        // is gone first.
        self.drop_guests_out_of_scope(sid);
        self.session_services_changed(sid);
        Ok(())
    }

    /// `Applied` at the next revision, then the document, the new panes'
    /// metadata, streams and focus.
    fn applied(&mut self, conn: ConnId, id: IntentId, sid: SessionId, new: Vec<PaneId>) {
        let rev = self.sessions.get(&sid).map_or(0, |s| s.rev + 1);
        self.intent_result(conn, id, IntentOutcome::Applied { rev });
        self.after_change(sid, &new);
    }

    /// Whether the session's layout equals `before` (a copy taken before a
    /// navigation intent; `None` when none was taken).
    fn layout_unchanged(&self, sid: SessionId, before: Option<&SessionLayout>) -> bool {
        match (before, self.sessions.get(&sid)) {
            (Some(b), Some(s)) => s.layout == *b,
            _ => false,
        }
    }

    /// A navigation that changed nothing: `Applied` at the session's
    /// current revision, and nothing else. No revision is added, no
    /// document goes out, nothing is saved and no program gets a focus
    /// report: a window that follows the pointer sends such intents often.
    fn unchanged(&mut self, conn: ConnId, id: IntentId, sid: SessionId) {
        let rev = self.sessions.get(&sid).map_or(0, |s| s.rev);
        self.intent_result(conn, id, IntentOutcome::Applied { rev });
    }

    pub(crate) fn after_change(&mut self, sid: SessionId, new: &[PaneId]) {
        self.publish(sid);
        if !self.sessions.contains_key(&sid) {
            return;
        }
        for p in new {
            self.send_pane_meta(*p);
        }
        self.sync_session_streams(sid);
        self.update_focus(sid);
    }

    /// Applies an intent the daemon itself decided (a pane whose program
    /// exited closes, spec 5.6): no result is sent.
    pub(crate) fn apply_internal(&mut self, sid: SessionId, intent: &Intent) {
        if let Ok(fx) = self.apply_layout(sid, intent) {
            let new = self.carry_out(sid, fx);
            self.after_change(sid, &new);
        }
    }

    /// Applies an intent the daemon carries out for a request that is not
    /// a client's intent (a program that drives sessions closes a pane or
    /// adds a tab), as [`Self::apply_internal`] does, but the error comes
    /// back. Clients get what a person's intent gives them: the new
    /// document, the new panes' metadata, streams, focus. Returns the panes
    /// started.
    pub(crate) fn apply_checked(
        &mut self,
        sid: SessionId,
        intent: &Intent,
    ) -> Result<Vec<PaneId>, IntentError> {
        let new = self.apply_quiet(sid, intent)?;
        self.after_change(sid, &new);
        Ok(new)
    }

    /// [`Self::apply_checked`] without the publishing: several steps of
    /// one request reach the clients as one change when the caller ends
    /// with [`Self::after_change`].
    pub(crate) fn apply_quiet(
        &mut self,
        sid: SessionId,
        intent: &Intent,
    ) -> Result<Vec<PaneId>, IntentError> {
        let fx = self.apply_layout(sid, intent)?;
        Ok(self.carry_out(sid, fx))
    }

    pub(crate) fn check_pane_limit(&self, sid: SessionId, intent: &Intent) -> Result<(), String> {
        let Some(s) = self.sessions.get(&sid) else {
            return Err("no such session".into());
        };
        let add = new_panes_upper_bound(intent, &|tab| {
            s.layout
                .tab(crabitty_core::layout::TabId(tab))
                .map_or(0, |t| t.tree().panes().len())
        });
        self.cfg_limits()
            .check_new_panes(s.layout.pane_ids().len(), self.pane_count(), add)
            .map_err(|e| e.to_string())
    }

    /// Runs `SessionLayout::apply` with the daemon's facts (spec 5.6:
    /// `program_running` and the jobs typing facts, evaluated here).
    pub(crate) fn apply_layout(
        &mut self,
        sid: SessionId,
        intent: &Intent,
    ) -> Result<Vec<Effect>, IntentError> {
        let Some(s) = self.sessions.get_mut(&sid) else {
            return Err(IntentError::Stale);
        };
        let (cols, rows) = (s.size.cols, s.size.rows);
        // The layout is taken out while the context borrows the actor.
        let mut layout = std::mem::take(&mut s.layout);
        // Restoring beside a pane splits along its longer side as clients
        // see it: the session's cell size in pixels, (1, 2) when unknown.
        layout.set_rules(LayoutRules {
            cell_aspect: cell_aspect(s.size.cell_px),
            ..layout.rules()
        });
        let running = |p: CorePane| self.program_running_of(wire_pane(p));
        let facts = |p: CorePane| self.typing_facts(wire_pane(p));
        let ctx = IntentCtx {
            cols,
            rows,
            now_ms: crate::actor::now_ms(),
            program_running: &running,
            jobs: &facts,
        };
        let r = layout.apply(intent, &ctx);
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.layout = layout;
        }
        if r.is_ok()
            && let Intent::PaneToTab { pane } | Intent::JoinPane { pane, .. } = intent
        {
            self.pane_changed_tab(sid, *pane);
        }
        r
    }

    /// A pane of `sid` is in another tab now (it became a tab of its own,
    /// or joined another tab): an independent view that shows it names
    /// its new tab, so the view and the session agree on where it is.
    fn pane_changed_tab(&mut self, sid: SessionId, pane: PaneId) {
        let Some(tab) = self
            .sessions
            .get(&sid)
            .and_then(|s| s.layout.tab_of(crate::actor::core_pane(pane)))
        else {
            return;
        };
        let ids: Vec<_> = self
            .sessions
            .get(&sid)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in ids {
            if let Some(slot) = self.clients.get_mut(&id)
                && let Some((t, p)) = &mut slot.independent
                && *p == pane
            {
                *t = crabitty_session_proto::ids::TabId(tab.0);
            }
        }
    }

    /// Carries out effects in order; returns the panes started.
    pub(crate) fn carry_out(&mut self, sid: SessionId, fx: Vec<Effect>) -> Vec<PaneId> {
        let mut new = Vec::new();
        let cell = self.sessions.get(&sid).map_or((0, 0), |s| s.size.cell_px);
        for e in fx {
            match e {
                Effect::Spawn { pane, spec, .. } => {
                    let _ = self.spawn(
                        sid,
                        pane,
                        &spec.launch,
                        spec.inherit_cwd_from,
                        spec.size,
                        true,
                    );
                    new.push(wire_pane(pane));
                }
                Effect::End { pane } => self.end_pane(wire_pane(pane)),
                Effect::Resize { pane, cols, rows } => {
                    if let Some(h) = self.pane_handle(wire_pane(pane)) {
                        h.resize(cols, rows, cell);
                    }
                }
                Effect::FocusChanged { .. } => {}
                Effect::TypeJob { pane, bytes } => {
                    if let Some(h) = self.pane_handle(wire_pane(pane)) {
                        h.write(bytes);
                        self.pane_typed();
                    }
                }
                Effect::Respawn { pane } => {
                    self.respawn(sid, pane);
                    new.push(wire_pane(pane));
                }
            }
        }
        new
    }

    fn respawn(&mut self, sid: SessionId, pane: CorePane) {
        let w = wire_pane(pane);
        let launch = self.pane_launch(w);
        let size = self.pane_handle(w).map_or((80, 24), |h| h.size());
        // Ending the pane forgets its connection: kept first, plain, so the
        // pane starts the same connection again (Enter on the banner of a
        // host that refused the command marks).
        self.keep_remote_for_respawn(w);
        self.end_pane(w);
        let _ = self.spawn(sid, pane, &launch, None, size, true);
        // Clients streaming the old instance get the new one.
        let ids: Vec<_> = self
            .sessions
            .get(&sid)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in ids {
            let Some(slot) = self.clients.get(&id) else {
                continue;
            };
            if let (Some(conn), true) = (slot.conn, slot.streaming.contains(&w))
                && let Some(h) = self.pane_handle(w)
            {
                self.stream(
                    conn,
                    StreamCmd::Start {
                        pane: h,
                        mode: crabitty_session_proto::msg::SubscribeMode::Auto,
                        resume: None,
                    },
                );
            }
        }
    }

    fn typing_facts(&self, p: PaneId) -> Option<TypingFacts> {
        let exited = self.pane_exited_now(p);
        let h = self.pane_handle(p)?;
        let pane = h.pane();
        let t = pane.lock();
        let c = t.cursor();
        Some(TypingFacts {
            cursor: (t.grid().active_row_id(c.row).0, c.col),
            alternate_screen: t.active_screen() != Screen::Primary,
            exited,
        })
    }

    fn program_running_of(&self, p: PaneId) -> Option<bool> {
        if self.pane_exited_now(p) {
            return Some(false);
        }
        self.pane_handle(p)?.program_running()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::ids::{PaneId as WP, TabId as WT};
    use crabitty_session_proto::intent::{Axis, Launch, ParkReason, TaskSelector};

    #[test]
    fn navigation_and_pane_bounds() {
        assert!(is_navigation(&Intent::GotoTab { tab: WT(1) }));
        assert!(is_navigation(&Intent::CyclePane { forward: true }));
        assert!(!is_navigation(&Intent::ToggleZoom { tab: WT(1) }));
        let three = |_: u64| 3;
        assert_eq!(
            new_panes_upper_bound(&Intent::NewTab(Launch::default()), &three),
            1
        );
        assert_eq!(
            new_panes_upper_bound(
                &Intent::Split {
                    pane: WP(1),
                    axis: Axis::Vertical,
                    launch: Launch::default()
                },
                &three
            ),
            1
        );
        assert_eq!(
            new_panes_upper_bound(&Intent::DuplicateTab { tab: WT(1) }, &three),
            3
        );
        assert_eq!(
            new_panes_upper_bound(
                &Intent::Park {
                    pane: WP(1),
                    reason: ParkReason::User
                },
                &three
            ),
            1
        );
        assert_eq!(
            new_panes_upper_bound(
                &Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Tab
                },
                &three
            ),
            0
        );
        assert_eq!(new_panes_upper_bound(&Intent::ToggleTraySeen, &three), 0);
    }

    #[test]
    fn navigation_is_exactly_the_four_moves_of_tab_and_focus() {
        // Broken, this shows an intent that changes the session counted as
        // navigation (so a change could go unpublished), or one of the four
        // left out (so a focus move that changes nothing still publishes).
        use crabitty_session_proto::intent::Dir;
        let all = [
            Intent::NewTab(Launch::default()),
            Intent::Split {
                pane: WP(1),
                axis: Axis::Vertical,
                launch: Launch::default(),
            },
            Intent::DuplicateTab { tab: WT(1) },
            Intent::CloseTab {
                tab: WT(1),
                confirmed: true,
            },
            Intent::ClosePane {
                pane: WP(1),
                confirmed: true,
            },
            Intent::GotoTab { tab: WT(1) },
            Intent::MoveTab {
                tab: WT(1),
                index: 0,
            },
            Intent::RenameTab {
                tab: WT(1),
                name: None,
            },
            Intent::FocusPane { pane: WP(1) },
            Intent::FocusDirection { dir: Dir::Left },
            Intent::CyclePane { forward: false },
            Intent::ResizePane { dir: Dir::Up },
            Intent::Equalize { tab: WT(1) },
            Intent::ToggleZoom { tab: WT(1) },
            Intent::Park {
                pane: WP(1),
                reason: ParkReason::User,
            },
            Intent::RestoreParked {
                selector: TaskSelector::Last,
                how: RestoreHow::Tab,
            },
            Intent::ToggleTraySeen,
            Intent::RespawnPane { pane: WP(1) },
            Intent::PaneToTab { pane: WP(1) },
            Intent::SwapPane {
                pane: WP(1),
                dir: Dir::Right,
            },
            Intent::RenameSession { name: "s".into() },
        ];
        let nav: Vec<&Intent> = all.iter().filter(|i| is_navigation(i)).collect();
        assert_eq!(
            nav,
            [
                &Intent::GotoTab { tab: WT(1) },
                &Intent::FocusPane { pane: WP(1) },
                &Intent::FocusDirection { dir: Dir::Left },
                &Intent::CyclePane { forward: false },
            ]
        );
    }

    #[test]
    fn pane_moves_add_no_pane() {
        // Broken, this shows a pane move counted against the daemon-wide
        // pane limit, so a full daemon would refuse to move a pane.
        let three = |_: u64| 3;
        for i in [
            Intent::PaneToTab { pane: WP(1) },
            Intent::JoinPane {
                pane: WP(1),
                tab: WT(2),
                beside: Some(WP(3)),
                axis: Some(Axis::Horizontal),
            },
            Intent::SwapPane {
                pane: WP(1),
                dir: crabitty_session_proto::intent::Dir::Left,
            },
        ] {
            assert_eq!(new_panes_upper_bound(&i, &three), 0, "{i:?}");
            assert!(!is_navigation(&i), "{i:?} changes the session for all");
            assert!(!needs_admin(&i), "{i:?}");
        }
    }

    #[test]
    fn the_cell_aspect_is_the_cell_size_or_one_to_two() {
        assert_eq!(cell_aspect((9, 18)), (9, 18));
        assert_eq!(cell_aspect((20, 10)), (20, 10));
        assert_eq!(cell_aspect((0, 0)), (1, 2));
        assert_eq!(cell_aspect((0, 18)), (1, 2));
        assert_eq!(cell_aspect((9, 0)), (1, 2));
    }
}
