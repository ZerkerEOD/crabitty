//! Command records in the actor: the marks of a pane feed its ring, what
//! the ring says goes out as quiet events and into the command log, and
//! `CommandsRequest` is answered from it.
//!
//! Everything here is what a pane's output claimed. A program that prints
//! the same marks as a shell gets the same records. Nothing in this file
//! decides a right, runs a record's text or opens a record's folder.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

use crabitty_core::layout::{TabId as CoreTab, WindowId};
use crabitty_session_proto::command::{RECORDS_MAX, Refusal};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_proto::{features, text};
use crabitty_vt_core::grid::{PromptKind, RowId};

use super::{Actor, core_pane, now_ms};
use crate::commands::{self, Clock, Outcome, rows};
use crate::msg::ConnId;

/// What the actor keeps for the command records of one pane.
#[derive(Clone, Debug, Default)]
pub(super) struct PaneRecords {
    /// The records.
    pub(super) ring: commands::Ring,
    /// The last folder report named another machine.
    pub(super) cwd_foreign: bool,
    /// The row of the command line start mark (B), when one came since
    /// the last prompt start and the last output start.
    typed: Option<RowId>,
    /// When that mark came, kept until the command ends.
    input: Option<Instant>,
    /// When the output of the running command started (C).
    output: Option<Instant>,
}

