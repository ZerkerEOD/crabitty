//! The overview (feature `OVERVIEW`; remote-sessions 28): the tree of the
//! sessions a connection may list (`TreeRequest`, answered `SessionTree`),
//! and the visible screens of one pane without attaching (`PanePeek`,
//! answered `PanePeeked`).
//!
//! A connection that negotiated `SHOWN` is sent `SessionShown` right after
//! each `SessionTree` (`shown.rs`).
//!
//! Both are answered within the connection's scope, by the filter
//! `ListSessions` applies: every session for the owner's connections, the
//! sessions a peer from another account was given for that peer. Nobody is
//! asked. A control connection never gets here (its list refuses both).
//!
//! A peek is not an attachment. It takes the pane's state the way a
//! mirror's first snapshot does (`stream::snapshot_message` in screen mode,
//! no history rows): under the pane's engine lock it saves the engine's
//! state and reads the ring's head. It changes nothing: no client slot, no
//! roster entry, no attach time, no activity, no damage taken, no stream of
//! an attached client moved. The blobs of images on the screen are not
//! sent.
//!
//! The rates (2 trees and 10 peeks a second per connection) are applied by
//! the connection's reader (`conn.rs`), before a request reaches the actor.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::{LayoutDoc, PaneFacts};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, SessionInfo, SnapshotMode};
use crabitty_session_proto::overview::{
    PEEK_CONTAINER_MAX, TREE_BYTES_MAX, TreePane, TreeSession, TreeTab,
};
use crabitty_session_proto::{Limits, ProtoError};

use super::{Actor, core_pane};
use crate::msg::{AccessAction, ConnId};
use crate::sessions::Session;

/// A guest's peeks of one pane on one connection are written to the access
/// log at most this often.
pub(super) const PEEK_LOG_EVERY: Duration = Duration::from_secs(60);

/// The answer to a peek of a pane the connection may not see, whatever the
/// reason (no such session, a session outside its scope, a dormant session,
/// a pane of another session): one text, so that a guest cannot tell them
/// apart.
pub(crate) const NO_SUCH_PANE: &str = "no such pane in that session";
/// The answer to a peek of a screen over the cap.
pub(crate) const TOO_LARGE: &str = "the pane's screen is too large to preview";
/// The answer to a peek of a pane whose screen could not be read.
pub(crate) const UNREADABLE: &str = "the pane's screen could not be read";
/// The answer to a request of a connection that did not negotiate the bit
/// (its reader refuses the kind before it gets here).
const NOT_NEGOTIATED: &str = "the overview was not negotiated";

/// When each guest connection's peek of each pane was last written to the
/// access log. Entries older than [`PEEK_LOG_EVERY`] are dropped at the
/// next peek, so the map holds at most what was peeked in the last minute.
#[derive(Debug, Default)]
pub(super) struct PeekLog {
    written: HashMap<(ConnId, PaneId), Instant>,
}

impl PeekLog {
    /// Whether a peek of `pane` by `conn` at `now` is to be written: the
    /// first one, and the first one after [`PEEK_LOG_EVERY`] since the
    /// last record.
    pub(super) fn due(&mut self, conn: ConnId, pane: PaneId, now: Instant) -> bool {
        self.written
            .retain(|_, at| now.saturating_duration_since(*at) < PEEK_LOG_EVERY);
        if self.written.contains_key(&(conn, pane)) {
            return false;
        }
        self.written.insert((conn, pane), now);
        true
    }
}

/// A session's tree from its layout document: tabs in order with their
/// names and the active one, each tab's panes in tree order with the tab's
/// focus, the tray as the parked panes. `pane` gives what the document does
/// not know of a pane (its facts, when the document has them, and whether
/// it is its tab's focused pane).
pub(super) fn tree_of_doc(
    info: SessionInfo,
    doc: &LayoutDoc,
    pane: &dyn Fn(PaneId, Option<&PaneFacts>, bool) -> TreePane,
) -> TreeSession {
    let facts: HashMap<PaneId, &PaneFacts> = doc.panes.iter().map(|f| (f.pane, f)).collect();
    let tabs = doc
        .tabs
        .iter()
        .map(|t| TreeTab {
            tab: t.id,
            name: t.name.clone(),
            active: t.id == doc.active_tab,
            panes: t
                .root
                .panes()
                .into_iter()
                .map(|p| pane(p, facts.get(&p).copied(), p == t.focused))
                .collect(),
        })
        .collect();
    let parked = doc
        .tray
        .iter()
        .map(|c| {
            let mut p = pane(c.pane, facts.get(&c.pane).copied(), false);
            if p.title.is_empty() {
                p.title.clone_from(&c.title);
            }
            p
        })
        .collect();
    let mut s = TreeSession { info, tabs, parked };
    s.sanitize();
    s
}

