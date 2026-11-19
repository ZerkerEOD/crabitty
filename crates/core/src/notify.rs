//! Local desktop notifications (`docs/specs/daily-driver.md` section 11;
//! owner spec 5.10, local part only).
//!
//! The core decides whether and what to notify ([`NotifyPolicy`],
//! [`RateLimiter`]); the shell only delivers a [`DesktopNotification`]
//! through [`Host::show_notification`](crate::Host::show_notification)
//! (Linux: `org.freedesktop.Notifications` over the session bus, or the
//! notification portal inside Flatpak; Windows: a toast) and reports a
//! click back with the [`NotificationId`], which [`Activations`] maps to
//! the pane. Phase 4 and 5 add the rules engine and remote channels behind
//! the same event types; this module is the "desktop" channel and its
//! client-side policy.
//!
//! How the window uses it (package W):
//! 1. For each vt-core `Event::Notification` (OSC 9, 99, 777) build
//!    [`Trigger::Program`]; for `Event::Bell` [`Trigger::Bell`]; feed every
//!    `Event::PromptMark` to the pane's [`CommandClock`], which returns a
//!    [`Trigger::CommandFinished`] on `D` after `C`.
//! 2. Call [`NotifyPolicy::decide`] with one process-wide [`RateLimiter`]
//!    and the UI clock's `Instant`.
//! 3. On [`Decision::Show`], [`Activations::record`] it, then
//!    `Host::show_notification`. On [`Decision::Drop`] for a program or
//!    bell trigger in a pane the user cannot see, still set the tab's bell
//!    marker (spec 11.3).
//! 4. On a click, [`Activations::resolve`] gives the window, tab and pane
//!    to focus. When a pane closes, call [`RateLimiter::forget`] and
//!    [`Activations::forget_pane`].
//!
//! Everything a program sends is untrusted: text is plain text with
//! control and bidirectional-formatting characters removed and capped
//! ([`sanitize`]); the body always ends with the source tab ("in <tab
//! title>") so a program cannot pass itself off as another application;
//! the limiter cannot be outrun by a flood (per-pane and per-process
//! buckets, duplicate suppression).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crabitty_config::model::NotifyWhen;
use crabitty_vt_core::grid::PromptKind;

use crate::layout::{PaneId, TabId, WindowId};

/// Longest summary line, in characters (spec 11.2).
pub const TITLE_MAX_CHARS: usize = 64;
/// Longest body, in characters (spec 11.2).
pub const BODY_MAX_CHARS: usize = 256;
/// Characters of the tab title quoted in a body (our choice: a long tab
/// title must not crowd out the program's text).
pub const TAB_TITLE_MAX_CHARS: usize = 48;

/// Per-pane bucket size (spec 11.3).
pub const PANE_BURST: u32 = 3;
/// One per-pane token comes back after this long (spec 11.3).
pub const PANE_REFILL: Duration = Duration::from_secs(10);
/// Notifications per process within [`GLOBAL_WINDOW`] (spec 11.3).
pub const GLOBAL_MAX: usize = 10;
/// The per-process window (spec 11.3: "10 per minute").
pub const GLOBAL_WINDOW: Duration = Duration::from_secs(60);
/// Identical title and body from one pane within this long are dropped
/// (spec 11.3).
pub const DUPLICATE_WINDOW: Duration = Duration::from_secs(5);
/// Shown notifications remembered per pane for duplicate suppression (our
/// choice; at most [`PANE_BURST`] plus refills fit in the window anyway).
const RECENT_PER_PANE: usize = 8;
/// Notifications [`Activations`] remembers (our choice).
pub const ACTIVATIONS_MAX: usize = 128;

/// What triggered a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// OSC 9, OSC 99 or OSC 777 from the program.
    Program {
        /// Title (empty for OSC 9).
        title: String,
        /// Body.
        body: String,
        /// OSC 99 `u` (0 low, 1 normal, 2 critical); `None` when the
        /// program named none (always for OSC 9 and OSC 777).
        urgency: Option<u8>,
    },
    /// BEL (`notifications.bell`).
    Bell,
    /// A command ran at least `notifications.command_finished_seconds`
    /// (OSC 133 C to D, timed by the terminal's clock).
    CommandFinished {
        /// How long it ran.
        duration: Duration,
        /// Exit status from `OSC 133 ; D ; n`, if the shell sent one.
        exit_code: Option<i32>,
    },
    /// A background-task notice worded by the core: a parked task
    /// finished or its program ended, or a shell job finished
    /// (`docs/specs/background-tasks.md` 4.3, 7.3). The window decides
    /// whether it is wanted (`parking.notify`, `jobs.notify`); the policy
    /// still applies `notifications.enabled`, `when` and the rate limits.
    Background {
        /// Summary ("Parked task finished").
        title: String,
        /// First body line (the task's title and status); the source line
        /// is added as for every notification.
        body: String,
    },
}

