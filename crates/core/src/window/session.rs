//! Session windows (`docs/specs/remote-sessions.md` 5.3 to 5.6, 10; ADR
//! 0130): a window bound to one daemon session through a
//! [`SessionLink`].
//!
//! The window keeps its model (`model::Model`) and panes, but in a session
//! window the daemon owns both:
//! - **layout**: every layout-changing action becomes an [`Intent`] sent
//!   over the link ([`TerminalWindow::session_intent`]); nothing changes
//!   locally until the daemon's document arrives, which replaces the model
//!   whole (`SessionUpdate::Layout`). An independent view (spec 5.5) moves
//!   its own tab and focus locally and reports them with
//!   `SessionLink::independent_focus`;
//! - **panes**: every pane of the layout has a [`PaneState`]. Until the
//!   link delivers the pane's mirror (`SessionUpdate::PaneAdded`, a `Pane`
//!   over the client's remote source) it holds a blank placeholder pane;
//!   when the mirror ends (`PaneGone`) the placeholder comes back;
//! - **geometry**: the session is laid out in cells (spec 5.3, 10.3): each
//!   pane at its cell rectangle times the cell size, dividers as lines
//!   centred in their one-cell gaps, the rest of the content area
//!   letterboxed in `colors.letterbox`. The window never resizes a remote
//!   engine (sizes arrive as records); it reports its available area in
//!   cells (`SessionLink::report_area`) at most once per frame.
//!
//! Closing the window detaches (the session lives on); the connection
//! state shows as a chip in the strip and as banners (connecting, lost,
//! reconnecting, read-only, ended, detached by another client).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crabitty_config::Config;
use crabitty_render::{ChromeIcon, ChromeItem};
use crabitty_session_proto::intent::{
    self as pi, Intent, IntentOutcome, Launch, ParkReason, SizePolicy,
};
use crabitty_session_proto::layout::PaneFacts;
use crabitty_session_proto::msg::{ClipboardKind as WireClipboard, ConfirmChoice, GoneReason};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use super::model::{wp, wt};
use super::park::{RestoreTarget, restore_intent};
use super::{BannerKind, PaneState, Pending, TerminalWindow};
use crate::action::{ActionArg, ActionError, TabIndex};
use crate::calm::PillKey;
use crate::chrome::{IconColor, PillIcon, StatusChrome, StatusWidth};
use crate::layout::{Axis, Layout, PaneId, Rect, TabId};
use crate::plugins::Tone;
use crate::session::{
    ClientAnswer, ConnectionState, IntentId, Presence, Role, RosterMember, RosterWho,
    SessionInfoView, SessionLink, SessionUpdate, ViewMode,
};
use crate::session_layout::{CellRect, followed_cell, view_origin};
use crate::status_bar::count_text;
use crate::{ClipboardKind, ConfirmRequest, Host, Pane, PaneSource, PromptId, Waker, WinSize};

/// How far from an edge marker a press still counts as on it, in logical
/// pixels (the grab distance of a divider).
const EDGE_MARKER_GRAB: f64 = 3.0;

/// History rows above the view at which the window asks the link for older
/// rows (spec 6.6; the client's prefetch distance).
const HISTORY_PREFETCH_ROWS: u64 = 200;

/// Why an action that manages the session is not available on a
/// connection that is no admin's.
pub(super) const NOT_ADMIN: &str = "only the owner or an admin device can do this";

/// The source of a pane whose mirror has not arrived (or has ended): no
/// program; input is dropped; the window never sizes it.
#[derive(Debug)]
struct Placeholder;

impl PaneSource for Placeholder {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }
    fn owns_geometry(&self) -> bool {
        false
    }
}

/// How a session window's link ended (spec 8.4's cases, as banners).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionEnd {
    /// The session ended while attached (the last pane's code).
    Ended(Option<i32>),
    /// The daemon detached this window's client.
    Detached {
        /// Another client or a control command did it.
        by_other: bool,
    },
    /// The link closed for another reason (refused, transport failure).
    Closed(String),
}

/// What an intent sent with `confirmed = false` was, so a `NeedsConfirm`
/// answer can be asked and resent.
#[derive(Clone, Debug)]
enum PendingIntent {
    /// Resend this (with `confirmed = true`) once the user agrees.
    Confirmable(Intent),
    /// The undo of a Ctrl+Z park: once applied, the Ctrl+Z goes to this
    /// parked pane.
    UndoPark(PaneId),
    /// A focus change the pointer asked for (`input::PointerFocus`): its
    /// answer is never shown.
    Pointer(PaneId),
}

/// Where a window smaller than its session looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Follow {
    /// The session cell drawn at the top-left corner of the window's area;
    /// (0, 0) while the session fits.
    pub(super) origin: (u16, u16),
    /// The pane that had the focus when the window last looked.
    focus: Option<PaneId>,
    /// The cell last followed.
    cell: Option<(u16, u16)>,
    /// The user moved the view by hand (an edge marker): it stays until the
    /// followed cell changes.
    pub(super) manual: bool,
}

/// A session window's link and what the window knows about it.
pub(super) struct SessionView {
    pub(super) link: Box<dyn SessionLink>,
    /// The link's description, refreshed on every wake.
    pub(super) info: SessionInfoView,
    /// Session size in cells (`SessionUpdate::Size`).
    pub(super) size: Option<(u16, u16)>,
    /// Size policy.
    pub(super) policy: Option<SizePolicy>,
    /// The layout document's revision.
    pub(super) rev: u64,
    /// A layout document arrived.
    pub(super) laid_out: bool,
    /// The area last reported (cols, rows, cell pixels).
    reported: Option<(u16, u16, (u16, u16))>,
    /// Intents waiting for their result.
    pending: HashMap<IntentId, PendingIntent>,
    /// How the link ended, once it did.
    pub(super) end: Option<SessionEnd>,
    /// Independent view: the window's own active tab and focused pane.
    independent: Option<(TabId, PaneId)>,
    /// The waker of the window's panes (placeholders).
    waker: Arc<dyn Waker>,
    /// Preview lines of parked panes (`TrayPreview`).
    pub(super) previews: HashMap<PaneId, Vec<String>>,
    /// The last presence sent.
    presence: Option<Presence>,
    /// The view top each pane last asked history for.
    history_asked: HashMap<PaneId, u64>,
    /// Fixed facts of the session's panes.
    facts: HashMap<PaneId, PaneFacts>,
    /// Where the window looks while it is smaller than the session.
    pub(super) follow: Follow,
    /// Who is attached to the session, as the daemon last said
    /// (`SessionUpdate::Roster`).
    pub(super) roster: Vec<RosterMember>,
    /// A roster arrived since the attach (the first one says who was there
    /// already; only later ones tell of comings and goings).
    pub(super) rostered: bool,
    /// The programs that control the session, as the daemon last said
    /// (`SessionUpdate::Controls`; `controls`). Never counted as clients.
    pub(super) controls: Vec<crate::session::ControlMember>,
    /// A list of programs arrived since the attach or the last reconnect
    /// (the first one says what was there already).
    pub(super) controlled: bool,
    /// The last moment the list of programs was not empty, as the updates
    /// that carried it were applied (`controls`: the toast's quiet time).
    pub(super) controlled_at: Option<std::time::Instant>,
    /// What the window was opened to attach (`open_session_window`):
    /// which daemon it reached, for the overview.
    pub(super) target: Option<crate::launch::SessionWindow>,
    /// The pane to focus once the first layout arrives (the overview);
    /// taken by that layout, so it is applied once.
    pub(super) focus_hint: Option<crate::launch::FocusHint>,
    /// A layout naming an id of the window's own range was refused and
    /// said so (once per link).
    refused_reserved: bool,
    /// The window is a session only because new windows are kept running
    /// (`SessionWindow::auto`; `auto`).
    pub(super) auto: bool,
    /// Why the session is kept when the window closes while nothing runs
    /// in it: `None` while it is `auto` and nothing made it the person's.
    pub(super) kept: Option<super::auto::Kept>,
    /// The name the `auto` session had in its first layout: another name
    /// later means it was renamed.
    pub(super) made_as: Option<String>,
    /// What an `auto` window starts as an ordinary window when its
    /// session cannot be made.
    pub(super) fallback: Option<super::auto::Fallback>,
    /// An `auto` session ended and the window holds as `shell.on_exit`
    /// says: the exit shows on the pane, and a key closes the window.
    pub(super) held: Option<Option<crabitty_pty::ExitStatus>>,
    /// The session's id and time of making, as the link last said
    /// ([`SessionLink::made`]); the window's record holds it.
    pub(super) made: Option<crate::window_registry::SessionStamp>,
    /// The session a restored window's record named as its own: when the
    /// link says the attached session is another, it is not the window's
    /// own (`auto`).
    pub(super) expect: Option<crate::window_registry::SessionStamp>,
    /// This account's own session daemon on this machine as the link last
    /// said ([`SessionLink::local_daemon`]): its build and its word on the
    /// config file (`sessions_ui::daemon_notice`). `None` for any other
    /// link, and until the link said.
    pub(super) daemon: Option<crate::session::LocalDaemon>,
}

impl std::fmt::Debug for SessionView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionView")
            .field("info", &self.info)
            .field("size", &self.size)
            .field("rev", &self.rev)
            .finish_non_exhaustive()
    }
}

impl SessionView {
    fn new(link: Box<dyn SessionLink>, waker: Arc<dyn Waker>) -> Self {
        let info = link.info();
        Self {
            link,
            info,
            size: None,
            policy: None,
            rev: 0,
            laid_out: false,
            reported: None,
            pending: HashMap::new(),
            end: None,
            independent: None,
            waker,
            previews: HashMap::new(),
            presence: None,
            history_asked: HashMap::new(),
            facts: HashMap::new(),
            follow: Follow::default(),
            roster: Vec::new(),
            rostered: false,
            controls: Vec::new(),
            controlled: false,
            controlled_at: None,
            refused_reserved: false,
            target: None,
            focus_hint: None,
            auto: false,
            kept: Some(super::auto::Kept::AskedFor),
            made_as: None,
            fallback: None,
            held: None,
            made: None,
            expect: None,
            daemon: None,
        }
    }

    fn read_only(&self) -> bool {
        self.info.role == Role::ReadOnly
    }

    /// The other account whose session this window shows (session
    /// sharing: a window as a guest), cleaned for display; `None` for one's
    /// own sessions.
    pub(super) fn guest_of(&self) -> Option<String> {
        self.link
            .guest_of()
            .map(|owner| crate::notify::sanitize(&owner, 32))
    }

    /// This attachment's role as the daemon lists it, else as asked.
    fn own_role(&self) -> Role {
        self.roster
            .iter()
            .find(|m| m.me)
            .map_or(self.info.role, |m| m.role)
    }

