//! The service side: the `guest` exports over the RPC, the host calls the
//! plugin makes (`events.subscribe`, `secrets`, `settings`, `ui`, `files`,
//! `timers`, `log`), and the UI (the record list with filters, details,
//! verification, export, the public key, the status segment).
//!
//! Host calls go through the [`Host`] trait so the logic is tested without
//! a process; [`PluginConn`] implements it in the real service.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crabitty_plugin_rpc::api::{ActivateArgs, RunActionArgs, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::PluginConn;
use crabitty_plugin_rpc::value::{Reader, Value};

use crate::chain::{self, Hash};
use crate::clock::{self, Clock, LocalTime, SystemClock};
use crate::describe::{self, GapReason};
use crate::folder::{self, Instance};
use crate::frames;
use crate::history::{self, Act, Ctx, History, Waits};
use crate::keys::{self, KeyState, KeyStore};
use crate::log::{AuditLog, LogConfig};
use crate::okey::{self, OutputKey};
use crate::outstore::{self, OutStore};
use crate::pager::{self, Cursor, PAGE_ROWS, RowId, View};
use crate::record::{self, Record};
use crate::recorder::{self, Recorder};
use crate::records::{self, Fetch, OtherState, Part};
use crate::runinfo::{self, HostKind};
use crate::settings::Settings;
use crate::store::{DirStore, Store};
use crate::verify::{self, FolderReport, LinkState, Options, Place};
use crate::wit::{
    self, Button, Event, Field, FieldKind, ListRow, STATUS_ICON_CALL, Status, StatusIcon, Tone,
    UiEvent,
};

/// Calls into the host.
pub trait Host {
    /// Calls `name`; `Ok` with the returned value's bytes, `Err` when the
    /// host could not run the call at all (unknown function).
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String>;
}

impl Host for PluginConn {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        match PluginConn::call(self, name, args) {
            Ok((Response::Returned(b), _)) => Ok(b),
            Ok((Response::Failed(m), _)) => Err(m),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Calls a host function returning `result<T, error>`.
fn call_result<T: Value, H: Host>(host: &mut H, name: &str, args: &[u8]) -> Result<T, String> {
    let b = host.call(name, args)?;
    match Result::<T, WitError>::from_bytes(&b) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// `secrets` over the RPC: the keychain (spec 6.8).
pub struct RpcSecrets<'a, H: Host>(pub &'a mut H);

impl<H: Host> KeyStore for RpcSecrets<'_, H> {
    fn get(&mut self, name: &str) -> Result<Option<String>, String> {
        call_result::<Option<String>, H>(self.0, "secrets.get", &name.to_owned().to_bytes())
    }
    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let mut a = name.to_owned().to_bytes();
        value.to_owned().encode(&mut a);
        call_result::<(), H>(self.0, "secrets.set", &a)
    }
}

/// Which records the list shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// From (ms, inclusive).
    pub from: Option<u64>,
    /// To (ms, exclusive).
    pub to: Option<u64>,
    /// `ok` (0), `failed` (non-zero) or any.
    pub exit: String,
    /// One pane.
    pub pane: Option<u64>,
    /// Text in the command line, directory or detail (case-insensitive).
    pub text: String,
    /// Show checkpoints and segment headers too.
    pub checkpoints: bool,
    /// Show every start, stop, settings and pane record on its own
    /// instead of one row per app run.
    pub housekeeping: bool,
}

impl Filter {
    /// Whether it selects records (beyond what is shown).
    pub fn selects(&self) -> bool {
        self.from.is_some()
            || self.to.is_some()
            || !self.exit.is_empty()
            || self.pane.is_some()
            || !self.text.is_empty()
    }
}

/// Parses `YYYY-MM-DD` or `YYYY-MM-DD HH:MM` (as a wall-clock reading,
/// without a zone) to ms; `end` gives the end of the day (or minute).
pub fn parse_time(s: &str, end: bool) -> Option<u64> {
    let s = s.trim();
    let (date, time) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let day = clock::parse_yyyymmdd(&date.replace('-', ""))?;
    let base = day * clock::DAY_MS;
    match time {
        None => Some(if end { base + clock::DAY_MS } else { base }),
        Some(t) => {
            let mut parts = t.trim_end_matches('Z').split(':');
            let h: u64 = parts.next()?.parse().ok()?;
            let m: u64 = parts.next()?.parse().ok()?;
            // Seconds (as the form shows them) are accepted and ignored.
            if parts.next().is_some_and(|s| s.parse::<u64>().is_err()) || parts.next().is_some() {
                return None;
            }
            if h > 23 || m > 59 {
                return None;
            }
            let at = base + (h * 60 + m) * 60_000;
            Some(if end { at + 60_000 } else { at })
        }
    }
}

impl Filter {
    /// Whether a record passes.
    pub fn accepts(&self, r: &Record) -> bool {
        if !self.checkpoints && matches!(r.kind.as_str(), "checkpoint" | "segment" | "chain") {
            return false;
        }
        if self.from.is_some_and(|f| r.t < f) || self.to.is_some_and(|t| r.t >= t) {
            return false;
        }
        if let Some(p) = self.pane
            && r.u64("pane") != Some(p)
        {
            return false;
        }
        match self.exit.as_str() {
            "ok" if r.kind != "command" || r.i64("exit") != Some(0) => return false,
            "failed" if r.kind != "command" || r.i64("exit").is_none_or(|e| e == 0) => {
                return false;
            }
            _ => {}
        }
        if !self.text.is_empty() {
            let t = self.text.to_lowercase();
            let hay = [
                r.str("command"),
                r.str("cwd"),
                r.str("detail"),
                r.str("reason"),
                r.str("profile"),
                r.str("file"),
                Some(r.kind.as_str()),
            ];
            if !hay.iter().flatten().any(|h| h.to_lowercase().contains(&t)) {
                return false;
            }
        }
        true
    }
}

/// Largest export.
pub const MAX_EXPORT: usize = 64 << 20;

/// How long a question of the history tab waits for this window's own
/// log (its reader thread answers in a few milliseconds).
pub const VIEW_SETTLE: Duration = Duration::from_millis(250);

/// The form panel that adds a host.
pub const ADD_HOST_PANEL: &str = "add-host";

/// How long the record list, its check and a record's details wait for the
/// session daemon before they say it did not answer.
pub const SERVICE_WAIT: Duration = Duration::from_secs(10);

/// The start of the id of a row of the session daemon in the
/// record list (the rest is the row id in the service's log).
pub const SERVICE_ROW: &str = "service|";

/// The id of the record list's line about the service's part.
pub const SERVICE_STATE_ROW: &str = "service-state";

/// The record list's first line while the service's rows load.
pub const SERVICE_LOADING: &str = "Loading the session daemon's records\u{2026}";

/// The record list's first line when the service's rows cannot be read
/// (the reason is its detail).
pub const SERVICE_NOT_SHOWN: &str = "The session daemon's records are not shown.";

/// The reason when the service did not answer in time.
pub const SERVICE_NO_ANSWER: &str = "The session daemon did not answer in time.";

/// What an export from a session window adds when the session daemon's records are in the file.
pub const EXPORT_SERVICE: &str =
    "The session daemon's records follow the window's own in the file, marked as the daemon's.";

/// The same, when the service's oldest records did not fit.
pub const EXPORT_SERVICE_CUT: &str = "The session daemon's records follow the window's own in the file, marked as the daemon's; its oldest records did not fit in 64 MiB and were left out.";

/// What an export from a session window adds when the service's records
/// could not be read (the reason follows).
pub const EXPORT_NOT_SERVICE: &str = "The session daemon's records are not in the file.";

/// What an export with output from a session window adds: the service's
/// stored output stays with the service.
pub const EXPORT_NO_SERVICE_OUTPUT: &str =
    "The stored output of the session daemon's commands is not in the file.";

/// The reason when the service is too old to export its records.
pub const EXPORT_SERVICE_TOO_OLD: &str =
    "The session daemon is older than this window and cannot export its records.";

/// An export from a session window while the session daemon's
/// part is read, a page at a time ([`crate::export`]).
#[derive(Debug)]
struct ServiceExport {
    what: Pending,
    /// The chosen file.
    handle: u64,
    /// The window's own part, read already.
    own: Vec<u8>,
    /// What the notice says of the window's own part.
    note: String,
    /// The service's chain.
    chain: String,
    /// The service's part read so far.
    bytes: Vec<u8>,
    /// Where its next page starts.
    cursor: Option<String>,
    /// Older segments were left out.
    cut: bool,
    /// The last page's arrival (or the start).
    since: Instant,
}

/// The least time between two tries of the keyring while signing is
/// unavailable.
pub const KEY_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Export,
    ExportOutput,
    PublicKey,
}

/// Why checkpoints are unsigned, as the end of a sentence.
fn unsigned_because(why: &str) -> &'static str {
    if why.starts_with("keychain unavailable") {
        "because the keyring could not be reached"
    } else if why.starts_with("could not store") {
        "because the keyring would not keep the signing key"
    } else {
        "because no signing key could be made"
    }
}

/// The notification when signing is unavailable, once a run.
pub fn unsigned_notice(why: &str) -> String {
    format!(
        "The audit log cannot sign its records {}. It keeps logging and will sign again when the keyring is back.",
        unsigned_because(why)
    )
}

/// "1.2 of 2 GB": stored output against its budget in the budget's unit
/// (1024-based, as the settings count; GB from 1 GiB, else MB).
pub fn used_of(used: u64, budget: u64) -> String {
    let tenths = |b: u64, shift: u32| {
        let t = b.saturating_mul(10) >> shift;
        if t.is_multiple_of(10) {
            format!("{}", t / 10)
        } else {
            format!("{}.{}", t / 10, t % 10)
        }
    };
    if budget >= 1 << 30 {
        format!("{} of {} GB", tenths(used, 30), tenths(budget, 30))
    } else {
        format!("{} of {} MB", used >> 20, budget >> 20)
    }
}

/// The status item: text, tone and a plain tooltip.
pub fn status_of(rec: &Recorder) -> Status {
    status_with(rec, 0)
}

/// The six states the status item shows, most pressing first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditState {
    /// Recording the output of this many panes.
    Recording(usize),
    /// Checkpoints are not signed.
    NotSigned,
    /// Stored output: the last could not be saved.
    OutputNotStored,
    /// Command text is not stored.
    NoText,
    /// Commands only, no output.
    CommandsOnly,
    /// Commands and their output are stored.
    On,
}

impl AuditState {
    /// The state from what decides it, in the order of precedence.
    pub fn from_parts(
        recording: usize,
        unsigned: bool,
        output_stored: bool,
        output_failed: bool,
        command_text: bool,
    ) -> Self {
        if recording > 0 {
            Self::Recording(recording)
        } else if unsigned {
            Self::NotSigned
        } else if output_stored && output_failed {
            Self::OutputNotStored
        } else if !command_text {
            Self::NoText
        } else if !output_stored {
            Self::CommandsOnly
        } else {
            Self::On
        }
    }

    /// The status item's words and tone.
    pub fn text(self) -> (String, Tone) {
        match self {
            Self::Recording(n) => (
                format!(
                    "\u{25cf} Recording {n} pane{}",
                    if n == 1 { "" } else { "s" }
                ),
                Tone::Error,
            ),
            Self::NotSigned => ("Audit not signed".to_owned(), Tone::Warning),
            Self::OutputNotStored => ("Audit: output not stored".to_owned(), Tone::Warning),
            Self::NoText => ("Audit, no text".to_owned(), Tone::Normal),
            Self::CommandsOnly => ("Audit: commands only".to_owned(), Tone::Normal),
            Self::On => ("Audit on".to_owned(), Tone::Normal),
        }
    }

    /// The icon and the short text beside it where the person chose icons
    /// (API 1.7): the recording dot alone while recording; otherwise the
    /// shield, with two words when something is wrong. The words of
    /// [`Self::text`] stay the full text and the tooltip.
    pub fn icon(self) -> (StatusIcon, Option<&'static str>) {
        match self {
            Self::Recording(_) => (StatusIcon::Record, None),
            Self::NotSigned => (StatusIcon::Shield, Some("not signed")),
            Self::OutputNotStored => (StatusIcon::Shield, Some("not stored")),
            Self::NoText | Self::CommandsOnly | Self::On => (StatusIcon::Shield, None),
        }
    }
}

/// The state of the status item ([`status_with`] counts the same panes).
pub fn state_with(rec: &Recorder, remote: usize) -> AuditState {
    let out = rec.output_status();
    AuditState::from_parts(
        rec.switched_on().len() + remote,
        rec.unsigned_reason().is_some(),
        out.stored,
        out.failed,
        rec.settings().command_text,
    )
}

/// [`status_of`], counting also `remote` panes that the session daemon records at this window's request (`crate::winrec`).
pub fn status_with(rec: &Recorder, remote: usize) -> Status {
    let n = rec.switched_on().len() + remote;
    let s = rec.settings();
    let out = rec.output_status();
    let (text, tone) = state_with(rec, remote).text();
    let c = rec.stats.commands;
    let mut tip = String::new();
    if out.stored {
        let budget = s.output_budget_mb.saturating_mul(1 << 20);
        tip.push_str(&format!(
            "Commands and their output are stored (output {}, {} day{}). Recognised secrets are hidden.",
            used_of(out.used, budget),
            s.output_days,
            if s.output_days == 1 { "" } else { "s" }
        ));
        if out.plain_why.is_some() {
            tip.push_str(" Stored output is not encrypted: the keyring could not be reached.");
        }
        if out.failed {
            tip.push_str(" The last output could not be saved; commands are still logged.");
        }
        tip.push(' ');
    }
    tip.push_str(&format!(
        "{} logged since the app started. ",
        if c == 1 {
            "1 command".to_owned()
        } else {
            format!("{c} commands")
        }
    ));
    tip.push_str(if !s.command_text {
        "Command text is not stored, only times, folders and exit status."
    } else if out.stored {
        "Command text is stored."
    } else if s.output_capture && rec.capture_active() {
        "Command text is stored. Output is not stored."
    } else if s.output_capture {
        "Command text is stored. Output is not stored: this terminal cannot pass it on."
    } else {
        "Command text is stored. Storing output is switched off."
    });
    if let Some(why) = rec.unsigned_reason() {
        tip.push_str(&format!(
            " Checkpoints are not signed {}.",
            unsigned_because(why)
        ));
    }
    if n > 0 {
        tip.push_str(&format!(
            " Recording the output of {n} pane{}.",
            if n == 1 { "" } else { "s" }
        ));
    }
    match rec.stats.lost {
        0 => {}
        1 => tip.push_str(" 1 event was lost."),
        l => tip.push_str(&format!(" {l} events were lost.")),
    }
    Status {
        text,
        tooltip: Some(record::clip(&tip, 512)),
        action: Some("show".into()),
        tone,
    }
}

/// The list panel's title: which rows are shown, and how many records
/// the log keeps when that is known.
pub fn list_title(before: usize, rows: usize, filtered: bool, kept: Option<u64>) -> String {
    if rows == 0 {
        return if filtered {
            "Audit log: no rows match the filter".to_owned()
        } else if before > 0 {
            "Audit log: no older rows".to_owned()
        } else {
            "Audit log: nothing logged yet".to_owned()
        };
    }
    let mut t = if before == 0 && rows < PAGE_ROWS {
        format!("Audit log, {rows} row{}", if rows == 1 { "" } else { "s" })
    } else {
        format!("Audit log, rows {} to {}", before + 1, before + rows)
    };
    if filtered {
        t.push_str(" matching the filter");
    }
    if let Some(k) = kept {
        t.push_str(&format!(
            " \u{b7} {k} record{} kept",
            if k == 1 { "" } else { "s" }
        ));
    }
    t
}

