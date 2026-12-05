//! Raising the daemon's events (spec 12.2) from pane signals, monitors and
//! completed output lines, and builders for the session and client events
//! the actor raises itself.
//!
//! Everything here takes its clock from the caller, so tests script panes
//! and time. Program-controlled text (titles, working directories, OSC
//! notification text, excerpts) goes into the event as received; the
//! envelope marks it untrusted and sanitises it ([`Event::normalized`],
//! [`Event::to_json`]), and this module clips it to 256 bytes on entry.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crabitty_notify::{
    Cooldowns, Event, EventKind, HostRef, Origin, PaneRef, SessionRef, TabRef, TriggerSet, sanitize,
};
use crabitty_session_proto::command::CommandState;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::msg::{ClientKind, Role};
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::grid::PromptKind;
use serde_json::{Map, Value};

use crate::commands::{Quiet, QuietEvent};

/// At most one `bell` per pane in this period (12.2).
pub const BELL_INTERVAL: Duration = Duration::from_secs(5);
/// `activity` needs at least this much silence before the output (12.2's
/// `monitor.quiet_for`; no config key exists, so a constant: our choice).
pub const QUIET_FOR: Duration = Duration::from_secs(10);
/// Untrusted text fields are clipped to this many bytes (12.1).
pub const TEXT_MAX: usize = 256;
/// Command text kept for `command.finished` (only sent with
/// `include_command`), bytes.
pub const COMMAND_MAX: usize = 1024;

/// What the bus knows about a pane, set by the actor on change (spawn,
/// title, working directory, tab, park, monitor intents).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneInfo {
    /// Pane.
    pub pane: PaneId,
    /// Its session.
    pub session: SessionId,
    /// The session's name.
    pub session_name: String,
    /// Its tab and the tab's title (`None` while parked).
    pub tab: Option<(TabId, String)>,
    /// Title (untrusted).
    pub title: String,
    /// Working directory (OSC 7 or `/proc`; untrusted).
    pub cwd: Option<String>,
    /// Parked (in the tray).
    pub parked: bool,
    /// Activity monitoring (12.2).
    pub monitor_activity: bool,
    /// Silence monitoring period in seconds; 0 off.
    pub monitor_silence_s: u32,
}

/// One thing a pane did, as the bus needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneSignal {
    /// BEL.
    Bell,
    /// An OSC 133 mark; `command` is the command line at `C` when the
    /// caller read it (sent only by rules with `include_command`).
    PromptMark {
        /// Mark.
        kind: PromptKind,
        /// Exit status at `D`.
        exit_code: Option<i32>,
        /// Command text.
        command: Option<String>,
    },
    /// OSC 9, 99 or 777.
    Notification {
        /// Title (untrusted; empty for OSC 9).
        title: String,
        /// Body (untrusted).
        body: String,
    },
    /// The program ended.
    Exited {
        /// Exit code.
        code: Option<i32>,
        /// Signal.
        signal: Option<i32>,
    },
}

impl PaneSignal {
    /// The signal a core pane event carries, if any.
    #[must_use]
    pub fn from_pane_event(e: &crabitty_core::PaneEvent) -> Option<Self> {
        use crabitty_vt_core::Event as V;
        match e {
            crabitty_core::PaneEvent::Engine(V::Bell) => Some(Self::Bell),
            crabitty_core::PaneEvent::Engine(V::PromptMark {
                kind, exit_code, ..
            }) => Some(Self::PromptMark {
                kind: *kind,
                exit_code: *exit_code,
                command: None,
            }),
            crabitty_core::PaneEvent::Engine(V::Notification { title, body, .. }) => {
                Some(Self::Notification {
                    title: title.clone(),
                    body: body.clone(),
                })
            }
            crabitty_core::PaneEvent::Exited(s) => Some(Self::Exited {
                code: s.as_ref().and_then(|s| s.code),
                signal: s.as_ref().and_then(|s| s.signal),
            }),
            _ => None,
        }
    }
}

/// A pane's last-output clock, touched by the daemon wherever it learns
/// that output arrived (the pane's waker): one atomic swap and compare per
/// call. Read by the bus thread's monitor tick.
#[derive(Debug)]
pub struct OutputClock {
    last: AtomicU64,
    /// Quiet period before the latest output that ended a quiet stretch
    /// of at least [`QUIET_FOR`]; 0 when none is pending.
    quiet: AtomicU64,
}

impl OutputClock {
    /// A clock that last saw output at `now_ms` (pane start).
    #[must_use]
    pub fn new(now_ms: u64) -> Self {
        Self {
            last: AtomicU64::new(now_ms),
            quiet: AtomicU64::new(0),
        }
    }

