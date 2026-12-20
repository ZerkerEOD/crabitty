//! Plugins' views as tabs of the window (`docs/specs/plugins.md` 28; the
//! model of one tab is `crate::views`, section 22).
//!
//! A view tab is the window's own: its tab and pane ids come from a range
//! the id counter never reaches ([`VIEW_IDS`]), and it is in neither the
//! layout model nor [`TerminalWindow::panes`]. So no plugin registry, no
//! session document, no kept text, no window record and no session daemon
//! ever sees it; it is never parked, split, moved, restored or written to.
//! The strip shows view tabs after the layout's tabs.
//!
//! Each tab has a display pane over a source that does nothing
//! ([`ViewSource`]): replies are discarded, the clipboard is denied, there
//! are no link schemes and no images. It is fed only the bytes of a
//! [`Rebuild`], which the model made from the plugin's answers through the
//! two-stage replay (`crate::views::replay`), and the host's own reset. Its
//! events are dropped. Selection, copy, links, the prompt actions and the
//! scrollback search bar work in it as in a pane.
//!
//! Above the pane the tab draws its query (in search) or its breadcrumb;
//! below it the status. Keys and the pointer go to the model
//! ([`ViewNav`]); its effects are carried out here: requests to the plugin
//! (with the process-unique ids of `plugin_view_request` mapped to the
//! model's), new content for the pane, closing. A timeline page is
//! prepared on a thread of its own, one at a time per tab.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_pty::WinSize;
use crabitty_render::{
    ChromeIcon, ChromeItem, ChromeText, Highlight, HighlightKind, Span, TextAlign,
    ViewKey as RenderKey,
};
use crabitty_session_proto::intent::Intent;
use crabitty_vt_core::config::{
    ClipboardAccess, ClipboardPolicy, EngineRole, ImageLimits, ReportPolicy,
};
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, NamedKey};
use crabitty_vt_core::{Limits, Terminal};

use super::{BannerKind, NoHost, PaneState, TerminalWindow, VIEW_RETENTION};
use crate::action::{ActionArg, ActionError, TabIndex};
use crate::chrome::TabChrome;
use crate::input::{MouseInput, MouseInputKind, ScrollInput};
use crate::layout::{Layout, PaneId, Rect, TabId};
use crate::plugin_ui::sanitize_line;
use crate::selection::Selection;
use crate::shown_time::ShownZone;
use crate::views::nav::{Prepared, Status, ViewEffect, ViewKey as NavKey, ViewNav};
use crate::views::page::Rebuild;
use crate::views::{ViewAnswer, ViewRequest, ViewStart};
use crate::{ClipboardKind, Host, MenuItem, Pane, PaneInput, PaneSource};

/// Most view tabs one window shows (our choice).
pub(super) const MAX_VIEW_TABS: usize = 8;

/// The ids of view tabs and their panes: above
/// [`crate::layout::RESERVE_IDS_MAX`], which the id counter never reaches.
const VIEW_IDS: u64 = (1 << 62) | (1 << 61);

/// Longest tab title, in characters (the manifest's title, cleaned).
const TITLE_CHARS: usize = 64;

/// The display pane's scrollback: above the page window's 20 000 rows and
/// the search's 2 000 hits of two rows, so nothing shown is evicted.
const SCROLLBACK_ROWS: u32 = 25_000;

/// The display pane's scrollback memory cap.
const SCROLLBACK_BYTES: u64 = 64 << 20;

/// The host's own bytes that empty the display pane before a `Replace`:
/// plain colours, cursor home, screen and scrollback erased, cursor hidden.
const RESET: &[u8] = b"\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[?25l";

/// A view a plugin opens while the person types into a pane does not take
/// the keyboard: for this long after a key reached a pane, a view's tab
/// opens (or starts again) without being shown. What the person types
/// next would otherwise land in the view's query, and the query goes to
/// the plugin.
pub(super) const TYPING_GUARD: Duration = Duration::from_millis(1500);

/// Shown when no thread could be started to prepare a page.
const NO_THREAD: &str = "This page could not be shown.";

/// Actions that run as usual while a view tab is shown: they act on the
/// window, not on a pane or a tab (spec 28.5). `search` opens the search
/// bar of the pane that has the keyboard, the view's.
const WINDOW_ACTIONS: &[&str] = &[
    "none",
    "search",
    "new_tab",
    "new_window",
    "close_window",
    "session_end_all",
    "open_help",
    "quit",
    "toggle_fullscreen",
    "open_palette",
    "open_settings",
    "open_config_file",
    "reload_config",
    "set_theme",
    "choose_theme",
    "opacity_up",
    "opacity_down",
    "import_theme",
    "install_terminfo",
    "show_about",
    "restore_windows",
    "pair_device",
    "pair_host",
    "manage_devices",
    "manage_services",
    "manage_sync",
    "rename_window",
    "session_detach",
    "session_promote",
    "session_end_idle",
    "session_kill",
    "session_follow",
    "increase_font_size",
    "decrease_font_size",
    "reset_font_size",
];

static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);

fn next_view_id() -> u64 {
    VIEW_IDS | NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The most rows [`TerminalWindow::view_facts`] gives.
const VIEW_FACTS_ROWS: usize = 2000;

/// The source of a display pane: no program. Input, resizes and replies
/// go nowhere.
struct ViewSource;

impl PaneSource for ViewSource {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }
}

/// A prepared page and the name of the thread that made it.
type PreparedSlot = Arc<Mutex<Option<(Prepared, Option<String>)>>>;

/// A timeline page being prepared on its own thread.
struct Job {
    /// The model's request id.
    request: u64,
    /// The result and the name of the thread that made it.
    slot: PreparedSlot,
}

/// One view tab.
pub(super) struct ViewTab {
    tab: TabId,
    pane: PaneId,
    plugin: String,
    view: String,
    title: String,
    nav: ViewNav,
    state: PaneState,
    input: PaneInput,
    /// Process-unique request ids (`plugin_view_request`) to the model's.
    asks: HashMap<u64, u64>,
    /// A debounced search: the model's id, the request, when it is due.
    debounced: Option<(u64, ViewRequest, Instant)>,
    /// The page being prepared.
    job: Option<Job>,
    /// A page answer waiting for the job to end (only the newest).
    waiting: Option<(u64, ViewAnswer)>,
    /// The content rows last told to the model (`ViewNav::scrolled`).
    reported: Option<(usize, usize)>,
}

