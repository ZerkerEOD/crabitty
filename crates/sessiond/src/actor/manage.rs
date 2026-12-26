//! Managing a session's layout from a program that drives sessions
//! (feature `AUTOMATION`): close a pane, a tab or the session, add a tab or
//! a split (`ManageLayout`, answered `ManageDone`), start a session and say
//! its first tab and pane (`NewSession2`, answered `Created2`), and forget a
//! dormant session (`ForgetDormant`, answered `ForgetDone`).
//!
//! Only a management connection gets here: the reader refuses these kinds
//! for a peer from another account and for a control connection
//! (`conn::guest_may_send_control`, `conn::control_may_send_control`). The
//! right itself is checked here again, whatever the reader did: the
//! connection is a command's (`ClientKind::Ctl`), has no control attachment
//! open, and may manage sessions as `KillSession` and `RenameSession` ask
//! (`Actor::may_manage`: an admin peer, never another account's, that may
//! write). Nobody is asked anything.
//!
//! Every change goes through the layout's own path
//! (`Actor::apply_checked`), so attached clients and `events tail` see what
//! a person's close, new tab or split gives them. A close with a grace
//! holds, for each closed pane whose program still runs, a token of the
//! pane's terminal session made before the hang-up
//! (`crabitty_pty::session_token`), never the bare process id: every look
//! until the end and the end itself go through the token
//! (`SessionToken::groups`, `SessionToken::terminate`), so they reach that
//! pane's processes and never those of a program given the same process
//! id later. The close answers when the sessions are empty or when the
//! grace is over and what was left in them was ended; a pane's processes
//! that started a session of their own are never touched. On Windows a
//! pane's "terminal session" is the job object its program runs in, and
//! the token holds handles of the program and of the job; a process that
//! left the job on purpose is never touched.

use std::time::{Duration, Instant};

use crabitty_config::model::OnExit;
use crabitty_core::layout::TabId as CoreTab;
use crabitty_core::session_layout::IntentError;
use crabitty_session_proto::automation::{GRACE_MAX_MS, ManageOp, PaneOnExit, SplitAxis};
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, Launch, SizePolicy};
use crabitty_session_proto::msg::{
    Area, ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, SessionTarget,
};

use super::{Actor, core_pane, wire_pane};
use crate::msg::{AccessAction, ConnId};

/// The refusal of a connection that has a control attachment open, or is
/// not a command's.
pub(crate) const NOT_A_COMMAND: &str =
    "only the session commands of this account or of an admin device can change a session's layout";
/// The refusal of a session that mirrors tmux.
pub(crate) const TMUX_SESSION: &str = "this session mirrors tmux: change its layout through tmux";
/// The answer for a pane the session does not have.
pub(crate) const NO_SUCH_PANE: &str = "no such pane in that session";
/// The answer for a tab the session does not have.
pub(crate) const NO_SUCH_TAB: &str = "no such tab in that session";
/// The answer for a session that is not running.
pub(crate) const NO_SUCH_SESSION: &str = "no such session";
/// The answer for a dormant session that is not there.
pub(crate) const NO_SUCH_DORMANT: &str = "no such dormant session";

/// How often the terminal sessions of a close with a grace are looked at.
const REAP_POLL: Duration = Duration::from_millis(50);

/// Closes with a grace that have not been answered yet.
#[derive(Debug, Default)]
pub(super) struct Manage {
    reaps: Vec<Reap>,
    next_poll: Option<Instant>,
}

/// One close with a grace: the terminal sessions of the panes it closed
/// (tokens made while their programs ran, never bare process ids), when
/// what is left of them is ended, and the answer.
#[derive(Debug)]
struct Reap {
    conn: ConnId,
    deadline: Instant,
    sessions: Vec<crabitty_pty::SessionToken>,
    answer: ControlMsg,
}

/// What a close with a grace looks at and ends: a pane's terminal session
/// held as a token (tests stand in their own).
trait Held {
    fn groups(&self) -> std::io::Result<Vec<u32>>;
    fn terminate(&self) -> std::io::Result<usize>;
}

impl Held for crabitty_pty::SessionToken {
    fn groups(&self) -> std::io::Result<Vec<u32>> {
        crabitty_pty::SessionToken::groups(self)
    }

    fn terminate(&self) -> std::io::Result<usize> {
        crabitty_pty::SessionToken::terminate(self)
    }
}

