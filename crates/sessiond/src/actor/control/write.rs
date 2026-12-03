//! The writes of a control attachment (`PaneSend`, `PaneRun`, `PaneInput`) from the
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
//!    run). That one buffer is what is hashed and logged, and what is
//!    written; nothing is built again later.
//! 3. **Logging**: the access-log record is handed to the log's writer. A
//!    full queue gives it back, and it is handed again every
//!    [`LOG_RETRY`] until it is taken or [`ControlSettings::log_wait`]
//!    passed (then `failed`, nothing written). Nobody is asked: a write
//!    the attachment has the right to make is typed at once.
//! 4. The bytes are written, once, in one piece.
//!
//! [`ControlSettings::log_wait`]: crate::control::ControlSettings::log_wait

use std::time::{Duration, Instant};

use crabitty_session_proto::automation::InputItem;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{Rights, SendMode};
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_vt_core::Screen;

use super::super::{Actor, core_pane, now_ms};
use super::calls::{Call, Run};
use crate::control::calls::{self as pure, PromptFacts};
use crate::control::{self};
use crate::msg::{AccessAction, AccessRecord, ConnId, ControlAccess, Handed};
use crate::panes::PaneHandle;

/// How often a record the log's queue gave back is handed again.
pub(super) const LOG_RETRY: Duration = Duration::from_millis(10);

/// What a write asks for.
pub(in crate::actor) enum What {
    /// `PaneSend`.
    Send {
        /// As they are, or as a paste.
        mode: SendMode,
        /// The caller's bytes.
        bytes: Vec<u8>,
    },
    /// `PaneInput`: text, pastes and named keys, in order.
    Input {
        /// The items.
        items: Vec<InputItem>,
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
    /// A `PaneInput`: one flag per item, and the keyboard modes its keys
    /// were encoded for.
    input: Option<Box<(Vec<bool>, control::keys::BuiltWith)>>,
}

/// Where a write is.
enum Stage {
    Behind,
    Logging {
        built: Built,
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
}

impl Write {
    pub(super) const fn pane(&self) -> PaneId {
        self.pane
    }

    /// When the timers have to look at it: only while its record waits
    /// for room in the log.
    pub(super) fn until(&self) -> Option<Instant> {
        match &self.stage {
            Stage::Logging { next, .. } => Some(*next),
            Stage::Behind => None,
        }
    }

    const fn is_run(&self) -> bool {
        matches!(self.what, What::Run { .. })
    }

    /// Whether the bytes depend on the paste mode of the pane.
    fn pasted(&self) -> bool {
        match &self.what {
            What::Run { .. }
            | What::Send {
                mode: SendMode::Paste,
                ..
            } => true,
            What::Send { .. } => false,
            What::Input { items } => items.iter().any(|i| matches!(i, InputItem::Paste(_))),
        }
    }

