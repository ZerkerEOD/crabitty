//! A window that is a session from its first frame (feature `CLIENT_ENV`):
//! the window's environment for the panes it asks for (`ClientEnv`), a
//! session made from a whole layout (`NewSessionLayout`), a tab that leaves
//! its session and becomes a session of its own (`BreakTab`), and a pane
//! that does the same (`BreakPane`, feature `MOVE_IN`), a free name
//! picked here rather than by a client that retries, and the exit status
//! of a session's last pane for its attached clients.
//!
//! Who may send what is decided here. The reader's tables already refuse
//! these kinds for a peer from another account and for a control
//! connection (`conn::guest_may_send_control`,
//! `conn::control_may_send_control`); the actor asks again before it gets
//! here.
//!
//! The environment a connection sent is held in memory only, with the
//! connection, and goes when it closes. A session keeps the environment of
//! the request that created it for the panes added to it on behalf of a
//! connection that sent none; it goes when the session ends.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crabitty_core::layout::{PaneId as CorePane, TabId as CoreTab, WindowId};
use crabitty_core::session_layout::{Effect, IntentError, MoveCtx, SessionLayout, WireIds};
use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::move_in::MoveOutcome;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_proto::text::NAME_MAX;
use crabitty_session_proto::window_session::{
    FREE_NAME_TRIES, check_env, check_preludes, clean_prelude, name_after,
};
use crabitty_session_transport::PeerKind;

use super::services::{BuildPane, SessionBuild};
use super::{Actor, now_ms, wire_pane};
use crate::msg::{AccessAction, ConnId};
use crate::panes::ClientEnv;
use crate::sessions;

/// The answer to a `ClientEnv` from a peer that may not send one.
pub(crate) const ENV_REFUSED: &str = "The session daemon takes a window's environment only from a window of its own account on this computer.";

/// The answer to a `ClientEnv` sent to a service that runs as root.
pub(crate) const ENV_ROOT_REFUSED: &str =
    "The session daemon runs as root and does not take a window's environment.";

/// What the actor keeps for windows that are sessions.
#[derive(Debug, Default)]
pub(crate) struct WinProto {
    /// The last environment each connection sent.
    conns: HashMap<ConnId, Arc<ClientEnv>>,
    /// The environment each session was created with.
    sessions: HashMap<SessionId, Arc<ClientEnv>>,
    /// While a request of this connection is carried out: the connection
    /// whose environment the panes started now get.
    asking: Option<ConnId>,
}

/// The daemon's ids for a client's document: a fresh tab and pane id from
/// the daemon's counters for every id the client used, so a document can
/// never name a pane or tab of another session.
#[derive(Default)]
struct FreshIds {
    panes: HashMap<u64, CorePane>,
    tabs: HashMap<u64, CoreTab>,
}

impl WireIds for FreshIds {
    fn pane(&mut self, w: u64) -> CorePane {
        *self.panes.entry(w).or_insert_with(CorePane::next)
    }
    fn tab(&mut self, w: u64) -> CoreTab {
        *self.tabs.entry(w).or_insert_with(CoreTab::next)
    }
    fn wire_pane(&self, p: CorePane) -> u64 {
        p.0
    }
    fn wire_tab(&self, t: CoreTab) -> u64 {
        t.0
    }
}

impl Actor {
    // ------------------------------------------------------ the environment

    /// `ClientEnv`.
    pub(super) fn client_env(&mut self, conn: ConnId, vars: Vec<(String, String)>) {
        if self.cfg.root {
            self.error(
                conn,
                ErrorCode::Forbidden,
                ENV_ROOT_REFUSED,
                ErrorAbout::Request,
            );
            return;
        }
        if !self.may_send_env(conn) {
            self.error(conn, ErrorCode::Forbidden, ENV_REFUSED, ErrorAbout::Request);
            return;
        }
        // The codec refused a message over a limit already; asked again,
        // so that no path to the actor goes around them.
        if let Err(e) = check_env(&vars) {
            let code = match e {
                crabitty_session_proto::ProtoError::TooLarge { .. } => ErrorCode::Limit,
                _ => ErrorCode::Invalid,
            };
            self.error(conn, code, &e.to_string(), ErrorAbout::Request);
            return;
        }
        self.win.conns.insert(conn, Arc::new(ClientEnv::new(vars)));
        self.send(conn, ControlMsg::Done);
    }

