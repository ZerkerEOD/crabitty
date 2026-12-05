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
//!
//! Guests are known by their account as the system names it (a uid, or on
//! Windows a security identifier; root, an elevated administrator and
//! SYSTEM under root's `#0`). The owner's status request names the
//! accounts that have a uid and root; on Windows the accounts named by a
//! security identifier are not in it yet (its message carries a uid).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use crabitty_config::sharing::{
    AccountId, AccountState, ResolvedAccount, SharedAccount, is_root_id, list_digest,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{ClientId, SessionId};
use crabitty_session_proto::msg::{ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role};
use crabitty_session_proto::sharing::{
    ShareAccount, ShareAccountById, ShareAccountId, ShareAttachment, ShareSocket, sid_text_ok,
};
use crabitty_session_transport::PeerKind;

use super::{Actor, lock, now_ms};
use crate::msg::{AccessAction, AccessRecord, CloseReason, ConnId};
use crate::sharing::{
    AdmitEntry, AdmitTable, GUEST_PER_ACCOUNT, GUESTS, GUESTS_PER_SESSION, LOG_EVERY, LOOKUP_EVERY,
    ListChange, ListUpdate, RETRY_EVERY, RefusalGate, describe_entry, list_changes,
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
    /// Connections of other accounts past their hello, with their account.
    guests: BTreeMap<ConnId, AccountId>,
    /// When each guest attached (wall clock, ms).
    since: BTreeMap<ConnId, u64>,
    /// When the names are looked up again.
    next_lookup: Option<Instant>,
    /// When a socket that failed is tried again.
    retry_at: Option<Instant>,
    /// The first list was applied (its entries were logged as the list at
    /// start).
    started: bool,
    /// Each guest attachment's account, kept until the record of its end
    /// is written (its connection may be gone by then).
    tags: BTreeMap<ClientId, GuestTag>,
    /// Refusals of each guest connection not yet written; kept after the
    /// connection closed until they are.
    refusals: BTreeMap<ConnId, Refused>,
    /// When the summaries (unlisted connections, owed refusals) are due.
    summary_at: Option<Instant>,
}

/// Who a guest's attachment is, for the access log.
#[derive(Clone, Debug)]
struct GuestTag {
    id: AccountId,
    label: String,
    pid: Option<u32>,
    kind: ClientKind,
    role: Role,
    /// Why its connection went while the attachment waits for a resume.
    lost: Option<&'static str>,
}

/// One guest connection's refusals.
#[derive(Clone, Debug)]
struct Refused {
    uid: Option<u32>,
    label: String,
    kind: Option<ClientKind>,
    gate: RefusalGate,
}

/// Why a guest's attachment ended (the detail of its `detach` record,
/// after the account's name).
pub(super) const LEFT: &str = "left";
const REMOVED: &str = "removed from the list";
const LOWERED: &str = "role lowered";
const NARROWED: &str = "out of scope after a change of the list";
pub(super) const RENAMED: &str = "out of scope after rename";
pub(super) const KICKED: &str = "kicked";
pub(super) const LOST: &str = "connection lost";
/// What a guest asked for and may not have (the detail of a `refused`
/// record, after the account's name).
pub(super) const OUT_OF_SCOPE: &str = "a session outside its scope";
/// A token shown on a control open (the detail of a `refused` record).
pub(super) const A_TOKEN: &str = "the use of a token";
pub(crate) const INTENT_REFUSED: &str = "a change it may not make";

impl Actor {
    /// The connections of other accounts past their hello.
    pub(super) fn guest_count(&self) -> usize {
        self.share.guests.len()
    }