    /// Output arrived at `now_ms`.
    pub fn touch_at(&self, now_ms: u64) {
        let prev = self.last.swap(now_ms, Ordering::AcqRel);
        let gap = now_ms.saturating_sub(prev);
        if gap >= QUIET_FOR.as_millis() as u64 {
            self.quiet.store(gap, Ordering::Release);
        }
    }

    /// Output arrived now.
    pub fn touch(&self) {
        self.touch_at(super::log::now_ms());
    }

    fn last(&self) -> u64 {
        self.last.load(Ordering::Acquire)
    }

    fn take_quiet(&self) -> u64 {
        self.quiet.swap(0, Ordering::AcqRel)
    }
}

#[derive(Debug)]
struct PaneState {
    info: PaneInfo,
    clock: Arc<OutputClock>,
    last_bell: Option<u64>,
    command_started: Option<(u64, Option<String>)>,
    /// The output time a `silence` was raised for.
    silence_raised_for: Option<u64>,
}

/// The output clocks of every pane the daemon reported, shared by the
/// actor's threads (which touch them) and the bus thread (which reads
/// them).
pub type Clocks = Arc<std::sync::Mutex<HashMap<u64, Arc<OutputClock>>>>;

/// Per-pane raising state.
#[derive(Debug, Default)]
pub struct PaneTracker {
    panes: HashMap<u64, PaneState>,
    clocks: Clocks,
}

/// The `command.finished` threshold (12.2's `notify.long_command`; zero
/// turns it off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongCommand(pub Duration);

/// The clock of `pane` in `clocks`, created at `now_ms` when new.
pub fn clock_of(clocks: &Clocks, pane: PaneId, now_ms: u64) -> Arc<OutputClock> {
    clocks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(pane.0)
        .or_insert_with(|| Arc::new(OutputClock::new(now_ms)))
        .clone()
}

impl PaneTracker {
    /// Empty.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The shared clock map.
    #[must_use]
    pub fn clocks(&self) -> Clocks {
        self.clocks.clone()
    }

    /// The pane's output clock (created at `now_ms` when new).
    pub fn clock(&mut self, pane: PaneId, now_ms: u64) -> Arc<OutputClock> {
        clock_of(&self.clocks, pane, now_ms)
    }

    /// Sets or updates a pane's facts.
    pub fn set(&mut self, info: PaneInfo, now_ms: u64) {
        let clock = self.clock(info.pane, now_ms);
        match self.panes.get_mut(&info.pane.0) {
            Some(s) => s.info = info,
            None => {
                self.panes.insert(
                    info.pane.0,
                    PaneState {
                        info,
                        clock,
                        last_bell: None,
                        command_started: None,
                        silence_raised_for: None,
                    },
                );
            }
        }
    }

