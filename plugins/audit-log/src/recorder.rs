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
use crate::frames::{self, OutEvent};
use crate::keys::KeyState;
use crate::log::AuditLog;
use crate::okey::OutputKey;
use crate::outstore::{self, OutStore};
use crate::record::{self, Body, body, body2, clip};
use crate::redact::{Redactor, Rejected};
use crate::redact_stream::StreamRedactor;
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

/// Slices (panes without shell integration) open at once, at most.
pub const MAX_SLICES: usize = 1024;

/// Panes opened with ssh whose facts are kept at once, at most (as many
/// as the pane table).
pub const MAX_VIAS: usize = MAX_PANES;

/// A command between its `begin` and `end` capture events.
#[derive(Debug)]
struct Running {
    begin: body2::Begin,
    /// The strongest elevated mark told: (strength, how, by).
    elevated: Option<(u8, String, Option<String>)>,
    /// Its output so far, while output is stored.
    cap: Option<Capture>,
    /// A command of its pane that begins while it runs is an entry under
    /// it ([`Recorder::nested_after_begin`]); false once the host reported
    /// command events lost, since its end may have been one of them.
    may_hold: bool,
}

/// One command's or slice's output while it runs: redacted as it arrives,
/// kept in the spool file between event batches (FORMAT.md 9.4).
#[derive(Debug)]
struct Capture {
    sr: StreamRedactor,
    /// The spool file's name.
    spool: String,
    /// Chunks in the spool file so far (the first is `meta`).
    chunks: u32,
    /// What the command was (the spool's first chunk).
    meta: Vec<u8>,
    /// Encoded events not yet in the spool.
    pending: Vec<u8>,
    /// Redacted bytes kept so far, and dropped over the cap.
    kept: u64,
    dropped: u64,
    /// The host's cuts, losses and full-screen time.
    cut: u64,
    lost: u64,
    fullscreen_ms: u64,
    /// A `data`, `cut` or `fullscreen` event was kept.
    any: bool,
    /// The last `data` event's time.
    ms: u32,
    /// A crash spool nothing could be read from (sealed with a key not
    /// held, or damaged): its output is lost.
    unreadable: bool,
}

impl Capture {
    fn new(spool: String, meta: Vec<u8>) -> Self {
        Self {
            sr: StreamRedactor::new(),
            spool,
            chunks: 0,
            meta,
            pending: Vec::new(),
            kept: 0,
            dropped: 0,
            cut: 0,
            lost: 0,
            fullscreen_ms: 0,
            any: false,
            ms: 0,
            unreadable: false,
        }
    }

    /// Redacted output in: kept up to `limit` bytes in all.
    fn put(&mut self, out: &[u8], limit: u64) {
        if out.is_empty() {
            return;
        }
        let room = limit.saturating_sub(self.kept);
        let take = (out.len() as u64).min(room) as usize;
        if take > 0 {
            frames::encode_data(self.ms, &out[..take], &mut self.pending);
            self.kept += take as u64;
            self.any = true;
        }
        self.dropped += (out.len() - take) as u64;
    }

    fn data(&mut self, r: &Redactor, ms: u32, bytes: &[u8], limit: u64) {
        self.ms = ms;
        let mut out = Vec::new();
        self.sr.push(r, bytes, &mut out);
        self.put(&out, limit);
    }

    /// What is held is written (before an event that is not output).
    fn settle(&mut self, r: &Redactor, limit: u64) {
        let mut out = Vec::new();
        self.sr.finish(r, &mut out);
        self.put(&out, limit);
    }

    fn event(&mut self, r: &Redactor, e: &OutEvent, limit: u64) {
        // A resize does not end the line held: a secret printed across it
        // is still matched whole (the line is stored after the resize).
        if !matches!(e, OutEvent::Resize { .. }) {
            self.settle(r, limit);
        }
        match e {
            OutEvent::Cut { skipped, .. } => {
                self.cut = self.cut.saturating_add(*skipped);
                self.any = true;
            }
            OutEvent::Fullscreen { ms, .. } => {
                self.fullscreen_ms = self.fullscreen_ms.saturating_add(*ms);
                self.any = true;
            }
            OutEvent::Lost { bytes } => self.lost = self.lost.saturating_add(*bytes),
            _ => {}
        }
        frames::encode_event(e, &mut self.pending);
    }
}

/// A slice of a pane without shell integration.
#[derive(Debug)]
struct Slice {
    run: String,
    pane: u64,
    from: u64,
    cap: Capture,
}

/// The output side, when the service attached a store (API 1.3).
struct Output {
    store: OutStore,
    /// The output key, when one can be used.
    key: Option<OutputKey>,
    /// Why frames are written unencrypted although encryption is on.
    plain_why: Option<String>,
    /// The host captures for this plugin (`set-capture` answered).
    active: bool,
    /// Writing output failed; cleared by the next frame written.
    failed: bool,
    slices: BTreeMap<u64, Slice>,
}