/// Identifies one shown notification, for activation and replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NotificationId(pub u64);

/// What the shell shows. Every string is plain text: the shell escapes it
/// for the platform (freedesktop body markup, toast XML).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopNotification {
    /// Identity.
    pub id: NotificationId,
    /// Summary line: the program's title, else the tab's title (at most 64
    /// characters, control characters removed).
    pub title: String,
    /// Body (at most 256 characters). Its last line is always
    /// `in <tab title>`, which names the source tab (spec 11.2); lines are
    /// separated by `\n`.
    pub body: String,
    /// Which pane it is about.
    pub source: (WindowId, TabId, PaneId),
    /// Replace an earlier notification of the same pane instead of adding
    /// one (the command-finished case).
    pub replaces: Option<NotificationId>,
    /// Urgency the program asked for (OSC 99 `u`: 0 low, 1 normal, 2
    /// critical); `None` for the platform default. Shells map it to the
    /// freedesktop `urgency` hint (0, 1, 2: the same values) and to toast
    /// delivery (0: no pop-up, 2: high priority); it never bypasses the
    /// policy or the rate limits.
    pub urgency: Option<u8>,
}

/// Whether the user can see the pane now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visibility {
    /// The window has keyboard focus.
    pub window_focused: bool,
    /// The pane's tab is the selected tab of its window.
    pub tab_selected: bool,
}

impl Visibility {
    /// The user is looking at the pane: focused window, selected tab.
    pub fn seen(self) -> bool {
        self.window_focused && self.tab_selected
    }
}

/// The policy's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Show it.
    Show(DesktopNotification),
    /// Not now (policy, focus or rate limit).
    Drop,
}

/// Client-side policy from `[notifications]`.
#[derive(Clone, Debug, PartialEq)]
pub struct NotifyPolicy {
    /// The config section.
    pub config: crabitty_config::model::Notifications,
}

impl NotifyPolicy {
    /// Decides for one trigger of `pane` (spec section 11.2: enabled and
    /// per-trigger switches, the focus rule, then the rate limiter).
    ///
    /// Text (spec 11.1, 11.2; wording our choice):
    /// - program: title = the program's title, else the tab title; body =
    ///   the program's body, then `in <tab title>`;
    /// - bell: title `Bell`, body `in <tab title>`;
    /// - command: title `Command finished` or `Command failed (exit N)`,
    ///   body `Took <duration>` then `in <tab title>`; the command line is
    ///   never included (it may hold secrets). It replaces the pane's
    ///   previous command notification.
    pub fn decide(
        &self,
        trigger: &Trigger,
        source: (WindowId, TabId, PaneId),
        tab_title: &str,
        visibility: Visibility,
        limiter: &mut RateLimiter,
        now: Instant,
    ) -> Decision {
        let c = &self.config;
        if !c.enabled {
            return Decision::Drop;
        }
        let wanted = match trigger {
            Trigger::Program { .. } => c.osc,
            Trigger::Bell => c.bell,
            Trigger::CommandFinished { duration, .. } => {
                c.command_finished_seconds > 0
                    && *duration >= Duration::from_secs(u64::from(c.command_finished_seconds))
            }
            Trigger::Background { .. } => true,
        };
        if !wanted || (c.when == NotifyWhen::Unfocused && visibility.seen()) {
            return Decision::Drop;
        }
        let (title, body) = text(trigger, tab_title);
        let pane = source.2;
        if !limiter.allow(pane, text_key(&title, &body), now) {
            return Decision::Drop;
        }
        let id = limiter.next_id();
        let replaces = match trigger {
            Trigger::CommandFinished { .. } => limiter.last_command.insert(pane, id),
            _ => None,
        };
        let urgency = match trigger {
            Trigger::Program { urgency, .. } => urgency.filter(|u| *u <= 2),
            _ => None,
        };
        Decision::Show(DesktopNotification {
            id,
            title,
            body,
            source,
            replaces,
            urgency,
        })
    }
}

/// The title and body for `trigger`, sanitised and capped.
fn text(trigger: &Trigger, tab_title: &str) -> (String, String) {
    let tab = sanitize(tab_title, TAB_TITLE_MAX_CHARS);
    let tab_line = if tab.is_empty() {
        "in a terminal tab".to_owned()
    } else {
        format!("in {tab}")
    };
    let (title, first) = match trigger {
        Trigger::Program { title, body, .. } => {
            let t = sanitize(title, TITLE_MAX_CHARS);
            let t = if t.is_empty() {
                sanitize(tab_title, TITLE_MAX_CHARS)
            } else {
                t
            };
            (t, body.as_str().to_owned())
        }
        Trigger::Bell => ("Bell".to_owned(), String::new()),
        Trigger::CommandFinished {
            duration,
            exit_code,
        } => {
            let t = match exit_code {
                Some(n) if *n != 0 => format!("Command failed (exit {n})"),
                _ => "Command finished".to_owned(),
            };
            (t, format!("Took {}", format_duration(*duration)))
        }
        Trigger::Background { title, body } => (sanitize(title, TITLE_MAX_CHARS), body.clone()),
    };
    // The tab line always fits: the program's text gets what is left.
    let room = BODY_MAX_CHARS - tab_line.chars().count() - 1;
    let first = sanitize(&first, room);
    let body = if first.is_empty() {
        tab_line
    } else {
        format!("{first}\n{tab_line}")
    };
    (title, body)
}