/// What a dormant session's saved document says of a pane: its program and
/// whether it ended; nothing that only a running pane knows.
pub(super) fn dormant_pane(p: PaneId, f: Option<&PaneFacts>, focused: bool) -> TreePane {
    TreePane {
        pane: p,
        title: String::new(),
        cwd: None,
        program: f.map(|f| f.program.clone()).unwrap_or_default(),
        cols: 0,
        rows: 0,
        focused,
        running: None,
        exited: f.is_some_and(|f| f.exited.is_some()),
        command_since_ms: None,
    }
}

/// The tree within `max` encoded bytes, and whether anything was left out:
/// the dormant sessions first, then every pane's folder and program name,
/// then whole sessions from the end of the list.
pub(super) fn fit(mut sessions: Vec<TreeSession>, max: usize) -> (Vec<TreeSession>, bool) {
    let len = |s: &[TreeSession]| crabitty_session_proto::overview::tree_body_len(s, true);
    if len(&sessions) <= max {
        return (sessions, false);
    }
    sessions.retain(|s| !s.info.dormant);
    if len(&sessions) <= max {
        return (sessions, true);
    }
    for s in &mut sessions {
        for p in s.panes_mut() {
            p.cwd = None;
            p.program.clear();
        }
    }
    // Each session's own bytes, so that the last resort measures once.
    let each: Vec<usize> = sessions
        .iter()
        .map(|s| postcard::to_stdvec(s).map_or(usize::MAX, |v| v.len()))
        .collect();
    // The sessions, their count's varint and the flag.
    let total = |n: usize| {
        let count = (usize::BITS - n.leading_zeros()).div_ceil(7).max(1) as usize;
        each[..n]
            .iter()
            .fold(count + 1, |a, b| a.saturating_add(*b))
    };
    while !sessions.is_empty() && total(sessions.len()) > max {
        sessions.pop();
    }
    (sessions, true)
}