/// What a look at one close with a grace decides.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Its sessions are empty, or what was left was just ended: answer.
    Answer,
    /// Something still runs and the grace is not over.
    Wait,
}

/// One look at the sessions of a close with a grace at `now`: through
/// the held tokens only; past `deadline`, what is left is ended.
fn reap_step<H: Held>(sessions: &[H], deadline: Instant, now: Instant) -> Step {
    let alive = sessions
        .iter()
        .any(|s| s.groups().is_ok_and(|g| !g.is_empty()));
    if !alive {
        return Step::Answer;
    }
    if now >= deadline {
        for s in sessions {
            let _ = s.terminate();
        }
        return Step::Answer;
    }
    Step::Wait
}

/// The service-wide setting a session's own end of panes stands for.
pub(super) fn config_on_exit(v: PaneOnExit) -> OnExit {
    match v {
        PaneOnExit::Close => OnExit::Close,
        PaneOnExit::Hold => OnExit::Hold,
        PaneOnExit::HoldOnError => OnExit::HoldOnError,
    }
}

fn wire_tab(t: CoreTab) -> TabId {
    TabId(t.0)
}

fn core_tab(t: TabId) -> CoreTab {
    CoreTab(t.0)
}

/// The answer to a layout step that did not apply.
fn step_error(e: &IntentError, gone: &str) -> (ErrorCode, String) {
    match e {
        IntentError::Stale => (ErrorCode::NotFound, gone.to_owned()),
        IntentError::NeedsConfirm(t) | IntentError::Refused(t) => (ErrorCode::Failed, t.clone()),
    }
}

impl Actor {
    /// Whether `conn` may change layouts, start sessions with an answer and
    /// forget dormant ones; the refusal is answered when not. A read-only
    /// client is told so first, then one that is not an admin, then one
    /// that is not a command or has a control attachment.
    fn manage_layout_or_refuse(&self, conn: ConnId) -> bool {
        if !self.manage_or_refuse(conn) {
            return false;
        }
        let command = self
            .conn_info(conn)
            .is_some_and(|i| i.kind == ClientKind::Ctl);
        if !command || self.on_control_side(conn) {
            self.error(
                conn,
                ErrorCode::Forbidden,
                NOT_A_COMMAND,
                ErrorAbout::Request,
            );
            return false;
        }
        true
    }

    /// `ManageLayout`.
    pub(super) fn manage_layout(&mut self, conn: ConnId, session: SessionId, op: ManageOp) {
        if !self.manage_layout_or_refuse(conn) {
            return;
        }
        if !self.sessions.contains_key(&session) {
            self.error(
                conn,
                ErrorCode::NotFound,
                NO_SUCH_SESSION,
                ErrorAbout::Request,
            );
            return;
        }
        if self.tmux.contains_key(&session) {
            self.error(
                conn,
                ErrorCode::Invalid,
                TMUX_SESSION,
                ErrorAbout::Session(session),
            );
            return;
        }
        let r = match op {
            ManageOp::ClosePane { pane, grace_ms } => {
                self.close(conn, session, Closing::Pane(pane), grace_ms)
            }
            ManageOp::CloseTab { tab, grace_ms } => {
                self.close(conn, session, Closing::Tab(tab), grace_ms)
            }
            ManageOp::CloseSession { grace_ms } => {
                self.close(conn, session, Closing::Session, grace_ms)
            }
            ManageOp::NewTab {
                launch,
                title,
                select,
            } => self.manage_new_tab(session, launch, title, select),
            ManageOp::Split {
                pane,
                axis,
                launch,
                select,
            } => self.manage_split(session, pane, axis, launch, select),
            ManageOp::PaneToTab { pane } => {
                self.manage_pane_move(session, pane, Intent::PaneToTab { pane })
            }
            ManageOp::JoinPane {
                pane,
                tab,
                beside,
                axis,
            } => self.manage_pane_move(
                session,
                pane,
                Intent::JoinPane {
                    pane,
                    tab,
                    beside,
                    axis: axis.map(|a| match a {
                        SplitAxis::Beside => Axis::Horizontal,
                        SplitAxis::Below => Axis::Vertical,
                    }),
                },
            ),
            ManageOp::SwapPane { pane, dir } => {
                self.manage_pane_move(session, pane, Intent::SwapPane { pane, dir })
            }
        };
        match r {
            Ok(Some(answer)) => {
                self.send(conn, answer);
            }
            // Answered when the grace is over.
            Ok(None) => {}
            Err((code, m)) => self.error(conn, code, &m, ErrorAbout::Session(session)),
        }
    }