    fn built(&self) -> Option<&Built> {
        match &self.stage {
            Stage::Behind => None,
            Stage::Logging { built, .. } => Some(built),
        }
    }
}

/// What the access log says of a write's bytes.
fn about(w: &Write, out: &[u8]) -> ControlAccess {
    ControlAccess {
        pane: Some(w.pane.0),
        bytes: Some(out.len() as u64),
        sha256: Some(control::sha256_hex(out)),
        ..ControlAccess::default()
    }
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

    /// The write's turn came: the pane, the bytes, then the log. `Some`:
    /// it waits for room in the log (and is put back by the caller).
    fn write_start(&mut self, id: u64, call: u32, w: Write) -> Option<Write> {
        let att = self.ctl.open.get(&id)?;
        let (conn, session) = (att.conn, att.session);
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
        // 5. The log, then the bytes. The rights were checked when the
        // write arrived; nobody is asked.
        self.write_log(id, call, w, built)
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
                        input: None,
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
            What::Input { items } => {
                let (out, paste) = {
                    let p = h.pane();
                    let t = p.lock();
                    (
                        control::keys::encode_input(&t, items),
                        t.input_modes().bracketed_paste,
                    )
                };
                match out {
                    Ok((out, lossy, with)) => Some(Built {
                        out,
                        instance,
                        paste,
                        input: Some(Box::new((lossy, with))),
                    }),
                    Err(e) => {
                        self.control_refused(
                            id,
                            Refusal::Invalid,
                            ControlAccess {
                                pane: Some(pane.0),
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
                        input: None,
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
    fn write_log(&mut self, id: u64, call: u32, mut w: Write, built: Built) -> Option<Write> {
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
        // Another account's access can be taken away while the record
        // waits: nothing is written then (see `guest_may_still_write`).
        if !self.guest_may_still_write(id) {
            if let Some(b) = w.built() {
                self.control_refused(id, Refusal::Forbidden, about(&w, &b.out));
            }
            self.write_unreserve(id, call, &w);
            self.answer_error(id, call, Refusal::Forbidden, super::ACCESS_TAKEN);
            return;
        }
        // The log can keep a record waiting, and in that time the pane can
        // change: it is looked at once more, so that the bytes never reach
        // a program, a paste mode or a prompt other than the one they were
        // built for. A run's own hold on the
        // pane is put down for the look and taken again below.
        self.write_unreserve(id, call, &w);
        let checked = match (self.ctl.open.get(&id).map(|a| a.session), w.built()) {
            (Some(session), Some(b)) => self.write_recheck(session, &w, b),
            _ => return,
        };
        if let Err((name, m)) = checked {
            // The record of the write is in the log already: a second one
            // says that it did not happen.
            if let Some(b) = w.built() {
                self.control_refused(id, name, about(&w, &b.out));
            }
            self.answer_error(id, call, name, m);
            return;
        }
        let Stage::Logging { built, .. } = w.stage else {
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
        // Who typed (`typed_by` of the next command record).
        if let Some(port) = self.ctl.open.get(&id).and_then(|a| self.h.port(a.conn)) {
            let label = self.typed_label(&port.peer);
            self.note_typed(w.pane, &label);
        }
        if let Some(att) = self.ctl.open.get_mut(&id) {
            att.writes = att.writes.saturating_add(1);
            att.last_write_ms = Some(now_ms());
        }
        match w.what {
            What::Send { .. } => {
                self.answer(id, ControlMsg::PaneSent { call, written });
            }
            What::Input { .. } => {
                let lossy = built.input.map(|b| b.0).unwrap_or_default();
                self.answer(
                    id,
                    ControlMsg::PaneInputDone {
                        call,
                        written,
                        lossy,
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
                );
                if let Some(att) = self.ctl.open.get_mut(&id) {
                    let _ = att.calls.insert(call, false, Call::Run(run));
                }
            }
        }
        self.control_notice_soon(session);
    }

    /// The second look at the pane after the record waited for the log:
    /// the pane still runs the program the bytes were built for, the paste
    /// mode they were built with did not change, and a run's prompt still
    /// holds.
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
        if let Some((_, with)) = built.input.as_deref() {
            let now = control::keys::BuiltWith::of(&h.pane().lock().input_modes());
            if now != *with {
                return Err((
                    Refusal::Invalid,
                    "the program in this pane changed how it takes keys; nothing was written",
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

    /// Ends a write that was taken out of its table without writing it: a
    /// write whose bytes were built is logged as refused with `name`, and
    /// the caller is answered with `message` (none when its connection is
    /// gone).
    fn write_drop(&mut self, id: u64, call: u32, w: Write, name: Refusal, message: Option<&str>) {
        if matches!(w.stage, Stage::Logging { .. }) {
            self.write_unreserve(id, call, &w);
        }
        if let Some(b) = w.built() {
            self.control_refused(id, name, about(&w, &b.out));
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
    ) {
        if let Some(att) = self.ctl.open.get_mut(&id) {
            att.line.retain(|c| *c != call);
        }
        self.write_drop(id, call, w, name, message);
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
            );
            self.write_pump(id);
        }
    }
}
