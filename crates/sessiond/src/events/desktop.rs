//! The desktop channel in the daemon (spec 14.4).
//!
//! - A client is connected: the notification goes to the actor as
//!   [`EventsMsg::Desktop`], which hands it to the session's most recently
//!   active GUI client (or any GUI, or an in-terminal client's status
//!   line); each client applies its own Phase 3 `[notifications]` policy.
//! - No client is connected: this daemon applies the same policy keys
//!   itself (WP-EVENTS' decision, spec 13.2 left it open: `enabled`, the
//!   per-type switches `osc`, `bell` and `command_finished_seconds`, `when`
//!   (nobody can see a pane with no client attached, so `unfocused`
//!   passes) and the Phase 3 rate limiter: 3 per pane with one back every
//!   10 s, 10 per minute in all, identical text from one pane within 5 s
//!   dropped). Then, when a session bus is reachable, the plugin tool's
//!   `notify-desktop` helper shows it (one process per notification,
//!   [`desktop_helper`] format); on a headless host it is dropped and
//!   logged. A nonzero exit or an answer that does not decode is a failed
//!   attempt (retried with the outbox's backoff); a notification older
//!   than [`STALE_AFTER`] is not shown any more.
//! - Windows: a preview that shows nothing and logs (14.4).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::model::Notifications;
use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::notify::{RateLimiter, format_duration, sanitize, text_key};
use crabitty_notify::desktop_helper::{self, DesktopRequest, DesktopStatus};
use crabitty_notify::{Delivery, DeliveryError, Event, EventKind, Origin};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::Notification;

use crate::msg::{DesktopAck, EventsMsg};

/// Longest summary, characters (the Phase 3 cap).
pub const TITLE_CHARS: usize = 64;
/// Longest body, characters (the Phase 3 cap).
pub const BODY_CHARS: usize = 256;
/// A desktop notification is not shown later than this after its event
/// (our choice: a toast about something a minute old misleads).
pub const STALE_AFTER: Duration = Duration::from_secs(60);
/// How long the helper may take (the 10 s delivery budget, 14.3).
pub const HELPER_TIMEOUT: Duration = Duration::from_secs(10);

/// The text a desktop notification shows for a delivery: summary, body
/// (ending with the source line `in <session>/<tab>`), urgency.
#[must_use]
pub fn desktop_text(d: &Delivery) -> (String, String, u8) {
    let e = d.shown_event();
    let s = |k: &str| e.data.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let tab = e
        .tab
        .as_ref()
        .map(|t| t.title.clone())
        .or_else(|| e.pane.as_ref().map(|p| p.title.clone()))
        .unwrap_or_default();
    let (title, first) = match &e.kind {
        EventKind::OscNotify => {
            let t = if s("title").is_empty() {
                tab.as_str()
            } else {
                s("title")
            };
            (t.to_string(), s("body").to_string())
        }
        EventKind::Bell => ("Bell".into(), String::new()),
        EventKind::CommandFinished => {
            let code = e.data.get("exit_code").and_then(serde_json::Value::as_i64);
            let t = match code {
                Some(n) if n != 0 => format!("Command failed (exit {n})"),
                _ => "Command finished".into(),
            };
            let ms = e
                .data
                .get("duration_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            (
                t,
                format!("Took {}", format_duration(Duration::from_millis(ms))),
            )
        }
        EventKind::PaneExited => {
            let parked = e.pane.as_ref().is_some_and(|p| p.parked);
            let t = if parked {
                "Parked task ended"
            } else {
                "Program ended"
            };
            let code = e.data.get("exit_code").and_then(serde_json::Value::as_i64);
            let first = match code {
                Some(n) => format!(
                    "{} (exit {n})",
                    e.pane.as_ref().map_or("", |p| p.title.as_str())
                ),
                None => e.pane.as_ref().map(|p| p.title.clone()).unwrap_or_default(),
            };
            (t.into(), first)
        }
        EventKind::OutputMatched => (s("trigger").to_string(), s("excerpt").to_string()),
        _ => {
            let r = d.render();
            let mut lines = r.splitn(2, '\n');
            let head = lines.next().unwrap_or_default().to_string();
            (head, lines.next().unwrap_or_default().to_string())
        }
    };
    let source = match (&e.session, e.tab.as_ref()) {
        (Some(sess), Some(t)) => format!("in {}/{}", sess.name, t.title),
        (Some(sess), None) => format!("in {}", sess.name),
        _ if !tab.is_empty() => format!("in {tab}"),
        _ => format!("on {}", e.host.label),
    };
    let source = sanitize(&source, 64);
    let title = sanitize(&title, TITLE_CHARS);
    let title = if title.is_empty() {
        e.kind.as_type()
    } else {
        title
    };
    let room = BODY_CHARS - source.chars().count() - 1;
    let first = sanitize(&first, room);
    let body = if first.is_empty() {
        source
    } else {
        format!("{first}\n{source}")
    };
    (title, body, 1)
}

