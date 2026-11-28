//! Events in, records out: the plugin's logic without the RPC, so the
//! flood, crash and recording tests drive it directly.
//!
//! Memory is bounded whatever the event rate: each event is written as it
//! arrives (no queue of our own; the host's per-plugin queue drops and
//! reports `lost` when this plugin falls behind), the pane table holds at
//! most [`MAX_PANES`] entries, at most [`MAX_RECORDINGS`] recordings run at
//! once and each holds at most 4 KiB for line buffering.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::cast::CastWriter;
use crate::clock::{self, Clock};
use crate::describe::GapReason;
use crate::keys::KeyState;
use crate::log::AuditLog;
use crate::record::{self, Body, body, body2, clip};
use crate::redact::{Redactor, Rejected};
use crate::settings::Settings;
use crate::store::Store;
use crate::wit::{Event, PaneInfo, kinds};

/// Panes remembered (profile, size, directory).
pub const MAX_PANES: usize = 4096;
/// Recordings running at once.
pub const MAX_RECORDINGS: usize = 16;
/// Longest command line kept (the host clips at 4 KiB already).
pub const MAX_COMMAND: usize = 4096;
/// Commands whose `begin` was seen and whose `end` was not, at most; the
/// oldest is forgotten first (its end is then written without a start).
pub const MAX_RUNNING: usize = 4096;
/// Most clients kept in a record's `typed_by`.
pub const MAX_TYPED_BY: usize = 8;

/// A command between its `begin` and `end` capture events.
#[derive(Clone, Debug)]
struct Running {
    begin: body2::Begin,
    /// The strongest elevated mark told: (strength, how, by).
    elevated: Option<(u8, String, Option<String>)>,
}

/// How strong an elevated mark is (`requested` < `user:<name>` < `root` <
/// `root-shell`); 0 for a value this version does not know (not kept).
pub fn elevation_rank(how: &str) -> u8 {
    match how {
        "requested" => 1,
        "root" => 3,
        "root-shell" => 4,
        h if h.starts_with("user:") && h.len() > 5 => 2,
        _ => 0,
    }
}

/// The pane a capture event is about.
pub fn capture_pane(e: &crabitty_plugin_rpc::capture::CaptureEvent) -> u64 {
    use crabitty_plugin_rpc::capture::CaptureEvent as C;
    match e {
        C::Begin(b) => b.pane,
        C::Data(x) => x.pane,
        C::Cut(x) => x.pane,
        C::Fullscreen(x) => x.pane,
        C::Resize(x) => x.pane,
        C::End(x) => x.pane,
        C::Elevated(x) => x.pane,
        C::Slice(x) => x.pane,
        C::SliceEnd(x) => x.pane,
        C::Lost(x) => x.pane,
    }
}

/// Host text kept in a record: control characters removed, cut.
fn text(s: &str, max: usize) -> Option<String> {
    let c: String = s.chars().filter(|c| !c.is_control()).collect();
    let c = clip(c.trim(), max);
    (!c.is_empty()).then_some(c)
}

#[derive(Clone, Debug, Default)]
struct PaneMeta {
    tab: u64,
    window: u64,
    profile: Option<String>,
    rows: u16,
    cols: u16,
}

/// Counters for the status segment and the tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Events handled.
    pub events: u64,
    /// Command records written.
    pub commands: u64,
    /// Events the host reported lost.
    pub lost: u64,
    /// Gap records written.
    pub gaps: u64,
    /// Records that could not be written.
    pub failed: u64,
    /// Recorded output ignored (pane not switched on).
    pub ignored_output: u64,
}

/// What a batch asks of the service.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The settings changed: read them again.
    pub settings_changed: bool,
    /// The status segment should be redrawn.
    pub status_changed: bool,
}