    /// A local connection of the service's own account that may manage:
    /// no peer from another account (root as a guest included), no paired
    /// device, no SSH bridge, no relay or dialled connection, no read-only
    /// attachment. A control connection never gets here.
    fn may_send_env(&self, conn: ConnId) -> bool {
        let Some(i) = self.conn_info(conn) else {
            return false;
        };
        i.peer.kind == PeerKind::Local
            && i.peer.device.is_none()
            && i.peer.admin
            && self.may_manage(conn)
    }

    /// The environment of a pane started now in `sid`: the asking
    /// connection's, else the one the session was created with, else
    /// `None` (the service's own). Always `None` for a service that runs
    /// as root.
    pub(super) fn pane_env(&self, sid: SessionId) -> Option<Arc<ClientEnv>> {
        if self.cfg.root {
            return None;
        }
        self.win
            .asking
            .and_then(|c| self.win.conns.get(&c))
            .or_else(|| self.win.sessions.get(&sid))
            .cloned()
    }

    /// Carries out a request of `conn` whose new panes get the connection's
    /// environment. With `creates`, a session the request made keeps that
    /// environment for later panes.
    pub(super) fn asked_by(&mut self, conn: ConnId, creates: bool, f: impl FnOnce(&mut Self)) {
        let before: Option<BTreeSet<SessionId>> =
            creates.then(|| self.sessions.keys().copied().collect());
        let outer = self.win.asking.replace(conn);
        f(self);
        self.win.asking = outer;
        if let Some(before) = before {
            let made: Vec<SessionId> = self
                .sessions
                .keys()
                .filter(|s| !before.contains(s))
                .copied()
                .collect();
            for sid in made {
                self.keep_env(conn, sid);
            }
        }
    }

    /// `sid` keeps the environment `conn` sent, if it sent one.
    fn keep_env(&mut self, conn: ConnId, sid: SessionId) {
        if self.cfg.root {
            return;
        }
        if let Some(e) = self.win.conns.get(&conn).cloned() {
            self.win.sessions.insert(sid, e);
        }
    }

    /// The connection closed: its environment goes.
    pub(super) fn win_conn_closed(&mut self, conn: ConnId) {
        self.win.conns.remove(&conn);
    }

    /// The session ended: its environment goes.
    pub(super) fn win_session_ended(&mut self, sid: SessionId) {
        self.win.sessions.remove(&sid);
    }

    // --------------------------------------------------------------- names

    /// The name of a new session: `name` when it is free; with
    /// `free_name`, the first free one after it (`name-2`, `name-3`, …,
    /// skipping dormant sessions' names too); without a name, the lowest
    /// free number.
    pub(super) fn choose_name(
        &self,
        name: Option<String>,
        free_name: bool,
    ) -> Result<String, (ErrorCode, String)> {
        let Some(name) = name else {
            return Ok(sessions::pick_name(&|n| self.name_in_use(n)));
        };
        sessions::validate_name(&name).map_err(|m| (ErrorCode::Invalid, m))?;
        let taken = |n: &str| {
            self.name_in_use(n)
                || (free_name && self.dormant.values().any(|d| d.saved.doc.name == n))
        };
        if !taken(&name) {
            return Ok(name);
        }
        if !free_name {
            return Err((
                ErrorCode::Exists,
                format!("a session named {name:?} exists"),
            ));
        }
        let mut next = name.clone();
        for _ in 0..FREE_NAME_TRIES {
            next = name_after(&next, NAME_MAX);
            if sessions::validate_name(&next).is_ok() && !taken(&next) {
                return Ok(next);
            }
        }
        Err((
            ErrorCode::Exists,
            format!("no free session name was found after {name:?}"),
        ))
    }