impl Actor {
    fn overview_negotiated(&self, conn: ConnId) -> bool {
        let yes = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::OVERVIEW != 0);
        if !yes {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NOT_NEGOTIATED,
                ErrorAbout::Request,
            );
        }
        yes
    }

    /// Whether `conn` may see the live session `s`: every one for the
    /// owner's connections, the ones of its scope for a guest.
    pub(super) fn overview_sees(&self, conn: ConnId, s: &Session) -> bool {
        self.guest_scope(conn)
            .as_ref()
            .is_none_or(|scope| self.in_guest_scope(scope, s))
    }

    /// A live session's `ls` entry, exactly as `ListSessions` builds it.
    pub(super) fn overview_info(&self, s: &Session) -> SessionInfo {
        let mut i = s.info(self.connected_clients(s.id));
        i.tmux = self.tmux.contains_key(&s.id);
        self.idle_facts(s.id, &mut i);
        i
    }

    /// What the daemon knows of a live pane.
    pub(super) fn overview_pane(
        &self,
        p: PaneId,
        f: Option<&PaneFacts>,
        focused: bool,
    ) -> TreePane {
        let st = self.panes.get(&p);
        let (cols, rows) = self.h.panes().get(p).map_or((0, 0), |h| h.size());
        TreePane {
            pane: p,
            title: st.map(|s| s.title.clone()).unwrap_or_default(),
            cwd: st
                .and_then(|s| s.cwd.as_ref())
                .map(|c| c.to_string_lossy().into_owned()),
            program: f.map(|f| f.program.clone()).unwrap_or_default(),
            cols,
            rows,
            focused,
            running: Some(self.pane_running(p)),
            exited: f.is_some_and(|f| f.exited.is_some()) || st.is_some_and(|s| s.failed),
            command_since_ms: st.and_then(|s| s.command_since_ms),
        }
    }

    /// `TreeRequest`: the sessions `conn` may list, live ones first, then
    /// (asked for, and never for a guest) the dormant ones; cut to the cap.
    pub(super) fn tree_request(&mut self, conn: ConnId, dormant: bool) {
        if !self.overview_negotiated(conn) {
            return;
        }
        let mut sessions: Vec<TreeSession> = Vec::new();
        for s in self.sessions.values() {
            if !self.overview_sees(conn, s) {
                continue;
            }
            let Some(doc) = self.doc(s.id) else { continue };
            let info = self.overview_info(s);
            sessions.push(tree_of_doc(info, &doc, &|p, f, focused| {
                self.overview_pane(p, f, focused)
            }));
        }
        if dormant && self.guest_scope(conn).is_none() {
            for d in self.dormant.values() {
                sessions.push(tree_of_doc(d.info(), &d.saved.doc, &dormant_pane));
            }
        }
        let (sessions, truncated) = fit(sessions, TREE_BYTES_MAX);
        // Who shows them follows at once (feature `SHOWN`): the live
        // sessions the tree holds, in its order.
        let live: Vec<SessionId> = sessions
            .iter()
            .filter(|s| !s.info.dormant)
            .map(|s| s.info.id)
            .collect();
        self.send(
            conn,
            ControlMsg::SessionTree {
                sessions,
                truncated,
            },
        );
        self.send_shown(conn, &live);
    }

    /// `PanePeek`: the visible screens of `pane` of `session`, when `conn`
    /// may see that session and the pane is one of its own (a parked one
    /// included).
    pub(super) fn pane_peek(&mut self, conn: ConnId, call: u32, session: SessionId, pane: PaneId) {
        if !self.overview_negotiated(conn) {
            return;
        }
        let about = ErrorAbout::Pane(pane);
        let found = self
            .sessions
            .get(&session)
            .filter(|s| self.overview_sees(conn, s))
            .is_some_and(|s| s.layout.contains_pane(core_pane(pane)));
        let handle = if found {
            self.h.panes().get(pane)
        } else {
            None
        };
        let Some(h) = handle else {
            self.error(conn, ErrorCode::NotFound, NO_SUCH_PANE, about);
            return;
        };
        let Some(source) = h.stream_source() else {
            // Every daemon pane has a ring; panes built for tests may not.
            self.error(conn, ErrorCode::Failed, UNREADABLE, about);
            return;
        };
        let version = self
            .conn_info(conn)
            .map_or(crabitty_vt_core::snapshot::SAVED_STATE_VERSION, |i| {
                i.saved_state_version
            });
        let limits = Limits {
            snapshot_bytes: PEEK_CONTAINER_MAX,
            ..Limits::default()
        };
        let peeked = crate::stream::snapshot_message(
            pane,
            source.as_ref(),
            SnapshotMode::Screens,
            0,
            version,
            0,
            &limits,
        );
        let (instance, container) = match peeked {
            // The blobs of the images it names are left behind: a peek
            // sends no image.
            Ok((
                crabitty_session_proto::msg::StreamMsg::Snapshot {
                    instance,
                    container,
                    ..
                },
                _blobs,
                _,
            )) => (instance, container),
            Err(ProtoError::TooLarge { .. }) => {
                self.error(conn, ErrorCode::Limit, TOO_LARGE, about);
                return;
            }
            _ => {
                self.error(conn, ErrorCode::Failed, UNREADABLE, about);
                return;
            }
        };
        if self.is_guest(conn) && self.ov.peeks.due(conn, pane, Instant::now()) {
            let label = self.guest_label(conn).unwrap_or_default();
            self.access(
                Some(conn),
                AccessAction::Peek,
                Some(session),
                Some(format!("{label}: pane {}", pane.0)),
            );
        }
        let (cols, rows) = h.size();
        self.send(
            conn,
            ControlMsg::PanePeeked {
                call,
                pane,
                instance,
                cols,
                rows,
                container,
            },
        );
    }
}

/// The actor's state for the overview.
#[derive(Debug, Default)]
pub(super) struct Overview {
    /// When guests' peeks were last written to the access log.
    pub(super) peeks: PeekLog,
}

#[cfg(test)]
mod tests;
