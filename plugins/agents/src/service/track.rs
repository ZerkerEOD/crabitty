//! Runs (ADR 0167): what the process scan, the shells' command marks and
//! the agents' start hooks say, put together into the kept record
//! ([`crate::runs`]).
//!
//! - A program of a known agent that the scan shows is a run until a scan
//!   no longer shows it.
//! - A command mark names a program by its first word only. For a known
//!   agent it is a hint: the scan ties it to the program it finds in that
//!   pane, and the mark's time becomes the run's start. A command that
//!   ended before a scan saw it is a short run from its marks. A mark
//!   whose program no scan finds is dropped.
//! - A program of the `also_count` setting is a run from its marks alone.
//!
//! Marks are printed into a pane, so any program can forge them: they are
//! recorded and shown, a running program is never taken for ended because
//! of one, and at most [`MARKS_A_MINUTE`] are looked at.

use std::collections::{BTreeMap, BTreeSet};

use crabitty_plugin_rpc::remote as rr;

use super::{CONFIRM_MS, Run, SCAN_MS, Service, ident};
use crate::cmdline;
use crate::events::Finished;
use crate::host::Host;
use crate::live::{self, Running};
use crate::registry;
use crate::runs::{Begin, Kept, Learnt, Record, StartFrom, rank};
use crate::sanitize;
use crate::schema::Agent;

/// Marks kept at most.
const MAX_MARKS: usize = 64;
/// Marks of agents looked at in one minute at most.
pub const MARKS_A_MINUTE: u32 = 30;
/// Two times of one start (the start event and the end event tell it
/// apart by the daemon's clock reads).
const SAME_START_MS: u64 = 2_000;
/// How long after a run's end its command's end mark still corrects it.
const LATE_END_MS: u64 = 10_000;
/// How long after a program was first seen its start hook still counts.
const HOOK_NEAR_MS: u64 = 10_000;
/// How often the record's retention is applied.
const RETAIN_MS: u64 = 3_600_000;

/// A command that started an agent, from its marks.
#[derive(Clone, Debug)]
struct Mark {
    pane: u64,
    session: u64,
    program: String,
    /// `None`: a program of the `also_count` setting.
    agent: Option<Agent>,
    cwd: Option<String>,
    started: u64,
    ended: Option<u64>,
    /// The run it is.
    run: Option<String>,
    /// A scan after its start showed no such program in the pane.
    refused: bool,
    /// Its end was told before its start: the start is still to come.
    early: bool,
}

/// The service's part of the record.
#[derive(Debug)]
pub(super) struct Tracker {
    pub(super) record: Record,
    marks: Vec<Mark>,
    /// The last verified start hook of each pane.
    pub(super) hooks: BTreeMap<u64, (Agent, u64)>,
    /// Runs read from the disk as open that no scan has matched yet.
    stale: BTreeSet<String>,
    /// A scan has looked.
    pub(super) looked: bool,
    /// The process list has answered.
    listed: bool,
    minute: (u64, u32),
    retained_ms: u64,
}

impl Tracker {
    pub(super) fn new(record: Record, now: u64) -> Self {
        let stale = record.open_runs().map(|r| r.id.clone()).collect();
        Self {
            record,
            marks: Vec::new(),
            hooks: BTreeMap::new(),
            stale,
            looked: false,
            listed: false,
            minute: (0, 0),
            retained_ms: now,
        }
    }

    /// Whether another mark may be looked at in this minute.
    fn admit(&mut self, t: u64) -> bool {
        let minute = t / 60_000;
        if self.minute.0 != minute {
            self.minute = (minute, 0);
        }
        self.minute.1 += 1;
        self.minute.1 <= MARKS_A_MINUTE
    }

    fn push(&mut self, m: Mark) {
        if self.marks.len() >= MAX_MARKS {
            self.marks.remove(0);
        }
        self.marks.push(m);
    }

    /// The open run of a program in a scan.
    pub(super) fn run_of(&self, r: &Running, exact: bool) -> Option<&Kept> {
        self.record.open_runs().find(|k| {
            k.agent == r.agent.name()
                && if exact {
                    k.pid == Some(r.pid)
                        && k.raw_start == r.started
                        // Without a start time a process id may be
                        // another program's after a restart.
                        && (r.started != 0 || !self.stale.contains(&k.id))
                } else {
                    k.pid.is_none() && k.pane == r.pane && !self.stale.contains(&k.id)
                }
        })
    }
}