/// Whether a signature covers a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage {
    /// A checkpoint or segment header: signed or not.
    Itself(bool),
    /// The next checkpoint (signed or not) at this time.
    By(bool, u64),
    /// No checkpoint after it yet; whether it is in the open file.
    NotYet(bool),
}

struct Located<'a> {
    r: &'a Record,
    line: &'a [u8],
    prev: Option<&'a Record>,
    covered: Coverage,
    file: &'a str,
    line_no: usize,
    folder: &'a str,
    local: &'a LocalTime,
    now: u64,
    /// A record of the session daemon's log: what its proof
    /// says, in words (in place of "Signed"); `file` and `folder` then name
    /// where it is in that log.
    checked: Option<&'a str>,
    /// What this terminal knows about the connection of a command or slice
    /// of a pane it opened with ssh (its `remote` record).
    via: Option<&'a record::body2::Via>,
}

/// Lines looked back from a `command` record for the `remote` record
/// after its `begin` (in the same segment).
pub const DETAILS_BEGIN_SCAN: usize = 65_536;
/// Lines looked on from a `begin` or an `output` record for its `remote`
/// record (it is written right after).
pub const DETAILS_REMOTE_SCAN: usize = 64;

/// The `remote` record beside the record at `lines[i]` of one segment:
/// for a `command`, the one after its `begin` (looked for at most
/// [`DETAILS_BEGIN_SCAN`] lines back); for a `begin` or a slice's
/// `output`, the one right after it (at most [`DETAILS_REMOTE_SCAN`]
/// lines on). Read strictly; `None` when there is none.
fn remote_near(r: &Record, lines: &[&[u8]], i: usize) -> Option<record::body2::Remote> {
    const NEEDLE: &[u8] = b"\"kind\":\"remote\"";
    let run = r.str("run")?;
    let pane = r.u64("pane")?;
    let (cmd, from) = match r.kind.as_str() {
        "command" | "begin" => (r.u64("cmd").filter(|c| *c > 0)?, None),
        "output" => (0, Some(r.u64("from")?)),
        _ => return None,
    };
    let fits = |l: &&&[u8]| {
        l.windows(NEEDLE.len()).any(|w| w == NEEDLE)
            && record::body2::Remote::from_line(l)
                .is_ok_and(|x| x.run == run && x.pane == pane && x.cmd == cmd && x.from == from)
    };
    let found = if r.kind == "command" {
        lines[..i].iter().rev().take(DETAILS_BEGIN_SCAN).find(fits)
    } else {
        lines
            .get(i + 1..)?
            .iter()
            .take(DETAILS_REMOTE_SCAN)
            .find(fits)
    };
    record::body2::Remote::from_line(found?).ok()
}

/// The details view: a labelled list in words, then the raw record.
fn details(x: &Located<'_>) -> String {
    let r = x.r;
    let d = describe::describe(r, x.prev);
    let mut out = d.text.title.clone();
    out.push('\n');
    if let Some(m) = &d.text.more {
        out.push_str(m);
        if !m.ends_with('.') {
            out.push('.');
        }
        out.push('\n');
    }
    out.push('\n');
    let mut item = |label: &str, value: String| {
        out.push_str(label);
        out.push_str(": ");
        out.push_str(&value);
        out.push('\n');
    };
    if x.local.known() {
        item(
            "Time",
            format!("{}, {}", x.local.full(r.t), clock::format_utc(r.t)),
        );
    } else {
        item("Time", clock::format_utc(r.t));
    }
    if r.kind == "command" {
        item(
            "Command",
            r.str("command")
                .unwrap_or("not stored (command text was switched off, or the shell sent none)")
                .to_owned(),
        );
        match r.i64("exit") {
            Some(0) => item("Exit status", "0, succeeded".into()),
            Some(e) => item("Exit status", format!("{e}, failed")),
            None => item("Exit status", "not reported by the shell".into()),
        }
        if let Some(ms) = r.u64("duration_ms") {
            item("Duration", describe::duration(ms));
        }
        if let Some(c) = r.str("cwd") {
            item("Working folder", describe::folder(c).to_owned());
        }
        if let Some(h) = r.str("host") {
            item("Host", h.to_owned());
        }
        if !r.list("redacted").is_empty() {
            item("Hidden by redaction rules", r.list("redacted").join(", "));
        }
        if let Some(e) = describe::elevated(r.str("elevated"), r.str("elevated_by")) {
            item("Rights", e);
        }
        if let Some(t) = describe::end_state(r.str("state")) {
            item("End", t.to_owned());
        }
    }
    if let Some(v) = x.via {
        // What this terminal knows, apart from what the host said.
        for (label, words) in describe::remote_blocks(v) {
            item(&label, words);
        }
    }
    if matches!(r.kind.as_str(), "command" | "output")
        && let Some(o) = describe::output_line(r)
    {
        item("Output", o);
    }
    if matches!(r.kind.as_str(), "command" | "begin") {
        if let Some(u) = r.str("user") {
            item("Account", u.to_owned());
        }
        if let Some(t) = describe::typed_by(r.list("typed_by")) {
            item("Typed by", t);
        }
        match (r.str("session_name"), r.u64("session")) {
            (Some(n), _) => item("Session", n.to_owned()),
            (None, Some(s)) => item("Session", format!("number {s}")),
            _ => {}
        }
        if let Some(w) = r.str("window_title") {
            item("Window title", w.to_owned());
        }
        if let Some(t) = r.str("tab_title") {
            item("Tab title", t.to_owned());
        }
        if let Some(n) = r.u64("cmd").filter(|n| *n > 0) {
            item("Command number in its pane", n.to_string());
        }
    }
    if let Some(p) = r.u64("pane") {
        let mut v = p.to_string();
        if let (Some(t), Some(w)) = (r.u64("tab"), r.u64("window")) {
            v.push_str(&format!(", in tab {t} of window {w}"));
        }
        item("Pane", v);
    }
    if let Some(p) = r.str("profile") {
        item("Profile", p.to_owned());
    }
    if r.kind == "gap"
        && let Some(n) = r.str("detail").filter(|n| !n.is_empty())
    {
        item("Note in the log", n.to_owned());
    }
    if r.kind == "recording"
        && let Some(f) = r.str("file")
    {
        item("Recording file", f.to_owned());
    }
    if let Some(c) = x.checked {
        item("Checked", c.to_owned());
        item("Kept by", "the session daemon".to_owned());
        item(
            "Place in its log",
            format!("{}, {}, line {}", x.folder, x.file, x.line_no),
        );
    } else {
        item(
            "Signed",
            match x.covered {
                Coverage::Itself(true) => "yes".into(),
                Coverage::Itself(false) => "no, there was no signing key".into(),
                Coverage::By(true, t) => {
                    format!("yes, by the checkpoint at {}", x.local.short(t, x.now))
                }
                Coverage::By(false, _) => "no, the checkpoint after it is not signed".into(),
                Coverage::NotYet(true) => "not yet, the next checkpoint will cover it".into(),
                Coverage::NotYet(false) => "no checkpoint follows it in its file".into(),
            },
        );
        item("File", format!("{}, line {}", x.file, x.line_no));
        item("Log folder", x.folder.to_owned());
    }
    out.push_str("\nRaw record\n");
    out.push_str(&format!("hash {}\n", chain::link(x.line)));
    out.push_str(&pretty_line(x.line));
    out
}

/// A record's line as indented JSON.
fn pretty_line(line: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_default()
}

/// The details view of a record of the session daemon's log,
/// from its `Details` answer: the proof's first line is the record;
/// `checked` says what its proof says.
pub fn service_details_text(
    d: &crate::proto::WireDetails,
    checked: &str,
    local: &LocalTime,
    now: u64,
) -> String {
    let Some(first) = d.lines.first() else {
        return "The session daemon sent no record.".into();
    };
    let Ok(r) = record::parse_line(first.as_bytes()) else {
        return "The record the session daemon sent cannot be read.".into();
    };
    let at = RowId::parse(&d.id);
    // What this terminal knew of the connection, when the daemon's answer
    // carries the `remote` record of this very command or slice.
    let fact = d
        .remote
        .as_deref()
        .and_then(crate::query::RemoteFact::from_line)
        .filter(|f| names_record(&f.remote, &r));
    let text = details(&Located {
        r: &r,
        line: first.as_bytes(),
        prev: None,
        covered: Coverage::NotYet(false),
        file: &at
            .as_ref()
            .map_or_else(String::new, |a| format!("file {}", a.seg)),
        line_no: at.as_ref().map_or(0, |a| a.line as usize),
        folder: at.as_ref().map_or("", |a| a.chain.as_str()),
        local,
        now,
        checked: Some(checked),
        via: fact.as_ref().map(|f| &f.remote.via),
    });
    crate::query::clean_lines(&text, 256 << 10)
}

/// Whether a `remote` record labels record `r`: the same run and pane, and
/// for a command or its `begin` the same command, for a slice's `output`
/// the same start.
fn names_record(x: &record::body2::Remote, r: &Record) -> bool {
    x.run == r.str("run").unwrap_or("")
        && Some(x.pane) == r.u64("pane")
        && match r.kind.as_str() {
            "command" | "begin" => x.from.is_none() && Some(x.cmd) == r.u64("cmd"),
            "output" => x.cmd == 0 && x.from.is_some() && x.from == r.u64("from"),
            _ => false,
        }
}

/// The top of the check panel, in words.
pub fn verify_summary(r: &verify::Report) -> String {
    let mut t = match &r.broken {
        None => {
            "The log is intact. No record was changed, removed or put out of order.\n".to_owned()
        }
        Some(b) if b.kind == verify::BreakKind::Forked => {
            "Two processes wrote this log at the same time. Apart from that, no record was changed, removed or put out of order.\n".to_owned()
        }
        Some(b) => format!(
            "The log was changed or damaged. {} in {}, line {}.\n",
            b.kind.words(),
            b.segment,
            b.line
        ),
    };
    for f in &r.forks {
        let o = f.foreign();
        let lines = if o.first.segment == o.last.segment {
            format!(
                "{}, lines {} to {}",
                o.first.segment, o.first.line, o.last.line
            )
        } else {
            format!("{} to {}", o.first, o.last)
        };
        t.push_str(&format!(
            "From record {}, records {} to {} ({lines}) were written by a second process at the same time. The log goes on from the other branch.\n",
            f.seq, o.first_seq, o.last_seq
        ));
    }
    t.push_str(&format!(
        "{} record{} in {} file{}. ",
        r.records,
        if r.records == 1 { "" } else { "s" },
        r.segments,
        if r.segments == 1 { "" } else { "s" }
    ));
    t.push_str(&match (r.signed, r.unsigned) {
        (0, 0) => "No checkpoints.\n".to_owned(),
        (s, 0) => format!("{s} signed checkpoint{}.\n", if s == 1 { "" } else { "s" }),
        (0, u) => format!(
            "{u} checkpoint{} not signed.\n",
            if u == 1 { "" } else { "s" }
        ),
        (s, u) => format!("{s} signed checkpoints and {u} not signed.\n"),
    });
    if r.starts_after.is_some() {
        t.push_str("Older records were removed after the time set for keeping logs.\n");
    }
    if r.unsigned_tail > 0 {
        t.push_str(&format!(
            "The newest {} record{} not yet covered by a signed checkpoint.\n",
            r.unsigned_tail,
            if r.unsigned_tail == 1 { " is" } else { "s are" }
        ));
    }
    let gaps: u64 = r.gaps.values().sum();
    if gaps > 0 {
        t.push_str(&format!(
            "The log notes {gaps} gap{}. They are listed in the log.\n",
            if gaps == 1 { "" } else { "s" }
        ));
    }
    t
}

/// A chain's name in words.
fn chain_title(name: &str) -> &'static str {
    match name {
        folder::V1_CHAIN => "The log kept before this version",
        folder::V2_CHAIN => "The current log",
        _ => "The log of a second audit log process",
    }
}

/// The check panel's text with the session daemon's part
/// after this window's own summary (before the public key and the technical
/// report).
pub fn with_service_check(own: &str, part: &str) -> String {
    let section = format!("\nThe session daemon's log\n{part}");
    let at = own
        .find("\nThis installation's public key")
        .or_else(|| own.find("\nThere is no signing key"));
    match at {
        Some(i) => format!("{}{section}{}", &own[..i], &own[i..]),
        None => format!("{own}{section}"),
    }
}

/// The check panel's text for a whole data folder, in words (dates in
/// UTC; the panel uses [`folder_summary_at`]).
pub fn folder_summary(f: &FolderReport) -> String {
    folder_summary_at(f, &LocalTime::unknown())
}

/// [`folder_summary`] with dates in `local` time.
pub fn folder_summary_at(f: &FolderReport, local: &LocalTime) -> String {
    if f.chains.len() == 1 && f.links.is_empty() {
        return verify_summary(f.primary());
    }
    let mut t = if f.ok() {
        "Every log in the folder is intact.\n".to_owned()
    } else {
        "Something in the log folder needs attention. Each log is described below.\n".to_owned()
    };
    for c in &f.chains {
        t.push('\n');
        t.push_str(chain_title(&c.name));
        t.push('\n');
        t.push_str(&verify_summary(&c.report));
    }
    for l in &f.links {
        t.push('\n');
        match l.state {
            LinkState::Matches => t.push_str(
                "The current log starts where the older log ends, and that last older record is unchanged.\n",
            ),
            LinkState::Differs { .. } => t.push_str(
                "The current log names a last record of the older log that is not there any more: the older log was changed after the current log started.\n",
            ),
            LinkState::Absent => t.push_str(
                "The older log that the current log follows is no longer in the folder. It was removed after the time set for keeping logs, or deleted.\n",
            ),
            LinkState::Removed { at } => t.push_str(&format!(
                "The older log that the current log follows was removed on {} after the time set for keeping logs.\n",
                local.date(at)
            )),
        }
    }
    t
}