    /// The other accounts attached (session-sharing 7.5: `who = Account`,
    /// not this window).
    fn other_accounts(&self) -> impl Iterator<Item = &RosterMember> {
        self.roster
            .iter()
            .filter(|m| m.who == RosterWho::Account && !m.me)
    }

    /// The sharing pill's text and tone, after the two people. On one's
    /// own session while another account is attached: `shared`, or
    /// `shared · can type` when one of them may type (in the warning tone:
    /// that account can act as the owner); with `icons`, the number of
    /// other accounts in place of `shared`. On another account's session,
    /// always: whose session it is and what this window may do. `None`
    /// otherwise.
    fn sharing_pill(&self, icons: bool) -> Option<(String, Tone)> {
        if let Some(owner) = self.guest_of() {
            let what = match self.own_role() {
                Role::ReadOnly => "watching",
                Role::ReadWrite => "can type",
            };
            return Some((format!("{owner}'s session \u{b7} {what}"), Tone::Accent));
        }
        let (n, rw) = self.others_count()?;
        let tone = if rw { Tone::Warning } else { Tone::Accent };
        let text = match (icons, rw) {
            (true, _) => count_text(n, rw),
            (false, true) => "shared \u{b7} can type".to_owned(),
            (false, false) => "shared".to_owned(),
        };
        Some((text, tone))
    }

    /// On one's own session: how many other accounts are attached and
    /// whether one of them may type; `None` while none is (and always on
    /// another account's session).
    pub(super) fn others_count(&self) -> Option<(usize, bool)> {
        if self.link.guest_of().is_some() {
            return None;
        }
        let n = self.other_accounts().count();
        let rw = self.other_accounts().any(|m| m.role == Role::ReadWrite);
        (n > 0).then_some((n, rw))
    }

    /// The first line of the sharing pill's tooltip: what the pill says in
    /// a sentence (the words its icon stands for).
    fn sharing_sentence(&self) -> Option<String> {
        let (n, rw) = self.others_count()?;
        let mut s = match n {
            1 => "Shared with 1 other account.".to_owned(),
            n => format!("Shared with {n} other accounts."),
        };
        if rw {
            s.push_str(if n == 1 {
                " That account can type."
            } else {
                " At least one of them can type."
            });
        }
        Some(s)
    }

    /// One line per other attachment: its name, what it may do and
    /// whether it is typing now (`dana · watching`, `sam · can type ·
    /// typing now`).
    fn sharing_lines(&self) -> Vec<String> {
        self.roster
            .iter()
            .filter(|m| !m.me)
            .map(|m| {
                let name = crate::notify::sanitize(&m.label, 32);
                let mut line = format!(
                    "{} \u{b7} {}",
                    if name.is_empty() { "?" } else { &name },
                    match m.role {
                        Role::ReadOnly => "watching",
                        Role::ReadWrite => "can type",
                    }
                );
                if m.typing {
                    line.push_str(" \u{b7} typing now");
                }
                line
            })
            .collect()
    }

    /// Whether this window may manage its session (end or rename it, set
    /// its size policy): attached read-write on a connection the daemon
    /// called an admin's. The daemon decides; this keeps the window from
    /// offering what it would refuse.
    pub(super) fn may_manage(&self) -> bool {
        !self.read_only() && self.link.admin()
    }

    fn independent_view(&self) -> bool {
        self.info.view == ViewMode::Independent || self.read_only()
    }

    /// The state banner (spec 10.1): `None` while connected read-write.
    fn state_banner(&self) -> Option<String> {
        if self.held.is_some() {
            return None;
        }
        if let Some(end) = &self.end {
            return Some(match end {
                SessionEnd::Ended(Some(c)) => {
                    format!("The session ended (exit code {c}). Close the window.")
                }
                SessionEnd::Ended(None) => "The session ended. Close the window.".into(),
                // On another account's session, that account (or one of
                // its admin devices) detached this window, took this
                // account off its list or one session off it, lowered it to
                // watching, or turned sharing off. The daemon's farewell is
                // the same for all of them, so one sentence true for each:
                // the same sentence the in-terminal client leaves with.
                SessionEnd::Detached { by_other: true } => match self.guest_of() {
                    Some(owner) => format!(
                        "{owner} disconnected you from this session or changed your access to it."
                    ),
                    None => "Detached by another client. The session lives on.".into(),
                },
                SessionEnd::Detached { by_other: false } => "Detached.".into(),
                SessionEnd::Closed(why) => format!("Disconnected: {why}"),
            });
        }
        match &self.info.state {
            ConnectionState::Connecting => Some("Connecting to the session\u{2026}".into()),
            ConnectionState::Prompting => Some("Waiting for an answer to the SSH prompt".into()),
            ConnectionState::Reconnecting {
                next_attempt_ms,
                unacked_input,
            } => {
                let secs = next_attempt_ms.div_ceil(1000);
                let mut s = format!("Connection lost; reconnecting in {secs} s");
                if *unacked_input > 0 {
                    s.push_str(&format!(" ({unacked_input} bytes of input may be lost)"));
                }
                Some(s)
            }
            ConnectionState::Closed(why) => Some(format!("Disconnected: {why}")),
            ConnectionState::Connected { .. } => None,
        }
    }

    /// The chip's icon: a check in the success colour while connected, a
    /// cross in the error colour once disconnected or ended, an attention
    /// triangle in the warning colour while the state needs the person.
    fn chip_icon(&self) -> PillIcon {
        let (icon, color) = match (&self.end, &self.info.state) {
            (Some(SessionEnd::Ended(_) | SessionEnd::Closed(_)), _)
            | (None, ConnectionState::Closed(_)) => (ChromeIcon::Cross, IconColor::Error),
            (Some(SessionEnd::Detached { .. }), _)
            | (
                None,
                ConnectionState::Connecting
                | ConnectionState::Prompting
                | ConnectionState::Reconnecting { .. },
            ) => (ChromeIcon::Alert, IconColor::Warning),
            (None, ConnectionState::Connected { .. }) => (ChromeIcon::Check, IconColor::Success),
        };
        PillIcon::colored(icon, color)
    }

    /// The state in one sentence, the first line of the chip's tooltip:
    /// the words the chip's icon stands for.
    fn state_sentence(&self) -> String {
        let name = self.chip_name(256);
        let host = crate::notify::sanitize(&self.info.host, 256);
        let at = if host.is_empty() {
            String::new()
        } else {
            format!(" on {host}")
        };
        match (&self.end, &self.info.state) {
            (Some(SessionEnd::Ended(_)), _) => format!("The session {name}{at} has ended."),
            (Some(SessionEnd::Detached { .. }), _) => {
                format!("This window is detached from the session {name}{at}.")
            }
            (Some(SessionEnd::Closed(_)), _) | (None, ConnectionState::Closed(_)) => {
                format!("Disconnected from the session {name}{at}.")
            }
            (None, ConnectionState::Connecting) => {
                format!("Connecting to the session {name}{at}.")
            }
            (None, ConnectionState::Prompting) => format!(
                "Connecting to the session {name}{at}: the SSH prompt is waiting for an answer."
            ),
            (
                None,
                ConnectionState::Reconnecting {
                    next_attempt_ms, ..
                },
            ) => format!(
                "The connection to the session {name}{at} was lost. The next try is in {} s.",
                next_attempt_ms.div_ceil(1000)
            ),
            (None, ConnectionState::Connected { screen_mode }) => {
                let mut s = format!("Connected to the session {name}{at}.");
                if *screen_mode {
                    s.push_str(" It is shown in screen mode.");
                }
                s
            }
        }
    }

    /// The chip's state words and tone (spec 10.1).
    fn chip_state(&self) -> (String, Tone) {
        match (&self.end, &self.info.state) {
            (Some(SessionEnd::Ended(_)), _) => ("ended".to_owned(), Tone::Error),
            (Some(SessionEnd::Detached { .. }), _) => ("detached".to_owned(), Tone::Warning),
            (Some(SessionEnd::Closed(_)), _) | (None, ConnectionState::Closed(_)) => {
                ("disconnected".to_owned(), Tone::Error)
            }
            (None, ConnectionState::Connecting) => ("connecting".to_owned(), Tone::Warning),
            (None, ConnectionState::Prompting) => ("ssh prompt".to_owned(), Tone::Warning),
            (
                None,
                ConnectionState::Reconnecting {
                    next_attempt_ms, ..
                },
            ) => (
                format!("reconnecting {} s", next_attempt_ms.div_ceil(1000)),
                Tone::Warning,
            ),
            (None, ConnectionState::Connected { screen_mode }) => {
                let mut s = "connected".to_owned();
                if *screen_mode {
                    s.push_str(" \u{b7} screen mode");
                }
                (s, Tone::Accent)
            }
        }
    }

    /// The session's name as the chip shows it: cleaned, at most
    /// `max` characters, "session" when it has none.
    fn chip_name(&self, max: usize) -> String {
        let name = crate::notify::sanitize(&self.info.name, max);
        if name.is_empty() {
            "session".to_owned()
        } else {
            name
        }
    }

    /// The chip's text (`name @ host · state`, then the marks), how many
    /// characters of it are the name (the part cut first when the strip is
    /// short), and its tone (spec 10.1). With `icons`, a connected session
    /// leaves out "connected" (its check mark says it); every other state
    /// keeps its words.
    fn chip(&self, icons: bool) -> (String, usize, Tone) {
        let (state, tone) = self.chip_state();
        let name = self.chip_name(64);
        let name_chars = name.chars().count();
        let mut text = name;
        let host = crate::notify::sanitize(&self.info.host, 64);
        if !host.is_empty() {
            text.push_str(" @ ");
            text.push_str(&host);
        }
        let state = match (&self.end, &self.info.state) {
            (None, ConnectionState::Connected { screen_mode }) if icons => {
                screen_mode.then(|| "screen mode".to_owned())
            }
            _ => Some(state),
        };
        if let Some(state) = state {
            text.push_str(" \u{b7} ");
            text.push_str(&state);
        }
        if self.read_only() {
            text.push_str(" \u{b7} read-only");
        }
        if self.info.view == ViewMode::Independent {
            text.push_str(" \u{b7} independent");
        }
        (text, name_chars, tone)
    }

    /// Everything the chip says, whole, one fact a line, for its tooltip:
    /// the state in a sentence, the name, the computer, the state,
    /// read-only or independent, and how many clients are attached once
    /// the daemon has said.
    fn chip_tooltip(&self) -> String {
        let name = self.chip_name(256);
        let mut lines = vec![self.state_sentence(), format!("Session: {name}")];
        let host = crate::notify::sanitize(&self.info.host, 256);
        if !host.is_empty() {
            lines.push(format!("Computer: {host}"));
        }
        let (state, _) = self.chip_state();
        lines.push(format!("State: {state}"));
        if self.read_only() {
            lines.push("Read-only: this window can watch but not type.".to_owned());
        }
        if self.info.view == ViewMode::Independent {
            lines.push("Independent: this window chooses its own tab and pane.".to_owned());
        }
        if self.rostered {
            lines.push(match self.roster.len() {
                1 => "1 client attached".to_owned(),
                n => format!("{n} clients attached"),
            });
        }
        lines.join("\n")
    }
}

