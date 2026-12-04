//! A window that is a session from its first frame (feature `CLIENT_ENV`):
//! the window's environment for the panes it asks for (`ClientEnv`), a
//! session made from a whole layout (`NewSessionLayout`), a tab that leaves
//! its session and becomes a session of its own (`BreakTab`), a free name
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
use crabitty_core::session_layout::{Effect, SessionLayout, WireIds};
use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::{SessionId, TabId};
use crabitty_session_proto::intent::{Intent, Launch};
use crabitty_session_proto::layout::LayoutDoc;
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
pub(crate) const ENV_REFUSED: &str = "The background session service takes a window's environment only from a window of its own account on this computer.";

/// The answer to a `ClientEnv` sent to a service that runs as root.
pub(crate) const ENV_ROOT_REFUSED: &str =
    "The background session service runs as root and does not take a window's environment.";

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
        });
        self.win.asking = outer;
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
    /// instances and scrollback.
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
        let ct = CoreTab(tab.0);
        let Some(t) = s.layout.tab(ct) else {
            refuse(self, ErrorCode::NotFound, "no such tab in this session");
            return;
        };
        let tree = t.tree().clone();
        let tab_name = t.name().map(str::to_owned);
        let moved: Vec<CorePane> = tree.panes();
        let records: Vec<_> = moved
            .iter()
            .map(|p| {
                (
                    *p,
                    s.layout.pane_record(*p).cloned(),
                    s.layout.jobs(*p).cloned(),
                )
            })
            .collect();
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
        // The old session loses the tab as closing it would take it, with
        // no pane of it ended.
        let fx = match self.apply_layout(
            old,
            &Intent::CloseTab {
                tab,
                confirmed: true,
            },
        ) {
            Ok(fx) => fx,
            Err(_) => {
                refuse(self, ErrorCode::NotFound, "no such tab in this session");
                return;
            }
        };
        let fx: Vec<Effect> = fx
            .into_iter()
            .filter(|e| !matches!(e, Effect::End { pane } if moved.contains(pane)))
            .collect();
        // The new session: the tab as it was, its panes' records and jobs.
        let mut layout = SessionLayout::from_tab(ct, tab_name, tree);
        layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
        for (p, rec, jobs) in records {
            if let Some(r) = rec {
                layout.set_profile(p, r.profile);
                let _ = layout.set_monitor(p, r.monitor_activity, r.monitor_silence_s);
            }
            if let Some(j) = jobs {
                layout.set_jobs(p, j);
            }
        }
        let sid = self.fresh_session_id();
        let resize = layout.resize_all(size.cols, size.rows);
        let now = now_ms();
        self.recent += 1;
        self.sessions.insert(
            sid,
            sessions::Session {
                id: sid,
                name: name.clone(),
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
        for p in &moved {
            let w = wire_pane(*p);
            if let Some(st) = self.panes.get_mut(&w) {
                st.session = Some(sid);
            }
            // What the old session saved for the pane is not its any more;
            // a control call waiting on it in the old session ends.
            if self.stop.is_none()
                && let Some(per) = &self.ports.persist
            {
                per.pane_closed(old, w);
            }
            self.calls_pane_ended(w, true);
            if let Some(f) = self.focus.get_mut(&old) {
                f.forget(w);
            }
        }
        if let Some(e) = self.win.sessions.get(&old).cloned() {
            self.win.sessions.insert(sid, e);
        }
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
        // The old session's clients see the tab go (and the session end
        // when it was its last).
        let new = self.carry_out(old, fx);
        self.after_change(old, &new);
        self.carry_out(sid, resize);
        for p in &moved {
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
