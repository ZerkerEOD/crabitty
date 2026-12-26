//! Command records in the actor: the marks of a pane feed its ring, what
//! the ring says goes out as quiet events and into the command log, and
//! `CommandsRequest` is answered from it.
//!
//! Everything here is what a pane's output claimed. A program that prints
//! the same marks as a shell gets the same records. Nothing in this file
//! decides a right, runs a record's text or opens a record's folder.
//!
//! The one exception is the fact of a pane the daemon connected with ssh
//! (`IntentSsh`, a daemon plugin's ssh open): it comes from the pane's
//! launch ([`crabitty_core::PaneLaunch::remote`]), never from output, and
//! labels its commands (`CommandFacts::via`). Such a pane's commands are
//! never looked at for elevated rights (the local program is ssh), a flood
//! of its marks is not followed, and a launch with marks that the host
//! refused at once holds with the offer to connect without them.
//!
//! In a pane whose shell signs its marks with the pane's secret, marks
//! without it that come while a command the shell signed runs are entries
//! under that command ([`Actor::entry_route`], the rule the window and the
//! capture apply too): they never end it, and neither the record ring, the
//! job gate nor the pane's task state follow them.

use std::sync::{Arc, Mutex, OnceLock};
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
use crabitty_core::events::{CommandFacts, EndState};
use crabitty_core::instance::{MAX_FACT, MAX_HOST, clean_fact};
use crabitty_core::plugins::{CaptureEvent, CommandElevated, CommandStart};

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
    /// The running command as plugins see it (capture `begin` to `end`).
    running: Option<Box<crabitty_core::events::RunningCommand>>,
    /// Who wrote to the pane since the last command started.
    pub(super) typed_by: Arc<TypedBy>,
    /// Who had written when the running command started.
    typed_at_start: Vec<String>,
    /// The connection the daemon started in the pane, when it is one.
    pub(super) via: Option<Box<crabitty_core::instance::ViaPane>>,
    /// Entries under the running command ([`Actor::entry_route`]).
    pub(super) inner: crabitty_core::instance::InnerCommands,
    /// Where the mark being handled goes, decided once before the
    /// services hear it ([`Actor::mark_route`]) and taken by
    /// [`Actor::entry_route`].
    route: Option<crabitty_core::capture::MarkRoute>,
}

/// What the start of a command found: its line, its folder, the host the
/// shell reported and the pane's size.
type OpenedFacts = (
    Option<String>,
    Option<String>,
    Option<String>,
    crabitty_vt_core::grid::Size,
);

/// Most clients named in one command's `typed_by`.
pub const TYPED_BY_MAX: usize = 8;
/// Longest client name in `typed_by`, in bytes.
pub const TYPED_LABEL_MAX: usize = 64;

/// The clients that wrote to one pane since its last command started, in
/// the order they first wrote. Noted where the bytes go (a connection's
/// reader thread, the actor's control and plugin writes): one lock and a
/// comparison per write.
#[derive(Debug, Default)]
pub(crate) struct TypedBy(Mutex<Vec<Arc<str>>>);

impl TypedBy {
    /// `label` wrote to the pane.
    pub(crate) fn note(&self, label: &Arc<str>) {
        let mut v = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if v.len() < TYPED_BY_MAX && !v.iter().any(|l| l == label) {
            v.push(Arc::clone(label));
        }
    }

    /// Who wrote, and forget them.
    pub(crate) fn take(&self) -> Vec<String> {
        let mut v = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *v)
            .iter()
            .map(|l| l.to_string())
            .collect()
    }

    /// `before` and then who wrote since, each once, [`TYPED_BY_MAX`] at
    /// most; nobody is forgotten. A command's end: what a client types
    /// while a command runs may be that command's input or the next
    /// command's line (the shell reads it when the command ends), so it
    /// is named in both records. Forgetting it here would let a client
    /// type its command unnamed while another one runs.
    pub(crate) fn with(&self, mut before: Vec<String>) -> Vec<String> {
        let v = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for l in v.iter() {
            if before.len() >= TYPED_BY_MAX {
                break;
            }
            if !before.iter().any(|b| **b == **l) {
                before.push(l.to_string());
            }
        }
        before
    }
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