/// The view tabs of one window.
#[derive(Default)]
pub(super) struct ViewTabs {
    tabs: Vec<ViewTab>,
    /// The view tab shown, if one is.
    active: Option<usize>,
    /// The layout's tab selected when a view tab was shown: when the model
    /// selects another one by itself, the view tab is left.
    under: Option<TabId>,
    /// Answers not yet handled: plugin, view, process id, answer.
    inbox: VecDeque<(String, String, u64, ViewAnswer)>,
    /// Requests being sent or answers handled: an answer given at once
    /// waits in [`inbox`](Self::inbox) (no re-entry into a model).
    busy: u32,
    /// When a key last reached a pane of the layout ([`TYPING_GUARD`]).
    typed_at: Option<Instant>,
    /// Times shown in this zone (tests: a fixed one).
    zone: Option<ShownZone>,
    /// Names of the threads that prepared pages (tests).
    #[cfg(test)]
    pub(super) prepared_on: Vec<Option<String>>,
}

impl ViewTabs {
    /// A key reached a pane of the layout.
    pub(super) fn note_typing(&mut self) {
        self.typed_at = Some(Instant::now());
    }

    /// The person ran a plugin's action (a chord, the palette, a menu, a
    /// click on a status item): a view opened for it shows at once.
    pub(super) fn person_asked(&mut self) {
        self.typed_at = None;
    }

    /// Whether the person was typing into a pane a moment ago.
    fn typing(&self, now: Instant) -> bool {
        self.typed_at
            .is_some_and(|t| now.saturating_duration_since(t) < TYPING_GUARD)
    }

    /// How many view tabs there are.
    pub(super) fn len(&self) -> usize {
        self.tabs.len()
    }

    /// The view tab shown (its index among the view tabs).
    pub(super) fn active(&self) -> Option<usize> {
        self.active
    }

    /// The model selected a tab: no view tab is shown.
    pub(super) fn hide(&mut self) {
        self.active = None;
        self.under = None;
    }

    /// The pane of the view tab shown.
    pub(super) fn shown_pane(&self) -> Option<PaneId> {
        self.tabs.get(self.active?).map(|t| t.pane)
    }

    /// The title of the view tab shown.
    pub(super) fn active_title(&self) -> Option<String> {
        self.tabs.get(self.active?).map(|t| t.title.clone())
    }

    /// A view tab's pane state.
    pub(super) fn state(&self, id: PaneId) -> Option<&PaneState> {
        self.tabs.iter().find(|t| t.pane == id).map(|t| &t.state)
    }

    /// [`state`](Self::state), mutable.
    pub(super) fn state_mut(&mut self, id: PaneId) -> Option<&mut PaneState> {
        self.tabs
            .iter_mut()
            .find(|t| t.pane == id)
            .map(|t| &mut t.state)
    }

    /// Every view tab's pane state.
    pub(super) fn states(&self) -> impl Iterator<Item = &PaneState> {
        self.tabs.iter().map(|t| &t.state)
    }

    /// Every view tab's pane, mutable.
    pub(super) fn states_mut(&mut self) -> impl Iterator<Item = (&PaneId, &mut PaneState)> {
        self.tabs.iter_mut().map(|t| (&t.pane, &mut t.state))
    }

    /// The renderer views of view panes drawn lately (kept).
    pub(super) fn drawn_keys(&self, now: Instant) -> Vec<RenderKey> {
        self.tabs
            .iter()
            .filter(|t| {
                t.state
                    .last_drawn
                    .is_some_and(|d| now.saturating_duration_since(d) < VIEW_RETENTION)
            })
            .map(|t| RenderKey(t.pane.0))
            .collect()
    }

    fn index_of_tab(&self, tab: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.tab == tab)
    }

    fn index_of_view(&self, plugin: &str, view: &str) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.plugin == plugin && t.view == view)
    }

    fn zone(&self) -> ShownZone {
        self.zone.clone().unwrap_or_else(ShownZone::machine)
    }
}

/// The content rows `top..=bottom` a pane shows, and the grid id of
/// content row 0 (the reset leaves the first content row as the oldest).
fn shown_rows(st: &PaneState) -> (usize, usize, u64) {
    let t = st.pane.lock();
    let oldest = t.grid().oldest_row_id().0;
    let top = usize::try_from(st.viewport_top(&t).0.saturating_sub(oldest)).unwrap_or(usize::MAX);
    let rows = usize::from(t.size().rows.max(1));
    (top, top.saturating_add(rows - 1), oldest)
}

/// Puts content row `row` at the top of the pane (`None`: the end).
fn scroll_to_row(st: &mut PaneState, row: Option<u64>) {
    let top = {
        let t = st.pane.lock();
        let g = t.grid();
        let bottom = g.active_row_id(0).0;
        row.map(|r| g.oldest_row_id().0.saturating_add(r))
            .filter(|r| *r < bottom)
    };
    st.scroll_top = top.map(RowId);
}

/// Selects the hit or block on content row `row` by the model's own keys
/// (Home, then Down), so the model stays the one that knows the selection.
fn select_row(nav: &mut ViewNav, row: usize) -> Vec<ViewEffect> {
    let mut fx = Vec::new();
    if let Some(page) = nav.page() {
        let Some(index) = page.rows().iter().position(|r| r.contains(&row)) else {
            return fx;
        };
        fx.extend(nav.key(NavKey::Home));
        for _ in 0..index {
            fx.extend(nav.key(NavKey::Down));
        }
    } else if let Some(n) = nav.hits_shown().map(<[_]>::len) {
        if nav.selected_rows().is_some_and(|r| r.contains(&row)) {
            return fx;
        }
        fx.extend(nav.key(NavKey::Home));
        for _ in 0..n {
            let before = nav.selected_rows();
            match &before {
                Some(r) if r.end > row => break,
                None => break,
                _ => {}
            }
            fx.extend(nav.key(NavKey::Down));
            if nav.selected_rows() == before {
                break;
            }
        }
    }
    fx
}