/// `42s`, `3m 05s`, `2h 03m` (our choice).
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

/// Untrusted text made safe to show as plain text: control characters
/// (C0, DEL, C1) and bidirectional formatting characters (U+061C, U+200E,
/// U+200F, U+202A..=U+202E, U+2066..=U+2069, which could reorder what the
/// user reads; our choice) removed, runs of whitespace (line breaks and
/// tabs included, so program text is one line) collapsed to one space, trimmed, and cut to `max_chars` characters with `…` as the last
/// one when cut.
pub fn sanitize(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut pending_space = false;
    let mut cut = false;
    for c in text.chars() {
        if c.is_whitespace() {
            pending_space = count > 0;
            continue;
        }
        if c.is_control() || is_bidi_control(c) {
            continue;
        }
        let need = 1 + usize::from(pending_space);
        if count + need > max_chars {
            cut = true;
            break;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(c);
        count += 1;
    }
    if cut && max_chars > 0 {
        // Make room for the ellipsis.
        while count >= max_chars {
            out.pop();
            count -= 1;
        }
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
        out.push('…');
    }
    out
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// The duplicate-suppression key of a title and body.
pub fn text_key(title: &str, body: &str) -> u64 {
    let mut h = DefaultHasher::new();
    title.hash(&mut h);
    body.hash(&mut h);
    h.finish()
}

/// One pane's bucket and recent notifications.
#[derive(Clone, Debug)]
struct PaneBucket {
    tokens: u32,
    /// When the next token's refill period started.
    refilled: Instant,
    /// Keys and times of notifications shown, newest last.
    recent: VecDeque<(u64, Instant)>,
}

/// Token buckets: per pane (burst 3, one token per 10 s) and per process
/// (10 per minute, a sliding window), plus duplicate suppression (same
/// title and body as one shown from the same pane within 5 s). Spec
/// section 11.3. Also hands out [`NotificationId`]s and remembers each
/// pane's last command notification for replacement.
///
/// Time comes only from the `now` arguments (no clock is read), so tests
/// drive it with a fake clock; a `now` earlier than one seen before counts
/// as no time passing.
#[derive(Clone, Debug, Default)]
pub struct RateLimiter {
    panes: HashMap<PaneId, PaneBucket>,
    global: VecDeque<Instant>,
    next_id: u64,
    last_command: HashMap<PaneId, NotificationId>,
}

impl RateLimiter {
    /// Takes a token for `pane` if one is available. `key` identifies the
    /// text ([`text_key`]); a key shown from the same pane within
    /// [`DUPLICATE_WINDOW`] is refused without using a token. Both the
    /// pane's and the process's budget must allow it; a refusal uses
    /// neither.
    pub fn allow(&mut self, pane: PaneId, key: u64, now: Instant) -> bool {
        while self
            .global
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= GLOBAL_WINDOW)
        {
            self.global.pop_front();
        }
        let bucket = self.panes.entry(pane).or_insert(PaneBucket {
            tokens: PANE_BURST,
            refilled: now,
            recent: VecDeque::new(),
        });
        // Refill whole periods, keeping the remainder.
        if bucket.tokens >= PANE_BURST {
            bucket.refilled = bucket.refilled.max(now);
        } else {
            let elapsed = now.saturating_duration_since(bucket.refilled);
            let periods = elapsed.as_nanos() / PANE_REFILL.as_nanos();
            let periods = u32::try_from(periods).unwrap_or(u32::MAX);
            if periods > 0 {
                bucket.tokens = bucket.tokens.saturating_add(periods).min(PANE_BURST);
                bucket.refilled = if bucket.tokens >= PANE_BURST {
                    now
                } else {
                    bucket.refilled + PANE_REFILL * periods
                };
            }
        }
        while bucket
            .recent
            .front()
            .is_some_and(|(_, t)| now.saturating_duration_since(*t) >= DUPLICATE_WINDOW)
        {
            bucket.recent.pop_front();
        }
        if bucket.recent.iter().any(|(k, _)| *k == key)
            || bucket.tokens == 0
            || self.global.len() >= GLOBAL_MAX
        {
            return false;
        }
        if bucket.tokens == PANE_BURST {
            // The refill period starts with the first token taken.
            bucket.refilled = now;
        }
        bucket.tokens -= 1;
        if bucket.recent.len() >= RECENT_PER_PANE {
            bucket.recent.pop_front();
        }
        bucket.recent.push_back((key, now));
        self.global.push_back(now);
        true
    }

    /// Drops everything kept for a closed pane (memory stays bounded by
    /// the panes alive).
    pub fn forget(&mut self, pane: PaneId) {
        self.panes.remove(&pane);
        self.last_command.remove(&pane);
    }

    /// A fresh id (never 0, never reused within the process).
    fn next_id(&mut self) -> NotificationId {
        self.next_id += 1;
        NotificationId(self.next_id)
    }
}

/// Times commands from shell-integration marks (spec 7.1: the terminal,
/// not the shell, times C to D with the UI clock). One per pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommandClock {
    started: Option<Instant>,
}

