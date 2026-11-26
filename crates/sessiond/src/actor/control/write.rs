//! The writes of a control attachment (`PaneSend`, `PaneRun`) from the
//! moment their message, rights and rate were checked to the moment their
//! bytes reach the pane or they are refused.
//!
//! A write never holds the actor. It sits in its attachment's table of
//! calls and goes through these stages:
//!
//! 1. **Behind**: an earlier write of the same attachment is not decided
//!    yet. The writes of one attachment are made in the order they came.
//! 2. Its turn: the pane is looked at, and the bytes are built once (the
//!    paste encoding, the bracket sequences and the carriage return of a
//!    run). That one buffer is what a person is shown, what is hashed and
//!    logged, and what is written; nothing is built again later.
//! 3. **Asking**: when the attachment holds `write_ask` and not `write`,
//!    and no grant of a person covers the pane, the request waits in the
//!    line of its session (`control::approve`) and is shown to one person.
//!    A write the replay guard holds (`control::replay`: it repeats text
//!    the daemon just served to an outside reader) is asked for whatever
//!    the rights and grants, never offers a grant, and answers `held`
//!    where another would answer `no_approver`.
//!    After an allow the pane is looked at again (for a run, the whole
//!    prompt); a change of the paste mode refuses the write rather than
//!    write other bytes.
//! 4. **Logging**: the access-log record is handed to the log's writer. A
//!    full queue gives it back, and it is handed again every
//!    [`LOG_RETRY`] until it is taken or [`ControlSettings::log_wait`]
//!    passed (then `failed`, nothing written).
//! 5. The bytes are written, once, in one piece.
//!
//! [`ControlSettings::log_wait`]: crate::control::ControlSettings::log_wait

use std::time::{Duration, Instant};

use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{
    APPROVAL_BYTES_MAX, Approval, ApprovalChoice, ApprovalEnd, ApprovalKind, Rights, SendMode,
};
use crabitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId};
use crabitty_session_proto::msg::{ControlMsg, Role};
use crabitty_vt_core::Screen;

use super::super::{Actor, core_pane, now_ms};
use super::calls::{Call, Run};
use crate::control::approve::{Gone, Place, Verdict};
use crate::control::calls::{self as pure, PromptFacts};
use crate::control::{self};
use crate::msg::{AccessAction, AccessRecord, ConnId, ControlAccess, Handed};
use crate::panes::PaneHandle;

/// How often a record the log's queue gave back is handed again.
pub(super) const LOG_RETRY: Duration = Duration::from_millis(10);

/// Who waits for a person's answer: a write of a control attachment
/// (its id and call), a mint of a token that writes without asking
/// (its ticket, `tokens.rs`), or a write of a plugin of the daemon that
/// the replay guard held (its ticket, `plugin.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::actor) enum Asker {
    /// Write `call` of control attachment `id`.
    Write(u64, u32),
    /// The mint with this ticket.
    Mint(u64),
    /// The plugin's write with this ticket.
    Plugin(u64),
}

/// What a write asks for.
pub(in crate::actor) enum What {
    /// `PaneSend`.
    Send {
        /// As they are, or as a paste.
        mode: SendMode,
        /// The caller's bytes.
        bytes: Vec<u8>,
    },
    /// `PaneRun`.
    Run {
        /// The command line.
        command: String,
        /// How long to wait for its end.
        timeout_ms: u32,
        /// How much of its output to return.
        max_output: u32,
    },
}

/// The one buffer of a write, and what it was built against.
struct Built {
    out: Vec<u8>,
    instance: Instance,
    /// The pane's program asked for bracketed paste when it was built.
    paste: bool,
}

/// Where a write is.
enum Stage {
    Behind,
    Asking {
        built: Built,
    },
    Logging {
        built: Built,
        approval: Approval,
        record: Option<AccessRecord>,
        give_up: Instant,
        next: Instant,
    },
}

/// One write of a control attachment that is not written yet.
pub(in crate::actor) struct Write {
    pane: PaneId,
    what: What,
    stage: Stage,
    /// The replay guard held it: the pane its text was served from.
    held: Option<PaneId>,
}

impl Write {
    pub(super) const fn pane(&self) -> PaneId {
        self.pane
    }

    /// When the timers have to look at it: only while its record waits
    /// for room in the log. A request to a person has its own deadline in
    /// the line of its session.
    pub(super) fn until(&self) -> Option<Instant> {
        match &self.stage {
            Stage::Logging { next, .. } => Some(*next),
            Stage::Behind | Stage::Asking { .. } => None,
        }
    }

    const fn is_run(&self) -> bool {
        matches!(self.what, What::Run { .. })
    }