    /// A session id from the one counter every id of this process comes
    /// from, never one in use by a running or dormant session.
    fn fresh_session_id(&self) -> SessionId {
        loop {
            let id = SessionId(WindowId::next().0);
            if !self.sessions.contains_key(&id) && !self.dormant.contains_key(&id) {
                break id;
            }
        }
    }

    // ------------------------------------------------- a session from a layout

    /// `NewSessionLayout`, and `NewSessionLayout2` with `preludes`: what
    /// each pane shows above its first prompt, of which only text and
    /// colours are written (`window_session::clean_prelude`), parsed
    /// before its program's first output.
    pub(super) fn new_session_layout(
        &mut self,
        conn: ConnId,
        mut layout: LayoutDoc,
        name: Option<String>,
        free_name: bool,
        launches: Vec<Launch>,
        preludes: Option<Vec<Vec<u8>>>,
    ) {
        let refuse = |a: &Self, code: ErrorCode, m: &str| {
            a.error(conn, code, m, ErrorAbout::Request);
        };
        // The connections it sent for this layout (`LayoutRemotes`).
        let remotes = self.pending_layout_remotes(conn);
        if !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        if launches.len() != layout.panes.len() {
            refuse(
                self,
                ErrorCode::Invalid,
                "a session from a layout needs one launch for each of its panes",
            );
            return;
        }
        let preludes = match preludes {
            None => vec![Vec::new(); launches.len()],
            Some(p) if p.len() == launches.len() && check_preludes(&p).is_ok() => {
                p.iter().map(|b| clean_prelude(b)).collect()
            }
            Some(_) => {
                refuse(
                    self,
                    ErrorCode::Invalid,
                    "a session from a layout needs one prelude for each of its panes",
                );
                return;
            }
        };
        let name = match self.choose_name(name, free_name) {
            Ok(n) => n,
            Err((code, m)) => {
                refuse(self, code, &m);
                return;
            }
        };
        // The request's name names the session; the document's is not
        // used.
        layout.name.clone_from(&name);
        if let Err(e) = layout.validate(&Limits::default()) {
            refuse(
                self,
                ErrorCode::Invalid,
                &format!("the layout cannot be used: {e}"),
            );
            return;
        }
        let mut ids = FreshIds::default();
        let built = match SessionLayout::from_doc(&layout, &mut ids) {
            Ok(l) => l,
            Err(_) => {
                refuse(
                    self,
                    ErrorCode::Invalid,
                    "the layout cannot be used: it is not consistent",
                );
                return;
            }
        };
        let limits = self.cfg.limits;
        if let Err(e) = limits
            .check_new_session(self.session_count(), self.pane_count())
            .and_then(|()| limits.check_new_panes(0, self.pane_count(), layout.panes.len()))
            .and_then(|()| limits.check_new_tab(layout.tabs.len().saturating_sub(1)))
        {
            refuse(self, ErrorCode::Limit, &e.to_string());
            return;
        }
        let sid = self.fresh_session_id();
        let panes: Vec<CorePane> = layout.panes.iter().map(|f| ids.pane(f.pane.0)).collect();
        let tabs: Vec<TabId> = layout
            .tabs
            .iter()
            .map(|t| TabId(ids.tab(t.id.0).0))
            .collect();
        let now = now_ms();
        // The panes that are connections (`LayoutRemotes`), by their new
        // ids.
        let wire_ids: Vec<PaneId> = panes.iter().map(|p| wire_pane(*p)).collect();
        self.set_pane_remotes(remotes, &wire_ids);
        let outer = self.win.asking.replace(conn);
        self.build_session(SessionBuild {
            id: sid,
            name: name.clone(),
            layout: built,
            policy: layout.policy,
            cols: layout.cols,
            rows: layout.rows,
            created_ms: now,
            active_ms: Some(now),
            panes: panes
                .iter()
                .zip(launches)
                .zip(preludes)
                .map(|((p, launch), prelude)| BuildPane {
                    pane: *p,
                    launch,
                    prelude,
                })
                .collect(),
            seed: false,
            on_exit: None,
            rev: 1,
        });
        self.win.asking = outer;
        self.pane_remotes.clear();
        self.keep_env(conn, sid);
        self.persist_layout(sid);
        self.publish_view();
        self.raise_session_created(sid, false);
        self.access(
            Some(conn),
            AccessAction::New,
            Some(sid),
            Some("layout".into()),
        );
        self.send(
            conn,
            ControlMsg::SessionBuilt {
                session: sid,
                name,
                tabs,
                panes: panes.into_iter().map(wire_pane).collect(),
            },
        );
    }