fn folder(c: Option<&str>) -> Option<String> {
    c.map(live::clean_folder)
        .filter(|c| sanitize::valid_agent_path(c))
}

/// Whether a kept run is of a program of the `also_count` setting.
fn from_marks_only(k: &Kept) -> bool {
    Agent::from_name(&k.agent).is_none()
}

impl Service {
    /// The program a command line starts, when it is counted: its name and
    /// the agent it is (`None`: a program of the `also_count` setting).
    fn counted(&self, line: &str) -> Option<(String, Option<Agent>)> {
        let p = cmdline::program_of(line)?;
        if let Some(a) = Agent::from_name(p) {
            return Some((a.name().to_owned(), Some(a)));
        }
        self.settings
            .also_count
            .iter()
            .find(|n| cmdline::same_program(n, p))
            .map(|n| (n.clone(), None))
    }

    /// The next process scan comes within [`CONFIRM_MS`].
    fn scan_soon(&mut self, t: u64) {
        self.last_scan_ms = self
            .last_scan_ms
            .min(t.saturating_sub(SCAN_MS.saturating_sub(CONFIRM_MS)));
    }

    /// `terminal2-guest.on-terminal-events`: a command started in a pane.
    pub fn on_command_started(&mut self, h: &mut dyn Host, ev: &rr::CommandStart) {
        let t = h.now_ms();
        let started = if ev.started == 0 {
            t
        } else {
            ev.started.min(t)
        };
        let named = ev.command_line.as_deref().and_then(|l| self.counted(l));
        if let Some((program, _)) = &named
            && let Some(m) = self.track.marks.iter_mut().find(|m| {
                m.early
                    && m.pane == ev.pane
                    && m.program == *program
                    && m.started.abs_diff(started) <= SAME_START_MS
            })
        {
            // Its end was told first.
            m.early = false;
            return;
        }
        // The pane's shell takes commands again, so what it ran before has
        // ended (for a known agent the next scan has the last word).
        let mut before = false;
        for m in &mut self.track.marks {
            if m.pane == ev.pane && m.ended.is_none() {
                m.ended = Some(started);
                before = true;
                if m.agent.is_none()
                    && let Some(id) = &m.run
                {
                    self.track.record.end(t, id, started, true);
                }
            }
        }
        if before {
            self.scan_soon(t);
        }
        let Some((program, agent)) = named else {
            return;
        };
        if !self.track.admit(t) {
            return;
        }
        let mut m = Mark {
            pane: ev.pane,
            session: ev.window,
            program,
            agent,
            cwd: folder(ev.cwd.as_deref()),
            started,
            ended: None,
            run: None,
            refused: false,
            early: false,
        };
        if agent.is_none() {
            // Without a folder it runs on another computer, or nobody
            // knows where: not a run of this one.
            m.run = self.begin_from_mark(t, &m);
            if m.run.is_none() {
                return;
            }
        }
        self.track.push(m);
        self.scan_soon(t);
    }

    fn begin_from_mark(&mut self, t: u64, m: &Mark) -> Option<String> {
        self.track.record.begin(
            t,
            Begin {
                agent: m.program.clone(),
                cwd: m.cwd.clone()?,
                started_ms: m.started,
                start_from: StartFrom::Command,
                pane: Some(m.pane),
                session: Some(m.session),
                pid: None,
                raw_start: 0,
            },
        )
    }