/// The output side's state, for the status item.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputStatus {
    /// Output is stored (the host captures, and the settings say so).
    pub stored: bool,
    /// Writing output failed lately.
    pub failed: bool,
    /// Frames are written unencrypted although encryption is on: why.
    pub plain_why: Option<String>,
    /// Bytes used by stored output.
    pub used: u64,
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

/// The capture a byte event is for: a running command's, else a slice's.
fn cap_of<'a>(
    running: &'a mut BTreeMap<u64, Running>,
    output: &'a mut Option<Output>,
    id: u64,
) -> Option<&'a mut Capture> {
    if let Some(r) = running.get_mut(&id) {
        return r.cap.as_mut();
    }
    output.as_mut()?.slices.get_mut(&id).map(|s| &mut s.cap)
}

/// The spool's first chunk for a command: its `begin` fields (already
/// redacted), as JSON.
fn command_meta(b: &body2::Begin) -> Vec<u8> {
    serde_json::json!({
        "k": "command",
        "run": b.run,
        "pane": b.pane,
        "tab": b.tab,
        "window": b.window,
        "cmd": b.cmd,
        "session": b.session,
        "session_name": b.session_name,
        "window_title": b.window_title,
        "tab_title": b.tab_title,
        "command": b.command,
        "redacted": b.redacted,
        "cwd": b.cwd,
        "host": b.host,
        "profile": b.profile,
        "user": b.user,
        "started": b.started,
    })
    .to_string()
    .into_bytes()
}

/// The spool's first chunk for a slice.
fn slice_meta(run: &str, pane: u64, from: u64) -> Vec<u8> {
    serde_json::json!({"k": "slice", "run": run, "pane": pane, "from": from})
        .to_string()
        .into_bytes()
}

/// What a spool's first chunk says.
enum Meta {
    Command(Box<body2::Begin>),
    Slice { run: String, pane: u64, from: u64 },
}

/// Reads a spool's first chunk back: untrusted (a file on disk), so every
/// field is checked and cleaned as host text is.
fn parse_meta(b: &[u8]) -> Option<Meta> {
    let j: serde_json::Value = serde_json::from_slice(b).ok()?;
    let u = |k: &str| j.get(k).and_then(serde_json::Value::as_u64);
    let s = |k: &str, max: usize| {
        j.get(k)
            .and_then(serde_json::Value::as_str)
            .and_then(|x| text(x, max))
    };
    let run = j
        .get("run")
        .and_then(serde_json::Value::as_str)
        .filter(|r| crate::runinfo::is_run_id(r))?
        .to_owned();
    match j.get("k")?.as_str()? {
        "slice" => Some(Meta::Slice {
            run,
            pane: u("pane")?,
            from: u("from").unwrap_or(0),
        }),
        "command" => Some(Meta::Command(Box::new(body2::Begin {
            run,
            pane: u("pane")?,
            tab: u("tab").unwrap_or(0),
            window: u("window").unwrap_or(0),
            cmd: u("cmd").unwrap_or(0),
            session: u("session"),
            session_name: s("session_name", 256),
            window_title: s("window_title", 256),
            tab_title: s("tab_title", 256),
            command: s("command", MAX_COMMAND),
            redacted: j
                .get("redacted")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().and_then(|x| text(x, 64)))
                        .take(64)
                        .collect()
                })
                .unwrap_or_default(),
            cwd: s("cwd", 4096),
            host: s("host", 256),
            profile: s("profile", 256),
            user: s("user", 64),
            started: u("started").unwrap_or(0),
        }))),
        _ => None,
    }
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
    /// A command's record is held ([`HOLD_MS`]): ask for a timer.
    pub held: bool,
}

/// How long a command's stored output waits at its end for the next
/// command line of its pane, whose recognised values are then hidden in
/// it too (keys typed ahead are echoed into the running command's output
/// in pieces), in milliseconds.
pub const HOLD_MS: u64 = 2_000;
/// Commands held at once (the oldest is written first).
pub const MAX_HELD: usize = 16;