/// The recorder.
pub struct Recorder {
    /// The log.
    pub log: AuditLog,
    recs: Box<dyn Store>,
    clock: Box<dyn Clock>,
    redactor: Redactor,
    rejected: Vec<Rejected>,
    settings: Settings,
    panes: BTreeMap<u64, PaneMeta>,
    recordings: BTreeMap<u64, CastWriter>,
    on: BTreeSet<u64>,
    unwritten: u64,
    signing: Option<String>,
    /// Sequence number of this session's `session start` record.
    started: Option<u64>,
    /// Who writes this run (version 2 records).
    who: body2::Identity,
    /// Commands per pane in this run (bounded like the pane table).
    cmds: BTreeMap<u64, u64>,
    /// Commands started and not ended (capture events), by capture id.
    running: BTreeMap<u64, Running>,
    /// Counters.
    pub stats: Stats,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("log", &self.log)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// The host part of an OSC 7 `file://host/path` directory.
pub fn host_of(cwd: &str) -> Option<String> {
    let rest = cwd.strip_prefix("file://")?;
    let host = rest.split('/').next().unwrap_or("");
    (!host.is_empty()).then(|| clip(host, 256))
}

/// The `session` identity fields of a run.
pub fn identity(
    run: &crate::runinfo::RunInfo,
    instance: &crate::folder::Instance,
) -> body2::Identity {
    body2::Identity {
        run: run.run.clone(),
        host_kind: run.host_kind.as_str().to_owned(),
        machine: run.machine.clone(),
        user: run.user.clone(),
        uid: run.uid,
        pid: run.pid,
        exe: run.exe.clone(),
        dev_build: run.dev_build,
        instance: instance.as_str().to_owned(),
        holder: instance.holder().map(str::to_owned),
    }
}

impl Recorder {
    /// A recorder writing `log` and recordings into `recs`.
    pub fn new(log: AuditLog, recs: Box<dyn Store>, clock: Box<dyn Clock>, s: Settings) -> Self {
        let (redactor, rejected) = Redactor::with_user(&s.redact_patterns);
        let mut r = Self {
            log,
            recs,
            clock,
            redactor,
            rejected,
            settings: s,
            panes: BTreeMap::new(),
            recordings: BTreeMap::new(),
            on: BTreeSet::new(),
            unwritten: 0,
            signing: None,
            started: None,
            who: identity(&crate::runinfo::local(), &crate::folder::Instance::Primary),
            cmds: BTreeMap::new(),
            running: BTreeMap::new(),
            stats: Stats::default(),
        };
        let days = r.settings.retention_days;
        r.log.set_retention_days(days);
        r
    }

    /// The effective settings.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Who writes this run (before [`Recorder::start`]).
    pub fn set_identity(&mut self, who: body2::Identity) {
        self.who = who;
    }

    /// Who writes this run.
    pub fn identity(&self) -> &body2::Identity {
        &self.who
    }

    fn v2(&self) -> bool {
        self.log.version() == record::V2
    }

    fn session_body(&self, event: &str, api: &str) -> Body {
        let ct = self.settings.command_text;
        if self.v2() {
            body2::session(event, api, crate::VERSION, ct, &self.who)
        } else {
            body::session(event, api, crate::VERSION, ct)
        }
    }

    fn pane_body(
        &self,
        event: &str,
        pane: u64,
        tab: Option<u64>,
        window: Option<u64>,
        profile: Option<&str>,
    ) -> Body {
        if self.v2() {
            body2::pane(event, &self.who.run, pane, tab, window, profile)
        } else {
            body::pane(event, pane, tab, window, profile)
        }
    }

    /// The key came back: signing resumes (a `key` record and a signed
    /// checkpoint) and the log is no longer reported unsigned.
    pub fn resume_signing(&mut self, signer: crate::chain::Signer) -> io::Result<()> {
        self.log.resume_signing(signer)?;
        self.signing = None;
        Ok(())
    }

    /// User patterns that were refused.
    pub fn rejected(&self) -> &[Rejected] {
        &self.rejected
    }

    /// Sequence number of this session's `session start` record.
    pub fn started_seq(&self) -> Option<u64> {
        self.started
    }

    /// Why the log is unsigned, if it is.
    pub fn unsigned_reason(&self) -> Option<&str> {
        self.signing.as_deref()
    }

    /// Panes being recorded.
    pub fn recording(&self) -> Vec<u64> {
        self.recordings.keys().copied().collect()
    }

    /// Panes switched on for recording (by the action, a profile or the
    /// host), whether or not output arrived yet.
    pub fn switched_on(&self) -> Vec<u64> {
        self.on.iter().copied().collect()
    }

    /// Panes remembered (bounded).
    pub fn pane_count(&self) -> usize {
        self.panes.len()
    }