impl PaneRecords {
    /// The folder a command that starts now is announced with, the pane's
    /// folder being `cwd`: none when the command runs on another computer
    /// (the last folder report named one, or the daemon connected the pane
    /// to one with ssh). `cwd` is always a folder of this computer, so it
    /// would be the wrong one.
    pub(super) fn started_folder(&self, cwd: Option<&std::path::Path>) -> Option<String> {
        commands::record_folder(cwd, self.cwd_foreign || self.via.is_some())
    }
}

/// This machine's name, read once. `None` when it has none.
fn local_host() -> Option<&'static str> {
    static NAME: OnceLock<String> = OnceLock::new();
    let name = NAME.get_or_init(super::host_name);
    (!name.is_empty()).then_some(name.as_str())
}

/// The folder of this machine a pane's folder report names
/// ([`commands::reported_folder`] on this system).
pub(super) fn reported_cwd(
    wd: &crabitty_vt_core::term::WorkingDirectory,
) -> Option<std::path::PathBuf> {
    commands::reported_folder(wd.host.as_deref(), &wd.path, local_host(), cfg!(windows))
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
        // A connection: a mark came, and the rule against a flood of them.
        // Marks that are not followed change no record; a command running
        // when a flood starts ends there.
        if let Some(v) = st.records.via.as_mut() {
            v.mark_seen = true;
            let followed = if kind == PromptKind::OutputStart {
                v.flood.start(now)
            } else {
                !v.flood.flooding(now)
            };
            if !followed {
                if kind == PromptKind::OutputStart
                    && let Some(r) = st.records.running.take()
                    && let Some(host) = &self.ports.host
                {
                    let typed = st
                        .records
                        .typed_by
                        .with(std::mem::take(&mut st.records.typed_at_start));
                    let record = r.close(EndState::Superseded, None, now, typed);
                    host.capture(CaptureEvent::End(Box::new(record)));
                }
                self.via_tell(p, now);
                return;
            }
        }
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
        let opened = (kind == PromptKind::OutputStart)
            .then(|| {
                let r = rec.ring.newest()?;
                let pane = h.pane();
                let t = pane.lock();
                let host = t.working_directory().and_then(|w| w.host.clone());
                Some((r.command.clone(), r.cwd.clone(), host, t.size()))
            })
            .flatten();
        self.record_events(p, out);
        let logged = self.record_capture(sid, p, (kind, row), exit_code, now, opened);
        if let Some((cwd, command)) = finished.filter(|_| !logged) {
            self.record_logged(sid, p, times, now, exit_code, cwd, command);
        }
        self.via_tell(p, now);
    }

    /// Routes one prompt mark of pane `p` by the rule of entries under a
    /// running command ([`crabitty_core::capture::MarkNest`], the same the
    /// window and the capture apply), before anything else follows it.
    /// Returns `true` when the mark is not the pane's own (an entry's, or
    /// one that is not followed): it is handled here, and the record ring,
    /// the job gate, the task state and the control calls do not follow
    /// it. A mark of the shell that ends the command entries were under
    /// first ends the entry still running (it lost its end), so its record
    /// comes before the command's. A pane the daemon connected with ssh has
    /// no shell of its own: its marks are its own.
    pub(super) fn entry_route(
        &mut self,
        sid: SessionId,
        p: PaneId,
        (kind, row): (PromptKind, RowId),
        exit_code: Option<i32>,
        signed: bool,
    ) -> bool {
        use crabitty_core::capture::MarkRoute;
        let now = Instant::now();
        let taken = self
            .panes
            .get_mut(&p)
            .and_then(|st| st.records.route.take());
        let route = match taken {
            Some(r) => r,
            None => {
                let r = self.mark_route(p, kind, signed);
                if let Some(st) = self.panes.get_mut(&p) {
                    st.records.route = None;
                }
                r
            }
        };
        let host = self.ports.host.clone();
        let Some(st) = self.panes.get_mut(&p) else {
            return false;
        };
        match route {
            MarkRoute::Own => {
                if signed && kind != PromptKind::CommandStart {
                    let ended = st.records.inner.outer_ended();
                    if let (Some(r), Some(h)) = (ended, &host) {
                        let record = r.close(EndState::Superseded, None, now, Vec::new());
                        h.capture(CaptureEvent::End(Box::new(record)));
                    }
                }
                false
            }
            MarkRoute::Skip => true,
            MarkRoute::Inner | MarkRoute::Flooded => {
                self.entry_mark(
                    sid,
                    p,
                    (kind, row),
                    exit_code,
                    route == MarkRoute::Inner,
                    now,
                );
                true
            }
        }
    }

    /// Where a mark of `kind` of pane `p` goes by the rule of entries
    /// under a running command, decided once per mark (the flood of
    /// entries is counted here). A pane the daemon connected with ssh has
    /// no shell of its own: its marks are its own. Kept for
    /// [`Self::entry_route`] of the same mark.
    pub(super) fn mark_route(
        &mut self,
        p: PaneId,
        kind: PromptKind,
        signed: bool,
    ) -> crabitty_core::capture::MarkRoute {
        use crabitty_core::capture::MarkRoute;
        let now = Instant::now();
        let Some(st) = self.panes.get_mut(&p) else {
            return MarkRoute::Own;
        };
        if st.records.via.is_some() {
            return MarkRoute::Own;
        }
        let route = st.records.inner.nest.route(kind, signed, now);
        let flood = st.records.inner.nest.take_flood(now);
        st.records.route = Some(route);
        if let (Some(n), Some(h)) = (flood, &self.ports.host) {
            h.command_log().note_flood(n);
        }
        route
    }

    /// One mark of an entry under pane `p`'s running command, as a window
    /// handles it (`window::events::entry_mark`): an entry that ends gets
    /// its record, a start opens one whose parent is the running command,
    /// with the facts a command of the pane gets; its rights are never
    /// looked at (it runs on the other side of that command), only its own
    /// line's `requested` mark.
    fn entry_mark(
        &mut self,
        sid: SessionId,
        p: PaneId,
        (kind, row): (PromptKind, RowId),
        exit_code: Option<i32>,
        followed: bool,
        now: Instant,
    ) {
        let host = self.ports.host.clone();
        let session = self.sessions.get(&sid);
        let tab = session.and_then(|s| s.layout.tab_of(core_pane(p)));
        let handle = self.h.panes().get(p);
        let Some(st) = self.panes.get_mut(&p) else {
            return;
        };
        let step = st.records.inner.mark(kind, row, followed, now);
        let mut events = Vec::new();
        if let Some((r, state)) = step.ended {
            let record = r.close(state, exit_code, now, Vec::new());
            if let Some(h) = &host {
                if state == EndState::Finished {
                    h.command_finished(record.clone());
                }
                events.push(CaptureEvent::End(Box::new(record)));
            }
        }
        // The command the entry goes under, as plugins saw it start.
        let parent = st.records.running.as_ref().map(|r| r.start.facts.cmd);
        if let (Some(typed), Some(h), Some(tab), Some(parent), Some(handle)) =
            (step.starts, &host, tab, parent, handle)
        {
            let (command, reported, size) = {
                let pane = handle.pane();
                let t = pane.lock();
                (
                    typed
                        .and_then(|b| crabitty_core::pane_access::command_line(&t, b, row))
                        .filter(|line| !line.is_empty())
                        .map(|line| {
                            text::sanitize(&line, crabitty_core::instance::MAX_COMMAND_LINE)
                        }),
                    t.working_directory()
                        .map(|w| (w.host.clone(), w.path.clone())),
                    t.size(),
                )
            };
            let tab_title = session
                .and_then(|s| s.layout.tab(tab))
                .and_then(|t| t.name())
                .filter(|n| !n.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| (!st.title.is_empty()).then(|| st.title.clone()));
            let log = h.command_log();
            let facts = CommandFacts {
                capture: log.next_capture(),
                cmd: log.next_cmd(core_pane(p)),
                host: reported
                    .as_ref()
                    .and_then(|(h, _)| h.as_deref())
                    .and_then(|h| clean_fact(h, MAX_HOST)),
                profile: st
                    .launch
                    .profile
                    .as_deref()
                    .and_then(|x| clean_fact(x, MAX_FACT)),
                session: Some(sid.0),
                session_name: session.and_then(|s| clean_fact(&s.name, MAX_FACT)),
                window_title: None,
                tab_title: tab_title.as_deref().and_then(|t| clean_fact(t, MAX_FACT)),
                user: crabitty_core::elevation::local_account(),
                cols: size.cols,
                rows: size.rows,
                via: None,
                parent: Some(parent),
            };
            // The output captured from this mark is the entry's.
            handle.pane().bind_capture(row, facts.capture);
            let start = CommandStart {
                window: WindowId(sid.0),
                tab: CoreTab(tab.0),
                pane: core_pane(p),
                command_line: command,
                // A folder of another machine is not this computer's (as
                // the pane's own records say).
                cwd: reported
                    .filter(|(h, _)| !commands::host_is_foreign(h.as_deref(), local_host()))
                    .map(|(_, path)| path),
                started_at: SystemTime::now(),
                facts,
            };
            let (elevation, requested) = crabitty_core::elevation::Sampler::requested_only(
                now,
                start.command_line.as_deref(),
            );
            events.push(CaptureEvent::Begin(Box::new(start.clone())));
            if let Some(m) = requested {
                events.push(CaptureEvent::Elevated(CommandElevated {
                    capture: start.facts.capture,
                    pane: start.pane,
                    how: m.how,
                    by: m.by,
                }));
            }
            st.records.inner.running = Some(Box::new(crabitty_core::events::RunningCommand {
                start,
                input_started: st.records.inner.input.take(),
                output_started: now,
                elevation,
            }));
        }
        if let Some(h) = &host {
            for e in events {
                h.capture(e);
            }
        }
    }

    /// The running command of pane `p` for plugins (plugins spec 24): a
    /// start opens it (`begin`, and `requested` when the line asks for
    /// another user) and closes the one before as `superseded`, as a
    /// prompt start does; an end mark closes it as `finished`. Returns
    /// whether that end went into the 1.0 command log here (with its
    /// facts), so `record_logged` does not log it again.
    fn record_capture(
        &mut self,
        sid: SessionId,
        p: PaneId,
        (kind, row): (PromptKind, RowId),
        exit_code: Option<i32>,
        now: Instant,
        opened: Option<OpenedFacts>,
    ) -> bool {
        let Some(host) = self.ports.host.clone() else {
            return false;
        };
        let unmarked = self.capture_unmarked(p);
        let Some(st) = self.panes.get_mut(&p) else {
            return false;
        };
        let rec = &mut st.records;
        let mut events = Vec::new();
        let mut logged = false;
        let ended = match kind {
            PromptKind::PromptStart | PromptKind::OutputStart => {
                rec.running.take().map(|r| (r, EndState::Superseded))
            }
            PromptKind::CommandEnd => rec.running.take().map(|r| (r, EndState::Finished)),
            PromptKind::CommandStart => None,
        };
        if let Some((r, state)) = ended {
            // Who typed while it ran stays noted for the next command.
            let typed = rec.typed_by.with(std::mem::take(&mut rec.typed_at_start));
            let record = r.close(state, exit_code, now, typed);
            if state == EndState::Finished {
                host.command_finished(record.clone());
                logged = true;
            }
            events.push(CaptureEvent::End(Box::new(record)));
        }
        let session = self.sessions.get(&sid);
        let tab = session.and_then(|s| s.layout.tab_of(core_pane(p)));
        if let (Some((command, cwd, reported, size)), Some(tab)) = (opened, tab) {
            let tab_title = session
                .and_then(|s| s.layout.tab(tab))
                .and_then(|t| t.name())
                .filter(|n| !n.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| (!st.title.is_empty()).then(|| st.title.clone()));
            let log = host.command_log();
            let facts = CommandFacts {
                capture: log.next_capture(),
                cmd: log.next_cmd(core_pane(p)),
                host: reported.as_deref().and_then(|h| clean_fact(h, MAX_HOST)),
                profile: st
                    .launch
                    .profile
                    .as_deref()
                    .and_then(|x| clean_fact(x, MAX_FACT)),
                session: Some(sid.0),
                session_name: session.and_then(|s| clean_fact(&s.name, MAX_FACT)),
                window_title: None,
                tab_title: tab_title.as_deref().and_then(|t| clean_fact(t, MAX_FACT)),
                user: crabitty_core::elevation::local_account(),
                cols: size.cols,
                rows: size.rows,
                // Known from the launch, never from output.
                via: rec.via.as_ref().map(|v| v.via(unmarked)),
                parent: None,
            };
            // The output captured from this mark is this command's
            // (plugins spec 26.4).
            if let Some(h) = self.h.panes().get(p) {
                h.pane().bind_capture(row, facts.capture);
            }
            let start = CommandStart {
                window: WindowId(sid.0),
                tab: CoreTab(tab.0),
                pane: core_pane(p),
                command_line: command,
                cwd,
                started_at: SystemTime::now(),
                facts,
            };
            // A connection's foreground program is ssh: never looked at,
            // only the line's own `requested` mark.
            let (elevation, requested) = if rec.via.is_some() {
                crabitty_core::elevation::Sampler::requested_only(
                    now,
                    start.command_line.as_deref(),
                )
            } else {
                crabitty_core::elevation::Sampler::new(now, start.command_line.as_deref())
            };
            events.push(CaptureEvent::Begin(Box::new(start.clone())));
            if let Some(m) = requested {
                events.push(CaptureEvent::Elevated(CommandElevated {
                    capture: start.facts.capture,
                    pane: start.pane,
                    how: m.how,
                    by: m.by,
                }));
            }
            rec.typed_at_start = rec.typed_by.take();
            rec.running = Some(Box::new(crabitty_core::events::RunningCommand {
                start,
                input_started: rec.input,
                output_started: now,
                elevation,
            }));
        }
        for e in events {
            host.capture(e);
        }
        if kind == PromptKind::OutputStart {
            self.elevation_look(p, now);
        }
        logged
    }

    /// One look for elevated rights at pane `p`'s running command when one
    /// is due (plugins spec 24.3); a stronger mark is told as `elevated`.
    /// Only while a plugin listens to commands.
    fn elevation_look(&mut self, p: PaneId, now: Instant) {
        let Some(host) = self.ports.host.clone() else {
            return;
        };
        let pid = self.h.panes().get(p).and_then(|h| h.pid());
        let Some(r) = self
            .panes
            .get_mut(&p)
            .and_then(|st| st.records.running.as_mut())
        else {
            return;
        };
        if r.elevation.due().is_none_or(|d| d > now) {
            return;
        }
        let Some(pid) = pid.filter(|_| host.listening()) else {
            r.elevation.stop();
            return;
        };
        if let Some(m) = r.elevation.record(crabitty_core::elevation::look_pane(pid)) {
            host.capture(CaptureEvent::Elevated(CommandElevated {
                capture: r.start.facts.capture,
                pane: r.start.pane,
                how: m.how,
                by: m.by,
            }));
        }
    }

    /// When the next look for elevated rights is due (`next_deadline`).
    pub(super) fn elevation_deadline(&self) -> Option<Instant> {
        self.panes
            .values()
            .filter_map(|st| st.records.running.as_ref()?.elevation.due())
            .min()
    }

    /// The looks for elevated rights that are due (`timers`).
    pub(super) fn elevation_timers(&mut self, now: Instant) {
        let due: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, st)| {
                st.records
                    .running
                    .as_ref()
                    .and_then(|r| r.elevation.due())
                    .is_some_and(|d| d <= now)
            })
            .map(|(p, _)| *p)
            .collect();
        for p in due {
            self.elevation_look(p, now);
        }
    }

    /// Who a connection is in `typed_by`: `local`, `ssh`,
    /// `shared:<account>` or `device:<name>` (the owner's name for the
    /// device, else the first 16 digits of its key id); cleaned and cut.
    pub(super) fn typed_label(&self, peer: &crabitty_session_transport::PeerInfo) -> Arc<str> {
        use crabitty_session_transport::PeerKind;
        let who = || self.control_who(peer);
        let label = match peer.kind {
            PeerKind::Local => "local".to_owned(),
            PeerKind::Ssh => "ssh".to_owned(),
            PeerKind::Shared => format!(
                "shared:{}",
                who()
                    .or_else(|| peer.uid.map(|u| u.to_string()))
                    .unwrap_or_default()
            ),
            PeerKind::Tls | PeerKind::Broker => format!(
                "device:{}",
                who()
                    .or_else(|| peer
                        .device
                        .as_ref()
                        .map(|d| d.key_id.chars().take(16).collect()))
                    .unwrap_or_default()
            ),
        };
        Arc::from(text::sanitize(&label, TYPED_LABEL_MAX).as_str())
    }

    /// `label` wrote to pane `p` (a control or plugin write).
    pub(super) fn note_typed(&self, p: PaneId, label: &str) {
        if let Some(st) = self.panes.get(&p) {
            st.records.typed_by.note(&Arc::from(label));
        }
    }

    /// Pane `p`'s note of who writes to it (an attached client's input).
    pub(super) fn typed_by_of(&self, p: PaneId) -> Option<Arc<TypedBy>> {
        self.panes
            .get(&p)
            .map(|st| Arc::clone(&st.records.typed_by))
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
        host.command_finished(crabitty_core::events::CommandRecord {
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
            facts: crabitty_core::events::CommandFacts::default(),
            outcome: crabitty_core::events::CommandOutcome::default(),
        });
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
        // Plugins: an entry still running under the command, then the
        // command, end with their pane.
        st.records.inner.nest.exited();
        let entry = st
            .records
            .inner
            .outer_ended()
            .map(|r| r.close(EndState::PaneExited, None, Instant::now(), Vec::new()));
        let ended = st.records.running.take().map(|r| {
            let typed = st
                .records
                .typed_by
                .with(std::mem::take(&mut st.records.typed_at_start));
            r.close(EndState::PaneExited, None, Instant::now(), typed)
        });
        self.record_events(p, out);
        if let Some(host) = &self.ports.host {
            for record in [entry, ended].into_iter().flatten() {
                host.capture(CaptureEvent::End(Box::new(record)));
            }
        }
        // A flood that was going on is told now.
        self.via_tell(p, Instant::now());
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

    // ------------------------------------------- panes connected with ssh

    /// `IntentSsh` from a window of this computer: the facts are checked
    /// again here (the alias and the distribution by their rules, the
    /// texts cleaned and bounded; a refusal is the intent's `Failed`), then
    /// the intent goes as an `Intent` would, and the pane it starts makes
    /// the connection ([`Self::remote_for_spawn`]).
    pub(super) fn ssh_intent(
        &mut self,
        conn: ConnId,
        id: crabitty_session_proto::ids::IntentId,
        rev: u64,
        intent: &crabitty_session_proto::intent::Intent,
        remote: &crabitty_session_proto::remote::RemoteSpawn,
    ) {
        use crabitty_session_proto::intent::{Intent, IntentOutcome};
        // Only a connection that negotiated the bit: never a peer from
        // another account, which is not granted it. (A connection's
        // decoder refuses the kind before it gets here.)
        let negotiated = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::REMOTE_MARKS != 0);
        if !negotiated {
            self.send(
                conn,
                ControlMsg::IntentResult {
                    id,
                    outcome: IntentOutcome::Forbidden,
                },
            );
            return;
        }
        let launch = match crabitty_core::launch::remote_from_wire(remote) {
            Ok(l) => l,
            Err(m) => {
                self.send(
                    conn,
                    ControlMsg::IntentResult {
                        id,
                        outcome: IntentOutcome::Failed(text::sanitize(&m, text::MESSAGE_MAX)),
                    },
                );
                return;
            }
        };
        // The codec lets only these two through; said again here.
        if !matches!(intent, Intent::NewTab(_) | Intent::Split { .. }) {
            self.send(
                conn,
                ControlMsg::IntentResult {
                    id,
                    outcome: IntentOutcome::Failed("an ssh intent opens a pane".into()),
                },
            );
            return;
        }
        self.spawn_remote = Some(Box::new(launch));
        self.asked_by(conn, false, |a| a.intent(conn, id, rev, intent));
        self.spawn_remote = None;
    }

    /// `LayoutRemotes`: kept for the session layout this connection sends
    /// next, from a connection that negotiated the bit and may write;
    /// refused (`Forbidden`) otherwise.
    pub(super) fn keep_layout_remotes(
        &mut self,
        conn: ConnId,
        remotes: Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)>,
    ) {
        let negotiated = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::REMOTE_MARKS != 0);
        if !negotiated || !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        self.layout_remotes = Some((conn, remotes));
    }

    /// The `LayoutRemotes` `conn` sent for the session layout it sends
    /// now, taken (whether the layout is then built or refused).
    pub(super) fn pending_layout_remotes(
        &mut self,
        conn: ConnId,
    ) -> Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)> {
        self.layout_remotes
            .take()
            .filter(|(k, _)| *k == conn)
            .map(|(_, r)| r)
            .unwrap_or_default()
    }

    /// The connections of the panes `panes` of a session layout
    /// (`launches[i]` for `panes[i]`), from its `LayoutRemotes`: each
    /// checked again as a window's is (`IntentSsh`), always without
    /// command marks (a pane started from saved state never sends them),
    /// kept until its spawn takes it. An entry refused or past the panes
    /// leaves its pane to its launch.
    pub(super) fn set_pane_remotes(
        &mut self,
        remotes: Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)>,
        panes: &[PaneId],
    ) {
        self.pane_remotes.clear();
        for (i, spawn) in remotes {
            let Some(&p) = panes.get(i as usize) else {
                continue;
            };
            if let Ok(mut l) = crabitty_core::launch::remote_from_wire(&spawn) {
                l.marks = crabitty_core::remote_launch::RemoteMarks::Plain;
                self.pane_remotes.insert(p, Box::new(l));
            }
        }
    }

    /// Before a respawn ends pane `p` (which forgets its state): the
    /// connection it made, without command marks (those are sent only by
    /// a launch the plugin asks for at that moment), kept for the spawn
    /// that starts it again ([`remote_for_spawn`](Self::remote_for_spawn)
    /// takes it). Nothing for a pane that was no connection.
    pub(crate) fn keep_remote_for_respawn(&mut self, p: PaneId) {
        if let Some(v) = self.panes.get(&p).and_then(|st| st.records.via.as_ref()) {
            self.pane_remotes.insert(p, Box::new(v.plain()));
        }
    }

    /// The connection the pane `p` starts now makes (`spawn_with`): a
    /// respawn of a pane that had one makes it again with its facts and
    /// without command marks (kept by
    /// [`keep_remote_for_respawn`](Self::keep_remote_for_respawn), or the
    /// pane's own when it was not ended first); else the one the request
    /// being carried out asked for, taken once.
    pub(super) fn remote_for_spawn(
        &mut self,
        p: PaneId,
        replace: bool,
    ) -> Option<Box<crabitty_core::remote_launch::RemoteLaunch>> {
        if replace && let Some(v) = self.panes.get(&p).and_then(|st| st.records.via.as_ref()) {
            return Some(Box::new(v.plain()));
        }
        if let Some(r) = self.pane_remotes.remove(&p) {
            return Some(r);
        }
        self.spawn_remote.take()
    }

    /// Pane `p` started, or was taken over with its program (a live
    /// upgrade, a window that became a session): the connection its
    /// launch names, if any, is kept as its fact and told to the plugin
    /// host. A connection taken over keeps its marks mode.
    pub(super) fn via_opened(&mut self, p: PaneId) {
        let remote = self
            .h
            .panes()
            .get(p)
            .and_then(|h| h.pane().launch().remote.clone());
        let handed = self.factory.handed_via(p);
        let Some(st) = self.panes.get_mut(&p) else {
            return;
        };
        let now = Instant::now();
        st.records.via = remote.map(|r| {
            Box::new(match handed {
                Some(marked) => crabitty_core::instance::ViaPane::handed(r, marked, now),
                None => crabitty_core::instance::ViaPane::new(r, now),
            })
        });
        self.via_tell(p, Instant::now());
    }

    /// Whether pane `p`'s capture keeps panes without marks (the default
    /// while capture is off).
    fn capture_unmarked(&self, p: PaneId) -> bool {
        self.h
            .panes()
            .get(p)
            .and_then(|h| h.pane().capture_unmarked())
            .unwrap_or(crabitty_core::capture::CaptureOptions::default().unmarked)
    }

    /// Tells the plugin host what the daemon knows of pane `p`'s
    /// connection when its marks mode is not the one told last, and counts
    /// the command starts a flood that ended did not follow. Nothing for
    /// other panes.
    pub(super) fn via_tell(&mut self, p: PaneId, now: Instant) {
        let Some(host) = self.ports.host.clone() else {
            return;
        };
        if self.panes.get(&p).is_none_or(|st| st.records.via.is_none()) {
            return;
        }
        let unmarked = self.capture_unmarked(p);
        let Some(v) = self
            .panes
            .get_mut(&p)
            .and_then(|st| st.records.via.as_mut())
        else {
            return;
        };
        if let Some(n) = v.flood.take_ended(now) {
            host.command_log().note_flood(n);
        }
        if let Some(marks) = v.changed(unmarked) {
            host.pane_via(crabitty_core::plugins::PaneVia {
                pane: core_pane(p),
                launch: v.launch.clone(),
                marks,
            });
        }
    }

    /// Pane `p`'s program ended with `code` or `signal`: whether that is
    /// the fast failure of a connection with command marks
    /// ([`crabitty_core::instance::ViaPane::fast_failure`]). When it is,
    /// the plugin that opened the pane is told, and a respawn connects
    /// without marks.
    pub(super) fn via_failed_fast(
        &mut self,
        p: PaneId,
        code: Option<i32>,
        signal: Option<i32>,
    ) -> bool {
        let now = Instant::now();
        let Some(v) = self
            .panes
            .get_mut(&p)
            .and_then(|st| st.records.via.as_mut())
        else {
            return false;
        };
        if !v.fast_failure(now, code, signal) {
            return false;
        }
        v.failed = true;
        if let Some(host) = &self.ports.host {
            host.ssh_marks_failed(&v.launch.source, core_pane(p), &v.launch.alias);
        }
        true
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