/// A pane showing `text` until its mirror arrives: a blank engine of the
/// configuration's size in the mirror role, over a source that drops input
/// and is never resized by the window.
pub(super) fn placeholder_pane(config: &Config, text: &str, waker: Arc<dyn Waker>) -> Pane {
    let size = crabitty_vt_core::Size::new(config.window.columns, config.window.rows);
    let mut engine = crate::apply::engine_config(config, size);
    engine.role = EngineRole::Mirror;
    let (pane, mut input) = Pane::from_source(Terminal::new(engine), Arc::new(Placeholder), waker);
    if !text.is_empty() {
        input.feed(text.as_bytes());
    }
    pane
}

/// The wire form of a core park selector, after the window resolved
/// "only"/"picker" itself.
fn wire_axis(a: Axis) -> pi::Axis {
    super::actions::wire_axis(a)
}

/// The banner of a layout that named an id of the window's own range.
pub(super) const RESERVED_LAYOUT: &str = "This session sent a layout this window cannot show.";

/// Whether a layout names a tab or pane id at or above
/// [`crate::layout::RESERVE_IDS_MAX`] (the window's own range).
fn names_reserved_ids(view: &crate::session::LayoutView) -> bool {
    let max = crate::layout::RESERVE_IDS_MAX;
    let l = &view.layout;
    l.tabs().iter().any(|t| t.id().0 >= max)
        || l.pane_ids().iter().any(|p| p.0 >= max)
        || l.tray().iter().any(|c| c.from_tab().0 >= max)
        || view.facts.iter().any(|(p, _)| p.0 >= max)
}

/// An intent's text for a refusal banner.
fn outcome_text(o: &IntentOutcome) -> Option<String> {
    match o {
        IntentOutcome::Applied { .. } | IntentOutcome::Stale | IntentOutcome::NeedsConfirm(_) => {
            None
        }
        IntentOutcome::Forbidden => Some("Not allowed: this window is attached read-only".into()),
        IntentOutcome::Limited => Some("Too many changes at once; try again".into()),
        IntentOutcome::Failed(t) => Some(t.clone()),
    }
}

/// A parked pane's preview from the daemon's `TrayPreview` lines
/// (untrusted): the last `rows` non-blank lines, without control
/// characters, each cut as the local tray cuts its own.
pub(super) fn preview_of(lines: &[String], rows: usize) -> Vec<String> {
    let clean: Vec<String> = lines
        .iter()
        .map(|l| {
            l.trim_end()
                .chars()
                .filter(|c| !c.is_control())
                .take(crate::park::PREVIEW_LINE_MAX_CHARS)
                .collect::<String>()
        })
        .filter(|l| !l.trim().is_empty())
        .collect();
    let skip = clean.len().saturating_sub(rows);
    clean.into_iter().skip(skip).collect()
}

/// `colors.letterbox`, else the background mixed 8 % towards the
/// foreground (spec 5.3).
fn letterbox_color(c: &crabitty_config::model::Colors) -> [u8; 4] {
    let rgba = |v: crabitty_config::ColorValue| [v.r, v.g, v.b, 255];
    if let Some(l) = c.letterbox {
        return rgba(l);
    }
    let (a, b) = (rgba(c.background), rgba(c.foreground));
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * 0.08).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]), 255]
}

/// The line drawn for a divider whose one-cell gap is `r`: `line` pixels
/// wide, centred in the gap (`upright`: the gap is one column wide).
fn divider_line(r: Rect, upright: bool, line: u32) -> Rect {
    if upright {
        let w = line.min(r[2]);
        [r[0] + (r[2] - w) / 2, r[1], w, r[3]]
    } else {
        let h = line.min(r[3]);
        [r[0], r[1] + (r[3] - h) / 2, r[2], h]
    }
}

/// The session cells shown by a client with room for `client` cells: from
/// `origin`, clamped so the part lies inside the session.
fn view_cells(session: (u16, u16), client: (u16, u16), origin: (u16, u16)) -> CellRect {
    let cols = session.0.min(client.0);
    let rows = session.1.min(client.1);
    CellRect {
        x: origin.0.min(session.0 - cols),
        y: origin.1.min(session.1 - rows),
        cols,
        rows,
    }
}

/// The cells two rectangles share; `None` when they share none.
fn intersect(a: CellRect, b: CellRect) -> Option<CellRect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.cols).min(b.x.saturating_add(b.cols));
    let y1 = a.y.saturating_add(a.rows).min(b.y.saturating_add(b.rows));
    (x1 > x0 && y1 > y0).then(|| CellRect {
        x: x0,
        y: y0,
        cols: x1 - x0,
        rows: y1 - y0,
    })
}

/// `[x, y, w, h]` cut to `bounds`; `None` when nothing is left.
fn clip(r: Rect, bounds: Rect) -> Option<Rect> {
    let x0 = r[0].max(bounds[0]);
    let y0 = r[1].max(bounds[1]);
    let x1 = (r[0].saturating_add(r[2])).min(bounds[0].saturating_add(bounds[2]));
    let y1 = (r[1].saturating_add(r[3])).min(bounds[1].saturating_add(bounds[3]));
    (x1 > x0 && y1 > y0).then(|| [x0, y0, x1 - x0, y1 - y0])
}

impl TerminalWindow {
    // ------------------------------------------------------------ public

    /// A blank pane for a session window's first frame, showing `text`
    /// ("Connecting…") until the daemon's panes arrive. The shell builds
    /// the window with it ([`TerminalWindow::create_with_fonts`]) and then
    /// calls [`attach_session`](Self::attach_session).
    pub fn session_placeholder(config: &Config, text: &str, waker: Arc<dyn Waker>) -> Pane {
        placeholder_pane(config, text, waker)
    }

    /// Binds this window to a session (`docs/specs/remote-sessions.md`
    /// 10.1): from now on its layout and panes are the daemon's. Call once,
    /// right after building the window around a
    /// [`session_placeholder`](Self::session_placeholder) pane.
    pub fn attach_session(&mut self, host: &mut dyn Host, link: Box<dyn SessionLink>) {
        let waker = self.pane().waker().clone();
        self.session = Some(Box::new(SessionView::new(link, waker)));
        self.sync_plugin_session();
        self.record_window();
        self.chrome_update(host);
        self.pane().waker().wake();
    }

    /// Binds this window to the session `request` names through the
    /// installed connector ([`crate::instance::open_session`]); a request
    /// refused before any connection (no connector, a bad alias) shows as
    /// a closed link with the reason (spec 10.1's banners).
    pub fn open_session_window(
        &mut self,
        host: &mut dyn Host,
        request: &crate::instance::WindowRequest,
    ) {
        let waker = self.pane().waker().clone();
        let link: Box<dyn SessionLink> = match crate::instance::open_session(request, waker) {
            Ok(l) => l,
            Err(why) => Box::new(FailedLink::new(request, why)),
        };
        self.attach_session_for(host, link, request);
    }

    /// Whether this is a session window.
    pub fn is_session(&self) -> bool {
        self.session.is_some()
    }