    /// Bytes held by recordings for line buffering.
    pub fn held_bytes(&self) -> usize {
        self.recordings.values().map(CastWriter::held).sum()
    }

    /// Writes a record; a failure is counted and reported as a
    /// `write-failed` gap once writing works again.
    pub fn put(&mut self, b: &Body) {
        if self.unwritten > 0 {
            let n = self.unwritten;
            if self
                .log
                .gap(
                    GapReason::WriteFailed,
                    Some(n),
                    vec![],
                    "records could not be written",
                )
                .is_ok()
            {
                self.unwritten = 0;
                self.stats.gaps += 1;
            } else {
                self.unwritten += 1;
                self.stats.failed += 1;
                return;
            }
        }
        match self.log.append(b) {
            Ok(_) => {
                if b.kind == "gap" {
                    self.stats.gaps += 1;
                }
            }
            Err(_) => {
                self.unwritten += 1;
                self.stats.failed += 1;
            }
        }
    }

    fn settings_body(&self) -> Body {
        let s = &self.settings;
        body::settings(
            s.command_text,
            s.retention_days,
            (s.redact_patterns.len() - self.rejected.len().min(s.redact_patterns.len())) as u64,
            s.recording_profiles.len() as u64,
            s.recording_max_mb,
            self.rejected.len() as u64,
        )
    }

    /// The session starts: recovery gaps, `session start`, the settings,
    /// and a gap when there is no signing key.
    pub fn start(&mut self, api: &str, recovery: &crate::log::Recovery, key: &KeyState) {
        if self.log.record_recovery(recovery).is_err() {
            self.unwritten += 1;
        }
        self.started = Some(self.log.next_seq());
        let sb = self.session_body("start", api);
        self.put(&sb);
        let sb = self.settings_body();
        self.put(&sb);
        match key {
            KeyState::Unavailable(why) => {
                self.signing = Some(why.clone());
                self.put(&body::gap(
                    GapReason::SigningUnavailable.as_str(),
                    None,
                    vec![],
                    why,
                ));
            }
            KeyState::Created(_, Some(why)) => {
                self.put(&body::gap(
                    GapReason::SigningUnavailable.as_str(),
                    None,
                    vec![],
                    why,
                ));
            }
            _ => {}
        }
        let _ = self.log.apply_retention();
        let _ = self.log.checkpoint("periodic");
    }

    /// New settings: a `settings` record when anything recorded changed.
    pub fn apply_settings(&mut self, s: Settings) {
        if s == self.settings {
            return;
        }
        let (redactor, rejected) = Redactor::with_user(&s.redact_patterns);
        self.redactor = redactor;
        self.rejected = rejected;
        self.settings = s;
        let days = self.settings.retention_days;
        self.log.set_retention_days(days);
        let sb = self.settings_body();
        self.put(&sb);
        let _ = self.log.apply_retention();
    }

    fn remember(&mut self, p: &PaneInfo) {
        if !self.panes.contains_key(&p.id) && self.panes.len() >= MAX_PANES {
            // Forget the oldest (lowest id: ids are never reused).
            let first = self.panes.keys().next().copied();
            if let Some(k) = first {
                self.panes.remove(&k);
            }
        }
        self.panes.insert(
            p.id,
            PaneMeta {
                tab: p.tab,
                window: p.window,
                profile: p.profile.as_ref().map(|x| clip(x, 256)),
                rows: p.rows,
                cols: p.cols,
            },
        );
    }

