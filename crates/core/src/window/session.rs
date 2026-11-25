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
use crabitty_render::ChromeItem;
use crabitty_session_proto::intent::{
    self as pi, Intent, IntentOutcome, Launch, ParkReason, RestoreHow, SizePolicy,
};
use crabitty_session_proto::layout::PaneFacts;
use crabitty_session_proto::msg::{ClipboardKind as WireClipboard, ConfirmChoice, GoneReason};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use super::model::{wp, wt};
use super::{BannerKind, PaneState, Pending, TerminalWindow};
use crate::action::{ActionArg, ActionError, TabIndex};
use crate::chrome::StatusChrome;
use crate::layout::{Axis, Layout, PaneId, Rect, TabId};
use crate::plugins::Tone;
use crate::session::{
    ClientAnswer, ConnectionState, IntentId, Presence, Role, SessionInfoView, SessionLink,
    SessionUpdate, ViewMode,
};
use crate::{ClipboardKind, ConfirmRequest, Host, Pane, PaneSource, PromptId, Waker, WinSize};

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
        }
    }

    fn read_only(&self) -> bool {
        self.info.role == Role::ReadOnly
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
        if let Some(end) = &self.end {
            return Some(match end {
                SessionEnd::Ended(Some(c)) => {
                    format!("The session ended (exit code {c}). Close the window.")
                }
                SessionEnd::Ended(None) => "The session ended. Close the window.".into(),
                SessionEnd::Detached { by_other: true } => {
                    "Detached by another client. The session lives on.".into()
                }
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

    /// The chip's text and tone (spec 10.1).
    fn chip(&self) -> (String, Tone) {
        let (state, tone) = match (&self.end, &self.info.state) {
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
        };
        let mut text = String::new();
        let name = crate::notify::sanitize(&self.info.name, 64);
        text.push_str(if name.is_empty() { "session" } else { &name });
        let host = crate::notify::sanitize(&self.info.host, 64);
        if !host.is_empty() {
            text.push_str(" @ ");
            text.push_str(&host);
        }
        text.push_str(" \u{b7} ");
        text.push_str(&state);
        if self.read_only() {
            text.push_str(" \u{b7} read-only");
        }
        if self.info.view == ViewMode::Independent {
            text.push_str(" \u{b7} independent");
        }
        (text, tone)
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
        self.attach_session(host, link);
    }

    /// Whether this is a session window.
    pub fn is_session(&self) -> bool {
        self.session.is_some()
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
    fn session_origin(&self) -> (u32, u32) {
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
    /// cut to the content area. `None` before the daemon's size arrived
    /// (the window then lays out its placeholder like a local window).
    pub(super) fn session_layout_px(&self) -> Option<Layout> {
        let s = self.session.as_ref()?;
        let (cols, rows) = s.size.filter(|_| s.laid_out)?;
        let bounds = self.content_bounds();
        let (ox, oy) = self.session_origin();
        let (cw, ch) = self.cell_px();
        let px = |c: crate::session_layout::CellRect| -> Rect {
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
                let r = px(c);
                let r = if c.cols == 1 {
                    let w = line.min(r[2]);
                    [r[0] + (r[2] - w) / 2, r[1], w, r[3]]
                } else {
                    let h = line.min(r[3]);
                    [r[0], r[1] + (r[3] - h) / 2, r[2], h]
                };
                clip(r, bounds).map(|r| (path, r))
            })
            .collect();
        Some(Layout { panes, dividers })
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
        // each clipped edge.
        if let Some((cols, rows)) = self.session_size() {
            let b = self.content_bounds();
            let (ox, oy) = self.session_origin();
            let (cw, ch) = self.cell_px();
            let accent = crate::chrome::ChromeColors::from_config(&self.config.colors).accent;
            let line = self.layout_params().divider.max(2);
            if ox + u32::from(cols) * cw > b[0] + b[2] {
                let x = (b[0] + b[2]).saturating_sub(line);
                items.push(crate::chrome::solid([x, b[1], line, b[3]], accent));
            }
            if oy + u32::from(rows) * ch > b[1] + b[3] {
                let y = (b[1] + b[3]).saturating_sub(line);
                items.push(crate::chrome::solid([b[0], y, b[2], line], accent));
            }
        }
        items
    }

    /// The chip (spec 10.1), first in the strip's status area. A plain
    /// window shows its name there: the name of the session it becomes.
    /// That name is the first to give way when the strip is short; a
    /// session's chip is the last.
    pub(super) fn session_status(&self) -> Vec<StatusChrome> {
        let Some(s) = &self.session else {
            return vec![StatusChrome {
                text: self.window_name().to_owned(),
                tone: Tone::Normal,
                icon: None,
                right: false,
                priority: i16::MIN,
                clickable: false,
            }];
        };
        let (text, tone) = s.chip();
        vec![StatusChrome {
            text,
            tone,
            icon: None,
            right: false,
            priority: i16::MAX,
            clickable: false,
        }]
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
        if redraw {
            self.record_sync();
        }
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
    fn sync_plugin_session(&mut self) {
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
                if let Some(s) = self.session.as_mut() {
                    s.info.state = state.clone();
                    if let ConnectionState::Closed(why) = state
                        && s.end.is_none()
                    {
                        s.end = Some(SessionEnd::Closed(why));
                    }
                }
                true
            }
            SessionUpdate::Ended { code } => {
                if let Some(s) = self.session.as_mut() {
                    s.end = Some(SessionEnd::Ended(code));
                }
                self.banner = None;
                true
            }
            SessionUpdate::Detached { by_other } => {
                if let Some(s) = self.session.as_mut() {
                    s.end = Some(SessionEnd::Detached { by_other });
                }
                self.banner = None;
                true
            }
            SessionUpdate::Sessions(list) => {
                self.sessions_listed(host, None, Ok(list));
                true
            }
            // Plugin channels went to the plugin host before (in
            // `plugin_session_wake`); displayed events have no consumer in
            // the window yet.
            SessionUpdate::Event(_)
            | SessionUpdate::ChannelOpened(_)
            | SessionUpdate::ChannelData { .. }
            | SessionUpdate::ChannelClosed { .. } => false,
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
        let before = self.focused_pane();
        let before_tab = self.active_tab();
        // A window that has just become this session keeps its panes'
        // last frames under the session's ids (`promote`).
        #[cfg(target_os = "linux")]
        let rekeyed = self.handover_layout(&view.facts);
        let Some(s) = self.session.as_mut() else {
            return;
        };
        s.rev = view.rev;
        s.laid_out = true;
        s.info.name.clone_from(&view.name);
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
        self.sync_tray(now);
        let after = self.focused_pane();
        let after_tab = self.active_tab();
        // The same panes and tabs under the session's ids: nothing was
        // hidden and the focus did not move.
        #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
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
                let cells = match axis {
                    Some(Axis::Vertical) => u32::from(pos).saturating_sub(oy) / ch,
                    _ => u32::from(pos).saturating_sub(ox) / cw,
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
        let launch = |profile: Option<String>| Launch {
            profile,
            cwd: None,
            argv: None,
        };
        match id {
            "session_detach" => {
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
            ("move_tab_to_new_window", _) => {
                return Some(Err(ActionError::Unavailable(
                    "a session window's tabs cannot move to another window",
                )));
            }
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
                "restore_parked" | "restore_parked_split" | "restore_parked_tab" | "dismiss_parked",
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
                let selector = pi::TaskSelector::Pane(wp(parked));
                match id {
                    "dismiss_parked" => Intent::DismissParked { pane: wp(parked) },
                    "restore_parked_split" => Intent::RestoreParked {
                        selector,
                        how: RestoreHow::Split,
                    },
                    "restore_parked_tab" => Intent::RestoreParked {
                        selector,
                        how: RestoreHow::Tab,
                    },
                    _ => Intent::RestoreParked {
                        selector,
                        how: RestoreHow::Replace,
                    },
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
            super::CloseTarget::Window => {
                self.detach_session();
                host.close(None);
            }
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
struct FailedLink {
    info: SessionInfoView,
    told: std::sync::atomic::AtomicBool,
}

impl FailedLink {
    fn new(request: &crate::instance::WindowRequest, why: String) -> Self {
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