    /// A pane is gone (its exit, if any, was signalled before).
    pub fn remove(&mut self, pane: PaneId) {
        self.panes.remove(&pane.0);
        self.clocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&pane.0);
    }

    /// The pane's facts.
    #[must_use]
    pub fn info(&self, pane: PaneId) -> Option<&PaneInfo> {
        self.panes.get(&pane.0).map(|s| &s.info)
    }

    /// Whether the bus knows the pane.
    #[must_use]
    pub fn contains(&self, pane: PaneId) -> bool {
        self.panes.contains_key(&pane.0)
    }

    /// The events a pane signal raises (at most one).
    pub fn signal(
        &mut self,
        host: &HostRef,
        pane: PaneId,
        sig: PaneSignal,
        long: LongCommand,
        now_ms: u64,
    ) -> Option<Event> {
        let s = self.panes.get_mut(&pane.0)?;
        match sig {
            PaneSignal::Bell => {
                if s.last_bell
                    .is_some_and(|t| now_ms >= t && now_ms - t < BELL_INTERVAL.as_millis() as u64)
                {
                    return None;
                }
                s.last_bell = Some(now_ms);
                Some(pane_event(
                    host,
                    &s.info,
                    EventKind::Bell,
                    Map::new(),
                    now_ms,
                ))
            }
            PaneSignal::PromptMark {
                kind,
                exit_code,
                command,
            } => match kind {
                PromptKind::OutputStart => {
                    s.command_started = Some((now_ms, command.map(|c| clip(&c, COMMAND_MAX))));
                    None
                }
                PromptKind::PromptStart => {
                    s.command_started = None;
                    None
                }
                PromptKind::CommandStart => None,
                PromptKind::CommandEnd => {
                    let (started, command) = s.command_started.take()?;
                    let duration = now_ms.saturating_sub(started);
                    let min = long.0.as_millis() as u64;
                    if min == 0 || duration < min {
                        return None;
                    }
                    let mut d = Map::new();
                    d.insert(
                        "exit_code".into(),
                        exit_code.map_or(Value::Null, Value::from),
                    );
                    d.insert("duration_ms".into(), duration.into());
                    d.insert("parked".into(), s.info.parked.into());
                    if let Some(c) = command {
                        d.insert("command".into(), c.into());
                    }
                    Some(pane_event(
                        host,
                        &s.info,
                        EventKind::CommandFinished,
                        d,
                        now_ms,
                    ))
                }
            },
            PaneSignal::Notification { title, body } => {
                let mut d = Map::new();
                d.insert("title".into(), clip(&title, TEXT_MAX).into());
                d.insert("body".into(), clip(&body, TEXT_MAX).into());
                Some(pane_event(host, &s.info, EventKind::OscNotify, d, now_ms))
            }
            PaneSignal::Exited { code, signal } => {
                let mut d = Map::new();
                d.insert("exit_code".into(), code.map_or(Value::Null, Value::from));
                d.insert("signal".into(), signal.map_or(Value::Null, Value::from));
                d.insert("parked".into(), s.info.parked.into());
                s.command_started = None;
                Some(pane_event(host, &s.info, EventKind::PaneExited, d, now_ms))
            }
        }
    }

    /// Whether a pane has a monitor on (the bus ticks only then; spec 22
    /// idle budget).
    #[must_use]
    pub fn monitored(&self) -> bool {
        self.panes
            .values()
            .any(|s| s.info.monitor_activity || s.info.monitor_silence_s > 0)
    }

    /// The monitors (12.2): `activity` for monitored panes whose output
    /// ended a quiet stretch, `silence` once per quiet stretch of a
    /// monitored pane's period. Called on the bus thread's tick.
    pub fn tick(&mut self, host: &HostRef, now_ms: u64) -> Vec<Event> {
        let mut out = Vec::new();
        for s in self.panes.values_mut() {
            let quiet = s.clock.take_quiet();
            if s.info.monitor_activity && quiet > 0 {
                let mut d = Map::new();
                d.insert("quiet_ms".into(), quiet.into());
                out.push(pane_event(host, &s.info, EventKind::Activity, d, now_ms));
            }
            let period = u64::from(s.info.monitor_silence_s) * 1000;
            let last = s.clock.last();
            if period > 0
                && now_ms.saturating_sub(last) >= period
                && s.silence_raised_for != Some(last)
            {
                s.silence_raised_for = Some(last);
                let mut d = Map::new();
                d.insert("seconds".into(), s.info.monitor_silence_s.into());
                out.push(pane_event(host, &s.info, EventKind::Silence, d, now_ms));
            }
        }
        out
    }

    /// `output.matched` for completed lines of a pane (13.3), honouring
    /// each trigger's cooldown per pane.
    pub fn lines(
        &self,
        host: &HostRef,
        triggers: &TriggerSet,
        cooldowns: &mut Cooldowns,
        pane: PaneId,
        lines: &[String],
        now: std::time::SystemTime,
    ) -> Vec<Event> {
        let Some(s) = self.panes.get(&pane.0) else {
            return Vec::new();
        };
        let now_ms = ms(now);
        let mut out = Vec::new();
        for line in lines {
            for m in triggers.matches(&s.info.session_name, line) {
                if !cooldowns.allow_trigger(&m.trigger, pane.0, triggers.cooldown(&m.trigger), now)
                {
                    continue;
                }
                let mut d = Map::new();
                d.insert("trigger".into(), m.trigger.into());
                d.insert("excerpt".into(), m.excerpt.into());
                out.push(pane_event(
                    host,
                    &s.info,
                    EventKind::OutputMatched,
                    d,
                    now_ms,
                ));
            }
        }
        out
    }
}

/// Milliseconds since the Unix epoch.
pub(crate) fn ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Clips untrusted text: sanitised (12.1) and cut to `max` bytes.
fn clip(s: &str, max: usize) -> String {
    sanitize(s, max)
}