    fn command(&mut self, c: &crate::wit::Command) {
        let meta = self.panes.get(&c.pane).cloned().unwrap_or_default();
        let mut rules = Vec::new();
        let command = if self.settings.command_text {
            c.command_line.as_ref().map(|t| {
                let r = self.redactor.redact(&clip(t, MAX_COMMAND));
                rules.extend(r.rules);
                r.text
            })
        } else {
            None
        };
        let cwd = c.cwd.as_ref().map(|d| {
            let r = self.redactor.redact(&clip(d, 4096));
            for x in r.rules {
                if !rules.contains(&x) {
                    rules.push(x);
                }
            }
            r.text
        });
        let host = c.cwd.as_deref().and_then(host_of);
        if self.v2() {
            if !self.cmds.contains_key(&c.pane) && self.cmds.len() >= MAX_PANES {
                self.cmds.pop_first();
            }
            let n = self.cmds.entry(c.pane).or_insert(0);
            *n += 1;
            let begin = body2::Begin {
                run: self.who.run.clone(),
                pane: c.pane,
                tab: c.tab,
                window: c.window,
                cmd: *n,
                command,
                redacted: rules,
                cwd,
                host,
                profile: meta.profile,
                started: c
                    .started
                    .unwrap_or_else(|| c.finished.saturating_sub(c.duration_ms.unwrap_or(0))),
                ..body2::Begin::default()
            };
            let end = body2::End {
                state: "finished".to_owned(),
                exit: c.exit_code.map(i64::from),
                finished: c.finished,
                duration_ms: c.duration_ms,
                ..body2::End::default()
            };
            let b = body2::command(&begin, &end, &body2::OutRef::off());
            self.put(&b);
        } else {
            let rec = body::Command {
                pane: c.pane,
                tab: c.tab,
                window: c.window,
                command,
                redacted: rules,
                cwd,
                host,
                profile: meta.profile,
                exit: c.exit_code.map(i64::from),
                started: c.started,
                finished: c.finished,
                duration_ms: c.duration_ms,
            };
            self.put(&body::command(&rec));
        }
        self.stats.commands += 1;
    }

    /// The command line and folder of a capture `begin` after redaction,
    /// with the rules that fired.
    fn redacted(
        &self,
        command: Option<&str>,
        cwd: Option<&str>,
    ) -> (Option<String>, Option<String>, Vec<String>) {
        let mut rules = Vec::new();
        let command = if self.settings.command_text {
            command.map(|t| {
                let r = self.redactor.redact(&clip(t, MAX_COMMAND));
                rules.extend(r.rules);
                r.text
            })
        } else {
            None
        };
        let cwd = cwd.map(|d| {
            let r = self.redactor.redact(&clip(d, 4096));
            for x in r.rules {
                if !rules.contains(&x) {
                    rules.push(x);
                }
            }
            r.text
        });
        (command, cwd, rules)
    }

    /// Writes the `command` record of a capture `end` (or of a command
    /// whose end cannot be seen any more).
    fn write_end(&mut self, run: Running, end: body2::End) {
        let mut end = end;
        if end.duration_ms.is_none() && run.begin.started > 0 {
            end.duration_ms = Some(end.finished.saturating_sub(run.begin.started));
        }
        if let Some((_, how, by)) = run.elevated {
            end.elevated = Some(how);
            end.elevated_by = by;
        }
        if self.v2() {
            let b = body2::command(&run.begin, &end, &body2::OutRef::off());
            self.put(&b);
        } else {
            // A version 1 log: its own command record.
            let b = run.begin;
            let started = (b.started > 0).then_some(b.started);
            let rec = body::Command {
                pane: b.pane,
                tab: b.tab,
                window: b.window,
                command: b.command,
                redacted: b.redacted,
                cwd: b.cwd,
                host: b.host,
                profile: b.profile,
                exit: end.exit,
                started,
                finished: end.finished,
                duration_ms: end.duration_ms,
            };
            self.put(&body::command(&rec));
        }
        self.stats.commands += 1;
    }

    /// Ends the running commands `which` selects as `state` at `now`.
    fn end_running(&mut self, which: impl Fn(&Running) -> bool, state: &str, now: u64) {
        let ids: Vec<u64> = self
            .running
            .iter()
            .filter(|(_, r)| which(r))
            .map(|(k, _)| *k)
            .collect();
        for id in ids {
            if let Some(r) = self.running.remove(&id) {
                let end = body2::End {
                    state: state.to_owned(),
                    finished: now,
                    ..body2::End::default()
                };
                self.write_end(r, end);
            }
        }
    }

