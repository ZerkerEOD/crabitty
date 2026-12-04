//! `WhereAmI`: which pane of which session the asking process runs in.
//!
//! A shell the daemon started carries the session variables, and the
//! command line reads them. A shell a window handed over was started by
//! the window and has none, so the command line asks here instead.
//!
//! This is a guard against confusion (attaching a session inside one of
//! its own panes), not a security boundary: any process of the same user
//! may attach any session anyway, and a process can leave its pane's
//! process tree whenever it likes. Nothing may be allowed or refused on
//! the strength of this answer.

use std::collections::HashMap;

use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_transport::PeerKind;

use super::Actor;
use crate::msg::ConnId;
use crate::plugins::verify::{ProcFs, ProcTree, nearest};

impl Actor {
    /// Answers `WhereAmI` with `Here` or `Nowhere`.
    pub(super) fn where_am_i(&self, conn: ConnId) {
        let answer = match self.pane_of_peer(conn, &ProcFs) {
            Some((session, pane)) => ControlMsg::Here { session, pane },
            None => ControlMsg::Nowhere,
        };
        self.send(conn, answer);
    }

    /// The pane whose program is the peer of `conn` or the nearest
    /// ancestor of that peer, with its session.
    ///
    /// Only for a peer on the local socket. Its process id is the one the
    /// kernel reported for the socket's other end when the connection was
    /// accepted (`SO_PEERCRED`); the request carries none, so a client
    /// cannot name another process. A peer that came in through the stdio
    /// bridge, TLS or the broker is not a process of this machine's tree
    /// as far as the daemon can tell, and a platform with neither `/proc`
    /// nor a process table this build reads (Linux's `/proc`, macOS's
    /// process table) gives no parent to read: both get no pane.
    ///
    /// The walk runs on the actor's thread because it is cheap and
    /// bounded: one pass up the parent chain, at most
    /// [`crate::plugins::verify::MAX_STEPS`] reads of at most
    /// [`crate::plugins::verify::MAX_STAT`] + 1 bytes each, from files the
    /// kernel fills from its own memory (no disk, no other process to wait
    /// for), and one look at the pane table. `TmuxPane` does the same
    /// reads here.
    fn pane_of_peer(&self, conn: ConnId, tree: &dyn ProcTree) -> Option<(SessionId, PaneId)> {
        let peer = self.h.port(conn)?.peer;
        if peer.kind != PeerKind::Local {
            return None;
        }
        let caller = peer.pid?;
        // Panes the daemon started and panes a window handed over alike:
        // every pane of a session whose program still runs. An ended
        // program's process id may belong to another process by now.
        let programs: HashMap<u32, (SessionId, PaneId)> = self
            .panes
            .iter()
            .filter(|(_, state)| state.exited.is_none())
            .filter_map(|(pane, state)| {
                let session = state.session?;
                let pid = self.h.panes().get(*pane)?.pid()?;
                Some((pid, (session, *pane)))
            })
            .collect();
        nearest(tree, caller, |pid| programs.get(&pid).copied())
    }
}