    /// Closes a pane, a tab or the session; the answer, or `None` when it
    /// waits for a grace.
    fn close(
        &mut self,
        conn: ConnId,
        sid: SessionId,
        what: Closing,
        grace_ms: u32,
    ) -> Result<Option<ControlMsg>, (ErrorCode, String)> {
        if grace_ms > GRACE_MAX_MS {
            return Err((
                ErrorCode::Invalid,
                "a grace is at most 5 minutes".to_owned(),
            ));
        }
        let Some(s) = self.sessions.get(&sid) else {
            return Err((ErrorCode::NotFound, NO_SUCH_SESSION.into()));
        };
        // Which panes end: what the layout's own close ends.
        let (panes, intent, tab, gone) = match what {
            Closing::Pane(p) => {
                let cp = core_pane(p);
                if !s.layout.contains_pane(cp) {
                    return Err((ErrorCode::NotFound, NO_SUCH_PANE.into()));
                }
                let tab = s.layout.tab_of(cp);
                // A parked pane leaves the tray as a person's dismissal.
                let intent = match tab {
                    Some(_) => Intent::ClosePane {
                        pane: p,
                        confirmed: true,
                    },
                    None => Intent::DismissParked { pane: p },
                };
                (vec![p], Some(intent), tab.map(wire_tab), NO_SUCH_PANE)
            }
            Closing::Tab(t) => {
                let Some(lt) = s.layout.tab(core_tab(t)) else {
                    return Err((ErrorCode::NotFound, NO_SUCH_TAB.into()));
                };
                let mut panes: Vec<PaneId> = lt.tree().panes().into_iter().map(wire_pane).collect();
                if s.layout.tabs().len() == 1 {
                    // The last tab ends the session, parked panes too.
                    panes = s.layout.pane_ids().into_iter().map(wire_pane).collect();
                }
                let intent = Intent::CloseTab {
                    tab: t,
                    confirmed: true,
                };
                (panes, Some(intent), Some(t), NO_SUCH_TAB)
            }
            Closing::Session => (
                s.layout.pane_ids().into_iter().map(wire_pane).collect(),
                None,
                None,
                NO_SUCH_SESSION,
            ),
        };
        // The panes' terminal sessions, before their programs are hung up.
        // Only a pane whose program still runs has one: the process id of
        // a program that already ended (a held pane) may name another
        // program by now, and that one's session must never be ended in
        // its place.
        let running: Vec<u32> = if grace_ms == 0 {
            Vec::new()
        } else {
            panes
                .iter()
                .filter(|p| !self.pane_exited_now(**p))
                .filter_map(|p| self.pane_handle(*p).and_then(|h| h.pid()))
                .collect()
        };
        // Where the groups cannot be read, a grace is refused before
        // anything closes: it never pretends.
        if let Some(first) = running.first()
            && let Err(e) = crabitty_pty::session_groups(*first)
            && e.kind() == std::io::ErrorKind::Unsupported
        {
            return Err((ErrorCode::Failed, crabitty_pty::GROUPS_NOT_AVAILABLE.into()));
        }
        // And only a process that is alive and leads its own terminal
        // session now: the pane's program, seen before the hang-up. Its
        // session is held as a token made now, while the program runs, so
        // that every later look and the end after the grace reach this
        // pane's processes and never those of a program that is given the
        // same process id afterwards (`crabitty_pty::SessionToken`).
        let leaders: Vec<crabitty_pty::SessionToken> = running
            .into_iter()
            .filter_map(|pid| crabitty_pty::session_token(pid).ok().flatten())
            .collect();
        let detail = match what {
            Closing::Pane(p) => format!("pane=%{} grace_ms={grace_ms}", p.0),
            Closing::Tab(t) => format!("tab=@{} grace_ms={grace_ms}", t.0),
            Closing::Session => format!("grace_ms={grace_ms}"),
        };
        self.access(Some(conn), AccessAction::Kill, Some(sid), Some(detail));
        match &intent {
            Some(i) => {
                self.apply_checked(sid, i)
                    .map_err(|e| step_error(&e, gone))?;
            }
            None => {
                self.killing = true;
                self.end_session(sid, ByeReason::SessionEnded);
                self.killing = false;
            }
        }
        let ended = !self.sessions.contains_key(&sid);
        // A closed pane's tab, while it is still there.
        let tab = match what {
            Closing::Pane(_) => tab.filter(|t| {
                self.sessions
                    .get(&sid)
                    .is_some_and(|s| s.layout.tab(core_tab(*t)).is_some())
            }),
            Closing::Tab(_) => tab,
            Closing::Session => None,
        };
        let answer = ControlMsg::ManageDone {
            session: sid,
            tab,
            pane: match what {
                Closing::Pane(p) => Some(p),
                _ => None,
            },
            session_ended: ended,
        };
        if leaders.is_empty() {
            return Ok(Some(answer));
        }
        self.manage.reaps.push(Reap {
            conn,
            deadline: Instant::now() + Duration::from_millis(u64::from(grace_ms)),
            sessions: leaders,
            answer,
        });
        self.manage.next_poll = Some(Instant::now() + REAP_POLL);
        Ok(None)
    }