    // ------------------------------------------------------ a tab leaves

    /// `BreakTab`: the tab leaves the session `conn` is attached to and
    /// becomes a session of its own; its panes keep running with their ids,
    /// instances and scrollback. The tab is taken out of the old layout as
    /// a move takes it (`SessionLayout::take_tab`), which ends no pane: the
    /// last tab of a session with parked panes is refused (they would be
    /// left without a tab), and the last tab of a session without leaves it
    /// empty, so that it ends with nothing to end.
    pub(super) fn break_tab(
        &mut self,
        conn: ConnId,
        tab: TabId,
        name: Option<String>,
        free_name: bool,
    ) {
        let refuse = |a: &Self, code: ErrorCode, m: &str| {
            a.error(conn, code, m, ErrorAbout::Request);
        };
        let Some(cid) = self.attached_client(conn) else {
            refuse(
                self,
                ErrorCode::Invalid,
                "a tab can leave only the session this connection is attached to",
            );
            return;
        };
        let Some(slot) = self.clients.get(&cid) else {
            return;
        };
        // A guest cannot create a session (and its kind lists refuse this
        // before it gets here); a read-only client cannot change a layout.
        if slot.guest || !slot.read_write() || !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        let old = slot.session;
        if self.tmux.contains_key(&old) {
            refuse(
                self,
                ErrorCode::Unsupported,
                "a tab of a tmux session cannot become a session of its own",
            );
            return;
        }
        let Some(s) = self.sessions.get(&old) else {
            return;
        };
        // What stays in the old session, worked on a copy: the tab comes
        // out as a move takes it, never by closing it.
        let mut remaining = s.layout.clone();
        let geometry = MoveCtx {
            now_ms: now_ms(),
            cols: s.size.cols,
            rows: s.size.rows,
        };
        let out = remaining.take_tab(CoreTab(tab.0), geometry);
        let (tab_out, old_fx) = match out {
            Err(IntentError::Refused(why) | IntentError::NeedsConfirm(why)) => {
                // The last tab while panes are parked: it may not leave.
                refuse(self, ErrorCode::Invalid, &why);
                return;
            }
            Err(IntentError::Stale) => {
                refuse(self, ErrorCode::NotFound, "no such tab in this session");
                return;
            }
            Ok(found) => found,
        };
        let moved = tab_out.panes();
        let (policy, size) = (s.policy, s.size);
        // The tab's panes keep what their session said they do at their
        // end.
        let on_exit = s.on_exit;
        let name = match self.choose_name(name, free_name) {
            Ok(n) => n,
            Err((code, m)) => {
                refuse(self, code, &m);
                return;
            }
        };
        if let Err(e) = self
            .cfg
            .limits
            .check_new_session(self.session_count(), self.pane_count())
        {
            refuse(self, ErrorCode::Limit, &e.to_string());
            return;
        }
        // The new session: the tab as it was, its panes' records and jobs,
        // under this daemon's rules.
        let rules = self.cfg.limits.layout_rules(self.cfg.rules);
        let mut own = SessionLayout::from_moved_tab(tab_out);
        own.set_rules(rules);
        let sid = self.split_off(
            old,
            remaining,
            name.clone(),
            own,
            policy,
            size,
            on_exit,
            &moved,
        );
        // The answer first: the old session may end below, and with it this
        // connection's attachment.
        let panes = moved.iter().map(|p| wire_pane(*p)).collect();
        self.send(
            conn,
            ControlMsg::SessionBuilt {
                session: sid,
                name,
                tabs: vec![tab],
                panes,
            },
        );
        self.access(Some(conn), AccessAction::New, Some(sid), Some("tab".into()));
        self.split_off_done(old, sid, old_fx, &moved);
    }