/// The engine configuration of a display pane: the window's colours, and
/// nothing connected (replies discarded, clipboard denied, every report
/// off, no link schemes, images and string payloads at their smallest).
fn display_config(
    config: &crabitty_config::Config,
    size: crabitty_vt_core::Size,
) -> crabitty_vt_core::Config {
    let mut c = crate::apply::engine_config(config, size);
    c.limits = Limits {
        scrollback_rows: SCROLLBACK_ROWS,
        scrollback_max_bytes: SCROLLBACK_BYTES,
        osc_max_bytes: 256,
        dcs_max_bytes: 64,
        apc_max_bytes: 64,
        title_max_bytes: 16,
        title_stack_depth: 0,
        hyperlink_uri_max_bytes: 16,
        hyperlinks_max: 16,
        replies_max_bytes: 256,
        events_max: 16,
        clipboard_requests_max: 0,
        cwd_max_bytes: 16,
        notification_max_bytes: 16,
        images: ImageLimits {
            max_payload_bytes: 1 << 10,
            max_dimension: 1,
            max_pixels: 1,
            max_memory_bytes: 1 << 20,
            max_images: 1,
            max_placements: 1,
        },
        ..Limits::default()
    };
    c.role = EngineRole::Mirror;
    c.clipboard = ClipboardPolicy {
        write: ClipboardAccess::Deny,
        read: ClipboardAccess::Deny,
    };
    c.reports = ReportPolicy {
        rectangle_checksum: false,
        title_report: false,
        color_query: false,
        size_report: false,
    };
    c.hyperlink_schemes = Vec::new();
    c
}

fn text_item(text: String, rect: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text,
        rect,
        color,
        align: TextAlign::Start,
        bold: false,
    })
}

impl TerminalWindow {
    // ------------------------------------------------------------ state

    /// The pane that has the keyboard: the view tab's when one is shown,
    /// else the focused pane.
    pub(super) fn key_pane(&self) -> PaneId {
        self.views
            .shown_pane()
            .unwrap_or_else(|| self.focused_pane())
    }

    /// The selected position of the strip: the layout's tabs, then the
    /// view tabs.
    pub(super) fn strip_active(&self) -> usize {
        self.views
            .active
            .map_or(self.model.active(), |i| self.model.len() + i)
    }

    /// The strip's view tabs.
    pub(super) fn view_chrome_tabs(&self) -> Vec<TabChrome> {
        self.views
            .tabs
            .iter()
            .map(|t| TabChrome {
                id: t.tab,
                title: t.title.clone(),
                bell: false,
                activity: false,
                progress: None,
                panes: 1,
                zoomed: false,
                view: true,
            })
            .collect()
    }

    /// The view tab's query line, pane and status line, in the content
    /// area.
    fn view_rects(&self) -> (Rect, Rect, Rect) {
        let b = self.content_bounds();
        let ch = u32::from(self.renderer.geometry().cell_height).max(1);
        let line = (ch + 2 * (ch / 4)).min(b[3] / 3);
        let top = [b[0], b[1], b[2], line];
        let bottom = [b[0], (b[1] + b[3]).saturating_sub(line), b[2], line];
        let pane = [b[0], b[1] + line, b[2], b[3].saturating_sub(2 * line)];
        (top, pane, bottom)
    }

    /// The layout while a view tab is shown: its pane alone.
    pub(super) fn view_layout(&self) -> Option<Layout> {
        let pane = self.views.shown_pane()?;
        let (_, rect, _) = self.view_rects();
        Some(Layout {
            panes: vec![(pane, rect)],
            ..Layout::default()
        })
    }

    // --------------------------------------------------- open and close

    /// `OpenView`: a new tab, or the view's tab again with the new start.
    pub(super) fn open_view_tab(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        view: &str,
        title: &str,
        start: ViewStart,
    ) -> bool {
        // Not shown over a pane the person is typing into.
        let typing = self.views.active.is_none() && self.views.typing(Instant::now());
        if let Some(i) = self.views.index_of_view(plugin, view) {
            self.restart_view(host, i, start);
            if typing {
                self.chrome_update(host);
            } else {
                self.show_view_tab(host, i);
            }
            return true;
        }
        let name = self.plugin_name(plugin);
        if self.views.len() >= MAX_VIEW_TABS {
            self.show_banner(
                format!("{name}: too many views are open in this window"),
                BannerKind::Warning,
            );
            // Not shown, so not open (as the banner of a shell without
            // view tabs).
            self.plugin_view_request(host, plugin, view, ViewRequest::Closed);
            return true;
        }
        let mut title = sanitize_line(title, TITLE_CHARS);
        if title.trim().is_empty() {
            title = name;
        }
        let id = next_view_id();
        let (_, rect, _) = self.view_rects();
        let g = self.geometry_in(rect);
        let terminal = Terminal::new(display_config(&self.config, g.grid));
        let waker = self.pane().waker().clone();
        let (pane, mut input) = Pane::from_source(terminal, Arc::new(ViewSource), waker);
        input.feed(RESET);
        let (nav, fx) = ViewNav::new(start, self.views.zone(), g.grid.cols);
        let mut state = PaneState::new(pane);
        state.cell_pixels = (g.cell_width, g.cell_height);
        self.views.tabs.push(ViewTab {
            tab: TabId(id),
            pane: PaneId(id),
            plugin: plugin.to_owned(),
            view: view.to_owned(),
            title,
            nav,
            state,
            input,
            asks: HashMap::new(),
            debounced: None,
            job: None,
            waiting: None,
            reported: None,
        });
        let i = self.views.len() - 1;
        if typing {
            self.chrome_update(host);
        } else {
            self.show_view_tab(host, i);
        }
        self.view_apply(host, TabId(id), fx);
        true
    }

    /// Starts tab `i` again at `start`: its requests are forgotten and its
    /// pane is cleared.
    fn restart_view(&mut self, host: &mut dyn Host, i: usize, start: ViewStart) {
        let zone = self.views.zone();
        let t = &mut self.views.tabs[i];
        let cols = t.state.pane.lock().size().cols;
        let (nav, fx) = ViewNav::new(start, zone, cols);
        t.nav = nav;
        t.asks.clear();
        t.debounced = None;
        t.job = None;
        t.waiting = None;
        let tab = t.tab;
        self.view_feed(
            i,
            Rebuild::Replace {
                bytes: Vec::new(),
                top_row: Some(0),
            },
        );
        self.view_apply(host, tab, fx);
    }

    /// Shows view tab `i`.
    fn show_view_tab(&mut self, host: &mut dyn Host, i: usize) {
        if i >= self.views.len() {
            return;
        }
        if self.views.active.is_none() {
            self.views.under = Some(self.model.active_tab().id());
            if self.focused {
                self.send_focus(self.focused_pane(), false);
            }
        }
        self.views.active = Some(i);
        self.views.tabs[i].reported = None;
        self.mouse.selecting = None;
        self.ime_area = None;
        self.chrome_update(host);
    }

    /// Leaves the view tab shown, if one is: the layout's tab shows.
    /// Returns whether one was shown.
    pub(super) fn leave_view_tab(&mut self, host: &mut dyn Host) -> bool {
        if self.views.active.is_none() {
            return false;
        }
        self.views.hide();
        self.mouse.selecting = None;
        self.ime_area = None;
        if self.focused {
            self.send_focus(self.focused_pane(), true);
        }
        self.chrome_update(host);
        true
    }