    /// Applies `intent`, which starts one program, or leaves the session as
    /// it was when that program cannot start: the caller gets the reason
    /// (after `what`) instead of a pane. A person's own new tab shows the
    /// reason in the pane; a program that asked for one would take the
    /// pane's id for a success.
    fn start_or_undo(
        &mut self,
        sid: SessionId,
        intent: &Intent,
        gone: &str,
        what: &str,
    ) -> Result<Vec<PaneId>, (ErrorCode, String)> {
        let before = self.sessions.get(&sid).map(|s| s.layout.clone());
        let new = self
            .apply_quiet(sid, intent)
            .map_err(|e| step_error(&e, gone))?;
        // Nothing but a failed start has ended a pane within this step.
        let why = new.iter().find_map(|p| {
            let st = self.panes.get(p).filter(|s| s.exited.is_some())?;
            Some(st.hold.clone().unwrap_or_default())
        });
        let Some(why) = why else {
            return Ok(new);
        };
        for p in &new {
            self.end_pane(*p);
        }
        let mut sizes = Vec::new();
        if let (Some(layout), Some(s)) = (before, self.sessions.get_mut(&sid)) {
            s.layout = layout;
            // A split made room for the pane.
            sizes = s.layout.resize_all(s.size.cols, s.size.rows);
        }
        self.carry_out(sid, sizes);
        self.after_change(sid, &[]);
        Err((ErrorCode::Failed, format!("{what}: {why}")))
    }

    /// Adds a tab after the last one; it is shown when `select`.
    fn manage_new_tab(
        &mut self,
        sid: SessionId,
        launch: Launch,
        title: Option<String>,
        select: bool,
    ) -> Result<Option<ControlMsg>, (ErrorCode, String)> {
        let intent = Intent::NewTab(launch);
        self.check_pane_limit(sid, &intent)
            .map_err(|m| (ErrorCode::Limit, m))?;
        let before = self.sessions.get(&sid).and_then(|s| s.layout.active_tab());
        let new = self.start_or_undo(sid, &intent, NO_SUCH_SESSION, "the tab did not open")?;
        let made = self.sessions.get(&sid).and_then(|s| {
            let pane = *new.first()?;
            let tab = wire_tab(s.layout.tab_of(core_pane(pane))?);
            let last = s.layout.tabs().last().map(|t| wire_tab(t.id()));
            Some((pane, tab, s.layout.tabs().len(), last))
        });
        let Some((pane, tab, tabs, last)) = made else {
            self.after_change(sid, &new);
            return Err((ErrorCode::Failed, "the tab could not be added".into()));
        };
        let mut steps = Vec::new();
        if let Some(name) = title {
            steps.push(Intent::RenameTab {
                tab,
                name: Some(name),
            });
        }
        // After the last tab, wherever `tabs.new_tab_position` puts a
        // person's new tab.
        if last != Some(tab) {
            steps.push(Intent::MoveTab {
                tab,
                index: u16::try_from(tabs.saturating_sub(1)).unwrap_or(u16::MAX),
            });
        }
        if !select && let Some(b) = before {
            steps.push(Intent::GotoTab { tab: wire_tab(b) });
        }
        for i in &steps {
            // Steps on a tab that was just made: none of them can fail but
            // by a race that ended the session, which the answer says.
            let _ = self.apply_quiet(sid, i);
        }
        self.after_change(sid, &new);
        Ok(Some(ControlMsg::ManageDone {
            session: sid,
            tab: Some(tab),
            pane: Some(pane),
            session_ended: !self.sessions.contains_key(&sid),
        }))
    }