/// The kind and the `data` of a quiet event (session-control spec 3.2).
/// `command` is cut to [`COMMAND_MAX`] bytes and left out when the record
/// has none; `dropped` is there only when events of this pane were over
/// their rate since the last one that passed. Every value comes from marks
/// a program printed: nothing here was checked against anything.
#[must_use]
pub fn quiet(q: &QuietEvent) -> (EventKind, Map<String, Value>) {
    let mut d = Map::new();
    let kind = match &q.what {
        Quiet::Prompt { after } => {
            d.insert("after".into(), after.map_or(Value::Null, Value::from));
            EventKind::ShellPrompt
        }
        Quiet::Started {
            record,
            command,
            started_ms,
        } => {
            d.insert("record".into(), (*record).into());
            if let Some(c) = command {
                d.insert("command".into(), clip(c, COMMAND_MAX).into());
            }
            d.insert("started_ms".into(), (*started_ms).into());
            EventKind::ShellCommandStarted
        }
        Quiet::Ended {
            record,
            end,
            exit_code,
            duration_ms,
            alt_screen,
            command,
        } => {
            d.insert("record".into(), (*record).into());
            d.insert("end".into(), end_name(*end).into());
            d.insert(
                "exit_code".into(),
                exit_code.map_or(Value::Null, Value::from),
            );
            d.insert("duration_ms".into(), (*duration_ms).into());
            d.insert("alt_screen".into(), (*alt_screen).into());
            if let Some(c) = command {
                d.insert("command".into(), clip(c, COMMAND_MAX).into());
            }
            EventKind::ShellCommandEnded
        }
    };
    if q.dropped > 0 {
        d.insert("dropped".into(), q.dropped.into());
    }
    (kind, d)
}

/// `data.end` of `shell.command_ended`: how a record was closed.
fn end_name(s: CommandState) -> &'static str {
    match s {
        // Never sent: an ended record is not running.
        CommandState::Running => "running",
        CommandState::Finished => "finished",
        CommandState::Superseded => "superseded",
        CommandState::PaneExited => "pane_exited",
    }
}

/// An event about a pane, with its session, tab and pane references.
#[must_use]
pub fn pane_event(
    host: &HostRef,
    p: &PaneInfo,
    kind: EventKind,
    data: Map<String, Value>,
    now_ms: u64,
) -> Event {
    let mut e = Event::new(kind, Origin::Daemon, host.clone(), now_ms);
    e.session = Some(SessionRef {
        id: p.session.0,
        name: clip(&p.session_name, TEXT_MAX),
    });
    e.tab = p.tab.as_ref().map(|(id, title)| TabRef {
        id: id.0,
        title: clip(title, TEXT_MAX),
    });
    e.pane = Some(PaneRef {
        id: p.pane.0,
        title: clip(&p.title, TEXT_MAX),
        cwd: p.cwd.as_deref().map(|c| clip(c, TEXT_MAX)),
        parked: p.parked,
    });
    e.data = data;
    e.untrusted = e.untrusted_paths();
    e
}

/// A daemon-raised event about the host itself (supporter-services 15:
/// `device.paired`, `service.*`, `sync.conflict`): no session; text fields
/// are clipped and the kind's untrusted fields marked.
#[must_use]
pub fn host_event(host: &HostRef, kind: EventKind, data: Map<String, Value>, now_ms: u64) -> Event {
    let mut e = Event::new(kind, Origin::Daemon, host.clone(), now_ms);
    e.data = data
        .into_iter()
        .map(|(k, v)| match v {
            Value::String(s) => (k, Value::String(clip(&s, TEXT_MAX))),
            other => (k, other),
        })
        .collect();
    e.untrusted = e.untrusted_paths();
    e
}

fn session_event(host: &HostRef, s: &SessionRef, kind: EventKind, now_ms: u64) -> Event {
    let mut e = Event::new(kind, Origin::Daemon, host.clone(), now_ms);
    e.session = Some(SessionRef {
        id: s.id,
        name: clip(&s.name, TEXT_MAX),
    });
    e
}

/// `session.created` (`resurrected`: from a dormant session, 5.10).
#[must_use]
pub fn session_created(host: &HostRef, s: &SessionRef, resurrected: bool, now_ms: u64) -> Event {
    let mut e = session_event(host, s, EventKind::SessionCreated, now_ms);
    e.data.insert("resurrected".into(), resurrected.into());
    e
}

/// Why a session ended (`session.exited`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionExitReason {
    /// Its last pane ended.
    Exited,
    /// `kill`.
    Killed,
    /// The daemon stopped.
    ServerExit,
    /// Everything of it was brought into another session (bring here): no
    /// program ended. The built-in notification rules say nothing about
    /// it (none of them is about `session.exited`).
    Merged,
}

/// `session.exited`.
#[must_use]
pub fn session_exited(
    host: &HostRef,
    s: &SessionRef,
    reason: SessionExitReason,
    now_ms: u64,
) -> Event {
    let mut e = session_event(host, s, EventKind::SessionExited, now_ms);
    let r = match reason {
        SessionExitReason::Exited => "exited",
        SessionExitReason::Killed => "killed",
        SessionExitReason::ServerExit => "server-exit",
        SessionExitReason::Merged => "merged",
    };
    e.data.insert("reason".into(), r.into());
    e
}