    /// Whether the bytes depend on the paste mode of the pane.
    const fn pasted(&self) -> bool {
        matches!(
            self.what,
            What::Run { .. }
                | What::Send {
                    mode: SendMode::Paste,
                    ..
                }
        )
    }

    fn built(&self) -> Option<&Built> {
        match &self.stage {
            Stage::Behind => None,
            Stage::Asking { built } | Stage::Logging { built, .. } => Some(built),
        }
    }

    /// The refusal when nobody can be asked: a held write says that it
    /// was held.
    const fn nobody(&self, message: &'static str) -> (Refusal, &'static str) {
        if self.held.is_some() {
            (Refusal::Held, HELD_NOBODY)
        } else {
            (Refusal::NoApprover, message)
        }
    }
}

/// The answer to a held write that nobody can allow. It does not say
/// which text was found: only that the write repeats some.
const HELD_NOBODY: &str = "this write repeats text the terminal showed a moment ago, \
     and nobody is there to allow it; nothing was written";

/// What the access log says of a write's bytes.
fn about(w: &Write, out: &[u8]) -> ControlAccess {
    ControlAccess {
        pane: Some(w.pane.0),
        bytes: Some(out.len() as u64),
        sha256: Some(control::sha256_hex(out)),
        replay_of: w.held.map(|p| p.0),
        ..ControlAccess::default()
    }
}

/// The name the access log gives a person's decision.
const fn approval_name(a: Approval) -> &'static str {
    a.name()
}

impl Actor {
    // ------------------------------------------------------------ arrive

    /// A write whose message, room, rights and rate were checked: it joins
    /// the line of its attachment, and the first of the line goes on.
    pub(in crate::actor) fn write_arrived(&mut self, id: u64, call: u32, pane: PaneId, what: What) {
        let Some(att) = self.ctl.open.get_mut(&id) else {
            return;
        };
        let w = Write {
            pane,
            what,
            stage: Stage::Behind,
            held: None,
        };
        if att
            .calls
            .insert(call, false, Call::Write(Box::new(w)))
            .is_err()
        {
            return;
        }
        att.line.push_back(call);
        self.write_pump(id);
    }

    /// Starts the writes of attachment `id` whose turn it is: the first of
    /// its line, as long as each one is decided at once.
    pub(super) fn write_pump(&mut self, id: u64) {
        loop {
            let Some(att) = self.ctl.open.get_mut(&id) else {
                return;
            };
            let Some(&call) = att.line.front() else {
                return;
            };
            match att.calls.get(call) {
                Some(Call::Write(w)) if matches!(w.stage, Stage::Behind) => {}
                Some(Call::Write(_)) => return,
                _ => {
                    att.line.pop_front();
                    continue;
                }
            }
            let Some(Call::Write(w)) = att.calls.remove(call) else {
                return;
            };
            if let Some(w) = self.write_start(id, call, *w) {
                if let Some(att) = self.ctl.open.get_mut(&id) {
                    let _ = att.calls.insert(call, false, Call::Write(Box::new(w)));
                }
                self.asks_pump();
                return;
            }
            if let Some(att) = self.ctl.open.get_mut(&id) {
                att.line.retain(|c| *c != call);
            }
        }
    }

    /// Takes write `call` of attachment `id` out of its table and line.
    fn write_take(&mut self, id: u64, call: u32) -> Option<Write> {
        let att = self.ctl.open.get_mut(&id)?;
        if !matches!(att.calls.get(call), Some(Call::Write(_))) {
            return None;
        }
        att.line.retain(|c| *c != call);
        match att.calls.remove(call) {
            Some(Call::Write(w)) => Some(*w),
            _ => None,
        }
    }

    fn write_put(&mut self, id: u64, call: u32, w: Write) {
        if let Some(att) = self.ctl.open.get_mut(&id) {
            let _ = att.calls.insert(call, false, Call::Write(Box::new(w)));
            if !att.line.contains(&call) {
                att.line.push_front(call);
            }
        }
    }

    // ------------------------------------------------------------- start