    /// Splits a pane; the new pane is focused and its tab shown when
    /// `select`, else every focus and the active tab stay as they were.
    fn manage_split(
        &mut self,
        sid: SessionId,
        pane: PaneId,
        axis: SplitAxis,
        launch: Launch,
        select: bool,
    ) -> Result<Option<ControlMsg>, (ErrorCode, String)> {
        let Some(s) = self.sessions.get(&sid) else {
            return Err((ErrorCode::NotFound, NO_SUCH_SESSION.into()));
        };
        let cp = core_pane(pane);
        if !s.layout.contains_pane(cp) {
            return Err((ErrorCode::NotFound, NO_SUCH_PANE.into()));
        }
        let Some(tab) = s.layout.tab_of(cp) else {
            return Err((
                ErrorCode::Invalid,
                "this pane is parked: a parked pane cannot be split".into(),
            ));
        };
        let focus_before = s.layout.tab(tab).map(|t| t.tree().focused());
        let intent = Intent::Split {
            pane,
            axis: match axis {
                SplitAxis::Beside => Axis::Horizontal,
                SplitAxis::Below => Axis::Vertical,
            },
            launch,
        };
        self.check_pane_limit(sid, &intent)
            .map_err(|m| (ErrorCode::Limit, m))?;
        let new = self.start_or_undo(sid, &intent, NO_SUCH_PANE, "the pane was not split")?;
        let Some(made) = new.first().copied() else {
            return Err((ErrorCode::Failed, "the pane could not be split".into()));
        };
        if select {
            let _ = self.apply_quiet(sid, &Intent::FocusPane { pane: made });
        } else if let (Some(f), Some(s)) = (focus_before, self.sessions.get_mut(&sid)) {
            // The split focused the new pane in its tab: the focus goes
            // back without showing the tab or clearing its markers.
            s.layout.focus_in_tab(f);
        }
        self.after_change(sid, &new);
        Ok(Some(ControlMsg::ManageDone {
            session: sid,
            tab: Some(wire_tab(tab)),
            pane: Some(made),
            session_ended: !self.sessions.contains_key(&sid),
        }))
    }

    /// Moves a pane inside its session (a tab of its own, into another
    /// tab, swapped with a neighbour) through the intent a person's move
    /// gives, so attached clients see the same. The answer names the pane
    /// and the tab it is in afterwards. Its program keeps running; its id
    /// stays.
    fn manage_pane_move(
        &mut self,
        sid: SessionId,
        pane: PaneId,
        intent: Intent,
    ) -> Result<Option<ControlMsg>, (ErrorCode, String)> {
        let Some(s) = self.sessions.get(&sid) else {
            return Err((ErrorCode::NotFound, NO_SUCH_SESSION.into()));
        };
        if !s.layout.contains_pane(core_pane(pane)) {
            return Err((ErrorCode::NotFound, NO_SUCH_PANE.into()));
        }
        if let Intent::JoinPane { tab, beside, .. } = &intent {
            if s.layout.tab(core_tab(*tab)).is_none() {
                return Err((ErrorCode::NotFound, NO_SUCH_TAB.into()));
            }
            if let Some(b) = beside
                && !s.layout.contains_pane(core_pane(*b))
            {
                return Err((ErrorCode::NotFound, NO_SUCH_PANE.into()));
            }
        }
        self.apply_checked(sid, &intent)
            .map_err(|e| step_error(&e, NO_SUCH_PANE))?;
        let tab = self
            .sessions
            .get(&sid)
            .and_then(|s| s.layout.tab_of(core_pane(pane)))
            .map(wire_tab);
        Ok(Some(ControlMsg::ManageDone {
            session: sid,
            tab,
            pane: Some(pane),
            session_ended: !self.sessions.contains_key(&sid),
        }))
    }