/// Whether the Phase 3 `[notifications]` switches let this event's kind
/// reach the desktop (no rate limit, no focus rule).
#[must_use]
pub fn policy_wants(c: &Notifications, e: &Event) -> bool {
    if !c.enabled {
        return false;
    }
    match e.kind {
        EventKind::OscNotify => c.osc,
        EventKind::Bell => c.bell,
        EventKind::CommandFinished => {
            let ms = e
                .data
                .get("duration_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            c.command_finished_seconds > 0 && ms >= u64::from(c.command_finished_seconds) * 1000
        }
        _ => true,
    }
}

/// Runs the helper: the request on its standard input, the answer read
/// from its standard output (bounded), killed after `timeout`.
pub trait HelperRunner: Send + Sync {
    /// Shows one notification.
    fn show(&self, r: &DesktopRequest) -> Result<(), DeliveryError>;
}

/// The plugin tool's `notify-desktop` subcommand.
#[derive(Clone, Debug)]
pub struct ToolHelper {
    /// The plugin tool executable.
    pub program: PathBuf,
    /// Its time budget.
    pub timeout: Duration,
}

fn failed(retryable: bool, m: impl Into<String>) -> DeliveryError {
    DeliveryError {
        retryable,
        message: m.into(),
    }
}

/// Largest well-formed answer.
const ANSWER_MAX: usize = 4 + 1 + 4 + desktop_helper::BODY_MAX;

impl HelperRunner for ToolHelper {
    fn show(&self, r: &DesktopRequest) -> Result<(), DeliveryError> {
        let mut child = Command::new(&self.program)
            .arg("notify-desktop")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| failed(true, format!("starting the notification helper: {e}")))?;
        let req = desktop_helper::encode_request(r);
        if let Some(mut i) = child.stdin.take() {
            // A helper that exits early closes its end: the answer decides.
            let _ = i.write_all(&req);
        }
        // The answer is read on a thread so a helper (or a child of it)
        // that keeps its output open cannot hold this worker.
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(o) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = o.take(ANSWER_MAX as u64 + 1).read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if start.elapsed() < self.timeout => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let Some(status) = status else {
            return Err(failed(true, "the notification helper timed out"));
        };
        let answer = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        if !status.success() {
            return Err(failed(
                true,
                format!("the notification helper failed ({status})"),
            ));
        }
        let resp = desktop_helper::decode_response(&answer)
            .map_err(|e| failed(true, format!("the notification helper's answer: {e}")))?;
        match resp.status {
            DesktopStatus::Shown => Ok(()),
            DesktopStatus::NoService => Err(failed(
                false,
                format!("no notification service: {}", resp.message),
            )),
            DesktopStatus::Failed => Err(failed(true, format!("not shown: {}", resp.message))),
        }
    }
}