    /// A strip click (or `select_tab_id`) on a view tab. Returns whether
    /// `tab` is one.
    pub(super) fn select_view_tab(&mut self, host: &mut dyn Host, tab: TabId) -> bool {
        let Some(i) = self.views.index_of_tab(tab) else {
            return false;
        };
        self.show_view_tab(host, i);
        true
    }

    /// Closes view tab `tab` (the person closed it). Returns whether
    /// `tab` is one.
    pub(super) fn close_view_tab(&mut self, host: &mut dyn Host, tab: TabId) -> bool {
        let Some(i) = self.views.index_of_tab(tab) else {
            return false;
        };
        self.close_view(host, i, true);
        true
    }

    /// Closes view tab `i`; `tell`: the plugin hears it closed. The next
    /// view tab takes its place, else the one before it, else the layout's
    /// tab.
    fn close_view(&mut self, host: &mut dyn Host, i: usize, tell: bool) {
        if i >= self.views.len() {
            return;
        }
        let was_shown = self.views.active == Some(i);
        let t = self.views.tabs.remove(i);
        self.views.active = match self.views.active {
            Some(a) if a > i => Some(a - 1),
            Some(a) if a == i => None,
            a => a,
        };
        if self.mouse.selecting == Some(t.pane) {
            self.mouse.selecting = None;
        }
        if self.link.pane == Some(t.pane) {
            self.link = super::LinkState::default();
        }
        // A preparation still running ends on its own; its result is
        // dropped with the slot.
        t.state.pane.terminate();
        if tell {
            self.plugin_view_request(host, &t.plugin, &t.view, ViewRequest::Closed);
        }
        drop(t);
        if was_shown {
            let n = self.views.len();
            if n > 0 {
                self.views.active = Some(i.min(n - 1));
                self.views.tabs[i.min(n - 1)].reported = None;
            } else {
                self.views.hide();
                if self.focused {
                    self.send_focus(self.focused_pane(), true);
                }
            }
            self.ime_area = None;
        }
        self.chrome_update(host);
    }

    /// `CloseView`: the plugin closed its view, or stopped. Its tab closes
    /// without telling it.
    pub(super) fn close_view_tabs_of(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        view: &str,
    ) -> bool {
        let mut any = false;
        while let Some(i) = self.views.index_of_view(plugin, view) {
            self.close_view(host, i, false);
            any = true;
        }
        any
    }

    /// The window closes: every view tab ends and its plugin hears it.
    pub(super) fn views_shutdown(&mut self) {
        self.views.hide();
        let mut host = NoHost;
        for t in std::mem::take(&mut self.views.tabs) {
            t.state.pane.terminate();
            self.plugin_view_request(&mut host, &t.plugin, &t.view, ViewRequest::Closed);
        }
    }

    // ------------------------------------------------- the plugin's side

    /// `InvalidateView`: the tabs of that view ask their screen again.
    pub(super) fn invalidate_view_tabs(
        &mut self,
        host: &mut dyn Host,
        plugin: &str,
        view: &str,
        source: Option<&str>,
    ) -> bool {
        let Some(i) = self.views.index_of_view(plugin, view) else {
            return false;
        };
        let fx = self.views.tabs[i].nav.invalidate(source);
        let tab = self.views.tabs[i].tab;
        self.view_apply(host, tab, fx);
        true
    }

    /// `ViewAnswer`: to the tab that asked (handled once no request is
    /// being sent).
    pub(super) fn view_answered(
        &mut self,
        host: &mut dyn Host,
        plugin: String,
        view: String,
        id: u64,
        answer: ViewAnswer,
    ) -> bool {
        self.views.inbox.push_back((plugin, view, id, answer));
        self.view_drain(host);
        true
    }

    /// Handles the answers waiting, unless a request is being sent (its
    /// caller drains them afterwards).
    fn view_drain(&mut self, host: &mut dyn Host) {
        if self.views.busy > 0 {
            return;
        }
        self.views.busy += 1;
        while let Some((plugin, view, id, answer)) = self.views.inbox.pop_front() {
            let Some(i) = self
                .views
                .tabs
                .iter()
                .position(|t| t.asks.contains_key(&id) && t.plugin == plugin && t.view == view)
            else {
                continue;
            };
            let t = &mut self.views.tabs[i];
            let Some(request) = t.asks.remove(&id) else {
                continue;
            };
            let tab = t.tab;
            let fx = if matches!(answer, ViewAnswer::Page(_)) {
                if t.job.is_some() {
                    t.waiting = Some((request, answer));
                    continue;
                }
                let waker = self.pane().waker().clone();
                self.start_page_job(i, request, answer, waker)
            } else {
                // Clamped and cleaned by the model before anything shows.
                t.nav.answer(request, answer)
            };
            self.view_apply(host, tab, fx);
        }
        self.views.busy -= 1;
    }

    /// Prepares a timeline page off the UI thread (clamp, replay, measure;
    /// `Preparer::prepare`); the window's waker brings the result back.
    fn start_page_job(
        &mut self,
        i: usize,
        request: u64,
        answer: ViewAnswer,
        waker: Arc<dyn crate::Waker>,
    ) -> Vec<ViewEffect> {
        let t = &mut self.views.tabs[i];
        let Some(preparer) = t.nav.preparer(request) else {
            return Vec::new();
        };
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let spawned = std::thread::Builder::new()
            .name("view-page".into())
            .spawn(move || {
                let prepared = preparer.prepare(answer);
                let name = std::thread::current().name().map(str::to_owned);
                *lock(&out) = Some((prepared, name));
                waker.wake();
            });
        match spawned {
            Ok(_) => {
                t.job = Some(Job { request, slot });
                Vec::new()
            }
            Err(_) => t
                .nav
                .answer_prepared(request, Prepared::Page(Err(NO_THREAD.into()))),
        }
    }

    /// Sends the model's request `request` of tab `tab` to its plugin.
    fn view_send(&mut self, host: &mut dyn Host, tab: TabId, request: u64, what: ViewRequest) {
        let Some(i) = self.views.index_of_tab(tab) else {
            return;
        };
        let (plugin, view) = (
            self.views.tabs[i].plugin.clone(),
            self.views.tabs[i].view.clone(),
        );
        self.views.busy += 1;
        let id = self.plugin_view_request(host, &plugin, &view, what);
        self.views.busy -= 1;
        if let Some(i) = self.views.index_of_tab(tab) {
            let t = &mut self.views.tabs[i];
            let nav = &t.nav;
            t.asks.retain(|_, r| nav.is_current(*r));
            t.asks.insert(id, request);
        }
        self.view_drain(host);
    }