/// A command whose record waits for the next command line of its pane.
struct Held {
    run: Running,
    end: body2::End,
    total: Option<u64>,
    matched: bool,
    at: u64,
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
    held: Vec<Held>,
    /// Panes whose held records were written since [`Self::take_released`].
    released: std::collections::BTreeSet<u64>,
    /// Stored output, when attached.
    output: Option<Output>,
    /// What this terminal knows about panes it opened with ssh (API 1.6
    /// `pane-via`), by run and pane: the latest facts, written beside each
    /// `begin` and each slice of the pane as a `remote` record. Bounded by
    /// [`MAX_VIAS`]; forgotten when the pane closes.
    vias: BTreeMap<(String, u64), body2::Via>,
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
            held: Vec::new(),
            released: std::collections::BTreeSet::new(),
            output: None,
            vias: BTreeMap::new(),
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
        self.append(b);
    }

    /// [`Recorder::put`], saying whether `b` itself was written.
    fn append(&mut self, b: &Body) -> bool {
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
                return false;
            }
        }
        match self.log.append(b) {
            Ok(_) => {
                if b.kind == "gap" {
                    self.stats.gaps += 1;
                }
                true
            }
            Err(_) => {
                self.unwritten += 1;
                self.stats.failed += 1;
                false
            }
        }
    }

    /// The facts of panes opened with ssh (API 1.6 `pane-via`): each
    /// entry cleaned and bounded ([`crate::wit::pane_via`]; a malformed
    /// one is dropped) and kept as its pane's latest facts. Nothing is
    /// rewritten: the pane's next `begin` and next slice carry them.
    /// Returns how many entries were kept.
    pub fn on_pane_via(&mut self, batch: &[crabitty_plugin_rpc::hosts::PaneVia]) -> usize {
        let mut kept = 0;
        for v in batch.iter().take(crabitty_plugin_rpc::hosts::MAX_VIA_BATCH) {
            let Some((run, pane, via)) = crate::wit::pane_via(v) else {
                continue;
            };
            let key = (run, pane);
            if !self.vias.contains_key(&key) && self.vias.len() >= MAX_VIAS {
                // Forget the oldest (the lowest pane of the run: pane
                // ids are never reused).
                self.vias.pop_first();
            }
            self.vias.insert(key, via);
            kept += 1;
        }
        kept
    }

    /// The facts kept for `pane` of `run`, when it was opened with ssh.
    pub fn via_of(&self, run: &str, pane: u64) -> Option<&body2::Via> {
        self.vias.get(&(run.to_owned(), pane))
    }

    /// Panes whose facts are kept (bounded by [`MAX_VIAS`]).
    pub fn via_count(&self) -> usize {
        self.vias.len()
    }

    /// The `nested` record of a command right after its `begin` (and its
    /// `remote`) was written, when it began while another command of its
    /// pane runs: the terminal ends every command of a pane before the
    /// next one of the pane's own begins, so a command that begins while
    /// one runs is an entry the terminal told apart under it (the marks of
    /// a program the running command ran: the shell of a host reached with
    /// a typed `ssh`). The plugin interface carries no parent of its own:
    /// this order is what says it.
    fn nested_after_begin(&mut self, b: &body2::Begin) {
        let parent = self
            .running
            .values()
            .filter(|r| {
                r.may_hold
                    && r.begin.run == b.run
                    && r.begin.pane == b.pane
                    && r.begin.cmd > 0
                    && r.begin.cmd != b.cmd
            })
            .map(|r| r.begin.cmd)
            .max();
        if let Some(n) = parent.and_then(|p| body2::Nested::under(b, p)) {
            self.put(&body2::nested(&n));
        }
    }

    /// The `remote` record of a command right after its `begin` was
    /// written, when its pane has facts.
    fn remote_after_begin(&mut self, b: &body2::Begin) {
        if b.cmd == 0 {
            // A `remote` record names its command by count; a host that
            // gave none cannot be labelled.
            return;
        }
        if let Some(v) = self.vias.get(&(b.run.clone(), b.pane)).cloned() {
            self.put(&body2::remote(&body2::Remote::after_begin(b, &v, None)));
        }
    }

    fn settings_body(&self) -> Body {
        let s = &self.settings;
        let b = body::settings(
            s.command_text,
            s.retention_days,
            (s.redact_patterns.len() - self.rejected.len().min(s.redact_patterns.len())) as u64,
            s.recording_profiles.len() as u64,
            s.recording_max_mb,
            self.rejected.len() as u64,
        );
        if self.v2() {
            body2::settings(&b, &s.output_record())
        } else {
            b
        }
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
        if !self.settings.capture_wanted() {
            self.set_capture_active(false);
        }
        if !self.settings.output_unmarked
            && let Some(o) = &mut self.output
        {
            for (_, sl) in std::mem::take(&mut o.slices) {
                let _ = o.store.spool_remove(&sl.cap.spool);
            }
        }
        self.output_retention();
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
    /// whose end cannot be seen any more); its output first, when stored.
    /// `total`: the bytes the host says it wrote; `matched`: its `begin`
    /// was seen.
    fn write_end(&mut self, run: Running, end: body2::End, total: Option<u64>, matched: bool) {
        self.write_end_with(run, end, total, matched, None);
    }

    /// Writes the commands held for `pane` (all with `None`), hiding the
    /// pieces of the values recognised in `next`, the pane's next command
    /// line.
    fn release_held(&mut self, pane: Option<u64>, next: Option<&str>) {
        if self.held.is_empty() {
            return;
        }
        let mut known = crate::pieces::Known::new();
        if let Some(n) = next {
            for (v, rule) in crate::pieces::values_in(&self.redactor, &clip(n, MAX_COMMAND)) {
                known.add(&v, &rule, u64::MAX);
            }
        }
        let (go, stay): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|h| pane.is_none_or(|p| h.run.begin.pane == p));
        self.held = stay;
        for h in go {
            self.released.insert(h.run.begin.pane);
            self.write_end_with(h.run, h.end, h.total, h.matched, Some(&known));
        }
    }

    /// Writes the commands held [`HOLD_MS`] or longer.
    pub fn release_due(&mut self) {
        let now = self.clock.now_ms();
        while self
            .held
            .first()
            .is_some_and(|h| now.saturating_sub(h.at) >= HOLD_MS)
        {
            let h = self.held.remove(0);
            self.released.insert(h.run.begin.pane);
            self.write_end_with(h.run, h.end, h.total, h.matched, None);
        }
    }

    /// The panes whose held records were written since the last call (an
    /// open history tab asks them again: the command no longer runs).
    pub fn take_released(&mut self) -> std::collections::BTreeSet<u64> {
        std::mem::take(&mut self.released)
    }

    /// Writes every record held now, without waiting for a next command
    /// line (as at the end).
    pub fn write_held(&mut self) {
        self.release_held(None, None);
    }

    /// Whether a command's record is held.
    pub fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    fn write_end_with(
        &mut self,
        run: Running,
        end: body2::End,
        total: Option<u64>,
        matched: bool,
        known: Option<&crate::pieces::Known>,
    ) {
        let mut end = end;
        if end.duration_ms.is_none() && run.begin.started > 0 {
            end.duration_ms = Some(end.finished.saturating_sub(run.begin.started));
        }
        if let Some((_, how, by)) = run.elevated {
            end.elevated = Some(how);
            end.elevated_by = by;
        }
        if self.v2() {
            let exit = end.exit.and_then(|e| i32::try_from(e).ok());
            let (o, written) = self.close_output(run.cap, total, exit, matched, known);
            let b = body2::command(&run.begin, &end, &o);
            self.put_naming(&b, written);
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
                self.write_end(r, end, None, true);
            }
        }
    }

    /// Handles a batch of capture events (API 1.3): `begin` writes a
    /// `begin` record, `elevated` keeps the strongest mark, `end` writes
    /// the `command` record with every field of format 2. While output is
    /// stored, `data` is redacted as it arrives and kept with `cut`,
    /// `fullscreen`, `resize` and `lost` in the command's spool until its
    /// `end` writes the frame (and slices likewise, as `output` records).
    pub fn on_capture(&mut self, batch: &[crabitty_plugin_rpc::capture::CaptureEvent]) -> Outcome {
        use crabitty_plugin_rpc::capture::{CaptureEvent as C, EndState};
        let mut out = Outcome::default();
        self.release_due();
        let limit = self.cap_limit();
        for e in batch {
            self.stats.events += 1;
            match e {
                C::Begin(b) => {
                    // The pane's previous command first, with the pieces
                    // of what this line's rules recognise hidden.
                    self.release_held(Some(b.pane), b.command.as_deref());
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
                    if self.v2() && self.append(&body2::begin(&begin)) {
                        // What this terminal knows, right after what the
                        // host said.
                        self.remote_after_begin(&begin);
                        // The command it runs under, when it is an entry.
                        self.nested_after_begin(&begin);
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
                        self.write_end(old, end, None, true);
                    }
                    let cap = self.output_on().then(|| {
                        let mut c = Capture::new(
                            outstore::spool_name(&begin.run, begin.pane, b.capture),
                            command_meta(&begin),
                        );
                        // The width the output is written at, first: a
                        // reader replays it at that width.
                        if b.cols > 0 {
                            let e = OutEvent::Resize {
                                cols: b.cols,
                                rows: b.rows,
                            };
                            c.event(&self.redactor, &e, limit);
                        }
                        c
                    });
                    if let Some(old) = self.running.insert(
                        b.capture,
                        Running {
                            begin,
                            elevated: None,
                            cap,
                            may_hold: true,
                        },
                    ) {
                        // The same id twice (a broken host): the first ends.
                        let now = self.clock.now_ms();
                        let end = body2::End {
                            state: "interrupted".to_owned(),
                            finished: now,
                            ..body2::End::default()
                        };
                        self.write_end(old, end, None, true);
                    }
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
                    let matched = self.running.contains_key(&x.capture);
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
                            cap: None,
                            may_hold: false,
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
                    if self.v2() && run.cap.is_some() {
                        // Held for the pane's next command line.
                        if self.held.len() >= MAX_HELD {
                            let h = self.held.remove(0);
                            self.released.insert(h.run.begin.pane);
                            self.write_end_with(h.run, h.end, h.total, h.matched, None);
                        }
                        let at = self.clock.now_ms();
                        self.held.push(Held {
                            run,
                            end,
                            total: Some(x.total_bytes),
                            matched,
                            at,
                        });
                        out.held = true;
                    } else {
                        self.write_end(run, end, Some(x.total_bytes), matched);
                    }
                    out.status_changed |= self.output.as_ref().is_some_and(|o| o.failed);
                }
                C::Data(x) => {
                    let r = &self.redactor;
                    if let Some(c) = cap_of(&mut self.running, &mut self.output, x.capture) {
                        let n = x
                            .bytes
                            .len()
                            .min(crabitty_plugin_rpc::capture::MAX_DATA_BYTES);
                        c.data(r, x.ms, &x.bytes[..n], limit);
                    }
                }
                C::Cut(x) => {
                    let r = &self.redactor;
                    if let Some(c) = cap_of(&mut self.running, &mut self.output, x.capture) {
                        let n = x.sgr.len().min(crabitty_plugin_rpc::capture::MAX_SGR_BYTES);
                        let e = OutEvent::Cut {
                            skipped: x.skipped,
                            sgr: x.sgr[..n].to_vec(),
                        };
                        c.event(r, &e, limit);
                    }
                }
                C::Fullscreen(x) => {
                    let r = &self.redactor;
                    if let Some(c) = cap_of(&mut self.running, &mut self.output, x.capture) {
                        let e = OutEvent::Fullscreen {
                            ms: x.ms,
                            bytes: x.bytes,
                        };
                        c.event(r, &e, limit);
                    }
                }
                C::Resize(x) => {
                    let r = &self.redactor;
                    if let Some(c) = cap_of(&mut self.running, &mut self.output, x.capture) {
                        let e = OutEvent::Resize {
                            cols: x.cols,
                            rows: x.rows,
                        };
                        c.event(r, &e, limit);
                    }
                }
                C::Lost(x) => {
                    let r = &self.redactor;
                    let e = OutEvent::Lost { bytes: x.bytes };
                    let kept = match x.capture {
                        Some(id) => match cap_of(&mut self.running, &mut self.output, id) {
                            Some(c) => {
                                c.event(r, &e, limit);
                                true
                            }
                            None => false,
                        },
                        None => false,
                    };
                    if !kept && self.output_on() {
                        self.put(&body::gap(
                            GapReason::HostLimit.as_str(),
                            None,
                            vec!["output".into()],
                            &format!(
                                "the terminal could not keep {} bytes of output of pane {}",
                                x.bytes, x.pane
                            ),
                        ));
                    }
                }
                C::Slice(x) => self.slice_begin(x),
                C::SliceEnd(x) => self.slice_end(x.capture, Some(x.finished), Some(x.total_bytes)),
            }
        }
        self.flush_spools();
        if self.log.end_batch().is_err() {
            self.stats.failed += 1;
        }
        out
    }

    fn slice_begin(&mut self, x: &crabitty_plugin_rpc::capture::SliceBegin) {
        if !self.output_on() || !self.settings.output_unmarked {
            return;
        }
        let run = if crate::runinfo::is_run_id(&x.run) {
            x.run.clone()
        } else {
            self.who.run.clone()
        };
        let Some(o) = &mut self.output else { return };
        if o.slices.len() >= MAX_SLICES && !o.slices.contains_key(&x.capture) {
            return;
        }
        let meta = slice_meta(&run, x.pane, x.started);
        let cap = Capture::new(outstore::spool_name(&run, x.pane, x.capture), meta);
        if let Some(old) = o.slices.insert(
            x.capture,
            Slice {
                run,
                pane: x.pane,
                from: x.started,
                cap,
            },
        ) {
            let _ = o.store.spool_remove(&old.cap.spool);
        }
    }

    /// Closes slice `capture` with its `output` record.
    fn slice_end(&mut self, capture: u64, finished: Option<u64>, total: Option<u64>) {
        let Some(sl) = self.output.as_mut().and_then(|o| o.slices.remove(&capture)) else {
            return;
        };
        let to = finished.unwrap_or_else(|| self.clock.now_ms());
        let (o, written) = self.close_output(Some(sl.cap), total, None, true, None);
        let b = body2::output(&sl.run, sl.pane, sl.from, to.max(sl.from), &o);
        if self.put_naming(&b, written)
            && let Some(v) = self.vias.get(&(sl.run.clone(), sl.pane)).cloned()
        {
            // Right after the slice's `output`, with its own start: the
            // index labels the slice by it.
            let r = body2::Remote::after_slice(&sl.run, sl.pane, sl.from, &v);
            self.put(&body2::remote(&r));
        }
    }

    /// Whether output is stored now.
    fn output_on(&self) -> bool {
        self.v2()
            && self.settings.capture_wanted()
            && self.output.as_ref().is_some_and(|o| o.active)
    }

    /// Redacted bytes one command keeps at most: twice what the host keeps
    /// (head and tail) and 64 KiB, so markers never cut real output.
    fn cap_limit(&self) -> u64 {
        2 * self.settings.output_command_kb.clamp(16, 16_384) * 1024 + 64 * 1024
    }

    /// Writes what each running capture gathered in this batch to its
    /// spool file (its first chunk says what the command is). A failed
    /// write keeps it in memory (bounded by the cap) for the next try.
    fn flush_spools(&mut self) {
        let Some(o) = &mut self.output else { return };
        let caps = self
            .running
            .values_mut()
            .filter_map(|r| r.cap.as_mut())
            .chain(o.slices.values_mut().map(|s| &mut s.cap));
        for c in caps {
            if c.pending.is_empty() {
                continue;
            }
            if c.chunks == 0 {
                if o.store
                    .spool_append(&c.spool, 0, &c.meta, true, o.key.as_ref())
                    .is_err()
                {
                    continue;
                }
                c.chunks = 1;
            }
            if o.store
                .spool_append(&c.spool, c.chunks, &c.pending, false, o.key.as_ref())
                .is_ok()
            {
                c.chunks += 1;
                c.pending.clear();
            }
        }
    }

    /// Ends a capture: its frame written and synced (when it kept
    /// anything), its spool removed; the output fields of its record, and
    /// where the frame went.
    fn close_output(
        &mut self,
        cap: Option<Capture>,
        total: Option<u64>,
        exit: Option<i32>,
        matched: bool,
        known: Option<&crate::pieces::Known>,
    ) -> (body2::OutRef, Option<outstore::Written>) {
        let limit = self.cap_limit();
        let active = self.output_on();
        let Some(o) = &mut self.output else {
            return (body2::OutRef::off(), None);
        };
        let Some(mut cap) = cap else {
            if !matched && active {
                return (
                    body2::OutRef {
                        bytes: total,
                        ..body2::OutRef::state("not-matched")
                    },
                    None,
                );
            }
            return (body2::OutRef::off(), None);
        };
        cap.settle(&self.redactor, limit);
        let mut events = if cap.chunks > 0 {
            o.store
                .spool_read(&cap.spool, o.key.as_ref())
                .map(|s| s.events)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        events.extend_from_slice(&cap.pending);
        // Pieces of the values recognised in the next command line (keys
        // typed ahead, echoed into this output in pieces).
        let mut fired = cap.sr.fired_list();
        if let Some(k) = known.filter(|k| !k.is_empty())
            && let Ok(mut evs) = frames::decode_events(&events)
        {
            let more = crate::pieces::hide_in_output(k, &mut evs);
            if !more.is_empty() {
                events.clear();
                for e in &evs {
                    frames::encode_event(e, &mut events);
                }
                let mut counts: Vec<(String, u64)> = cap.sr.fired().to_vec();
                for (rule, n) in more {
                    match counts.iter_mut().find(|(r, _)| *r == rule) {
                        Some(c) => c.1 += n,
                        None => counts.push((rule, n)),
                    }
                }
                fired = counts.iter().map(|(r, n)| format!("{r}:{n}")).collect();
            }
        }
        if cap.dropped > 0 {
            frames::encode_event(
                &OutEvent::Cut {
                    skipped: cap.dropped,
                    sgr: Vec::new(),
                },
                &mut events,
            );
        }
        let _ = o.store.spool_remove(&cap.spool);
        let base = body2::OutRef {
            bytes: total,
            cut: Some(cap.cut.saturating_add(cap.dropped)),
            lost: Some(cap.lost),
            fullscreen_ms: Some(cap.fullscreen_ms),
            redacted: fired,
            ..body2::OutRef::off()
        };
        if !cap.any {
            let state = if cap.lost > 0 || total.is_some_and(|t| t > 0) || cap.unreadable {
                "lost"
            } else {
                "none"
            };
            let lost = if cap.lost > 0 {
                cap.lost
            } else {
                total.unwrap_or(0)
            };
            return (
                body2::OutRef {
                    state: state.to_owned(),
                    lost: Some(lost),
                    ..base
                },
                None,
            );
        }
        frames::encode_event(&OutEvent::End { exit }, &mut events);
        let now = self.clock.now_ms();
        match o.store.write_frame(&events, o.key.as_ref(), now) {
            Ok(w) => {
                o.failed = false;
                let new_file = w.new_file;
                let r = body2::OutRef {
                    state: "stored".to_owned(),
                    frame: Some(w.frame.clone()),
                    hash: Some(w.hash.clone()),
                    file: Some(w.file.clone()),
                    offset: Some(w.offset),
                    stored: Some(w.stored),
                    ..base
                };
                if new_file {
                    self.output_retention();
                }
                (r, Some(w))
            }
            Err(e) => {
                let told = o.failed;
                o.failed = true;
                if !told {
                    self.put(&body::gap(
                        GapReason::WriteFailed.as_str(),
                        None,
                        vec!["output".into()],
                        &format!("command output could not be written: {e}"),
                    ));
                }
                (
                    body2::OutRef {
                        state: "lost".to_owned(),
                        lost: Some(total.unwrap_or(cap.kept)),
                        ..base
                    },
                    None,
                )
            }
        }
    }

    /// Writes a record that names a frame; when the record cannot be
    /// written the frame is cut back off its file (nothing names it).
    /// Says whether the record was written.
    fn put_naming(&mut self, b: &Body, written: Option<outstore::Written>) -> bool {
        let ok = self.append(b);
        if !ok
            && let (Some(w), Some(o)) = (written, &mut self.output)
            && o.store
                .current()
                .is_some_and(|(n, len)| n.file() == w.file && len == w.offset + w.stored)
        {
            let _ = o.store.cut_back(&w.file, w.offset);
        }
        ok
    }

    /// The host answered `set-capture`: output is stored from now on, or
    /// not. Switched off, the output of running commands is dropped (their
    /// records say `off`).
    pub fn set_capture_active(&mut self, on: bool) {
        let Some(o) = &mut self.output else { return };
        o.active = on;
        if on {
            return;
        }
        for r in self.running.values_mut() {
            if let Some(c) = r.cap.take() {
                let _ = o.store.spool_remove(&c.spool);
            }
        }
        for (_, sl) in std::mem::take(&mut o.slices) {
            let _ = o.store.spool_remove(&sl.cap.spool);
        }
    }

    /// Appends a record and syncs it before returning (a record that must
    /// be on disk before what it announces happens).
    pub fn record_synced(&mut self, b: &Body) -> io::Result<()> {
        self.log.append(b)?;
        self.log.sync()
    }

    /// Whether the host captures for this plugin.
    pub fn capture_active(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.active)
    }

    /// Attaches the output store (after [`Recorder::start`]): a frame left
    /// without its record by a crash is cut off, spool files left by a
    /// crash become frames of `interrupted` records, and retention runs.
    /// Output is stored once [`Recorder::set_capture_active`] says so.
    pub fn attach_output(
        &mut self,
        store: OutStore,
        key: Option<OutputKey>,
        plain_why: Option<String>,
    ) {
        self.output = Some(Output {
            store,
            key,
            plain_why,
            active: false,
            failed: false,
            slices: BTreeMap::new(),
        });
        self.reclaim_unnamed();
        self.recover_spools();
        self.output_retention();
        if self.log.end_batch().is_err() {
            self.stats.failed += 1;
        }
    }

    /// The output key changed (it came back, or encryption was switched
    /// on or off): new frames use `key`; `plain_why` says why there is
    /// none while encryption is on.
    pub fn set_output_key(&mut self, key: Option<OutputKey>, plain_why: Option<String>) {
        if let Some(o) = &mut self.output {
            o.key = key;
            o.plain_why = plain_why;
        }
    }

    /// Whether an output key is in use.
    pub fn output_key(&self) -> Option<&OutputKey> {
        self.output.as_ref().and_then(|o| o.key.as_ref())
    }

    /// The output store, when attached.
    pub fn output_store(&self) -> Option<&OutStore> {
        self.output.as_ref().map(|o| &o.store)
    }

    /// What a command still running (`run`, `pane`, its count `cmd`) has
    /// stored so far: the redacted events of its spool and of what waits
    /// for the next batch. `None` when it is not running here or nothing
    /// of it can be read.
    pub fn running_output(&self, run: &str, pane: u64, cmd: u64) -> Option<Vec<OutEvent>> {
        let o = self.output.as_ref()?;
        let r = self
            .running
            .values()
            .find(|r| r.begin.run == run && r.begin.pane == pane && r.begin.cmd == cmd)?;
        let cap = r.cap.as_ref()?;
        let mut bytes = if cap.chunks > 0 {
            let sp = o.store.spool_read(&cap.spool, o.key.as_ref()).ok()?;
            if sp.unreadable {
                return None;
            }
            sp.events
        } else {
            Vec::new()
        };
        bytes.extend_from_slice(&cap.pending);
        frames::decode_events(&bytes).ok()
    }

    /// The output side's state.
    pub fn output_status(&self) -> OutputStatus {
        match &self.output {
            None => OutputStatus::default(),
            Some(o) => OutputStatus {
                stored: self.output_on(),
                failed: o.failed,
                plain_why: if self.settings.output_encrypt && o.key.is_none() {
                    Some(
                        o.plain_why
                            .clone()
                            .unwrap_or_else(|| "no output key".to_owned()),
                    )
                } else {
                    None
                },
                used: o.store.used(),
            },
        }
    }

    /// Budget and age (FORMAT.md section 6): while the output folder is over
    /// the budget or its oldest file is past the days, an
    /// `output-retention` record is written and synced, then those whole
    /// files are removed.
    pub fn output_retention(&mut self) {
        if !self.v2() {
            return;
        }
        let budget = self.settings.output_budget_mb.saturating_mul(1 << 20);
        let days = self.settings.output_days;
        for _ in 0..8 {
            let now = self.clock.now_ms();
            let Some(o) = &mut self.output else { return };
            let Ok(Some(plan)) = o.store.plan(budget, days, now) else {
                return;
            };
            let Some(through) = plan.files.last().cloned() else {
                return;
            };
            let b = body2::output_retention(
                plan.files.len() as u64,
                &through,
                plan.bytes,
                plan.reason,
                None,
            );
            if self.log.append(&b).is_err() || self.log.sync().is_err() {
                self.stats.failed += 1;
                return;
            }
            let Some(o) = &mut self.output else { return };
            if o.store.remove(&plan.files).is_err() {
                return;
            }
        }
    }

    /// Cuts off frames at the end of the newest output file that no record
    /// names (a crash between a frame and its record): the newest record of
    /// the chain's two newest segments that names a frame decides.
    fn reclaim_unnamed(&mut self) {
        let Some(o) = &mut self.output else { return };
        let Some((newest, len)) = o.store.current() else {
            return;
        };
        if len <= frames::FILE_HEADER as u64 {
            return;
        }
        let store = self.log.store();
        let Ok(segs) = crate::log::segments(store) else {
            return;
        };
        let mut last: Option<(String, u64)> = None;
        'segs: for s in segs.iter().rev().take(2) {
            let Ok(data) = store.read(&s.file()) else {
                continue;
            };
            for l in data.split(|&b| b == b'\n').rev() {
                if let Ok(r) = record::parse_line(l)
                    && let Some(f) = frames::FrameRef::of(&r)
                {
                    last = Some((f.file, f.offset.saturating_add(f.stored)));
                    break 'segs;
                }
            }
        }
        let Some((file, end)) = last else { return };
        let name = newest.file();
        if file == name {
            let _ = o.store.cut_back(&name, end);
        } else if outstore::OutName::parse(&file).is_some_and(|n| n.index < newest.index) {
            // Every frame of the newest file came after the last named one.
            let _ = o.store.cut_back(&name, 0);
        }
    }

    /// Spool files a crash left: each becomes a frame of a `command` (or
    /// `output`) record with `state: "interrupted"`. A spool nothing can
    /// be read from (sealed with a key not held, or damaged) gives that
    /// record with `out_state` `lost`, and is removed too.
    fn recover_spools(&mut self) {
        let Some(o) = &mut self.output else { return };
        let Ok(names) = o.store.spools() else { return };
        for name in names.into_iter().take(MAX_RUNNING) {
            let Some(o) = &mut self.output else { return };
            let Ok(sp) = o.store.spool_read(&name, o.key.as_ref()) else {
                continue;
            };
            // Nothing could be read (sealed with a key not held, or
            // damaged): the command is written with its output lost, and
            // the spool goes.
            let mut cap = Capture::new(name.clone(), Vec::new());
            cap.chunks = 0;
            cap.unreadable = sp.unreadable && sp.events.is_empty();
            cap.pending = sp.events;
            cap.any = !cap.pending.is_empty();
            let now = self.clock.now_ms();
            let meta = sp.meta.as_deref().and_then(parse_meta);
            match meta {
                Some(Meta::Slice { run, pane, from }) => {
                    let (o, w) = self.close_output(Some(cap), None, None, true, None);
                    let b = body2::output(&run, pane, from, now.max(from), &o);
                    self.put_naming(&b, w);
                }
                Some(Meta::Command(begin)) => {
                    let run = Running {
                        begin: *begin,
                        elevated: None,
                        cap: Some(cap),
                        may_hold: false,
                    };
                    let end = body2::End {
                        state: "interrupted".to_owned(),
                        finished: now,
                        ..body2::End::default()
                    };
                    self.write_end(run, end, None, true);
                }
                None => {
                    // What the command was is unknown: its output is kept
                    // under a record with only the pane the name gives.
                    let pane = name
                        .split('-')
                        .nth(1)
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(0);
                    let run = Running {
                        begin: body2::Begin {
                            run: self.who.run.clone(),
                            pane,
                            ..body2::Begin::default()
                        },
                        elevated: None,
                        cap: Some(cap),
                        may_hold: false,
                    };
                    let end = body2::End {
                        state: "interrupted".to_owned(),
                        finished: now,
                        ..body2::End::default()
                    };
                    self.write_end(run, end, None, true);
                }
            }
        }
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
        // A command whose end may be among the lost events is no longer
        // taken to hold the next command of its pane (a host limit is the
        // terminal not following marks, not events lost).
        if reason != GapReason::HostLimit && kinds.iter().any(|k| k == "commands") {
            for r in self.running.values_mut() {
                r.may_hold = false;
            }
        }
        let detail = match reason {
            GapReason::QueueFull => "the host dropped events: this plugin did not keep up",
            GapReason::PluginInactive => concat!(
                "events happened while this plugin was not running: still starting, ",
                "failed to start, disabled, unloaded or restarting"
            ),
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
        self.release_due();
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
                    self.release_held(Some(*id), None);
                    let now = self.clock.now_ms();
                    self.end_running(|r| r.begin.pane == *id, "pane-exited", now);
                    self.end_slices(|s| s.pane == *id);
                    if self.recordings.contains_key(id) {
                        self.stop_recording(*id);
                        out.status_changed = true;
                    }
                    self.on.remove(id);
                    let m = self.panes.remove(id);
                    self.cmds.remove(id);
                    // Its slices were written with them above; the pane
                    // is gone.
                    self.vias.retain(|(_, p), _| p != id);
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

    /// A timer tick: a checkpoint when due, and output retention.
    pub fn tick(&mut self) -> io::Result<()> {
        self.release_due();
        self.output_retention();
        self.log.tick()
    }

    /// Closes the open slices `which` selects.
    fn end_slices(&mut self, which: impl Fn(&Slice) -> bool) {
        let ids: Vec<u64> = self
            .output
            .as_ref()
            .map(|o| {
                o.slices
                    .iter()
                    .filter(|(_, s)| which(s))
                    .map(|(k, _)| *k)
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            self.slice_end(id, None, None);
        }
    }

    /// The session ends: recordings are closed, `session end`, and a
    /// shutdown checkpoint. `switched_off` (the host deactivated the
    /// plugin) adds the `plugin-disabled` gap between them; an app quit
    /// (the host ends the service without deactivating it) does not.
    pub fn end(&mut self, api: &str, switched_off: bool) -> io::Result<()> {
        // Commands still running are written as interrupted: their end
        // will not be seen by this instance.
        self.release_held(None, None);
        let now = self.clock.now_ms();
        self.end_running(|_| true, "interrupted", now);
        self.end_slices(|_| true);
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