    /// `events.command-finished`: a command ended in a pane.
    pub fn on_command_finished(&mut self, h: &mut dyn Host, f: &Finished) {
        let t = h.now_ms();
        let finished = f.finished.min(t);
        let named = f.command_line.as_deref().map(|l| self.counted(l));
        if named == Some(None) {
            return;
        }
        let named = named.flatten();
        let at = self.track.marks.iter().rposition(|m| {
            m.pane == f.pane
                && !m.early
                && named.as_ref().is_none_or(|(p, _)| *p == m.program)
                && f.started
                    .is_none_or(|s| s.abs_diff(m.started) <= SAME_START_MS)
        });
        if let Some(i) = at {
            let m = &mut self.track.marks[i];
            m.ended = Some(finished);
            let (agent, run, pane, refused) = (m.agent, m.run.clone(), m.pane, m.refused);
            match run {
                Some(id) if agent.is_none() => {
                    self.track.record.end(t, &id, finished, true);
                    self.track.marks.remove(i);
                    self.drop_row(h, pane);
                }
                Some(id) => {
                    self.correct_end(t, &id, finished);
                    self.scan_soon(t);
                }
                None if refused => {
                    self.track.marks.remove(i);
                }
                None => self.scan_soon(t),
            }
            return;
        }
        let (Some((program, agent)), Some(started)) = (named, f.started) else {
            return;
        };
        let started = started.min(finished);
        // A program the scan found without its start mark (the plugin
        // started after it did): the end mark tells both.
        let known = self
            .track
            .record
            .runs()
            .values()
            .filter(|k| k.agent == program && k.pane == Some(f.pane) && !from_marks_only(k))
            .filter(|k| {
                k.ended_ms
                    .is_none_or(|e| e >= finished && e - finished <= LATE_END_MS)
                    && k.started_ms <= finished
            })
            .max_by_key(|k| k.started_ms)
            .map(|k| (k.id.clone(), k.started_ms));
        if !self.track.admit(t) {
            return;
        }
        let mut m = Mark {
            pane: f.pane,
            session: f.window,
            program,
            agent,
            cwd: folder(f.cwd.as_deref()),
            started,
            ended: Some(finished),
            run: None,
            refused: false,
            early: true,
        };
        match known {
            Some((id, begun)) => {
                if started <= begun + live::START_SLACK_MS {
                    self.track.record.learn(
                        t,
                        &id,
                        Learnt {
                            start: Some((started.min(begun), StartFrom::Command)),
                            ..Learnt::default()
                        },
                    );
                }
                self.correct_end(t, &id, finished);
                m.run = Some(id);
                m.early = false;
            }
            None if agent.is_none() => {
                m.run = self.begin_from_mark(t, &m);
                let Some(id) = &m.run else { return };
                self.track.record.end(t, id, finished, true);
            }
            None => {}
        }
        self.track.push(m);
        self.scan_soon(t);
    }

    /// A run a scan has ended already ends when its command's end mark
    /// says, when that was a moment before.
    fn correct_end(&mut self, t: u64, id: &str, finished: u64) {
        let late = self
            .track
            .record
            .runs()
            .get(id)
            .and_then(|k| k.ended_ms.filter(|_| k.end_known))
            .is_some_and(|e| finished < e && e - finished <= LATE_END_MS);
        if late {
            self.track.record.end(t, id, finished, true);
        }
    }

    /// Events of commands were lost: an end may be among them, so runs
    /// known by their marks alone end here, their end not known.
    pub(super) fn commands_lost(&mut self, h: &mut dyn Host) {
        let t = h.now_ms();
        let open: Vec<String> = self
            .track
            .record
            .open_runs()
            .filter(|k| from_marks_only(k))
            .map(|k| k.id.clone())
            .collect();
        self.end_unknown(h, t, &open);
        // Hints without an end would wait for one that is gone.
        self.track.marks.retain(|m| m.ended.is_some());
    }

    fn end_unknown(&mut self, h: &mut dyn Host, t: u64, ids: &[String]) {
        for id in ids {
            let pane = self.track.record.runs().get(id).and_then(|k| k.pane);
            self.track.record.end(t, id, t, false);
            self.track.marks.retain(|m| m.run.as_ref() != Some(id));
            if let Some(p) = pane {
                self.drop_row(h, p);
            }
        }
    }

    /// Programs no longer in the `also_count` setting are not counted from
    /// now on.
    pub(super) fn recount(&mut self, h: &mut dyn Host) {
        let t = h.now_ms();
        let gone: Vec<String> = self
            .track
            .record
            .open_runs()
            .filter(|k| from_marks_only(k) && !self.settings.also_count.contains(&k.agent))
            .filter(|k| !self.track.stale.contains(&k.id))
            .map(|k| k.id.clone())
            .collect();
        self.end_unknown(h, t, &gone);
    }