    /// Handles a batch of capture events (API 1.3): `begin` writes a
    /// `begin` record, `elevated` keeps the strongest mark, `end` writes
    /// the `command` record with every field of format 2. Output events
    /// are not stored by this version.
    pub fn on_capture(&mut self, batch: &[crabitty_plugin_rpc::capture::CaptureEvent]) -> Outcome {
        use crabitty_plugin_rpc::capture::{CaptureEvent as C, EndState};
        for e in batch {
            self.stats.events += 1;
            match e {
                C::Begin(b) => {
                    let (command, cwd, redacted) =
                        self.redacted(b.command.as_deref(), b.cwd.as_deref());
                    let meta = self.panes.get(&b.pane).cloned().unwrap_or_default();
                    let begin = body2::Begin {
                        run: if crate::runinfo::is_run_id(&b.run) {
                            b.run.clone()
                        } else {
                            self.who.run.clone()
                        },
                        pane: b.pane,
                        tab: b.tab,
                        window: b.window,
                        cmd: b.cmd,
                        session: b.session,
                        session_name: b.session_name.as_deref().and_then(|x| text(x, 256)),
                        window_title: b.window_title.as_deref().and_then(|x| text(x, 256)),
                        tab_title: b.tab_title.as_deref().and_then(|x| text(x, 256)),
                        command,
                        redacted,
                        cwd,
                        host: b.host.as_deref().and_then(|x| text(x, 256)),
                        profile: b
                            .profile
                            .as_deref()
                            .and_then(|x| text(x, 256))
                            .or(meta.profile),
                        user: b.user.as_deref().and_then(|x| text(x, 64)),
                        started: b.started,
                    };
                    if self.v2() {
                        self.put(&body2::begin(&begin));
                    }
                    if self.running.len() >= MAX_RUNNING
                        && let Some((_, old)) = self.running.pop_first()
                    {
                        // Forgotten: written now, its end unknown.
                        let now = self.clock.now_ms();
                        let end = body2::End {
                            state: "interrupted".to_owned(),
                            finished: now,
                            ..body2::End::default()
                        };
                        self.write_end(old, end);
                    }
                    self.running.insert(
                        b.capture,
                        Running {
                            begin,
                            elevated: None,
                        },
                    );
                }
                C::Elevated(x) => {
                    let rank = elevation_rank(&x.how);
                    if let Some(r) = self.running.get_mut(&x.capture)
                        && rank > r.elevated.as_ref().map_or(0, |e| e.0)
                        && let Some(how) = text(&x.how, 128)
                    {
                        let by = x.by.as_deref().and_then(|b| text(b, 64));
                        r.elevated = Some((rank, how, by));
                    }
                }
                C::End(x) => {
                    let run = self.running.remove(&x.capture).unwrap_or_else(|| {
                        // Started before this instance listened.
                        let meta = self.panes.get(&x.pane).cloned().unwrap_or_default();
                        Running {
                            begin: body2::Begin {
                                run: self.who.run.clone(),
                                pane: x.pane,
                                tab: meta.tab,
                                window: meta.window,
                                profile: meta.profile,
                                ..body2::Begin::default()
                            },
                            elevated: None,
                        }
                    });
                    let end = body2::End {
                        state: match x.state {
                            EndState::Finished => "finished",
                            EndState::Superseded => "superseded",
                            EndState::PaneExited => "pane-exited",
                        }
                        .to_owned(),
                        exit: x.exit.map(i64::from),
                        finished: x.finished,
                        duration_ms: None,
                        elevated: None,
                        elevated_by: None,
                        typed_by: x
                            .typed_by
                            .iter()
                            .filter_map(|t| text(t, 64))
                            .take(MAX_TYPED_BY)
                            .collect(),
                    };
                    self.write_end(run, end);
                }
                // Output is stored by a later version.
                C::Data(_)
                | C::Cut(_)
                | C::Fullscreen(_)
                | C::Resize(_)
                | C::Slice(_)
                | C::SliceEnd(_)
                | C::Lost(_) => {}
            }
        }
        if self.log.end_batch().is_err() {
            self.stats.failed += 1;
        }
        Outcome::default()
    }

    fn recording_name(&self, pane: u64) -> String {
        let ms = self.clock.now_ms();
        let s = (ms % clock::DAY_MS) / 1000;
        let base = format!(
            "pane-{pane}-{}T{:02}{:02}{:02}Z",
            clock::yyyymmdd(clock::day_of(ms)),
            s / 3600,
            (s / 60) % 60,
            s % 60
        );
        let existing = self.recs.list().unwrap_or_default();
        let mut name = format!("{base}.cast");
        let mut n = 1;
        while existing.contains(&name) {
            n += 1;
            name = format!("{base}-{n}.cast");
        }
        name
    }

