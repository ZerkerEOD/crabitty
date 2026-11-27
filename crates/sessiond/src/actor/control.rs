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
    CONTROLS_MAX, CaptureWhat, ControlInfo, ControlTransport, ReadCursor, Rights, RowText,
    SEND_ASK_MAX, SEND_MAX, SendMode,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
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
/// A plugin question nobody answered keeps a client from being shown a
/// write a little longer than the connection's gate does, so that the
/// write is never sent while the gate would still drop it.
const PLUGIN_PROMPT_SLACK: Duration = Duration::from_secs(1);

const NOT_NEGOTIATED: &str = "the control calls were not negotiated";
const CONTROL_OFF: &str = "control by other programs is turned off on this host";
const NO_ATTACHMENT: &str = "this connection controls no session";
const NO_PANE: &str = "no such pane in this session";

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
    /// The pause after a person denied its writes.
    tired: control::approve::Tired,
    /// The panes a person allowed it to write to for the session, with
    /// the program (instance) that was running then.
    grants: HashMap<PaneId, Instance>,
    /// The name of the token it opened with.
    token: Option<String>,
}

impl Attachment {
    fn info(&self) -> ControlInfo {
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
            session_grants: u16::try_from(self.grants.len()).unwrap_or(u16::MAX),
        }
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
            detail: detail.map(str::to_owned),
            control: Some(Box::new(ControlAccess {
                control: self.id,
                ..more
            })),
        }
    }

    /// The rights and the rate of a write of `len` bytes. `Ok(true)`: a
    /// person has to allow it.
    fn may_send(&mut self, len: usize, now: Instant) -> Result<bool, (Refusal, String)> {
        if !self.rights.any(Rights::WRITE | Rights::WRITE_ASK) {
            return Err((
                Refusal::Forbidden,
                "this connection may not write to panes".into(),
            ));
        }
        let asks = !self.rights.has(Rights::WRITE);
        if asks && len > SEND_ASK_MAX {
            return Err((
                Refusal::TooLarge,
                format!("a write that a person has to allow is at most {SEND_ASK_MAX} bytes"),
            ));
        }
        if !self.write_rate.try_take(now, 1) {
            return Err((
                Refusal::Limited,
                "too many writes; try again in a moment".into(),
            ));
        }
        Ok(asks)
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

/// How a control attachment's connection is shown; `None` for a peer from
/// another account, which may not open one.
const fn transport(kind: PeerKind) -> Option<ControlTransport> {
    match kind {
        PeerKind::Local => Some(ControlTransport::Local),
        PeerKind::Ssh => Some(ControlTransport::Ssh),
        PeerKind::Tls => Some(ControlTransport::Tls),
        PeerKind::Broker => Some(ControlTransport::Broker),
        PeerKind::Shared => None,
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
    /// The writes and the mints that wait for a person, by session.
    asks: control::approve::Asks<write::Asker>,
    /// The plugin questions open at a client (the plugin host's
    /// `ConfirmRequest`), and since when: no write is shown there before
    /// it is answered.
    plugin_prompts: HashMap<ConnId, (u64, Instant)>,
    /// The tokens, their store and the requests about them.
    tokens: tokens::Tokens,
    /// The lines of terminal text served to outside readers, per session
    /// (the replay guard). A session has a table once it had such a
    /// reader; the table goes when the session ends.
    served: HashMap<SessionId, control::replay::Served>,
    /// The reads and writes of the daemon's plugins (`plugin.rs`).
    plugins: plugin::PluginAccess,
}

impl Actor {
    // ------------------------------------------------------- the pools

    /// The connections that count as clients: all but the ones that hold
    /// a control attachment or were let in to open one, and those of other
    /// accounts, which have limits of their own. A connection that has not
    /// said yet what it is counts as a client.
    pub(super) fn client_places(&self) -> usize {
        self.accepted
            .len()
            .saturating_sub(self.ctl.by_conn.len() + self.ctl.waiting.len() + self.guest_count())
    }

    /// Whether a connection that finds no client place may come in to
    /// open a control attachment: the pool of those has room for it.
    pub(super) fn control_may_wait(&self, conn: ConnId) -> bool {
        self.cfg.control.enabled
            && self.control_negotiated(conn)
            && !self.is_guest(conn)
            && self.ctl.open.len() + self.ctl.waiting.len() < self.cfg.limits.control as usize
    }

    /// Lets `conn` in past the client limit, to open a control attachment
    /// within [`OPEN_WAIT`].
    pub(super) fn control_wait(&mut self, conn: ConnId) {
        self.ctl.waiting.insert(conn, Instant::now() + OPEN_WAIT);
    }

    fn control_negotiated(&self, conn: ConnId) -> bool {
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
        if !self.cfg.control.enabled {
            return refuse(self, ErrorCode::Forbidden, CONTROL_OFF, request);
        }
        let Some(info) = self.conn_info(conn) else {
            return false;
        };
        let Some(shown) = transport(info.peer.kind) else {
            return refuse(
                self,
                ErrorCode::Forbidden,
                crate::conn::GUEST_REFUSED,
                request,
            );
        };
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
        let rights = control::granted(control::ceiling(info.peer.role_ceiling), grant, want);
        if rights.is_empty() {
            return refuse(
                self,
                ErrorCode::Forbidden,
                "none of the rights asked for is allowed for this connection",
                about,
            );
        }
        let in_session = self.ctl.open.values().filter(|a| a.session == sid).count();
        // The places promised to connections that were let in to open one
        // are taken.
        let in_daemon = self.ctl.open.len() + self.ctl.waiting.len();
        if let Err(e) = self.cfg.limits.check_control(in_session, in_daemon) {
            self.access(
                Some(conn),
                AccessAction::Refused,
                Some(sid),
                Some("control limit".into()),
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
            tired: control::approve::Tired::default(),
            grants: HashMap::new(),
            token: via.as_ref().map(|(name, _, _)| name.clone()),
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
        self.control_log(att.record(AccessAction::ControlClose, None, ControlAccess::default()));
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
        if self.ctl.plugin_prompts.remove(&conn).is_some() {
            self.asks_pump();
        }
        if let Some(id) = self.ctl.by_conn.get(&conn).copied() {
            self.control_close(id, None);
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
        self.ctl.served.remove(&sid);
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

    fn notice(&self, sid: SessionId) -> ControlMsg {
        ControlMsg::ControlNotice {
            session: sid,
            controls: self
                .ctl
                .open
                .values()
                .filter(|a| a.session == sid)
                .take(CONTROLS_MAX)
                .map(Attachment::info)
                .collect(),
        }
    }

    /// Tells the clients of `sid` which programs control it: the ones that
    /// negotiated the control calls, and never a guest.
    fn control_notice(&mut self, sid: SessionId) {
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
        let m = self.notice(sid);
        for c in to {
            self.send(c, m.clone());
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
            self.send(conn, self.notice(sid));
        }
    }

    // ------------------------------------------------------------ calls

    fn call_error(&self, conn: ConnId, call: u32, name: Refusal, message: &str) {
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
    fn control_pane(&self, session: SessionId, pane: PaneId) -> Option<PaneHandle> {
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
            Some(att) => att.may_send(bytes.len(), now).map(|_| att.id),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT.to_owned())),
        };
        let id = match checked {
            Ok(v) => v,
            Err((name, m)) => {
                self.call_error(conn, call, name, &m);
                return;
            }
        };
        // The rest in the order of the writes of this attachment: the
        // pane, a person, the access log, the bytes.
        self.write_arrived(id, call, pane, write::What::Send { mode, bytes });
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
            let sel = match what {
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
                    rows::sweep(&mut st.records.ring, &mut t);
                    let found = record.checked_sub(1).and_then(|before| {
                        st.records
                            .ring
                            .after(before, 1)
                            .next()
                            .filter(|r| r.id == record)
                            .map(|r| rows::rows_of(r, &t))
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
            };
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
        self.served_rows(session, pane, &c.rows, None);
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
    fn control_read(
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
        self.served_text_to(id, pane, text);
    }

    // ----------------------------------------------------- replay guard

    /// Rows of `pane` (and the unfinished row `tail`) went to an outside
    /// reader of `session`: their lines are noted for the replay guard.
    /// One pass over the text, after it was read and outside the pane's
    /// lock.
    pub(in crate::actor) fn served_rows(
        &mut self,
        session: SessionId,
        pane: PaneId,
        rows: &[RowText],
        tail: Option<&str>,
    ) {
        if rows.is_empty() && tail.is_none_or(str::is_empty) {
            return;
        }
        let now = Instant::now();
        let t = self.ctl.served.entry(session).or_default();
        t.note_rows(pane, rows.iter().map(|r| (r.text.as_str(), r.wrapped)), now);
        if let Some(tail) = tail {
            t.note_text(pane, tail, now);
        }
    }

    /// Text of `pane` (lines split at line feeds) went to an outside
    /// reader of `session`: its lines are noted for the replay guard.
    pub(in crate::actor) fn served_text(
        &mut self,
        session: SessionId,
        pane: PaneId,
        text: &[&str],
    ) {
        if text.iter().all(|t| t.is_empty()) {
            return;
        }
        let now = Instant::now();
        let t = self.ctl.served.entry(session).or_default();
        for s in text {
            t.note_text(pane, s, now);
        }
    }

    /// An event notice (`json`, the envelope) about a pane of `session`
    /// went to an outside reader: the text it carries from the terminal
    /// (every path its `untrusted` list names, and the pane's title and
    /// folder and the command line in any case) is noted for the replay
    /// guard as text of the pane the notice is about. A notice that names
    /// no pane carries no pane text and notes nothing.
    pub(in crate::actor) fn served_event(&mut self, session: SessionId, json: &str) {
        use serde_json::Value;
        let Ok(v) = serde_json::from_str::<Value>(json) else {
            return;
        };
        let Some(pane) = v.pointer("/pane/id").and_then(Value::as_u64) else {
            return;
        };
        let listed = v
            .get("untrusted")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|p| format!("/{}", p.replace('.', "/")));
        let mut paths: Vec<String> = ["/pane/title", "/pane/cwd", "/data/command"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        for p in listed {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        let texts: Vec<&str> = paths
            .iter()
            .filter_map(|p| v.pointer(p).and_then(Value::as_str))
            .collect();
        self.served_text(session, PaneId(pane), &texts);
    }

    /// The same for the session of control attachment `id`.
    pub(super) fn served_text_to(&mut self, id: u64, pane: PaneId, text: &[&str]) {
        if let Some(session) = self.ctl.open.get(&id).map(|a| a.session) {
            self.served_text(session, pane, text);
        }
    }

    /// The replay guard's check of a write from outside to a pane of
    /// `session`, as the pane would get it: the pane a line it holds was
    /// served from, or `None`. It can only add a person to a write; it
    /// never takes one away and never allows anything.
    pub(in crate::actor) fn replay_check(
        &mut self,
        session: SessionId,
        bytes: &[u8],
    ) -> Option<PaneId> {
        // What the daemon's plugins were handed off this thread first: the
        // table is shared, so a line a plugin read holds a program's write
        // as much as a plugin's.
        self.plugin_handed_take();
        let t = self.ctl.served.get_mut(&session)?;
        t.check(bytes, Instant::now()).verdict.held()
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
            test_write: self.cfg.control.test_write,
            test_waits: self.cfg.control.test_waits,
            ..s
        };
        self.cfg.control = s;
        self.h.set_control_offered(s.enabled);
        if !s.session_grant {
            // "Allow for this session" was turned off: what was allowed
            // that way ends now, so that every write is asked for again.
            let mut changed = Vec::new();
            for att in self.ctl.open.values_mut() {
                if !att.grants.is_empty() {
                    att.grants.clear();
                    if !changed.contains(&att.session) {
                        changed.push(att.session);
                    }
                }
            }
            for sid in changed {
                self.control_notice(sid);
            }
        }
        if s.enabled {
            return;
        }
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
        // Plugin questions nobody answered free their client after the
        // gate of the connection reopened.
        let expiry = crate::credits::PROMPT_GATE_EXPIRY + PLUGIN_PROMPT_SLACK;
        let before = self.ctl.plugin_prompts.len();
        self.ctl
            .plugin_prompts
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < expiry);
        if self.ctl.plugin_prompts.len() != before {
            self.asks_pump();
        }
        self.asks_due(now);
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
            .chain(self.ctl.asks.deadline())
            .chain(self.tokens_deadline())
            .chain(self.plugin_deadline())
            .chain(
                self.ctl
                    .plugin_prompts
                    .values()
                    .map(|(_, at)| *at + crate::credits::PROMPT_GATE_EXPIRY + PLUGIN_PROMPT_SLACK),
            )
            .min()
    }
}

mod calls;
mod plugin;
mod tokens;
mod write;

#[cfg(test)]
mod tests;