impl CommandClock {
    /// Feeds one `Event::PromptMark`. `C` (output start) starts the clock;
    /// `D` (command end) after a `C` returns
    /// [`Trigger::CommandFinished`] with the time since `C`; a `D` without
    /// a `C` (empty command line) and an `A` that arrives while a command
    /// runs (the shell lost its `D`) give nothing. Whether the duration is
    /// long enough is the policy's question.
    pub fn mark(
        &mut self,
        kind: PromptKind,
        exit_code: Option<i32>,
        now: Instant,
    ) -> Option<Trigger> {
        match kind {
            PromptKind::OutputStart => {
                self.started = Some(now);
                None
            }
            PromptKind::CommandEnd => self.started.take().map(|t| Trigger::CommandFinished {
                duration: now.saturating_duration_since(t),
                exit_code,
            }),
            PromptKind::PromptStart => {
                self.started = None;
                None
            }
            PromptKind::CommandStart => None,
        }
    }
}

/// Which pane each shown notification is about, for clicks. Remembers the
/// last [`ACTIVATIONS_MAX`] notifications; a click on an older one does
/// nothing.
#[derive(Clone, Debug, Default)]
pub struct Activations {
    shown: VecDeque<(NotificationId, (WindowId, TabId, PaneId))>,
}

impl Activations {
    /// Remembers a notification that is being shown. A notification that
    /// replaces another takes its place.
    pub fn record(&mut self, n: &DesktopNotification) {
        if let Some(old) = n.replaces {
            self.shown.retain(|(id, _)| *id != old);
        }
        if self.shown.len() >= ACTIVATIONS_MAX {
            self.shown.pop_front();
        }
        self.shown.push_back((n.id, n.source));
    }

    /// The window, tab and pane to focus for a click on `id`, if known.
    /// The caller checks that the pane still exists (it may have moved to
    /// another tab: look it up by pane id).
    pub fn resolve(&self, id: NotificationId) -> Option<(WindowId, TabId, PaneId)> {
        self.shown.iter().find(|(i, _)| *i == id).map(|(_, s)| *s)
    }

    /// Forgets the notifications of a closed pane.
    pub fn forget_pane(&mut self, pane: PaneId) {
        self.shown.retain(|(_, s)| s.2 != pane);
    }
}

// ------------------------------------------------------------ local events

/// The built-in default rules (`docs/specs/remote-sessions.md` 13.2, 21:
/// `notify.default_rules = true`) as the window carries them out: each
/// names an event type and the built-in `desktop` channel and has no
/// conditions, and the desktop channel of a local pane is the Phase 3 path
/// above ([`NotifyPolicy`], [`RateLimiter`], [`Activations`]; spec 14.4).
/// So the window shows these triggers inline, exactly as Phase 3 did, and
/// the GUI's rule engine (the [`LocalEvents`] implementation) never
/// delivers them to `desktop` a second time. The names are the `notify`
/// crate's (`RuleSet::default_rules`, without its `builtin:` prefix); the
/// GUI's tests check that the two lists agree.
pub const BUILTIN_DESKTOP_RULES: [(&str, &str); 4] = [
    ("command-finished", "command.finished"),
    ("bell", "bell"),
    ("program-notification", "osc.notify"),
    // The background-tasks notice of a parked pane whose program ended
    // (`Trigger::Background`, `parking.notify`).
    ("parked-pane-exited", "pane.exited"),
];

/// Whether the window's inline Phase 3 path is the desktop delivery of an
/// event of type `event_type` (`parked`: the pane is parked), given
/// `notify.default_rules`. With the default rules off, a user rule that
/// names `desktop` reaches the window through [`LocalEvents::take_desktop`]
/// instead. A parked pane's exit notice is the background-tasks
/// feature's own (`parking.notify`) and stays inline either way.
pub fn shown_inline(event_type: &str, parked: bool, default_rules: bool) -> bool {
    match event_type {
        "pane.exited" => parked,
        "command.finished" | "bell" | "osc.notify" => default_rules,
        _ => false,
    }
}