/// The two clocks of now.
fn clock() -> Clock {
    static BASE: OnceLock<Instant> = OnceLock::new();
    let base = *BASE.get_or_init(Instant::now);
    Clock {
        wall_ms: now_ms(),
        mono_ms: u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

/// This machine's name, read once. `None` when it has none.
fn local_host() -> Option<&'static str> {
    static NAME: OnceLock<String> = OnceLock::new();
    let name = NAME.get_or_init(super::host_name);
    (!name.is_empty()).then_some(name.as_str())
}

/// Sets what an old mark says in a pane's jobs state: a prompt start or a
/// command line start is "at a prompt", the second with its position; an
/// output start or a command end is "not at a prompt".
pub(super) fn seed_jobs(j: &mut crabitty_core::jobs::PaneJobs, seed: rows::Seed) {
    match seed.kind {
        PromptKind::PromptStart => j.mark(PromptKind::PromptStart, None),
        PromptKind::CommandStart => {
            j.mark(PromptKind::CommandStart, Some((seed.row.0, seed.col)));
        }
        PromptKind::OutputStart | PromptKind::CommandEnd => {
            j.at_prompt = false;
            j.input_at = None;
        }
    }
}

impl Actor {
    /// One prompt mark of pane `p`, for its command records.
    pub(super) fn record_mark(
        &mut self,
        sid: SessionId,
        p: PaneId,
        kind: PromptKind,
        row: RowId,
        exit_code: Option<i32>,
    ) {
        let at = clock();
        let now = Instant::now();
        let Some(h) = self.h.panes().get(p) else {
            return;
        };
        let Some(st) = self.panes.get_mut(&p) else {
            return;
        };
        let rec = &mut st.records;
        // The times the command log wants, as a window keeps them.
        let mut times = (None, None);
        let mut typed_row = None;
        match kind {
            PromptKind::PromptStart => {
                rec.typed = None;
                rec.input = None;
                rec.output = None;
            }
            PromptKind::CommandStart => {
                rec.typed = Some(row);
                rec.input = Some(now);
            }
            PromptKind::OutputStart => {
                // The next command line start is the next command's.
                typed_row = rec.typed.take();
                rec.output = Some(now);
            }
            PromptKind::CommandEnd => {
                rec.typed = None;
                times = (rec.input.take(), rec.output.take());
            }
        }
        let folder = commands::record_folder(st.cwd.as_deref(), rec.cwd_foreign);
        let out = {
            let pane = h.pane();
            let mut t = pane.lock();
            rows::mark(&mut rec.ring, &mut t, kind, row, exit_code, at, |t| {
                // The command line as the screen shows it between the two
                // marks; none when no command line start came since the
                // last output start.
                let command = typed_row
                    .and_then(|b| crabitty_core::pane_access::command_line(t, b, row))
                    .filter(|line| !line.is_empty())
                    .map(|line| text::sanitize(&line, crabitty_core::instance::MAX_COMMAND_LINE));
                (crabitty_core::layout::PaneId::next().0, command, folder)
            })
        };
        let finished = out.finished.then(|| {
            let r = rec.ring.newest();
            (
                r.and_then(|r| r.cwd.clone()),
                r.and_then(|r| r.command.clone()),
            )
        });
        self.record_events(p, out);
        if let Some((cwd, command)) = finished {
            self.record_logged(sid, p, times, now, exit_code, cwd, command);
        }
    }

    /// The quiet events of one mark, to the bus.
    fn record_events(&self, p: PaneId, out: Outcome) {
        let Some(e) = &self.ports.events else { return };
        for ev in out.events {
            e.quiet(p, ev);
        }
    }

    /// A record closed by its end mark, for the plugins' command log:
    /// filled as a window fills it.
    #[allow(clippy::too_many_arguments)]
    fn record_logged(
        &mut self,
        sid: SessionId,
        p: PaneId,
        (input, output): (Option<Instant>, Option<Instant>),
        now: Instant,
        exit_code: Option<i32>,
        cwd: Option<String>,
        command: Option<String>,
    ) {
        let Some(host) = self.ports.host.clone() else {
            return;
        };
        let Some(tab) = self
            .sessions
            .get(&sid)
            .and_then(|s| s.layout.tab_of(core_pane(p)))
        else {
            return;
        };
        // What a plugin that holds `terminal.commands` will be handed:
        // noted for the replay guard in this turn, before any write of a
        // plugin can reach the actor.
        let text: Vec<String> = command.iter().chain(cwd.iter()).cloned().collect();
        let kept = host.command_finished(crabitty_core::events::CommandRecord {
            window: WindowId(sid.0),
            tab: CoreTab(tab.0),
            pane: core_pane(p),
            input_started: input,
            output_started: output,
            finished: now,
            duration: output.map(|o| now.saturating_duration_since(o)),
            finished_at: SystemTime::now(),
            exit_code,
            cwd,
            command,
        });
        if kept {
            let text: Vec<&str> = text.iter().map(String::as_str).collect();
            self.served_text(sid, p, &text);
        }
    }

    /// The active screen of pane `p` changed.
    pub(super) fn record_screen(&mut self, p: PaneId) {
        if let Some(st) = self.panes.get_mut(&p) {
            rows::screen(&mut st.records.ring, clock());
        }
    }

    /// The program of pane `p` ended.
    pub(super) fn record_exit(&mut self, p: PaneId) {
        let at = clock();
        let Some(h) = self.h.panes().get(p) else {
            return;
        };
        let Some(st) = self.panes.get_mut(&p) else {
            return;
        };
        st.records.typed = None;
        st.records.input = None;
        st.records.output = None;
        let out = {
            let pane = h.pane();
            let mut t = pane.lock();
            rows::exited(&mut st.records.ring, &mut t, at)
        };
        self.record_events(p, out);
    }

    /// Pane `p` reported a folder: notes whether the report named another
    /// machine. Records opened while it does carry no folder.
    pub(super) fn record_folder_host(&mut self, p: PaneId) {
        let Some(h) = self.h.panes().get(p) else {
            return;
        };
        let foreign = {
            let pane = h.pane();
            let t = pane.lock();
            let Some(wd) = t.working_directory() else {
                return;
            };
            commands::host_is_foreign(wd.host.as_deref(), local_host())
        };
        if let Some(st) = self.panes.get_mut(&p) {
            st.records.cwd_foreign = foreign;
        }
    }

    /// A pane taken over with its screen (after a live upgrade, or from a
    /// window): its shell sits at its prompt and sends no mark before the
    /// next command, so the newest mark on the screen says where it is. No
    /// record is made from it.
    pub(super) fn record_seed(&mut self, sid: SessionId, p: PaneId) {
        let Some(h) = self.h.panes().get(p) else {
            return;
        };
        let Some(st) = self.panes.get_mut(&p) else {
            return;
        };
        let seed = {
            let pane = h.pane();
            let t = pane.lock();
            rows::seed(&mut st.records.ring, &t)
        };
        let Some(seed) = seed else { return };
        if let Some(j) = self
            .sessions
            .get_mut(&sid)
            .and_then(|s| s.layout.jobs_mut(core_pane(p)))
        {
            seed_jobs(j, seed);
        }
    }

    /// Answers `CommandsRequest`: the records of a pane of the session the
    /// connection is attached to, with any role.
    pub(super) fn commands_request(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        after: u64,
        max: u16,
    ) {
        let refuse = |a: &Self, name: Refusal, message: &str| {
            a.send(
                conn,
                ControlMsg::CallError {
                    call,
                    name,
                    message: message.into(),
                },
            );
        };
        // The call is not part of what this connection negotiated: it is
        // answered with no kind it does not know. (A connection's decoder
        // refuses the message before it gets here.)
        let negotiated = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::COMMANDS != 0);
        if !negotiated {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "command records were not negotiated",
                ErrorAbout::Request,
            );
            return;
        }
        let max = usize::from(max);
        if max == 0 || max > RECORDS_MAX {
            refuse(self, Refusal::Invalid, "max is 1 to 128");
            return;
        }
        // A program that controls a session reads the records of that
        // session's panes, with the right to read history, and each
        // answer counts as a read of the pane.
        let control = if self.on_control_side(conn) {
            match self.control_history(conn) {
                Ok(held) => Some(held),
                Err((name, message)) => {
                    refuse(self, name, message);
                    return;
                }
            }
        } else {
            None
        };
        // A pane of another session answers as one that does not exist.
        let session = match control {
            Some((_, sid)) => Some(sid),
            None => self
                .client_of(conn)
                .and_then(|id| self.clients.get(&id))
                .map(|c| c.session),
        };
        let handle = self.h.panes().get(pane);
        let state = self
            .panes
            .get_mut(&pane)
            .filter(|st| session.is_some() && st.session == session);
        let (Some(h), Some(st)) = (handle, state) else {
            refuse(self, Refusal::NotFound, "no such pane in this session");
            return;
        };
        let reply = {
            let p = h.pane();
            let mut t = p.lock();
            rows::reply(
                &mut st.records.ring,
                &mut t,
                call,
                pane,
                h.instance(),
                after,
                max,
            )
        };
        if let (Some((id, _)), ControlMsg::CommandsReply { records, .. }) = (control, &reply) {
            let text: Vec<&str> = records
                .iter()
                .flat_map(|r| [r.command.as_deref(), r.cwd.as_deref()])
                .flatten()
                .collect();
            self.control_read_commands(id, pane, &text);
        }
        self.send(conn, reply);
    }
}

#[cfg(test)]
mod tests;
