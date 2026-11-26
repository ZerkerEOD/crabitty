//! The calls that wait for something in a pane: `PaneRead` with a wait,
//! `PaneWait` and `PaneRun`, their table per control attachment, the
//! cancelling of one, and their answers when their time is up, their pane
//! or session ends, the control calls are turned off or the daemon stops.
//!
//! A waiting call never holds the actor: it sits in its attachment's table
//! and is looked at again by the actor's timers (every [`POLL`] while a
//! read or a wait is waiting, and at its deadline) and by the marks of its
//! pane. What it keeps is bounded and does not grow with the pane's output
//! (a cursor, a row id, the text it looks for, the output of a finished
//! command bounded by what the caller asked for).

use std::time::{Duration, Instant};

use crabitty_core::profile::ShellKind;
use crabitty_session_proto::command::{CommandState, MarkLevel, Refusal};
use crabitty_session_proto::control::{
    Approval, OutputPartial, READ_WAIT_MAX_MS, RUN_TIMEOUT_MAX_MS, ReadCursor, ReadStart, Rights,
    SILENCE_MS, TextScope, WAIT_CONDITIONS_MAX, WAIT_TEXT_MAX, WAIT_TIMEOUT_MAX_MS, WaitFor,
    WaitResult,
};
use crabitty_session_proto::ids::{Instance, PaneId};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_vt_core::Screen;
use crabitty_vt_core::grid::PromptKind;

use super::super::{Actor, core_pane};
use super::{NO_ATTACHMENT, NO_PANE, NOT_NEGOTIATED};
use crate::commands::rows;
use crate::control::calls::{
    self as pure, Confirm, Floor, POLL, PromptFacts, RUN_CONFIRM_WAIT, RUN_START_WAIT, ReadAsk,
    Seek, SeekNew, TAIL_QUIET,
};
use crate::control::{self, calls::Admit};
use crate::msg::{AccessAction, ConnId, ControlAccess};
use crate::panes::mono_ms;

/// One call of a control attachment that waits for its answer.
pub(in crate::actor) enum Call {
    /// A `PaneRead` waiting for a new row.
    Read(Read),
    /// A `PaneWait`.
    Wait(Wait),
    /// A `PaneRun` whose line was typed.
    Run(Run),
}

impl Call {
    fn pane(&self) -> PaneId {
        match self {
            Self::Read(r) => r.pane,
            Self::Wait(w) => w.pane,
            Self::Run(r) => r.pane,
        }
    }

    /// Whether it counts among the waits of the table.
    const fn waits(&self) -> bool {
        !matches!(self, Self::Run(_))
    }

    /// When it has to be answered at the latest, or looked at again.
    fn until(&self) -> Instant {
        match self {
            Self::Read(r) => r.until,
            Self::Wait(w) => w.until,
            Self::Run(r) => r.until,
        }
    }
}

/// A read that waits.
pub(in crate::actor) struct Read {
    pane: PaneId,
    ask: ReadAsk,
    until: Instant,
    /// The unfinished row when the call came.
    tail: Option<String>,
    /// The alternate screen was shown when the call came.
    alt: bool,
}

/// One condition of a wait, with what it needs to be looked at again.
enum Cond {
    Prompt,
    Ended {
        after: Option<u64>,
        running: Option<u64>,
        newest: u64,
    },
    New(SeekNew),
    Screen(String),
    Silence(u64),
    Exit,
}

/// A `PaneWait`.
pub(in crate::actor) struct Wait {
    pane: PaneId,
    conds: Vec<Cond>,
    until: Instant,
    /// When the call came ([`mono_ms`]).
    arrived: u64,
    /// The pane's change count at the last search for a text.
    seen: u64,
    /// A search for a text has rows left that it did not reach.
    behind: bool,
}

/// Where a run is.
enum Stage {
    /// Typed; waiting for the start mark.
    Typed,
    /// Started as record `record`; waiting for its end.
    Running,
    /// Ended; waiting for the prompt that can confirm the end.
    Ending,
}

/// How a run's record was closed, read once when it closed.
struct Closed {
    end: CommandState,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    output: String,
    truncated: bool,
    partial: Option<OutputPartial>,
    rows: u32,
}

/// A `PaneRun` after its line was typed.
pub(in crate::actor) struct Run {
    pane: PaneId,
    command: String,
    timeout: Duration,
    max_output: usize,
    /// The attachment may read what the command printed.
    output_right: bool,
    /// The pane has a jobs secret.
    secret: bool,
    stage: Stage,
    until: Instant,
    record: u64,
    matched: bool,
    confirm: Confirm,
    closed: Option<Closed>,
}