    /// `NewSession2`.
    pub(super) fn new_session2(
        &mut self,
        conn: ConnId,
        name: Option<String>,
        launch: Launch,
        size: Option<Area>,
        on_exit: Option<PaneOnExit>,
    ) {
        if !self.manage_layout_or_refuse(conn) {
            return;
        }
        if size.is_some_and(|a| !((1..=4096).contains(&a.cols) && (1..=4096).contains(&a.rows))) {
            self.error(
                conn,
                ErrorCode::Invalid,
                "a size is 1 to 4096 columns and 1 to 4096 rows",
                ErrorAbout::Request,
            );
            return;
        }
        let Some((sid, name)) = self.start_session(conn, name, launch, size, None) else {
            return;
        };
        // The same as `resize-policy fixed:COLSxROWS` right after: the
        // session keeps that size whoever attaches.
        if let Some(a) = size {
            let _ = self.set_policy(
                sid,
                SizePolicy::Fixed {
                    cols: a.cols,
                    rows: a.rows,
                },
            );
        }
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.on_exit = on_exit;
        }
        if let Some(f) = &self.ports.files {
            f.set_on_exit(sid, on_exit);
        }
        self.persist_layout(sid);
        let first = self.sessions.get(&sid).and_then(|s| {
            let tab = s.layout.active_tab()?;
            let pane = s.layout.focused_pane()?;
            Some((wire_tab(tab), wire_pane(pane)))
        });
        match first {
            Some((tab, pane)) => {
                self.send(
                    conn,
                    ControlMsg::Created2 {
                        session: sid,
                        name,
                        tab,
                        pane,
                    },
                );
            }
            // Its program ended at once and the session with it.
            None => self.error(
                conn,
                ErrorCode::Failed,
                "the session ended as soon as it started",
                ErrorAbout::Request,
            ),
        }
    }

    /// `ForgetDormant`: only a dormant session; a live one is never a
    /// match, whatever its name.
    pub(super) fn forget_dormant(&mut self, conn: ConnId, target: &SessionTarget) {
        if !self.manage_layout_or_refuse(conn) {
            return;
        }
        let id = match target {
            SessionTarget::Id(id) => self.dormant.contains_key(id).then_some(*id),
            SessionTarget::Name(n) => match n.strip_prefix('=') {
                Some(exact) => self
                    .dormant
                    .values()
                    .find(|d| d.saved.doc.name == exact)
                    .map(crate::persist::DormantSession::id),
                None => self.dormant_target(target),
            },
            SessionTarget::MostRecent => None,
        };
        let Some(d) = id.and_then(|id| self.dormant.remove(&id)) else {
            self.error(
                conn,
                ErrorCode::NotFound,
                NO_SUCH_DORMANT,
                ErrorAbout::Request,
            );
            return;
        };
        let id = d.id();
        if let Some(p) = &self.ports.persist {
            p.session_ended(id);
        }
        self.access(
            Some(conn),
            AccessAction::Kill,
            Some(id),
            Some("dormant".into()),
        );
        self.send(
            conn,
            ControlMsg::ForgetDone {
                session: id,
                name: d.saved.doc.name,
            },
        );
    }

    // ------------------------------------------------------------ grace

    /// When the closes with a grace are looked at next.
    pub(super) fn manage_deadline(&self) -> Option<Instant> {
        if self.manage.reaps.is_empty() {
            return None;
        }
        let first = self.manage.reaps.iter().map(|r| r.deadline).min();
        match (self.manage.next_poll, first) {
            (Some(p), Some(d)) => Some(p.min(d)),
            (p, d) => p.or(d),
        }
    }

    /// Answers the closes whose panes' processes all ended, and ends what
    /// is left of those whose grace is over.
    pub(super) fn manage_timers(&mut self, now: Instant) {
        if self.manage.reaps.is_empty() {
            return;
        }
        let polled = self.manage.next_poll.is_none_or(|p| now >= p);
        if !polled && self.manage.reaps.iter().all(|r| now < r.deadline) {
            return;
        }
        let mut left = Vec::new();
        for r in std::mem::take(&mut self.manage.reaps) {
            match reap_step(&r.sessions, r.deadline, now) {
                Step::Answer => {
                    self.send(r.conn, r.answer);
                }
                Step::Wait => left.push(r),
            }
        }
        self.manage.reaps = left;
        self.manage.next_poll = (!self.manage.reaps.is_empty()).then(|| now + REAP_POLL);
    }
}

/// What a close names.
#[derive(Clone, Copy, Debug)]
enum Closing {
    Pane(PaneId),
    Tab(TabId),
    Session,
}

#[cfg(test)]
mod tests;