    /// The nearest deadline of the sharing timers.
    pub(super) fn share_deadline(&self) -> Option<Instant> {
        [
            self.share.next_lookup,
            self.share.retry_at,
            self.share.summary_at,
        ]
        .into_iter()
        .flatten()
        .min()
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
        if self.share.summary_at.is_some_and(|t| t <= now) {
            self.share.summary_at = None;
            self.share_summaries(now, false);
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
        let old = std::mem::replace(&mut self.share.table, Arc::clone(&table));
        let changes = if self.share.started {
            list_changes(&old, &table, &u.resolved)
        } else {
            // At start: the list in force, entry by entry.
            table
                .ids()
                .into_iter()
                .filter_map(|id| {
                    table.get_id(&id).map(|e| ListChange::Allow {
                        detail: format!("at start: {}", describe_entry(e)),
                        id,
                    })
                })
                .collect()
        };
        self.share.started = true;
        // An entry whose account the system says is not one person's (a
        // group's security identifier has the form of a person's): left
        // out, and said once in the log when it first appears. One that
        // counted until now has its record among the changes above.
        let not_a_person = newly_not_a_person(&self.share.resolved, &u.resolved, &old);
        self.share.resolved = u.resolved;
        if let Some(p) = &self.ports.share {
            p.set_table(Arc::clone(&table));
        }
        let before = self.share.guests.clone();
        let guests: Vec<ConnId> = self.share.guests.keys().copied().collect();
        for conn in guests {
            self.share_recheck(conn);
        }
        for user in not_a_person {
            self.share_log(
                AccessAction::ShareDeny,
                None,
                crabitty_config::sharing::not_a_person_unused(&user),
            );
        }
        for c in changes {
            match c {
                ListChange::Allow { id, detail } => {
                    self.share_log(AccessAction::ShareAllow, id.uid(), detail);
                }
                ListChange::Deny { id, what } => {
                    let closed = before
                        .iter()
                        .filter(|(c, u)| **u == id && !self.share.guests.contains_key(c))
                        .count();
                    self.share_log(
                        AccessAction::ShareDeny,
                        id.uid(),
                        format!("{what}; closed {closed}"),
                    );
                }
            }
        }
        self.share.next_lookup =
            (!self.share.configured.is_empty()).then(|| Instant::now() + LOOKUP_EVERY);
        self.share_socket();
    }

    /// A sharing record that is about no connection: `transport` is
    /// `shared`, `uid` the account's when one is concerned.
    fn share_log(&self, action: AccessAction, uid: Option<u32>, detail: String) {
        let Some(p) = &self.ports.persist else { return };
        p.access(AccessRecord {
            time_ms: now_ms(),
            action,
            session: None,
            client_kind: None,
            role: None,
            transport: PeerKind::Shared,
            pid: None,
            uid,
            bridge_addr: None,
            detail: Some(detail),
            control: None,
        });
    }

    /// Makes the socket when the table admits someone and there is none
    /// (or the last attempt failed); removes it when the table is empty.
    fn share_socket(&mut self) {
        let Some(port) = self.ports.share.clone() else {
            return;
        };
        if self.share.table.is_empty() {
            if self.share.socket != SocketState::Off {
                let was = std::mem::take(&mut self.share.socket);
                port.close();
                if matches!(was, SocketState::Listening(_)) {
                    self.share_log(AccessAction::ShareSocket, None, "removed".into());
                }
                // What the accept path counted until now is not held over.
                self.share_summaries(Instant::now(), false);
            }
            self.share.retry_at = None;
            return;
        }
        if matches!(self.share.socket, SocketState::Listening(_)) {
            return;
        }
        match port.open(&self.h) {
            Ok(path) => {
                self.share_log(AccessAction::ShareSocket, None, format!("listening {path}"));
                self.share.socket = SocketState::Listening(path);
                self.share.retry_at = None;
                self.share_summary_due();
            }
            Err(reason) => {
                eprintln!(
                    "{}: sharing is not working: {reason}",
                    crabitty_brand::SESSION_BINARY_NAME
                );
                // Tried again every few seconds: written when the reason
                // changes, not at every try.
                if self.share.socket != SocketState::Failed(reason.clone()) {
                    self.share_log(AccessAction::ShareSocket, None, reason.clone());
                }
                self.share.socket = SocketState::Failed(reason);
                self.share.retry_at = Some(Instant::now() + RETRY_EVERY);
            }
        }
    }

    /// Arms the summary timer a minute from now unless it is armed.
    fn share_summary_due(&mut self) {
        if self.share.summary_at.is_none() {
            self.share.summary_at = Some(Instant::now() + LOG_EVERY);
        }
    }

    /// The summaries due at `now` (`all`: everything owed, the daemon
    /// stops): one `share_refused` record for the unlisted connections the
    /// accept path counted, and for each guest connection the refusals
    /// held back since its last record. The timer stays armed while the
    /// socket listens or a refusal is owed.
    fn share_summaries(&mut self, now: Instant, all: bool) {
        if let Some(sum) = self.ports.share.as_ref().and_then(|p| p.take_unlisted()) {
            self.share_log(AccessAction::ShareRefused, None, sum.detail());
        }
        let conns: Vec<ConnId> = self.share.refusals.keys().copied().collect();
        for conn in conns {
            let Some(r) = self.share.refusals.get_mut(&conn) else {
                continue;
            };
            // At the end everything owed goes now.
            let due = r.gate.due(if all { now + LOG_EVERY } else { now });
            let r = r.clone();
            if let Some((n, what)) = due {
                self.share_refused_record(&r, n, what);
            }
            let open = self.share.guests.contains_key(&conn);
            if !open && r.gate.owed() == 0 {
                self.share.refusals.remove(&conn);
            }
        }
        let listening = matches!(self.share.socket, SocketState::Listening(_));
        let owed = self.share.refusals.values().any(|r| r.gate.owed() > 0);
        self.share.summary_at = (!all && (listening || owed)).then(|| now + LOG_EVERY);
    }

    fn share_refused_record(&self, r: &Refused, n: u64, what: &str) {
        let Some(p) = &self.ports.persist else { return };
        let detail = if n == 1 {
            format!("{}: asked for {what}", r.label)
        } else {
            format!(
                "{}: asked for {what}; {n} refusals since the last record",
                r.label
            )
        };
        p.access(AccessRecord {
            time_ms: now_ms(),
            action: AccessAction::Refused,
            session: None,
            client_kind: r.kind,
            role: None,
            transport: PeerKind::Shared,
            pid: None,
            uid: r.uid,
            bridge_addr: None,
            detail: Some(detail),
            control: None,
        });
    }

    /// A guest connection asked for something it may not have (`what`):
    /// written to the access log at once the first time, then at most once
    /// a minute with the count since the last record. Nothing it typed is
    /// written, not even the session name it asked for.
    pub(crate) fn share_refusal(&mut self, conn: ConnId, what: &'static str) {
        if !self.is_guest(conn) {
            return;
        }
        let now = Instant::now();
        if !self.share.refusals.contains_key(&conn) {
            let info = self.conn_info(conn);
            let peer = info.as_ref().map(|i| &i.peer);
            let r = Refused {
                uid: peer.and_then(|p| p.uid),
                label: peer.and_then(|p| p.account.clone()).unwrap_or_default(),
                kind: info.as_ref().map(|i| i.kind),
                gate: RefusalGate::default(),
            };
            self.share.refusals.insert(conn, r);
        }
        let Some(entry) = self.share.refusals.get_mut(&conn) else {
            return;
        };
        let due = entry.gate.note(now, what);
        let r = entry.clone();
        if let Some((n, what)) = due {
            self.share_refused_record(&r, n, what);
        }
        if r.gate.owed() > 0 {
            self.share_summary_due();
        }
    }

    /// A guest attached (or resumed) as `id` on `conn`: who it is, kept
    /// for the record of its end.
    pub(super) fn share_tag(&mut self, conn: ConnId, id: ClientId) {
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        if info.peer.kind != PeerKind::Shared {
            return;
        }
        let role = self.clients.get(&id).map_or(Role::ReadOnly, |s| s.role);
        self.share.tags.insert(
            id,
            GuestTag {
                id: crate::sharing::guest_key(&info.peer),
                label: info.peer.account.clone().unwrap_or_default(),
                pid: info.peer.pid,
                kind: info.kind,
                role,
                lost: None,
            },
        );
    }

    /// The account label of a guest connection (the `detail` of its
    /// attach records), `None` for every other peer.
    pub(super) fn guest_label(&self, conn: ConnId) -> Option<String> {
        let peer = self.conn_info(conn)?.peer;
        (peer.kind == PeerKind::Shared).then(|| peer.account.unwrap_or_default())
    }

    /// A guest attachment's connection went without a detach (it may be
    /// resumed): why, for the record written when the wait ends.
    pub(super) fn share_tag_lost(&mut self, id: ClientId, why: &CloseReason) {
        if let Some(t) = self.share.tags.get_mut(&id) {
            t.lost = Some(match why {
                CloseReason::Protocol(_) => "connection closed for a protocol error",
                CloseReason::Timeout => "connection lost (no answer)",
                _ => LOST,
            });
        }
    }

    /// The attachment `id` of a guest ended (`why`): its `detach` record,
    /// with the account's uid, `transport: shared` and why. Returns
    /// whether `id` was a guest's (otherwise nothing is written here).
    pub(crate) fn guest_gone(&mut self, id: ClientId, sid: SessionId, why: &str) -> bool {
        let Some(t) = self.share.tags.remove(&id) else {
            return false;
        };
        let why = if why == LOST {
            t.lost.unwrap_or(LOST)
        } else {
            why
        };
        if let Some(p) = &self.ports.persist {
            p.access(AccessRecord {
                time_ms: now_ms(),
                action: AccessAction::Detach,
                session: Some(sid),
                client_kind: Some(t.kind),
                role: Some(t.role),
                transport: PeerKind::Shared,
                pid: t.pid,
                uid: t.id.uid(),
                bridge_addr: None,
                detail: Some(format!("{}: {why}", t.label)),
                control: None,
            });
        }
        true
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
        let entry = peer_id(&info.peer).and_then(|id| self.guest_entry(&id));
        let Some(entry) = entry else {
            self.share_kick(conn, REMOVED);
            return false;
        };
        if role_rank(entry.role) < role_rank(info.peer.role_ceiling) {
            self.share_kick(conn, LOWERED);
            return false;
        }
        // A client attachment and a control attachment alike: the session
        // it works on must still be one the entry covers.
        if let Some(sid) = self
            .attached_session(conn)
            .or_else(|| self.control_session(conn))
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

    /// The entry a guest of the account `id` comes in under: root's own
    /// for root's key `#0` (root, and on Windows an elevated administrator
    /// or SYSTEM, reaches this account on the private socket or pipe and is
    /// never in the table: the list cannot hold it and the shared socket
    /// closes it), else the list's in force.
    fn guest_entry(&self, id: &AccountId) -> Option<AdmitEntry> {
        if is_root_id(id) {
            return Some(crate::sharing::root_entry());
        }
        self.share.table.get_id(id).cloned()
    }

    /// Whether the list in force gives the account `id` the read-write
    /// role and the session `sid` (a write of its control attachment);
    /// root has its own entry.
    pub(super) fn guest_entry_writes(&self, id: &AccountId, sid: SessionId) -> bool {
        self.guest_entry(id)
            .is_some_and(|e| e.role == Role::ReadWrite && self.entry_covers(&e, sid))
    }

    /// [`Actor::guest_entry_writes`] for the account of the connection
    /// `conn`; `false` when the connection is gone or names no account.
    pub(super) fn guest_conn_writes(&self, conn: ConnId, sid: SessionId) -> bool {
        self.conn_info(conn)
            .and_then(|i| peer_id(&i.peer))
            .is_some_and(|id| self.guest_entry_writes(&id, sid))
    }

    /// Whether an entry of the list in force gives another account the
    /// session `sid` (a move into it makes what moves visible to them).
    /// Root's own entry, which reaches every session, does not count: the
    /// owner did not share with it.
    pub(super) fn share_covers_any(&self, sid: SessionId) -> bool {
        self.share
            .table
            .entries()
            .any(|e| self.entry_covers(e, sid))
    }

    fn entry_covers(&self, e: &AdmitEntry, sid: SessionId) -> bool {
        self.sessions
            .get(&sid)
            .is_some_and(|s| self.in_guest_scope(&e.scope, s))
    }

    /// Closes a guest's connection now: its attachment goes (written to
    /// the access log as a detach, with why), or its control attachment
    /// (its waiting calls are answered and nothing more is typed; the close
    /// record says why), it is told `Kicked`, and the actor forgets it at
    /// once.
    fn share_kick(&mut self, conn: ConnId, why: &str) {
        if self.control_kick_guest(conn, why) {
            self.conn_closed(conn, &CloseReason::Closed);
            return;
        }
        if let Some(id) = self.attached.get(&conn).copied()
            && let Some(slot) = self.clients.get(&id)
        {
            let sid = slot.session;
            self.raise_detached(sid, slot, crate::events::DetachReason::Kicked);
            if !self.guest_gone(id, sid, why) {
                self.access(
                    Some(conn),
                    AccessAction::Detach,
                    Some(sid),
                    Some(why.to_owned()),
                );
            }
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
        let Some(id) = self.conn_info(conn).and_then(|i| peer_id(&i.peer)) else {
            self.close_conn(conn);
            lock(&self.h.0.conns).remove(&conn);
            return false;
        };
        let refusal = if self.share.guests.len() >= GUESTS {
            Some(crate::limits::LimitRefusal::Guests(GUESTS as u32))
        } else if self.share.guests.values().filter(|u| **u == id).count() >= GUEST_PER_ACCOUNT {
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
        self.share.guests.insert(conn, id);
        // Under the list in force now, which may have changed during the
        // hello.
        self.share_recheck(conn)
    }

    /// Forgets a closed connection.
    pub(super) fn share_conn_closed(&mut self, conn: ConnId) {
        self.share.guests.remove(&conn);
        self.share.since.remove(&conn);
        // Refusals still owed are written by the next summary.
        if self
            .share
            .refusals
            .get(&conn)
            .is_some_and(|r| r.gate.owed() == 0)
        {
            self.share.refusals.remove(&conn);
        }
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
        // Root first while it is connected: it is in no table, and the cut
        // below never drops it. Root (on Windows an elevated administrator
        // or SYSTEM) is reported as uid 0 on every system.
        let mut ids = self.share.table.ids();
        if self.share.guests.values().any(is_root_id) && !ids.iter().any(is_root_id) {
            ids.insert(0, AccountId::Uid(0));
        }
        let negotiated = self.conn_info(conn).map_or(0, |i| i.features);
        let by_id = negotiated & features::ACCOUNT_IDS != 0;
        // The digest of the list in force, for a client that can read it:
        // a command that wrote a list knows from it when the change is
        // applied (the table, the socket and every connection's recheck
        // follow from the list in the same turn).
        let with_applied = by_id && negotiated & features::SHARE_APPLIED != 0;
        let max = crabitty_session_proto::sharing::SHARE_ACCOUNTS_MAX;
        let accounts = ids
            .into_iter()
            // The earlier answer names accounts by uid only.
            .filter(|id| by_id || id.uid().is_some())
            .take(max)
            .filter_map(|id| {
                let (connections, attached) = self.share_account(&id);
                let id = match id {
                    AccountId::Uid(n) => ShareAccountId::Uid(n),
                    AccountId::Sid(s) if sid_text_ok(&s) => ShareAccountId::Sid(s),
                    AccountId::Sid(_) => return None,
                };
                Some(ShareAccountById {
                    id,
                    connections,
                    attached,
                })
            });
        let applied = if self.share.started {
            Some(list_digest(&self.share.configured))
        } else {
            None
        };
        let msg = if with_applied {
            ControlMsg::SharingStatus3 {
                socket,
                accounts: accounts.collect(),
                applied,
            }
        } else if by_id {
            ControlMsg::SharingStatus2 {
                socket,
                accounts: accounts.collect(),
            }
        } else {
            ControlMsg::SharingStatus {
                socket,
                accounts: accounts
                    .filter_map(|a| match a.id {
                        ShareAccountId::Uid(uid) => Some(ShareAccount {
                            uid,
                            connections: a.connections,
                            attached: a.attached,
                        }),
                        ShareAccountId::Sid(_) => None,
                    })
                    .collect(),
            }
        };
        self.send(conn, msg);
    }

    /// The connections of the account `id` (root's key: every guest with
    /// root's reach) and its attachments, for the owner's status.
    fn share_account(&self, id: &AccountId) -> (u16, Vec<ShareAttachment>) {
        let root = is_root_id(id);
        let conns: Vec<ConnId> = self
            .share
            .guests
            .iter()
            .filter(|(_, u)| if root { is_root_id(u) } else { *u == id })
            .map(|(c, _)| *c)
            .collect();
        let attached = conns
            .iter()
            .filter_map(|c| {
                let slot = self.attached.get(c).and_then(|cid| self.clients.get(cid))?;
                let s = self.sessions.get(&slot.session)?;
                Some(ShareAttachment {
                    session: cut(&s.name, crabitty_session_proto::sharing::SHARE_SESSION_MAX),
                    role: slot.role,
                    pid: self.conn_info(*c).and_then(|i| i.peer.pid),
                    since_ms: self.share.since.get(c).copied().unwrap_or(0),
                })
            })
            .take(crabitty_session_proto::sharing::SHARE_ATTACHED_MAX)
            .collect();
        (u16::try_from(conns.len()).unwrap_or(u16::MAX), attached)
    }

    /// The daemon stops: the guests were told already; the socket and its
    /// folder go.
    pub(super) fn share_shutdown(&mut self) {
        self.share_summaries(Instant::now(), true);
        if let Some(p) = &self.ports.share {
            p.close();
        }
        if matches!(self.share.socket, SocketState::Listening(_)) {
            self.share_log(AccessAction::ShareSocket, None, "removed".into());
        }
        self.share.socket = SocketState::Off;
        self.share.summary_at = None;
        self.share.next_lookup = None;
        self.share.retry_at = None;
    }
}

/// The entries of `now` whose account the system says is not one
/// person's, that were not so in `before` and that `old` did not admit:
/// each is said once in the access log when it first appears.
fn newly_not_a_person(
    before: &[ResolvedAccount],
    now: &[ResolvedAccount],
    old: &AdmitTable,
) -> Vec<String> {
    let mut out = Vec::new();
    for r in now {
        if r.state != AccountState::NotAPerson {
            continue;
        }
        let said = before
            .iter()
            .any(|o| o.user == r.user && o.state == AccountState::NotAPerson);
        let counted = r.id.as_ref().is_some_and(|id| old.get_id(id).is_some());
        if !said && !counted {
            out.push(r.user.clone());
        }
    }
    out
}

/// The account of a peer as the daemon keys its guests: what the
/// transport named, else its uid; `None` for a peer that names neither.
fn peer_id(p: &crabitty_session_transport::PeerInfo) -> Option<AccountId> {
    p.account_id.clone().or_else(|| p.uid.map(AccountId::Uid))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::sharing::ShareRole;

    fn entry(user: &str, id: &str, state: AccountState) -> ResolvedAccount {
        ResolvedAccount {
            user: user.into(),
            uid: None,
            id: Some(AccountId::Sid(id.into())),
            role: ShareRole::ReadOnly,
            sessions: None,
            state,
        }
    }

    /// Broken, an entry whose account the system says is not one person's
    /// (a group's security identifier) would be left out without a word in
    /// the access log, or said again at every lookup of the names, or said
    /// twice when it counted until now (its change already says why).
    #[test]
    fn an_entry_that_is_no_person_is_said_once() {
        const G: &str = "S-1-5-21-9-513";
        let group = entry(G, G, AccountState::NotAPerson);
        let dana = entry("dana", "S-1-5-21-9-1002", AccountState::Active);
        let none = AdmitTable::default();
        let now = [group, dana.clone()];
        assert_eq!(newly_not_a_person(&[], &now, &none), [G.to_owned()]);
        // The same list looked up again: nothing new.
        assert!(newly_not_a_person(&now, &now, &none).is_empty());
        // It counted until now: the change of the list says why.
        let was = [entry(G, G, AccountState::Active)];
        let old = AdmitTable::from_resolved(&was);
        assert!(newly_not_a_person(&was, &now, &old).is_empty());
        assert!(newly_not_a_person(&[], &[dana], &none).is_empty());
    }
}