    fn start_recording(&mut self, pane: u64, rows: u16, cols: u16) {
        if self.recordings.contains_key(&pane) {
            return;
        }
        if self.recordings.len() >= MAX_RECORDINGS {
            self.put(&body::gap(
                GapReason::RecordingTruncated.as_str(),
                None,
                vec!["recording".into()],
                &format!("pane {pane} not recorded: {MAX_RECORDINGS} recordings already run"),
            ));
            return;
        }
        let name = self.recording_name(pane);
        let max = self.settings.recording_max_mb << 20;
        let ts = self.clock.now_ms() / 1000;
        match CastWriter::start(self.recs.as_mut(), &name, cols, rows, ts, max) {
            Ok(w) => {
                self.put(&body::recording("start", pane, &name, 0));
                self.recordings.insert(pane, w);
            }
            Err(e) => {
                self.put(&body::gap(
                    GapReason::RecordingTruncated.as_str(),
                    None,
                    vec!["recording".into()],
                    &format!("pane {pane}: could not start a recording: {e}"),
                ));
            }
        }
    }

    fn stop_recording(&mut self, pane: u64) {
        if let Some(mut w) = self.recordings.remove(&pane) {
            let _ = w.finish(self.recs.as_mut(), &self.redactor);
            self.put(&body::recording("stop", pane, &w.name, w.bytes));
        }
    }

    fn recorded(&mut self, pane: u64, offset: u64, data: &[u8]) {
        if !self.on.contains(&pane) {
            self.stats.ignored_output += data.len() as u64;
            return;
        }
        if !self.recordings.contains_key(&pane) {
            let m = self.panes.get(&pane).cloned().unwrap_or_default();
            let (rows, cols) = if m.rows == 0 {
                (24, 80)
            } else {
                (m.rows, m.cols)
            };
            self.start_recording(pane, rows, cols);
        }
        let Some(w) = self.recordings.get_mut(&pane) else {
            return;
        };
        let was = w.truncated;
        let r = w.output(self.recs.as_mut(), &self.redactor, offset, data);
        let now = w.truncated;
        let name = w.name.clone();
        let bytes = w.bytes;
        if r.is_err() {
            self.stop_recording(pane);
            self.on.remove(&pane);
            self.put(&body::gap(
                GapReason::RecordingTruncated.as_str(),
                None,
                vec!["recording".into()],
                &format!("{name}: write failed"),
            ));
        } else if now && !was {
            self.put(&body::recording("truncated", pane, &name, bytes));
            self.put(&body::gap(
                GapReason::RecordingTruncated.as_str(),
                None,
                vec!["recording".into()],
                &format!("{name} reached its size limit"),
            ));
        }
    }

    /// The user switched recording of `pane` on or off (the action);
    /// returns the new state.
    pub fn toggle_recording(&mut self, pane: u64) -> bool {
        if self.on.remove(&pane) {
            self.stop_recording(pane);
            false
        } else {
            self.on.insert(pane);
            true
        }
    }

    /// A recorded pane changed size (API 1.1 `recording-resized`): an
    /// asciicast `r` event at the recording's own millisecond offset.
    pub fn resized(&mut self, pane: u64, offset_ms: u64, rows: u16, cols: u16) {
        if let Some(m) = self.panes.get_mut(&pane) {
            m.rows = rows;
            m.cols = cols;
        }
        if let Some(w) = self.recordings.get_mut(&pane) {
            let _ = w.resize(self.recs.as_mut(), &self.redactor, offset_ms, cols, rows);
        }
    }

    /// Events the host dropped, with the reason (API 1.1
    /// `detailed-loss`): a `gap` record naming the kinds and the reason.
    pub fn lost_detail(&mut self, kinds: Vec<String>, count: u64, reason: GapReason) -> Outcome {
        self.stats.lost += count;
        let detail = match reason {
            GapReason::QueueFull => "the host dropped events: this plugin did not keep up",
            GapReason::PluginInactive => {
                "events happened while this plugin was disabled, unloaded or restarting"
            }
            _ => "the host could not produce these events (a recording failed or a limit)",
        };
        self.put(&body::gap(reason.as_str(), Some(count), kinds, detail));
        if self.log.end_batch().is_err() {
            self.stats.failed += 1;
        }
        Outcome {
            status_changed: true,
            ..Outcome::default()
        }
    }