    /// The row of a program known by its marks goes at once.
    fn drop_row(&mut self, h: &mut dyn Host, pane: u64) {
        let key = registry::key(Agent::Other, &format!("pane-{pane}"));
        if self.reg.sessions.remove(&key).is_some() {
            self.broadcast_sessions(h);
        }
    }

    /// The rows of the programs known by their marks, for a scan.
    pub(super) fn counted_rows(&self, panes: &[rr::PaneInfo], rows: &mut BTreeMap<String, Run>) {
        for k in self.track.record.open_runs() {
            let Some(pane) = k.pane else { continue };
            if !from_marks_only(k)
                || self.track.stale.contains(&k.id)
                || !panes.iter().any(|p| p.id == pane)
            {
                continue;
            }
            rows.insert(
                registry::key(Agent::Other, &format!("pane-{pane}")),
                Run {
                    agent: Agent::Other,
                    program: Some(k.agent.clone()),
                    pane: Some(pane),
                    pid: None,
                    cwd: Some(k.cwd.clone()),
                    path: None,
                    file_ms: None,
                },
            );
        }
    }

    /// The best start time known of a program: the time, how it is known
    /// and the mark that told it.
    fn start_of(
        &self,
        r: &Running,
        id: u64,
        exact: bool,
        sid: Option<&str>,
        run: Option<&str>,
    ) -> (u64, StartFrom, Option<usize>) {
        let own = self.start_unit.epoch_ms(r.started).filter(|_| exact);
        let (first, floor) = self.seen.get(&id).map_or((0, 0), |s| (s.first, s.floor));
        let base = own.unwrap_or(first);
        let slack = live::START_SLACK_MS;
        if !run.is_some_and(|run| {
            self.track
                .marks
                .iter()
                .any(|m| m.run.as_deref() == Some(run))
        }) {
            let mark = self.track.marks.iter().rposition(|m| {
                m.agent == Some(r.agent)
                    && Some(m.pane) == r.pane
                    && m.run.is_none()
                    && m.started <= base + slack
                    // One that ended is this program's only when the
                    // program was there before that.
                    && m.ended.is_none_or(|e| base <= e + slack)
            });
            if let Some(i) = mark {
                let at = self.track.marks[i].started.min(base);
                return (at, StartFrom::Command, Some(i));
            }
        }
        let after = |at: u64| at + slack >= floor && own.is_none_or(|o| at + slack >= o);
        if let Some((a, at)) = r.pane.and_then(|p| self.track.hooks.get(&p))
            && *a == r.agent
            && *at <= base + HOOK_NEAR_MS
            && after(*at)
        {
            return ((*at).min(base), StartFrom::Hook, None);
        }
        // The session file's first record, when it can be this program's:
        // written before the program was seen, not before it can have
        // started, and of a session no earlier run had (one that was
        // resumed began long before).
        let file =
            sid.and_then(|sid| {
                self.files
                    .values()
                    .find(|f| f.agent == r.agent && f.id.as_deref() == Some(sid))
                    .and_then(|f| f.started)
                    .filter(|at| *at < base && after(*at))
                    .filter(|_| {
                        !self.track.record.runs().values().any(|k| {
                            Some(k.id.as_str()) != run && k.sessions.iter().any(|s| s == sid)
                        })
                    })
            });
        match file {
            Some(at) => (at, StartFrom::File, None),
            None => (base, StartFrom::Seen, None),
        }
    }