    // ------------------------------------------------------ a pane leaves

    /// `BreakPane`: the pane leaves its session and becomes a session of
    /// its own, with one tab; it keeps running with its id, instance and
    /// scrollback. On an attached connection the pane must be of the
    /// session it is attached to, which it may write to (as `BreakTab`);
    /// on a connection attached to nothing (the command line's management
    /// connection) the session is the pane's own and the connection must
    /// be one that may manage. Every answer is `MovedIn`; a break never
    /// asks a question.
    pub(super) fn break_pane(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        name: Option<String>,
        free_name: bool,
    ) {
        match self.break_pane_inner(conn, pane, name, free_name) {
            Ok((sid, name, tab, source_ended, old, src_fx, moved)) => {
                self.send(
                    conn,
                    ControlMsg::MovedIn {
                        call,
                        outcome: MoveOutcome::Done {
                            session: sid,
                            name,
                            tabs: vec![tab],
                            panes: vec![pane],
                            source_ended,
                        },
                    },
                );
                self.access(
                    Some(conn),
                    AccessAction::New,
                    Some(sid),
                    Some("pane".into()),
                );
                self.split_off_done(old, sid, src_fx, &moved);
            }
            Err(outcome) => {
                self.send(conn, ControlMsg::MovedIn { call, outcome });
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn break_pane_inner(
        &mut self,
        conn: ConnId,
        pane: PaneId,
        name: Option<String>,
        free_name: bool,
    ) -> Result<
        (
            SessionId,
            String,
            TabId,
            bool,
            SessionId,
            Vec<Effect>,
            Vec<CorePane>,
        ),
        MoveOutcome,
    > {
        use super::movein::{
            GUEST, NO_PANE, NOT_ADMIN, READ_ONLY, layout_refusal, refused, sentence,
        };
        if self.is_guest(conn) {
            return Err(refused(ErrorCode::Forbidden, GUEST));
        }
        if self.on_control_side(conn) {
            return Err(refused(ErrorCode::Forbidden, crate::conn::CONTROL_REFUSED));
        }
        let cp = CorePane(pane.0);
        let old = match self
            .attached_client(conn)
            .and_then(|c| self.clients.get(&c))
        {
            // A window or the terminal client: its own session, written to.
            Some(slot) => {
                if slot.guest {
                    return Err(refused(ErrorCode::Forbidden, GUEST));
                }
                if !slot.read_write() || !self.may_write(conn) {
                    return Err(refused(ErrorCode::Forbidden, READ_ONLY));
                }
                let sid = slot.session;
                if !self
                    .sessions
                    .get(&sid)
                    .is_some_and(|s| s.layout.contains_pane(cp))
                {
                    return Err(refused(
                        ErrorCode::NotFound,
                        "There is no such pane in this session.",
                    ));
                }
                sid
            }
            // A management connection: the pane's own session, managed.
            None => {
                if !self.may_write(conn) {
                    return Err(refused(ErrorCode::Forbidden, READ_ONLY));
                }
                if !self.may_manage(conn) {
                    return Err(refused(ErrorCode::Forbidden, NOT_ADMIN));
                }
                self.panes
                    .get(&pane)
                    .and_then(|st| st.session)
                    .filter(|sid| {
                        self.sessions
                            .get(sid)
                            .is_some_and(|s| s.layout.contains_pane(cp))
                    })
                    .ok_or_else(|| refused(ErrorCode::NotFound, NO_PANE))?
            }
        };
        if self.tmux.contains_key(&old) {
            return Err(refused(
                ErrorCode::Unsupported,
                "A pane of a tmux session cannot become a session of its own.",
            ));
        }
        let Some(s) = self.sessions.get(&old) else {
            return Err(refused(ErrorCode::NotFound, NO_PANE));
        };
        let mut src = s.layout.clone();
        let cx = MoveCtx {
            cols: s.size.cols,
            rows: s.size.rows,
            now_ms: now_ms(),
        };
        let (policy, size, on_exit) = (s.policy, s.size, s.on_exit);
        let (taken, src_fx) = src.take_pane(cp, cx).map_err(layout_refusal)?;
        let name = self
            .choose_name(name, free_name)
            .map_err(|(code, m)| refused(code, &sentence(&m)))?;
        if let Err(e) = self
            .cfg
            .limits
            .check_new_session(self.session_count(), self.pane_count())
        {
            return Err(refused(ErrorCode::Limit, &sentence(&e.to_string())));
        }
        let tab = CoreTab::next();
        let mut layout = SessionLayout::from_moved_pane(taken, tab);
        layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
        let source_ended = src.is_empty();
        let moved = vec![cp];
        let sid = self.split_off(
            old,
            src,
            name.clone(),
            layout,
            policy,
            size,
            on_exit,
            &moved,
        );
        Ok((sid, name, TabId(tab.0), source_ended, old, src_fx, moved))
    }

    /// The common part of a tab or a pane that leaves `old` as a session
    /// of its own: `old` takes its layout `src` without them, the new
    /// session is made from `layout` with `old`'s size, size policy, end
    /// rule and environment, and every moved pane is moved
    /// ([`Actor::pane_moved`]). Returns the new session's id. Nobody is
    /// attached to it until somebody attaches.
    #[allow(clippy::too_many_arguments)]
    fn split_off(
        &mut self,
        old: SessionId,
        src: SessionLayout,
        name: String,
        layout: SessionLayout,
        policy: crabitty_session_proto::intent::SizePolicy,
        size: crabitty_core::session_layout::SessionSize,
        on_exit: Option<crabitty_session_proto::automation::PaneOnExit>,
        moved: &[CorePane],
    ) -> SessionId {
        if let Some(s) = self.sessions.get_mut(&old) {
            s.layout = src;
        }
        let sid = self.fresh_session_id();
        let now = now_ms();
        self.recent += 1;
        self.sessions.insert(
            sid,
            sessions::Session {
                id: sid,
                name,
                created_ms: now,
                last_attached_ms: None,
                active_ms: Some(now),
                pane_floor_ms: 0,
                recent: self.recent,
                layout,
                policy,
                size,
                rev: 1,
                clients: BTreeSet::new(),
                on_exit,
            },
        );
        if let Some(f) = &self.ports.files {
            f.set_on_exit(sid, on_exit);
        }
        for p in moved {
            self.pane_moved(old, sid, wire_pane(*p));
        }
        if let Some(e) = self.win.sessions.get(&old).cloned() {
            self.win.sessions.insert(sid, e);
        }
        sid
    }

    /// After [`Actor::split_off`] and the answer: the old session's clients
    /// see what left (and the session end when it was its last, with no
    /// pane to end), the new session's panes get their sizes, and the bus,
    /// persistence and the plugins' view learn the new session.
    fn split_off_done(
        &mut self,
        old: SessionId,
        sid: SessionId,
        src_fx: Vec<Effect>,
        moved: &[CorePane],
    ) {
        let new = self.carry_out(old, src_fx);
        self.after_change(old, &new);
        let resize = self
            .sessions
            .get(&sid)
            .map_or_else(Vec::new, |s| s.layout.resize_all(s.size.cols, s.size.rows));
        self.carry_out(sid, resize);
        for p in moved {
            self.bus_pane(wire_pane(*p));
        }
        self.persist_layout(sid);
        self.publish_view();
        self.raise_session_created(sid, false);
    }

    // -------------------------------------------------- the last shell exits

    /// Before the only pane of a session closes because its program ended:
    /// one document that still holds the pane with its exit, so that every
    /// attached client learns the status (`LayoutUpdate`,
    /// `PaneFacts.exited`); the session then ends.
    pub(super) fn announce_last_exit(&mut self, sid: SessionId) {
        let Some(s) = self.sessions.get_mut(&sid) else {
            return;
        };
        if s.layout.pane_ids().len() != 1 {
            return;
        }
        s.rev += 1;
        if let Some(doc) = self.doc(sid) {
            self.broadcast(sid, &ControlMsg::LayoutUpdate { doc });
        }
    }
}

#[cfg(test)]
mod tests;