/// Output retention of an ended secondary's folder `out_dir` (named
/// `name`): its files by age and budget, then spool files older than the
/// days (a crash nobody recovers); each pass named in an
/// `output-retention` record of the primary's chain first. The folder
/// goes when nothing is left in it.
fn trim_ended_output(
    rec: &mut Recorder,
    out_dir: &std::path::Path,
    name: &str,
    s: &Settings,
    now_ms: u64,
) {
    let spool_dir = out_dir.join(outstore::SPOOL);
    let (Ok(files), spool) = (
        DirStore::open_existing(out_dir),
        DirStore::open_existing(&spool_dir),
    ) else {
        return;
    };
    let spool_box: Box<dyn Store> = match spool {
        Ok(sp) => Box::new(sp),
        Err(_) => Box::new(crate::store::MemStore::new()),
    };
    let Ok(mut st) = OutStore::open(Box::new(files), spool_box, "0000000000000000") else {
        return;
    };
    let budget = s.output_budget_mb.saturating_mul(1 << 20);
    for _ in 0..8 {
        let Ok(Some(plan)) = st.plan(budget, s.output_days, now_ms) else {
            break;
        };
        let Some(through) = plan.files.last().cloned() else {
            break;
        };
        let b = record::body2::output_retention(
            plan.files.len() as u64,
            &through,
            plan.bytes,
            plan.reason,
            Some(name),
        );
        if rec.record_synced(&b).is_err() || st.remove(&plan.files).is_err() {
            return;
        }
    }
    // Spool files a crash of that instance left, past the days.
    let max_age = Duration::from_millis(s.output_days.saturating_mul(clock::DAY_MS));
    let now = std::time::UNIX_EPOCH + Duration::from_millis(now_ms);
    let old: Vec<(std::path::PathBuf, u64)> = std::fs::read_dir(&spool_dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    let age = now.duration_since(m.modified().ok()?).ok()?;
                    (m.is_file() && age > max_age).then(|| (e.path(), m.len()))
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some((last, _)) = old.last() {
        let b = record::body2::output_retention(
            old.len() as u64,
            &last
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            old.iter().map(|o| o.1).sum(),
            "age",
            Some(&format!("{name}/{}", outstore::SPOOL)),
        );
        if rec.record_synced(&b).is_ok() {
            for (p, _) in &old {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    // Nothing left: the folder goes (a folder that is not empty stays).
    if outstore::files(st.files_store()).is_ok_and(|f| f.is_empty()) {
        let _ = std::fs::remove_dir(&spool_dir);
        let _ = std::fs::remove_dir(out_dir);
    }
}

/// The service.
pub struct Service {
    data: PathBuf,
    api: String,
    rec: Option<Recorder>,
    filter: Filter,
    pending: BTreeMap<u64, Pending>,
    anchor: Option<(u64, Hash)>,
    stored_anchor: Option<(u64, Hash)>,
    public: Option<String>,
    log_cfg: Option<LogConfig>,
    /// Panes the host was asked to record (`terminal2.set-recording`).
    requested: std::collections::BTreeSet<u64>,
    /// The host has no `terminal2` (an API 1.0 host): stop asking.
    no_terminal2: bool,
    /// This instance runs in the GUI (its `ui` calls work); `None` until
    /// known. In the session daemon every pane is a session pane, and this
    /// instance records them.
    gui: Option<bool>,
    /// GUI only: which panes are session panes (`pane-info2.session`),
    /// asked once per pane. The daemon's instance of this plugin records
    /// those (remote-sessions spec 16.5): this one skips them completely.
    session_panes: BTreeMap<u64, bool>,
    /// Local time, read when the list is first shown.
    local: Option<LocalTime>,
    /// Where each page shown so far starts, newest first, with the number
    /// of rows before it; the last is the page on screen.
    pages: Vec<PageStart>,
    /// Where the next older page starts, if there is one.
    older: Option<PageStart>,
    /// The record list is open.
    list_open: bool,
    /// The list's page waits for the service since then.
    list_wait: Option<Instant>,
    /// The check panel waits for the service's part since then; this
    /// window's own part, already written.
    verify_wait: Option<(Instant, String)>,
    /// The details panel waits for this row of the service since then.
    detail_wait: Option<(Instant, String)>,
    /// How long those wait for the service ([`SERVICE_WAIT`]).
    service_wait: Duration,
    /// First sequence number of the own chain's segments read (by index).
    first_seqs: BTreeMap<u64, u64>,
    /// Rows on the page on screen.
    shown: usize,
    /// The data folder's lock (or the secondary chain's), held while the
    /// log is open.
    lock: Option<folder::Lock>,
    /// The chain this instance writes.
    chain: String,
    /// Primary or secondary.
    instance: Instance,
    /// The sealed version 1 log's anchor (`anchor-v1`).
    anchor_v1: Option<(u64, Hash)>,
    /// Where the forks' foreign branches of the sealed log are, found once.
    foreign_v1: Option<Vec<(Place, Place)>>,
    /// The least time between two tries of the keyring.
    key_retry: Duration,
    /// The last try.
    key_tried: Option<Instant>,
    /// The person was told this run that signing is unavailable.
    told_unsigned: bool,
    /// The host answered `capture.run-info` (API 1.3): command records
    /// come from its capture events, and 1.0 `command-finished` events are
    /// not logged again.
    capture: bool,
    /// The capture options last asked of the host (`None`: off), so a
    /// settings change asks again only when they change.
    asked_capture: Option<Option<crabitty_plugin_rpc::capture::CaptureOptions>>,
    /// The last try of the output key while it is missing.
    okey_tried: Option<Instant>,
    /// The `audit` channel: serving this log, reading others (started at
    /// its first use).
    audit: Option<crate::remote::Audit>,
    /// The stored-output reader the query engine reads through (bound
    /// before the engine's thread starts).
    out_reader: std::sync::Arc<crate::outread::OutReader>,
    /// The history tab's state.
    history: crate::history::History,
    /// When the session daemon will have written the record
    /// of a session pane's command that just ended (its output waits for
    /// the next command line, at most [`recorder::HOLD_MS`]): the open
    /// history tab asks the service again then.
    service_refresh_at: Option<Instant>,
    /// The window's side of the `record` channel: session panes the
    /// service's instance records at this window's request.
    asker: crate::winrec::Asker,
    /// The service's side of the `record` channel.
    rec_server: crate::winrec::Server,
    /// An export waiting for the session daemon's part.
    service_export: Option<ServiceExport>,
}

/// The recorder as the `record` channel's server sees it.
struct RecOf<'a>(&'a mut Option<Recorder>);

impl crate::winrec::Recordings for RecOf<'_> {
    fn toggle(&mut self, pane: u64) -> Option<bool> {
        self.0.as_mut().map(|r| r.toggle_recording(pane))
    }
    fn on(&self) -> std::collections::BTreeSet<u64> {
        self.0
            .as_ref()
            .map(|r| r.switched_on().into_iter().collect())
            .unwrap_or_default()
    }
}

/// Where a page of the record list starts: this window's log, the
/// session daemon's (in a session window), and the number of
/// rows before it.
#[derive(Clone, Debug)]
struct PageStart {
    own: Part<Cursor>,
    service: Option<Part<String>>,
    rows_before: usize,
}

impl PageStart {
    fn newest(service: bool) -> Self {
        Self {
            own: Part::default(),
            service: service.then(Part::default),
            rows_before: 0,
        }
    }
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

fn returned<T: Value>(v: &T) -> Response {
    Response::Returned(v.to_bytes())
}

fn nothing() -> Response {
    Response::Returned(Vec::new())
}

impl Service {
    /// A service keeping its files under `data` (`log/`, `recordings/`).
    pub fn new(data: impl Into<PathBuf>) -> Self {
        let data: PathBuf = data.into();
        Self {
            data: data.clone(),
            api: crabitty_plugin_api::API_VERSION.to_owned(),
            rec: None,
            filter: Filter::default(),
            pending: BTreeMap::new(),
            anchor: None,
            stored_anchor: None,
            public: None,
            log_cfg: None,
            requested: std::collections::BTreeSet::new(),
            no_terminal2: false,
            gui: None,
            session_panes: BTreeMap::new(),
            local: None,
            pages: Vec::new(),
            older: None,
            list_open: false,
            list_wait: None,
            verify_wait: None,
            detail_wait: None,
            service_wait: SERVICE_WAIT,
            first_seqs: BTreeMap::new(),
            shown: 0,
            lock: None,
            chain: folder::V2_CHAIN.to_owned(),
            instance: Instance::Primary,
            anchor_v1: None,
            foreign_v1: None,
            key_retry: KEY_RETRY,
            key_tried: None,
            told_unsigned: false,
            capture: false,
            asked_capture: None,
            okey_tried: None,
            audit: None,
            out_reader: std::sync::Arc::new(crate::outread::OutReader::new(data.clone())),
            history: crate::history::History::default(),
            service_refresh_at: None,
            asker: crate::winrec::Asker::default(),
            rec_server: crate::winrec::Server::default(),
            service_export: None,
        }
    }

    /// The `audit` channel's part of the service.
    pub fn audit(&mut self) -> &mut crate::remote::Audit {
        let data = &self.data;
        let out = &self.out_reader;
        self.audit.get_or_insert_with(|| {
            let mut a = crate::remote::Audit::new(data.clone());
            // Before its reader thread starts: output pages for this log's
            // questions and for whoever reads it over the channel.
            a.set_output(out.clone());
            a
        })
    }

    /// The questions the history view asks (spec 29.5). A caller that asks
    /// through it keeps the fast timer with [`Service::with_query_api`].
    pub fn query_api(&mut self) -> &mut crate::remote::QueryApi {
        let key = self.public.clone();
        let api = self.audit().api();
        api.set_local_key(key.as_deref());
        api
    }

    /// Runs `f` on the questions API, then keeps the timer that carries
    /// its answers in while questions are out.
    pub fn with_query_api<H: Host, T>(
        &mut self,
        host: &mut H,
        f: impl FnOnce(&mut crate::remote::QueryApi, &mut H) -> T,
    ) -> T {
        let key = self.public.clone();
        self.audit().with_api(host, |api, h| {
            api.set_local_key(key.as_deref());
            f(api, h)
        })
    }

    /// After every host call: tells the reader thread when the log grew.
    pub fn audit_grew(&mut self) {
        let seq = self.rec.as_ref().map(|r| r.log.next_seq());
        if let Some(a) = &mut self.audit {
            a.grew(seq);
        }
    }

    /// Who this instance is, for a reader's `Hello`.
    fn serve_info(&self) -> crate::proto::ServeInfo {
        let who = self.rec.as_ref().map(Recorder::identity);
        crate::proto::ServeInfo {
            version: crate::VERSION.to_owned(),
            machine: who.and_then(|w| w.machine.clone()),
            user: who.and_then(|w| w.user.clone()),
            public_key: self.public.clone(),
            anchor: self.anchor.map(|(s, h)| (s, chain::hex(&h))),
            chains: folder::chains(&self.data).unwrap_or_default(),
            running: self
                .rec
                .as_ref()
                .and_then(Recorder::started_seq)
                .map(|s| (self.chain.clone(), s)),
        }
    }

    /// Tries the keyring again after `d` at the soonest (tests).
    pub fn with_key_retry(mut self, d: Duration) -> Self {
        self.key_retry = d;
        self
    }

    /// Waits `d` for the session daemon before the record
    /// list and its panels say it did not answer (tests).
    pub fn with_service_wait(mut self, d: Duration) -> Self {
        self.service_wait = d;
        self
    }

    /// The chain this instance writes (folder name).
    pub fn chain(&self) -> &str {
        &self.chain
    }

    /// Primary or secondary.
    pub fn instance(&self) -> &Instance {
        &self.instance
    }

    /// The row id of the last record written.
    pub fn last_row_id(&self) -> Option<String> {
        let (seg, line) = self.rec.as_ref()?.log.last_position()?;
        Some(
            RowId {
                chain: self.chain.clone(),
                seg,
                line,
            }
            .to_id(),
        )
    }

    /// Whether this instance runs in the GUI: the session daemon answers
    /// every `ui` call `unsupported` (remote-sessions spec 16.1).
    fn in_gui<H: Host>(&mut self, host: &mut H) -> bool {
        if let Some(g) = self.gui {
            return g;
        }
        let r = call_result::<(), H>(host, "ui.set-status", &wit::set_status("state", None));
        let g = !matches!(&r, Err(e) if e.starts_with("unsupported"));
        self.gui = Some(g);
        g
    }

    /// GUI only: whether `pane` belongs to a session window (its commands
    /// and recordings are the daemon's instance's). A pane the host cannot
    /// describe counts as local: when in doubt, it is logged.
    fn session_pane<H: Host>(&mut self, host: &mut H, pane: u64) -> bool {
        if !self.in_gui(host) {
            return false;
        }
        if let Some(s) = self.session_panes.get(&pane) {
            return *s;
        }
        let s = call_result::<crabitty_plugin_rpc::remote::PaneDetails, H>(
            host,
            crabitty_plugin_rpc::remote::names::SESSIONS_PANE_INFO2,
            &(pane,).to_bytes(),
        )
        .is_ok_and(|d| d.session.is_some());
        self.session_panes.insert(pane, s);
        s
    }

    /// [`Self::session_pane`], asked again when the answer kept is "not a
    /// session pane": a window can be linked to its session after the
    /// host first described its pane, and from then on the pane's
    /// commands and output are the service's to log, not this window's.
    /// Asked at a command's end and at a capture's start, so a command is
    /// never logged by both instances once the window is linked.
    fn session_pane_now<H: Host>(&mut self, host: &mut H, pane: u64) -> bool {
        if self.session_panes.get(&pane) == Some(&false) {
            self.session_panes.remove(&pane);
        }
        self.session_pane(host, pane)
    }

    /// The batch without the events of session panes (GUI only).
    fn local_events<H: Host>(&mut self, host: &mut H, batch: Vec<Event>) -> Vec<Event> {
        if !self.in_gui(host) {
            return batch;
        }
        let mut out = Vec::with_capacity(batch.len());
        for e in batch {
            let pane = match &e {
                Event::PaneOpened(p) => Some(p.id),
                Event::PaneClosed(p)
                | Event::PaneFocused(p)
                | Event::TitleChanged(p, _)
                | Event::CwdChanged(p, _)
                | Event::Output(p, _)
                | Event::Bell(p)
                | Event::Recorded(p, _, _)
                | Event::RecordingChanged(p, _, _, _) => Some(*p),
                Event::CommandFinished(c) => Some(c.pane),
                Event::SettingsChanged | Event::AppearanceChanged(_) | Event::Lost(..) => None,
            };
            let skip = match &e {
                Event::CommandFinished(c) => self.session_pane_now(host, c.pane),
                _ => pane.is_some_and(|p| self.session_pane(host, p)),
            };
            if let Event::PaneClosed(p) = &e {
                self.session_panes.remove(p);
            }
            if !skip {
                out.push(e);
            }
        }
        out
    }

    /// Asks the host to record the panes switched on (the action, a
    /// listed profile) and to stop the others (API 1.1
    /// `terminal2.set-recording`, plugins spec 12.2.1). The host answers
    /// with `recording-changed`, which starts or ends the recording here.
    fn sync_recording<H: Host>(&mut self, host: &mut H) {
        if self.no_terminal2 {
            return;
        }
        let Some(rec) = &self.rec else { return };
        let want: std::collections::BTreeSet<u64> = rec.switched_on().into_iter().collect();
        let on: Vec<u64> = want.difference(&self.requested).copied().collect();
        let off: Vec<u64> = self.requested.difference(&want).copied().collect();
        for (pane, flag) in on
            .iter()
            .map(|p| (*p, true))
            .chain(off.iter().map(|p| (*p, false)))
        {
            match call_result::<(), H>(host, "terminal2.set-recording", &(pane, flag).to_bytes()) {
                Ok(()) => {
                    if flag {
                        self.requested.insert(pane);
                    } else {
                        self.requested.remove(&pane);
                    }
                }
                Err(e) if e.contains("unknown function") => {
                    self.no_terminal2 = true;
                    return;
                }
                Err(e) => {
                    // The pane is gone or recording is not available: do
                    // not ask again for it.
                    Self::log_line(host, 3, &format!("recording pane {pane}: {e}"));
                    if flag {
                        self.requested.insert(pane);
                    } else {
                        self.requested.remove(&pane);
                    }
                }
            }
        }
    }

    /// Overrides the writer settings (tests: small segments, short
    /// intervals).
    pub fn with_log_config(mut self, cfg: LogConfig) -> Self {
        self.log_cfg = Some(cfg);
        self
    }

    /// The recorder, once activated.
    pub fn recorder(&self) -> Option<&Recorder> {
        self.rec.as_ref()
    }

    /// The recorder, to change (tests: write the records held now).
    pub fn recorder_mut(&mut self) -> Option<&mut Recorder> {
        self.rec.as_mut()
    }

    fn log_line<H: Host>(host: &mut H, level: u8, msg: &str) {
        let _ = host.call("log.write", &wit::log_write(level, msg));
    }

    fn settings<H: Host>(host: &mut H) -> Settings {
        match host.call("settings.get-all", &[]) {
            Ok(b) => {
                let mut r = Reader::new(&b);
                let ok = r.result_tag().unwrap_or(false);
                if ok && let Ok(kv) = wit::decode_key_values(&mut r) {
                    return Settings::from_pairs(&kv);
                }
                Self::log_line(host, 3, "settings unavailable; using the defaults");
                Settings::default()
            }
            Err(e) => {
                Self::log_line(
                    host,
                    3,
                    &format!("settings unavailable ({e}); using the defaults"),
                );
                Settings::default()
            }
        }
    }

    fn save_anchor<H: Host>(&mut self, host: &mut H) {
        let Some(rec) = &self.rec else {
            return;
        };
        if let Some(a) = rec.log.last_signed() {
            self.anchor = Some(a);
            // A secondary instance's chain has no anchor in the keyring:
            // the entry belongs to the main chain.
            if self.stored_anchor != Some(a)
                && self.public.is_some()
                && self.instance == Instance::Primary
            {
                keys::store_anchor(&mut RpcSecrets(host), keys::ANCHOR_V2_NAME, a.0, &a.1);
                self.stored_anchor = Some(a);
            }
        }
    }

    fn status<H: Host>(&self, host: &mut H) {
        let Some(rec) = &self.rec else {
            let _ = host.call("ui.set-status", &wit::set_status("state", None));
            return;
        };
        // The icon where the person chose icons (API 1.7), before the
        // status it belongs to: the item then shows in its icon form from
        // its first moment, not as words that turn into an icon. A host
        // that does not have the call answers `failed`: the words stay.
        let (icon, short) = state_with(rec, self.asker.count()).icon();
        let _ = host.call(
            STATUS_ICON_CALL,
            &wit::set_status_icon("state", Some(icon), short),
        );
        let st = status_with(rec, self.asker.count());
        let _ = host.call("ui.set-status", &wit::set_status("state", Some(&st)));
    }

    fn activate<H: Host>(&mut self, host: &mut H) -> Result<(), String> {
        if self.rec.is_some() {
            return Ok(());
        }
        // Which host this is, asked once (the probe clears the status
        // segment, which is set at the end).
        let gui = self.in_gui(host);
        let settings = Self::settings(host);
        let key = keys::load_or_create(&mut RpcSecrets(host));
        if let KeyState::Unavailable(why) = &key {
            Self::log_line(host, 3, &format!("checkpoints will be unsigned: {why}"));
        }
        // Who and where: from the host when it says (API 1.3); an older
        // host is told apart by its `ui` answers.
        let asked = runinfo::asked(host);
        self.capture = asked.is_some();
        let mut info = asked
            .as_ref()
            .map_or_else(runinfo::local, runinfo::from_details);
        if asked.is_none() {
            info.host_kind = if gui { HostKind::Gui } else { HostKind::Daemon };
        }
        let now = SystemClock::default().now_ms();
        let opened = folder::open(&self.data, &info.run, now)
            .map_err(|e| format!("Could not open the audit log folder: {e}"))?;
        self.instance = opened.instance.clone();
        self.chain = opened.chain.clone();
        let primary = self.instance == Instance::Primary;
        self.stored_anchor = if key.signer().is_some() && primary {
            keys::load_anchor(&mut RpcSecrets(host), keys::ANCHOR_V2_NAME)
        } else {
            None
        };
        self.anchor_v1 = if key.signer().is_some() {
            keys::load_anchor(&mut RpcSecrets(host), keys::ANCHOR_NAME)
        } else {
            None
        };
        self.anchor = self.stored_anchor;
        self.foreign_v1 = None;
        let signer = key.signer();
        self.public = signer.as_ref().map(chain::Signer::public_hex);
        let mut cfg = self.log_cfg.clone().unwrap_or_default();
        if self.log_cfg.is_none() {
            cfg.segment_max = settings.segment_max_mb << 20;
        }
        cfg.retention_days = settings.retention_days;
        cfg.version = record::V2;
        let recs = DirStore::new(self.data.join(folder::RECORDINGS))
            .map_err(|e| format!("Could not open the recordings folder: {e}"))?;
        let (mut log, recovery) = AuditLog::open_with(
            Box::new(opened.store),
            Box::new(SystemClock::default()),
            cfg,
            signer,
            &opened.link,
        )
        .map_err(|e| format!("Could not open the audit log: {e}"))?;
        if let Some(sealed) = opened.sealed {
            log.set_sealed(Box::new(sealed));
        }
        self.lock = Some(opened.lock);
        let mut rec = Recorder::new(
            log,
            Box::new(recs),
            Box::new(SystemClock::default()),
            settings,
        );
        rec.set_identity(recorder::identity(&info, &self.instance));
        rec.start(&self.api, &recovery, &key);
        for r in rec.rejected() {
            Self::log_line(
                host,
                3,
                &format!("redaction pattern {} refused: {}", r.index + 1, r.reason),
            );
        }
        if let Some(why) = rec.unsigned_reason() {
            self.key_tried = Some(Instant::now());
            if !self.told_unsigned {
                self.told_unsigned = true;
                let _ = host.call(
                    "ui.notify",
                    &wit::notify("Audit log", &unsigned_notice(why)),
                );
            }
        }
        if self.capture {
            self.attach_output(host, &mut rec);
        }
        // The history reads stored output with the key the recorder
        // writes with, else the one the keyring holds (output sealed
        // before encryption was switched off stays readable).
        self.out_reader.set_key(rec.output_key());
        if !self.out_reader.has_key()
            && rec.output_store().is_some()
            && let Some(k) = okey::load(&mut RpcSecrets(host))
        {
            self.out_reader.set_key(Some(&k));
        }
        self.rec = Some(rec);
        self.asked_capture = None;
        self.apply_capture(host);
        self.trim_secondaries(now);
        let bits =
            wit::kinds::PANES | wit::kinds::COMMANDS | wit::kinds::RECORDING | wit::kinds::SETTINGS;
        if let Err(e) = call_result::<(), H>(host, "events.subscribe", &wit::subscribe(bits)) {
            Self::log_line(host, 4, &format!("could not subscribe to events: {e}"));
        }
        // API 1.1: resize events of recordings and losses with their reason.
        let k2 = crabitty_plugin_rpc::remote::Kinds2(
            crabitty_plugin_rpc::remote::Kinds2::RECORDING_RESIZED
                | crabitty_plugin_rpc::remote::Kinds2::DETAILED_LOSS,
        );
        if let Err(e) = call_result::<(), H>(
            host,
            "terminal2.subscribe",
            &(k2, None::<Vec<u64>>).to_bytes(),
        ) {
            Self::log_line(
                host,
                3,
                &format!("API 1.1 terminal events unavailable: {e}"),
            );
        }
        if let Err(e) = call_result::<u64, H>(host, "timers.start", &wit::timer_start(30_000, true))
        {
            Self::log_line(
                host,
                2,
                &format!("no timer ({e}); checkpoints follow the event batches only"),
            );
        }
        self.save_anchor(host);
        self.status(host);
        Ok(())
    }

    /// The output key as the settings want it: `(key, why there is none)`.
    fn output_key<H: Host>(
        host: &mut H,
        settings: &Settings,
    ) -> (Option<OutputKey>, Option<String>) {
        if !settings.output_encrypt {
            return (None, None);
        }
        match okey::load_or_create(&mut RpcSecrets(host)) {
            // A key that seals and opens here (the cryptography runs in
            // this plugin's sandbox), else output is stored unencrypted.
            okey::KeyState::Ready(k) if k.works() => (Some(k), None),
            okey::KeyState::Ready(_) => {
                let why = "encryption does not work in this process".to_owned();
                Self::log_line(host, 4, &format!("stored output is not encrypted: {why}"));
                (None, Some(why))
            }
            okey::KeyState::Unavailable(why) => {
                Self::log_line(host, 3, &format!("stored output is not encrypted: {why}"));
                (None, Some(why))
            }
        }
    }

    /// Opens this instance's output folder (`out/`, or `out@<run>/` for
    /// a secondary) and attaches it: crash leftovers are dealt with then.
    fn attach_output<H: Host>(&mut self, host: &mut H, rec: &mut Recorder) {
        let name = outstore::folder_for(&self.chain);
        let dir = self.data.join(&name);
        let opened = DirStore::new(&dir).and_then(|files| {
            let spool = DirStore::new(dir.join(outstore::SPOOL))?;
            Ok((files, spool))
        });
        let (files, spool) = match opened {
            Ok(x) => x,
            Err(e) => {
                Self::log_line(host, 4, &format!("output is not stored: {e}"));
                return;
            }
        };
        // The chain id names the frames' chain in their files' headers:
        // the chain record's, else the newest file's, else a new one.
        let id = rec
            .log
            .chain_id()
            .map(str::to_owned)
            .or_else(|| {
                let fs = outstore::files(&files).ok()?;
                let (n, _) = fs.last()?;
                let h = files
                    .read_at(&n.file(), 0, frames::FILE_HEADER as u64)
                    .ok()?;
                frames::parse_file_header(&h).ok()
            })
            .unwrap_or_else(runinfo::random_id);
        match OutStore::open(Box::new(files), Box::new(spool), &id) {
            Ok(store) => {
                let (key, why) = Self::output_key(host, rec.settings());
                if why.is_some() {
                    self.okey_tried = Some(Instant::now());
                }
                rec.attach_output(store, key, why);
            }
            Err(e) => Self::log_line(host, 4, &format!("output is not stored: {e}")),
        }
    }

    /// Asks the host to capture output as the settings say (API 1.3
    /// `capture.set-capture`), when that changed since the last ask. Its
    /// answer decides whether output is stored.
    fn apply_capture<H: Host>(&mut self, host: &mut H) {
        if !self.capture {
            return;
        }
        let Some(rec) = &self.rec else { return };
        if rec.output_store().is_none() {
            return;
        }
        let s = rec.settings();
        let want = s.capture_wanted().then(|| {
            let (head, tail) = s.head_tail();
            crabitty_plugin_rpc::capture::CaptureOptions {
                head_bytes: head,
                tail_bytes: tail,
                fullscreen: if s.output_fullscreen == "keep" {
                    crabitty_plugin_rpc::capture::FullscreenMode::Keep
                } else {
                    crabitty_plugin_rpc::capture::FullscreenMode::Marker
                },
                unmarked: s.output_unmarked,
            }
        });
        if self.asked_capture == Some(want) {
            return;
        }
        self.asked_capture = Some(want);
        let (on, opts) = match want {
            Some(o) => (true, o),
            None => (
                false,
                crabitty_plugin_rpc::capture::CaptureOptions {
                    head_bytes: 0,
                    tail_bytes: 0,
                    fullscreen: crabitty_plugin_rpc::capture::FullscreenMode::Marker,
                    unmarked: false,
                },
            ),
        };
        let r = call_result::<(), H>(
            host,
            crabitty_plugin_rpc::capture::names::SET_CAPTURE,
            &(on, opts).to_bytes(),
        );
        let active = on && r.is_ok();
        if let Err(e) = &r {
            Self::log_line(host, 3, &format!("output is not stored: {e}"));
        }
        if let Some(rec) = &mut self.rec {
            rec.set_capture_active(active);
        }
    }

    /// The primary's pass over secondary instances that have ended (their
    /// chain folder's lock can be taken): their output folder follows the
    /// output age and budget, their chain the log age (whole, once its
    /// newest segment is past the days, as nothing is appended to it any
    /// more). Each removal is named in a record of this chain, synced,
    /// before the files go. A folder whose writer lives is never touched.
    pub fn trim_secondaries(&mut self, now_ms: u64) {
        if self.instance != Instance::Primary {
            return;
        }
        let Some(rec) = &mut self.rec else { return };
        let Ok(ended) = folder::ended_secondaries(&self.data, &self.chain) else {
            return;
        };
        let s = rec.settings().clone();
        for (name, lock) in ended {
            let run = name.trim_start_matches("log2@");
            let out_name = format!("{}@{run}", outstore::OUT);
            let out_dir = self.data.join(&out_name);
            if out_dir.is_dir() {
                trim_ended_output(rec, &out_dir, &out_name, &s, now_ms);
            }
            let dir = self.data.join(&name);
            if let Ok(st) = DirStore::open_existing(&dir)
                && crate::log::sealed_all_expired(&st, s.retention_days, now_ms).unwrap_or(false)
            {
                let n = crate::log::segments(&st).map_or(0, |v| v.len() as u64);
                let (seq, hash) = crate::log::last_record(&st)
                    .ok()
                    .flatten()
                    .map_or((0, chain::hex(&[0; 32])), |(r, h)| (r.seq, chain::hex(&h)));
                let b = record::body2::retention(seq, &hash, n, s.retention_days, Some(&name));
                if rec.record_synced(&b).is_ok() {
                    let _ = folder::remove_chain_folder(&dir);
                }
            }
            drop(lock);
        }
    }

    /// Encryption is on and there is no output key: tries the keyring
    /// again, at most as often as for the signing key; from the first
    /// success new frames are sealed.
    fn retry_output_key<H: Host>(&mut self, host: &mut H) {
        let Some(rec) = &self.rec else { return };
        if rec.output_store().is_none()
            || !rec.settings().output_encrypt
            || rec.output_key().is_some()
        {
            return;
        }
        if self
            .okey_tried
            .is_some_and(|t| t.elapsed() < self.key_retry)
        {
            return;
        }
        self.okey_tried = Some(Instant::now());
        let settings = rec.settings().clone();
        let (key, why) = Self::output_key(host, &settings);
        if key.is_some() {
            Self::log_line(
                host,
                2,
                "the keyring answers again: stored output is encrypted",
            );
        }
        let changed = key.is_some();
        self.out_reader.set_key(key.as_ref());
        if let Some(rec) = &mut self.rec {
            rec.set_output_key(key, why);
        }
        if changed {
            self.status(host);
        }
    }

    /// While signing is unavailable: tries the keyring again, at most
    /// every [`Service::with_key_retry`] (30 s); when it answers, signing
    /// resumes with a `key` record and a signed checkpoint.
    fn retry_signing<H: Host>(&mut self, host: &mut H) {
        let Some(rec) = &self.rec else { return };
        if rec.unsigned_reason().is_none() {
            return;
        }
        if self.key_tried.is_some_and(|t| t.elapsed() < self.key_retry) {
            return;
        }
        self.key_tried = Some(Instant::now());
        let key = keys::load_or_create(&mut RpcSecrets(host));
        let Some(signer) = key.signer() else { return };
        let public = signer.public_hex();
        let Some(rec) = &mut self.rec else { return };
        match rec.resume_signing(signer) {
            Ok(()) => {
                self.public = Some(public);
                if self.instance == Instance::Primary {
                    self.stored_anchor =
                        keys::load_anchor(&mut RpcSecrets(host), keys::ANCHOR_V2_NAME);
                }
                self.anchor_v1 = keys::load_anchor(&mut RpcSecrets(host), keys::ANCHOR_NAME);
                Self::log_line(host, 2, "the keyring answers again: checkpoints are signed");
                self.save_anchor(host);
                self.status(host);
            }
            Err(e) => Self::log_line(host, 3, &format!("could not resume signing: {e}")),
        }
    }

    /// Ends the session because the host deactivated the plugin (the
    /// user switched it off, or a host that deactivates every plugin
    /// before it quits): `session end` and the `plugin-disabled` gap.
    pub fn deactivate<H: Host>(&mut self, host: &mut H) {
        if let Some(rec) = &mut self.rec {
            let _ = rec.end(&self.api, true);
        }
        self.held_written(host);
        self.save_anchor(host);
        self.rec = None;
        self.lock = None;
    }

    /// Ends the session because the host is quitting: it sent `Shutdown`
    /// without deactivating the plugin first. `session end` only: a quit
    /// is not a gap.
    pub fn quit<H: Host>(&mut self, host: &mut H) {
        if let Some(rec) = &mut self.rec {
            let _ = rec.end(&self.api, false);
        }
        self.held_written(host);
        self.save_anchor(host);
        self.rec = None;
        self.lock = None;
    }

    /// Ends the session without a host (the channel is gone).
    pub fn close_without_host(&mut self) {
        if let Some(rec) = &mut self.rec {
            let _ = rec.end(&self.api, true);
        }
        self.rec = None;
        self.lock = None;
    }

    fn local(&mut self) -> LocalTime {
        self.local.get_or_insert_with(LocalTime::system).clone()
    }

    /// Uses `local` for times (tests).
    pub fn with_local_time(mut self, local: LocalTime) -> Self {
        self.local = Some(local);
        self
    }

    /// The number of records kept, when it is known without reading
    /// much: from the first record of the oldest segment (cached) to the
    /// last one written.
    fn records_kept(&mut self) -> Option<u64> {
        let rec = self.rec.as_ref()?;
        let store = rec.log.store();
        let oldest = crate::log::segments(store).ok()?.into_iter().next()?;
        let first = if oldest.index == 0 {
            0
        } else if let Some(f) = self.first_seqs.get(&oldest.index) {
            *f
        } else {
            let data = store.read(&oldest.file()).ok()?;
            let line = data.split(|&b| b == b'\n').next()?;
            let f = record::parse_line(line).ok()?.seq;
            self.first_seqs.insert(oldest.index, f);
            f
        };
        Some(rec.log.next_seq().saturating_sub(first))
    }

    /// Where the sealed log's foreign branches are (verified once per
    /// activation, bounded like the link at the first start).
    fn foreign_v1(&mut self) -> Vec<(Place, Place)> {
        if let Some(f) = &self.foreign_v1 {
            return f.clone();
        }
        let found = pager::foreign_of_v1(&self.data);
        self.foreign_v1 = Some(found.clone());
        found
    }

    /// Whether the record list shows the session daemon's
    /// records too: this window process has a session pane.
    fn with_service<H: Host>(&mut self, host: &mut H) -> bool {
        if !self.in_gui(host) {
            return false;
        }
        if self.session_panes.values().any(|s| *s) {
            return true;
        }
        // A pane first seen before its window was linked to its session
        // was answered "not a session pane": asked again (the newest 64).
        let again: Vec<u64> = self
            .session_panes
            .iter()
            .filter(|(_, s)| !**s)
            .map(|(p, _)| *p)
            .rev()
            .take(64)
            .collect();
        for pane in again {
            let s = call_result::<crabitty_plugin_rpc::remote::PaneDetails, H>(
                host,
                crabitty_plugin_rpc::remote::names::SESSIONS_PANE_INFO2,
                &(pane,).to_bytes(),
            )
            .is_ok_and(|d| d.session.is_some());
            if s {
                self.session_panes.insert(pane, true);
                return true;
            }
        }
        false
    }

    /// GUI only: asks the session daemon which of this window
    /// process's session panes it records, however they were switched on,
    /// so that the status item counts them (at most every few seconds; see
    /// [`crate::winrec::Asker::poll`]).
    fn poll_service_recordings<H: Host>(&mut self, host: &mut H) {
        if !self.in_gui(host) {
            return;
        }
        let panes: Vec<u64> = self
            .session_panes
            .iter()
            .filter(|(_, s)| **s)
            .map(|(p, _)| *p)
            .take(crate::winrec::MAX_ASK)
            .collect();
        let places: Vec<(u64, crabitty_plugin_rpc::place::ServicePane)> = panes
            .into_iter()
            .filter_map(|p| match crate::winrec::place_of(host, p) {
                crate::winrec::Where::Session(s) => Some((p, s)),
                _ => None,
            })
            .collect();
        if self.asker.poll(host, &places) {
            self.status(host);
        }
    }

    /// Reads the page on top of [`Self::pages`]: its rows, newest first,
    /// with the line about the service's part first when there is one, and
    /// the number of rows of the logs among them.
    fn read_page<H: Host>(&mut self, host: &mut H, now: u64) -> (Vec<ListRow>, usize) {
        let local = self.local();
        let foreign = self.foreign_v1();
        self.older = None;
        if self.pages.last().is_some_and(|p| p.service.is_some()) {
            self.audit();
        }
        let Some(rec) = &self.rec else {
            return (Vec::new(), 0);
        };
        let Some(start) = self.pages.last().cloned() else {
            return (Vec::new(), 0);
        };
        let names = folder::chains(&self.data).unwrap_or_default();
        let stores: Vec<(String, DirStore)> = names
            .into_iter()
            .filter_map(|n| {
                let st = DirStore::open_existing(&self.data.join(&n)).ok()?;
                Some((n, st))
            })
            .collect();
        let chains: Vec<pager::Chain<'_>> = stores
            .iter()
            .map(|(n, st)| pager::Chain {
                name: n,
                store: st,
                foreign: if n == folder::V1_CHAIN {
                    foreign.as_slice()
                } else {
                    &[]
                },
            })
            .collect();
        let view = View {
            filter: &self.filter,
            local: &local,
            now,
            running: rec.started_seq().map(|s| (self.chain.as_str(), s)),
        };
        let fetch_own = |c: Option<&Cursor>| match pager::page(&chains, c, &view, PAGE_ROWS) {
            Ok(p) => Fetch::Got(p.times.into_iter().zip(p.rows).collect(), p.next),
            Err(e) => Fetch::Failed(e.to_string()),
        };
        let mut own = start.own.clone();
        let wait = self.service_wait;
        let give_up = self.list_wait.is_some_and(|t| t.elapsed() >= wait);
        let (rows, state, service) = match start.service.clone() {
            None => {
                let mut none = Part::<String> {
                    done: true,
                    ..Part::default()
                };
                let (rows, _) = records::merge(&mut own, &mut none, PAGE_ROWS, fetch_own, |_| {
                    Fetch::Got(Vec::new(), None)
                });
                (rows, OtherState::Done, None)
            }
            Some(mut svc) => {
                let filter = self.filter.clone();
                let Some(audit) = self.audit.as_mut() else {
                    return (Vec::new(), 0);
                };
                let badge = history::log_badge(crate::remote::SERVICE);
                let (rows, state) = audit.with_api(host, |api, h| {
                    let fetch_service = |c: Option<&String>| match api.records(
                        h,
                        crate::remote::SERVICE,
                        &filter,
                        c.map(String::as_str),
                        PAGE_ROWS,
                    ) {
                        crate::remote::Got::Loading if give_up => {
                            Fetch::Failed(SERVICE_NO_ANSWER.to_owned())
                        }
                        crate::remote::Got::Loading => Fetch::Loading,
                        crate::remote::Got::Ready(Ok(p)) => Fetch::Got(
                            p.rows
                                .into_iter()
                                .map(|x| {
                                    let mut row = x.row;
                                    row.id = format!("{SERVICE_ROW}{}", row.id);
                                    row.badges.insert(0, badge.clone());
                                    row.group = Some(local.day(x.at, now));
                                    (x.at, row)
                                })
                                .collect(),
                            p.next,
                        ),
                        crate::remote::Got::Ready(Err(s)) => Fetch::Failed(s),
                    };
                    records::merge(&mut own, &mut svc, PAGE_ROWS, fetch_own, fetch_service)
                });
                (rows, state, Some(svc))
            }
        };
        // A service that cannot be read has nothing more to page through.
        let more = own.more()
            || (!matches!(state, OtherState::Failed(_))
                && service.as_ref().is_some_and(|s| s.more()));
        let mut shown: Vec<ListRow> = Vec::with_capacity(rows.len() + 1);
        match &state {
            OtherState::Done => self.list_wait = None,
            OtherState::Loading => {
                self.list_wait.get_or_insert_with(Instant::now);
                shown.push(ListRow {
                    id: SERVICE_STATE_ROW.into(),
                    title: SERVICE_LOADING.into(),
                    detail: None,
                    group: None,
                    badges: Vec::new(),
                    tone: Tone::Normal,
                });
            }
            OtherState::Failed(why) => {
                self.list_wait = None;
                shown.push(ListRow {
                    id: SERVICE_STATE_ROW.into(),
                    title: SERVICE_NOT_SHOWN.into(),
                    detail: Some(record::clip(why, 512)),
                    group: None,
                    badges: Vec::new(),
                    tone: Tone::Warning,
                });
            }
        }
        let n = rows.len();
        shown.extend(rows.into_iter().map(|(_, r)| r));
        // While the service's part loads, the page is not final: no older
        // page yet.
        if state != OtherState::Loading && more {
            self.older = Some(PageStart {
                own,
                service: if matches!(state, OtherState::Failed(_)) {
                    start.service
                } else {
                    service
                },
                rows_before: 0,
            });
        }
        (shown, n)
    }

    /// The newest page.
    fn show_list<H: Host>(&mut self, host: &mut H) {
        let service = self.with_service(host);
        if service && let Some(a) = &mut self.audit {
            // The service's newest rows: asked again.
            a.api().forget(crate::remote::SERVICE);
        }
        self.list_wait = None;
        self.pages = vec![PageStart::newest(service)];
        self.show_page(host);
    }

    fn show_page<H: Host>(&mut self, host: &mut H) {
        let now = SystemClock::default().now_ms();
        let (rows, n) = self.read_page(host, now);
        let before = self.pages.last().map_or(0, |p| p.rows_before);
        let kept = if self.filter.selects() {
            None
        } else {
            self.records_kept()
        };
        let title = list_title(before, n, self.filter.selects(), kept);
        let mut buttons = vec![
            Button::new("filter", "Filter\u{2026}"),
            Button::new("verify", "Verify"),
            Button::new("export", "Export\u{2026}"),
            Button::new("export-output", "Export with output\u{2026}"),
            Button::new("refresh", "Refresh"),
        ];
        if self.pages.len() > 1 {
            buttons.push(Button::new("newer", "Newer"));
        }
        if self.older.is_some() {
            buttons.push(Button::new("older", "Older"));
        }
        let args = wit::show_list_panel(
            "log",
            &title,
            &rows,
            &[Button::new("details", "Details")],
            &buttons,
        );
        if let Err(e) = call_result::<(), H>(host, "ui.show-list-panel", &args) {
            Self::log_line(host, 3, &format!("could not show the list: {e}"));
        }
        self.list_open = true;
        self.shown = n;
    }

    /// The next older page.
    fn show_older<H: Host>(&mut self, host: &mut H) {
        let Some(mut start) = self.older.take() else {
            return self.show_page(host);
        };
        start.rows_before = self.pages.last().map_or(0, |p| p.rows_before) + self.shown;
        if self.pages.len() >= 10_000 {
            self.pages.remove(1);
        }
        self.pages.push(start);
        self.list_wait = None;
        self.show_page(host);
    }

    /// The page before.
    fn show_newer<H: Host>(&mut self, host: &mut H) {
        if self.pages.len() > 1 {
            self.pages.pop();
        }
        self.list_wait = None;
        self.show_page(host);
    }

    fn show_filter<H: Host>(&mut self, host: &mut H, errors: &BTreeMap<&str, String>) {
        let local = self.local();
        let zone = if local.known() { "local time" } else { "UTC" };
        let f = &self.filter;
        let field = |id: &str, label: &str, help: &str, kind: FieldKind, value: String| Field {
            id: id.into(),
            label: label.into(),
            help: Some(help.into()),
            kind,
            value,
            error: errors.get(id).cloned(),
        };
        let fields = vec![
            field(
                "from",
                "From",
                &format!(
                    "A date such as 2026-11-20, or a date and time such as 2026-11-20 13:00, in {zone}. Leave empty for no limit."
                ),
                FieldKind::Text(false),
                f.from.map(|t| local.input(t)).unwrap_or_default(),
            ),
            field(
                "to",
                "To",
                &format!("Up to and including this day or minute, in {zone}."),
                FieldKind::Text(false),
                f.to.map(|t| local.input(t.saturating_sub(60_000)))
                    .unwrap_or_default(),
            ),
            field(
                "exit",
                "Exit status",
                "Applies to commands only",
                FieldKind::Choice(vec![
                    ("any".into(), "Any".into()),
                    ("ok".into(), "Succeeded".into()),
                    ("failed".into(), "Failed".into()),
                ]),
                if f.exit.is_empty() {
                    "any".into()
                } else {
                    f.exit.clone()
                },
            ),
            field(
                "pane",
                "Pane",
                "A pane number. Leave empty for all panes.",
                FieldKind::Text(false),
                f.pane.map(|p| p.to_string()).unwrap_or_default(),
            ),
            field(
                "text",
                "Text",
                "Looks in the command, its folder and the notes about gaps",
                FieldKind::Text(false),
                f.text.clone(),
            ),
            field(
                "checkpoints",
                "Show checkpoints",
                "Also list the checkpoints and the start of each log file",
                FieldKind::Toggle,
                f.checkpoints.to_string(),
            ),
            field(
                "housekeeping",
                "Show housekeeping",
                "List every start, stop, settings change and pane on its own row instead of one row per run",
                FieldKind::Toggle,
                f.housekeeping.to_string(),
            ),
        ];
        let args = wit::show_form_panel(
            "filter",
            "Filter the audit log",
            &fields,
            &[Button::new("apply", "Apply"), Button::new("reset", "Reset")],
        );
        let _ = call_result::<(), H>(host, "ui.show-form-panel", &args);
    }

    fn apply_filter<H: Host>(&mut self, host: &mut H, values: &[(String, String)]) {
        let local = self.local();
        let get = |k: &str| {
            values
                .iter()
                .find(|(a, _)| a == k)
                .map_or("", |(_, b)| b.as_str())
                .trim()
                .to_owned()
        };
        let mut errors = BTreeMap::new();
        let mut f = Filter::default();
        const BAD_TIME: &str =
            "Use a date such as 2026-11-20 or a date and time such as 2026-11-20 13:00";
        let from = get("from");
        if !from.is_empty() {
            match parse_time(&from, false) {
                Some(t) => f.from = Some(local.to_utc(t)),
                None => {
                    errors.insert("from", BAD_TIME.to_owned());
                }
            }
        }
        let to = get("to");
        if !to.is_empty() {
            match parse_time(&to, true) {
                Some(t) => f.to = Some(local.to_utc(t)),
                None => {
                    errors.insert("to", BAD_TIME.to_owned());
                }
            }
        }
        f.exit = match get("exit").as_str() {
            "ok" => "ok".into(),
            "failed" => "failed".into(),
            _ => String::new(),
        };
        let pane = get("pane");
        if !pane.is_empty() {
            match pane.parse() {
                Ok(p) => f.pane = Some(p),
                Err(_) => {
                    errors.insert("pane", "Enter a pane number, such as 3".to_owned());
                }
            }
        }
        f.text = record::clip(&get("text"), 256);
        f.checkpoints = get("checkpoints") == "true";
        f.housekeeping = get("housekeeping") == "true";
        if errors.is_empty() {
            self.filter = f;
            let _ = host.call("ui.close-panel", &"filter".to_owned().to_bytes());
            self.show_list(host);
        } else {
            self.show_filter(host, &errors);
        }
    }

    fn gone(&self, folder: &std::path::Path) -> String {
        let days = self
            .rec
            .as_ref()
            .map_or(crate::log::RETENTION_DAYS, |r| r.settings().retention_days);
        format!(
            "This record is no longer in the log. Old log files are removed after {}.\n\nLog folder: {}",
            match days {
                1 => "1 day".to_owned(),
                d => format!("{d} days"),
            },
            folder.display()
        )
    }

    /// The details view of the record a row id names (its position).
    pub fn details_text(&mut self, id: &str) -> String {
        let local = self.local();
        let now = SystemClock::default().now_ms();
        if self.rec.is_none() {
            return "The audit log is not running.".into();
        }
        let Some(at) = RowId::parse(id) else {
            return "This row does not name a record of the log.".into();
        };
        let folder = self.data.join(&at.chain);
        let Ok(store) = DirStore::open_existing(&folder) else {
            return self.gone(&folder);
        };
        let segs = crate::log::segments(&store).unwrap_or_default();
        let Some(s) = segs.iter().find(|s| s.index == at.seg) else {
            return self.gone(&folder);
        };
        let open = at.chain == self.chain && segs.last().is_some_and(|l| l.index == s.index);
        let Ok(data) = store.read(&s.file()) else {
            return self.gone(&folder);
        };
        // Complete lines only: a torn end is not a record.
        let complete = data.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        let lines: Vec<&[u8]> = data[..complete].split(|&b| b == b'\n').collect();
        let i = (at.line - 1) as usize;
        let Some(l) = lines.get(i).filter(|_| i + 1 < lines.len()) else {
            return self.gone(&folder);
        };
        let Ok(r) = record::parse_line(l) else {
            return format!(
                "This line of the log cannot be read as a record.\n\nFile: {}, line {}",
                folder.join(s.file()).display(),
                at.line
            );
        };
        let foreign = at.chain == folder::V1_CHAIN && {
            let spans = self.foreign_v1();
            let key = (s.file(), at.line);
            spans.iter().any(|(a, b)| {
                (a.segment.as_str(), a.line as u64) <= (key.0.as_str(), key.1)
                    && (key.0.as_str(), key.1) <= (b.segment.as_str(), b.line as u64)
            })
        };
        let prev = (r.kind == "settings")
            .then(|| {
                lines[..i]
                    .iter()
                    .rev()
                    .find_map(|l| record::parse_line(l).ok().filter(|p| p.kind == "settings"))
            })
            .flatten();
        let covered = if record::is_signed(&r.kind) {
            Coverage::Itself(r.str("sig").is_some())
        } else {
            lines[i + 1..]
                .iter()
                .filter_map(|l| record::parse_line(l).ok())
                .find(|n| record::is_signed(&n.kind))
                .map_or(Coverage::NotYet(open), |n| {
                    Coverage::By(n.str("sig").is_some(), n.t)
                })
        };
        let file = folder.join(s.file());
        let remote = remote_near(&r, &lines[..lines.len() - 1], i);
        let mut text = details(&Located {
            r: &r,
            line: l,
            prev: prev.as_ref(),
            covered,
            file: &file.display().to_string(),
            line_no: i + 1,
            folder: &folder.display().to_string(),
            local: &local,
            now,
            checked: None,
            via: remote.as_ref().map(|x| &x.via),
        });
        if foreign && let Some(end) = text.find('\n') {
            text.insert_str(end + 1, &format!("{}.\n", pager::FOREIGN));
        }
        text
    }

    fn show_details<H: Host>(&mut self, host: &mut H, id: &str) {
        if id == SERVICE_STATE_ROW {
            return;
        }
        if let Some(row) = id.strip_prefix(SERVICE_ROW) {
            self.detail_wait = Some((Instant::now(), row.to_owned()));
            return self.show_service_details(host);
        }
        self.detail_wait = None;
        let text = self.details_text(id);
        self.show_detail_text(host, &text);
    }

    fn show_detail_text<H: Host>(&mut self, host: &mut H, text: &str) {
        let args = wit::show_text_panel("detail", "Record details", text, &[]);
        let _ = call_result::<(), H>(host, "ui.show-text-panel", &args);
    }

    /// The details of the session daemon's row the details
    /// panel waits for: asked over the `audit` channel, shown when they
    /// come.
    fn show_service_details<H: Host>(&mut self, host: &mut H) {
        let Some((since, row)) = self.detail_wait.clone() else {
            return;
        };
        let local = self.local();
        let now = SystemClock::default().now_ms();
        let got = self.with_query_api(host, |api, h| {
            api.record_details(h, crate::remote::SERVICE, &row)
        });
        let (text, waiting) = match got {
            crate::remote::Got::Loading if since.elapsed() < self.service_wait => (
                "Loading this record from the session daemon\u{2026}".to_owned(),
                true,
            ),
            crate::remote::Got::Loading => (
                format!("This record could not be read. {SERVICE_NO_ANSWER}"),
                false,
            ),
            crate::remote::Got::Ready(Ok((d, checked))) => {
                (service_details_text(&d, &checked, &local, now), false)
            }
            crate::remote::Got::Ready(Err(why)) => {
                (format!("This record could not be read. {why}"), false)
            }
        };
        if !waiting {
            self.detail_wait = None;
        }
        self.show_detail_text(host, &text);
    }

    /// Verifies the log (after a fresh checkpoint) against the own key
    /// and the anchor; returns the report text.
    pub fn verify_text<H: Host>(&mut self, host: &mut H) -> String {
        let Some(rec) = &mut self.rec else {
            return "The audit log is not running.".into();
        };
        let _ = rec.log.checkpoint("verify");
        let key = self.public.as_deref().and_then(chain::unhex::<32>);
        let (own, anchor, anchor_v1) = (self.chain.clone(), self.anchor, self.anchor_v1);
        let opts_for = |name: &str| Options {
            expected_key: key,
            anchor: if name == own {
                anchor
            } else if name == folder::V1_CHAIN {
                anchor_v1
            } else {
                None
            },
            require_signed: false,
        };
        let report = verify::verify_folder(&self.data, &opts_for);
        self.save_anchor(host);
        let local = self.local();
        let mut text = match &report {
            Ok(r) => folder_summary_at(r, &local),
            Err(e) => format!("Could not read the log: {e}\n"),
        };
        text.push('\n');
        match &self.public {
            Some(k) => text.push_str(&format!(
                "This installation's public key:\n{k}\nCompare it with a copy you saved somewhere else.\n"
            )),
            None => text.push_str(
                "There is no signing key because the keyring could not be reached, so checkpoints are not signed.\n",
            ),
        }
        if let Ok(r) = &report {
            text.push_str("\nTechnical report\n");
            text.push_str(&r.to_string());
            if let Some((s, h)) = self.anchor {
                text.push_str(&format!(
                    "anchor kept in the keyring: {s}:{}\n",
                    chain::hex(&h)
                ));
            }
        }
        text
    }

    fn show_verify<H: Host>(&mut self, host: &mut H) {
        let text = self.verify_text(host);
        if self.with_service(host) {
            // The service's log is checked again each time.
            if let Some(a) = &mut self.audit {
                a.api().forget(crate::remote::SERVICE);
            }
            self.verify_wait = Some((Instant::now(), text));
            self.show_service_verify(host);
        } else {
            self.verify_wait = None;
            let args = wit::show_text_panel("verify", "Audit log check", &text, &[]);
            let _ = call_result::<(), H>(host, "ui.show-text-panel", &args);
        }
        self.status(host);
    }

    /// The check panel with the session daemon's part: its
    /// check as it says it, or that it is still checking, or why not.
    fn show_service_verify<H: Host>(&mut self, host: &mut H) {
        let Some((since, own)) = self.verify_wait.clone() else {
            return;
        };
        let got = self.with_query_api(host, |api, h| api.verify(h, crate::remote::SERVICE));
        let (part, done) = match got {
            crate::remote::Got::Loading if since.elapsed() < self.service_wait => {
                ("Checking\u{2026}\n".to_owned(), false)
            }
            crate::remote::Got::Loading => (format!("{SERVICE_NO_ANSWER}\n"), true),
            crate::remote::Got::Ready(Ok(v)) => (format!("{}\n", v.text.trim_end()), true),
            crate::remote::Got::Ready(Err(why)) => {
                (format!("It could not be checked. {why}\n"), true)
            }
        };
        if done {
            self.verify_wait = None;
        }
        let text = with_service_check(&own, &part);
        let args = wit::show_text_panel("verify", "Audit log check", &text, &[]);
        let _ = call_result::<(), H>(host, "ui.show-text-panel", &args);
    }

    fn ask_file<H: Host>(&mut self, host: &mut H, what: Pending) {
        let (title, name) = match what {
            Pending::Export => ("Export the audit log", "audit-log.jsonl"),
            Pending::ExportOutput => (
                "Export the audit log with stored output (at most 64 MiB; the output is written unencrypted)",
                "audit-log-with-output.jsonl",
            ),
            Pending::PublicKey => (
                "Save the audit log's public key",
                "audit-log-public-key.txt",
            ),
        };
        match call_result::<u64, H>(host, "ui.choose-file", &wit::choose_file_save(title, name)) {
            Ok(id) => {
                if self.pending.len() >= 16 {
                    self.pending.clear();
                }
                self.pending.insert(id, what);
            }
            Err(e) => Self::log_line(host, 3, &format!("no file dialog: {e}")),
        }
    }

    /// The bytes of an export (after an export checkpoint), and whether
    /// older segments were left out to fit [`MAX_EXPORT`].
    pub fn export_bytes(&mut self) -> Option<(Vec<u8>, bool)> {
        let rec = self.rec.as_mut()?;
        let _ = rec.log.checkpoint("export");
        rec.log.read_all(MAX_EXPORT).ok()
    }

    /// An export with output (FORMAT.md 9.6): a header line, the chain's
    /// lines (as [`Service::export_bytes`]), then one line per frame its
    /// records name with the decrypted events; at most [`MAX_EXPORT`] in
    /// all (frames that do not fit are left out and the header says
    /// `cut`). With the number of frames written and left out.
    pub fn export_with_output(&mut self) -> Option<(Vec<u8>, u64, u64)> {
        let (chain, cut_chain) = self.export_bytes()?;
        let rec = self.rec.as_ref()?;
        let mut lines: Vec<String> = Vec::new();
        let mut left = 0u64;
        let mut size = chain.len() + 256;
        let mut seen = std::collections::BTreeSet::new();
        if let Some(store) = rec.output_store() {
            for l in chain.split(|&b| b == b'\n') {
                let Ok(r) = record::parse_line(l) else {
                    continue;
                };
                let Some(f) = frames::FrameRef::of(&r) else {
                    continue;
                };
                if !seen.insert(f.frame.clone()) {
                    continue;
                }
                match frames::read_plain(store.files_store(), &f, rec.output_key()) {
                    Ok(plain) => {
                        // Hex and base64 only: nothing to escape. The
                        // blind lets a reader without the key check the
                        // output against the chain.
                        let line = format!(
                            "{{\"frame\":\"{}\",\"hash\":\"{}\",\"blind_b64\":\"{}\",\"data_b64\":\"{}\"}}",
                            f.frame,
                            f.hash,
                            frames::b64::encode(&plain.blind),
                            frames::b64::encode(&plain.events)
                        );
                        if size + line.len() + 1 > MAX_EXPORT {
                            left += 1;
                            continue;
                        }
                        size += line.len() + 1;
                        lines.push(line);
                    }
                    Err(_) => left += 1,
                }
            }
        }
        // Written by hand: the fields in the order FORMAT.md gives (the
        // chain's folder name is `log2` or `log2@<16 hex>`, nothing to
        // escape).
        let header = format!(
            "{{\"audit_export\":2,\"chain\":\"{}\",\"frames\":{},\"cut\":{}}}",
            self.chain,
            lines.len(),
            cut_chain || left > 0
        );
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(header.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&chain);
        for l in &lines {
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
        Some((out, lines.len() as u64, left))
    }

    fn write_file<H: Host>(&mut self, host: &mut H, prompt: u64, handle: u64) {
        let Some(what) = self.pending.remove(&prompt) else {
            return;
        };
        let note_owned;
        let (data, note) = match what {
            Pending::ExportOutput => match self.export_with_output() {
                Some((d, n, left)) => {
                    note_owned = match (n, left) {
                        (0, 0) => "Exported the log. No stored output was found to add.".to_owned(),
                        (n, 0) => format!(
                            "Exported the log with the output of {n} command{}. The output in the file is not encrypted.",
                            if n == 1 { "" } else { "s" }
                        ),
                        (n, l) => format!(
                            "Exported the log with the output of {n} command{}. The output of {l} more was left out: it did not fit in 64 MiB, or could not be read. The output in the file is not encrypted.",
                            if n == 1 { "" } else { "s" }
                        ),
                    };
                    (d, note_owned.as_str())
                }
                None => return,
            },
            Pending::Export => match self.export_bytes() {
                Some((d, cut)) => (
                    d,
                    if cut {
                        "Exported the newest part of the log. Older files did not fit in 64 MiB."
                    } else {
                        "Exported the whole log."
                    },
                ),
                None => return,
            },
            Pending::PublicKey => match &self.public {
                Some(k) => (
                    format!("audit-log ed25519 public key v1\n{k}\n").into_bytes(),
                    "Saved the public key.",
                ),
                None => (
                    Vec::new(),
                    "Nothing saved: there is no signing key because the keyring could not be reached.",
                ),
            },
        };
        // In a session window the list shows the service's records too:
        // the file holds them after the window's own, read from the
        // service a page at a time before the file is written.
        if what != Pending::PublicKey && !data.is_empty() && self.with_service(host) {
            if let Some(a) = &mut self.audit {
                a.api().forget(crate::remote::SERVICE);
            }
            self.service_export = Some(ServiceExport {
                what,
                handle,
                own: data,
                note: note.to_owned(),
                chain: String::new(),
                bytes: Vec::new(),
                cursor: None,
                cut: false,
                since: Instant::now(),
            });
            self.export_news(host);
            return;
        }
        self.write_and_say(host, handle, &data, note);
    }

    /// Writes `data` to the chosen file and says `note`, or why it could
    /// not be written.
    fn write_and_say<H: Host>(&mut self, host: &mut H, handle: u64, data: &[u8], note: &str) {
        if !data.is_empty() {
            if let Err(e) =
                call_result::<(), H>(host, "files.write", &wit::files_write(handle, data))
            {
                let _ = host.call(
                    "ui.notify",
                    &wit::notify(
                        "Audit log",
                        &record::clip(&format!("Could not save the file: {e}"), 200),
                    ),
                );
                return;
            }
            self.save_anchor(host);
        }
        let _ = host.call("ui.notify", &wit::notify("Audit log", note));
    }

    /// An export waiting for the session daemon's part asks
    /// for its next page, takes what arrived, and writes the file once the
    /// last page is in, the part fills the export's size, or the service
    /// cannot be read (it took too long, it is older, it is not running).
    fn export_news<H: Host>(&mut self, host: &mut H) {
        use crate::remote::Got;
        let wait = self.service_wait;
        loop {
            let Some(cursor) = self.service_export.as_ref().map(|j| j.cursor.clone()) else {
                return;
            };
            let got = self.audit().with_api(host, |api, h| {
                api.export_part(h, crate::remote::SERVICE, cursor.as_deref())
            });
            let Some(job) = self.service_export.as_mut() else {
                return;
            };
            match got {
                Got::Loading if job.since.elapsed() < wait => return,
                Got::Loading => {
                    return self.finish_export(host, Some(SERVICE_NO_ANSWER.to_owned()));
                }
                Got::Ready(Err(why)) if why == crate::remote::SERVICE_TOO_OLD => {
                    return self.finish_export(host, Some(EXPORT_SERVICE_TOO_OLD.to_owned()));
                }
                Got::Ready(Err(why)) => return self.finish_export(host, Some(why)),
                Got::Ready(Ok(p)) => {
                    let size = job.own.len() + job.bytes.len() + p.bytes.len() + 512;
                    if size > MAX_EXPORT {
                        job.cut = true;
                        return self.finish_export(host, None);
                    }
                    job.chain = p.chain;
                    job.bytes.extend_from_slice(&p.bytes);
                    job.cut |= p.cut;
                    job.since = Instant::now();
                    match p.next {
                        Some(n) => job.cursor = Some(n),
                        None => return self.finish_export(host, None),
                    }
                }
            }
        }
    }

    /// Writes an export with the service's part read so far (`failed`:
    /// none, and why), and says what the file holds.
    fn finish_export<H: Host>(&mut self, host: &mut H, failed: Option<String>) {
        let Some(job) = self.service_export.take() else {
            return;
        };
        if let Some(a) = &mut self.audit {
            a.api().forget(crate::remote::SERVICE);
        }
        let mut data = job.own;
        let service = match failed {
            None => {
                data.extend_from_slice(crate::export::part_header(&job.chain, job.cut).as_bytes());
                data.push(b'\n');
                data.extend_from_slice(&job.bytes);
                if job.cut {
                    EXPORT_SERVICE_CUT.to_owned()
                } else {
                    EXPORT_SERVICE.to_owned()
                }
            }
            Some(why) => format!("{EXPORT_NOT_SERVICE} {}", record::clip(&why, 300)),
        };
        let mut note = format!("{} {service}", job.note);
        if job.what == Pending::ExportOutput {
            note = format!("{note} {EXPORT_NO_SERVICE_OUTPUT}");
        }
        self.write_and_say(host, job.handle, &data, &note);
    }

    // ---------------------------------------------------- the history tab

    /// Answers a question of the history tab through `f`; waits up to
    /// [`VIEW_SETTLE`] while it waits for this window's own log.
    fn answer_view<H: Host, T>(
        &mut self,
        host: &mut H,
        mut f: impl FnMut(&mut History, &mut crate::remote::QueryApi, &mut H, &Ctx<'_>) -> (T, Waits),
    ) -> T {
        let until = Instant::now() + VIEW_SETTLE;
        let local = self.local();
        loop {
            let now_ms = SystemClock::default().now_ms();
            let key = self.public.clone();
            self.audit();
            let Self {
                audit,
                rec,
                history,
                ..
            } = self;
            let Some(audit) = audit.as_mut() else {
                unreachable!("made above")
            };
            let rec_ref = rec.as_ref();
            let running = |run: &str, pane: u64, cmd: u64| {
                rec_ref
                    .and_then(|r| r.running_output(run, pane, cmd))
                    .map(crate::outread::events_of)
            };
            let ctx = Ctx {
                now_ms,
                local: &local,
                running: &running,
            };
            let (v, waits) = audit.with_api(host, |api, h| {
                api.set_local_key(key.as_deref());
                f(history, api, h, &ctx)
            });
            if !waits.local || Instant::now() >= until {
                return v;
            }
            std::thread::sleep(Duration::from_millis(2));
            self.audit_tick(host);
        }
    }

    /// The `audit` side's fast timer: answers in, answers out; whether the
    /// reading side has news.
    fn audit_tick<H: Host>(&mut self, host: &mut H) -> bool {
        let info = self.serve_info();
        match &mut self.audit {
            Some(a) => a.tick(host, &info, self.rec.as_mut()),
            None => false,
        }
    }

    /// `views.invalidate("history", source)`.
    fn invalidate<H: Host>(host: &mut H, source: Option<String>) {
        let _ = host.call(
            crabitty_plugin_rpc::views::names::INVALIDATE,
            &(history::VIEW.to_owned(), source).to_bytes(),
        );
    }

    /// Answers arrived (the fast timer, a channel event): the timeline's
    /// output fetches go on and the open tab asks again; the record list,
    /// its check and a record's details that wait for the session
    /// daemon are shown again (also when it took too long).
    fn history_news<H: Host>(&mut self, host: &mut H) {
        let Some(a) = &mut self.audit else { return };
        let changed = a.take_changed();
        if changed && self.history.open {
            let history = &mut self.history;
            a.with_api(host, |api, h| history.continue_fetches(api, h));
            Self::invalidate(host, None);
        }
        self.panel_news(host, changed);
    }

    /// Shows again what waits for the session daemon when an
    /// answer came (`changed`) or it waited too long.
    fn panel_news<H: Host>(&mut self, host: &mut H, changed: bool) {
        if self.service_export.is_some() {
            self.export_news(host);
        }
        let wait = self.service_wait;
        let due = |since: Option<Instant>| since.is_some_and(|t| changed || t.elapsed() >= wait);
        if self.list_open && due(self.list_wait) {
            self.show_page(host);
        }
        if due(self.verify_wait.as_ref().map(|w| w.0)) {
            self.show_service_verify(host);
        }
        if due(self.detail_wait.as_ref().map(|w| w.0)) {
            self.show_service_details(host);
        }
    }

    /// This instance's own log has new commands of these panes: its kept
    /// answers go, and the panes' timelines are asked again.
    fn history_grew<H: Host>(&mut self, host: &mut H, panes: &std::collections::BTreeSet<u64>) {
        if !self.history.open || panes.is_empty() {
            return;
        }
        let Some(run) = self.rec.as_ref().map(|r| r.identity().run.clone()) else {
            return;
        };
        if let Some(a) = &mut self.audit {
            a.api().forget(crate::remote::LOCAL);
        }
        for p in panes {
            Self::invalidate(host, Some(history::pane_id(crate::remote::LOCAL, &run, *p)));
        }
    }

    /// The panes whose held records the recorder wrote since last asked
    /// (at a next command, two seconds on, the pane's close, the limit of
    /// held records, the end): an open history tab asks them again, so a
    /// command that ended no longer reads as running.
    fn held_written<H: Host>(&mut self, host: &mut H) {
        let panes = self
            .rec
            .as_mut()
            .map(Recorder::take_released)
            .unwrap_or_default();
        self.history_grew(host, &panes);
    }

    /// The session daemon's log grew (or will have, once its
    /// held record is written): an open history tab asks it again.
    fn service_grew<H: Host>(&mut self, host: &mut H) {
        if !self.history.open {
            return;
        }
        if let Some(a) = &mut self.audit {
            a.api().forget(crate::remote::SERVICE);
        }
        Self::invalidate(host, None);
    }

    /// Opens the history tab at `start` (the focused window); where tabs
    /// cannot be shown, the record list instead.
    fn open_history<H: Host>(
        &mut self,
        host: &mut H,
        start: crabitty_plugin_rpc::views::ViewStart,
    ) {
        if self.history.no_tabs {
            self.show_list(host);
            return;
        }
        match call_result::<(), H>(
            host,
            crabitty_plugin_rpc::views::names::OPEN_VIEW,
            &(history::VIEW.to_owned(), None::<u64>, start).to_bytes(),
        ) {
            Ok(()) => self.history.awaiting_first = true,
            Err(e)
                if e.starts_with("unsupported")
                    || e.starts_with("denied")
                    || e.contains("unknown function") =>
            {
                self.history.no_tabs = true;
                self.show_list(host);
            }
            Err(e) => Self::log_line(host, 3, &format!("could not open the history: {e}")),
        }
    }

    /// The tab was closed (or never shown).
    fn view_closed<H: Host>(&mut self, host: &mut H) {
        let never_shown = self.history.awaiting_first;
        self.history.awaiting_first = false;
        self.history.closed();
        if let Some(a) = &mut self.audit {
            a.api().close(host);
        }
        // Questions of the list and its panels went with the channel: they
        // are asked again.
        self.panel_news(host, true);
        if never_shown {
            // A window that shows no view tabs closes it at once: the list
            // panel for the rest of the run.
            self.history.no_tabs = true;
            self.show_list(host);
        }
    }

    /// The form that asks for a host's SSH alias.
    fn show_add_host<H: Host>(&mut self, host: &mut H, value: &str, error: Option<String>) {
        let fields = vec![Field {
            id: "alias".into(),
            label: "SSH alias".into(),
            help: Some(format!(
                "The computer's name as your ssh configuration knows it, such as proxmox. What ran in sessions of the session daemon on that computer is read for this search. {}",
                history::NOTE_EVERY_TIME
            )),
            kind: FieldKind::Text(false),
            value: value.to_owned(),
            error,
        }];
        let args = wit::show_form_panel(
            ADD_HOST_PANEL,
            "Read Another Computer's Audit Log",
            &fields,
            &[Button::new("add", "Read Its Log")],
        );
        if let Err(e) = call_result::<(), H>(host, "ui.show-form-panel", &args) {
            Self::log_line(host, 3, &format!("could not show the form: {e}"));
        }
    }

    fn add_host<H: Host>(&mut self, host: &mut H, values: &[(String, String)]) {
        let alias = values
            .iter()
            .find(|(k, _)| k == "alias")
            .map_or("", |(_, v)| v.as_str())
            .trim()
            .to_owned();
        let r = self.with_query_api(host, |api, h| api.add_host(h, &alias));
        match r {
            Ok(()) => {
                let _ = host.call("ui.close-panel", &ADD_HOST_PANEL.to_owned().to_bytes());
                // One search reads it (the alias passed the alias rule: no
                // space or quote to escape).
                self.open_history(
                    host,
                    crabitty_plugin_rpc::views::ViewStart::Search(format!("on:{alias}")),
                );
            }
            Err(e) => {
                let shown = crate::query::clean(&alias, crate::remote::MAX_ALIAS);
                self.show_add_host(host, &shown, Some(e));
            }
        }
    }

    /// `views-guest.on-view-action`.
    fn view_action<H: Host>(
        &mut self,
        host: &mut H,
        source: &str,
        block: &str,
        act: &str,
    ) -> Result<(), String> {
        let act = self.answer_view(host, |hist, api, h, _| {
            (hist.action(api, h, source, block, act), Waits::default())
        })?;
        match act {
            Act::Open(start) => self.open_history(host, start),
            Act::Accept(alias) => {
                self.with_query_api(host, |api, _| api.accept_key(&alias))?;
                Self::invalidate(host, None);
            }
            Act::Remove(alias) => {
                self.with_query_api(host, |api, h| api.remove_host(h, &alias));
                self.open_history(
                    host,
                    crabitty_plugin_rpc::views::ViewStart::Search(String::new()),
                );
            }
            Act::AddForm => self.show_add_host(host, "", None),
        }
        Ok(())
    }

    /// The history tab's calls (`views-guest`); `None` for other names.
    fn view_call<H: Host>(&mut self, host: &mut H, name: &str, args: &[u8]) -> Option<Response> {
        use crabitty_plugin_rpc::views::{self as vw, names};
        let wrong = || "This plugin has no such view.".to_owned();
        Some(match name {
            names::SEARCH => match vw::SearchArgs::from_bytes(args) {
                Ok((view, query, next, max)) => {
                    let r: vw::SearchResult = if view != history::VIEW {
                        Err(wrong())
                    } else {
                        self.answer_view(host, |hist, api, h, ctx| {
                            hist.search(api, h, &query, next.as_deref(), max, ctx)
                        })
                    };
                    returned(&r)
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            names::TIMELINE => match vw::TimelineArgs::from_bytes(args) {
                Ok((view, source, anchor, direction, max)) => {
                    let r: vw::TimelineResult = if view != history::VIEW {
                        Err(wrong())
                    } else {
                        self.answer_view(host, |hist, api, h, ctx| {
                            hist.timeline(api, h, &source, anchor.as_deref(), direction, max, ctx)
                        })
                    };
                    returned(&r)
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            names::DETAILS => match vw::DetailsArgs::from_bytes(args) {
                Ok((view, source, block)) => {
                    let r: vw::DetailsResult = if view != history::VIEW {
                        Err(wrong())
                    } else {
                        self.answer_view(host, |hist, api, h, _| {
                            hist.details(api, h, &source, &block)
                        })
                    };
                    returned(&r)
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            names::ON_VIEW_ACTION => match vw::OnViewActionArgs::from_bytes(args) {
                Ok((view, source, block, act)) => {
                    let r: vw::OnViewActionResult = if view != history::VIEW {
                        Err(wrong())
                    } else {
                        self.view_action(host, &source, &block, &act)
                    };
                    returned(&r)
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            crabitty_plugin_rpc::hosts::names::SELECTED_AT_FIRST => {
                match crabitty_plugin_rpc::hosts::SelectedAtFirstArgs::from_bytes(args) {
                    Ok((view, query)) => {
                        let r: crabitty_plugin_rpc::hosts::SelectedAtFirstResult =
                            if view == history::VIEW {
                                self.history.selected_at_first(&query)
                            } else {
                                None
                            };
                        returned(&r)
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            names::ON_VIEW_CLOSED => match vw::OnViewClosedArgs::from_bytes(args) {
                Ok((view,)) => {
                    if view == history::VIEW {
                        self.view_closed(host);
                    }
                    nothing()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            _ => return None,
        })
    }

    /// What the `record` channel's window side has to tell.
    fn notices<H: Host>(&mut self, host: &mut H, notices: Vec<crate::winrec::Notice>) {
        for n in notices {
            match n {
                crate::winrec::Notice::Say(s) => {
                    let _ = host.call("ui.notify", &wit::notify("Audit log", &s));
                }
                crate::winrec::Notice::Count => self.status(host),
            }
        }
    }

    fn run_action<H: Host>(&mut self, host: &mut H, args: &RunActionArgs) -> Result<(), String> {
        let (id, _arg, ctx) = args;
        if self.rec.is_none() {
            self.activate(host)?;
        }
        match id.as_str() {
            "show" => self.open_history(
                host,
                crabitty_plugin_rpc::views::ViewStart::Search(String::new()),
            ),
            "list" => {
                // The pane with the keyboard, asked again when it was not
                // known as a session pane: its window may have been linked
                // to its session since.
                if let Some(p) = ctx.pane
                    && self.session_panes.get(&p) != Some(&true)
                {
                    self.session_panes.remove(&p);
                    self.session_pane(host, p);
                }
                self.show_list(host)
            }
            "add-host" => self.show_add_host(host, "", None),
            "verify" => self.show_verify(host),
            "export" => self.ask_file(host, Pending::Export),
            "export-output" => self.ask_file(host, Pending::ExportOutput),
            "pubkey" => self.ask_file(host, Pending::PublicKey),
            "filter" => self.show_filter(host, &BTreeMap::new()),
            "record" => {
                let Some(pane) = ctx.pane else {
                    return Err(
                        "There is no pane to record. Run it while a pane has the keyboard.".into(),
                    );
                };
                if self.in_gui(host) {
                    use crate::winrec::{self, Where};
                    match winrec::place_of(host, pane) {
                        Where::Here => {}
                        // The pane's output is the session daemon's: its own instance of this plugin
                        // records it, asked over the `record` channel.
                        Where::Session(p) => {
                            if let Some(why) = winrec::refusal(&p) {
                                return Err(why.into());
                            }
                            return self.asker.toggle(host, pane, &p);
                        }
                        Where::NotKnown => return Err(winrec::NOT_KNOWN.into()),
                        // A host without `sessions3` cannot name the pane
                        // to the service.
                        Where::Unanswered if self.session_pane(host, pane) => {
                            return Err(
                                "This pane runs in the session daemon, and its output cannot be recorded from a window yet."
                                    .into(),
                            );
                        }
                        Where::Unanswered => {}
                    }
                }
                if let Some(rec) = &mut self.rec {
                    let on = rec.toggle_recording(pane);
                    let msg = if on {
                        "Recording this pane's output from now on. Input is never recorded."
                    } else {
                        "Stopped recording this pane."
                    };
                    let _ = host.call("ui.notify", &wit::notify("Audit log", msg));
                }
                self.sync_recording(host);
                self.status(host);
            }
            other => return Err(format!("unknown action {other}")),
        }
        Ok(())
    }

    fn on_ui<H: Host>(&mut self, host: &mut H, e: UiEvent) {
        match e {
            UiEvent::Button(p, b) if p == "log" => match b.as_str() {
                "filter" => self.show_filter(host, &BTreeMap::new()),
                "verify" => self.show_verify(host),
                "export" => self.ask_file(host, Pending::Export),
                "export-output" => self.ask_file(host, Pending::ExportOutput),
                "older" => self.show_older(host),
                "newer" => self.show_newer(host),
                _ => self.show_list(host),
            },
            UiEvent::Row(p, row, _) if p == "log" => self.show_details(host, &row),
            UiEvent::PanelClosed(p) => match p.as_str() {
                "log" => {
                    self.list_open = false;
                    self.list_wait = None;
                }
                "verify" => self.verify_wait = None,
                "detail" => self.detail_wait = None,
                _ => {}
            },
            UiEvent::Submitted(p, b, values) if p == "filter" => {
                if b == "reset" {
                    self.filter = Filter::default();
                    let _ = host.call("ui.close-panel", &"filter".to_owned().to_bytes());
                    self.show_list(host);
                } else {
                    self.apply_filter(host, &values);
                }
            }
            UiEvent::Submitted(p, _, values) if p == ADD_HOST_PANEL => self.add_host(host, &values),
            UiEvent::FileChosen(prompt, handle) => self.write_file(host, prompt, handle),
            UiEvent::Cancelled(prompt) => {
                self.pending.remove(&prompt);
            }
            _ => {}
        }
    }

    /// API 1.1 terminal events: recording resizes and losses with reasons.
    /// Capture events (API 1.3 `begin`, `elevated`, `end`): the command
    /// records of format 2. Ignored on a host that did not answer
    /// `run-info` (it logs from `command-finished`), and for session panes
    /// in the window process.
    fn on_capture_events<H: Host>(
        &mut self,
        host: &mut H,
        batch: Vec<crabitty_plugin_rpc::capture::CaptureEvent>,
    ) {
        if !self.capture || self.rec.is_none() {
            return;
        }
        let mut keep = Vec::with_capacity(batch.len());
        let mut grew = std::collections::BTreeSet::new();
        let mut service_began = false;
        let mut service_ended = false;
        for e in batch {
            let pane = recorder::capture_pane(&e);
            let session = if matches!(e, crabitty_plugin_rpc::capture::CaptureEvent::Begin(_)) {
                self.session_pane_now(host, pane)
            } else {
                self.session_pane(host, pane)
            };
            if session {
                // The service logs it: a command that starts there has
                // its previous one written at once; one that ends is
                // written within the hold.
                match e {
                    crabitty_plugin_rpc::capture::CaptureEvent::Begin(_) => service_began = true,
                    crabitty_plugin_rpc::capture::CaptureEvent::End(_) => service_ended = true,
                    _ => {}
                }
            } else {
                if matches!(
                    e,
                    crabitty_plugin_rpc::capture::CaptureEvent::Begin(_)
                        | crabitty_plugin_rpc::capture::CaptureEvent::End(_)
                ) {
                    grew.insert(pane);
                }
                keep.push(e);
            }
        }
        if service_began {
            self.service_grew(host);
        }
        if service_ended && self.history.open {
            let wait = Duration::from_millis(recorder::HOLD_MS + 500);
            self.service_refresh_at = Some(Instant::now() + wait);
            let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
            if let Err(e) =
                call_result::<u64, H>(host, "timers.start", &wit::timer_start(ms, false))
            {
                Self::log_line(
                    host,
                    2,
                    &format!("no timer for the service's history ({e})"),
                );
            }
        }
        let mut status_changed = false;
        let mut held = false;
        if let Some(rec) = &mut self.rec {
            let failed = rec.output_status().failed;
            let out = rec.on_capture(&keep);
            status_changed = out.status_changed || rec.output_status().failed != failed;
            held = out.held;
            grew.extend(rec.take_released());
        }
        if status_changed {
            self.status(host);
        }
        if held {
            // The held record is written when the pane's next command
            // starts, or at this timer.
            let ms = u32::try_from(recorder::HOLD_MS + 100).unwrap_or(u32::MAX);
            if let Err(e) =
                call_result::<u64, H>(host, "timers.start", &wit::timer_start(ms, false))
            {
                Self::log_line(host, 2, &format!("no timer for a held record ({e})"));
            }
        }
        self.history_grew(host, &grew);
    }

    /// What the terminal knows about panes it opened with ssh (API 1.6
    /// `capture2-guest.on-pane-via`): kept by the recorder for the pane's
    /// next `begin` and slices. In the window process a session pane's
    /// facts are left to the session daemon's instance, which logs that
    /// pane; on a host that did not answer `run-info` nothing is kept (it
    /// writes no `begin`).
    fn on_pane_via<H: Host>(
        &mut self,
        host: &mut H,
        batch: Vec<crabitty_plugin_rpc::hosts::PaneVia>,
    ) {
        if !self.capture || self.rec.is_none() {
            return;
        }
        let mut keep =
            Vec::with_capacity(batch.len().min(crabitty_plugin_rpc::hosts::MAX_VIA_BATCH));
        for v in batch
            .into_iter()
            .take(crabitty_plugin_rpc::hosts::MAX_VIA_BATCH)
        {
            if !self.session_pane(host, v.pane) {
                keep.push(v);
            }
        }
        if let Some(rec) = &mut self.rec {
            rec.on_pane_via(&keep);
        }
    }

    fn on_terminal_events<H: Host>(
        &mut self,
        host: &mut H,
        batch: &[crabitty_plugin_rpc::remote::TerminalEvent],
    ) {
        use crabitty_plugin_rpc::remote::{LossReason, TerminalEvent};
        let Some(rec) = &mut self.rec else { return };
        let mut status = false;
        for e in batch {
            match e {
                TerminalEvent::RecordingResized(r) => {
                    rec.resized(r.pane, r.offset_ms, r.rows, r.cols)
                }
                TerminalEvent::Lost(l) => {
                    let mut kinds = wit::kinds::names(l.kinds.0);
                    for (bit, name) in [
                        (1u8, "command-started"),
                        (2, "recording-resized"),
                        (4, "detailed-loss"),
                        (8, "capability-use"),
                    ] {
                        if l.kinds2.0 & bit != 0 {
                            kinds.push(name.to_owned());
                        }
                    }
                    let reason = match l.reason {
                        LossReason::QueueFull => GapReason::QueueFull,
                        LossReason::PluginInactive => GapReason::PluginInactive,
                        LossReason::HostLimit => GapReason::HostLimit,
                    };
                    status |= rec.lost_detail(kinds, l.count, reason).status_changed;
                }
                TerminalEvent::CommandStarted(_) | TerminalEvent::CapabilitySummary(_) => {}
            }
        }
        if status {
            self.status(host);
        }
    }

    /// Answers one host call of the plugin's exports.
    pub fn handle<H: Host>(&mut self, host: &mut H, name: &str, args: &[u8]) -> Response {
        if let Some(r) = self.view_call(host, name, args) {
            return r;
        }
        match name {
            "guest.activate" => match ActivateArgs::from_bytes(args) {
                Ok(_) => returned(&self.activate(host)),
                Err(e) => Response::Failed(e.to_string()),
            },
            "guest.deactivate" => {
                self.deactivate(host);
                nothing()
            }
            "guest.run-action" => match RunActionArgs::from_bytes(args) {
                Ok(a) => {
                    let r = self.run_action(host, &a);
                    returned(&r)
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            "guest.on-events" => match Vec::<Event>::from_bytes(args) {
                Ok(mut batch) => {
                    if self.capture {
                        // The capture `end` writes these commands.
                        batch.retain(|e| !matches!(e, Event::CommandFinished(_)));
                    }
                    // A window pane that closed is no longer counted as
                    // recorded by the service for this window.
                    let mut closed = false;
                    for e in &batch {
                        if let Event::PaneClosed(p) = e {
                            closed |= self.asker.pane_closed(*p);
                        }
                    }
                    if closed {
                        self.status(host);
                    }
                    let batch = if self.rec.is_some() {
                        self.local_events(host, batch)
                    } else {
                        batch
                    };
                    let mut grew: std::collections::BTreeSet<u64> = batch
                        .iter()
                        .filter_map(|e| match e {
                            Event::CommandFinished(c) => Some(c.pane),
                            _ => None,
                        })
                        .collect();
                    if let Some(rec) = &mut self.rec {
                        let out = rec.on_events(&batch);
                        if out.settings_changed {
                            let s = Self::settings(host);
                            let encrypt = s.output_encrypt;
                            if let Some(rec) = &mut self.rec {
                                rec.apply_settings(s);
                            }
                            self.apply_capture(host);
                            // Encryption switched on or off: the key follows.
                            if let Some(rec) = &mut self.rec
                                && rec.output_store().is_some()
                            {
                                if !encrypt {
                                    rec.set_output_key(None, None);
                                } else if rec.output_key().is_none() {
                                    self.okey_tried = None;
                                    self.retry_output_key(host);
                                }
                            }
                        }
                        if out.status_changed || out.settings_changed {
                            self.status(host);
                        }
                    }
                    self.sync_recording(host);
                    self.rec_server.sync(host, &RecOf(&mut self.rec));
                    if let Some(rec) = &mut self.rec {
                        grew.extend(rec.take_released());
                    }
                    self.history_grew(host, &grew);
                    nothing()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            "terminal2-guest.on-terminal-events" => {
                match crabitty_plugin_rpc::remote::OnTerminalEventsArgs::from_bytes(args) {
                    Ok((batch,)) => {
                        self.on_terminal_events(host, &batch);
                        self.rec_server.sync(host, &RecOf(&mut self.rec));
                        nothing()
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            crabitty_plugin_rpc::capture::names::ON_CAPTURE_EVENTS => {
                match crabitty_plugin_rpc::capture::OnCaptureEventsArgs::from_bytes(args) {
                    Ok((batch,)) => {
                        self.on_capture_events(host, batch);
                        nothing()
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            crabitty_plugin_rpc::hosts::names::ON_PANE_VIA => {
                match crabitty_plugin_rpc::hosts::OnPaneViaArgs::from_bytes(args) {
                    Ok((batch,)) => self.on_pane_via(host, batch),
                    // Answered all the same: a failure would tell the host
                    // this plugin does not take the event at all.
                    Err(e) => Self::log_line(host, 3, &format!("pane facts dropped: {e}")),
                }
                nothing()
            }
            "guest.on-timer" if self.audit.as_ref().is_some_and(|a| a.is_fast_timer(args)) => {
                self.audit_tick(host);
                self.history_news(host);
                nothing()
            }
            crabitty_plugin_rpc::remote::names::ON_CHANNEL => {
                match crabitty_plugin_rpc::remote::OnChannelArgs::from_bytes(args) {
                    Ok((e,)) => {
                        let chan = match &e {
                            crabitty_plugin_rpc::remote::ChannelEvent::Opened(o) => o.chan,
                            crabitty_plugin_rpc::remote::ChannelEvent::Data(c, _)
                            | crabitty_plugin_rpc::remote::ChannelEvent::Closed(c, _) => *c,
                        };
                        if self.asker.owns(chan) {
                            let notices = self.asker.on_channel(host, &e);
                            self.notices(host, notices);
                            return nothing();
                        }
                        if self
                            .rec_server
                            .on_channel(host, &mut RecOf(&mut self.rec), &e)
                        {
                            self.sync_recording(host);
                            self.status(host);
                            return nothing();
                        }
                        let info = self.serve_info();
                        self.audit();
                        if let Some(a) = &mut self.audit {
                            a.on_channel(host, e, &info, self.rec.as_mut());
                        }
                        self.history_news(host);
                        nothing()
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            crabitty_plugin_rpc::remote::names::ON_CHANNEL_PEER => {
                match crabitty_plugin_rpc::remote::OnChannelPeerArgs::from_bytes(args) {
                    Ok((p,)) => {
                        self.rec_server.on_peer(p);
                        self.audit().on_peer(p);
                        nothing()
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            "guest.on-timer" => {
                let failed = self.rec.as_ref().is_some_and(|r| r.output_status().failed);
                if let Some(rec) = &mut self.rec {
                    let _ = rec.tick();
                }
                self.held_written(host);
                if self
                    .service_refresh_at
                    .is_some_and(|at| Instant::now() >= at)
                {
                    self.service_refresh_at = None;
                    self.service_grew(host);
                }
                self.retry_signing(host);
                self.retry_output_key(host);
                self.trim_secondaries(SystemClock::default().now_ms());
                if self.rec.as_ref().is_some_and(|r| r.output_status().failed) != failed {
                    self.status(host);
                }
                self.save_anchor(host);
                self.panel_news(host, false);
                self.poll_service_recordings(host);
                nothing()
            }
            "guest.on-ui" => match UiEvent::from_bytes(args) {
                Ok(e) => {
                    self.on_ui(host, e);
                    nothing()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            "guest.save-state" => returned(&None::<crabitty_plugin_rpc::value::Bytes>),
            other => Response::Failed(format!("unknown function {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let d = 20_773 * clock::DAY_MS;
        assert_eq!(parse_time("2026-11-16", false), Some(d));
        assert_eq!(parse_time("2026-11-16", true), Some(d + clock::DAY_MS));
        assert_eq!(parse_time("2026-11-16 01:02", false), Some(d + 3_720_000));
        assert_eq!(parse_time("2026-11-16 24:00", false), None);
        assert_eq!(
            parse_time("2026-11-16 01:02:03Z", false),
            Some(d + 3_720_000)
        );
        assert_eq!(parse_time("yesterday", false), None);
    }
}