    /// One scan's programs into the record. `sids`: the session of each
    /// program, where it is known.
    pub(super) fn track_runs(
        &mut self,
        t: u64,
        running: &[Running],
        sids: &[Option<String>],
        exact: bool,
        panes: &[rr::PaneInfo],
    ) {
        self.track.looked = true;
        if exact {
            self.track.listed = true;
        } else if self.track.listed {
            // The list did not answer this once: nothing is known, so
            // nothing starts or ends.
            return;
        }
        let mut live: BTreeSet<String> = BTreeSet::new();
        for (r, sid) in running.iter().zip(sids) {
            let found = self
                .track
                .run_of(r, exact)
                .map(|k| (k.id.clone(), k.start_from));
            let run = found.as_ref().map(|(id, _)| id.as_str());
            let (at, from, mark) = self.start_of(r, ident(r, exact), exact, sid.as_deref(), run);
            let place = r.pane.map(|p| {
                let s = self.reg.sessions.values().find(|s| s.pane == Some(p));
                (p, s.and_then(|s| s.session))
            });
            let id = match found {
                Some((id, had)) => {
                    let start = (rank(from) < rank(had)).then_some((at, from));
                    self.track.record.learn(
                        t,
                        &id,
                        Learnt {
                            start,
                            session_id: sid.clone(),
                            place,
                        },
                    );
                    id
                }
                None => {
                    // The program's own folder, else the one its command
                    // started in, else the pane's (a folder that cannot
                    // be read, on Windows).
                    let cwd = folder(r.cwd.as_deref())
                        .or_else(|| mark.and_then(|i| self.track.marks[i].cwd.clone()))
                        .or_else(|| {
                            let p = panes.iter().find(|p| Some(p.id) == r.pane)?;
                            folder(p.cwd.as_deref())
                        });
                    let Some(cwd) = cwd else { continue };
                    let id = self.track.record.begin(
                        t,
                        Begin {
                            agent: r.agent.name().to_owned(),
                            cwd,
                            started_ms: at,
                            start_from: from,
                            pane: r.pane,
                            session: place.and_then(|p| p.1),
                            pid: exact.then_some(r.pid),
                            raw_start: r.started,
                        },
                    );
                    let Some(id) = id else { continue };
                    self.track.record.learn(
                        t,
                        &id,
                        Learnt {
                            session_id: sid.clone(),
                            ..Learnt::default()
                        },
                    );
                    id
                }
            };
            if let Some(i) = mark {
                self.track.marks[i].run = Some(id.clone());
            }
            live.insert(id);
        }
        self.end_runs(t, &live, panes);
        self.settle_marks(t, panes);
        self.track
            .hooks
            .retain(|p, _| panes.iter().any(|x| x.id == *p));
        self.track.record.alive(t, false);
        if t.saturating_sub(self.track.retained_ms) >= RETAIN_MS {
            self.track.retained_ms = t;
            self.track.record.retain(t);
        }
    }

    /// Ends the open runs a scan did not show.
    fn end_runs(&mut self, t: u64, live: &BTreeSet<String>, panes: &[rr::PaneInfo]) {
        let stale = std::mem::take(&mut self.track.stale);
        let last = self.track.record.last_alive();
        let over: Vec<(String, u64, bool)> = self
            .track
            .record
            .open_runs()
            .filter(|k| !live.contains(&k.id))
            .filter_map(|k| {
                if stale.contains(&k.id) {
                    // It ended while nobody looked.
                    return Some((k.id.clone(), last.max(k.changed_ms), false));
                }
                if from_marks_only(k) && k.pane.is_some_and(|p| panes.iter().any(|x| x.id == p)) {
                    return None;
                }
                let mark = self
                    .track
                    .marks
                    .iter()
                    .find(|m| m.run.as_ref() == Some(&k.id))
                    .and_then(|m| m.ended);
                Some((k.id.clone(), mark.unwrap_or(t), true))
            })
            .collect();
        for (id, ended, known) in over {
            self.track.record.end(t, &id, ended, known);
        }
    }

    /// Marks after a scan: short runs are recorded, hints nothing came of
    /// are dropped.
    fn settle_marks(&mut self, t: u64, panes: &[rr::PaneInfo]) {
        let marks = std::mem::take(&mut self.track.marks);
        let mut keep = Vec::new();
        for mut m in marks {
            if !panes.iter().any(|p| p.id == m.pane) {
                m.ended.get_or_insert(t);
                m.early = false;
            }
            if m.run.is_none() {
                match m.ended {
                    Some(e) if !m.refused => {
                        m.run = self.begin_from_mark(t, &m);
                        if let Some(id) = &m.run {
                            self.track.record.end(t, id, e, true);
                        }
                    }
                    Some(_) => {}
                    None => m.refused |= t >= m.started + CONFIRM_MS,
                }
            }
            let over = m.ended.is_some_and(|e| {
                let closed = m
                    .run
                    .as_ref()
                    .is_none_or(|id| self.track.record.runs().get(id).is_none_or(|k| !k.open()));
                closed && !(m.early && t.saturating_sub(e) <= LATE_END_MS)
            });
            if !over {
                keep.push(m);
            }
        }
        self.track.marks = keep;
    }
}
