//! Bring here (feature `MOVE_IN`): a whole session, one tab or one pane of
//! this daemon joins another of its sessions (`MoveIn`, answered
//! `MovedIn`). Nothing ends on the way: the panes keep their ids, their
//! programs, their instances and their scrollback, and only their session
//! changes.
//!
//! - **Who may.** The connection may manage (the owner's own account or an
//!   admin device, not read-only). `into: Attached` takes the session the
//!   connection is attached to read-write; `into: Session` names one (the
//!   command line's management connection). A peer from another account
//!   is never offered the bit and its kind list refuses these kinds; a
//!   control connection's list refuses them too; both are refused here
//!   again.
//! - **Refused** (one sentence, nothing moved): a session that does not
//!   run (a saved one must be started first), the same session, a tmux
//!   session as source or target, a tab or pane that is not there, a limit
//!   of the target, a split that does not fit.
//! - **Asked first** (`NeedsConfirm`, nothing moved; the same request with
//!   `confirmed` does it): a whole session moves (also the last tab of a
//!   session with parked panes, which takes the whole session); the
//!   target is shared with other accounts and the source is not; the
//!   source is open in a window or client.
//! - **All or nothing.** Both layouts are changed on copies through the
//!   layout's take and put methods, which never end a pane; both are
//!   committed only when both succeeded.
//! - **A tab at a place** (`TabAt`, feature `PANE_MOVES`): every rule of
//!   `Tab`; once it is in the target's copy it is moved to its place among
//!   the target's tabs (clamped to the end), selected as `select` says.
//! - **After.** `MovedIn` to the asker first, then the access-log record
//!   (`moved`). A source left empty goes away: its clients that negotiated
//!   the bit get `SessionMerged`, then the ordinary end (`Bye` with
//!   `SessionEnded`), which ends no pane, and `session.exited` says
//!   `merged`. The target's clients get the new document, the moved panes'
//!   metadata and streams, and focus follows.
//!
//! [`Actor::pane_moved`] is what every move of a pane between sessions
//! does for the pane (here, and `BreakTab` and `BreakPane` in
//! `winproto.rs`).

use crabitty_core::layout::{PaneId as CorePane, TabId as CoreTab};
use crabitty_core::session_layout::{Effect, IntentCtx, IntentError, MoveCtx, axis_from_wire};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Intent};
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ByeReason, ControlMsg, ErrorCode};
use crabitty_session_proto::text;

use super::{Actor, now_ms, wire_pane};
use crate::msg::{AccessAction, ConnId};

/// A guest asked (its kind list refuses it before it gets here).
pub(crate) const GUEST: &str =
    "Tabs and panes can be moved between sessions only by the account that owns them.";
/// `into: Attached` on a connection that is attached to no session.
pub(crate) const NOT_ATTACHED: &str =
    "Nothing can be brought here: this connection is not attached to a session.";
/// A read-only attachment or ceiling.
pub(crate) const READ_ONLY: &str = "Nothing can be moved from a read-only connection.";
/// A connection that may write but not manage.
pub(crate) const NOT_ADMIN: &str =
    "Only the owner or an admin device can move tabs and panes between sessions.";
/// A session that does not exist.
pub(crate) const NO_SESSION: &str = "There is no such session.";
/// A saved (dormant) session.
pub(crate) const SAVED: &str = "A saved session must be started before it can take part in a move.";
/// Source and target are one session.
pub(crate) const SAME: &str = "It is already in this session.";
/// A tmux session as source or target.
pub(crate) const TMUX: &str =
    "Tabs and panes of a tmux session cannot be moved, and nothing can be moved into one.";
/// A tab that is not in the session named.
pub(crate) const NO_TAB: &str = "There is no such tab in that session.";
/// A pane that is not in the session named.
pub(crate) const NO_PANE: &str = "There is no such pane in that session.";
/// The pane to split beside is not in the target.
pub(crate) const NO_BESIDE: &str = "The pane to put it beside is not in this session.";
/// Something of the move went while it was made.
pub(crate) const GONE: &str = "What was to be moved is no longer there.";