/// Whether a session bus is reachable (`DBUS_SESSION_BUS_ADDRESS`, else
/// `$XDG_RUNTIME_DIR/bus`), with an explicit environment lookup.
#[must_use]
pub fn session_bus_reachable(env: &dyn Fn(&str) -> Option<String>) -> bool {
    if env("DBUS_SESSION_BUS_ADDRESS").is_some_and(|s| !s.is_empty()) {
        return true;
    }
    env("XDG_RUNTIME_DIR").is_some_and(|d| {
        !d.is_empty() && std::fs::symlink_metadata(PathBuf::from(d).join("bus")).is_ok()
    })
}

/// How long a delivery waits for the actor to say whether a GUI client
/// took it.
pub const ACK_WAIT: Duration = Duration::from_secs(2);

/// The daemon's desktop channel.
pub struct DesktopChannel {
    /// Any client connected (from the presence facts).
    pub app_running: Arc<AtomicBool>,
    /// To the actor.
    pub to_actor: Arc<dyn Fn(EventsMsg) + Send + Sync>,
    /// `[notifications]` (hot-reloaded).
    pub policy: Mutex<Notifications>,
    /// The Phase 3 limiter, for the helper path.
    pub limiter: Mutex<RateLimiter>,
    /// The helper; `None`: none configured (dropped and logged).
    pub helper: Option<Box<dyn HelperRunner>>,
    /// Whether a session bus is reachable (checked per notification).
    pub bus: Box<dyn Fn() -> bool + Send + Sync>,
    /// Wall clock, ms.
    pub now_ms: Box<dyn Fn() -> u64 + Send + Sync>,
}

impl std::fmt::Debug for DesktopChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopChannel")
            .field("app_running", &self.app_running)
            .finish_non_exhaustive()
    }
}

impl DesktopChannel {
    /// Delivers one desktop notification.
    pub fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
        let now = (self.now_ms)();
        if now.saturating_sub(d.event.time_ms) > STALE_AFTER.as_millis() as u64 {
            return Err(failed(false, "not shown: older than a minute"));
        }
        let (title, body, urgency) = desktop_text(d);
        if self.app_running.load(Ordering::Acquire) {
            let plugin = match &d.event.origin {
                Origin::Plugin(id) => Some(id.clone()),
                _ => None,
            };
            // The facts may be stale (the last client went away since):
            // the actor answers whether a GUI client took it, and when
            // none did the helper path below shows it (no lost
            // notification between a client leaving and the facts update).
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            (self.to_actor)(EventsMsg::Desktop {
                session: d.event.session.as_ref().map(|s| SessionId(s.id)),
                delivery: Notification {
                    event_id: d.event.id.clone(),
                    title: title.clone(),
                    body: body.clone(),
                    urgency,
                    session: d.event.session.as_ref().map(|s| SessionId(s.id)),
                    pane: d.event.pane.as_ref().map(|p| PaneId(p.id)),
                    plugin,
                },
                taken: DesktopAck(Some(tx)),
            });
            match rx.recv_timeout(ACK_WAIT) {
                // Taken, or no answer (an actor that is gone or busy for
                // seconds): counted as delivered, as before the answer.
                Ok(true) | Err(_) => return Ok(()),
                Ok(false) => {}
            }
        }
        if cfg!(windows) {
            return Err(failed(
                false,
                "not shown: no client connected (Windows daemon preview)",
            ));
        }
        let policy = self
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !policy_wants(&policy, &d.event) {
            return Err(failed(false, "not shown: [notifications] policy"));
        }
        // A retry was let through the limiter on its first attempt.
        let pane = CorePaneId(d.event.pane.as_ref().map_or(0, |p| p.id));
        if d.attempt == 0
            && !self
                .limiter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allow(pane, text_key(&title, &body), Instant::now())
        {
            return Err(failed(false, "not shown: rate limit"));
        }
        let Some(helper) = &self.helper else {
            return Err(failed(false, "not shown: no notification helper"));
        };
        if !(self.bus)() {
            return Err(failed(false, "not shown: no session bus (headless host)"));
        }
        helper.show(&DesktopRequest {
            title: clip_bytes(&title, desktop_helper::TITLE_MAX),
            body: clip_bytes(&body, desktop_helper::BODY_MAX),
            urgency,
        })
    }
}

fn clip_bytes(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