    /// Handles a batch of events.
    pub fn on_events(&mut self, batch: &[Event]) -> Outcome {
        let mut out = Outcome::default();
        for e in batch {
            self.stats.events += 1;
            match e {
                Event::PaneOpened(p) => {
                    self.remember(p);
                    let profile = p.profile.as_deref().map(|x| clip(x, 256));
                    let b = self.pane_body(
                        "opened",
                        p.id,
                        Some(p.tab),
                        Some(p.window),
                        profile.as_deref(),
                    );
                    self.put(&b);
                    if profile
                        .as_ref()
                        .is_some_and(|x| self.settings.recording_profiles.contains(x))
                    {
                        self.on.insert(p.id);
                        out.status_changed = true;
                    }
                }
                Event::PaneClosed(id) => {
                    // A command still running ends with its pane.
                    let now = self.clock.now_ms();
                    self.end_running(|r| r.begin.pane == *id, "pane-exited", now);
                    if self.recordings.contains_key(id) {
                        self.stop_recording(*id);
                        out.status_changed = true;
                    }
                    self.on.remove(id);
                    let m = self.panes.remove(id);
                    self.cmds.remove(id);
                    let b = self.pane_body(
                        "closed",
                        *id,
                        m.as_ref().map(|m| m.tab),
                        m.as_ref().map(|m| m.window),
                        m.as_ref().and_then(|m| m.profile.as_deref()),
                    );
                    self.put(&b);
                }
                Event::CommandFinished(c) => self.command(c),
                Event::Lost(k, n) => {
                    self.stats.lost += n;
                    self.put(&body::gap(
                        GapReason::EventsLost.as_str(),
                        Some(*n),
                        kinds::names(*k),
                        "the host dropped events (queue full, this plugin too slow, or recorded while it was disabled)",
                    ));
                    out.status_changed = true;
                }
                Event::Recorded(p, o, d) => self.recorded(*p, *o, d),
                Event::RecordingChanged(p, rows, cols, on) => {
                    if let Some(m) = self.panes.get_mut(p) {
                        m.rows = *rows;
                        m.cols = *cols;
                    }
                    if *on {
                        self.on.insert(*p);
                        if let Some(w) = self.recordings.get_mut(p) {
                            let ms = 0;
                            let _ = w.resize(self.recs.as_mut(), &self.redactor, ms, *cols, *rows);
                        } else {
                            self.start_recording(*p, *rows, *cols);
                        }
                    } else {
                        self.on.remove(p);
                        self.stop_recording(*p);
                    }
                    out.status_changed = true;
                }
                Event::SettingsChanged => out.settings_changed = true,
                Event::PaneFocused(_)
                | Event::TitleChanged(..)
                | Event::CwdChanged(..)
                | Event::Output(..)
                | Event::Bell(_)
                | Event::AppearanceChanged(_) => {}
            }
        }
        if self.log.end_batch().is_err() {
            self.stats.failed += 1;
        }
        out
    }

    /// A timer tick.
    pub fn tick(&mut self) -> io::Result<()> {
        self.log.tick()
    }

    /// The session ends: recordings are closed, `session end`, and a
    /// shutdown checkpoint. `switched_off` (the host deactivated the
    /// plugin) adds the `plugin-disabled` gap between them; an app quit
    /// (the host ends the service without deactivating it) does not.
    pub fn end(&mut self, api: &str, switched_off: bool) -> io::Result<()> {
        // Commands still running are written as interrupted: their end
        // will not be seen by this instance.
        let now = self.clock.now_ms();
        self.end_running(|_| true, "interrupted", now);
        let panes: Vec<u64> = self.recordings.keys().copied().collect();
        for p in panes {
            self.stop_recording(p);
        }
        let sb = self.session_body("end", api);
        self.put(&sb);
        if switched_off {
            self.put(&body::gap(
                GapReason::PluginDisabled.as_str(),
                None,
                vec![],
                "the audit log stopped; commands until it starts again are counted by the terminal and reported then",
            ));
        }
        self.log.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host_of("file://web1/home/u"), Some("web1".into()));
        assert_eq!(host_of("file:///home/u"), None);
        assert_eq!(host_of("/home/u"), None);
    }
}