fn client_kind(k: ClientKind) -> &'static str {
    match k {
        ClientKind::Gui => "gui",
        ClientKind::Tui => "tui",
        ClientKind::Ctl => "ctl",
        ClientKind::Mobile => "mobile",
        ClientKind::Test => "test",
    }
}

fn transport(k: PeerKind) -> &'static str {
    match k {
        PeerKind::Local => "local",
        PeerKind::Ssh => "ssh",
        PeerKind::Tls => "tls",
        PeerKind::Broker => "broker",
        PeerKind::Shared => "shared",
    }
}

/// `client.reattached`: a client attached to an existing session (not a
/// resume within the grace period: the caller decides).
#[must_use]
pub fn client_reattached(
    host: &HostRef,
    s: &SessionRef,
    kind: ClientKind,
    role: Role,
    via: PeerKind,
    now_ms: u64,
) -> Event {
    let mut e = session_event(host, s, EventKind::ClientReattached, now_ms);
    e.data
        .insert("client_kind".into(), client_kind(kind).into());
    let role = match role {
        Role::ReadWrite => "read-write",
        Role::ReadOnly => "read-only",
    };
    e.data.insert("role".into(), role.into());
    e.data.insert("transport".into(), transport(via).into());
    e
}

/// Why a client left (`client.detached`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachReason {
    /// It detached.
    Detach,
    /// It was detached by another client.
    Kicked,
    /// Its slot expired after a lost transport.
    Lost,
    /// The daemon stopped.
    ServerExit,
}

/// `client.detached`.
#[must_use]
pub fn client_detached(
    host: &HostRef,
    s: &SessionRef,
    kind: ClientKind,
    reason: DetachReason,
    now_ms: u64,
) -> Event {
    let mut e = session_event(host, s, EventKind::ClientDetached, now_ms);
    e.data
        .insert("client_kind".into(), client_kind(kind).into());
    let r = match reason {
        DetachReason::Detach => "detach",
        DetachReason::Kicked => "kicked",
        DetachReason::Lost => "lost",
        DetachReason::ServerExit => "server-exit",
    };
    e.data.insert("reason".into(), r.into());
    e
}

/// The `host` of this daemon's events (12.1): the id is the first 8 bytes
/// of the daemon's key id in hex when it has an identity, else a random id
/// persisted as `<state_dir>/host-id`; the label is `sessiond.host_label`
/// or the host name; the tags are `sessiond.host_tags`.
///
/// # Errors
/// No random source for a new id, or the id could not be stored.
pub fn host_ref(
    state_dir: &std::path::Path,
    key_id: Option<[u8; 16]>,
    label: &str,
    tags: &[String],
) -> Result<HostRef, String> {
    let id = match key_id {
        Some(k) => hex(&k[..8]),
        None => persisted_host_id(state_dir)?,
    };
    let label = if label.is_empty() {
        host_name()
    } else {
        label.to_string()
    };
    Ok(HostRef {
        id,
        label: sanitize(&label, 255),
        tags: tags.to_vec(),
    })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The persisted host id: read like every other state file (no symbolic
/// link followed, ours, mode 0600, at most 16 bytes); missing or invalid,
/// a new random one is written atomically (a new file renamed over the
/// name, so never through a planted link). No random source: an error,
/// never a predictable id.
fn persisted_host_id(state_dir: &std::path::Path) -> Result<String, String> {
    const NAME: &str = "host-id";
    let p = state_dir.join(NAME);
    if std::fs::symlink_metadata(&p).is_ok()
        && let Ok(b) = crate::persist::read_private(&p, 16)
        && b.len() == 16
        && b.iter()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Ok(String::from_utf8_lossy(&b).into_owned());
    }
    let mut r = [0u8; 8];
    getrandom::getrandom(&mut r).map_err(|e| format!("no random source for the host id: {e}"))?;
    let id = hex(&r);
    std::fs::create_dir_all(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
    crate::persist::write_atomic(state_dir, NAME, id.as_bytes()).map_err(|e| e.to_string())?;
    Ok(id)
}

fn host_name() -> String {
    #[cfg(target_os = "macos")]
    {
        let name = rustix::system::uname();
        let s = name.nodename().to_string_lossy();
        let s = s.trim();
        if !s.is_empty() {
            return s.to_owned();
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    for v in ["HOSTNAME", "COMPUTERNAME"] {
        if let Some(s) = std::env::var_os(v).and_then(|s| s.into_string().ok())
            && !s.is_empty()
        {
            return s;
        }
    }
    "localhost".into()
}