    /// Carries out the model's effects for tab `tab`.
    fn view_apply(&mut self, host: &mut dyn Host, tab: TabId, fx: Vec<ViewEffect>) {
        for e in fx {
            let Some(i) = self.views.index_of_tab(tab) else {
                return;
            };
            match e {
                ViewEffect::Ask {
                    id,
                    request,
                    debounce: Some(d),
                } => {
                    let due = Instant::now() + d;
                    self.views.tabs[i].debounced = Some((id, request, due));
                    host.schedule_wake(due);
                }
                ViewEffect::Ask {
                    id,
                    request,
                    debounce: None,
                } => self.view_send(host, tab, id, request),
                ViewEffect::Show(r) => {
                    self.view_feed(i, r);
                    host.request_redraw();
                }
                ViewEffect::Redraw => host.request_redraw(),
                ViewEffect::Close => {
                    self.close_view(host, i, true);
                    return;
                }
            }
        }
    }

    /// Feeds tab `i`'s display pane: the only bytes it ever gets are a
    /// [`Rebuild`]'s (replayed by the model) and the host's own reset.
    fn view_feed(&mut self, i: usize, r: Rebuild) {
        let t = &mut self.views.tabs[i];
        match r {
            Rebuild::Nothing => return,
            Rebuild::Append(bytes) => {
                // The view stays where it is while rows come in below.
                if t.state.scroll_top.is_none() {
                    let top = t.state.pane.lock().grid().active_row_id(0);
                    t.state.scroll_top = Some(top);
                }
                t.input.feed(&bytes);
                let bottom = t.state.pane.lock().grid().active_row_id(0);
                if t.state.scroll_top.is_some_and(|s| s >= bottom) {
                    t.state.scroll_top = None;
                }
            }
            Rebuild::Replace { bytes, top_row } => {
                t.input.feed(RESET);
                t.input.feed(&bytes);
                t.state.selection = None;
                scroll_to_row(&mut t.state, top_row.map(|r| r as u64));
            }
        }
        if let Some(b) = &t.state.search {
            b.refresh();
        }
        t.reported = None;
        while t.state.pane.try_event().is_some() {}
    }