/// The answer that refuses with `text`.
pub(crate) fn refused(code: ErrorCode, text: &str) -> MoveOutcome {
    MoveOutcome::Refused {
        code,
        text: text::sanitize(text, text::MESSAGE_MAX),
    }
}

/// A refusal of the layout as a sentence a person reads: its first letter
/// a capital, a full stop at its end.
pub(crate) fn sentence(m: &str) -> String {
    let mut out = String::with_capacity(m.len() + 1);
    let mut chars = m.trim().chars();
    if let Some(c) = chars.next() {
        out.extend(c.to_uppercase());
        out.push_str(chars.as_str());
    }
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// The answer to a layout's refusal of a take or a put.
pub(crate) fn layout_refusal(e: IntentError) -> MoveOutcome {
    match e {
        IntentError::Stale => refused(ErrorCode::NotFound, GONE),
        IntentError::Refused(m) | IntentError::NeedsConfirm(m) => {
            refused(ErrorCode::Invalid, &sentence(&m))
        }
    }
}

/// What a move takes out of its source.
#[derive(Clone, Copy, Debug)]
enum Take {
    Session,
    Tab(CoreTab),
    Pane {
        pane: CorePane,
        beside: Option<CorePane>,
        axis: Option<Axis>,
    },
    /// A pane that becomes a tab of its own in the target (`PaneAsTab`):
    /// every rule of `Pane`, but the target puts it in as a tab.
    PaneAsTab(CorePane),
}

impl Actor {
    /// `MoveIn`.
    pub(super) fn move_in(
        &mut self,
        conn: ConnId,
        call: u32,
        into: MoveInto,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) {
        if let Err(outcome) = self.move_in_inner(conn, call, into, what, select, confirmed) {
            self.send(conn, ControlMsg::MovedIn { call, outcome });
        }
    }

    /// A running session that may take part in a move, or the refusal.
    fn move_live(&self, sid: SessionId) -> Result<(), MoveOutcome> {
        if self.sessions.contains_key(&sid) {
            if self.tmux.contains_key(&sid) {
                return Err(refused(ErrorCode::Unsupported, TMUX));
            }
            return Ok(());
        }
        if self.dormant.contains_key(&sid) {
            return Err(refused(ErrorCode::Invalid, SAVED));
        }
        Err(refused(ErrorCode::NotFound, NO_SESSION))
    }

    /// Whether some account of the sharing list in force is given `sid`.
    fn move_shared(&self, sid: SessionId) -> bool {
        self.share_covers_any(sid)
    }

    #[allow(clippy::too_many_lines)]
    fn move_in_inner(
        &mut self,
        conn: ConnId,
        call: u32,
        into: MoveInto,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<(), MoveOutcome> {
        // 1. Who asks, and where to.
        if self.is_guest(conn) {
            return Err(refused(ErrorCode::Forbidden, GUEST));
        }
        if self.on_control_side(conn) {
            return Err(refused(ErrorCode::Forbidden, crate::conn::CONTROL_REFUSED));
        }
        let target = match into {
            MoveInto::Attached => {
                let slot = self
                    .attached_client(conn)
                    .and_then(|c| self.clients.get(&c))
                    .ok_or_else(|| refused(ErrorCode::Invalid, NOT_ATTACHED))?;
                if slot.guest {
                    return Err(refused(ErrorCode::Forbidden, GUEST));
                }
                if !slot.read_write() {
                    return Err(refused(ErrorCode::Forbidden, READ_ONLY));
                }
                slot.session
            }
            MoveInto::Session(sid) => sid,
        };
        if !self.may_write(conn) {
            return Err(refused(ErrorCode::Forbidden, READ_ONLY));
        }
        if !self.may_manage(conn) {
            return Err(refused(ErrorCode::Forbidden, NOT_ADMIN));
        }
        // 2. The source and what of it; a tab's place in the target.
        let place = match what {
            MoveWhat::TabAt { index, .. } => Some(index),
            _ => None,
        };
        let (source, mut take) = match what {
            MoveWhat::Session(s) => (s, Take::Session),
            MoveWhat::Tab { session, tab } => (session, Take::Tab(CoreTab(tab.0))),
            MoveWhat::Pane {
                session,
                pane,
                beside,
                axis,
            } => (
                session,
                Take::Pane {
                    pane: CorePane(pane.0),
                    beside: beside.map(|b| CorePane(b.0)),
                    axis,
                },
            ),
            MoveWhat::PaneAsTab { session, pane } => (session, Take::PaneAsTab(CorePane(pane.0))),
            // Every rule of a tab; the place is applied once it is in.
            MoveWhat::TabAt { session, tab, .. } => (session, Take::Tab(CoreTab(tab.0))),
        };
        self.move_live(target)?;
        self.move_live(source)?;
        if source == target {
            return Err(refused(ErrorCode::Invalid, SAME));
        }
        let (Some(src), Some(dst)) = (self.sessions.get(&source), self.sessions.get(&target))
        else {
            return Err(refused(ErrorCode::NotFound, NO_SESSION));
        };
        let mut whole_from_tab = false;
        match take {
            Take::Session => {}
            Take::Tab(t) => {
                if src.layout.tab(t).is_none() {
                    return Err(refused(ErrorCode::NotFound, NO_TAB));
                }
                // The last tab cannot leave its parked panes behind
                // without a tab: the whole session moves.
                if src.layout.tabs().len() == 1 && !src.layout.tray().is_empty() {
                    take = Take::Session;
                    whole_from_tab = true;
                }
            }
            Take::Pane { pane, beside, .. } => {
                if !src.layout.contains_pane(pane) {
                    return Err(refused(ErrorCode::NotFound, NO_PANE));
                }
                if let Some(b) = beside
                    && !dst.layout.contains_pane(b)
                {
                    return Err(refused(ErrorCode::NotFound, NO_BESIDE));
                }
            }
            Take::PaneAsTab(pane) => {
                if !src.layout.contains_pane(pane) {
                    return Err(refused(ErrorCode::NotFound, NO_PANE));
                }
            }
        }
        // 3. The target's limits, before anything changes (the layout
        // checks its own again).
        let (add_panes, add_tabs) = match take {
            Take::Session => (src.layout.pane_ids().len(), src.layout.tabs().len()),
            Take::Tab(t) => (src.layout.tab(t).map_or(0, |t| t.tree().panes().len()), 1),
            Take::Pane { .. } => (1, 0),
            Take::PaneAsTab(_) => (1, 1),
        };
        let limits = self.cfg.limits;
        // The moved panes are counted in the daemon's total already.
        let daemon = self.pane_count().saturating_sub(add_panes);
        let mut check = limits.check_new_panes(dst.layout.pane_ids().len(), daemon, add_panes);
        if check.is_ok() && add_tabs > 0 {
            check = limits.check_new_tab(dst.layout.tabs().len() + add_tabs - 1);
        }
        if let Err(e) = check {
            return Err(refused(ErrorCode::Limit, &sentence(&e.to_string())));
        }
        // 4. What needs the person's word.
        if !confirmed {
            let (s, d) = (&src.name, &dst.name);
            let mut why: Vec<String> = Vec::new();
            if whole_from_tab {
                why.push(format!(
                    "This is the last tab of '{s}' and it has parked panes, so all of '{s}' \
                     moves into '{d}' and '{s}' goes away. No program is ended."
                ));
            } else if matches!(take, Take::Session) {
                why.push(format!(
                    "All of '{s}' moves into '{d}' and '{s}' goes away. No program is ended."
                ));
            }
            if self.move_shared(target) && !self.move_shared(source) {
                why.push(format!(
                    "'{d}' is shared with other accounts and '{s}' is not: what moves becomes \
                     visible to them."
                ));
            }
            // The window that asks from inside the source needs no word
            // about itself: the person moved it out of that very window.
            // Any other window or client that shows the source does.
            let asker = self.attached_client(conn);
            if self.connected_clients_besides(source, asker) > 0 {
                why.push(format!(
                    "'{s}' is open in a window or client: what moves leaves it there."
                ));
            }
            if !why.is_empty() {
                return Err(MoveOutcome::NeedsConfirm(text::sanitize(
                    &why.join(" "),
                    text::MESSAGE_MAX,
                )));
            }
        }
        // 5. Both layouts on copies; committed only when both succeeded.
        let now = now_ms();
        let scx = MoveCtx {
            cols: src.size.cols,
            rows: src.size.rows,
            now_ms: now,
        };
        let tcx = MoveCtx {
            cols: dst.size.cols,
            rows: dst.size.rows,
            now_ms: now,
        };
        let mut sl = src.layout.clone();
        let mut tl = dst.layout.clone();
        let (src_fx, dst_fx, tabs, moved): (Vec<Effect>, Vec<Effect>, Vec<TabId>, Vec<CorePane>) =
            match take {
                Take::Session => {
                    let m = sl.take_all();
                    let tabs = m.tabs().iter().map(|t| TabId(t.id().0)).collect();
                    let panes = m.panes();
                    let fx = tl.put_session(m, select, tcx).map_err(layout_refusal)?;
                    (Vec::new(), fx, tabs, panes)
                }
                Take::Tab(t) => {
                    let (m, sfx) = sl.take_tab(t, scx).map_err(layout_refusal)?;
                    let tabs = vec![TabId(m.id().0)];
                    let panes = m.panes();
                    let fx = tl.put_tabs(vec![m], select, tcx).map_err(layout_refusal)?;
                    (sfx, fx, tabs, panes)
                }
                Take::Pane { pane, beside, axis } => {
                    let (m, sfx) = sl.take_pane(pane, scx).map_err(layout_refusal)?;
                    let fx = tl
                        .put_pane(m, beside, axis.map(axis_from_wire), select, tcx)
                        .map_err(layout_refusal)?;
                    (sfx, fx, Vec::new(), vec![pane])
                }
                Take::PaneAsTab(pane) => {
                    let (m, sfx) = sl.take_pane(pane, scx).map_err(layout_refusal)?;
                    let fx = tl.put_pane_as_tab(m, select, tcx).map_err(layout_refusal)?;
                    let tabs = tl
                        .tab_of(pane)
                        .map(|t| vec![TabId(t.0)])
                        .unwrap_or_default();
                    (sfx, fx, tabs, vec![pane])
                }
            };
        // A tab at a place: the one tab that went in (the last tab of a
        // session with parked panes took its session along, which has that
        // tab only) moves to its place, on the copy. Selection and focus
        // stay as the put left them.
        let mut dst_fx = dst_fx;
        if let (Some(index), [tab]) = (place, tabs.as_slice()) {
            let running = |_: CorePane| None;
            let jobs = |_: CorePane| None;
            let ctx = IntentCtx {
                cols: dst.size.cols,
                rows: dst.size.rows,
                now_ms: now,
                program_running: &running,
                jobs: &jobs,
            };
            let fx = tl
                .apply(&Intent::MoveTab { tab: *tab, index }, &ctx)
                .map_err(layout_refusal)?;
            dst_fx.extend(fx);
        }
        let source_ended = sl.is_empty();
        if let Some(s) = self.sessions.get_mut(&source) {
            s.layout = sl;
        }
        let name = match self.sessions.get_mut(&target) {
            Some(s) => {
                s.layout = tl;
                s.name.clone()
            }
            None => String::new(),
        };
        let src_name = self
            .sessions
            .get(&source)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        // 6. Each pane now belongs to the target.
        let wire: Vec<PaneId> = moved.iter().map(|p| wire_pane(*p)).collect();
        for w in &wire {
            self.pane_moved(source, target, *w);
        }
        // 7. The answer first: the source may end below.
        self.send(
            conn,
            ControlMsg::MovedIn {
                call,
                outcome: MoveOutcome::Done {
                    session: target,
                    name: name.clone(),
                    tabs,
                    panes: wire.clone(),
                    source_ended,
                },
            },
        );
        let detail = match take {
            Take::Session => format!("session {src_name}"),
            Take::Tab(t) => format!("tab @{} from {src_name}", t.0),
            Take::Pane { pane, .. } => format!("pane %{} from {src_name}", pane.0),
            Take::PaneAsTab(pane) => format!("pane %{} from {src_name} as a tab", pane.0),
        };
        self.access(Some(conn), AccessAction::Moved, Some(target), Some(detail));
        // 8. The source: its clients see what left, or it goes.
        if source_ended {
            self.session_merged(source, target, &name);
        } else {
            let new = self.carry_out(source, src_fx);
            self.after_change(source, &new);
            self.roster_touch(source);
        }
        // 9. The target: the document, the moved panes' metadata and
        // streams, focus; the bus and persistence.
        let _ = self.carry_out(target, dst_fx);
        self.after_change(target, &wire);
        for w in &wire {
            self.bus_pane(*w);
        }
        self.persist_layout(target);
        self.publish_view();
        self.roster_touch(target);
        Ok(())
    }

    /// The source `source` went into `target` (named `into_name`) and is
    /// empty: its clients that negotiated the bit are told so, then it
    /// ends as a session ends, with no pane to end, and its exit event
    /// says `merged`.
    pub(super) fn session_merged(&mut self, source: SessionId, target: SessionId, into_name: &str) {
        let told: Vec<ConnId> = self
            .sessions
            .get(&source)
            .map(|s| {
                s.clients
                    .iter()
                    .filter_map(|id| self.clients.get(id).and_then(|c| c.conn))
                    .filter(|c| {
                        self.conn_info(*c)
                            .is_some_and(|i| i.features & features::MOVE_IN != 0)
                    })
                    .collect()
            })
            .unwrap_or_default();
        for c in told {
            self.send(
                c,
                ControlMsg::SessionMerged {
                    session: source,
                    into: target,
                    into_name: into_name.to_owned(),
                },
            );
        }
        self.merging = true;
        self.end_session(source, ByeReason::SessionEnded);
        self.merging = false;
    }

    /// Everything a pane needs when it moves from session `old` to `new`
    /// (a bring here, a tab or a pane that leaves as a session of its
    /// own): its session, its saved files in the old session (its
    /// scrollback file goes there; the new session writes one at its next
    /// save), the control calls waiting on it in the old session, the old
    /// session's focus history, the screen watches that follow it, its
    /// saved folder, and independent views of the old session that showed
    /// it.
    pub(super) fn pane_moved(&mut self, old: SessionId, new: SessionId, w: PaneId) {
        if let Some(st) = self.panes.get_mut(&w) {
            st.session = Some(new);
        }
        if self.stop.is_none()
            && let Some(per) = &self.ports.persist
        {
            per.pane_closed(old, w);
        }
        self.calls_pane_ended(w, true);
        if let Some(f) = self.focus.get_mut(&old) {
            f.forget(w);
        }
        self.screen_watch_pane_moved(w, new);
        self.folders.pane_moved(old, new, w);
        let views: Vec<_> = self
            .sessions
            .get(&old)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in views {
            if let Some(slot) = self.clients.get_mut(&id)
                && slot.independent.is_some_and(|(_, p)| p == w)
            {
                // Back to the session's own active tab and focus.
                slot.independent = None;
            }
        }
    }
}

#[cfg(test)]
mod tests;
