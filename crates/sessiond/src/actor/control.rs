//! Control attachments (feature `CONTROL`): programs that read the panes of
//! one session and type into them, without being a client of it.
//!
//! A control attachment has no client slot. It has no size, no focus, no
//! active pane and no presence, it is in no client list, and opening or
//! closing one raises no client event. It is counted in its own pool, so
//! that programs and clients cannot take each other's places.
//!
//! Everything a caller sends is checked here in one fixed order: what can
//! be said of the message alone, then the rights of the attachment, then
//! its rate, then the pane, then the access log, and only then the write.
//! A pane of another session answers exactly as a pane that does not exist.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crabitty_core::layout::WindowId;
use crabitty_session_proto::command::{CommandRows, Refusal};
use crabitty_session_proto::control::{
    CONTROLS_MAX, CaptureWhat, ControlInfo, ControlTransport, ReadCursor, Rights, SEND_MAX,
    SendMode,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::{
    ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, SessionTarget,
};
use crabitty_session_transport::PeerKind;

use super::{Actor, now_ms};
use crate::commands::rows;
use crate::control::{self, ControlSettings, Selection};
use crate::credits::Rate;
use crate::msg::{AccessAction, AccessRecord, CloseReason, ConnId, ControlAccess};
use crate::panes::PaneHandle;

/// How long a connection that was let in past the client limit, because
/// the pool of control attachments has room, may take to open one.
pub(super) const OPEN_WAIT: Duration = Duration::from_secs(5);
/// The clients of a session are told of the writes of its control
/// attachments at most this often. An open, a close and a kick are told at
/// once.
const NOTICE_EVERY: Duration = Duration::from_secs(1);

pub(super) const NOT_NEGOTIATED: &str = "the control calls were not negotiated";
const CONTROL_OFF: &str = "control by other programs is turned off on this host";
const NO_ATTACHMENT: &str = "this connection controls no session";
pub(super) const NO_PANE: &str = "no such pane in this session";
const GUEST_TOKEN: &str = "tokens are not used on another account's connection";
/// The answer to the calls of another account's control attachment when
/// the owner takes its access away.
pub(super) const ACCESS_TAKEN: &str =
    "the owner took this account's access away; nothing more was typed";

/// The captures of one pane by one control attachment that the access log
/// has not been told of yet.
struct CaptureSum {
    since: Instant,
    calls: u32,
    rows: u32,
    bytes: u64,
}

/// One control attachment.
struct Attachment {
    id: u64,
    conn: ConnId,
    session: SessionId,
    rights: Rights,
    label: String,
    kind: ClientKind,
    peer: PeerKind,
    transport: ControlTransport,
    pid: Option<u32>,
    uid: Option<u32>,
    bridge_addr: Option<String>,
    opened_ms: u64,
    writes: u32,
    last_write_ms: Option<u64>,
    write_rate: Rate,
    capture_rate: Rate,
    captures: HashMap<PaneId, CaptureSum>,
    /// Its calls that wait for their answer.
    calls: control::calls::Table<calls::Call>,
    /// Per pane, the first row it may read without the right to read
    /// history.
    floors: HashMap<PaneId, control::calls::Floor>,
    /// Its writes that are not written yet, in the order they came: the
    /// first one goes on, the others wait behind it.
    line: VecDeque<u32>,
    /// The name of the token it opened with.
    token: Option<String>,
    /// Who is behind the connection as the daemon knows it: the account of
    /// a peer from another account (its entry's name), or the name the
    /// owner gave a paired device; cleaned and cut. `None` for the owner's
    /// own programs on this machine or over SSH.
    who: Option<String>,
    /// Why it holds no right to write, for the refusal of a write.
    no_write: &'static str,
}

impl Attachment {
    /// As the clients of the session see it. A paired device's own name
    /// goes to a client that is an admin only (as in the roster); an
    /// account's name goes to every client (a guest gets no list at all).
    fn info(&self, admin_receiver: bool) -> ControlInfo {
        let who = match self.transport {
            ControlTransport::Shared => self.who.clone(),
            ControlTransport::Tls | ControlTransport::Broker if admin_receiver => self.who.clone(),
            _ => None,
        };
        ControlInfo {
            control: self.id,
            label: self.label.clone(),
            pid: self.pid,
            uid: self.uid,
            transport: self.transport,
            rights: self.rights,
            token: self.token.clone(),
            opened_ms: self.opened_ms,
            writes: self.writes,
            last_write_ms: self.last_write_ms,
            who,
        }
    }

    /// Who it is, for the `detail` of its access-log records: the account's
    /// name, or `device NAME`; `None` for the owner's own programs, whose
    /// records keep the shape they had.
    fn log_tag(&self) -> Option<String> {
        let who = self.who.as_deref()?;
        Some(match self.transport {
            ControlTransport::Shared => who.to_owned(),
            _ => format!("device {who}"),
        })
    }

    /// An access-log record about this attachment, with its own
    /// connection's facts.
    fn record(
        &self,
        action: AccessAction,
        detail: Option<&str>,
        more: ControlAccess,
    ) -> AccessRecord {
        AccessRecord {
            time_ms: now_ms(),
            action,
            session: Some(self.session),
            client_kind: Some(self.kind),
            role: None,
            transport: self.peer,
            pid: self.pid,
            uid: self.uid,
            bridge_addr: self.bridge_addr.clone(),
            detail: match (self.log_tag(), detail) {
                (Some(who), Some(d)) => Some(format!("{who}: {d}")),
                (Some(who), None) => Some(who),
                (None, d) => d.map(str::to_owned),
            },
            control: Some(Box::new(ControlAccess {
                control: self.id,
                ..more
            })),
        }
    }

    /// The right and the rate of a write.
    fn may_send(&mut self, now: Instant) -> Result<(), (Refusal, &'static str)> {
        if !self.rights.has(Rights::WRITE) {
            return Err((Refusal::Forbidden, self.no_write));
        }
        if !self.write_rate.try_take(now, 1) {
            return Err((Refusal::Limited, "too many writes; try again in a moment"));
        }
        Ok(())
    }

    /// The right and the rate of a read that needs `right`.
    fn may_read(&mut self, right: u8, now: Instant) -> Result<(), (Refusal, &'static str)> {
        if !self.rights.has(right) {
            return Err((Refusal::Forbidden, "this connection may not read this"));
        }
        if !self.capture_rate.try_take(now, 1) {
            return Err((Refusal::Limited, "too many reads; try again in a moment"));
        }
        Ok(())
    }

    /// Counts a read of `pane`. `true`: it is the first one the access log
    /// hears of (for a minute), and is to be logged at once.
    fn count_read(&mut self, pane: PaneId, rows: u32, bytes: u64, now: Instant) -> bool {
        match self.captures.get_mut(&pane) {
            Some(sum)
                if sum.calls > 0
                    || now.saturating_duration_since(sum.since) < control::CAPTURE_LOG_EVERY =>
            {
                sum.calls = sum.calls.saturating_add(1);
                sum.rows = sum.rows.saturating_add(rows);
                sum.bytes = sum.bytes.saturating_add(bytes);
                false
            }
            _ => {
                self.captures.insert(
                    pane,
                    CaptureSum {
                        since: now,
                        calls: 0,
                        rows: 0,
                        bytes: 0,
                    },
                );
                true
            }
        }
    }

    fn sum_record(&self, pane: PaneId, sum: &CaptureSum) -> AccessRecord {
        self.record(
            AccessAction::ControlCapture,
            None,
            ControlAccess {
                pane: Some(pane.0),
                rows: Some(sum.rows),
                bytes: Some(sum.bytes),
                calls: Some(sum.calls),
                ..ControlAccess::default()
            },
        )
    }

    /// The summed reads that are due at `now` (all of them for `None`),
    /// as records; their sums start again.
    fn sums_due(&mut self, now: Option<Instant>) -> Vec<AccessRecord> {
        let due: Vec<PaneId> = self
            .captures
            .iter()
            .filter(|(_, s)| {
                s.calls > 0
                    && now.is_none_or(|n| {
                        n.saturating_duration_since(s.since) >= control::CAPTURE_LOG_EVERY
                    })
            })
            .map(|(p, _)| *p)
            .collect();
        let mut out = Vec::with_capacity(due.len());
        for pane in due {
            if let Some(sum) = self.captures.get(&pane) {
                out.push(self.sum_record(pane, sum));
            }
            if let Some(sum) = self.captures.get_mut(&pane) {
                *sum = CaptureSum {
                    since: now.unwrap_or(sum.since),
                    calls: 0,
                    rows: 0,
                    bytes: 0,
                };
            }
        }
        out
    }
}

/// How a control attachment's connection is shown.
const fn transport(kind: PeerKind) -> ControlTransport {
    match kind {
        PeerKind::Local => ControlTransport::Local,
        PeerKind::Ssh => ControlTransport::Ssh,
        PeerKind::Tls => ControlTransport::Tls,
        PeerKind::Broker => ControlTransport::Broker,
        PeerKind::Shared => ControlTransport::Shared,
    }
}

/// The actor's control attachments.
#[derive(Default)]
pub(super) struct Controls {
    /// The open ones, by id.
    open: BTreeMap<u64, Attachment>,
    /// The connection of each.
    by_conn: HashMap<ConnId, u64>,
    /// Connections that sent `ControlOpen`. Such a connection never becomes
    /// a client, whatever the answer was.
    side: HashSet<ConnId>,
    /// Connections let in past the client limit to open a control
    /// attachment, and until when.
    waiting: HashMap<ConnId, Instant>,
    /// When the clients of a session were last told of its control
    /// attachments.
    noticed: HashMap<SessionId, Instant>,
    /// Sessions whose clients are owed a notice, and when it is due.
    owed: HashMap<SessionId, Instant>,
    /// The run in progress on a pane: its control attachment and call.
    runs: HashMap<PaneId, (u64, u32)>,
    /// When the waiting reads and waits look at their panes next.
    next_look: Option<Instant>,
    /// The tokens, their store and the requests about them.
    tokens: tokens::Tokens,
    /// The reads and writes of the daemon's plugins (`plugin.rs`).
    plugins: plugin::PluginAccess,
}

impl Actor {
    // ------------------------------------------------------- the pools

    /// The connections that count as clients: all but the ones that hold
    /// a control attachment or were let in to open one, and those of other
    /// accounts, which have limits of their own. A connection that has not
    /// said yet what it is counts as a client. A control connection of
    /// another account is one of the guests and is taken away once.
    pub(super) fn client_places(&self) -> usize {
        self.accepted
            .len()
            .saturating_sub(self.owner_controls() + self.ctl.waiting.len() + self.guest_count())
    }

    /// The open control attachments of the owner's own programs (and of
    /// paired devices): the pool the owner's limits count. Those of other
    /// accounts have a pool of their own.
    fn owner_controls(&self) -> usize {
        self.ctl
            .open
            .values()
            .filter(|a| a.peer != PeerKind::Shared)
            .count()
    }

    /// Whether a connection that finds no client place may come in to
    /// open a control attachment: the pool of those has room for it. Never
    /// a connection of another account, which counts in the guests' limits
    /// and has no client place to find.
    pub(super) fn control_may_wait(&self, conn: ConnId) -> bool {
        self.cfg.control.enabled
            && self.control_negotiated(conn)
            && !self.is_guest(conn)
            && self.owner_controls() + self.ctl.waiting.len() < self.cfg.limits.control as usize
    }

    /// Lets `conn` in past the client limit, to open a control attachment
    /// within [`OPEN_WAIT`].
    pub(super) fn control_wait(&mut self, conn: ConnId) {
        self.ctl.waiting.insert(conn, Instant::now() + OPEN_WAIT);
    }

    pub(super) fn control_negotiated(&self, conn: ConnId) -> bool {
        self.h
            .port(conn)
            .is_some_and(|i| i.features & features::CONTROL != 0)
    }

    /// The connection sent `ControlOpen` at some time.
    pub(super) fn on_control_side(&self, conn: ConnId) -> bool {
        self.ctl.side.contains(&conn)
    }

    /// A control attachment is open on `sid` (a reason to keep the session
    /// when idle ones are ended).
    pub(super) fn controlled(&self, sid: SessionId) -> bool {
        self.ctl.open.values().any(|a| a.session == sid)
    }

    fn client_limit_message(&self) -> String {
        self.cfg
            .limits
            .check_connection(usize::MAX)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    }

    /// Closes a connection from the actor's side and forgets it.
    fn control_drop(&mut self, conn: ConnId) {
        self.close_conn(conn);
        self.conn_closed(conn, &CloseReason::Closed);
    }

    /// What a connection on the control side, or one waiting to be, may
    /// send. `false`: the message was answered here.
    ///
    /// The connection's reader keeps the same list; it is asked again
    /// here, so that no path to the actor goes around it.
    pub(super) fn control_gate(&mut self, conn: ConnId, c: &ControlMsg) -> bool {
        if self.ctl.waiting.contains_key(&conn)
            && !matches!(
                c,
                ControlMsg::ControlOpen { .. }
                    | ControlMsg::Ping { .. }
                    | ControlMsg::Pong { .. }
                    | ControlMsg::Bye { .. }
            )
        {
            // It was let in for one thing only.
            let m = self.client_limit_message();
            self.error(conn, ErrorCode::Limit, &m, ErrorAbout::Request);
            self.control_drop(conn);
            return false;
        }
        if self.ctl.side.contains(&conn) && !crate::conn::control_may_send_control(c) {
            self.error(
                conn,
                ErrorCode::Forbidden,
                crate::conn::CONTROL_REFUSED,
                ErrorAbout::Request,
            );
            return false;
        }
        true
    }

    // -------------------------------------------------- open and close

    /// `ControlOpen`. From here on the connection is on the control side,
    /// whatever the answer: it cannot attach as a client.
    pub(super) fn control_open(
        &mut self,
        conn: ConnId,
        target: &SessionTarget,
        token: Option<&[u8; 32]>,
        want: Rights,
        label: &str,
    ) {
        self.ctl.side.insert(conn);
        let waited = self.ctl.waiting.remove(&conn).is_some();
        if !self.control_open_checked(conn, target, token, want, label) && waited {
            // It was let in to open a control attachment and did not get
            // one: it holds no client place to stay in.
            self.control_drop(conn);
        }
    }

    fn control_open_checked(
        &mut self,
        conn: ConnId,
        target: &SessionTarget,
        token: Option<&[u8; 32]>,
        want: Rights,
        label: &str,
    ) -> bool {
        let refuse = |a: &Self, code: ErrorCode, message: &str, about: ErrorAbout| {
            a.error(conn, code, message, about);
            false
        };
        let request = ErrorAbout::Request;
        let Some(info) = self.conn_info(conn) else {
            return false;
        };
        let guest = info.peer.kind == PeerKind::Shared;
        // Tokens are the owner's: one shown on a connection of another
        // account is refused before anything else is looked at.
        if guest && token.is_some() {
            self.share_refusal(conn, crate::actor::sharing::A_TOKEN);
            return refuse(self, ErrorCode::Forbidden, GUEST_TOKEN, request);
        }
        if !self.cfg.control.enabled {
            return refuse(self, ErrorCode::Forbidden, CONTROL_OFF, request);
        }
        let shown = transport(info.peer.kind);
        if info.features & features::CONTROL == 0 {
            return refuse(self, ErrorCode::Unsupported, NOT_NEGOTIATED, request);
        }
        if self.ctl.by_conn.contains_key(&conn) {
            return refuse(
                self,
                ErrorCode::Invalid,
                "this connection already controls a session",
                request,
            );
        }
        if self.attached.contains_key(&conn) {
            return refuse(
                self,
                ErrorCode::Invalid,
                "this connection is attached to a session as a client",
                request,
            );
        }
        // A token that is not known, ended or revoked is refused; it never
        // falls back to what a connection without one would get. It is
        // looked at before the session, so that a wrong token learns
        // nothing about the sessions there are.
        let via = match token {
            None => None,
            Some(t) => match self.token_for_open(t) {
                Ok(found) => Some(found),
                Err(m) => return refuse(self, ErrorCode::Forbidden, m, request),
            },
        };
        let Some(sid) = self.resolve_or_error(conn, target) else {
            return false;
        };
        let about = ErrorAbout::Session(sid);
        if let Some((_, _, Some(only))) = &via
            && self.sessions.get(&sid).is_none_or(|s| s.name != *only)
        {
            return refuse(
                self,
                ErrorCode::Forbidden,
                "this token is for another session",
                about,
            );
        }
        // The one place where what is granted is worked out: the
        // connection's ceiling, the token's rights or the owner's default,
        // and the wish, all three.
        let grant = via
            .as_ref()
            .map_or_else(|| self.cfg.control.grant(), |(_, r, _)| *r);
        // The ceiling is the peer's role alone: a paired device's role,
        // direct or through the relay, is read-only or read-write (an admin
        // is read-write); a peer of another account has the role of its
        // entry in the owner's list (the actor keeps the peer's copy up to
        // date).
        let ceiling = control::ceiling(info.peer.role_ceiling);
        let rights = control::granted(ceiling, grant, want);
        let no_write = control::no_write(control::NoWrite {
            guest,
            role: info.peer.role_ceiling,
            token: via.is_some(),
            grant,
            want,
        });
        if rights.is_empty() {
            // A program that asked to type and nothing else (`send`, `run`)
            // is told why it may not, in the words its writes would get.
            let m = if want.has(Rights::WRITE) {
                no_write
            } else {
                "none of the rights asked for is allowed for this connection"
            };
            return refuse(self, ErrorCode::Forbidden, m, about);
        }
        // Other accounts' attachments have a pool of their own, so that
        // they never take a place the owner's programs need; the owner's
        // pool counts the owner's own.
        let limit = if guest {
            let guests = self
                .ctl
                .open
                .values()
                .filter(|a| a.session == sid && a.peer == PeerKind::Shared)
                .count();
            (guests >= crate::sharing::GUEST_CONTROLS_PER_SESSION).then_some((
                crate::limits::LimitRefusal::GuestControlsPerSession(
                    crate::sharing::GUEST_CONTROLS_PER_SESSION as u32,
                ),
                "guest control limit",
            ))
        } else {
            let in_session = self
                .ctl
                .open
                .values()
                .filter(|a| a.session == sid && a.peer != PeerKind::Shared)
                .count();
            // The places promised to connections that were let in to open
            // one are taken.
            let in_daemon = self.owner_controls() + self.ctl.waiting.len();
            self.cfg
                .limits
                .check_control(in_session, in_daemon)
                .err()
                .map(|e| (e, "control limit"))
        };
        if let Some((e, what)) = limit {
            self.access(
                Some(conn),
                AccessAction::Refused,
                Some(sid),
                Some(what.into()),
            );
            return refuse(self, ErrorCode::Limit, &e.to_string(), about);
        }
        let (Some(layout), Some(name)) = (
            self.doc(sid),
            self.sessions.get(&sid).map(|s| s.name.clone()),
        ) else {
            return refuse(self, ErrorCode::Failed, "the session is ending", about);
        };

        let att = Attachment {
            id: WindowId::next().0,
            conn,
            session: sid,
            rights,
            label: control::label(label),
            kind: info.kind,
            peer: info.peer.kind,
            transport: shown,
            pid: info.peer.pid,
            uid: info.peer.uid,
            bridge_addr: info.peer.bridge_addr.clone(),
            opened_ms: now_ms(),
            writes: 0,
            last_write_ms: None,
            write_rate: Rate::new(control::WRITES_PER_SEC, control::WRITES_BURST),
            capture_rate: Rate::per_second(control::CAPTURES_PER_SEC),
            captures: HashMap::new(),
            calls: control::calls::Table::default(),
            floors: HashMap::new(),
            line: VecDeque::new(),
            token: via.as_ref().map(|(name, _, _)| name.clone()),
            who: self.control_who(&info.peer),
            no_write,
        };
        let id = att.id;
        // What the connection subscribed to before it had rights is not
        // carried over.
        self.event_subs.remove(&conn);
        self.control_log(att.record(
            AccessAction::ControlOpen,
            None,
            ControlAccess {
                rights: Some(rights.names()),
                token: att.token.clone(),
                ..ControlAccess::default()
            },
        ));
        if let Some((name, _, _)) = &via {
            self.token_used(name);
        }
        self.ctl.by_conn.insert(conn, id);
        self.ctl.open.insert(id, att);
        self.send(
            conn,
            ControlMsg::ControlOpened {
                control: id,
                session: sid,
                name,
                rights,
                layout,
            },
        );
        self.control_notice(sid);
        true
    }

    /// Who is behind a connection, as the daemon knows it: the account
    /// name of a peer from another account (from the owner's list), or the
    /// name the owner gave a paired device in the registry; cleaned and at
    /// most [`crabitty_session_proto::control::WHO_MAX`] bytes.
    pub(super) fn control_who(&self, p: &crabitty_session_transport::PeerInfo) -> Option<String> {
        let raw = match p.kind {
            PeerKind::Shared => p.account.clone(),
            PeerKind::Tls | PeerKind::Broker => {
                let key = crate::devices::peer_key_id(p)?;
                self.ports.devices.as_ref()?.device_name(&key)
            }
            PeerKind::Local | PeerKind::Ssh => None,
        }?;
        let clean =
            crabitty_session_proto::text::sanitize(&raw, crabitty_session_proto::control::WHO_MAX);
        (!clean.trim().is_empty()).then_some(clean)
    }

    /// Whether the writes of control attachment `id` may still be typed:
    /// always for the owner's own programs and paired devices (their rights
    /// were fixed at the open); for another account's, only while the list
    /// in force still gives that account the read-write role and the
    /// session.
    ///
    /// The list's change closes such an attachment in the actor turn that
    /// applies it (`share_update` rechecks every guest before it returns),
    /// and the messages of one connection reach the actor in order, so a
    /// write that comes after the change never finds the attachment open.
    /// This is a second line behind that, checked when a write arrives and
    /// again right before its bytes go.
    pub(super) fn guest_may_still_write(&self, id: u64) -> bool {
        let Some(att) = self.ctl.open.get(&id) else {
            return false;
        };
        if att.peer != PeerKind::Shared {
            return true;
        }
        att.uid
            .is_some_and(|uid| self.guest_entry_writes(uid, att.session))
    }

    fn control_log(&self, r: AccessRecord) {
        if let Some(p) = &self.ports.persist {
            p.access(r);
        }
    }

    /// Closes a control attachment: its rights and its subscription go,
    /// the access log gets what it is owed, and the clients of the session
    /// are told. With `bye`, the calls still waiting are answered with the
    /// refusal given, and the connection is told why and closed; without,
    /// the connection is gone and they are dropped.
    fn control_close(&mut self, id: u64, bye: Option<(ByeReason, Refusal, &'static str)>) {
        self.control_close_why(id, bye, None);
    }

    /// [`Self::control_close`], with why it closed for the access log.
    pub(super) fn control_close_why(
        &mut self,
        id: u64,
        bye: Option<(ByeReason, Refusal, &'static str)>,
        why: Option<&str>,
    ) {
        if let Some((_, name, message)) = bye {
            self.calls_refuse_all(id, name, message);
        }
        self.calls_forget(id);
        let Some(mut att) = self.ctl.open.remove(&id) else {
            return;
        };
        self.ctl.by_conn.remove(&att.conn);
        self.event_subs.remove(&att.conn);
        for r in att.sums_due(None) {
            self.control_log(r);
        }
        self.control_log(att.record(AccessAction::ControlClose, why, ControlAccess::default()));
        if let Some((reason, _, _)) = bye {
            self.bye(att.conn, reason);
        }
        self.control_notice(att.session);
    }

    /// The connection is gone: what it held as a control connection goes
    /// with it.
    pub(super) fn control_conn_closed(&mut self, conn: ConnId) {
        self.tokens_conn_closed(conn);
        self.ctl.side.remove(&conn);
        self.ctl.waiting.remove(&conn);
        if let Some(id) = self.ctl.by_conn.get(&conn).copied() {
            self.control_close(id, None);
        }
    }

    /// The session the control attachment of `conn` works on.
    pub(super) fn control_session(&self, conn: ConnId) -> Option<SessionId> {
        let id = self.ctl.by_conn.get(&conn)?;
        self.ctl.open.get(id).map(|a| a.session)
    }

    /// The owner took the access of the account behind `conn` away (`why`
    /// is the reason in the access log's words): its control attachment
    /// closes at once. Every waiting call is answered with a refusal, so a
    /// write that was not written yet never is (a write is written in one
    /// piece, so none is cut in half; a run already typed goes on in the
    /// shell); the close record says why; `Bye Kicked`. `false` when the
    /// connection holds no control attachment.
    pub(super) fn control_kick_guest(&mut self, conn: ConnId, why: &str) -> bool {
        let Some(id) = self.ctl.by_conn.get(&conn).copied() else {
            return false;
        };
        self.control_close_why(
            id,
            Some((ByeReason::Kicked, Refusal::Forbidden, ACCESS_TAKEN)),
            Some(why),
        );
        true
    }

    /// After a rename of `sid`: the control attachments of other accounts
    /// whose scope does not hold the new name close, as their clients do.
    pub(super) fn control_guests_out_of_scope(&mut self, sid: SessionId) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let out: Vec<ConnId> = self
            .ctl
            .open
            .values()
            .filter(|a| a.session == sid && a.peer == PeerKind::Shared)
            .filter(|a| {
                self.guest_scope(a.conn)
                    .is_none_or(|scope| !self.in_guest_scope(&scope, s))
            })
            .map(|a| a.conn)
            .collect();
        for conn in out {
            self.control_kick_guest(conn, super::sharing::RENAMED);
            self.conn_closed(conn, &CloseReason::Closed);
        }
    }

    /// The session ended: its control attachments close. A control
    /// attachment does not keep a session.
    pub(super) fn control_session_ended(&mut self, sid: SessionId, reason: ByeReason) {
        let ids: Vec<u64> = self
            .ctl
            .open
            .values()
            .filter(|a| a.session == sid)
            .map(|a| a.id)
            .collect();
        for id in ids {
            self.control_close(id, Some((reason, Refusal::NotFound, "the session ended")));
        }
        self.plugin_session_ended(sid);
        self.ctl.noticed.remove(&sid);
        self.ctl.owed.remove(&sid);
    }

    /// A pane is gone: the calls that wait on it are answered, and the
    /// reads of it that the access log has not heard of are written now.
    pub(super) fn control_pane_gone(&mut self, pane: PaneId) {
        self.calls_pane_ended(pane, true);
        self.plugin_pane_gone(pane);
        let mut records = Vec::new();
        for att in self.ctl.open.values_mut() {
            att.floors.remove(&pane);
            if let Some(sum) = att.captures.remove(&pane)
                && sum.calls > 0
            {
                records.push(att.sum_record(pane, &sum));
            }
        }
        for r in records {
            self.control_log(r);
        }
    }

    /// `ControlKick`, from a client that may manage the session the
    /// control attachment is on. One of another session answers as one
    /// that does not exist.
    pub(super) fn control_kick(&mut self, conn: ConnId, id: u64) {
        if !self.manage_or_refuse(conn) {
            return;
        }
        let session = self
            .client_of(conn)
            .and_then(|c| self.clients.get(&c))
            .map(|c| c.session);
        let found = self
            .ctl
            .open
            .get(&id)
            .filter(|a| session == Some(a.session))
            .map(|a| a.session);
        let Some(sid) = found else {
            self.error(
                conn,
                ErrorCode::NotFound,
                "no such program controls this session",
                ErrorAbout::Request,
            );
            return;
        };
        self.access_more(
            Some(conn),
            AccessAction::ControlKick,
            Some(sid),
            None,
            Some(Box::new(ControlAccess {
                control: id,
                ..ControlAccess::default()
            })),
        );
        self.control_close(
            id,
            Some((
                ByeReason::Kicked,
                Refusal::Forbidden,
                "a person removed this program's access to the session",
            )),
        );
        self.send(conn, ControlMsg::Done);
    }

    // ---------------------------------------------------------- notices

    fn takes_notice(&self, conn: ConnId) -> bool {
        self.h
            .port(conn)
            .is_some_and(|i| i.features & features::CONTROL != 0 && i.peer.kind != PeerKind::Shared)
    }

    /// The list for a client that is an admin or not (a paired device's
    /// own name goes to an admin only).
    fn notice(&self, sid: SessionId, admin: bool) -> ControlMsg {
        ControlMsg::ControlNotice {
            session: sid,
            controls: self
                .ctl
                .open
                .values()
                .filter(|a| a.session == sid)
                .map(|a| a.info(admin))
                .chain(self.screen_watch_controls(sid, admin))
                .take(CONTROLS_MAX)
                .collect(),
        }
    }

    /// Tells the clients of `sid` which programs control it: the ones that
    /// negotiated the control calls, and never a guest.
    pub(super) fn control_notice(&mut self, sid: SessionId) {
        self.ctl.owed.remove(&sid);
        let Some(s) = self.sessions.get(&sid) else {
            self.ctl.noticed.remove(&sid);
            return;
        };
        self.ctl.noticed.insert(sid, Instant::now());
        let to: Vec<ConnId> = s
            .clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter(|slot| !slot.guest)
            .filter_map(|slot| slot.conn)
            .filter(|c| self.takes_notice(*c))
            .collect();
        if to.is_empty() {
            return;
        }
        let (mut admins, mut others) = (None, None);
        for c in to {
            let admin = self.peer_is_admin(c);
            let slot = if admin { &mut admins } else { &mut others };
            let m = slot.get_or_insert_with(|| self.notice(sid, admin)).clone();
            self.send(c, m);
        }
    }

    /// The same after a write, which changes only counters: at most once
    /// in [`NOTICE_EVERY`].
    fn control_notice_soon(&mut self, sid: SessionId) {
        let now = Instant::now();
        match self.ctl.noticed.get(&sid).copied() {
            Some(last) if now.saturating_duration_since(last) < NOTICE_EVERY => {
                self.ctl.owed.entry(sid).or_insert(last + NOTICE_EVERY);
            }
            _ => self.control_notice(sid),
        }
    }

    /// A client attached to `sid`: it is told what controls the session,
    /// also when nothing does, since what it knew may be old.
    pub(super) fn control_notice_to(&self, conn: ConnId, sid: SessionId) {
        if self.takes_notice(conn) && !self.is_guest(conn) {
            self.send(conn, self.notice(sid, self.peer_is_admin(conn)));
        }
    }

    // ------------------------------------------------------------ calls

    pub(super) fn call_error(&self, conn: ConnId, call: u32, name: Refusal, message: &str) {
        self.send(
            conn,
            ControlMsg::CallError {
                call,
                name,
                message: message.into(),
            },
        );
    }

    /// A pane of `session` that the daemon still holds.
    pub(super) fn control_pane(&self, session: SessionId, pane: PaneId) -> Option<PaneHandle> {
        self.panes
            .get(&pane)
            .filter(|st| st.session == Some(session))?;
        self.pane_handle(pane)
    }

    /// `PaneSend`.
    pub(super) fn pane_send(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        mode: SendMode,
        bytes: Vec<u8>,
    ) {
        if !self.control_negotiated(conn) {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NOT_NEGOTIATED,
                ErrorAbout::Request,
            );
            return;
        }
        // 1. What can be said of the message alone.
        if bytes.len() > SEND_MAX {
            let m = format!("a write is at most {SEND_MAX} bytes");
            self.call_error(conn, call, Refusal::TooLarge, &m);
            return;
        }
        if let Err(e) = control::check_send(mode, &bytes) {
            self.call_error(conn, call, Refusal::Invalid, e.message());
            return;
        }
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return;
        }
        let room = self
            .ctl
            .by_conn
            .get(&conn)
            .and_then(|id| self.ctl.open.get(id))
            .map(|a| a.calls.check(call, false));
        if let Some(Err(e)) = room {
            let (name, m) = e.refusal();
            self.call_error(conn, call, name, m);
            return;
        }
        // 2. The rights, and 3. the rate.
        let now = Instant::now();
        let held = self.ctl.by_conn.get(&conn).copied();
        let checked = match held.and_then(|id| self.ctl.open.get_mut(&id)) {
            Some(att) => att.may_send(now).map(|()| att.id),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT)),
        };
        let id = match checked {
            Ok(v) if self.guest_may_still_write(v) => v,
            Ok(_) => {
                self.call_error(conn, call, Refusal::Forbidden, ACCESS_TAKEN);
                return;
            }
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        // The rest in the order of the writes of this attachment: the
        // pane, the access log, the bytes.
        self.write_arrived(id, call, pane, write::What::Send { mode, bytes });
    }

    /// The checks of a write (`PaneSend`, `PaneInput`) that come before its
    /// pane, in `pane_send`'s order: the call's number, room for it, the
    /// right to write and the write rate, and an account's access that
    /// was taken away. `Some`: the attachment's id; `None`: refused and
    /// answered.
    pub(super) fn control_admit_write(&mut self, conn: ConnId, call: u32) -> Option<u64> {
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return None;
        }
        let room = self
            .ctl
            .by_conn
            .get(&conn)
            .and_then(|id| self.ctl.open.get(id))
            .map(|a| a.calls.check(call, false));
        if let Some(Err(e)) = room {
            let (name, m) = e.refusal();
            self.call_error(conn, call, name, m);
            return None;
        }
        let now = Instant::now();
        let held = self.ctl.by_conn.get(&conn).copied();
        let checked = match held.and_then(|id| self.ctl.open.get_mut(&id)) {
            Some(att) => att.may_send(now).map(|()| att.id),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT)),
        };
        match checked {
            Ok(v) if self.guest_may_still_write(v) => Some(v),
            Ok(_) => {
                self.call_error(conn, call, Refusal::Forbidden, ACCESS_TAKEN);
                None
            }
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                None
            }
        }
    }

    /// The checks of a read that come before its pane, in
    /// `pane_capture`'s order: the call's number, then `right` and the
    /// read rate. `Some`: the attachment's id and session; `None`: refused
    /// and answered.
    pub(super) fn control_admit_read(
        &mut self,
        conn: ConnId,
        call: u32,
        right: u8,
    ) -> Option<(u64, SessionId)> {
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return None;
        }
        let now = Instant::now();
        let held = self.ctl.by_conn.get(&conn).copied();
        let checked = match held.and_then(|id| self.ctl.open.get_mut(&id)) {
            Some(att) => att.may_read(right, now).map(|()| (att.id, att.session)),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT)),
        };
        match checked {
            Ok(v) => Some(v),
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                None
            }
        }
    }

    /// A write that was refused after its pane was found.
    fn control_refused(&self, id: u64, name: Refusal, more: ControlAccess) {
        if let Some(att) = self.ctl.open.get(&id) {
            self.control_log(att.record(AccessAction::ControlRefused, Some(name.name()), more));
        }
    }

    /// `PaneCapture`.
    pub(super) fn pane_capture(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        what: CaptureWhat,
        max_rows: u16,
        max_bytes: u32,
    ) {
        if !self.control_negotiated(conn) {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NOT_NEGOTIATED,
                ErrorAbout::Request,
            );
            return;
        }
        // 1. What can be said of the message alone.
        let (right, empty) = match what {
            CaptureWhat::Screen => (Rights::READ_SCREEN, false),
            CaptureWhat::Tail { rows } => (Rights::READ_HISTORY, rows == 0),
            CaptureWhat::Rows { count, .. } => (Rights::READ_HISTORY, count == 0),
            CaptureWhat::Command { .. } => (Rights::READ_HISTORY, false),
        };
        if empty {
            self.call_error(
                conn,
                call,
                Refusal::Invalid,
                "at least one row has to be asked for",
            );
            return;
        }
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return;
        }
        // 2. The rights, and 3. the rate.
        let now = Instant::now();
        let held = self.ctl.by_conn.get(&conn).copied();
        let checked = match held.and_then(|id| self.ctl.open.get_mut(&id)) {
            Some(att) => att.may_read(right, now).map(|()| (att.id, att.session)),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT)),
        };
        let (id, session) = match checked {
            Ok(v) => v,
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        // 4. The pane. One whose program ended can be read for as long as
        // it is shown.
        let handle = self.control_pane(session, pane);
        let (Some(h), Some(st)) = (handle, self.panes.get_mut(&pane)) else {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        };
        let instance = h.instance();
        let got = {
            let p = h.pane();
            let mut t = p.lock();
            let sel = selection(what, &mut st.records, &mut t);
            sel.and_then(|sel| {
                control::capture(&t, sel, max_rows, max_bytes).map_err(|name| {
                    let m = match name {
                        Refusal::Gap => "these rows are no longer kept, or were never written",
                        _ => "at least one row has to be asked for",
                    };
                    (name, m)
                })
            })
        };
        let c = match got {
            Ok(c) => c,
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        let rows = u32::try_from(c.rows.len()).unwrap_or(u32::MAX);
        let bytes = c.bytes as u64;
        self.control_read(id, pane, rows, bytes, || control::rows_sha256(&c.rows));
        self.send(
            conn,
            ControlMsg::PaneCaptured {
                call,
                pane,
                instance,
                epoch: c.epoch,
                first: c.first,
                rows: c.rows,
                cursor: c.cursor,
                size: c.size,
                alt_screen: c.alt_screen,
                truncated: c.truncated,
                next: ReadCursor {
                    instance,
                    epoch: c.next_epoch,
                    row: c.next,
                },
            },
        );
    }

    /// Terminal text was served to control attachment `id`: the first
    /// read of a pane is logged at once, with the hash `sha256` gives; the
    /// later ones are summed.
    pub(super) fn control_read(
        &mut self,
        id: u64,
        pane: PaneId,
        rows: u32,
        bytes: u64,
        sha256: impl FnOnce() -> String,
    ) {
        let now = Instant::now();
        let Some(att) = self.ctl.open.get_mut(&id) else {
            return;
        };
        let mut records = att.sums_due(Some(now));
        if att.count_read(pane, rows, bytes, now) {
            records.push(att.record(
                AccessAction::ControlCapture,
                None,
                ControlAccess {
                    pane: Some(pane.0),
                    rows: Some(rows),
                    bytes: Some(bytes),
                    calls: Some(1),
                    sha256: Some(sha256()),
                    ..ControlAccess::default()
                },
            ));
        }
        for r in records {
            self.control_log(r);
        }
    }

    /// The session whose command records a connection on the control side
    /// may read, after the right. The rate is the one every connection has
    /// for this request, not the rate of captures.
    pub(super) fn control_history(
        &self,
        conn: ConnId,
    ) -> Result<(u64, SessionId), (Refusal, &'static str)> {
        let held = self.ctl.by_conn.get(&conn).copied();
        match held.and_then(|id| self.ctl.open.get(&id)) {
            Some(att) if att.rights.has(Rights::READ_HISTORY) => Ok((att.id, att.session)),
            Some(_) => Err((
                Refusal::Forbidden,
                "this connection may not read the commands of a pane",
            )),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT)),
        }
    }

    /// Command records were served to control attachment `id`: `bytes` of
    /// command and folder text. It counts as a read of the pane.
    pub(super) fn control_read_commands(&mut self, id: u64, pane: PaneId, text: &[&str]) {
        let bytes = text.iter().map(|s| s.len() as u64).sum();
        self.control_read(id, pane, 0, bytes, || {
            control::sha256_hex(text.join("\n").as_bytes())
        });
    }

    // ----------------------------------------------------------- events

    /// Whether a connection on the control side may subscribe to events:
    /// `None` for any other connection.
    pub(super) fn control_may_subscribe(&self, conn: ConnId) -> Option<bool> {
        if !self.ctl.side.contains(&conn) {
            return None;
        }
        Some(
            self.ctl
                .by_conn
                .get(&conn)
                .and_then(|id| self.ctl.open.get(id))
                .is_some_and(|a| a.rights.has(Rights::READ_SCREEN)),
        )
    }

    /// Whether a connection on the control side gets an event of type
    /// `kind` raised in `session`: `None` for any other connection.
    ///
    /// It gets what happens in the panes of its own session and nothing
    /// else: no client, device, host or session event. All of it needs
    /// the right to read the screen; what tells of the commands typed
    /// needs the right to read history as well.
    pub(super) fn control_takes_event(
        &self,
        conn: ConnId,
        session: Option<SessionId>,
        kind: &str,
    ) -> Option<bool> {
        if !self.ctl.side.contains(&conn) {
            return None;
        }
        let commands = kind.starts_with("shell.") || kind.starts_with("command.");
        Some(
            control::is_pane_event(kind)
                && self
                    .ctl
                    .by_conn
                    .get(&conn)
                    .and_then(|id| self.ctl.open.get(id))
                    .is_some_and(|a| {
                        session == Some(a.session)
                            && a.rights.has(Rights::READ_SCREEN)
                            && (!commands || a.rights.has(Rights::READ_HISTORY))
                    }),
        )
    }

    // --------------------------------------------------------- settings

    /// The owner's settings changed. The rights a connection without a
    /// token gets hold for new opens, the text in the access log for new
    /// records. Turned off, every control attachment closes at once.
    pub(super) fn control_settings(&mut self, s: ControlSettings) {
        #[cfg(test)]
        let s = ControlSettings {
            test_waits: self.cfg.control.test_waits,
            ..s
        };
        self.cfg.control = s;
        self.h.set_control_offered(s.enabled);
        if s.enabled {
            return;
        }
        self.screen_watch_forbid_all();
        let ids: Vec<u64> = self.ctl.open.keys().copied().collect();
        for id in ids {
            self.control_close(
                id,
                Some((ByeReason::Kicked, Refusal::Forbidden, CONTROL_OFF)),
            );
        }
        let waiting: Vec<ConnId> = self.ctl.waiting.keys().copied().collect();
        for conn in waiting {
            self.error(conn, ErrorCode::Forbidden, CONTROL_OFF, ErrorAbout::Request);
            self.control_drop(conn);
        }
    }

    // ----------------------------------------------------------- timers

    pub(super) fn control_timers(&mut self, now: Instant) {
        let late: Vec<ConnId> = self
            .ctl
            .waiting
            .iter()
            .filter(|(_, until)| **until <= now)
            .map(|(c, _)| *c)
            .collect();
        for conn in late {
            let m = self.client_limit_message();
            self.error(conn, ErrorCode::Limit, &m, ErrorAbout::Request);
            self.control_drop(conn);
        }
        let due: Vec<SessionId> = self
            .ctl
            .owed
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(s, _)| *s)
            .collect();
        for sid in due {
            self.control_notice(sid);
        }
        let mut records = Vec::new();
        for att in self.ctl.open.values_mut() {
            records.extend(att.sums_due(Some(now)));
        }
        for r in records {
            self.control_log(r);
        }
        self.calls_due(now);
        self.plugin_due(now);
        self.tokens_due();
    }

    /// When [`Self::control_timers`] next has something to do.
    pub(super) fn control_deadline(&self) -> Option<Instant> {
        let sums = self.ctl.open.values().flat_map(|a| {
            a.captures
                .values()
                .filter(|s| s.calls > 0)
                .map(|s| s.since + control::CAPTURE_LOG_EVERY)
        });
        self.ctl
            .waiting
            .values()
            .copied()
            .chain(self.ctl.owed.values().copied())
            .chain(sums)
            .chain(self.calls_deadline())
            .chain(self.tokens_deadline())
            .chain(self.plugin_deadline())
            .min()
    }
}

