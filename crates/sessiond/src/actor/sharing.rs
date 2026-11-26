//! The actor's side of sharing with other accounts: the list in force,
//! what a change of it does to connections that are already in, the
//! guests' own limits and the owner's status request.
//!
//! Every connection of another account is checked against the list in
//! force twice: when its hello completes (it may have been admitted under
//! an older list while it was in its hello) and whenever the list changes.
//! A connection keeps what the new entry gives it only if that is no more
//! than it already had in the copies the connection's threads hold; when
//! in doubt it is closed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use crabitty_config::sharing::{ResolvedAccount, SharedAccount};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::msg::{ByeReason, ControlMsg, ErrorAbout, ErrorCode, Role};
use crabitty_session_proto::sharing::{ShareAccount, ShareAttachment, ShareSocket};

use super::{Actor, lock, now_ms};
use crate::msg::{AccessAction, CloseReason, ConnId};
use crate::sharing::{
    AdmitEntry, AdmitTable, GUEST_PER_ACCOUNT, GUESTS, GUESTS_PER_SESSION, LOOKUP_EVERY,
    ListUpdate, RETRY_EVERY,
};

/// The shared socket as the actor knows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum SocketState {
    /// No socket (no entry admits anyone).
    #[default]
    Off,
    /// Listening at this path.
    Listening(String),
    /// It could not be made, for this reason.
    Failed(String),
}

/// The list in force and the guests the actor knows.
#[derive(Debug, Default)]
pub(crate) struct Share {
    /// The configuration snapshot the list came from ([`ListUpdate::seq`]).
    seq: u64,
    /// The list as configured.
    configured: Vec<SharedAccount>,
    /// As resolved.
    resolved: Vec<ResolvedAccount>,
    /// What the accept path decides by.
    table: Arc<AdmitTable>,
    /// The shared socket.
    socket: SocketState,
    /// Connections of other accounts past their hello, with their uid.
    guests: BTreeMap<ConnId, u32>,
    /// When each guest attached (wall clock, ms).
    since: BTreeMap<ConnId, u64>,
    /// When the names are looked up again.
    next_lookup: Option<Instant>,
    /// When a socket that failed is tried again.
    retry_at: Option<Instant>,
}

/// Why a guest's connection is closed on a change of the list (the access
/// record's detail; existing `Detach` action).
const REMOVED: &str = "removed from the list";
const LOWERED: &str = "role lowered";
const NARROWED: &str = "out of scope after a change of the list";

impl Actor {
    /// The connections of other accounts past their hello.
    pub(super) fn guest_count(&self) -> usize {
        self.share.guests.len()
    }