/// A desktop delivery a user rule made for a local pane (spec 14.4: the
/// desktop channel of a local pane is the Phase 3 path): the window shows
/// it through [`NotifyPolicy`] and the process's [`RateLimiter`] like any
/// other trigger, so a rule cannot outrun the Phase 3 limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleDesktop {
    /// The window of the pane.
    pub window: WindowId,
    /// The pane.
    pub pane: PaneId,
    /// What to show: the Phase 3 trigger of the event's type
    /// (`Program`, `Bell`, `CommandFinished`), else a
    /// [`Trigger::Background`] worded from the event (untrusted text
    /// sanitised again by the policy).
    pub trigger: Trigger,
}

/// The GUI executable's local event bus (spec 12.3): implemented with the
/// `notify` crate by `crates/gui` (and the Windows shell), installed with
/// [`set_local_events`] before the first window opens. The core never
/// links the `notify` crate; it reports local panes' events through the
/// [`LocalEventSink`](crate::session::LocalEventSink) half and collects
/// rule-made desktop deliveries back through this trait. Every method
/// returns at once (the work runs on the bus's own threads).
pub trait LocalEvents: crate::session::LocalEventSink {
    /// The configuration (`[notify]`, `[notifications]`, the event rate),
    /// at the first frame and on every reload. A rule set with invalid
    /// entries keeps the previous one (spec 13.2).
    fn configure(&self, config: &crabitty_config::Config);
    /// A window's presence (spec 12.4), keyed by the window so several
    /// windows do not overwrite each other.
    fn window_presence(&self, window: WindowId, p: crate::session::Presence);
    /// The waker of a window, for rule-made desktop deliveries
    /// (`None`: the window is gone).
    fn window_waker(&self, window: WindowId, waker: Option<std::sync::Arc<dyn crate::Waker>>);
    /// The rule-made desktop deliveries for `window`, oldest first.
    fn take_desktop(&self, window: WindowId) -> Vec<RuleDesktop>;
    /// The GUI plugin host's notification channel kinds (spec 14.1:
    /// channel plugins for local rules run in the GUI's plugin host), each
    /// time the host starts or stops (`None`). Default: ignored.
    fn set_notify_kinds(&self, kinds: Option<std::sync::Arc<dyn crate::plugins::NotifyKinds>>) {
        let _ = kinds;
    }
}

static LOCAL_EVENTS: std::sync::Mutex<Option<std::sync::Arc<dyn LocalEvents>>> =
    std::sync::Mutex::new(None);

/// Installs the process's local event bus (the GUI executable, at start;
/// installing it starts nothing: the bus loads at its first use, after the
/// first frame, spec 12.3).
pub fn set_local_events(events: std::sync::Arc<dyn LocalEvents>) {
    *LOCAL_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(events);
}