/// The rows a capture of `what` takes in a pane with command records
/// `records` and engine `t`: a command's rows are found in its records.
pub(super) fn selection(
    what: CaptureWhat,
    records: &mut crate::actor::commands::PaneRecords,
    t: &mut crabitty_vt_core::Terminal,
) -> Result<Selection, (Refusal, &'static str)> {
    match what {
        CaptureWhat::Screen => Ok(Selection::Screen),
        CaptureWhat::Tail { rows } => Ok(Selection::Tail(rows)),
        CaptureWhat::Rows {
            epoch,
            first,
            count,
        } => Ok(Selection::Rows {
            epoch,
            first,
            count,
        }),
        CaptureWhat::Command { record } => {
            rows::sweep(&mut records.ring, t);
            let found = record.checked_sub(1).and_then(|before| {
                records
                    .ring
                    .after(before, 1)
                    .next()
                    .filter(|r| r.id == record)
                    .map(|r| rows::rows_of(r, t))
            });
            match found {
                Some(CommandRows::Known {
                    epoch,
                    first,
                    end,
                    clipped,
                }) => Ok(Selection::Span {
                    epoch,
                    first,
                    end,
                    clipped,
                }),
                Some(CommandRows::Lost(_)) => {
                    Err((Refusal::Gap, "the output of this command is no longer kept"))
                }
                None => Err((Refusal::NotFound, "no such command in this pane")),
            }
        }
    }
}

mod calls;
mod plugin;
mod tokens;
mod write;

pub(super) use write::What;

#[cfg(test)]
mod tests;