    /// The write's turn came: the pane, the bytes, then a person or the
    /// log. `Some`: it waits (and is put back by the caller).
    fn write_start(&mut self, id: u64, call: u32, mut w: Write) -> Option<Write> {
        let att = self.ctl.open.get(&id)?;
        let (conn, session, rights) = (att.conn, att.session, att.rights);
        let pane = w.pane;
        // 4. The pane: one of this session, whose program still runs.
        let Some(h) = self.control_pane(session, pane) else {
            self.call_error(conn, call, Refusal::NotFound, super::NO_PANE);
            return None;
        };
        if self.pane_exited_now(pane) {
            self.call_error(
                conn,
                call,
                Refusal::PaneExited,
                "the program in this pane has ended",
            );
            return None;
        }
        let built = self.write_build(id, conn, call, session, &h, &w)?;
        // 5. The replay guard. A narrow check and an aid, not a boundary:
        // a write that holds a line the daemon just served to an outside
        // reader goes to a person below, whatever the writer's rights or
        // grants. It only ever adds a person; everything after an allow
        // (the second look at the pane, the log first, the shown bytes
        // once) stays as for any write.
        w.held = self.replay_check(session, &built.out);
        if w.held.is_some() {
            self.control_held(id, &w, &built.out);
        } else {
            // 6. A person, unless the attachment may write without asking
            // or a person allowed this pane for the session.
            if rights.has(Rights::WRITE) {
                return self.write_log(id, call, w, built, Approval::NotNeeded, None);
            }
            let granted = self
                .ctl
                .open
                .get(&id)
                .and_then(|a| a.grants.get(&pane))
                .is_some_and(|i| *i == built.instance);
            if granted {
                return self.write_log(id, call, w, built, Approval::SessionGrant, None);
            }
        }
        let refuse = |a: &Self, name: Refusal, approval: Option<&'static str>, m: &str| {
            a.control_refused(
                id,
                name,
                ControlAccess {
                    approval,
                    ..about(&w, &built.out)
                },
            );
            a.call_error(conn, call, name, m);
        };
        let now = Instant::now();
        let paused = self
            .ctl
            .open
            .get(&id)
            .map_or(Ok(()), |a| a.tired.check(now));
        if let Err(left) = paused {
            let m = format!(
                "a person denied this program's last writes; it may ask again in {} seconds",
                left.as_secs().max(1)
            );
            refuse(self, Refusal::Limited, None, &m);
            return None;
        }
        // What a person is shown is exactly what is written, so a buffer a
        // prompt cannot hold is not asked for (the limits of a write that
        // asks keep it below; this holds should they change).
        if built.out.len() > APPROVAL_BYTES_MAX {
            let (name, m) = if w.held.is_some() {
                (
                    Refusal::Held,
                    "this write repeats text the terminal showed a moment ago, \
                     and it is too large to show to a person; nothing was written",
                )
            } else {
                (
                    Refusal::TooLarge,
                    "this write is too large to show to a person",
                )
            };
            refuse(self, name, None, m);
            return None;
        }
        if self.approver(session).is_none() {
            let (name, m) = w.nobody("nobody is there to allow this write");
            refuse(self, name, Some(Refusal::NoApprover.name()), m);
            return None;
        }
        let until = now + self.cfg.control.approval_wait();
        // A held write never offers "Allow for this session".
        let may_grant = self.cfg.control.session_grant && w.held.is_none();
        let pushed = self
            .ctl
            .asks
            .push(session.0, Asker::Write(id, call), until, may_grant);
        if pushed.is_err() {
            refuse(
                self,
                Refusal::Limit,
                None,
                "too many writes wait for a person to allow them",
            );
            return None;
        }
        w.stage = Stage::Asking { built };
        Some(w)
    }

    /// The prompt facts of a run in `pane` now.
    fn run_facts(&self, session: SessionId, pane: PaneId, h: &PaneHandle) -> Option<PromptFacts> {
        let st = self.panes.get(&pane)?;
        let jobs = self
            .sessions
            .get(&session)
            .and_then(|s| s.layout.jobs(core_pane(pane)))
            .cloned()
            .unwrap_or_default();
        let p = h.pane();
        let t = p.lock();
        let c = t.cursor();
        Some(PromptFacts {
            exited: st.exited.is_some(),
            alt_screen: t.active_screen() == Screen::Alternate,
            level: st.records.ring.level(),
            integrated: super::calls::sends_starts(st.integrated, &st.program),
            at_prompt: jobs.at_prompt,
            input_at: jobs.input_at,
            cursor: (t.grid().active_row_id(c.row).0, c.col),
            secret: jobs.token.is_some(),
            fresh: jobs.fresh,
            busy: self.ctl.runs.contains_key(&pane),
        })
    }

    /// Builds the one buffer of a write; `None` when it was refused (and
    /// answered).
    fn write_build(
        &self,
        id: u64,
        conn: ConnId,
        call: u32,
        session: SessionId,
        h: &PaneHandle,
        w: &Write,
    ) -> Option<Built> {
        let pane = w.pane;
        let instance = h.instance();
        match &w.what {
            What::Send { mode, bytes } => {
                let (out, paste) = {
                    let p = h.pane();
                    let t = p.lock();
                    (
                        control::encode_send(&t, *mode, bytes.clone()),
                        t.input_modes().bracketed_paste,
                    )
                };
                match out {
                    Ok(out) => Some(Built {
                        out,
                        instance,
                        paste,
                    }),
                    Err(e) => {
                        self.control_refused(
                            id,
                            Refusal::Invalid,
                            ControlAccess {
                                pane: Some(pane.0),
                                bytes: Some(bytes.len() as u64),
                                ..ControlAccess::default()
                            },
                        );
                        self.call_error(conn, call, Refusal::Invalid, e.message());
                        None
                    }
                }
            }
            What::Run { command, .. } => {
                let Some(facts) = self.run_facts(session, pane, h) else {
                    self.call_error(conn, call, Refusal::NotFound, super::NO_PANE);
                    return None;
                };
                if let Err((name, m)) = pure::may_type(&facts) {
                    self.call_error(conn, call, name, m);
                    return None;
                }
                let (out, paste) = {
                    let p = h.pane();
                    let t = p.lock();
                    (
                        pure::run_bytes(&t, command),
                        t.input_modes().bracketed_paste,
                    )
                };
                match out {
                    Ok(out) => Some(Built {
                        out,
                        instance,
                        paste,
                    }),
                    Err((name, m)) => {
                        self.control_refused(
                            id,
                            name,
                            ControlAccess {
                                pane: Some(pane.0),
                                bytes: Some(command.len() as u64),
                                ..ControlAccess::default()
                            },
                        );
                        self.call_error(conn, call, name, m);
                        None
                    }
                }
            }
        }
    }

    // --------------------------------------------------------------- log

    /// Step 8 of a write: the record goes to the log; the reservation of the
    /// pane for a run is taken now, so that no other run passes its prompt
    /// checks while this one waits for the log. `Some`: the log's queue was
    /// full.
    fn write_log(
        &mut self,
        id: u64,
        call: u32,
        mut w: Write,
        built: Built,
        approval: Approval,
        approver: Option<u64>,
    ) -> Option<Write> {
        let (text, text_cut) = if self.cfg.control.log_text {
            let (text, cut) = control::log_text(&built.out);
            (Some(text), cut.then_some(true))
        } else {
            (None, None)
        };
        let action = if w.is_run() {
            AccessAction::ControlRun
        } else {
            AccessAction::ControlSend
        };
        let record = self.ctl.open.get(&id).map(|att| {
            att.record(
                action,
                None,
                ControlAccess {
                    approval: Some(approval_name(approval)),
                    approver,
                    text,
                    text_cut,
                    ..about(&w, &built.out)
                },
            )
        });
        if w.is_run() {
            self.ctl.runs.insert(w.pane, (id, call));
        }
        let now = Instant::now();
        w.stage = Stage::Logging {
            built,
            approval,
            record,
            give_up: now + self.cfg.control.log_wait(),
            next: now,
        };
        self.write_hand(id, call, w, now)
    }

    /// Hands the write's record to the log, and writes when it was taken.
    /// `Some`: it was given back and is handed again later.
    fn write_hand(&mut self, id: u64, call: u32, mut w: Write, now: Instant) -> Option<Write> {
        let Stage::Logging {
            record,
            give_up,
            next,
            ..
        } = &mut w.stage
        else {
            return None;
        };
        let handed = match (record.take(), &self.ports.persist) {
            (Some(r), Some(p)) => p.access_try(r),
            _ => Handed::Closed,
        };
        match handed {
            Handed::Taken => {
                self.write_now(id, call, w);
                None
            }
            Handed::Full(r) if now < *give_up => {
                *record = Some(r);
                *next = now + LOG_RETRY;
                Some(w)
            }
            Handed::Full(_) | Handed::Closed => {
                self.write_unreserve(id, call, &w);
                let m = if w.is_run() {
                    "the access log cannot take the record; nothing was typed"
                } else {
                    "the access log cannot take the record; nothing was written"
                };
                self.answer_error(id, call, Refusal::Failed, m);
                None
            }
        }
    }

    /// A write whose record waits for the log is looked at again.
    pub(super) fn write_due(&mut self, id: u64, call: u32, w: Write, now: Instant) {
        if let Some(w) = self.write_hand(id, call, w, now) {
            self.write_put(id, call, w);
        } else {
            self.write_pump(id);
        }
    }

    fn write_unreserve(&mut self, id: u64, call: u32, w: &Write) {
        if w.is_run() && self.ctl.runs.get(&w.pane) == Some(&(id, call)) {
            self.ctl.runs.remove(&w.pane);
        }
    }

    /// Step 9 of a write: the log took the record, and exactly the logged bytes
    /// go to the pane, once.
    fn write_now(&mut self, id: u64, call: u32, w: Write) {
        // The token the attachment opened with ended while the record
        // waited: nothing is written, and the attachment closes.
        if self.token_lapsed(id) {
            if let Some(b) = w.built() {
                self.control_refused(id, Refusal::Forbidden, about(&w, &b.out));
            }
            self.write_unreserve(id, call, &w);
            self.answer_error(
                id,
                call,
                Refusal::Forbidden,
                "the token this program opened with has ended; nothing was written",
            );
            self.tokens_due();
            return;
        }
        // The log can keep a record waiting, and in that time the pane can
        // change: it is looked at once more, as after a person's answer, so
        // that the bytes never reach a program, a paste mode or a prompt
        // other than the one they were built for. A run's own hold on the
        // pane is put down for the look and taken again below.
        self.write_unreserve(id, call, &w);
        let checked = match (self.ctl.open.get(&id).map(|a| a.session), w.built()) {
            (Some(session), Some(b)) => self.write_recheck(session, &w, b),
            _ => return,
        };
        if let Err((name, m)) = checked {
            // The record of the write is in the log already: a second one
            // says that it did not happen.
            if let (Some(b), Stage::Logging { approval, .. }) = (w.built(), &w.stage) {
                self.control_refused(
                    id,
                    name,
                    ControlAccess {
                        approval: Some(approval_name(*approval)),
                        ..about(&w, &b.out)
                    },
                );
            }
            self.answer_error(id, call, name, m);
            return;
        }
        let Stage::Logging {
            built, approval, ..
        } = w.stage
        else {
            return;
        };
        let alive = self
            .pane_handle(w.pane)
            .filter(|_| !self.pane_exited_now(w.pane));
        let Some(h) = alive else {
            self.answer_error(
                id,
                call,
                Refusal::PaneExited,
                "the program in this pane has ended",
            );
            return;
        };
        let session = self.ctl.open.get(&id).map(|a| (a.session, a.rights));
        let Some((session, rights)) = session else {
            return;
        };
        let written = u32::try_from(built.out.len()).unwrap_or(u32::MAX);
        h.write(built.out);
        if let Some(att) = self.ctl.open.get_mut(&id) {
            att.writes = att.writes.saturating_add(1);
            att.last_write_ms = Some(now_ms());
        }
        match w.what {
            What::Send { .. } => {
                self.answer(
                    id,
                    ControlMsg::PaneSent {
                        call,
                        written,
                        approval,
                    },
                );
            }
            What::Run {
                command,
                timeout_ms,
                max_output,
            } => {
                let secret = self
                    .sessions
                    .get(&session)
                    .and_then(|s| s.layout.jobs(core_pane(w.pane)))
                    .is_some_and(|j| j.token.is_some());
                self.ctl.runs.insert(w.pane, (id, call));
                let run = Run::typed(
                    w.pane,
                    command,
                    timeout_ms,
                    max_output,
                    rights.has(Rights::READ_SCREEN),
                    secret,
                    approval,
                );
                if let Some(att) = self.ctl.open.get_mut(&id) {
                    let _ = att.calls.insert(call, false, Call::Run(run));
                }
            }
        }
        self.control_notice_soon(session);
    }

    /// The replay guard held write `w` of attachment `id`, whose bytes
    /// are `out`: the log says so before anything else happens to it. The
    /// text only with the owner's setting, cut as the text of any write;
    /// the line that was found is never named.
    fn control_held(&self, id: u64, w: &Write, out: &[u8]) {
        let (text, text_cut) = if self.cfg.control.log_text {
            let (text, cut) = control::log_text(out);
            (Some(text), cut.then_some(true))
        } else {
            (None, None)
        };
        if let Some(att) = self.ctl.open.get(&id) {
            self.control_log(att.record(
                AccessAction::ControlHeld,
                None,
                ControlAccess {
                    text,
                    text_cut,
                    ..about(w, out)
                },
            ));
        }
    }

    // ------------------------------------------------------------ people

    /// The person a write of session `sid` is shown to: the most recently
    /// active client attached read-write that is an admin peer, offered
    /// the control calls (so it can show the prompt), and is neither a
    /// peer from another account nor a control connection.
    pub(super) fn approver(&mut self, sid: SessionId) -> Option<(ConnId, ClientId)> {
        self.refresh_input_stamps(sid);
        let s = self.sessions.get(&sid)?;
        s.clients
            .iter()
            .filter_map(|c| self.clients.get(c))
            .filter(|c| c.connected() && !c.guest && c.read_write())
            .filter(|c| c.conn.is_some_and(|conn| self.may_approve(conn)))
            .max_by_key(|c| c.last_active)
            .and_then(|c| c.conn.map(|conn| (conn, c.id)))
    }

    pub(super) fn may_approve(&self, conn: ConnId) -> bool {
        self.peer_is_admin(conn)
            && self.control_negotiated(conn)
            && !self.on_control_side(conn)
            && !self.is_guest(conn)
    }

    /// Whether connection `conn` may still answer as client `client`: it
    /// is attached as that client, read-write, and may approve.
    pub(super) fn approver_still(&self, conn: ConnId, client: ClientId) -> bool {
        self.attached.get(&conn) == Some(&client)
            && self.attachment_role(conn) == Some(Role::ReadWrite)
            && self.may_approve(conn)
    }

    /// Whether a prompt is open at `conn`: a plugin's question or a
    /// program's write.
    pub(super) fn prompt_open(&self, conn: ConnId) -> bool {
        self.ctl.plugin_prompts.contains_key(&conn) || self.ctl.asks.shows_to(conn.0)
    }

    /// Shows the next request of every session whose approver is free. A
    /// request whose turn comes when nobody can be asked is refused.
    pub(super) fn asks_pump(&mut self) {
        for s in self.ctl.asks.sessions_waiting() {
            while let Some((ask, asker)) = self.ctl.asks.next_to_show(s) {
                let (id, call) = match asker {
                    Asker::Write(id, call) => (id, call),
                    // Shown, or its approver is busy: the line waits.
                    // Refused: the next one's turn.
                    Asker::Mint(ticket) => {
                        if self.mint_turn(ask, ticket) {
                            break;
                        }
                        continue;
                    }
                    Asker::Plugin(ticket) => {
                        if self.plugin_turn(s, ask, ticket) {
                            break;
                        }
                        continue;
                    }
                };
                let Some((conn, client)) = self.approver(SessionId(s)) else {
                    let _ = self.ctl.asks.remove_key(asker);
                    if let Some(w) = self.write_take(id, call) {
                        let (name, m) = w.nobody("nobody is there to allow this write");
                        self.write_drop(
                            id,
                            call,
                            w,
                            name,
                            Some(m),
                            Some(Refusal::NoApprover.name()),
                            None,
                            ApprovalEnd::Ended,
                        );
                        self.write_pump(id);
                    }
                    continue;
                };
                if self.prompt_open(conn) {
                    break;
                }
                let Some(m) = self.approval_request(ask, id, call) else {
                    // Its write is gone: the request goes too.
                    let _ = self.ctl.asks.remove_key(asker);
                    continue;
                };
                self.ctl.asks.show(ask, conn.0, client.0);
                self.send(conn, m);
                break;
            }
        }
    }

    /// The prompt of request `ask` for write `call` of attachment `id`.
    fn approval_request(&self, ask: u64, id: u64, call: u32) -> Option<ControlMsg> {
        let att = self.ctl.open.get(&id)?;
        let Some(Call::Write(w)) = att.calls.get(call) else {
            return None;
        };
        let Stage::Asking { built } = &w.stage else {
            return None;
        };
        let kind = match &w.what {
            What::Send { mode, .. } => ApprovalKind::Send { mode: *mode },
            What::Run { .. } => ApprovalKind::Run,
        };
        let left = self.ctl.asks.until(ask).map_or(0, |u| {
            u.saturating_duration_since(Instant::now()).as_millis()
        });
        Some(ControlMsg::ApprovalRequest {
            id: ask,
            control: id,
            label: att.label.clone(),
            pid: att.pid,
            uid: att.uid,
            transport: att.transport,
            // The name of the token the program opened with, never the
            // token.
            token: att.token.clone(),
            pane: Some(w.pane),
            kind,
            bytes: built.out.clone(),
            sha256: crabitty_crypto::sha256(&built.out),
            replay_of: w.held,
            may_grant: self.ctl.asks.may_grant(ask),
            expires_ms: now_ms().saturating_add(u64::try_from(left).unwrap_or(u64::MAX)),
        })
    }

    /// Tells the approver of a request that left the line that its prompt
    /// is closed.
    pub(super) fn ask_closed(&self, g: &Gone<Asker>, why: ApprovalEnd) {
        if let Place::Shown { conn, .. } = g.place {
            self.send(ConnId(conn), ControlMsg::ApprovalClosed { id: g.id, why });
        }
    }

    /// `ApprovalAnswer` from `conn`. It counts only from the client the
    /// request was shown to, while it may still answer; anything else is
    /// ignored without an answer, so that a late or stray answer never
    /// closes a connection.
    pub(in crate::actor) fn approval_answer(
        &mut self,
        conn: ConnId,
        ask: u64,
        choice: ApprovalChoice,
    ) {
        let Some(client) = self.attached.get(&conn).copied() else {
            return;
        };
        if !self.approver_still(conn, client) {
            return;
        }
        let Some(d) = self.ctl.asks.answer(conn.0, ask, choice) else {
            return;
        };
        self.send(
            conn,
            ControlMsg::ApprovalClosed {
                id: ask,
                why: ApprovalEnd::Answered,
            },
        );
        let (id, call) = match d.key {
            Asker::Write(id, call) => (id, call),
            Asker::Mint(ticket) => {
                self.mint_answered(ticket, d.verdict, d.client);
                self.asks_pump();
                return;
            }
            Asker::Plugin(ticket) => {
                self.plugin_answered(ticket, d.verdict, d.client);
                self.asks_pump();
                return;
            }
        };
        let now = Instant::now();
        match d.verdict {
            Verdict::Deny => {
                if let Some(att) = self.ctl.open.get_mut(&id) {
                    att.tired.denied(now);
                }
                if let Some(w) = self.write_take(id, call) {
                    self.write_drop(
                        id,
                        call,
                        w,
                        Refusal::Denied,
                        Some("a person denied this write"),
                        Some("denied"),
                        Some(d.client),
                        ApprovalEnd::Answered,
                    );
                }
            }
            v => {
                if let Some(att) = self.ctl.open.get_mut(&id) {
                    att.tired.allowed();
                }
                let approval = if v == Verdict::Session {
                    Approval::SessionGrant
                } else {
                    Approval::Once
                };
                self.write_allowed(id, call, approval, d.client);
            }
        }
        self.write_pump(id);
        self.asks_pump();
    }

    /// A person allowed write `call`: the pane is looked at again, then
    /// the log, then the bytes that were shown.
    fn write_allowed(&mut self, id: u64, call: u32, approval: Approval, client: u64) {
        let Some(mut w) = self.write_take(id, call) else {
            return;
        };
        let Some(session) = self.ctl.open.get(&id).map(|a| a.session) else {
            return;
        };
        let checked = match w.built() {
            Some(b) => self.write_recheck(session, &w, b),
            None => return,
        };
        if let Err((name, m)) = checked {
            self.write_drop(
                id,
                call,
                w,
                name,
                Some(m),
                Some(approval_name(approval)),
                Some(client),
                ApprovalEnd::Answered,
            );
            return;
        }
        let Stage::Asking { built } = std::mem::replace(&mut w.stage, Stage::Behind) else {
            return;
        };
        // "For this session" chosen on a prompt that was shown before the
        // owner turned that choice off: this one write, and no more.
        let approval = if approval == Approval::SessionGrant && !self.cfg.control.session_grant {
            Approval::Once
        } else {
            approval
        };
        if approval == Approval::SessionGrant
            && let Some(att) = self.ctl.open.get_mut(&id)
        {
            att.grants.insert(w.pane, built.instance);
            self.control_notice(session);
        }
        if let Some(w) = self.write_log(id, call, w, built, approval, Some(client)) {
            self.write_put(id, call, w);
        }
    }

    /// Step 7 of a write, after a person's answer: the pane still runs the
    /// program the bytes were built for, the paste mode they were built with
    /// did not change, and a run's prompt still holds.
    fn write_recheck(
        &self,
        session: SessionId,
        w: &Write,
        built: &Built,
    ) -> Result<(), (Refusal, &'static str)> {
        let Some(h) = self.control_pane(session, w.pane) else {
            return Err((Refusal::NotFound, super::NO_PANE));
        };
        if self.pane_exited_now(w.pane) || h.instance() != built.instance {
            return Err((Refusal::PaneExited, "the program in this pane has ended"));
        }
        if w.pasted() {
            let paste = h.pane().lock().input_modes().bracketed_paste;
            if paste != built.paste {
                return Err((
                    Refusal::Invalid,
                    "the program in this pane changed how it takes pasted text; nothing was written",
                ));
            }
        }
        if w.is_run() {
            let facts = self
                .run_facts(session, w.pane, &h)
                .ok_or((Refusal::NotFound, super::NO_PANE))?;
            pure::may_type(&facts)?;
        }
        Ok(())
    }

    // ----------------------------------------------------------- endings

    /// Ends a write that was taken out of its table without writing it:
    /// its prompt is closed (`why`), a write whose bytes were built is
    /// logged as refused with `name`, and the caller is answered with
    /// `message` (none when its connection is gone).
    #[allow(clippy::too_many_arguments)]
    fn write_drop(
        &mut self,
        id: u64,
        call: u32,
        w: Write,
        name: Refusal,
        message: Option<&str>,
        approval: Option<&'static str>,
        approver: Option<u64>,
        why: ApprovalEnd,
    ) {
        if let Some(g) = self.ctl.asks.remove_key(Asker::Write(id, call)) {
            self.ask_closed(&g, why);
        }
        if matches!(w.stage, Stage::Logging { .. }) {
            self.write_unreserve(id, call, &w);
        }
        if let Some(b) = w.built() {
            self.control_refused(
                id,
                name,
                ControlAccess {
                    approval,
                    approver,
                    ..about(&w, &b.out)
                },
            );
        }
        if let Some(m) = message {
            self.answer_error(id, call, name, m);
        }
    }

    /// A write taken out of the table by an ending of its pane, its
    /// session or its attachment (see `calls.rs`).
    pub(super) fn write_ended(
        &mut self,
        id: u64,
        call: u32,
        w: Write,
        name: Refusal,
        message: Option<&str>,
        why: ApprovalEnd,
    ) {
        if let Some(att) = self.ctl.open.get_mut(&id) {
            att.line.retain(|c| *c != call);
        }
        self.write_drop(id, call, w, name, message, None, None, why);
    }

    /// `CallCancel` of a write that is not written yet.
    pub(super) fn write_cancel(&mut self, id: u64, call: u32) {
        if let Some(w) = self.write_take(id, call) {
            self.write_drop(
                id,
                call,
                w,
                Refusal::Cancelled,
                Some("the call was cancelled by its caller"),
                None,
                None,
                ApprovalEnd::Cancelled,
            );
            self.write_pump(id);
            self.asks_pump();
        }
    }

    /// The requests whose time is up, and the ones whose approver went
    /// away or may no longer answer: each is refused, nothing is written.
    /// A request nobody answered counts as a denial for the pause.
    pub(super) fn asks_due(&mut self, now: Instant) {
        let late = self.ctl.asks.due(now);
        let mut asks = std::mem::take(&mut self.ctl.asks);
        let lost =
            asks.approvers_lost(|conn, client| self.approver_still(ConnId(conn), ClientId(client)));
        self.ctl.asks = asks;
        if late.is_empty() && lost.is_empty() {
            return;
        }
        for g in &late {
            self.ask_closed(g, ApprovalEnd::TimedOut);
            let (id, call) = match g.key {
                Asker::Write(id, call) => (id, call),
                Asker::Mint(ticket) => {
                    self.mint_unanswered(ticket, false);
                    continue;
                }
                Asker::Plugin(ticket) => {
                    self.plugin_unanswered(ticket, false);
                    continue;
                }
            };
            if let Some(att) = self.ctl.open.get_mut(&id) {
                att.tired.denied(now);
            }
            if let Some(w) = self.write_take(id, call) {
                self.write_drop(
                    id,
                    call,
                    w,
                    Refusal::ApprovalTimeout,
                    Some("nobody answered in time; nothing was written"),
                    Some("timeout"),
                    None,
                    ApprovalEnd::TimedOut,
                );
            }
            self.write_pump(id);
        }
        for g in &lost {
            self.ask_closed(g, ApprovalEnd::Ended);
            let (id, call) = match g.key {
                Asker::Write(id, call) => (id, call),
                Asker::Mint(ticket) => {
                    self.mint_unanswered(ticket, true);
                    continue;
                }
                Asker::Plugin(ticket) => {
                    self.plugin_unanswered(ticket, true);
                    continue;
                }
            };
            if let Some(w) = self.write_take(id, call) {
                let (name, m) =
                    w.nobody("the person who was asked is no longer there; nothing was written");
                self.write_drop(
                    id,
                    call,
                    w,
                    name,
                    Some(m),
                    Some(Refusal::NoApprover.name()),
                    None,
                    ApprovalEnd::Ended,
                );
            }
            self.write_pump(id);
        }
        self.asks_pump();
    }

    /// The approvers that went away or lost the right to answer since the
    /// last look: checked after every message the actor handled.
    pub(in crate::actor) fn asks_check(&mut self) {
        if !self.ctl.asks.is_empty() {
            self.asks_due(Instant::now());
        }
    }

    /// A plugin's question went to `conn` (`id`): no program's write is
    /// shown there until it is answered.
    pub(in crate::actor) fn control_plugin_prompt(&mut self, conn: ConnId, id: u64) {
        if !self.ctl.asks.shows_to(conn.0) {
            self.ctl
                .plugin_prompts
                .entry(conn)
                .or_insert((id, Instant::now()));
        }
    }

    /// `conn` answered the plugin's question `id`.
    pub(in crate::actor) fn control_plugin_answered(&mut self, conn: ConnId, id: u64) {
        if self
            .ctl
            .plugin_prompts
            .get(&conn)
            .is_some_and(|(p, _)| *p == id)
        {
            self.ctl.plugin_prompts.remove(&conn);
            self.asks_pump();
        }
    }
}