/// The installed local event bus, if any (windows take it when created).
pub fn local_events() -> Option<std::sync::Arc<dyn LocalEvents>> {
    LOCAL_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::model::Notifications;

    const SRC: (WindowId, TabId, PaneId) = (WindowId(1), TabId(2), PaneId(3));
    const HIDDEN: Visibility = Visibility {
        window_focused: false,
        tab_selected: true,
    };
    const SEEN: Visibility = Visibility {
        window_focused: true,
        tab_selected: true,
    };

    fn policy() -> NotifyPolicy {
        NotifyPolicy {
            config: Notifications::default(),
        }
    }

    fn program(title: &str, body: &str) -> Trigger {
        Trigger::Program {
            title: title.into(),
            body: body.into(),
            urgency: None,
        }
    }

    fn shown(d: Decision) -> DesktopNotification {
        match d {
            Decision::Show(n) => n,
            Decision::Drop => panic!("dropped"),
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn switches_and_focus_table() {
        let t0 = Instant::now();
        let long = Trigger::CommandFinished {
            duration: secs(10),
            exit_code: Some(0),
        };
        let short = Trigger::CommandFinished {
            duration: secs(9),
            exit_code: None,
        };
        // (config edit, trigger, visibility, shown?)
        type Edit = fn(&mut Notifications);
        let table: &[(Edit, Trigger, Visibility, bool)] = &[
            (|_| {}, program("t", "b"), HIDDEN, true),
            (|_| {}, program("t", "b"), SEEN, false),
            (
                |_| {},
                program("t", "b"),
                Visibility {
                    window_focused: true,
                    tab_selected: false,
                },
                true,
            ),
            (
                |c| c.when = NotifyWhen::Always,
                program("t", "b"),
                SEEN,
                true,
            ),
            (|c| c.enabled = false, program("t", "b"), HIDDEN, false),
            (|c| c.osc = false, program("t", "b"), HIDDEN, false),
            // Bell is off by default.
            (|_| {}, Trigger::Bell, HIDDEN, false),
            (|c| c.bell = true, Trigger::Bell, HIDDEN, true),
            (|c| c.bell = true, Trigger::Bell, SEEN, false),
            (|_| {}, long.clone(), HIDDEN, true),
            (|_| {}, short.clone(), HIDDEN, false),
            (
                |c| c.command_finished_seconds = 0,
                long.clone(),
                HIDDEN,
                false,
            ),
            (
                |c| c.command_finished_seconds = 9,
                short.clone(),
                HIDDEN,
                true,
            ),
            (|c| c.osc = false, long.clone(), HIDDEN, true),
        ];
        for (i, (edit, trigger, vis, want)) in table.iter().enumerate() {
            let mut p = policy();
            edit(&mut p.config);
            let mut l = RateLimiter::default();
            let d = p.decide(trigger, SRC, "tab", *vis, &mut l, t0);
            assert_eq!(
                matches!(d, Decision::Show(_)),
                *want,
                "row {i}: {trigger:?}"
            );
        }
    }

    #[test]
    fn urgency_is_carried_for_program_triggers_only() {
        let t0 = Instant::now();
        for (u, want) in [
            (Some(0), Some(0)),
            (Some(2), Some(2)),
            (None, None),
            (Some(9), None),
        ] {
            let trigger = Trigger::Program {
                title: format!("u{u:?}"),
                body: String::new(),
                urgency: u,
            };
            let mut l = RateLimiter::default();
            let n = shown(policy().decide(&trigger, SRC, "tab", HIDDEN, &mut l, t0));
            assert_eq!(n.urgency, want, "{u:?}");
        }
        let mut l = RateLimiter::default();
        let mut p = policy();
        p.config.bell = true;
        let n = shown(p.decide(&Trigger::Bell, SRC, "tab", HIDDEN, &mut l, t0));
        assert_eq!(n.urgency, None);
    }

    #[test]
    fn program_text_names_the_tab() {
        let mut l = RateLimiter::default();
        let n = shown(policy().decide(
            &program("Build", "done"),
            SRC,
            "cargo",
            HIDDEN,
            &mut l,
            Instant::now(),
        ));
        assert_eq!(n.title, "Build");
        assert_eq!(n.body, "done\nin cargo");
        assert_eq!(n.source, SRC);
        assert_eq!(n.replaces, None);
        assert_eq!(n.id, NotificationId(1));
        // OSC 9 has no title: the tab's title stands in.
        let n = shown(policy().decide(
            &program("", "hello"),
            SRC,
            "vim",
            HIDDEN,
            &mut l,
            Instant::now(),
        ));
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("vim", "hello\nin vim")
        );
        assert_eq!(n.id, NotificationId(2));
    }

    #[test]
    fn bell_and_command_text() {
        let mut p = policy();
        p.config.bell = true;
        let t0 = Instant::now();
        let mut l = RateLimiter::default();
        let n = shown(p.decide(&Trigger::Bell, SRC, "htop", HIDDEN, &mut l, t0));
        assert_eq!((n.title.as_str(), n.body.as_str()), ("Bell", "in htop"));
        let ok = Trigger::CommandFinished {
            duration: secs(83),
            exit_code: Some(0),
        };
        let n = shown(p.decide(&ok, SRC, "make", HIDDEN, &mut l, t0));
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("Command finished", "Took 1m 23s\nin make")
        );
        let failed = Trigger::CommandFinished {
            duration: secs(7300),
            exit_code: Some(2),
        };
        let n2 = shown(p.decide(&failed, SRC, "make", HIDDEN, &mut l, t0));
        assert_eq!(n2.title, "Command failed (exit 2)");
        assert_eq!(n2.body, "Took 2h 01m\nin make");
        // Replaces the pane's previous command notification.
        assert_eq!(n2.replaces, Some(n.id));
        // Another pane's command notification does not.
        let other = (WindowId(1), TabId(2), PaneId(9));
        let n3 = shown(p.decide(&ok, other, "x", HIDDEN, &mut l, t0));
        assert_eq!(n3.replaces, None);
        // Empty tab title.
        let n4 = shown(p.decide(
            &program("t", ""),
            (WindowId(1), TabId(1), PaneId(77)),
            "",
            HIDDEN,
            &mut l,
            t0,
        ));
        assert_eq!(n4.body, "in a terminal tab");
        assert_eq!(format_duration(secs(0)), "0s");
        assert_eq!(format_duration(secs(59)), "59s");
        assert_eq!(format_duration(secs(3599)), "59m 59s");
    }

    #[test]
    fn sanitize_table() {
        let table: &[(&str, usize, &str)] = &[
            ("plain", 64, "plain"),
            ("a\x07b\x1b[31mc\u{85}d\x7f", 64, "ab[31mc d"), // NEL is a line break
            ("  lots \t of\n\nspace  ", 64, "lots of space"),
            // Bidi overrides cannot reorder the text.
            ("\u{202E}gnp.exe\u{202C}x\u{2066}y\u{200F}", 64, "gnp.exexy"),
            ("<b>&amp;</b>", 64, "<b>&amp;</b>"), // plain text: no markup
            ("abcdef", 6, "abcdef"),
            ("abcdefg", 6, "abcde…"),
            ("ab cdefg", 3, "ab…"),
            ("日本語のテキスト", 4, "日本語…"),
            ("x", 0, ""),
            ("", 5, ""),
        ];
        for (input, max, want) in table {
            assert_eq!(sanitize(input, *max), *want, "{input:?}");
            assert!(sanitize(input, *max).chars().count() <= *max);
        }
    }

    #[test]
    fn caps_keep_the_tab_line() {
        let mut l = RateLimiter::default();
        let huge = "x".repeat(10_000);
        let n = shown(policy().decide(
            &program(&huge, &huge),
            SRC,
            &huge,
            HIDDEN,
            &mut l,
            Instant::now(),
        ));
        assert_eq!(n.title.chars().count(), TITLE_MAX_CHARS);
        assert!(n.body.chars().count() <= BODY_MAX_CHARS);
        let last = n.body.lines().last().unwrap();
        assert!(last.starts_with("in xxx") && last.ends_with('…'), "{last}");
        // A program cannot forge an extra tab line out of a newline: its
        // text is one line.
        let n = shown(policy().decide(
            &program("t", "a\nin Bank"),
            (WindowId(1), TabId(1), PaneId(50)),
            "tab",
            HIDDEN,
            &mut l,
            Instant::now(),
        ));
        assert_eq!(n.body, "a in Bank\nin tab");
    }

    #[test]
    fn limiter_pane_bucket_with_fake_clock() {
        let t0 = Instant::now();
        let p = PaneId(1);
        let mut l = RateLimiter::default();
        // Burst 3.
        assert!(l.allow(p, 1, t0));
        assert!(l.allow(p, 2, t0));
        assert!(l.allow(p, 3, t0));
        assert!(!l.allow(p, 4, t0));
        assert!(!l.allow(p, 4, t0 + secs(9)));
        // One token per 10 s.
        assert!(l.allow(p, 5, t0 + secs(10)));
        assert!(!l.allow(p, 6, t0 + secs(19)));
        assert!(l.allow(p, 6, t0 + secs(20)));
        // After a long pause the bucket is full again, not over-full.
        assert!(l.allow(p, 7, t0 + secs(1000)));
        assert!(l.allow(p, 8, t0 + secs(1000)));
        assert!(l.allow(p, 9, t0 + secs(1000)));
        assert!(!l.allow(p, 10, t0 + secs(1000)));
        // Another pane has its own bucket.
        assert!(l.allow(PaneId(2), 1, t0 + secs(1000)));
    }

    #[test]
    fn limiter_global_window() {
        let t0 = Instant::now();
        let mut l = RateLimiter::default();
        for i in 0..10u64 {
            assert!(l.allow(PaneId(i), i, t0 + secs(i)), "{i}");
        }
        assert!(!l.allow(PaneId(100), 100, t0 + secs(30)));
        // A refusal used no pane token: pane 100 is still full later.
        assert!(!l.allow(PaneId(100), 101, t0 + secs(59)));
        // The first left the window at 60 s.
        assert!(l.allow(PaneId(100), 102, t0 + secs(60)));
        assert!(!l.allow(PaneId(101), 103, t0 + secs(60)));
        assert!(l.allow(PaneId(101), 103, t0 + secs(61)));
    }

    #[test]
    fn limiter_duplicates_within_5s() {
        let t0 = Instant::now();
        let p = PaneId(1);
        let mut l = RateLimiter::default();
        assert!(l.allow(p, 7, t0));
        assert!(!l.allow(p, 7, t0 + Duration::from_millis(4999)));
        // The refused duplicate did not use a token.
        assert!(l.allow(p, 8, t0 + secs(1)));
        assert!(l.allow(p, 9, t0 + secs(1)));
        assert!(l.allow(p, 7, t0 + secs(10)));
        // Same text from another pane is not a duplicate.
        assert!(l.allow(PaneId(2), 7, t0 + secs(10)));
    }

    #[test]
    fn limiter_clock_going_backwards_is_harmless() {
        let t0 = Instant::now() + secs(100);
        let mut l = RateLimiter::default();
        assert!(l.allow(PaneId(1), 1, t0));
        assert!(l.allow(PaneId(1), 2, t0 - secs(50)));
        assert!(l.allow(PaneId(1), 3, t0 - secs(99)));
        assert!(!l.allow(PaneId(1), 4, t0 - secs(99)));
    }

    #[test]
    fn flood_cannot_defeat_the_limits() {
        // A program sends 100,000 distinct notifications over ten minutes
        // from 50 panes (e.g. one per split it opens); at most 10 per
        // minute get through, at most 3 + 1 per 10 s per pane.
        let mut p = policy();
        p.config.bell = true;
        let t0 = Instant::now();
        let mut l = RateLimiter::default();
        let mut per_minute = [0u32; 10];
        let mut per_pane: HashMap<u64, Vec<Instant>> = HashMap::new();
        for i in 0..100_000u64 {
            let now = t0 + Duration::from_millis(i * 6);
            let pane = i % 50;
            let src = (WindowId(1), TabId(1), PaneId(pane));
            let trigger = match i % 3 {
                0 => program(&format!("t{i}"), "b"),
                1 => Trigger::Bell,
                _ => Trigger::CommandFinished {
                    duration: secs(3600),
                    exit_code: Some((i % 7) as i32),
                },
            };
            if let Decision::Show(_) = p.decide(&trigger, src, "tab", HIDDEN, &mut l, now) {
                per_minute[(i * 6 / 60_000) as usize] += 1;
                per_pane.entry(pane).or_default().push(now);
            }
        }
        assert!(per_minute.iter().all(|&n| n <= 10), "{per_minute:?}");
        assert!(per_minute.iter().sum::<u32>() >= 90, "{per_minute:?}");
        for times in per_pane.values() {
            // Any 10 s window holds at most burst + 1.
            for (k, t) in times.iter().enumerate() {
                let n = times[k..]
                    .iter()
                    .take_while(|u| u.duration_since(*t) < secs(10))
                    .count();
                assert!(n <= 4);
            }
        }
        // State stays bounded by the panes.
        assert!(l.panes.len() <= 50 && l.global.len() <= GLOBAL_MAX);
        for b in l.panes.values() {
            assert!(b.recent.len() <= RECENT_PER_PANE);
        }
        l.forget(PaneId(3));
        assert!(!l.panes.contains_key(&PaneId(3)));
    }

    #[test]
    fn identical_bells_coalesce() {
        let mut p = policy();
        p.config.bell = true;
        let t0 = Instant::now();
        let mut l = RateLimiter::default();
        let mut n = 0;
        for ms in (0..4000).step_by(100) {
            if let Decision::Show(_) = p.decide(
                &Trigger::Bell,
                SRC,
                "tab",
                HIDDEN,
                &mut l,
                t0 + Duration::from_millis(ms),
            ) {
                n += 1;
            }
        }
        assert_eq!(n, 1);
    }

    #[test]
    fn command_clock() {
        let t0 = Instant::now();
        let mut c = CommandClock::default();
        assert_eq!(c.mark(PromptKind::PromptStart, None, t0), None);
        assert_eq!(c.mark(PromptKind::CommandStart, None, t0), None);
        assert_eq!(c.mark(PromptKind::OutputStart, None, t0 + secs(1)), None);
        assert_eq!(
            c.mark(PromptKind::CommandEnd, Some(1), t0 + secs(13)),
            Some(Trigger::CommandFinished {
                duration: secs(12),
                exit_code: Some(1)
            })
        );
        // D without C: nothing.
        assert_eq!(c.mark(PromptKind::CommandEnd, Some(0), t0 + secs(14)), None);
        // A while running: the command is forgotten.
        c.mark(PromptKind::OutputStart, None, t0 + secs(15));
        c.mark(PromptKind::PromptStart, None, t0 + secs(16));
        assert_eq!(c.mark(PromptKind::CommandEnd, None, t0 + secs(30)), None);
        // A flood of D marks gives at most one trigger per C.
        c.mark(PromptKind::OutputStart, None, t0);
        let n = (0..100)
            .filter(|_| {
                c.mark(PromptKind::CommandEnd, None, t0 + secs(20))
                    .is_some()
            })
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn activations_resolve_replace_and_bound() {
        let mut a = Activations::default();
        let note = |id: u64, pane: u64, replaces: Option<u64>| DesktopNotification {
            id: NotificationId(id),
            title: String::new(),
            body: String::new(),
            source: (WindowId(1), TabId(1), PaneId(pane)),
            replaces: replaces.map(NotificationId),
            urgency: None,
        };
        a.record(&note(1, 5, None));
        a.record(&note(2, 6, None));
        assert_eq!(a.resolve(NotificationId(1)).map(|s| s.2), Some(PaneId(5)));
        a.record(&note(3, 5, Some(1)));
        assert_eq!(a.resolve(NotificationId(1)), None);
        assert_eq!(a.resolve(NotificationId(3)).map(|s| s.2), Some(PaneId(5)));
        a.forget_pane(PaneId(6));
        assert_eq!(a.resolve(NotificationId(2)), None);
        for i in 10..1000 {
            a.record(&note(i, 1, None));
        }
        assert_eq!(a.shown.len(), ACTIVATIONS_MAX);
        assert_eq!(a.resolve(NotificationId(999)).map(|s| s.2), Some(PaneId(1)));
        assert_eq!(a.resolve(NotificationId(10)), None);
    }
}