/// What a wait found.
type Met = Result<(Option<u8>, WaitResult), (Refusal, &'static str)>;

const PANE_CLOSED: &str = "the pane was closed";
const PANE_ENDED: &str = "the program in this pane has ended";

/// Whether a pane's launch stands for start marks before any was seen:
/// the bundled integration of a shell whose script sends them.
fn sends_starts(integrated: bool, program: &str) -> bool {
    integrated
        && matches!(
            ShellKind::from_program(program),
            ShellKind::Bash
                | ShellKind::Zsh
                | ShellKind::Fish
                | ShellKind::Nu
                | ShellKind::Pwsh
                | ShellKind::WindowsPowerShell
        )
}

impl Actor {
    // ----------------------------------------------------------- common

    /// Whether call number `call` is free on `conn`: a number still waiting
    /// is refused.
    pub(super) fn call_free(&self, conn: ConnId, call: u32) -> Result<(), (Refusal, &'static str)> {
        let att = self
            .ctl
            .by_conn
            .get(&conn)
            .and_then(|id| self.ctl.open.get(id));
        match att {
            Some(a) if a.calls.get(call).is_some() => Err(Admit::Taken.refusal()),
            _ => Ok(()),
        }
    }

    fn negotiated_or_refuse(&self, conn: ConnId) -> bool {
        if self.control_negotiated(conn) {
            return true;
        }
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_NEGOTIATED,
            ErrorAbout::Request,
        );
        false
    }

    /// The attachment of `conn`, after its rights and rate for a read, and
    /// with room for `call` (a wait or not).
    fn read_checked(
        &mut self,
        conn: ConnId,
        call: u32,
        wait: bool,
    ) -> Result<u64, (Refusal, &'static str)> {
        let now = Instant::now();
        let held = self.ctl.by_conn.get(&conn).copied();
        let Some(att) = held.and_then(|id| self.ctl.open.get_mut(&id)) else {
            return Err((Refusal::Forbidden, NO_ATTACHMENT));
        };
        if wait {
            att.calls.check(call, true).map_err(Admit::refusal)?;
        }
        att.may_read(Rights::READ_SCREEN, now)?;
        Ok(att.id)
    }

    fn insert_call(&mut self, id: u64, call: u32, c: Call) {
        let looks = !matches!(c, Call::Run(_));
        if let Some(att) = self.ctl.open.get_mut(&id) {
            let _ = att.calls.insert(call, c.waits(), c);
        }
        if looks && self.ctl.next_look.is_none() {
            self.ctl.next_look = Some(Instant::now() + POLL);
        }
    }

    fn answer(&self, id: u64, m: ControlMsg) {
        if let Some(att) = self.ctl.open.get(&id) {
            self.send(att.conn, m);
        }
    }

    fn answer_error(&self, id: u64, call: u32, name: Refusal, message: &str) {
        self.answer(
            id,
            ControlMsg::CallError {
                call,
                name,
                message: message.into(),
            },
        );
    }

    // -------------------------------------------------------------- read

    /// `PaneRead`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::actor) fn pane_read(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        cursor: Option<ReadCursor>,
        start: ReadStart,
        max_rows: u16,
        max_bytes: u32,
        wait_ms: u32,
    ) {
        if !self.negotiated_or_refuse(conn) {
            return;
        }
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return;
        }
        let wait = wait_ms > 0;
        let id = match self.read_checked(conn, call, wait) {
            Ok(id) => id,
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        let session = self.ctl.open.get(&id).map(|a| a.session);
        if session.and_then(|s| self.control_pane(s, pane)).is_none() {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        }
        let ask = ReadAsk {
            cursor,
            start,
            max_rows,
            max_bytes,
        };
        // What the unfinished row and the screen are now is what a change
        // is measured against.
        let (tail, alt) = self.pane_handle(pane).map_or((None, false), |h| {
            let p = h.pane();
            let t = p.lock();
            (pure::tail(&t), t.active_screen() == Screen::Alternate)
        });
        let r = Read {
            pane,
            ask,
            until: Instant::now() + Duration::from_millis(u64::from(wait_ms.min(READ_WAIT_MAX_MS))),
            tail,
            alt,
        };
        let exited = self.pane_exited_now(pane);
        if let Some(r) = self.read_look(id, call, r, !wait || exited) {
            self.insert_call(id, call, Call::Read(r));
        }
    }

    /// Looks at a waiting read: answers it (and returns `None`) when it has
    /// something, or when `now_or_never`; else gives it back.
    fn read_look(&mut self, id: u64, call: u32, r: Read, now_or_never: bool) -> Option<Read> {
        let Some(h) = self.pane_handle(r.pane) else {
            self.answer_error(id, call, Refusal::NotFound, PANE_CLOSED);
            return None;
        };
        let instance = h.instance();
        let track = h.read_track();
        let history = self
            .ctl
            .open
            .get(&id)
            .is_some_and(|a| a.rights.has(Rights::READ_HISTORY));
        let exited = self.pane_exited_now(r.pane);
        let now = Instant::now();
        let quiet = mono_ms().saturating_sub(h.last_output_ms())
            >= u64::try_from(TAIL_QUIET.as_millis()).unwrap_or(u64::MAX);
        let out = {
            let p = h.pane();
            let t = p.lock();
            let floor = if history {
                None
            } else {
                let f = self
                    .ctl
                    .open
                    .get(&id)
                    .and_then(|a| a.floors.get(&r.pane).copied())
                    .map_or_else(
                        || Floor::now(&t, instance),
                        |f| f.carried(&t, instance, &track),
                    );
                if let Some(a) = self.ctl.open.get_mut(&id) {
                    a.floors.insert(r.pane, f);
                }
                Some(f.row())
            };
            let alt = t.active_screen() == Screen::Alternate;
            let news = pure::read_has_news(&t, instance, &track, &r.ask, floor)
                || (r.alt && !alt)
                || (quiet && pure::tail(&t) != r.tail);
            (now_or_never || exited || news || now >= r.until)
                .then(|| pure::read(&t, instance, &track, &r.ask, floor))
        };
        let Some(out) = out else {
            return Some(r);
        };
        let rows = u32::try_from(out.rows.len()).unwrap_or(u32::MAX);
        if rows > 0 {
            self.control_read(id, r.pane, rows, out.bytes as u64, || {
                control::rows_sha256(&out.rows)
            });
        }
        let timed_out = out.rows.is_empty() && out.gap.is_none() && !exited && now >= r.until;
        self.answer(
            id,
            ControlMsg::PaneRows {
                call,
                pane: r.pane,
                gap: out.gap,
                rows: out.rows,
                tail: out.tail,
                cursor: out.cursor,
                alt_screen: out.alt_screen,
                exited,
                timed_out: timed_out && !now_or_never,
            },
        );
        None
    }

    // -------------------------------------------------------------- wait

    /// `PaneWait`.
    pub(in crate::actor) fn pane_wait(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        until: Vec<WaitFor>,
        timeout_ms: u32,
    ) {
        if !self.negotiated_or_refuse(conn) {
            return;
        }
        // 1. What can be said of the message alone.
        if let Err((name, m)) = check_until(&until) {
            self.call_error(conn, call, name, m);
            return;
        }
        if let Err((name, m)) = self.call_free(conn, call) {
            self.call_error(conn, call, name, m);
            return;
        }
        // 2. Room, the right and the rate.
        let id = match self.read_checked(conn, call, true) {
            Ok(id) => id,
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
        };
        // 3. The pane.
        let session = self.ctl.open.get(&id).map(|a| a.session);
        let handle = session.and_then(|s| self.control_pane(s, pane));
        let (Some(h), Some(st)) = (handle, self.panes.get(&pane)) else {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        };
        // 4. Marks, for what needs them.
        let needs_marks = until
            .iter()
            .any(|w| matches!(w, WaitFor::Prompt | WaitFor::CommandEnded { .. }));
        if needs_marks && st.records.ring.level() == MarkLevel::None {
            self.call_error(
                conn,
                call,
                Refusal::NoIntegration,
                "the shell in this pane sends no prompt marks",
            );
            return;
        }
        let instance = h.instance();
        let ring = &st.records.ring;
        let conds = {
            let p = h.pane();
            let t = p.lock();
            until
                .into_iter()
                .map(|w| match w {
                    WaitFor::Prompt => Cond::Prompt,
                    WaitFor::CommandEnded { after } => Cond::Ended {
                        after,
                        running: ring.running(),
                        newest: ring.newest().map_or(0, |r| r.id),
                    },
                    WaitFor::Text {
                        text,
                        scope: TextScope::New,
                    } => Cond::New(SeekNew::new(&t, instance, text)),
                    WaitFor::Text {
                        text,
                        scope: TextScope::Screen,
                    } => Cond::Screen(text),
                    WaitFor::Silence { ms } => Cond::Silence(u64::from(ms)),
                    WaitFor::Exit => Cond::Exit,
                })
                .collect()
        };
        let w = Wait {
            pane,
            conds,
            until: Instant::now()
                + Duration::from_millis(u64::from(timeout_ms.min(WAIT_TIMEOUT_MAX_MS))),
            arrived: mono_ms(),
            seen: h.changes(),
            behind: false,
        };
        if let Some(w) = self.wait_look(id, call, w, true, timeout_ms == 0) {
            self.insert_call(id, call, Call::Wait(w));
        }
    }

    /// Looks at a wait: answers it (and returns `None`) when a condition is
    /// met, the pane ended, or the time is up (`last`: this is the last
    /// look); else gives it back. `all`: search for text even when nothing
    /// was written since the last look.
    fn wait_look(
        &mut self,
        id: u64,
        call: u32,
        mut w: Wait,
        all: bool,
        last: bool,
    ) -> Option<Wait> {
        let met = self.wait_met(&mut w, all);
        let now = Instant::now();
        let met = match met {
            Some(m) => m,
            None if last || now >= w.until => Ok((None, WaitResult::TimedOut)),
            None => return Some(w),
        };
        self.wait_answer(id, call, w.pane, met);
        None
    }

    fn wait_answer(&self, id: u64, call: u32, pane: PaneId, met: Met) {
        match met {
            Ok((met, result)) => {
                let cursor = self.cursor_of(pane);
                self.answer(
                    id,
                    ControlMsg::PaneWaited {
                        call,
                        met,
                        result,
                        cursor,
                    },
                );
            }
            Err((name, m)) => self.answer_error(id, call, name, m),
        }
    }

    /// A read cursor at the end of a pane now.
    fn cursor_of(&self, pane: PaneId) -> ReadCursor {
        match self.pane_handle(pane) {
            Some(h) => {
                let p = h.pane();
                let t = p.lock();
                pure::cursor_now(&t, h.instance())
            }
            None => ReadCursor {
                instance: Instance(0),
                epoch: 0,
                row: 0,
            },
        }
    }

    /// The first condition of `w` that is met, the end of its pane, or
    /// nothing yet.
    fn wait_met(&mut self, w: &mut Wait, all: bool) -> Option<Met> {
        let Some(h) = self.pane_handle(w.pane) else {
            return Some(Err((Refusal::NotFound, PANE_CLOSED)));
        };
        let Some(st) = self.panes.get_mut(&w.pane) else {
            return Some(Err((Refusal::NotFound, PANE_CLOSED)));
        };
        let exited = st.exited;
        let instance = h.instance();
        let changes = h.changes();
        let search = all || w.behind || changes != w.seen;
        w.seen = changes;
        w.behind = false;
        let now_ms = mono_ms();
        let last_output = h.last_output_ms();
        let track = h.read_track();
        let p = h.pane();
        let mut t = p.lock();
        rows::sweep(&mut st.records.ring, &mut t);
        let ring = &st.records.ring;
        for (i, c) in w.conds.iter_mut().enumerate() {
            let i = u8::try_from(i).unwrap_or(u8::MAX);
            let hit = match c {
                Cond::Prompt => ring.at_prompt().then_some(WaitResult::Prompt),
                Cond::Ended {
                    after,
                    running,
                    newest,
                } => ring
                    .records()
                    .find(|r| {
                        r.state != CommandState::Running
                            && match after {
                                Some(n) => r.id > *n,
                                None => r.id > *newest || Some(r.id) == *running,
                            }
                    })
                    .map(|r| WaitResult::CommandEnded(rows::rec(r, instance, &t))),
                Cond::New(s) if search => match s.look(&t, instance, &track) {
                    Seek::Found(row) => Some(WaitResult::Text { row }),
                    Seek::Behind => {
                        w.behind = true;
                        None
                    }
                    Seek::No => None,
                },
                Cond::Screen(needle) if search => {
                    pure::seek_screen(&t, needle).map(|row| WaitResult::Text { row })
                }
                Cond::New(_) | Cond::Screen(_) => None,
                Cond::Silence(ms) => {
                    let from = last_output.max(w.arrived);
                    (now_ms.saturating_sub(from) >= *ms).then(|| WaitResult::Silence {
                        quiet_ms: now_ms.saturating_sub(last_output),
                    })
                }
                Cond::Exit => exited.map(|e| WaitResult::Exit { code: e.code }),
            };
            if let Some(result) = hit {
                return Some(Ok((Some(i), result)));
            }
        }
        drop(t);
        exited.map(|_| Err((Refusal::PaneExited, PANE_ENDED)))
    }

    // --------------------------------------------------------------- run

    /// `PaneRun`, in the order of the checks of a write: the message, the
    /// rights, the rate, the pane and its prompt, the access log, then the
    /// bytes.
    pub(in crate::actor) fn pane_run(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        command: &str,
        timeout_ms: u32,
        max_output: u32,
    ) {
        if !self.negotiated_or_refuse(conn) {
            return;
        }
        // 1. What can be said of the message alone, and room for it.
        if let Err((name, m)) = pure::check_command(command) {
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
            Some(att) => att
                .may_send(command.len(), now)
                .map(|asks| (att.id, att.session, asks, att.rights)),
            None => Err((Refusal::Forbidden, NO_ATTACHMENT.to_owned())),
        };
        let (id, session, asks, rights) = match checked {
            Ok(v) => v,
            Err((name, m)) => {
                self.call_error(conn, call, name, &m);
                return;
            }
        };
        // 4. The pane, and the prompt the line is typed at.
        let Some(h) = self.control_pane(session, pane) else {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        };
        let Some(st) = self.panes.get(&pane) else {
            self.call_error(conn, call, Refusal::NotFound, NO_PANE);
            return;
        };
        let jobs = self
            .sessions
            .get(&session)
            .and_then(|s| s.layout.jobs(core_pane(pane)))
            .cloned()
            .unwrap_or_default();
        let level = st.records.ring.level();
        let integrated = sends_starts(st.integrated, &st.program);
        let exited = st.exited.is_some();
        let busy = self.ctl.runs.contains_key(&pane);
        let typed = {
            let p = h.pane();
            let t = p.lock();
            let c = t.cursor();
            let facts = PromptFacts {
                exited,
                alt_screen: t.active_screen() == Screen::Alternate,
                level,
                integrated,
                at_prompt: jobs.at_prompt,
                input_at: jobs.input_at,
                cursor: (t.grid().active_row_id(c.row).0, c.col),
                secret: jobs.token.is_some(),
                fresh: jobs.fresh,
                busy,
            };
            pure::may_type(&facts).map(|()| pure::run_bytes(&t, command))
        };
        let out = match typed {
            Err((name, m)) => {
                self.call_error(conn, call, name, m);
                return;
            }
            Ok(Err((name, m))) => {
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
                return;
            }
            Ok(Ok(out)) => out,
        };
        let more = ControlAccess {
            pane: Some(pane.0),
            bytes: Some(out.len() as u64),
            sha256: Some(control::sha256_hex(&out)),
            ..ControlAccess::default()
        };
        // 6. A person has to allow it, and this build has no way to ask.
        if asks || pure::write_gate(rights) != Some(false) {
            self.control_refused(
                id,
                Refusal::NoApprover,
                ControlAccess {
                    approval: Some(Refusal::NoApprover.name()),
                    ..more
                },
            );
            self.call_error(
                conn,
                call,
                Refusal::NoApprover,
                "nobody is there to allow this command",
            );
            return;
        }
        // 8. The access log first. A line it cannot take is not typed.
        let (text, text_cut) = if self.cfg.control.log_text {
            let (text, cut) = control::log_text(&out);
            (Some(text), cut.then_some(true))
        } else {
            (None, None)
        };
        let record = self.ctl.open.get(&id).map(|att| {
            att.record(
                AccessAction::ControlRun,
                None,
                ControlAccess {
                    approval: Some(Approval::NotNeeded.name()),
                    text,
                    text_cut,
                    ..more
                },
            )
        });
        let logged = match (&self.ports.persist, record) {
            (Some(p), Some(r)) => p.access_wait(r, control::LOG_WAIT),
            _ => false,
        };
        if !logged {
            self.call_error(
                conn,
                call,
                Refusal::Failed,
                "the access log cannot take the record; nothing was typed",
            );
            return;
        }
        // 9. The line, in one piece, exactly as logged.
        h.write(out);
        self.ctl.runs.insert(pane, (id, call));
        if let Some(att) = self.ctl.open.get_mut(&id) {
            att.writes = att.writes.saturating_add(1);
            att.last_write_ms = Some(super::now_ms());
        }
        let run = Run {
            pane,
            command: command.to_owned(),
            timeout: Duration::from_millis(u64::from(timeout_ms.min(RUN_TIMEOUT_MAX_MS))),
            max_output: pure::output_limit(max_output),
            output_right: rights.has(Rights::READ_SCREEN),
            secret: jobs.token.is_some(),
            stage: Stage::Typed,
            until: Instant::now() + RUN_START_WAIT,
            record: 0,
            matched: false,
            confirm: Confirm::default(),
            closed: None,
        };
        self.insert_call(id, call, Call::Run(run));
        self.control_notice_soon(session);
    }

    /// A prompt mark of pane `p` reached the actor (after the command
    /// records took it): the run in progress there moves on.
    pub(in crate::actor) fn control_mark(&mut self, p: PaneId, kind: PromptKind) {
        let Some(&(id, call)) = self.ctl.runs.get(&p) else {
            return;
        };
        // Only a run is taken out: a call of another kind under the same
        // number stays where it is and is answered in its own time.
        let run = self.ctl.open.get_mut(&id).and_then(|a| {
            matches!(a.calls.get(call), Some(Call::Run(_)))
                .then(|| a.calls.remove(call))
                .flatten()
        });
        let Some(Call::Run(mut run)) = run else {
            self.ctl.runs.remove(&p);
            return;
        };
        let fresh = self
            .panes
            .get(&p)
            .and_then(|st| st.session)
            .and_then(|s| self.sessions.get(&s))
            .and_then(|s| s.layout.jobs(core_pane(p)))
            .is_some_and(|j| j.fresh);
        let now = Instant::now();
        match (&run.stage, kind) {
            (Stage::Typed, PromptKind::OutputStart) => {
                let newest = self
                    .panes
                    .get(&p)
                    .and_then(|st| st.records.ring.newest().map(|r| (r.id, r.command.clone())));
                if let Some((record, shown)) = newest {
                    run.record = record;
                    run.matched = shown.is_some_and(|s| s.trim() == run.command.trim());
                    run.stage = Stage::Running;
                    run.until = now + run.timeout;
                }
            }
            (Stage::Running | Stage::Ending, PromptKind::OutputStart) => run.confirm.start(),
            (Stage::Ending, PromptKind::CommandEnd) => run.confirm.end(),
            (Stage::Ending, PromptKind::CommandStart) => run.confirm.input(run.secret, fresh),
            _ => {}
        }
        if matches!(run.stage, Stage::Running) {
            self.run_close_if_done(&mut run, now);
        }
        let done = match run.stage {
            // A line typed with nothing to wait for answers once it started.
            Stage::Running => run.timeout.is_zero(),
            Stage::Ending => run.confirm.decided().is_some() || !run.secret,
            Stage::Typed => false,
        };
        if done {
            self.run_answer(id, call, run, false);
        } else if let Some(att) = self.ctl.open.get_mut(&id) {
            let _ = att.calls.insert(call, false, Call::Run(run));
        }
    }

    /// When the run's record is no longer running: reads how it closed
    /// and its output, once. An end mark moves it on to wait for the
    /// prompt that can confirm it; any other close ends it.
    fn run_close_if_done(&mut self, run: &mut Run, now: Instant) {
        let Some(h) = self.pane_handle(run.pane) else {
            return;
        };
        let Some(st) = self.panes.get_mut(&run.pane) else {
            return;
        };
        let p = h.pane();
        let mut t = p.lock();
        rows::sweep(&mut st.records.ring, &mut t);
        let Some(r) = st
            .records
            .ring
            .records()
            .find(|r| r.id == run.record && r.state != CommandState::Running)
        else {
            return;
        };
        let (output, truncated, partial) = if run.output_right {
            pure::record_output(r, &t, run.max_output)
        } else {
            (String::new(), false, None)
        };
        let rows = u32::try_from(output.lines().count()).unwrap_or(u32::MAX);
        run.closed = Some(Closed {
            end: r.state,
            exit_code: r.exit_code,
            duration_ms: r.duration_ms,
            output,
            truncated,
            partial,
            rows,
        });
        if r.state == CommandState::Finished {
            run.confirm.end();
            run.stage = Stage::Ending;
            run.until = now + RUN_CONFIRM_WAIT;
        } else {
            // Closed another way: there is nothing to confirm.
            run.stage = Stage::Ending;
            run.secret = false;
        }
    }

    /// Answers a run from what it knows. `late`: its time is up.
    fn run_answer(&mut self, id: u64, call: u32, run: Run, late: bool) {
        self.ctl.runs.remove(&run.pane);
        if matches!(run.stage, Stage::Typed) {
            let (name, m) = if late {
                (
                    Refusal::NotStarted,
                    "the line was typed, but the shell did not report that the command started",
                )
            } else {
                (Refusal::PaneExited, PANE_ENDED)
            };
            self.answer_error(id, call, name, m);
            return;
        }
        let m = match run.closed {
            Some(c) => {
                if !c.output.is_empty() {
                    let sha = control::sha256_hex(c.output.as_bytes());
                    self.control_read(id, run.pane, c.rows, c.output.len() as u64, || sha);
                }
                ControlMsg::PaneRan {
                    call,
                    record: run.record,
                    finished: c.end == CommandState::Finished,
                    still_running: false,
                    end: Some(c.end),
                    exit_code: c.exit_code,
                    duration_ms: c.duration_ms,
                    confirmed: run.confirm.decided() == Some(true),
                    matched: run.matched,
                    output: c.output,
                    output_truncated: c.truncated,
                    output_partial: c.partial,
                    approval: Approval::NotNeeded,
                }
            }
            None => ControlMsg::PaneRan {
                call,
                record: run.record,
                finished: false,
                still_running: true,
                end: None,
                exit_code: None,
                duration_ms: None,
                confirmed: false,
                matched: run.matched,
                output: String::new(),
                output_truncated: false,
                output_partial: None,
                approval: Approval::NotNeeded,
            },
        };
        self.answer(id, m);
    }

    // ------------------------------------------------------------ cancel

    /// `CallCancel`: a read or a wait that is still waiting answers
    /// `cancelled`. A run was typed already: it is not undone and answers
    /// as it would have. A call that is not waiting is ignored.
    pub(in crate::actor) fn call_cancel(&mut self, conn: ConnId, call: u32) {
        let Some(id) = self.ctl.by_conn.get(&conn).copied() else {
            return;
        };
        let Some(att) = self.ctl.open.get_mut(&id) else {
            return;
        };
        if matches!(att.calls.get(call), Some(Call::Read(_) | Call::Wait(_))) {
            att.calls.remove(call);
            self.answer_error(
                id,
                call,
                Refusal::Cancelled,
                "the call was cancelled by its caller",
            );
            self.calls_settle();
        }
    }

    // ------------------------------------------------------- the timers

    /// When the waiting calls next need the actor: the earliest deadline,
    /// and the next look while a read or a wait waits.
    pub(super) fn calls_deadline(&self) -> Option<Instant> {
        self.ctl
            .open
            .values()
            .flat_map(|a| a.calls.iter().map(|(_, c)| c.until()))
            .chain(self.ctl.next_look)
            .min()
    }

    /// No read or wait is left: the looks stop.
    fn calls_settle(&mut self) {
        let any = self
            .ctl
            .open
            .values()
            .any(|a| a.calls.iter().any(|(_, c)| !matches!(c, Call::Run(_))));
        if !any {
            self.ctl.next_look = None;
        }
    }

    /// The timers of the waiting calls: every [`POLL`] the reads and waits
    /// look at their panes; a call whose time is up is answered.
    pub(super) fn calls_due(&mut self, now: Instant) {
        let look = self.ctl.next_look.is_some_and(|t| t <= now);
        if look {
            self.ctl.next_look = Some(now + POLL);
        }
        let is_due = move |c: &Call| c.until() <= now || (look && !matches!(c, Call::Run(_)));
        let due: Vec<(u64, u32)> = self
            .ctl
            .open
            .values()
            .flat_map(|a| {
                a.calls
                    .iter()
                    .filter(move |(_, c)| is_due(c))
                    .map(move |(n, _)| (a.id, n))
            })
            .collect();
        for (id, call) in due {
            let Some(c) = self
                .ctl
                .open
                .get_mut(&id)
                .and_then(|a| a.calls.remove(call))
            else {
                continue;
            };
            let back = match c {
                Call::Read(r) => self.read_look(id, call, r, false).map(Call::Read),
                Call::Wait(w) => self.wait_look(id, call, w, false, false).map(Call::Wait),
                Call::Run(run) => {
                    self.run_answer(id, call, run, true);
                    None
                }
            };
            if let (Some(c), Some(att)) = (back, self.ctl.open.get_mut(&id)) {
                let _ = att.calls.insert(call, c.waits(), c);
            }
        }
        self.calls_settle();
    }

    // ----------------------------------------------------------- endings

    /// The program of pane `p` ended, or the pane is going (`closing`):
    /// every call waiting on it is answered now. A read gets what there is;
    /// a wait for the end is met, any other wait is refused; a run answers
    /// how its record closed, or, when the pane goes first, that it is
    /// gone.
    pub(in crate::actor) fn calls_pane_ended(&mut self, p: PaneId, closing: bool) {
        let waiting: Vec<(u64, u32)> = self
            .ctl
            .open
            .values()
            .flat_map(|a| {
                a.calls
                    .iter()
                    .filter(move |(_, c)| c.pane() == p)
                    .map(move |(n, _)| (a.id, n))
            })
            .collect();
        for (id, call) in waiting {
            let Some(c) = self
                .ctl
                .open
                .get_mut(&id)
                .and_then(|a| a.calls.remove(call))
            else {
                continue;
            };
            match c {
                Call::Read(r) => {
                    let _ = self.read_look(id, call, r, true);
                }
                Call::Wait(mut w) => {
                    let met = self
                        .wait_met(&mut w, true)
                        .unwrap_or(Err((Refusal::NotFound, PANE_CLOSED)));
                    self.wait_answer(id, call, p, met);
                }
                Call::Run(mut run) => {
                    if matches!(run.stage, Stage::Running) {
                        self.run_close_if_done(&mut run, Instant::now());
                    }
                    if closing && !matches!(run.stage, Stage::Ending) {
                        self.ctl.runs.remove(&p);
                        self.answer_error(id, call, Refusal::NotFound, PANE_CLOSED);
                    } else {
                        self.run_answer(id, call, run, false);
                    }
                }
            }
        }
        self.ctl.runs.remove(&p);
        self.calls_settle();
    }

    /// Answers every call of attachment `id` with `name`.
    pub(super) fn calls_refuse_all(&mut self, id: u64, name: Refusal, message: &'static str) {
        let Some(att) = self.ctl.open.get_mut(&id) else {
            return;
        };
        for (call, _) in att.calls.drain() {
            self.answer_error(id, call, name, message);
        }
    }

    /// Forgets the calls of attachment `id`: its runs no longer hold
    /// their panes.
    pub(super) fn calls_forget(&mut self, id: u64) {
        if let Some(att) = self.ctl.open.get_mut(&id) {
            let _ = att.calls.drain();
        }
        self.ctl.runs.retain(|_, (a, _)| *a != id);
        self.calls_settle();
    }

    /// The daemon stops: every waiting call is answered.
    pub(in crate::actor) fn calls_stopping(&mut self) {
        let ids: Vec<u64> = self.ctl.open.keys().copied().collect();
        for id in ids {
            self.calls_refuse_all(id, Refusal::Failed, "the session daemon is stopping");
        }
        self.ctl.runs.clear();
        self.ctl.next_look = None;
    }

    /// The terminal of pane `p` was reset: read cursors from before it
    /// are told.
    pub(in crate::actor) fn control_reset(&self, p: PaneId) {
        if let Some(h) = self.pane_handle(p) {
            let (epoch, row) = {
                let pane = h.pane();
                let t = pane.lock();
                let g = t.primary_grid();
                (g.geometry_epoch(), g.oldest_row_id().0)
            };
            h.note_reset(epoch, row);
        }
    }
}

/// What a `PaneWait` asks, checked before anything else: 1 to 4
/// conditions, a text of 1 to 256 bytes, a quiet time in its range.
fn check_until(until: &[WaitFor]) -> Result<(), (Refusal, &'static str)> {
    if until.is_empty() || until.len() > WAIT_CONDITIONS_MAX {
        return Err((Refusal::Invalid, "a wait has one to four conditions"));
    }
    for w in until {
        match w {
            WaitFor::Text { text, .. } if text.is_empty() => {
                return Err((Refusal::Invalid, "the text to wait for is empty"));
            }
            WaitFor::Text { text, .. } if text.len() > WAIT_TEXT_MAX => {
                return Err((
                    Refusal::TooLarge,
                    "the text to wait for is at most 256 bytes",
                ));
            }
            WaitFor::Silence { ms } if !SILENCE_MS.contains(ms) => {
                return Err((
                    Refusal::Invalid,
                    "a quiet time is 250 milliseconds to 10 minutes",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}
