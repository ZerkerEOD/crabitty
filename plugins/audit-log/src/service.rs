//! The service side: the `guest` exports over the RPC, the host calls the
//! plugin makes (`events.subscribe`, `secrets`, `settings`, `ui`, `files`,
//! `timers`, `log`), and the UI (the record list with filters, details,
//! verification, export, the public key, the status segment).
//!
//! Host calls go through the [`Host`] trait so the logic is tested without
//! a process; [`PluginConn`] implements it in the real service.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crabitty_plugin_rpc::api::{ActivateArgs, RunActionArgs, WitError};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::client::PluginConn;
use crabitty_plugin_rpc::value::{Reader, Value};

use crate::chain::{self, Hash};
use crate::clock::{self, SystemClock};
use crate::keys::{self, KeyState, KeyStore};
use crate::log::{AuditLog, LogConfig};
use crate::record::{self, Record};
use crate::recorder::Recorder;
use crate::settings::Settings;
use crate::store::DirStore;
use crate::verify::{self, Options};
use crate::wit::{self, Button, Event, Field, FieldKind, ListRow, Status, Tone, UiEvent};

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
}

/// Parses `YYYY-MM-DD` or `YYYY-MM-DD HH:MM` (UTC) to ms; `end` gives the
/// end of the day (or minute).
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
        if !self.checkpoints && matches!(r.kind.as_str(), "checkpoint" | "segment") {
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

/// Rows shown at most.
pub const MAX_ROWS: usize = 2000;
/// Largest export.
pub const MAX_EXPORT: usize = 64 << 20;

fn fmt_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{}.{} s", ms / 1000, (ms % 1000) / 100)
    } else {
        format!("{} min {} s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// A list row for a record.
pub fn row(r: &Record) -> ListRow {
    let mut badges = Vec::new();
    let mut tone = Tone::Normal;
    let mut detail = vec![clock::format_ms(r.t)];
    let title = match r.kind.as_str() {
        "command" => {
            if let Some(e) = r.i64("exit") {
                detail.push(format!("exit {e}"));
                if e != 0 {
                    badges.push(format!("exit {e}"));
                    tone = Tone::Error;
                }
            }
            if let Some(d) = r.u64("duration_ms") {
                detail.push(fmt_duration(d));
            }
            if let Some(c) = r.str("cwd") {
                detail.push(c.to_owned());
            }
            if let Some(h) = r.str("host") {
                detail.push(format!("host {h}"));
            }
            if !r.list("redacted").is_empty() {
                badges.push("redacted".into());
            }
            r.str("command")
                .map_or_else(|| "(command text not logged)".to_owned(), str::to_owned)
        }
        "gap" => {
            badges.push("gap".into());
            tone = Tone::Warning;
            if let Some(d) = r.str("detail") {
                detail.push(d.to_owned());
            }
            format!(
                "Gap: {}{}",
                r.str("reason").unwrap_or("?"),
                r.u64("count")
                    .map(|c| format!(" ({c})"))
                    .unwrap_or_default()
            )
        }
        "session" => format!("Audit log {}", r.str("event").unwrap_or("?")),
        "pane" => format!(
            "Pane {} {}{}",
            r.u64("pane").unwrap_or(0),
            r.str("event").unwrap_or("?"),
            r.str("profile")
                .map(|p| format!(" ({p})"))
                .unwrap_or_default()
        ),
        "recording" => {
            tone = Tone::Accent;
            format!(
                "Recording {}: {}",
                r.str("event").unwrap_or("?"),
                r.str("file").unwrap_or("?")
            )
        }
        "settings" => format!(
            "Settings: command text {}, keep {} days",
            if matches!(r.get("command_text"), Some(record::Val::B(true))) {
                "on"
            } else {
                "off"
            },
            r.u64("retention_days").unwrap_or(0)
        ),
        "retention" => format!(
            "Retention removed {} segment(s) through seq {}",
            r.u64("segments").unwrap_or(0),
            r.u64("removed_through_seq").unwrap_or(0)
        ),
        "key" => "Signing key changed".to_owned(),
        "checkpoint" | "segment" => format!(
            "{} ({}){}",
            if r.kind == "segment" {
                "Segment"
            } else {
                "Checkpoint"
            },
            r.str("reason").unwrap_or("?"),
            if r.str("sig").is_some() {
                ", signed"
            } else {
                ", unsigned"
            }
        ),
        k => format!("Record of kind {k}"),
    };
    if let Some(p) = r.u64("pane")
        && r.kind == "command"
    {
        detail.push(format!("pane {p}"));
    }
    let (y, m, d) = clock::civil(clock::day_of(r.t));
    ListRow {
        id: format!("seq:{}", r.seq),
        title: record::clip(&title, 512),
        detail: Some(record::clip(&detail.join(" · "), 512)),
        group: Some(format!("{y:04}-{m:02}-{d:02}")),
        badges,
        tone,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Export,
    PublicKey,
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
        Self {
            data: data.into(),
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
        }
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
            let skip = pane.is_some_and(|p| self.session_pane(host, p));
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
            if self.stored_anchor != Some(a) && self.public.is_some() {
                keys::store_anchor(&mut RpcSecrets(host), a.0, &a.1);
                self.stored_anchor = Some(a);
            }
        }
    }

    fn status<H: Host>(&self, host: &mut H) {
        let Some(rec) = &self.rec else {
            let _ = host.call("ui.set-status", &wit::set_status("state", None));
            return;
        };
        let n = rec.switched_on().len();
        let s = rec.settings();
        let (text, tone) = if n > 0 {
            (format!("\u{25cf} REC {n}"), Tone::Error)
        } else if rec.unsigned_reason().is_some() {
            ("Audit: unsigned".to_owned(), Tone::Warning)
        } else if s.command_text {
            ("Audit".to_owned(), Tone::Normal)
        } else {
            ("Audit (metadata)".to_owned(), Tone::Normal)
        };
        let mut tip = format!(
            "Audit log: {} commands logged, {} events lost this session; command text {}",
            rec.stats.commands,
            rec.stats.lost,
            if s.command_text { "on" } else { "off" }
        );
        if let Some(why) = rec.unsigned_reason() {
            tip.push_str(&format!("; checkpoints unsigned ({why})"));
        }
        if n > 0 {
            tip.push_str(&format!("; recording {n} pane(s)"));
        }
        let st = Status {
            text,
            tooltip: Some(record::clip(&tip, 256)),
            action: Some("show".into()),
            tone,
        };
        let _ = host.call("ui.set-status", &wit::set_status("state", Some(&st)));
    }

    fn activate<H: Host>(&mut self, host: &mut H) -> Result<(), String> {
        if self.rec.is_some() {
            return Ok(());
        }
        let settings = Self::settings(host);
        let key = keys::load_or_create(&mut RpcSecrets(host));
        if let KeyState::Unavailable(why) = &key {
            Self::log_line(host, 3, &format!("checkpoints will be unsigned: {why}"));
        }
        self.stored_anchor = if key.signer().is_some() {
            keys::load_anchor(&mut RpcSecrets(host))
        } else {
            None
        };
        self.anchor = self.stored_anchor;
        let signer = key.signer();
        self.public = signer.as_ref().map(chain::Signer::public_hex);
        let mut cfg = self.log_cfg.clone().unwrap_or_default();
        if self.log_cfg.is_none() {
            cfg.segment_max = settings.segment_max_mb << 20;
        }
        cfg.retention_days = settings.retention_days;
        let store =
            DirStore::new(self.data.join("log")).map_err(|e| format!("log directory: {e}"))?;
        let recs = DirStore::new(self.data.join("recordings"))
            .map_err(|e| format!("recordings directory: {e}"))?;
        let (log, recovery) = AuditLog::open(
            Box::new(store),
            Box::new(SystemClock::default()),
            cfg,
            signer,
        )
        .map_err(|e| format!("could not open the log: {e}"))?;
        let mut rec = Recorder::new(
            log,
            Box::new(recs),
            Box::new(SystemClock::default()),
            settings,
        );
        rec.start(&self.api, &recovery, &key);
        for r in rec.rejected() {
            Self::log_line(
                host,
                3,
                &format!("redaction pattern {} refused: {}", r.index + 1, r.reason),
            );
        }
        self.rec = Some(rec);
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
        // Which host this is, asked once (the probe clears the status
        // segment the next line sets).
        self.in_gui(host);
        self.status(host);
        Ok(())
    }

    /// Ends the session (deactivate, shutdown, end of stream).
    pub fn deactivate<H: Host>(&mut self, host: &mut H) {
        if let Some(rec) = &mut self.rec {
            let _ = rec.end(&self.api);
        }
        self.save_anchor(host);
        self.rec = None;
    }

    /// Ends the session without a host (the channel is gone).
    pub fn close_without_host(&mut self) {
        if let Some(rec) = &mut self.rec {
            let _ = rec.end(&self.api);
        }
        self.rec = None;
    }

    fn records(&self) -> Vec<Record> {
        let Some(rec) = &self.rec else {
            return Vec::new();
        };
        let store = rec.log.store();
        let mut out = Vec::new();
        let segs = crate::log::segments(store).unwrap_or_default();
        'outer: for s in segs.iter().rev() {
            let Ok(data) = store.read(&s.file()) else {
                continue;
            };
            for l in data.split(|&b| b == b'\n').rev() {
                if let Ok(r) = record::parse_line(l)
                    && self.filter.accepts(&r)
                {
                    out.push(r);
                    if out.len() >= MAX_ROWS {
                        break 'outer;
                    }
                }
            }
        }
        out
    }

    fn show_list<H: Host>(&self, host: &mut H) {
        let rows: Vec<ListRow> = self.records().iter().map(row).collect();
        let title = if self.filter == Filter::default() {
            format!("Audit Log ({} newest records)", rows.len())
        } else {
            format!("Audit Log ({} records match the filter)", rows.len())
        };
        let args = wit::show_list_panel(
            "log",
            &title,
            &rows,
            &[Button::new("details", "Details")],
            &[
                Button::new("filter", "Filter…"),
                Button::new("verify", "Verify"),
                Button::new("export", "Export…"),
                Button::new("refresh", "Refresh"),
            ],
        );
        if let Err(e) = call_result::<(), H>(host, "ui.show-list-panel", &args) {
            Self::log_line(host, 3, &format!("could not show the list: {e}"));
        }
    }

    fn show_filter<H: Host>(&self, host: &mut H, errors: &BTreeMap<&str, String>) {
        let f = &self.filter;
        let fmt = |v: Option<u64>| v.map(clock::format_ms).unwrap_or_default();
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
                "YYYY-MM-DD or YYYY-MM-DD HH:MM (UTC); empty for no limit",
                FieldKind::Text(false),
                fmt(f.from),
            ),
            field(
                "to",
                "To",
                "YYYY-MM-DD or YYYY-MM-DD HH:MM (UTC), inclusive",
                FieldKind::Text(false),
                fmt(f.to.map(|t| t.saturating_sub(60_000))),
            ),
            field(
                "exit",
                "Exit status",
                "Commands only",
                FieldKind::Choice(vec![
                    ("any".into(), "Any".into()),
                    ("ok".into(), "Succeeded (0)".into()),
                    ("failed".into(), "Failed (not 0)".into()),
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
                "A pane number; empty for all panes",
                FieldKind::Text(false),
                f.pane.map(|p| p.to_string()).unwrap_or_default(),
            ),
            field(
                "text",
                "Text",
                "Matches the command line, directory and gap details",
                FieldKind::Text(false),
                f.text.clone(),
            ),
            field(
                "checkpoints",
                "Show checkpoints",
                "Also list checkpoints and segment headers",
                FieldKind::Toggle,
                f.checkpoints.to_string(),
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
        let from = get("from");
        if !from.is_empty() {
            match parse_time(&from, false) {
                Some(t) => f.from = Some(t),
                None => {
                    errors.insert("from", "Use YYYY-MM-DD or YYYY-MM-DD HH:MM".to_owned());
                }
            }
        }
        let to = get("to");
        if !to.is_empty() {
            match parse_time(&to, true) {
                Some(t) => f.to = Some(t),
                None => {
                    errors.insert("to", "Use YYYY-MM-DD or YYYY-MM-DD HH:MM".to_owned());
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
                    errors.insert("pane", "A pane number".to_owned());
                }
            }
        }
        f.text = record::clip(&get("text"), 256);
        f.checkpoints = get("checkpoints") == "true";
        if errors.is_empty() {
            self.filter = f;
            let _ = host.call("ui.close-panel", &"filter".to_owned().to_bytes());
            self.show_list(host);
        } else {
            self.show_filter(host, &errors);
        }
    }

    fn show_details<H: Host>(&self, host: &mut H, id: &str) {
        let Some(seq) = id.strip_prefix("seq:").and_then(|s| s.parse::<u64>().ok()) else {
            return;
        };
        let Some(rec) = &self.rec else {
            return;
        };
        let store = rec.log.store();
        let mut text = format!("No record with seq {seq}.");
        'outer: for s in crate::log::segments(store).unwrap_or_default().iter().rev() {
            let Ok(data) = store.read(&s.file()) else {
                continue;
            };
            for l in data.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l)
                    && r.seq == seq
                {
                    let pretty = serde_json::from_slice::<serde_json::Value>(l)
                        .ok()
                        .and_then(|v| serde_json::to_string_pretty(&v).ok())
                        .unwrap_or_default();
                    text = format!(
                        "{} in {}\nhash {}\n\n{pretty}",
                        clock::format_ms(r.t),
                        s.file(),
                        chain::link(l)
                    );
                    break 'outer;
                }
            }
        }
        let args = wit::show_text_panel("detail", &format!("Record {seq}"), &text, &[]);
        let _ = call_result::<(), H>(host, "ui.show-text-panel", &args);
    }

    /// Verifies the log (after a fresh checkpoint) against the own key
    /// and the anchor; returns the report text.
    pub fn verify_text<H: Host>(&mut self, host: &mut H) -> String {
        let Some(rec) = &mut self.rec else {
            return "The audit log is not running.".into();
        };
        let _ = rec.log.checkpoint("verify");
        let opts = Options {
            expected_key: self.public.as_deref().and_then(chain::unhex::<32>),
            anchor: self.anchor,
            require_signed: false,
        };
        let report = verify::verify_store(rec.log.store(), &opts);
        self.save_anchor(host);
        let mut text = match report {
            Ok(r) => r.to_string(),
            Err(e) => format!("Could not read the log: {e}"),
        };
        text.push('\n');
        match &self.public {
            Some(k) => text.push_str(&format!(
                "This installation's public key: {k}\nCompare it with an exported copy kept elsewhere.\n"
            )),
            None => text.push_str(
                "No signing key: the keychain is unavailable, so checkpoints are unsigned.\n",
            ),
        }
        if let Some((s, h)) = self.anchor {
            text.push_str(&format!(
                "Anchor (latest signed record, kept in the keychain): {s}:{}\n",
                chain::hex(&h)
            ));
        }
        text
    }

    fn show_verify<H: Host>(&mut self, host: &mut H) {
        let text = self.verify_text(host);
        let args = wit::show_text_panel("verify", "Audit Log: Verification", &text, &[]);
        let _ = call_result::<(), H>(host, "ui.show-text-panel", &args);
        self.status(host);
    }

    fn ask_file<H: Host>(&mut self, host: &mut H, what: Pending) {
        let (title, name) = match what {
            Pending::Export => ("Export the audit log", "audit-log.jsonl"),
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

    fn write_file<H: Host>(&mut self, host: &mut H, prompt: u64, handle: u64) {
        let Some(what) = self.pending.remove(&prompt) else {
            return;
        };
        let (data, note) = match what {
            Pending::Export => match self.export_bytes() {
                Some((d, cut)) => (
                    d,
                    if cut {
                        "Exported the newest segments (older ones did not fit in 64 MiB)."
                    } else {
                        "Exported the whole retained log."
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
                    "No signing key (the keychain is unavailable); nothing saved.",
                ),
            },
        };
        if !data.is_empty() {
            if let Err(e) =
                call_result::<(), H>(host, "files.write", &wit::files_write(handle, &data))
            {
                let _ = host.call(
                    "ui.notify",
                    &wit::notify(
                        "Audit log",
                        &record::clip(&format!("Could not write: {e}"), 200),
                    ),
                );
                return;
            }
            self.save_anchor(host);
        }
        let _ = host.call("ui.notify", &wit::notify("Audit log", note));
    }

    fn run_action<H: Host>(&mut self, host: &mut H, args: &RunActionArgs) -> Result<(), String> {
        let (id, _arg, ctx) = args;
        if self.rec.is_none() {
            self.activate(host)?;
        }
        match id.as_str() {
            "show" => self.show_list(host),
            "verify" => self.show_verify(host),
            "export" => self.ask_file(host, Pending::Export),
            "pubkey" => self.ask_file(host, Pending::PublicKey),
            "filter" => self.show_filter(host, &BTreeMap::new()),
            "record" => {
                let Some(pane) = ctx.pane else {
                    return Err("run it from a pane".into());
                };
                if self.session_pane(host, pane) {
                    return Err(
                        "this pane is a session's: the session daemon's audit log records it"
                            .into(),
                    );
                }
                if let Some(rec) = &mut self.rec {
                    let on = rec.toggle_recording(pane);
                    let msg = if on {
                        "Recording this pane's output (never its input) from its next output."
                    } else {
                        "Recording of this pane stopped."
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
                _ => self.show_list(host),
            },
            UiEvent::Row(p, row, _) if p == "log" => self.show_details(host, &row),
            UiEvent::Submitted(p, b, values) if p == "filter" => {
                if b == "reset" {
                    self.filter = Filter::default();
                    let _ = host.call("ui.close-panel", &"filter".to_owned().to_bytes());
                    self.show_list(host);
                } else {
                    self.apply_filter(host, &values);
                }
            }
            UiEvent::FileChosen(prompt, handle) => self.write_file(host, prompt, handle),
            UiEvent::Cancelled(prompt) => {
                self.pending.remove(&prompt);
            }
            _ => {}
        }
    }

    /// API 1.1 terminal events: recording resizes and losses with reasons.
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
                        LossReason::QueueFull => "queue-full",
                        LossReason::PluginInactive => "plugin-inactive",
                        LossReason::HostLimit => "host-limit",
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
                Ok(batch) => {
                    let batch = if self.rec.is_some() {
                        self.local_events(host, batch)
                    } else {
                        batch
                    };
                    if let Some(rec) = &mut self.rec {
                        let out = rec.on_events(&batch);
                        if out.settings_changed {
                            let s = Self::settings(host);
                            if let Some(rec) = &mut self.rec {
                                rec.apply_settings(s);
                            }
                        }
                        if out.status_changed || out.settings_changed {
                            self.status(host);
                        }
                    }
                    self.sync_recording(host);
                    nothing()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            "terminal2-guest.on-terminal-events" => {
                match crabitty_plugin_rpc::remote::OnTerminalEventsArgs::from_bytes(args) {
                    Ok((batch,)) => {
                        self.on_terminal_events(host, &batch);
                        nothing()
                    }
                    Err(e) => Response::Failed(e.to_string()),
                }
            }
            "guest.on-timer" => {
                if let Some(rec) = &mut self.rec {
                    let _ = rec.tick();
                }
                self.save_anchor(host);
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