    /// The nearest deadline of the sharing timers.
    pub(super) fn share_deadline(&self) -> Option<Instant> {
        match (self.share.next_lookup, self.share.retry_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The names are looked up again every few minutes while the list
    /// has entries; a socket that could not be made is tried again while
    /// the list admits someone.
    pub(super) fn share_timers(&mut self, now: Instant) {
        if self.share.next_lookup.is_some_and(|t| t <= now) {
            self.share.next_lookup = Some(now + LOOKUP_EVERY);
            if let Some(port) = &self.ports.share {
                crate::sharing::post_lookup(
                    port,
                    &self.h,
                    self.share.seq,
                    true,
                    self.share.configured.clone(),
                );
            }
        }
        if self.share.retry_at.is_some_and(|t| t <= now) {
            self.share.retry_at = None;
            self.share_socket();
        }
    }

    /// Applies a list (4.7): the new table goes to the accept path first,
    /// so nobody new comes in under the old one; then every guest that the
    /// new table does not cover in full is closed and the others take the
    /// new values; then the socket is made or removed.
    pub(super) fn share_update(&mut self, u: ListUpdate) {
        if u.refresh {
            // A lookup again of a list that is no longer in force.
            if u.accounts != self.share.configured {
                return;
            }
        } else {
            if u.seq < self.share.seq {
                return;
            }
            self.share.seq = u.seq;
            self.share.configured = u.accounts;
        }
        let table = Arc::new(AdmitTable::from_resolved(&u.resolved));
        self.share.resolved = u.resolved;
        if let Some(p) = &self.ports.share {
            p.set_table(Arc::clone(&table));
        }
        self.share.table = table;
        let guests: Vec<ConnId> = self.share.guests.keys().copied().collect();
        for conn in guests {
            self.share_recheck(conn);
        }
        self.share.next_lookup =
            (!self.share.configured.is_empty()).then(|| Instant::now() + LOOKUP_EVERY);
        self.share_socket();
    }

    /// Makes the socket when the table admits someone and there is none
    /// (or the last attempt failed); removes it when the table is empty.
    fn share_socket(&mut self) {
        let Some(port) = self.ports.share.clone() else {
            return;
        };
        if self.share.table.is_empty() {
            if self.share.socket != SocketState::Off {
                port.close();
                self.share.socket = SocketState::Off;
            }
            self.share.retry_at = None;
            return;
        }
        if matches!(self.share.socket, SocketState::Listening(_)) {
            return;
        }
        match port.open(&self.h) {
            Ok(path) => {
                self.share.socket = SocketState::Listening(path);
                self.share.retry_at = None;
            }
            Err(reason) => {
                eprintln!(
                    "{}: sharing is not working: {reason}",
                    crabitty_brand::SESSION_BINARY_NAME
                );
                self.share.socket = SocketState::Failed(reason);
                self.share.retry_at = Some(Instant::now() + RETRY_EVERY);
            }
        }
    }

    /// Checks one guest connection against the table in force: closed
    /// when its uid is not admitted, when the entry's role is below the
    /// role its threads hold, or when it is attached to a session the
    /// entry does not cover; otherwise the actor's copy of its peer takes
    /// the entry's values (a raised role applies from its next attach).
    /// Returns whether it stays.
    fn share_recheck(&mut self, conn: ConnId) -> bool {
        let Some(info) = self.conn_info(conn) else {
            return false;
        };
        let entry = info
            .peer
            .uid
            .and_then(|uid| self.share.table.get(uid))
            .cloned();
        let Some(entry) = entry else {
            self.share_kick(conn, REMOVED);
            return false;
        };
        if role_rank(entry.role) < role_rank(info.peer.role_ceiling) {
            self.share_kick(conn, LOWERED);
            return false;
        }
        if let Some(sid) = self.attached_session(conn)
            && !self.entry_covers(&entry, sid)
        {
            self.share_kick(conn, NARROWED);
            return false;
        }
        if let Some(i) = lock(&self.h.0.conns).get_mut(&conn) {
            i.peer.role_ceiling = entry.role;
            i.peer.scope = entry.scope;
            i.peer.account = Some(entry.user);
        }
        true
    }

    fn attached_session(&self, conn: ConnId) -> Option<SessionId> {
        self.attached
            .get(&conn)
            .and_then(|id| self.clients.get(id))
            .map(|s| s.session)
    }

    fn entry_covers(&self, e: &AdmitEntry, sid: SessionId) -> bool {
        self.sessions
            .get(&sid)
            .is_some_and(|s| self.in_guest_scope(&e.scope, s))
    }

    /// Closes a guest's connection now: its attachment goes (written to
    /// the access log as a detach, with why), it is told `Kicked`, and the
    /// actor forgets it at once.
    fn share_kick(&mut self, conn: ConnId, why: &str) {
        if let Some(id) = self.attached.get(&conn).copied()
            && let Some(slot) = self.clients.get(&id)
        {
            let sid = slot.session;
            self.raise_detached(sid, slot, crate::events::DetachReason::Kicked);
            self.access(
                Some(conn),
                AccessAction::Detach,
                Some(sid),
                Some(why.to_owned()),
            );
            self.remove_client(id);
            self.schedule_resize(sid);
            self.update_focus(sid);
            self.facts(sid);
        }
        self.bye(conn, ByeReason::Kicked);
        self.conn_closed(conn, &CloseReason::Closed);
    }

    /// A guest's connection completed its hello. It is checked against the
    /// list in force and the guests' own limits; the owner's client limit
    /// does not apply to it and it takes none of the owner's places.
    /// Returns whether it was let in.
    pub(super) fn share_accepted(&mut self, conn: ConnId) -> bool {
        let Some(uid) = self.conn_info(conn).and_then(|i| i.peer.uid) else {
            self.close_conn(conn);
            lock(&self.h.0.conns).remove(&conn);
            return false;
        };
        let refusal = if self.share.guests.len() >= GUESTS {
            Some(crate::limits::LimitRefusal::Guests(GUESTS as u32))
        } else if self.share.guests.values().filter(|u| **u == uid).count() >= GUEST_PER_ACCOUNT {
            Some(crate::limits::LimitRefusal::GuestsPerAccount(
                GUEST_PER_ACCOUNT as u32,
            ))
        } else {
            None
        };
        if let Some(e) = refusal {
            self.error(conn, ErrorCode::Limit, &e.to_string(), ErrorAbout::Request);
            self.access(
                Some(conn),
                AccessAction::Refused,
                None,
                Some("guest limit".into()),
            );
            self.close_conn(conn);
            lock(&self.h.0.conns).remove(&conn);
            return false;
        }
        self.accepted.insert(conn);
        self.share.guests.insert(conn, uid);
        // Under the list in force now, which may have changed during the
        // hello.
        self.share_recheck(conn)
    }

    /// Forgets a closed connection.
    pub(super) fn share_conn_closed(&mut self, conn: ConnId) {
        self.share.guests.remove(&conn);
        self.share.since.remove(&conn);
    }

    /// Whether one more client may attach to `sid`: a guest counts every
    /// client against the session's limit and the guests against their
    /// own; anyone else counts the clients that are not guests.
    pub(super) fn share_attach_check(
        &self,
        conn: ConnId,
        sid: SessionId,
    ) -> Result<(), crate::limits::LimitRefusal> {
        let Some(s) = self.sessions.get(&sid) else {
            return Ok(());
        };
        let connected = s
            .clients
            .iter()
            .filter_map(|c| self.clients.get(c))
            .filter(|c| c.connected());
        if self.is_guest(conn) {
            let (all, guests) =
                connected.fold((0, 0), |(a, g), c| (a + 1, g + usize::from(c.guest)));
            self.cfg.limits.check_attach(all)?;
            if guests >= GUESTS_PER_SESSION {
                return Err(crate::limits::LimitRefusal::GuestsPerSession(
                    GUESTS_PER_SESSION as u32,
                ));
            }
            Ok(())
        } else {
            self.cfg
                .limits
                .check_attach(connected.filter(|c| !c.guest).count())
        }
    }

    /// A guest attached on `conn` (for the owner's status).
    pub(super) fn share_attached(&mut self, conn: ConnId) {
        if self.share.guests.contains_key(&conn) {
            self.share.since.insert(conn, now_ms());
        }
    }

    /// `SharingStatusRequest`: admin peers only.
    pub(super) fn share_status(&self, conn: ConnId) {
        if !self.peer_is_admin(conn) {
            self.error(
                conn,
                ErrorCode::Forbidden,
                super::FORBIDDEN_ADMIN,
                ErrorAbout::Request,
            );
            return;
        }
        let socket = match &self.share.socket {
            SocketState::Off => ShareSocket::Off,
            SocketState::Listening(p) => ShareSocket::Listening {
                path: cut(p, crabitty_session_proto::sharing::SHARE_PATH_MAX),
            },
            SocketState::Failed(r) => ShareSocket::Failed {
                reason: cut(r, crabitty_session_proto::sharing::SHARE_REASON_MAX),
            },
        };
        let accounts = self
            .share
            .table
            .uids()
            .into_iter()
            .take(crabitty_session_proto::sharing::SHARE_ACCOUNTS_MAX)
            .map(|uid| {
                let conns: Vec<ConnId> = self
                    .share
                    .guests
                    .iter()
                    .filter(|(_, u)| **u == uid)
                    .map(|(c, _)| *c)
                    .collect();
                let attached = conns
                    .iter()
                    .filter_map(|c| {
                        let slot = self.attached.get(c).and_then(|id| self.clients.get(id))?;
                        let s = self.sessions.get(&slot.session)?;
                        Some(ShareAttachment {
                            session: cut(
                                &s.name,
                                crabitty_session_proto::sharing::SHARE_SESSION_MAX,
                            ),
                            role: slot.role,
                            pid: self.conn_info(*c).and_then(|i| i.peer.pid),
                            since_ms: self.share.since.get(c).copied().unwrap_or(0),
                        })
                    })
                    .take(crabitty_session_proto::sharing::SHARE_ATTACHED_MAX)
                    .collect();
                ShareAccount {
                    uid,
                    connections: u16::try_from(conns.len()).unwrap_or(u16::MAX),
                    attached,
                }
            })
            .collect();
        self.send(conn, ControlMsg::SharingStatus { socket, accounts });
    }

    /// The daemon stops: the guests were told already; the socket and its
    /// folder go.
    pub(super) fn share_shutdown(&mut self) {
        if let Some(p) = &self.ports.share {
            p.close();
        }
        self.share.socket = SocketState::Off;
        self.share.next_lookup = None;
        self.share.retry_at = None;
    }
}

/// Read-only below read-write.
fn role_rank(r: Role) -> u8 {
    match r {
        Role::ReadOnly => 0,
        Role::ReadWrite => 1,
    }
}

/// At most `max` bytes of `s`, cut at a character boundary.
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}