    /// Whether this window shows another account's session (session
    /// sharing: a window as a guest).
    pub fn is_guest(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.link.guest_of().is_some())
    }

    /// Whether this window shows a session of this machine's own
    /// session daemon, of this account: not over SSH or a
    /// pairing, not an adopted tmux session, not another account's
    /// session. `false` for an ordinary window.
    pub fn session_of_this_machine(&self) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.info.alias.is_none()
                && !s.info.tmux
                && s.link.guest_of().is_none()
                && s.target
                    .as_ref()
                    .is_none_or(|t| t.host.is_none() && t.paired.is_none() && t.of.is_none())
        })
    }

    /// What a session window shows about its link (`None`: a local
    /// window).
    pub fn session_info(&self) -> Option<SessionInfoView> {
        self.session.as_ref().map(|s| s.info.clone())
    }

    /// A session window's size in cells, once the daemon reported it.
    pub fn session_size(&self) -> Option<(u16, u16)> {
        self.session.as_ref().and_then(|s| s.size)
    }

    /// The letterbox rectangles of a session window (surface pixels):
    /// the content area the session does not cover (spec 5.3).
    pub fn session_letterbox(&self) -> Vec<Rect> {
        let Some((cols, rows)) = self.session_size() else {
            return Vec::new();
        };
        let b = self.content_bounds();
        let (ox, oy) = self.session_origin();
        let (cw, ch) = self.cell_px();
        let sw = u32::from(cols) * cw;
        let sh = u32::from(rows) * ch;
        let right = ox.saturating_add(sw);
        let bottom = oy.saturating_add(sh);
        let bx1 = b[0] + b[2];
        let by1 = b[1] + b[3];
        let mut out = Vec::new();
        if right < bx1 {
            out.push([right, b[1], bx1 - right, b[3]]);
        }
        if bottom < by1 {
            let w = right.min(bx1).saturating_sub(b[0]);
            if w > 0 {
                out.push([b[0], bottom, w, by1 - bottom]);
            }
        }
        out
    }

    /// Detaches a session window's link (the session lives on). Nothing
    /// for a local window.
    pub fn detach_session(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.link.detach();
            s.end
                .get_or_insert(SessionEnd::Detached { by_other: false });
        }
        // Plugins stop seeing the session; its channels end.
        self.sync_plugin_session();
    }

    // ------------------------------------------------------- geometry

    /// The window's cell size in physical pixels.
    pub(super) fn cell_px(&self) -> (u32, u32) {
        let g = self.renderer.geometry();
        (
            u32::from(g.cell_width).max(1),
            u32::from(g.cell_height).max(1),
        )
    }

    /// Where the session's cell (0, 0) is drawn: the content area's corner
    /// plus the window padding.
    pub(super) fn session_origin(&self) -> (u32, u32) {
        let b = self.content_bounds();
        let scale = self.renderer.geometry().surface.scale.0;
        let pad = crate::chrome::px(self.config.window.padding, scale);
        (b[0] + pad, b[1] + pad)
    }

    /// The available area in cells: the content area less the padding
    /// (spec 5.3: the tab strip and the tray band are outside it).
    pub(super) fn available_cells(&self) -> (u16, u16) {
        let b = self.content_bounds();
        let scale = self.renderer.geometry().surface.scale.0;
        let pad = crate::chrome::px(self.config.window.padding, scale);
        let (cw, ch) = self.cell_px();
        let cols = b[2].saturating_sub(2 * pad) / cw;
        let rows = b[3].saturating_sub(2 * pad) / ch;
        (
            u16::try_from(cols).unwrap_or(u16::MAX).max(1),
            u16::try_from(rows).unwrap_or(u16::MAX).max(1),
        )
    }

    /// A session window's layout in surface pixels (spec 5.3): each pane
    /// at its cell rectangle times the cell size, dividers as lines of
    /// `splits.divider_width` centred in their one-cell gaps; everything
    /// cut to the content area. A session larger than the window's area is
    /// laid out by [`session_part_px`](Self::session_part_px). `None`
    /// before the daemon's size arrived (the window then lays out its
    /// placeholder like a local window).
    pub(super) fn session_layout_px(&self) -> Option<Layout> {
        let s = self.session.as_ref()?;
        let (cols, rows) = s.size.filter(|_| s.laid_out)?;
        let client = self.available_cells();
        if cols > client.0 || rows > client.1 {
            return Some(self.session_part_px((cols, rows), client, s.follow.origin));
        }
        let bounds = self.content_bounds();
        let (ox, oy) = self.session_origin();
        let (cw, ch) = self.cell_px();
        let px = |c: CellRect| -> Rect {
            [
                ox + u32::from(c.x) * cw,
                oy + u32::from(c.y) * ch,
                u32::from(c.cols) * cw,
                u32::from(c.rows) * ch,
            ]
        };
        let layout = self.model.layout();
        let panes = layout
            .cell_layout(cols, rows)
            .into_iter()
            .filter_map(|(p, c)| clip(px(c), bounds).map(|r| (p, r)))
            .collect();
        let line = self.layout_params().divider;
        let dividers = layout
            .cell_dividers(cols, rows)
            .into_iter()
            .filter_map(|(path, c)| {
                clip(divider_line(px(c), c.cols == 1, line), bounds).map(|r| (path, r))
            })
            .collect();
        Some(Layout {
            panes,
            dividers,
            cut: Vec::new(),
        })
    }

    /// The part of a session of `session` cells that a window with room
    /// for `client` cells shows (spec 8.2): the whole cells from `origin`
    /// (clamped here, so a size that changed since the last frame cannot
    /// show cells that do not exist), drawn from the corner where a
    /// session that fits has its first cell. Panes outside the part are
    /// not in the layout; a pane partly inside has its part in
    /// [`Layout::cut`] and the rectangle of that part, so a point in a
    /// pane's rectangle is always over a cell that is drawn.
    fn session_part_px(
        &self,
        session: (u16, u16),
        client: (u16, u16),
        origin: (u16, u16),
    ) -> Layout {
        let bounds = self.content_bounds();
        let (ox, oy) = self.session_origin();
        let (cw, ch) = self.cell_px();
        let view = view_cells(session, client, origin);
        let px = |v: CellRect| -> Rect {
            [
                ox + u32::from(v.x - view.x) * cw,
                oy + u32::from(v.y - view.y) * ch,
                u32::from(v.cols) * cw,
                u32::from(v.rows) * ch,
            ]
        };
        let layout = self.model.layout();
        let mut cells = layout.cell_layout(session.0, session.1);
        let panes = cells
            .iter()
            .filter_map(|(p, c)| {
                let v = intersect(*c, view)?;
                clip(px(v), bounds).map(|r| (*p, r))
            })
            .collect();
        // The same list becomes the parts: nothing more is allocated.
        cells.retain_mut(|(_, c)| match intersect(*c, view) {
            Some(v) if v != *c => {
                *c = CellRect {
                    x: v.x - c.x,
                    y: v.y - c.y,
                    cols: v.cols,
                    rows: v.rows,
                };
                true
            }
            _ => false,
        });
        let line = self.layout_params().divider;
        let dividers = layout
            .cell_dividers(session.0, session.1)
            .into_iter()
            .filter_map(|(path, c)| {
                let v = intersect(c, view)?;
                clip(divider_line(px(v), c.cols == 1, line), bounds).map(|r| (path, r))
            })
            .collect();
        Layout {
            panes,
            dividers,
            cut: cells,
        }
    }

    /// The session cells a session window shows, when it shows a part: the
    /// first cell and how many (`None` when the session fits or is not
    /// known yet).
    pub(super) fn session_part(&self) -> Option<CellRect> {
        let s = self.session.as_ref()?;
        let session = s.size.filter(|_| s.laid_out)?;
        let client = self.available_cells();
        (session.0 > client.0 || session.1 > client.1)
            .then(|| view_cells(session, client, s.follow.origin))
    }

    /// The edge markers of a session window showing the cells `view` of
    /// its session: left, top, right, bottom, each present when the session
    /// goes on beyond that edge of the content area.
    pub(super) fn edge_markers(&self, view: CellRect) -> [Option<Rect>; 4] {
        let Some((cols, rows)) = self.session_size() else {
            return [None; 4];
        };
        let b = self.content_bounds();
        let line = self.layout_params().divider.max(2).min(b[2]).min(b[3]);
        let right = (b[0] + b[2]).saturating_sub(line);
        let bottom = (b[1] + b[3]).saturating_sub(line);
        [
            (view.x > 0).then_some([b[0], b[1], line, b[3]]),
            (view.y > 0).then_some([b[0], b[1], b[2], line]),
            (view.x.saturating_add(view.cols) < cols).then_some([right, b[1], line, b[3]]),
            (view.y.saturating_add(view.rows) < rows).then_some([b[0], bottom, b[2], line]),
        ]
    }

    /// A press at `(x, y)` on an edge marker moves the view half the
    /// window's size in cells toward that edge (both ways in a corner),
    /// and the view then stays until the followed cell changes. Returns
    /// whether a marker was pressed.
    pub(super) fn press_edge_marker(&mut self, x: f64, y: f64) -> bool {
        let Some(view) = self.session_part() else {
            return false;
        };
        let Some((cols, rows)) = self.session_size() else {
            return false;
        };
        let scale = f64::from(self.renderer.geometry().surface.scale.0);
        let slop = EDGE_MARKER_GRAB * scale;
        let hit = self.edge_markers(view).map(|m| {
            m.is_some_and(|r| {
                let [rx, ry, rw, rh] = r.map(f64::from);
                x >= rx - slop && x < rx + rw + slop && y >= ry - slop && y < ry + rh + slop
            })
        });
        if !hit.contains(&true) {
            return false;
        }
        let step = ((view.cols / 2).max(1), (view.rows / 2).max(1));
        let mut o = (view.x, view.y);
        if hit[0] {
            o.0 = o.0.saturating_sub(step.0);
        } else if hit[2] {
            o.0 = o.0.saturating_add(step.0).min(cols - view.cols);
        }
        if hit[1] {
            o.1 = o.1.saturating_sub(step.1);
        } else if hit[3] {
            o.1 = o.1.saturating_add(step.1).min(rows - view.rows);
        }
        if let Some(s) = self.session.as_mut() {
            s.follow.origin = o;
            s.follow.manual = true;
        }
        true
    }

    /// Letterbox and edge-marker items of a session window's frame.
    pub(super) fn session_chrome(&self) -> Vec<ChromeItem> {
        if self.session.is_none() {
            return Vec::new();
        }
        let color = letterbox_color(&self.config.colors);
        let mut items: Vec<ChromeItem> = self
            .session_letterbox()
            .into_iter()
            .map(|r| crate::chrome::solid(r, color))
            .collect();
        // A window smaller than the session (spec 10.3): an accent line on
        // each edge beyond which the session goes on.
        if let Some(view) = self.session_part() {
            let accent = crate::chrome::ChromeColors::from_config(&self.config.colors).accent;
            for r in self.edge_markers(view).into_iter().flatten() {
                items.push(crate::chrome::solid(r, accent));
            }
        }
        items
    }

    /// The chip (spec 10.1), first in the strip's status area. A plain
    /// window shows its name there: the name of the session it becomes.
    /// Either one is the window's label: it is placed before every other
    /// item, gets narrower rather than hidden when the strip is short
    /// (its name cut in the middle), shows everything in its tooltip
    /// ([`chip_tooltip`](Self::chip_tooltip)) and opens its menu on a
    /// click ([`chip_menu`](Self::chip_menu)).
    pub(super) fn session_status(&self) -> Vec<StatusChrome> {
        let icons = self.icons();
        let Some(s) = &self.session else {
            let text = self.window_name().to_owned();
            let name = text.chars().count();
            return vec![StatusChrome {
                text,
                tone: Tone::Normal,
                icon: None,
                right: false,
                priority: i16::MIN,
                clickable: true,
                width: StatusWidth::Chip { name },
                key: Some(PillKey::Label),
                min_width: 0,
            }];
        };
        let (text, name, tone) = s.chip(icons);
        let mut out = vec![StatusChrome {
            text,
            tone,
            icon: Some(s.chip_icon()),
            right: false,
            priority: i16::MAX,
            clickable: true,
            width: StatusWidth::Chip { name },
            key: Some(PillKey::Label),
            min_width: 0,
        }];
        // The sharing pill right after the chip; it gives way only after
        // every plugin's segment. It is the window's own, so the quiet
        // mode of bundled plugins has nothing to do with it.
        if let Some((text, tone)) = s.sharing_pill(icons) {
            out.push(StatusChrome {
                text,
                tone,
                icon: Some(PillIcon::plain(ChromeIcon::People)),
                right: false,
                priority: i16::MAX - 1,
                clickable: true,
                width: StatusWidth::Plugin,
                key: Some(PillKey::Sharing),
                min_width: 0,
            });
        }
        // The mark of the programs that control the session, after the
        // pill and in its form (`controls`).
        if let Some(mark) = self.controls_mark() {
            out.push(mark);
        }
        out
    }

    /// The window label's tooltip: in a session window everything the
    /// chip says, whole; in a plain window its name and what the name is
    /// for.
    pub(super) fn chip_tooltip(&self) -> String {
        match &self.session {
            Some(s) => s.chip_tooltip(),
            None => format!(
                "Window: {}\nThis window is not a session yet. If it becomes one, the session \
                 takes this name.",
                crate::notify::sanitize(self.window_name(), 256)
            ),
        }
    }

    /// The menu a click on the window's label opens. A session window:
    /// rename, detach, the overview and ending the session (renaming and
    /// ending greyed out where this attachment may not manage the
    /// session). A plain window: rename, make it a session (greyed out
    /// where that cannot be done) and the overview.
    pub(super) fn chip_menu(&self) -> Vec<crate::MenuItem> {
        match &self.session {
            Some(s) => {
                let manage = s.may_manage();
                vec![
                    self.keyed("Rename Session\u{2026}", "rename_window", manage),
                    self.keyed("Detach", "session_detach", true),
                    self.keyed("Overview\u{2026}", "open_overview", true),
                    crate::MenuItem::Separator,
                    self.keyed("End Session\u{2026}", "session_kill", manage),
                ]
            }
            None => vec![
                self.keyed("Rename Window\u{2026}", "rename_window", true),
                self.keyed(
                    "Make This Window a Session",
                    "session_promote",
                    self.handover_possible(),
                ),
                self.keyed("Overview\u{2026}", "open_overview", true),
            ],
        }
    }

    /// Whether the status item at `index` is the sharing pill.
    fn is_sharing_pill(&self, index: usize) -> bool {
        index == 1
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.sharing_pill(false).is_some())
    }

    /// The people the sharing pill lists, one line each.
    pub(super) fn sharing_lines(&self) -> Vec<String> {
        self.session
            .as_ref()
            .map(|s| s.sharing_lines())
            .unwrap_or_default()
    }

    /// A click on the status item at `index` (surface position `x`, `y`):
    /// the sharing pill opens its list as a menu of lines that do nothing.
    /// `false` when it was not the pill.
    pub(super) fn sharing_clicked(
        &mut self,
        host: &mut dyn Host,
        index: usize,
        x: f64,
        y: f64,
    ) -> bool {
        if !self.is_sharing_pill(index) {
            return false;
        }
        let items: Vec<crate::MenuItem> = self
            .sharing_lines()
            .into_iter()
            .map(|label| crate::MenuItem::Action {
                label,
                action: crabitty_config::ActionRef::none(),
                chord: None,
                enabled: false,
            })
            .collect();
        if !items.is_empty() {
            host.show_menu(&items, x, y);
        }
        true
    }

    /// The tooltip of the sharing pill: on one's own session what the pill
    /// says in a sentence, then its list.
    pub(super) fn sharing_tooltip(&self, index: usize) -> Option<String> {
        if !self.is_sharing_pill(index) {
            return None;
        }
        let lines: Vec<String> = self
            .session
            .as_ref()
            .and_then(|s| s.sharing_sentence())
            .into_iter()
            .chain(self.sharing_lines())
            .collect();
        Some(lines.join("\n")).filter(|t| !t.is_empty())
    }

    /// A new roster: kept for the pill, and on one's own session a toast
    /// when another account came or left (not for the first roster, which
    /// tells who was there before this window).
    fn session_roster(
        &mut self,
        host: &mut dyn Host,
        members: Vec<RosterMember>,
        now: Instant,
    ) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let before = std::mem::replace(&mut s.roster, members);
        let first = !std::mem::replace(&mut s.rostered, true);
        let toast = (!first && s.link.guest_of().is_none())
            .then(|| super::toast::roster_change(&before, &s.roster, &s.info.name))
            .flatten();
        if let Some(t) = toast {
            self.show_toast(host, t, now);
        }
        host.chrome_changed();
        true
    }

    /// The banner a session window shows when nothing else does.
    pub(super) fn session_banner(&self) -> Option<String> {
        self.session.as_ref().and_then(|s| s.state_banner())
    }

    // ------------------------------------------------------- per frame

    /// Once per frame (from `sync_grid`): reports the available area when
    /// it changed, asks for history above scrolled views (spec 6.6) and
    /// sends the presence when it changed (spec 12.4).
    pub(super) fn session_sync(&mut self) {
        let (cols, rows) = self.available_cells();
        self.session_follow((cols, rows));
        let (cw, ch) = self.cell_px();
        let cell = (
            u16::try_from(cw).unwrap_or(u16::MAX),
            u16::try_from(ch).unwrap_or(u16::MAX),
        );
        let visible = self.visible_panes();
        let presence = Presence {
            focused: self.focused,
            idle_ms: 0,
            visible_panes: visible.clone(),
            tray_expanded: self.tray.expanded && !self.tray.is_empty(),
        };
        let mut want = Vec::new();
        for p in &visible {
            let Some(st) = self.panes.get(p) else {
                continue;
            };
            if st.scroll_top.is_none() {
                continue;
            }
            let t = st.pane.lock();
            let top = st.viewport_top(&t).0;
            let oldest = t.grid().oldest_row_id().0;
            drop(t);
            if top.saturating_sub(oldest) < HISTORY_PREFETCH_ROWS {
                want.push((*p, top));
            }
        }
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.end.is_some() {
            return;
        }
        if s.reported != Some((cols, rows, cell)) {
            s.reported = Some((cols, rows, cell));
            s.link.report_area(cols, rows, cell);
        }
        if s.presence.as_ref() != Some(&presence) {
            s.link.presence(presence.clone());
            s.presence = Some(presence);
        }
        for (p, top) in want {
            if s.history_asked.get(&p) != Some(&top) {
                s.history_asked.insert(p, top);
                s.link.want_history(p, top);
            }
        }
    }

    /// Once per frame: where a window with room for `client` cells looks
    /// when its session is larger (spec 8.2). The view moves the least
    /// that shows the focused pane's cursor; with no cursor shown (hidden
    /// by its program, or the pane shows its history) it stays, except
    /// that a pane that just took the focus has its first cell shown. A
    /// view moved by hand stays until the followed cell changes. A session
    /// that fits is drawn from its first cell and nothing else is looked
    /// at.
    fn session_follow(&mut self, client: (u16, u16)) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(session) = s.size.filter(|_| s.laid_out) else {
            return;
        };
        if session.0 <= client.0 && session.1 <= client.1 {
            s.follow = Follow::default();
            return;
        }
        let focused = self.model.focused();
        let cursor = self.panes.get(&focused).and_then(|st| {
            if st.scroll_top.is_some() {
                return None;
            }
            let c = st.pane.lock().cursor();
            c.visible.then_some((c.col, c.row))
        });
        let rect = self
            .model
            .layout()
            .cell_rect_of(focused, session.0, session.1);
        let f = &mut s.follow;
        let focus_moved = f.focus != Some(focused);
        f.focus = Some(focused);
        let cell =
            rect.and_then(|r| followed_cell(&[(focused, r)], Some(focused), cursor, focus_moved));
        if focus_moved || cell.is_some_and(|k| f.cell != Some(k)) {
            f.manual = false;
        }
        if cell.is_some() {
            f.cell = cell;
        }
        let follow = if f.manual { None } else { cell };
        f.origin = view_origin(session, client, follow, f.origin);
    }

    // ------------------------------------------------------------ wakes

    /// Drains the link's updates and applies them; returns whether to
    /// redraw.
    pub(super) fn session_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let updates = s.link.take_updates();
        let info = s.link.info();
        let mut redraw = info != s.info;
        s.info = info;
        let made = s.link.made();
        // This machine's own daemon: its build and its word on the config
        // file (`sessions_ui::daemon_notice`).
        let daemon = s.link.local_daemon();
        let learned = made != s.made;
        if learned {
            s.made = made;
            self.session_made_learned();
        }
        if redraw || learned {
            self.record_sync();
        }
        redraw |= self.daemon_learned(host, daemon);
        // Plugin channel traffic first, on every wake (the requests filed
        // for this window go out through its link; the link's channel
        // updates go to the plugin host); the rest is the window's.
        let updates = match self.session.as_ref() {
            Some(s) if s.end.is_none() => self.plugin_session_wake(&*s.link, updates),
            _ => updates,
        };
        for u in updates {
            redraw |= self.session_update(host, u, now);
        }
        // An `auto` window whose session could not be made becomes an
        // ordinary window (`auto`).
        if self.fall_back_to_plain(host) {
            return true;
        }
        self.sync_plugin_session();
        // The state banner shows while no other banner does, and follows
        // the state; another banner (a refused action) takes precedence
        // until it expires.
        let want = self.session_banner().map(|t| super::strip_controls(&t));
        let showing_state = self.session_state_banner_shown
            && self.banner.as_ref().is_some_and(|b| b.until.is_none());
        match want {
            Some(text) if self.banner.is_none() || showing_state => {
                if self.banner.as_ref().is_none_or(|b| b.text != text) {
                    self.banner = Some(super::Banner { text, until: None });
                    redraw = true;
                }
                self.session_state_banner_shown = true;
            }
            None if showing_state => {
                self.banner = None;
                self.session_state_banner_shown = false;
                redraw = true;
            }
            _ => {}
        }
        if redraw {
            self.chrome_update(host);
        }
        redraw
    }

    /// What plugins see of the session follows the link: its description
    /// while attached, nothing once the link ended (its channels end).
    pub(super) fn sync_plugin_session(&mut self) {
        let want = self
            .session
            .as_ref()
            .filter(|s| s.end.is_none())
            .map(|s| crate::plugins::PluginSession::from_info(&s.info));
        if self.plugin_session() != want.as_ref() {
            self.set_plugin_session(want);
        }
    }

    fn session_update(&mut self, host: &mut dyn Host, u: SessionUpdate, now: Instant) -> bool {
        match u {
            SessionUpdate::Layout(view) => {
                self.session_layout_arrived(host, *view, now);
                true
            }
            SessionUpdate::PaneAdded { pane, handle } => {
                self.session_pane_added(pane, *handle);
                true
            }
            SessionUpdate::PaneGone { pane, reason } => {
                self.session_pane_gone(pane, reason);
                true
            }
            SessionUpdate::Size { cols, rows, policy } => {
                if let Some(s) = self.session.as_mut() {
                    s.size = Some((cols, rows));
                    s.policy = Some(policy);
                }
                true
            }
            SessionUpdate::Meta { pane, meta } => {
                if let Some(st) = self.panes.get_mut(&pane) {
                    st.exit_banner = meta
                        .hold_text
                        .as_deref()
                        .map(super::strip_controls)
                        .filter(|t| !t.is_empty());
                }
                true
            }
            SessionUpdate::TrayPreview { pane, lines } => {
                // Drawn by the tray (`tray_wake`), at most a few lines of
                // bounded length kept per pane.
                if let Some(s) = self.session.as_mut() {
                    let lines = preview_of(&lines, 32);
                    s.previews.insert(pane, lines);
                }
                !self.tray.is_empty()
            }
            SessionUpdate::IntentResult { id, outcome } => {
                self.session_outcome(host, id, &outcome);
                true
            }
            // A pane this window detached (`close`); other moves are the
            // overview's.
            SessionUpdate::MovedIn { call, outcome } if self.pane_detach_awaited(call) => {
                self.pane_detach_answered(host, call, outcome, now);
                true
            }
            // A tab or a pane this window gave to another window (`moves`).
            SessionUpdate::MovedIn { call, outcome } if self.window_move_awaited(call) => {
                self.window_move_answered(host, call, outcome);
                true
            }
            // Another account's session reaches nothing of this account's
            // desktop: the daemon sends a guest no notification, clipboard
            // or question (session-sharing 3.3), and a window as a guest
            // does not act on one that comes all the same.
            SessionUpdate::Notify(_) | SessionUpdate::ClipboardWrite { .. } if self.is_guest() => {
                false
            }
            SessionUpdate::ClipboardRead { id, .. } if self.is_guest() => {
                if let Some(s) = &self.session {
                    s.link.answer(ClientAnswer::Clipboard { id, data: None });
                }
                false
            }
            SessionUpdate::Confirm(p) if self.is_guest() => {
                if let Some(s) = &self.session {
                    s.link.answer(ClientAnswer::Confirm {
                        id: p.id,
                        choice: ConfirmChoice::Decline,
                    });
                }
                false
            }
            SessionUpdate::Notify(n) => {
                // The daemon's desktop channel (spec 14.4) through this
                // window's Phase 3 policy and limiter.
                let pane = self.focused_pane();
                let t = crate::notify::Trigger::Program {
                    title: n.title,
                    body: n.body,
                    urgency: Some(n.urgency),
                };
                self.notify_trigger(host, pane, t, now)
            }
            SessionUpdate::ClipboardWrite { pane, kind, data } => {
                self.session_clipboard_write(host, pane, kind, &data);
                false
            }
            SessionUpdate::ClipboardRead { id, pane, kind } => {
                self.session_clipboard_read(host, id, pane, kind);
                true
            }
            SessionUpdate::Confirm(p) => {
                let pid = PromptId(self.next_token);
                self.next_token += 1;
                let request = ConfirmRequest {
                    title: super::strip_controls(&p.title),
                    detail: super::strip_controls(&p.detail),
                    accept: super::strip_controls(&p.accept),
                    destructive: p.destructive,
                };
                if host.confirm(pid, &request) {
                    self.closes.insert(pid, Pending::SessionConfirm(p.id));
                } else if let Some(s) = &self.session {
                    s.link.answer(ClientAnswer::Confirm {
                        id: p.id,
                        choice: ConfirmChoice::Decline,
                    });
                }
                false
            }
            SessionUpdate::Connection(state) => {
                let attached = matches!(state, ConnectionState::Connected { .. });
                if let Some(s) = self.session.as_mut() {
                    // The list after a reattach says what is there, not
                    // what began.
                    if matches!(state, ConnectionState::Reconnecting { .. }) {
                        s.controlled = false;
                    }
                    s.info.state = state.clone();
                    if let ConnectionState::Closed(why) = state
                        && s.end.is_none()
                    {
                        s.end = Some(SessionEnd::Closed(why));
                    }
                }
                if attached {
                    self.overview_attached(host, now);
                }
                true
            }
            SessionUpdate::Ended { code } => {
                if let Some(s) = self.session.as_mut() {
                    s.end = Some(SessionEnd::Ended(code));
                }
                self.banner = None;
                // A window that is a session only because new windows are
                // kept running does what an ordinary window does when its
                // last shell exits (`auto`).
                self.auto_ended(host, code);
                true
            }
            SessionUpdate::Detached { by_other } => {
                if let Some(s) = self.session.as_mut() {
                    s.end = Some(SessionEnd::Detached { by_other });
                }
                self.banner = None;
                true
            }
            // A list from another account's daemon would be shown as this
            // account's own sessions: the window never asks for one there.
            SessionUpdate::Sessions(_) if self.is_guest() => false,
            SessionUpdate::Sessions(list) => {
                self.sessions_listed(host, None, Ok(list));
                true
            }
            SessionUpdate::Roster(members) => self.session_roster(host, members, now),
            SessionUpdate::Controls(list) => self.session_controls(host, list, now),
            SessionUpdate::ControlKicked { outcome, .. } => {
                self.control_kicked(host, &outcome, now)
            }
            SessionUpdate::TabBroken { tab, result } => self.tab_broken(host, tab, result),
            // Plugin channels went to the plugin host before (in
            // `plugin_session_wake`); displayed events have no consumer in
            // the window yet.
            SessionUpdate::Event(_)
            | SessionUpdate::ChannelOpened(_)
            | SessionUpdate::ChannelData { .. }
            | SessionUpdate::ChannelClosed { .. } => false,
            // Bring here and raise (the overview's).
            SessionUpdate::MovedIn { call, outcome } => self.overview_moved_in(host, call, outcome),
            SessionUpdate::Merged { into_name, .. } => self.overview_merged(host, &into_name),
            SessionUpdate::RaiseAsked { token, focus } => {
                self.overview_raise_asked(host, token, focus)
            }
            // The status bar's figures (`status_bar`); the bar redraws when
            // its text changed.
            SessionUpdate::HostStats(f) => self.bar_host_stats(*f),
        }
    }

    /// A new layout document: the model is replaced, panes new to the
    /// window get placeholders, panes gone from it are dropped.
    fn session_layout_arrived(
        &mut self,
        host: &mut dyn Host,
        view: crate::session::LayoutView,
        now: Instant,
    ) {
        // The window's view tabs take ids above the counter's range: a
        // layout naming one would hide a view's pane. It is not applied.
        if names_reserved_ids(&view) {
            if let Some(s) = self.session.as_mut()
                && !std::mem::replace(&mut s.refused_reserved, true)
            {
                self.show_banner(RESERVED_LAYOUT.to_owned(), BannerKind::Warning);
            }
            return;
        }
        let rev = view.rev;
        let before = self.focused_pane();
        let before_tab = self.active_tab();
        // A window that has just become this session keeps its panes'
        // last frames under the session's ids (`promote`).
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let rekeyed = self.handover_layout(&view.facts);
        let Some(s) = self.session.as_mut() else {
            return;
        };
        s.rev = view.rev;
        s.laid_out = true;
        s.info.name.clone_from(&view.name);
        super::auto::note_name(s, &view.name);
        s.facts = view.facts.iter().cloned().collect();
        let independent = s.independent;
        let waker = s.waker.clone();
        self.model.replace_layout(view.layout);
        // An independent view keeps its own tab and focus while they exist.
        if let Some((tab, pane)) = independent {
            self.local_navigation(&Intent::GotoTab { tab: wt(tab) }, now);
            self.local_navigation(&Intent::FocusPane { pane: wp(pane) }, now);
        }
        // Every pane of the layout and the tray has a state.
        let mut wanted: HashSet<PaneId> = self.pane_ids().into_iter().collect();
        wanted.extend(self.model.tray().iter().map(|c| c.pane()));
        for p in &wanted {
            if !self.panes.contains_key(p) {
                let pane = placeholder_pane(&self.config, "", waker.clone());
                self.panes.insert(*p, PaneState::new(pane));
            }
        }
        let gone: Vec<PaneId> = self
            .panes
            .keys()
            .filter(|p| !wanted.contains(p))
            .copied()
            .collect();
        for p in gone {
            self.panes.remove(&p);
            self.forget_pane(p);
            if self.mouse.selecting == Some(p) {
                self.mouse.selecting = None;
            }
        }
        // Facts the window shows (program and profile for titles, the
        // hold banner of an ended pane).
        let facts: Vec<(PaneId, PaneFacts)> = view.facts;
        for (p, f) in facts {
            let title = self.profile_title_of(f.profile.as_deref());
            if let Some(st) = self.panes.get_mut(&p) {
                st.program = crate::notify::sanitize(&f.program, 256);
                st.profile.clone_from(&f.profile);
                st.profile_title = title;
                st.integrated = f.integrated;
                if let Some(e) = &f.exited {
                    st.exited.get_or_insert(Some(crabitty_pty::ExitStatus {
                        code: e.code,
                        signal: e.signal,
                    }));
                } else {
                    st.exited = None;
                }
            }
        }
        // The overview's focus hint, with the first layout only.
        self.apply_focus_hint(now);
        self.sync_tray(now);
        let after = self.focused_pane();
        let after_tab = self.active_tab();
        // The same panes and tabs under the session's ids: nothing was
        // hidden and the focus did not move.
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let (before, before_tab) = if rekeyed {
            (after, after_tab)
        } else {
            (before, before_tab)
        };
        if after_tab != before_tab {
            self.model.set_hidden(before_tab, Some(now));
            self.model.set_hidden(after_tab, None);
        }
        if before != after && self.focused {
            self.send_focus(before, false);
            self.send_focus(after, true);
            self.reset_blink(host);
        }
        // What a focus change does in a plain window (`focus_changed`),
        // besides the reports above; a selection being dragged stays.
        if before != after {
            self.ime_area = None;
            self.mouse.last_cell = None;
            self.chrome_update(host);
        }
        self.pointer_document(host, rev, before, after);
        // A window that is a session only because new windows are kept
        // running records its tabs and splits, to be built again when its
        // session is gone at the next start: a new layout may change them.
        self.record_sync();
    }

    pub(super) fn session_pane_added(&mut self, pane: PaneId, handle: Pane) {
        match self.panes.get_mut(&pane) {
            Some(st) => {
                let old = std::mem::replace(&mut st.pane, handle);
                old.terminate();
                st.selection = None;
                st.scroll_top = None;
                st.title = super::strip_controls(st.pane.lock().title());
            }
            None => {
                self.panes.insert(pane, PaneState::new(handle));
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        self.handover_mirror(pane);
        if let Some(s) = self.session.as_mut() {
            s.history_asked.remove(&pane);
        }
        self.renderer.retain_views(&[]);
        // Plugins read, subscribe to and record the mirror, not the
        // placeholder it replaced.
        self.plugin_handles_stale();
    }

    fn session_pane_gone(&mut self, pane: PaneId, reason: GoneReason) {
        let Some(waker) = self.session.as_ref().map(|s| s.waker.clone()) else {
            return;
        };
        let text = match reason {
            GoneReason::Failed => "\r\n[the pane's stream failed]\r\n",
            _ => "",
        };
        if let Some(st) = self.panes.get_mut(&pane) {
            st.pane = placeholder_pane(&self.config, text, waker);
            st.selection = None;
            st.scroll_top = None;
        }
        self.plugin_handles_stale();
    }

    /// An intent's answer: a confirmation asked, a refusal shown.
    fn session_outcome(&mut self, host: &mut dyn Host, id: IntentId, outcome: &IntentOutcome) {
        let pending = self.session.as_mut().and_then(|s| s.pending.remove(&id));
        if let Some(PendingIntent::Pointer(pane)) = pending {
            self.pointer_outcome(host, pane, outcome);
            return;
        }
        if let Some(PendingIntent::UndoPark(pane)) = pending {
            if matches!(outcome, IntentOutcome::Applied { .. }) {
                self.suspend_parked(pane);
            } else {
                self.nothing_to_undo(host);
            }
            return;
        }
        if let (IntentOutcome::NeedsConfirm(text), Some(PendingIntent::Confirmable(intent))) =
            (outcome, pending)
        {
            let pid = PromptId(self.next_token);
            self.next_token += 1;
            let request = ConfirmRequest {
                title: "Close?".into(),
                detail: super::strip_controls(text),
                accept: "Close".into(),
                destructive: true,
            };
            if host.confirm(pid, &request) {
                self.closes.insert(pid, Pending::SessionIntent(intent));
            }
            return;
        }
        if let Some(t) = outcome_text(outcome) {
            self.show_banner(t, BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// The user answered a session question asked through
    /// [`Host::confirm`].
    pub(super) fn answer_session(&mut self, pending: Pending, yes: bool) {
        let Some(s) = &self.session else {
            return;
        };
        match pending {
            Pending::SessionIntent(i) if yes => {
                s.link.send_intent(confirmed(i));
            }
            Pending::SessionConfirm(id) => s.link.answer(ClientAnswer::Confirm {
                id,
                choice: if yes {
                    ConfirmChoice::Accept
                } else {
                    ConfirmChoice::Decline
                },
            }),
            Pending::SessionClipboard { id, kind } => {
                if yes {
                    let token = self.next_token;
                    self.next_token += 1;
                    self.reads.insert(
                        token,
                        (self.focused_pane(), super::ReadPurpose::Session(id)),
                    );
                    self.pending_session_reads.push((token, kind));
                    self.pane().waker().wake();
                } else {
                    s.link.answer(ClientAnswer::Clipboard { id, data: None });
                }
            }
            _ => {}
        }
    }

    /// Clipboard reads asked for while answering a prompt go to the host
    /// on the next wake.
    pub(super) fn take_session_reads(&mut self, host: &mut dyn Host) {
        for (token, kind) in std::mem::take(&mut self.pending_session_reads) {
            host.read_clipboard(kind, crate::ClipboardToken(token));
        }
    }

    /// Answers a session clipboard read with the host's clipboard text.
    pub(super) fn answer_session_read(&mut self, id: u64, text: Option<String>) {
        if let Some(s) = &self.session {
            s.link.answer(ClientAnswer::Clipboard {
                id,
                data: text.map(String::into_bytes),
            });
        }
    }

    /// An OSC 52 write from a session pane under this window's own policy
    /// (spec 5.8, 5.9).
    fn session_clipboard_write(
        &mut self,
        host: &mut dyn Host,
        _pane: PaneId,
        kind: WireClipboard,
        data: &[u8],
    ) {
        use crabitty_config::model::Osc52Write;
        if self.config.clipboard.osc52_write == Osc52Write::Deny {
            return;
        }
        let text = crate::osc52::write_text(data);
        host.set_clipboard(local_kind(kind), text);
        if !data.is_empty() {
            self.show_toast(
                host,
                super::toast::PROGRAM_COPIED.to_owned(),
                Instant::now(),
            );
        }
    }

    /// An OSC 52 read from a session pane: always asked (spec 5.8; threat
    /// model check 7), refused when the policy refuses reads.
    fn session_clipboard_read(
        &mut self,
        host: &mut dyn Host,
        id: u64,
        pane: PaneId,
        kind: WireClipboard,
    ) {
        use crabitty_config::model::Osc52Read;
        let refuse = self.config.clipboard.osc52_read == Osc52Read::Deny;
        if refuse {
            if let Some(s) = &self.session {
                s.link.answer(ClientAnswer::Clipboard { id, data: None });
            }
            return;
        }
        let pid = PromptId(self.next_token);
        self.next_token += 1;
        let title = self.pane_title(pane).unwrap_or_default().to_owned();
        let request = ConfirmRequest {
            title: "Allow a session program to read the clipboard?".into(),
            detail: if title.is_empty() {
                "A program in this session asked for the clipboard's content.".into()
            } else {
                format!("\u{201c}{title}\u{201d} asked for the clipboard's content.")
            },
            accept: "Allow".into(),
            destructive: false,
        };
        if host.confirm(pid, &request) {
            self.closes.insert(
                pid,
                Pending::SessionClipboard {
                    id,
                    kind: local_kind(kind),
                },
            );
        } else if let Some(s) = &self.session {
            s.link.answer(ClientAnswer::Clipboard { id, data: None });
        }
    }

    // ---------------------------------------------------------- intents

    /// Sends an intent over the link (ids are this process's; the link
    /// maps them). Navigation in an independent view stays local.
    pub(super) fn session_intent(&mut self, i: Intent, now: Instant) -> Option<IntentId> {
        let s = self.session.as_ref()?;
        if s.end.is_some() {
            return None;
        }
        let navigation = matches!(
            i,
            Intent::GotoTab { .. }
                | Intent::FocusPane { .. }
                | Intent::FocusDirection { .. }
                | Intent::CyclePane { .. }
        );
        if navigation && s.independent_view() {
            self.local_navigation(&i, now);
            let tab = self.active_tab();
            let pane = self.focused_pane();
            if let Some(s) = self.session.as_mut() {
                s.independent = Some((tab, pane));
                s.link.independent_focus(tab, pane);
            }
            return None;
        }
        let i = self.session_geometry(i);
        let confirmable = match &i {
            Intent::ClosePane {
                confirmed: false, ..
            }
            | Intent::CloseTab {
                confirmed: false, ..
            } => Some(PendingIntent::Confirmable(i.clone())),
            _ => None,
        };
        let s = self.session.as_mut()?;
        let id = s.link.send_intent(i);
        if let Some(p) = confirmable {
            s.pending.insert(id, p);
        }
        Some(id)
    }

    /// Whether this is a session window that follows its session's focus
    /// (not an independent or read-only view) and is still attached.
    pub(super) fn follows_session(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| !s.independent_view() && s.end.is_none())
    }

    /// Whether the session daemon reports focus to the programs of this
    /// window's panes (mode 1004) itself: it does for the windows that
    /// follow one of its sessions, from the layout's focused pane and
    /// their presence. A tmux link reaches no session daemon, and an
    /// independent view's own focus is not the session's.
    pub(super) fn daemon_reports_focus(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| !s.independent_view() && !s.info.tmux)
    }

    /// Asks the session daemon to focus `pane` for the pointer; `false`
    /// when nothing was sent (the link ended).
    pub(super) fn session_pointer_intent(&mut self, pane: PaneId, now: Instant) -> bool {
        let Some(id) = self.session_intent(Intent::FocusPane { pane: wp(pane) }, now) else {
            return false;
        };
        if let Some(s) = self.session.as_mut() {
            s.pending.insert(id, PendingIntent::Pointer(pane));
        }
        true
    }

    /// Sends the undo of a Ctrl+Z park of `parked`; the Ctrl+Z follows
    /// the daemon's answer ([`session_outcome`](Self::session_outcome)).
    pub(super) fn session_undo_park(&mut self, parked: PaneId, now: Instant) {
        let undo = Intent::UndoPark { pane: wp(parked) };
        if let Some(id) = self.session_intent(undo, now)
            && let Some(s) = self.session.as_mut()
        {
            s.pending.insert(id, PendingIntent::UndoPark(parked));
        }
    }

    /// Focuses the pane the daemon's ids in `focus` name (the overview's
    /// Enter, or its hint): selects its tab and focuses it with the
    /// navigation intents (an independent or read-only view navigates
    /// locally, `session_intent`), or restores a parked pane beside the
    /// focused one. `Err`: why nothing was done (the layout does not name
    /// the pane; a read-only window restores nothing).
    pub(super) fn session_focus(
        &mut self,
        focus: crate::launch::FocusHint,
        now: Instant,
    ) -> Result<(), &'static str> {
        use crate::launch::FocusHint;
        let s = self
            .session
            .as_ref()
            .ok_or("this window shows no session")?;
        let wire = match focus {
            FocusHint::Pane { pane, .. } | FocusHint::Parked(pane) => pane,
        };
        let local = s
            .facts
            .iter()
            .find(|(_, f)| f.pane == wire)
            .map(|(p, _)| *p)
            .ok_or("that pane is no longer in the session")?;
        let read_only = s.read_only();
        match focus {
            FocusHint::Pane { .. } => {
                let tab = self
                    .model
                    .index_of_pane(local)
                    .map(|i| self.model.tabs()[i].id())
                    .ok_or("that pane is no longer in the session")?;
                self.session_intent(Intent::GotoTab { tab: wt(tab) }, now);
                self.session_intent(Intent::FocusPane { pane: wp(local) }, now);
            }
            FocusHint::Parked(_) if read_only => {
                return Err("this window is attached read-only");
            }
            FocusHint::Parked(_) => {
                self.session_intent(restore_intent(local, RestoreTarget::Beside), now);
            }
        }
        Ok(())
    }

    /// The overview's focus hint (`open_session_window`), with the first
    /// layout document: taken, so no later document applies it.
    fn apply_focus_hint(&mut self, now: Instant) {
        let hint = self.session.as_mut().and_then(|s| s.focus_hint.take());
        if let Some(h) = hint {
            let _ = self.session_focus(h, now);
        }
    }

    /// Applies a navigation intent to the window's own copy of the layout
    /// (an independent view, spec 5.5); nothing reaches the daemon.
    fn local_navigation(&mut self, i: &Intent, now: Instant) {
        let _ = self.model.apply(i, &self.panes, now);
    }

    /// Converts the window's pixel geometry in an intent to session cells
    /// (`DragDivider`'s position, spec 5.6).
    fn session_geometry(&self, i: Intent) -> Intent {
        match i {
            Intent::DragDivider { tab, path, pos } => {
                let axis = self
                    .model
                    .tab(TabId(tab.0))
                    .and_then(|t| t.tree().axis_at(&crate::layout::SplitPath(path.clone())));
                let (ox, oy) = self.session_origin();
                let (cw, ch) = self.cell_px();
                // A window showing a part of the session: the cell under
                // the pointer counts from the first cell shown.
                let first = self.session_part().map_or((0, 0), |v| (v.x, v.y));
                let cells = match axis {
                    Some(Axis::Vertical) => {
                        u32::from(pos).saturating_sub(oy) / ch + u32::from(first.1)
                    }
                    _ => u32::from(pos).saturating_sub(ox) / cw + u32::from(first.0),
                };
                Intent::DragDivider {
                    tab,
                    path,
                    pos: u16::try_from(cells).unwrap_or(u16::MAX),
                }
            }
            other => other,
        }
    }

    /// A layout action in a session window (spec 5.6, 10.1): sent as an
    /// intent. `None`: not a layout action; the window runs it as for a
    /// local window (search, selection, palette, scrolling, ...).
    pub(super) fn session_perform(
        &mut self,
        host: &mut dyn Host,
        id: &str,
        arg: &ActionArg,
    ) -> Option<Result<(), ActionError>> {
        self.session.as_ref()?;
        let now = Instant::now();
        // A profile is this account's setting: another account's daemon
        // gets none of its names and starts its own default.
        let guest = self.is_guest();
        let launch = |profile: Option<String>| Launch {
            profile: profile.filter(|_| !guest),
            cwd: None,
            argv: None,
        };
        match id {
            "session_detach" => {
                self.keep_session(super::auto::Kept::Detached);
                self.detach_session();
                host.close(None);
                return Some(Ok(()));
            }
            "session_kill" => {
                if self.session.as_ref().is_some_and(|s| s.read_only()) {
                    return Some(Err(ActionError::Unavailable(
                        "this window is attached read-only",
                    )));
                }
                if self.session.as_ref().is_some_and(|s| !s.may_manage()) {
                    return Some(Err(ActionError::Unavailable(NOT_ADMIN)));
                }
                self.ask_kill_session(host);
                return Some(Ok(()));
            }
            "session_follow" => {
                let v = match self.session.as_ref().map(|s| s.info.view) {
                    Some(ViewMode::Independent) => ViewMode::Follow,
                    _ => ViewMode::Independent,
                };
                self.set_session_view(v);
                host.request_redraw();
                return Some(Ok(()));
            }
            _ => {}
        }
        let pane = wp(self.focused_pane());
        let tab = wt(self.active_tab());
        let intent = match (id, arg) {
            ("new_tab", ActionArg::Profile(p)) => Intent::NewTab(launch(p.clone())),
            ("duplicate_tab", _) => Intent::DuplicateTab { tab },
            ("close_tab", _) => Intent::CloseTab {
                tab,
                confirmed: false,
            },
            ("close_other_tabs", _) => {
                let others: Vec<TabId> = self
                    .model
                    .tabs()
                    .iter()
                    .map(|t| t.id())
                    .filter(|t| wt(*t) != tab)
                    .collect();
                for t in others {
                    self.session_intent(
                        Intent::CloseTab {
                            tab: wt(t),
                            confirmed: false,
                        },
                        now,
                    );
                }
                return Some(Ok(()));
            }
            ("move_tab_to_new_window", _) => return Some(self.break_tab_out(host)),
            ("next_tab" | "previous_tab", _) => {
                let n = self.model.len();
                let active = self.model.active();
                let i = if id == "next_tab" {
                    (active + 1) % n
                } else {
                    (active + n - 1) % n
                };
                Intent::GotoTab {
                    tab: wt(self.model.tabs()[i].id()),
                }
            }
            ("goto_tab", ActionArg::Tab(t)) => {
                let n = self.model.len();
                let i = match t {
                    TabIndex::Last => n - 1,
                    TabIndex::Nth(k) => usize::from(k - 1).min(n - 1),
                };
                Intent::GotoTab {
                    tab: wt(self.model.tabs()[i].id()),
                }
            }
            ("move_tab_left" | "move_tab_right", _) => {
                let i = self.model.active();
                let j = if id == "move_tab_left" {
                    i.checked_sub(1)
                } else {
                    (i + 1 < self.model.len()).then_some(i + 1)
                };
                let Some(j) = j else {
                    return Some(Ok(()));
                };
                Intent::MoveTab {
                    tab,
                    index: u16::try_from(j).unwrap_or(u16::MAX),
                }
            }
            ("split_right" | "split_down", ActionArg::Profile(p)) => Intent::Split {
                pane,
                axis: wire_axis(if id == "split_right" {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                }),
                launch: launch(p.clone()),
            },
            ("close_pane", _) => Intent::ClosePane {
                pane,
                confirmed: false,
            },
            ("focus_pane", ActionArg::Direction(d)) => Intent::FocusDirection {
                dir: super::model::wdir(*d),
            },
            ("next_pane" | "previous_pane", _) => Intent::CyclePane {
                forward: id == "next_pane",
            },
            ("resize_pane", ActionArg::Direction(d)) => Intent::ResizePane {
                dir: super::model::wdir(*d),
            },
            ("toggle_zoom", _) => Intent::ToggleZoom { tab },
            ("equalize_panes", _) => Intent::Equalize { tab },
            ("close_window", _) => {
                // `sessions.on_close` decides (`close`).
                self.close_window_action(host);
                return Some(Ok(()));
            }
            ("park_pane", _) => Intent::Park {
                pane,
                reason: ParkReason::User,
            },
            (
                "restore_parked"
                | "restore_parked_split"
                | "restore_parked_here"
                | "restore_parked_tab"
                | "dismiss_parked",
                ActionArg::Parked(sel),
            ) => {
                let parked = match self.tray.resolve(*sel) {
                    Ok(p) => p,
                    Err(crate::park::TrayError::Ambiguous) => {
                        self.open_palette(host, crate::palette::PaletteMode::Parked);
                        return Some(Ok(()));
                    }
                    Err(_) if self.tray.is_empty() => {
                        return Some(Err(ActionError::Unavailable("no parked tasks")));
                    }
                    Err(_) => return Some(Err(ActionError::Unavailable("no such parked task"))),
                };
                match id {
                    "dismiss_parked" => Intent::DismissParked { pane: wp(parked) },
                    "restore_parked_here" => restore_intent(parked, RestoreTarget::Here),
                    "restore_parked_tab" => restore_intent(parked, RestoreTarget::Tab),
                    _ => restore_intent(parked, RestoreTarget::Beside),
                }
            }
            ("job_foreground" | "job_background", ActionArg::Job(n)) => {
                let Some(number) = *n else {
                    return Some(Err(ActionError::Unavailable(
                        "name the job (job_foreground:N) in a session window",
                    )));
                };
                Intent::Job {
                    pane,
                    number,
                    background: id == "job_background",
                }
            }
            _ => return None,
        };
        if self.session.as_ref().is_some_and(|s| s.read_only())
            && !matches!(
                intent,
                Intent::GotoTab { .. }
                    | Intent::FocusPane { .. }
                    | Intent::FocusDirection { .. }
                    | Intent::CyclePane { .. }
            )
        {
            return Some(Err(ActionError::Unavailable(
                "this window is attached read-only",
            )));
        }
        self.session_intent(intent, now);
        host.request_redraw();
        Some(Ok(()))
    }

    /// A session window asks to close one pane or tab: the daemon decides
    /// whether a program runs and answers `NeedsConfirm` (spec 5.6).
    /// Returns `false` for a local window.
    pub(super) fn session_close(
        &mut self,
        host: &mut dyn Host,
        target: super::CloseTarget,
    ) -> bool {
        if self.session.is_none() {
            return false;
        }
        let now = Instant::now();
        match target {
            super::CloseTarget::Pane(p) => {
                self.session_intent(
                    Intent::ClosePane {
                        pane: wp(p),
                        confirmed: false,
                    },
                    now,
                );
            }
            super::CloseTarget::Tab(t) => {
                self.session_intent(
                    Intent::CloseTab {
                        tab: wt(t),
                        confirmed: false,
                    },
                    now,
                );
            }
            super::CloseTarget::OtherTabs(keep) => {
                let others: Vec<TabId> = self
                    .model
                    .tabs()
                    .iter()
                    .map(|t| t.id())
                    .filter(|t| *t != keep)
                    .collect();
                for t in others {
                    self.session_intent(
                        Intent::CloseTab {
                            tab: wt(t),
                            confirmed: false,
                        },
                        now,
                    );
                }
            }
            super::CloseTarget::Parked(p) => {
                self.session_intent(Intent::DismissParked { pane: wp(p) }, now);
            }
            // Every way of closing the window asks as `close` says.
            super::CloseTarget::Window => self.close_window_action(host),
        }
        host.request_redraw();
        true
    }

    /// Ends a session for good: every tab closes (spec 10.1's "Kill
    /// session", confirmed by the caller).
    pub(super) fn kill_session(&mut self) {
        let now = Instant::now();
        let tabs: Vec<TabId> = self.model.tabs().iter().map(|t| t.id()).collect();
        for t in tabs {
            self.session_intent(
                Intent::CloseTab {
                    tab: wt(t),
                    confirmed: true,
                },
                now,
            );
        }
    }

    /// Follow or independent (spec 5.5; the palette's "Follow" and
    /// "Unfollow").
    pub(super) fn set_session_view(&mut self, v: ViewMode) {
        if let Some(s) = self.session.as_mut() {
            s.link.set_view(v);
            s.info.view = v;
            s.independent = None;
        }
    }

    /// Whether Phase 3 notification triggers run for this window's panes:
    /// never for session panes (the daemon's desktop channel delivers,
    /// spec 10.1).
    pub(super) fn local_triggers(&self) -> bool {
        self.session.is_none()
    }

    /// A pane's facts from the daemon's layout document.
    pub fn session_pane_facts(&self, pane: PaneId) -> Option<PaneFacts> {
        self.session.as_ref()?.facts.get(&pane).cloned()
    }

    /// The link's last area report (tests).
    pub fn session_reported_area(&self) -> Option<(u16, u16, (u16, u16))> {
        self.session.as_ref()?.reported
    }
}

/// A link that never connected: it says why (spec 10.1's banner) and
/// does nothing else.
pub(super) struct FailedLink {
    info: SessionInfoView,
    told: std::sync::atomic::AtomicBool,
}

impl FailedLink {
    pub(super) fn new(request: &crate::instance::WindowRequest, why: String) -> Self {
        let w = request.session.clone().unwrap_or_default();
        Self {
            info: SessionInfoView {
                name: w.session.unwrap_or_default(),
                host: w.host.clone().unwrap_or_default(),
                alias: w.host,
                role: if w.read_only {
                    Role::ReadOnly
                } else {
                    Role::ReadWrite
                },
                view: ViewMode::Follow,
                state: ConnectionState::Closed(crate::notify::sanitize(&why, 256)),
                tmux: w.tmux,
            },
            told: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl SessionLink for FailedLink {
    fn info(&self) -> SessionInfoView {
        self.info.clone()
    }
    fn send_intent(&self, _: Intent) -> IntentId {
        IntentId(0)
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        if self.told.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return Vec::new();
        }
        vec![SessionUpdate::Connection(self.info.state.clone())]
    }
    fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
    fn presence(&self, _: Presence) {}
    fn answer(&self, _: ClientAnswer) {}
    fn set_view(&self, _: ViewMode) {}
    fn open_channel(&self, _: &str, _: &str) -> Result<crate::session::ChannelId, String> {
        Err("not connected".into())
    }
    fn channel_send(&self, _: crate::session::ChannelId, _: Vec<u8>) {}
    fn detach(&self) {}
}

/// The same intent with `confirmed = true`.
fn confirmed(i: Intent) -> Intent {
    match i {
        Intent::ClosePane { pane, .. } => Intent::ClosePane {
            pane,
            confirmed: true,
        },
        Intent::CloseTab { tab, .. } => Intent::CloseTab {
            tab,
            confirmed: true,
        },
        other => other,
    }
}

fn local_kind(k: WireClipboard) -> ClipboardKind {
    match k {
        WireClipboard::Clipboard => ClipboardKind::Clipboard,
        WireClipboard::Primary => ClipboardKind::Primary,
    }
}