    /// View tab work of a wake: prepared pages, debounced searches, the
    /// panes' events (dropped), a tab the model selected by itself, the
    /// rows shown. Returns whether a redraw is needed.
    pub(super) fn views_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        if self.views.tabs.is_empty() {
            return false;
        }
        let mut redraw = false;
        for t in &self.views.tabs {
            t.state.pane.wake_handled();
            while t.state.pane.try_event().is_some() {}
        }
        // Pages prepared.
        let done: Vec<(TabId, u64, Prepared, Option<String>)> = self
            .views
            .tabs
            .iter_mut()
            .filter_map(|t| {
                let r = lock(&t.job.as_ref()?.slot).take()?;
                let job = t.job.take()?;
                Some((t.tab, job.request, r.0, r.1))
            })
            .collect();
        for (tab, request, prepared, name) in done {
            #[cfg(test)]
            self.views.prepared_on.push(name);
            #[cfg(not(test))]
            let _ = name;
            let Some(i) = self.views.index_of_tab(tab) else {
                continue;
            };
            // Dropped by the model when its request is no longer current.
            let fx = self.views.tabs[i].nav.answer_prepared(request, prepared);
            self.view_apply(host, tab, fx);
            redraw = true;
        }
        // A page that waited for the last one.
        let waker = self.pane().waker().clone();
        for i in 0..self.views.len() {
            let t = &mut self.views.tabs[i];
            if t.job.is_some() {
                continue;
            }
            let Some((request, answer)) = t.waiting.take() else {
                continue;
            };
            let tab = t.tab;
            let fx = self.start_page_job(i, request, answer, waker.clone());
            self.view_apply(host, tab, fx);
        }
        // Debounced searches that are due (only the last one is kept, and
        // only while the model still waits for it).
        let mut i = 0;
        while i < self.views.len() {
            let t = &mut self.views.tabs[i];
            i += 1;
            match t.debounced.as_ref().map(|d| d.2) {
                Some(due) if now >= due => {
                    let Some((request, what, _)) = t.debounced.take() else {
                        continue;
                    };
                    if t.nav.is_current(request) {
                        let tab = t.tab;
                        self.view_send(host, tab, request, what);
                    }
                }
                Some(due) => host.schedule_wake(due),
                None => {}
            }
        }
        // The model selected another tab by itself (a new tab, a pane a
        // plugin opened, a session's layout): the layout shows.
        if self.views.active.is_some() && self.views.under != Some(self.model.active_tab().id()) {
            self.leave_view_tab(host);
            redraw = true;
        }
        redraw |= self.view_report_scroll(host);
        if let Some(i) = self.views.active {
            redraw |= self.views.tabs[i].state.pane.is_dirty();
        }
        redraw
    }

    /// Tells the model which content rows the shown view's pane shows,
    /// when they changed; it may ask for older or newer blocks.
    fn view_report_scroll(&mut self, host: &mut dyn Host) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        let t = &mut self.views.tabs[i];
        let (top, bottom, _) = shown_rows(&t.state);
        if t.reported == Some((top, bottom)) {
            return false;
        }
        t.reported = Some((top, bottom));
        let fx = t.nav.scrolled(top, bottom);
        let tab = t.tab;
        let any = !fx.is_empty();
        self.view_apply(host, tab, fx);
        any
    }

    /// Scrolls the shown view's pane the least that shows the selected
    /// rows.
    fn view_reveal(&mut self, i: usize) {
        let Some(t) = self.views.tabs.get_mut(i) else {
            return;
        };
        let Some(r) = t.nav.selected_rows() else {
            return;
        };
        let (top, bottom, _) = shown_rows(&t.state);
        let rows = bottom - top + 1;
        let want = if r.start < top {
            r.start
        } else if r.end > bottom + 1 {
            r.end.saturating_sub(rows).min(r.start)
        } else {
            return;
        };
        scroll_to_row(&mut t.state, Some(want as u64));
    }

    /// The shown view's pane is sized like a pane; a new width rebuilds
    /// its content (the model's `set_width`), a new height keeps the rows
    /// shown.
    pub(super) fn views_sync(&mut self) {
        let Some(i) = self.views.active else {
            return;
        };
        let Some(l) = self.view_layout() else {
            return;
        };
        let (id, rect) = l.panes[0];
        let g = self.geometry_in(rect);
        let (size, top) = {
            let st = &self.views.tabs[i].state;
            let size = st.pane.lock().size();
            let top = st.scroll_top.map(|_| shown_rows(st).0 as u64);
            (size, top)
        };
        self.sync_pane(id, g, false);
        let t = &mut self.views.tabs[i];
        let now = t.state.pane.lock().size();
        if now == size {
            return;
        }
        if now.cols == size.cols {
            scroll_to_row(&mut t.state, top);
            if let Some(b) = &t.state.search {
                b.refresh();
            }
            t.reported = None;
            return;
        }
        let fx = t.nav.set_width(now.cols);
        for e in fx {
            if let ViewEffect::Show(r) = e {
                self.view_feed(i, r);
            }
        }
    }

    /// The selected hit or block, drawn as the search bar's current match
    /// over whole rows.
    pub(super) fn view_highlights(
        &self,
        id: PaneId,
        t: &crabitty_vt_core::Terminal,
        sb: u32,
        out: &mut Vec<Highlight>,
    ) {
        let Some(tab) = self.views.tabs.iter().find(|v| v.pane == id) else {
            return;
        };
        let Some(r) = tab.nav.selected_rows() else {
            return;
        };
        let g = t.grid();
        let oldest = g.oldest_row_id().0;
        let top = g.active_row_id(0).0.saturating_sub(u64::from(sb));
        let size = t.size();
        for row in r {
            let abs = oldest.saturating_add(row as u64);
            if abs < top || abs >= top + u64::from(size.rows) {
                continue;
            }
            out.push(Highlight {
                span: Span {
                    row: u16::try_from(abs - top).unwrap_or(u16::MAX),
                    start: 0,
                    end: size.cols,
                },
                kind: HighlightKind::SearchCurrent,
            });
        }
        out.sort_by_key(|h| (h.span.row, h.span.start));
    }

    /// The tab's own lines: the query (with its caret and the IME
    /// pre-edit) or the breadcrumb above the pane, the status below it.
    pub(super) fn view_line_items(&self) -> Vec<ChromeItem> {
        let Some(i) = self.views.active else {
            return Vec::new();
        };
        let t = &self.views.tabs[i];
        let (top, _, bottom) = self.view_rects();
        let m = self.overlay_metrics();
        let style = self.overlay_style();
        let cw = m.cell_width.max(1.0);
        let f = |r: Rect| r.map(|v| v as f32);
        let mut out = vec![
            crate::chrome::solid(top, style.background),
            crate::chrome::solid(bottom, style.background),
        ];
        let [x, y, w, h] = f(top);
        match t.nav.query() {
            Some(q) => {
                out.push(ChromeItem::Icon {
                    icon: ChromeIcon::Search,
                    rect: crate::chrome::icon_box([x, y, 2.0 * cw, h], m.scale),
                    color: style.dim,
                });
                let preedit = self
                    .preedit
                    .as_ref()
                    .filter(|_| self.palette.is_none() && t.state.search.is_none())
                    .map(|p| p.text.as_str());
                crate::palette::field(
                    &mut out,
                    [x + 2.0 * cw, y, (w - 3.0 * cw).max(cw), h],
                    q,
                    preedit,
                    style.foreground,
                    &style,
                    &m,
                );
            }
            None => out.push(text_item(
                t.nav.breadcrumb(),
                [x + cw, y, (w - 2.0 * cw).max(cw), h],
                style.foreground,
            )),
        }
        let status = t.nav.status();
        let color = if matches!(status, Status::Error(_)) {
            style.error
        } else {
            style.dim
        };
        let [x, y, w, h] = f(bottom);
        out.push(text_item(
            status.text(),
            [x + cw, y, (w - 2.0 * cw).max(cw), h],
            color,
        ));
        out
    }

    // ------------------------------------------------------------ input

    /// A key while a view tab is shown (and its search bar does not have
    /// the keyboard): the tab's own keys, then the key bindings (filtered
    /// by [`view_perform`](Self::view_perform)), then typed text. Returns
    /// whether a view tab is shown (the key is then used up).
    pub(super) fn view_key(&mut self, host: &mut dyn Host, ev: &KeyEvent) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        if ev.kind == KeyEventKind::Release {
            self.consumed_keys.remove(&ev.key);
            return true;
        }
        let m = ev.mods;
        let command = m.contains(Modifiers::CTRL) || m.contains(Modifiers::SUPER);
        let alt = m.contains(Modifiers::ALT);
        let shift = m.contains(Modifiers::SHIFT);
        let plain = !alt && !shift;
        let k = match ev.key {
            _ if command => None,
            Key::Named(NamedKey::Up) if !alt => Some(NavKey::Up),
            Key::Named(NamedKey::Down) if !alt => Some(NavKey::Down),
            Key::Named(NamedKey::PageUp) if plain => Some(NavKey::PageUp),
            Key::Named(NamedKey::PageDown) if plain => Some(NavKey::PageDown),
            Key::Named(NamedKey::Home) if plain => Some(NavKey::Home),
            Key::Named(NamedKey::End) if plain => Some(NavKey::End),
            Key::Named(NamedKey::Enter | NamedKey::Keypad(KeypadKey::Enter)) => {
                Some(if alt { NavKey::AltEnter } else { NavKey::Enter })
            }
            Key::Named(NamedKey::Escape) if plain => Some(NavKey::Back),
            Key::Named(NamedKey::Left) if alt && !shift => Some(NavKey::Back),
            Key::Named(NamedKey::Backspace) if !alt => Some(NavKey::Backspace),
            _ => None,
        };
        self.consumed_keys.insert(ev.key);
        if let Some(k) = k {
            self.view_keys(host, i, &[k]);
            return true;
        }
        if let Some(action) = self.keymap.lookup(ev) {
            if let Err(ActionError::BadArgument(e)) = self.perform(host, &action) {
                self.show_banner(format!("{}: {e}", action.as_str()), BannerKind::Warning);
                host.request_redraw();
            }
            return true;
        }
        if !command && !alt && self.preedit.is_none() && !ev.text.is_empty() {
            let keys = Self::typed(&ev.text);
            self.view_keys(host, i, &keys);
        }
        true
    }

    /// Typed text as the model's keys (digits are a details action, or
    /// text in search).
    fn typed(text: &str) -> Vec<NavKey> {
        text.chars()
            .map(|c| match c.to_digit(10) {
                Some(d) => NavKey::Digit(d as u8),
                None => NavKey::Char(c),
            })
            .collect()
    }

    /// Keys to view tab `i`'s model; the selection is then kept in view.
    fn view_keys(&mut self, host: &mut dyn Host, i: usize, keys: &[NavKey]) {
        let tab = self.views.tabs[i].tab;
        for k in keys {
            let Some(i) = self.views.index_of_tab(tab) else {
                return;
            };
            let fx = self.views.tabs[i].nav.key(*k);
            self.view_apply(host, tab, fx);
        }
        if let Some(i) = self.views.index_of_tab(tab) {
            self.view_reveal(i);
        }
        self.view_report_scroll(host);
        host.request_redraw();
    }

    /// Committed IME text while a view tab has the keyboard: typed into
    /// its query. Returns whether one has.
    pub(super) fn view_text(&mut self, host: &mut dyn Host, text: &str) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        if !text.is_empty() {
            let keys = Self::typed(text);
            self.view_keys(host, i, &keys);
        }
        true
    }

    /// The IME area of a view tab: the end of its query line. Returns
    /// whether a view tab is shown.
    pub(super) fn view_ime_area(&mut self, host: &mut dyn Host, force: bool) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        let (top, _, _) = self.view_rects();
        let m = self.overlay_metrics();
        let cw = u32::from(self.renderer.geometry().cell_width).max(1);
        let q = self.views.tabs[i].nav.query().unwrap_or_default();
        let x = top[0] + 2 * cw + m.text_width(q) as u32;
        let rect = [
            x.min(top[0] + top[2].saturating_sub(cw)),
            top[1],
            cw,
            top[3],
        ];
        if force || self.ime_area != Some(rect) {
            self.ime_area = Some(rect);
            host.set_ime_cursor_area(rect);
        }
        true
    }

    /// The content row under surface `y` in view pane `pane`.
    fn view_row_at(&self, pane: PaneId, x: f64, y: f64) -> Option<usize> {
        let g = self.pane_geometry(pane)?;
        let hit = g.cell_at(x, y);
        let (top, _, _) = shown_rows(self.views.state(pane)?);
        Some(top + usize::from(hit.row))
    }

    /// Pointer input while a view tab is shown. A click selects the hit
    /// or block under it (and starts a text selection as in a pane); a
    /// double click is Enter on it; right click shows the tab's menu; a
    /// middle click does nothing (no paste). Returns whether a view tab is
    /// shown.
    pub(super) fn view_mouse(&mut self, host: &mut dyn Host, m: &MouseInput) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        let pane = self.views.tabs[i].pane;
        if self.mouse.selecting.is_some_and(|p| p != pane) {
            self.mouse.selecting = None;
        }
        if self.mouse.selecting == Some(pane) {
            self.pane_mouse(host, pane, *m);
            self.view_report_scroll(host);
            return true;
        }
        if let MouseInputKind::Release(b) = m.kind
            && self.mouse.swallow == Some(b)
        {
            self.mouse.swallow = None;
            return true;
        }
        let (_, r, _) = self.view_rects();
        let inside = m.x >= f64::from(r[0])
            && m.y >= f64::from(r[1])
            && m.x < f64::from(r[0] + r[2])
            && m.y < f64::from(r[1] + r[3]);
        if !inside {
            if m.kind == MouseInputKind::Motion && self.clear_link() {
                host.request_redraw();
            }
            return true;
        }
        use crabitty_vt_core::input::MouseButton as B;
        match m.kind {
            MouseInputKind::Press(B::Left) if !self.link_armed(pane) => {
                if let Some(row) = self.view_row_at(pane, m.x, m.y) {
                    let tab = self.views.tabs[i].tab;
                    let mut fx = select_row(&mut self.views.tabs[i].nav, row);
                    if m.clicks >= 2 {
                        fx.extend(self.views.tabs[i].nav.key(NavKey::Enter));
                    }
                    self.view_apply(host, tab, fx);
                    host.request_redraw();
                }
                if m.clicks >= 2 {
                    self.mouse.swallow = Some(B::Left);
                } else {
                    self.pane_mouse(host, pane, *m);
                }
            }
            MouseInputKind::Press(B::Middle) => {}
            MouseInputKind::Press(B::Right) => {
                let items = self.view_menu(pane);
                host.show_menu(&items, m.x, m.y);
            }
            _ => self.pane_mouse(host, pane, *m),
        }
        self.view_report_scroll(host);
        true
    }

    /// The view pane's context menu.
    fn view_menu(&self, pane: PaneId) -> Vec<MenuItem> {
        let item = |label: &str, action: &str, enabled: bool| {
            let action = ActionRef::parse(action).unwrap_or_else(|_| ActionRef::none());
            MenuItem::Action {
                label: label.into(),
                chord: self.keymap.chord_for(&action).map(|c| c.to_string()),
                action,
                enabled,
            }
        };
        vec![
            item("Copy", "copy", self.selection_text_of(pane).is_some()),
            item("Select All", "select_all", true),
            item("Find", "search", true),
            MenuItem::Separator,
            item("Close Tab", "close_tab", true),
        ]
    }

    /// The wheel while a view tab is shown: its pane scrolls (there is no
    /// program to report to). Returns whether a view tab is shown.
    pub(super) fn view_scroll(&mut self, host: &mut dyn Host, s: &ScrollInput) -> bool {
        let Some(i) = self.views.active else {
            return false;
        };
        if !s.lines.is_finite() || s.lines == 0.0 {
            return true;
        }
        self.mouse.scroll_accum = (self.mouse.scroll_accum + s.lines).clamp(-1e6, 1e6);
        let lines = self.mouse.scroll_accum.trunc();
        if lines == 0.0 {
            return true;
        }
        self.mouse.scroll_accum -= lines;
        self.views.tabs[i].state.scroll_by(lines as i64);
        host.request_redraw();
        self.view_report_scroll(host);
        true
    }

    // ---------------------------------------------------------- actions

    /// Actions while view tabs exist (spec 28.5): tab cycling covers view
    /// tabs; while one is shown, the pane actions act on its pane, the
    /// window's actions run as usual (`None`), and every other action
    /// does nothing. `None` also when no view tab exists.
    pub(super) fn view_perform(
        &mut self,
        host: &mut dyn Host,
        action: &ActionRef,
        arg: &ActionArg,
    ) -> Option<Result<(), ActionError>> {
        if self.views.tabs.is_empty() {
            return None;
        }
        let id = action.id();
        let n = self.model.len() + self.views.len();
        let at = self.strip_active();
        let target = match (id, arg) {
            ("next_tab", _) => Some((at + 1) % n),
            ("previous_tab", _) => Some((at + n - 1) % n),
            ("goto_tab", ActionArg::Tab(TabIndex::Last)) => Some(n - 1),
            ("goto_tab", ActionArg::Tab(TabIndex::Nth(k))) => {
                Some(usize::from(*k).saturating_sub(1).min(n - 1))
            }
            _ => None,
        };
        if let Some(t) = target {
            self.strip_select(host, t);
            return Some(Ok(()));
        }
        let i = self.views.active?;
        if matches!(arg, ActionArg::Plugin(_)) || WINDOW_ACTIONS.contains(&id) {
            return None;
        }
        let pane = self.views.tabs[i].pane;
        let now = Instant::now();
        let rows = i64::from(self.views.tabs[i].state.pane.lock().size().rows);
        let scroll = |w: &mut Self, lines: Option<i64>| -> Result<(), ActionError> {
            if let Some(st) = w.views.state_mut(pane) {
                match lines {
                    Some(l) => st.scroll_by(l),
                    None => st.scroll_top = None,
                }
            }
            Ok(())
        };
        let r = match id {
            "copy" => {
                if let Some(text) = self.selection_text_of(pane) {
                    let said = super::toast::copied(&text);
                    host.set_clipboard(ClipboardKind::Clipboard, text);
                    self.show_toast(host, said, now);
                }
                Ok(())
            }
            "select_all" => {
                if let Some(st) = self.views.state_mut(pane) {
                    let all = Selection::all(&st.pane.lock());
                    st.selection = Some(all);
                }
                Ok(())
            }
            "search_next" | "search_previous" => {
                if self.views.state(pane).is_some_and(|s| s.search.is_some()) {
                    self.search_step(host, pane, id == "search_next");
                    Ok(())
                } else {
                    Err(ActionError::Unavailable("no search is open"))
                }
            }
            "scroll_to_previous_prompt" | "scroll_to_next_prompt" => {
                self.jump_to_prompt(pane, id == "scroll_to_previous_prompt")
            }
            "select_command_output" | "copy_command_output" => {
                self.select_command_output(pane).map(|()| {
                    if id == "copy_command_output"
                        && let Some(text) = self.selection_text_of(pane)
                    {
                        let said = super::toast::copied(&text);
                        host.set_clipboard(ClipboardKind::Clipboard, text);
                        self.show_toast(host, said, now);
                    }
                })
            }
            "scroll_line_up" => scroll(self, Some(1)),
            "scroll_line_down" => scroll(self, Some(-1)),
            "scroll_page_up" => scroll(self, Some(rows)),
            "scroll_page_down" => scroll(self, Some(-rows)),
            "scroll_to_top" => scroll(self, Some(i64::from(u32::MAX))),
            "scroll_to_bottom" => scroll(self, None),
            "close_tab" => {
                self.close_view(host, i, true);
                Ok(())
            }
            // A plugin's page does not move, and no pane moves while it is
            // shown: said, as a greyed menu item says it.
            "pane_to_tab"
            | "move_pane_to_tab"
            | "move_pane_to_window"
            | "move_tab_to_window"
            | "swap_pane" => {
                self.show_warning(host, super::moves::VIEW_TAB.to_owned());
                Ok(())
            }
            // Nothing else acts on a view tab (spec 28.5).
            _ => Ok(()),
        };
        host.request_redraw();
        self.view_report_scroll(host);
        Some(r)
    }

    /// Selects position `t` of the strip (the layout's tabs, then the view
    /// tabs).
    fn strip_select(&mut self, host: &mut dyn Host, t: usize) {
        let n = self.model.len();
        if t >= n {
            self.show_view_tab(host, t - n);
            return;
        }
        self.leave_view_tab(host);
        if t == self.model.active() {
            return;
        }
        if self.is_session() {
            let tab = super::model::wt(self.model.tabs()[t].id());
            self.session_intent(Intent::GotoTab { tab }, Instant::now());
        } else {
            self.select_tab(host, t);
        }
    }

    /// The query of the view tab shown, while it shows a search (`None`
    /// otherwise, or when no view tab is shown).
    pub fn view_query(&self) -> Option<&str> {
        self.views.tabs.get(self.views.active?)?.nav.query()
    }

    /// What the view tab shown holds ([`crate::views::ViewFacts`]), for
    /// tests that drive a window from outside the core; `None` when no
    /// view tab is shown. At most 2000 rows, the newest.
    pub fn view_facts(&self) -> Option<crate::views::ViewFacts> {
        let t = self.views.tabs.get(self.views.active?)?;
        let nav = &t.nav;
        let hits = nav.hits_shown().unwrap_or_default();
        let selected_hit = nav
            .selected_hit()
            .and_then(|s| hits.iter().position(|h| std::ptr::eq(h, s)));
        let mut rows = {
            let p = t.state.pane.lock();
            let g = p.grid();
            let history = (0..g.history_len()).filter_map(|i| g.history_row(i));
            let active = (0..p.size().rows).filter_map(|r| g.active_row(r));
            history
                .chain(active)
                .map(|r| r.text().trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        if rows.len() > VIEW_FACTS_ROWS {
            rows.drain(..rows.len() - VIEW_FACTS_ROWS);
        }
        Some(crate::views::ViewFacts {
            plugin: t.plugin.clone(),
            view: t.view.clone(),
            breadcrumb: nav.breadcrumb(),
            query: nav.query().map(str::to_owned),
            hits: hits
                .iter()
                .map(|h| (h.source.clone(), h.block.clone(), h.title.clone()))
                .collect(),
            selected_hit,
            page_title: nav.page().map(|p| p.title().to_owned()),
            selected_block: nav.selected_block().map(str::to_owned),
            rows,
        })
    }

    // ------------------------------------------------------------ tests

    /// Shows times in `zone` in view tabs opened from now on (tests).
    #[cfg(test)]
    pub(super) fn set_view_zone(&mut self, zone: ShownZone) {
        self.views.zone = Some(zone);
    }

    /// The model of the view tab shown (tests).
    #[cfg(test)]
    pub(super) fn shown_view(&self) -> Option<&ViewNav> {
        self.views.tabs.get(self.views.active?).map(|t| &t.nav)
    }

    /// The view tabs' ids and titles, in strip order (tests).
    #[cfg(test)]
    pub(super) fn view_tabs(&self) -> Vec<(TabId, PaneId, String)> {
        self.views
            .tabs
            .iter()
            .map(|t| (t.tab, t.pane, t.title.clone()))
            .collect()
    }

    /// Whether a page is being prepared or waits for that (tests).
    #[cfg(test)]
    pub(super) fn view_jobs(&self) -> usize {
        self.views
            .tabs
            .iter()
            .filter(|t| t.job.is_some() || t.waiting.is_some())
            .count()
    }
}
