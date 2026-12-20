//! The overview as a mode of the window (`docs/specs/remote-sessions.md`
//! section 32): while it is open the window draws a filter line and the
//! tree of this process's windows and the daemons' sessions, tabs and panes
//! on the left, and a live preview of the selected pane on the right,
//! instead of its own panes. The model (`overview_model`) decides rows,
//! keys and targets; this module carries out its effects, draws it with
//! the window's renderer and routes keys and the pointer to it.
//!
//! No pane is captured while the overview is open, so no pane's record of
//! changed rows is taken; a preview is a private display-only terminal
//! (`overview_preview` for this process's panes, a daemon's peek for the
//! others), drawn as a view of its own.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crabitty_render::{
    Backend, BackendError, CaptureOutcome, ChromeItem, ChromeText, GridGeometry, GridWindow,
    RectKind, Scene, SceneView, TextAlign, ViewInput, ViewKey, Viewport,
};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use crabitty_config::ActionRef;
use crabitty_session_proto::ids::{PaneId as WirePane, SessionId, TabId as WireTab};
use crabitty_session_proto::intent::Intent;
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};

use super::model::{wp, wt};
use super::overview_model::{
    BringTarget, LocalWindow, NodeKind, OpenMemory, Overview, OverviewEffect, OverviewKey,
    PaneSource, PreviewOk, PromptKind, RowRef, SessionFocus, Target, hint_lines, key_sheet,
};
use super::reach::{CloseAsk, FocusAsk, HandoverReport, RenameAsk};
use super::{BannerKind, CloseTarget, RenderReport, TerminalWindow};
use crate::input::{ImeEvent, MouseInput, MouseInputKind, ScrollInput};
use crate::instance::WindowRequest;
use crate::launch::{FocusHint, SessionWindow};
use crate::layout::{PaneId, TabId};
use crate::palette::{Palette, TextPrompt};
use crate::session::{
    ActivationToken, CallRefused, ConnectionState, OverviewAnswer, OverviewLink, OverviewTarget,
    SessionConnector,
};
use crate::{ConfirmRequest, Host, InputEvent, MenuItem, PointerShape, PromptId};

/// The renderer's key of the preview's view (pane ids never reach it).
const PREVIEW: ViewKey = ViewKey(u64::MAX);

/// A preview is asked this long after the selection settled.
const SETTLE: Duration = Duration::from_millis(100);
/// Then again this often for a pane of this process ...
const LOCAL_EVERY: Duration = Duration::from_millis(500);
/// ... and this often for a daemon's pane.
const REMOTE_EVERY: Duration = Duration::from_secs(1);
/// This process's windows are read again at most this often.
const WINDOWS_EVERY: Duration = Duration::from_millis(500);
/// The local daemon's tree is asked again this often ...
const LOCAL_TREE_EVERY: Duration = Duration::from_secs(2);
/// ... and the tree of any other daemon with a link this often.
const OTHER_TREE_EVERY: Duration = Duration::from_secs(5);

/// The filter line's label.
pub const FILTER_LABEL: &str = "Filter";
/// The preview's sentence for a pane of this process that went away.
pub const PANE_CLOSED: &str = "No preview: the pane has closed.";
/// The heading of the key sheet (`?`).
pub const KEYS_HEADING: &str = "Keys of the overview";

/// How long the overview waits for the daemon to say whether it asked
/// another window to come forward; then it opens a window of its own.
const RAISE_WAIT: Duration = Duration::from_secs(5);

/// A row of another daemon, account or host than this window's session.
pub const BRING_OTHER_DAEMON: &str =
    "Only sessions of the same daemon can be brought into this window.";
/// A saved session (it runs nowhere yet).
pub const BRING_SAVED: &str = "A saved session must be started first: press Enter.";
/// The window's own session, or a tab or pane of it.
pub const BRING_ALREADY: &str = "It is already here.";
/// A tmux session, as the row or as this window's session.
pub const BRING_TMUX: &str =
    "Tabs and panes of a tmux session cannot be moved, and nothing can be moved into one.";
/// A daemon without the feature `MOVE_IN`.
pub const BRING_OLDER: &str =
    "This daemon is older and cannot move tabs between sessions; restart it to update.";
/// This window shows another account's session.
pub const BRING_GUEST: &str =
    "This window shows another account's session, so nothing can be brought into it.";
/// A plain window takes only rows of this computer's daemon (it becomes a
/// session there first).
pub const BRING_PLAIN_REMOTE: &str =
    "This window is not a session yet, so it can take only sessions of this computer.";
/// A plain window that cannot be handed to the daemon.
pub const BRING_PLAIN_CANNOT: &str =
    "This window cannot become a session, so nothing can be brought into it.";
/// A plain window that is becoming a session already.
pub const BRING_BUSY: &str = "This window is becoming a session. Try again once it is one.";
/// A bring that waits for the window to become a session.
pub const BRING_WAITING: &str =
    "Something is already on its way into this window. Try again once it is here.";
/// The window's link is not connected now.
pub const BRING_NOT_CONNECTED: &str =
    "This window is not connected to its daemon now. Try again in a moment.";
/// The window's session has ended.
pub const BRING_ENDED: &str = "This window's session has ended, so nothing can be brought into it.";
/// The toast after another process's window was asked to come forward.
pub const RAISE_ASKED: &str = "Asked the other window to come forward.";
/// A pane or tab of a session no window of this process shows.
pub const END_NOT_SHOWN: &str = "Open the session in a window to close its panes and tabs.";
/// A session of a paired host or another account that no window here
/// shows: the overview ends only what this computer's daemon or a host
/// over SSH runs.
pub const END_ELSEWHERE: &str = "A session of a paired host or of another account can be ended \
                                 only from a window that shows it.";
/// A tab of a session no window of this process shows.
pub const RENAME_NOT_SHOWN: &str = "Open the session in a window to rename its tabs.";
/// A session of a paired host or another account that no window here
/// shows.
pub const RENAME_ELSEWHERE: &str = "A session of a paired host or of another account can be \
                                    renamed only from a window that shows it.";
/// Detach on a row that is not this window's session.
pub const DETACH_ONLY_HERE: &str = "Only the session this window shows can be detached here.";
/// Go on a row that leads nowhere.
pub const NO_GO: &str = "This row has nowhere to go.";
/// Undo of a tab brought from a paired host or another account.
pub const UNDO_ELSEWHERE: &str =
    "Only a tab brought from this computer or from a host over SSH can be put back.";
/// A pane the overview named is not in this window's session any more.
pub const PANE_GONE: &str = "That pane is no longer in this session.";

/// The toast after a bring; `undo`: one tab came, which the overview can
/// put back.
#[must_use]
pub fn brought(label: &str, undo: bool) -> String {
    if undo {
        format!("Brought '{label}' here. To put it back, right-click it in the overview.")
    } else {
        format!("Brought '{label}' here.")
    }
}

/// The question before a plain window becomes a session to take `label`.
#[must_use]
pub fn promote_question(label: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: "Make this window a session?".into(),
        detail: format!("This window becomes a session so that '{label}' can join it."),
        accept: "Bring Here".into(),
        destructive: false,
    }
}

/// What the window says when it did not become a session for a bring.
#[must_use]
pub fn promote_failed(label: &str, why: &str) -> String {
    format!(
        "This window did not become a session, so '{label}' was not brought here: {}",
        sentence_lower(why)
    )
}

/// The question the daemon asks before a move (its own sentence).
#[must_use]
pub fn move_question(text: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: "Bring here?".into(),
        detail: super::strip_controls(text),
        accept: "Bring Here".into(),
        destructive: false,
    }
}

/// The question before session `name` ends: how many programs run in it
/// (`programs`), or only whether one does (`running`, from a daemon that
/// sent its list only).
#[must_use]
pub fn end_question(name: &str, programs: Option<u32>, running: bool) -> ConfirmRequest {
    let detail = match (programs, running) {
        (Some(0), _) | (None, false) => {
            "No program other than a shell runs in it. Every shell in it ends.".to_owned()
        }
        (Some(1), _) => "1 program is running in it. It ends with the session.".to_owned(),
        (Some(n), _) => format!("{n} programs are running in it. They end with the session."),
        (None, true) => "A program is running in it. It ends with the session.".to_owned(),
    };
    ConfirmRequest {
        title: format!("End session '{name}'?"),
        detail,
        accept: "End Session".into(),
        destructive: true,
    }
}

/// What the window says when its session was brought into `into`.
#[must_use]
pub fn merged_text(into: &str) -> String {
    format!("This session was brought into '{into}'.")
}

/// `why` as the end of a sentence: a full stop at its end.
fn sentence_lower(why: &str) -> String {
    let mut s = super::strip_controls(why.trim());
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// "Bring Here as a Tab" of a pane's row: the same pane, arriving as a tab
/// of its own (`MoveWhat::PaneAsTab`); `None` for a row that is no pane.
pub(super) fn as_tab_target(b: &BringTarget) -> Option<BringTarget> {
    let MoveWhat::Pane { session, pane, .. } = b.what else {
        return None;
    };
    Some(BringTarget {
        what: MoveWhat::PaneAsTab { session, pane },
        ..b.clone()
    })
}

/// The SSH alias the connector takes for `d`: `None` for this computer;
/// `Err` for a daemon the connector cannot reach by alias.
fn alias_of(d: &OverviewTarget) -> Result<Option<String>, ()> {
    match d {
        OverviewTarget::Local => Ok(None),
        OverviewTarget::Ssh(a) => Ok(Some(a.clone())),
        OverviewTarget::Paired { .. } | OverviewTarget::Account(_) => Err(()),
    }
}

// ----------------------------------------------------------------- memory

#[cfg(not(test))]
static MEMORY: std::sync::Mutex<Option<OpenMemory>> = std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Each test thread keeps its own choices (tests run side by side).
    static MEMORY: std::cell::RefCell<Option<OpenMemory>> =
        const { std::cell::RefCell::new(None) };
}

/// The person's open and closed rows, kept since an earlier opening.
fn remembered() -> Option<OpenMemory> {
    #[cfg(not(test))]
    {
        MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    #[cfg(test)]
    {
        MEMORY.with(|m| m.borrow().clone())
    }
}

/// Keeps the person's open and closed rows for the next opening.
fn remember(m: &OpenMemory) {
    #[cfg(not(test))]
    {
        *MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(m.clone());
    }
    #[cfg(test)]
    {
        MEMORY.with(|x| *x.borrow_mut() = Some(m.clone()));
    }
}

// ------------------------------------------------------------------ bring

/// A question the overview asked through [`Host::confirm`].
#[derive(Clone, Debug)]
enum OverviewAsk {
    /// This plain window becomes a session, then this comes in.
    Promote(BringTarget),
    /// The daemon asked first: the same move again, confirmed.
    Confirm(BringTarget),
    /// Put a brought tab back, confirmed.
    UndoConfirm(LastBring),
    /// End this window's own session.
    EndOwn,
    /// End a session of a daemon by its id.
    EndById {
        daemon: OverviewTarget,
        id: SessionId,
        name: String,
    },
    /// This window's session was brought into `into`: go there.
    GoThere { into: String },
}

/// A bring that waits for this plain window to become a session.
#[derive(Debug)]
struct Waiting {
    target: BringTarget,
    /// The hand-over's report; `None` once it said the session runs.
    report: Option<std::sync::mpsc::Receiver<HandoverReport>>,
}

/// A session the person renames in the overview's prompt.
#[derive(Clone, Debug)]
struct SessionRename {
    daemon: OverviewTarget,
    id: SessionId,
    old: String,
}

/// The last tab brought into this window, which can be put back.
#[derive(Clone, Debug)]
struct LastBring {
    daemon: OverviewTarget,
    /// This window's session (the daemon's id).
    into: SessionId,
    /// The tab as the daemon names it now.
    tab: WireTab,
    /// Its panes as the daemon names them.
    panes: Vec<WirePane>,
    /// The session it came from, and its name.
    source: SessionId,
    source_name: String,
    /// That session went away with it.
    source_ended: bool,
    /// What the tab is called.
    label: String,
    /// A pane that came as a tab of its own ("Bring Here as a Tab"): put
    /// back, it goes beside the focused pane of the session it came from,
    /// as a pane, not as a tab.
    as_tab: bool,
}

/// What a call on a thread came to.
#[derive(Debug)]
enum Job {
    Ended {
        name: String,
        result: Result<(), String>,
    },
    Renamed {
        old: String,
        new: String,
        result: Result<(), String>,
    },
    Undone {
        last: LastBring,
        result: Result<MoveOutcome, String>,
    },
}

/// What the overview keeps on the window beyond its own life: questions it
/// asked, moves on their way, a bring that waits for the window to become
/// a session, a rename in the prompt and the tab that can be put back.
#[derive(Debug, Default)]
pub(super) struct BringState {
    asks: Vec<(PromptId, OverviewAsk)>,
    moves: Vec<(u32, BringTarget)>,
    waiting: Option<Waiting>,
    rename: Option<SessionRename>,
    last: Option<LastBring>,
    jobs: Vec<std::sync::mpsc::Receiver<Job>>,
}

/// A raise sent to another process's window, waiting for the daemon.
#[derive(Debug)]
struct PendingRaise {
    daemon: OverviewTarget,
    call: u32,
    /// What is done when it cannot be raised.
    open: Target,
    until: Instant,
}

/// What the right-click menu was shown for.
#[derive(Debug)]
struct MenuFor {
    serial: u64,
    go: Option<Target>,
    bring: Option<BringTarget>,
    reference: Option<RowRef>,
}

/// The menu's actions (namespaced ids no plugin owns while the overview
/// is open; the serial after the colon says which menu).
const MENU_GO: &str = "overview.go";
const MENU_BRING: &str = "overview.bring";
const MENU_BRING_TAB: &str = "overview.bring_tab";
const MENU_RENAME: &str = "overview.rename";
const MENU_DETACH: &str = "overview.detach";
const MENU_END: &str = "overview.end";
const MENU_UNDO: &str = "overview.undo";
/// The smallest window (in cells) that shows the preview beside the tree.
const MIN_COLS: u32 = 60;
const MIN_ROWS: u32 = 12;

/// The window's own chords that still work while the overview is open
/// (whatever key they are bound to); every other key is the overview's or
/// swallowed.
pub const STILL_BOUND: &[&str] = &[
    "open_overview",
    "new_window",
    "close_window",
    "quit",
    "toggle_fullscreen",
    "open_settings",
];

#[cfg(test)]
thread_local! {
    /// The connector the tests of this thread give the overview instead of
    /// the process's.
    pub(super) static TEST_CONNECTOR: std::cell::RefCell<Option<Arc<dyn SessionConnector>>> =
        const { std::cell::RefCell::new(None) };
}

/// The connector the overview's links come from (also the link a move to
/// another window asks about the windows of other processes on).
pub(super) fn connector() -> Option<Arc<dyn SessionConnector>> {
    #[cfg(test)]
    if let Some(c) = TEST_CONNECTOR.with(|c| c.borrow().clone()) {
        return Some(c);
    }
    crate::instance::session_connector()
}

/// The wall clock in milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `why` as a sentence: a capital first letter and a full stop.
fn sentence(why: &str) -> String {
    let mut s = why.trim().to_owned();
    if let Some(first) = s.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

fn hint(f: SessionFocus) -> FocusHint {
    match f {
        SessionFocus::Pane { tab, pane } => FocusHint::Pane { tab, pane },
        SessionFocus::Parked(p) => FocusHint::Parked(p),
    }
}

/// The session window of session `name` on `daemon`, as the session
/// picker asks for it, with the pane to focus.
fn session_window(
    daemon: &OverviewTarget,
    name: String,
    focus: Option<Box<FocusHint>>,
) -> SessionWindow {
    let mut w = SessionWindow {
        session: Some(name),
        focus,
        ..SessionWindow::default()
    };
    match daemon {
        OverviewTarget::Local => {}
        OverviewTarget::Ssh(a) => w.host = Some(a.clone()),
        OverviewTarget::Paired { sel, via, .. } => {
            w.paired = Some(sel.clone());
            w.via = *via;
        }
        OverviewTarget::Account(owner) => w.of = Some(owner.clone()),
    }
    w
}

/// The overview's state in its window.
pub(super) struct OverviewState {
    model: Overview,
    /// One link per daemon the overview reaches.
    links: HashMap<OverviewTarget, Box<dyn OverviewLink>>,
    /// Daemons whose tree or link failed: not asked again (a host over SSH
    /// could ask for a password each time) until the person refreshes or
    /// expands them again.
    failed: HashSet<OverviewTarget>,
    /// When each linked daemon's tree is asked again.
    next_tree: HashMap<OverviewTarget, Instant>,
    /// The pane being previewed and when to ask for it next.
    asking: Option<(PaneSource, Instant)>,
    /// The preview terminal drawn, and whose it is.
    shown: Option<(PaneSource, Terminal)>,
    /// `shown` changed: the renderer's view of it starts anew.
    fresh: bool,
    /// This process's windows as last given to the model.
    windows: Vec<LocalWindow>,
    next_windows: Instant,
    /// The paired daemons (from the local daemon, on a thread).
    known: Option<Receiver<Vec<OverviewTarget>>>,
    paired: Vec<OverviewTarget>,
    /// The first tree row shown, and the selection it was placed for.
    top: usize,
    placed_for: Option<usize>,
    /// The overview was closed while it was taken out of the window.
    closed: bool,
    /// A raise of another process's window waiting for the daemon.
    raise: Option<PendingRaise>,
    /// The right-click menu shown last, and the number the next one gets.
    menu: Option<MenuFor>,
    menu_serial: u64,
}

impl std::fmt::Debug for OverviewState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverviewState")
            .field("links", &self.links.len())
            .field("failed", &self.failed)
            .field("rows", &self.model.rows().len())
            .finish_non_exhaustive()
    }
}

/// Where the preview is drawn, the text of its cells row by row, and its
/// cursor among them ([`TerminalWindow::overview_preview_cells`]).
type PreviewCells = (GridGeometry, Vec<Vec<String>>, (u16, u16));

/// Where the overview's parts are, in pixels and cells.
#[derive(Clone, Copy, Debug)]
struct Frame {
    /// `x, y, width, height` of the whole overview.
    area: [u32; 4],
    cw: u32,
    ch: u32,
    cols: u32,
    rows: u32,
    /// Cells of the tree side (the whole width without the preview).
    tree_cols: u32,
    preview: bool,
    /// Lines of the tree (between the filter line and the banner or the
    /// hint).
    list_rows: u32,
    /// Lines of the hint at the bottom (0 to 2).
    hint_rows: u32,
    /// The window's banner has a line above the hint.
    banner: bool,
}

impl Frame {
    fn x(&self, col: u32) -> f32 {
        (self.area[0] + col * self.cw) as f32
    }
    fn y(&self, row: u32) -> f32 {
        (self.area[1] + row * self.ch) as f32
    }
    /// The preview's area under its header line: `x, y, cols, rows`.
    fn preview_cells(&self) -> (u32, u32, u32, u32) {
        let x = self.area[0] + (self.tree_cols + 1) * self.cw;
        let y = self.area[1] + self.ch;
        (
            x,
            y,
            self.cols.saturating_sub(self.tree_cols + 1),
            self.rows.saturating_sub(1),
        )
    }
}

fn rect(r: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect: r,
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn text(t: &str, r: [f32; 4], color: [u8; 4], align: TextAlign, bold: bool) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text: t.to_owned(),
        rect: r,
        color,
        align,
        bold,
    })
}

impl TerminalWindow {
    // ------------------------------------------------------------ public

    /// Whether the overview is open.
    pub fn overview_open(&self) -> bool {
        self.overview.is_some()
    }

    /// The overview's model while it is open (tests, the smoke run).
    pub fn overview(&self) -> Option<&Overview> {
        self.overview.as_ref().map(|o| &o.model)
    }

    /// Where the preview is drawn (its grid geometry) and the text of the
    /// cells it shows, row by row, with its cursor in those cells; `None`
    /// while no preview is shown (the smoke run judges the frame by it).
    pub fn overview_preview_cells(&self) -> Option<PreviewCells> {
        let st = self.overview.as_ref()?;
        let (src, term) = st.shown.as_ref()?;
        let p = st.model.preview()?;
        if p.source.as_ref() != Some(src) || !p.ready {
            return None;
        }
        let f = self.overview_frame();
        let (viewport, window) = Self::preview_place(&f, term)?;
        let g = GridGeometry::compute_in(
            self.renderer.geometry().surface,
            viewport,
            &self.renderer.metrics(),
        );
        let (cols, rows) =
            window.map_or((term.size().cols, term.size().rows), |w| (w.cols, w.rows));
        let cells = (0..rows)
            .map(|r| {
                term.grid()
                    .active_row(r)
                    .map(|row| {
                        row.cells()
                            .take(usize::from(cols))
                            .map(|c| c.text())
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let c = term.cursor();
        Some((g, cells, (c.col, c.row)))
    }

    /// Selects row `index` of the tree as a click does (tests).
    #[cfg(test)]
    pub(super) fn overview_test_select(&mut self, host: &mut dyn Host, index: usize) {
        self.with_overview(host, |w, host, st| {
            let effects = st.model.select_row(index);
            w.overview_effects(host, st, effects);
        });
    }

    /// The first tree row shown, while the overview is open (tests).
    #[cfg(test)]
    pub(super) fn overview_test_top(&self) -> Option<usize> {
        self.overview.as_ref().map(|st| st.top)
    }

    /// Keys for the overview as the keyboard gives them (tests).
    #[cfg(test)]
    pub(super) fn overview_keys_for_test(&mut self, host: &mut dyn Host, keys: Vec<OverviewKey>) {
        self.overview_keys(host, keys);
    }

    /// Row `index` is right-clicked (tests): selected, and its menu shown.
    #[cfg(test)]
    pub(super) fn overview_test_menu(&mut self, host: &mut dyn Host, index: usize) {
        self.with_overview(host, |w, host, st| {
            let effects = st.model.select_row(index);
            w.overview_effects(host, st, effects);
            w.overview_menu(host, st, index, (0.0, 0.0));
        });
    }

    /// The hint lines the overview draws now (tests).
    #[cfg(test)]
    pub(super) fn overview_hint_for_test(&self) -> Vec<String> {
        let Some(st) = self.overview.as_ref() else {
            return Vec::new();
        };
        let f = self.overview_frame();
        hint_lines(st.model.enter_does(), cfg!(target_os = "macos"))
            .into_iter()
            .take(f.hint_rows as usize)
            .collect()
    }

    // ------------------------------------------------------- open, close

    /// `open_overview`: opens the overview, or closes it when it is open.
    pub(super) fn toggle_overview(&mut self, host: &mut dyn Host) {
        if self.overview.is_some() {
            self.close_overview(host);
            return;
        }
        self.close_palette(host, false);
        self.preedit = None;
        self.mouse.selecting = None;
        self.mouse.divider = None;
        let now = Instant::now();
        let mut model = Overview::new(
            super::title::home_dir(),
            cfg!(target_os = "linux"),
            Some(self.id),
        );
        // As the person left it the last time, by `[overview]` otherwise.
        if let Some(m) = remembered() {
            model.set_memory(m);
        }
        model.configure(self.config.overview.expand, self.config.overview.enter);
        let mut st = Box::new(OverviewState {
            model,
            links: HashMap::new(),
            failed: HashSet::new(),
            next_tree: HashMap::new(),
            asking: None,
            shown: None,
            fresh: false,
            windows: Vec::new(),
            next_windows: now,
            known: None,
            paired: Vec::new(),
            top: 0,
            placed_for: None,
            closed: false,
            raise: None,
            menu: None,
            menu_serial: 0,
        });
        // The paired daemons come from the local daemon, which is never
        // started for them: on a thread, the answer wakes the window.
        if let Some(c) = connector() {
            let (tx, rx) = std::sync::mpsc::channel();
            let waker = self.pane().waker().clone();
            let spawned = std::thread::Builder::new()
                .name("overview-paired".into())
                .spawn(move || {
                    let known = c.known_daemons().unwrap_or_default();
                    let targets: Vec<OverviewTarget> = super::session_picker::entries(&known)
                        .into_iter()
                        .filter(|e| !e.key_changed)
                        .filter_map(|e| {
                            let d = known.iter().find(|d| d.key_id == e.key_id)?;
                            Some(OverviewTarget::Paired {
                                sel: d.selector(),
                                via: Some(match e.via {
                                    super::session_picker::Via::Direct => {
                                        crate::launch::PairedVia::Direct
                                    }
                                    super::session_picker::Via::Hosted => {
                                        crate::launch::PairedVia::Hosted
                                    }
                                }),
                                name: e.title,
                            })
                        })
                        .collect();
                    let _ = tx.send(targets);
                    waker.wake();
                });
            if spawned.is_ok() {
                st.known = Some(rx);
            }
        }
        let windows = self.overview_local(&st.paired);
        let mut effects = st.model.local_changed(windows.clone(), now_ms());
        st.windows = windows;
        st.next_windows = now + WINDOWS_EVERY;
        effects.extend(st.model.start());
        self.overview = Some(st);
        self.pointer = PointerShape::Default;
        host.set_pointer(PointerShape::Default);
        host.schedule_wake(now + WINDOWS_EVERY);
        self.overview_run(host, effects);
        host.request_redraw();
    }

    /// Closes the overview: its links (and so their connections) and the
    /// preview go; the panes are drawn again from the next frame.
    pub(super) fn close_overview(&mut self, host: &mut dyn Host) {
        let Some(st) = self.overview.take() else {
            return;
        };
        remember(st.model.memory());
        self.overview_closed(host);
    }

    fn overview_closed(&mut self, host: &mut dyn Host) {
        let mut keep: Vec<ViewKey> = self.panes.keys().map(|p| ViewKey(p.0)).collect();
        keep.push(ViewKey::PRIMARY);
        self.renderer.retain_views(&keep);
        self.preedit = None;
        let shape = self.pointer_for_modes(self.focused_pane());
        self.pointer = shape;
        host.set_pointer(shape);
        host.request_redraw();
    }

    /// Runs `f` with the overview taken out of the window, and puts it back
    /// unless it was closed meanwhile.
    fn with_overview<R>(
        &mut self,
        host: &mut dyn Host,
        f: impl FnOnce(&mut Self, &mut dyn Host, &mut OverviewState) -> R,
    ) -> Option<R> {
        let mut st = self.overview.take()?;
        let r = f(self, &mut *host, &mut st);
        // The rows the person opened and closed stay for the next opening.
        remember(st.model.memory());
        if st.closed {
            self.overview_closed(host);
        } else if self.overview.is_none() {
            self.overview = Some(st);
        }
        Some(r)
    }

    /// This process's windows, a paired daemon's session window listed
    /// under the name the overview lists that daemon by.
    fn overview_local(&mut self, paired: &[OverviewTarget]) -> Vec<LocalWindow> {
        let mut windows = self.overview_windows();
        for w in &mut windows {
            let Some(k) = w.session.as_mut() else {
                continue;
            };
            let OverviewTarget::Paired { sel, via, .. } = &k.daemon else {
                continue;
            };
            let known = paired.iter().find(|p| match p {
                OverviewTarget::Paired {
                    sel: s,
                    via: v,
                    name,
                } => (s == sel || name == sel) && (via.is_none() || v == via),
                _ => false,
            });
            if let Some(p) = known {
                k.daemon = p.clone();
            }
        }
        windows
    }

    // ------------------------------------------------------------ effects

    /// Carries out the model's effects (and the ones they lead to).
    fn overview_run(&mut self, host: &mut dyn Host, effects: Vec<OverviewEffect>) {
        self.with_overview(host, |w, host, st| w.overview_effects(host, st, effects));
    }

    fn overview_effects(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        effects: Vec<OverviewEffect>,
    ) {
        let now = Instant::now();
        let mut queue: VecDeque<OverviewEffect> = effects.into();
        while let Some(e) = queue.pop_front() {
            if st.closed {
                return;
            }
            match e {
                OverviewEffect::Redraw => host.request_redraw(),
                OverviewEffect::Close => st.closed = true,
                OverviewEffect::Connect(t) => queue.extend(self.overview_link(st, &t)),
                OverviewEffect::AskTree(t) => queue.extend(self.overview_ask_tree(st, &t, now)),
                OverviewEffect::AskPreview(s) => {
                    let at = match &st.asking {
                        // The same pane again (a refresh): now.
                        Some((a, _)) if *a == s => now,
                        _ => now + SETTLE,
                    };
                    st.asking = Some((s, at));
                    host.schedule_wake(at);
                }
                OverviewEffect::Prompt(p) => {
                    let prompt = match p {
                        PromptKind::AnotherHost => TextPrompt::SessionHost,
                        PromptKind::AnotherAccount => TextPrompt::SessionAccount,
                    };
                    self.palette = Some(super::PaletteState {
                        palette: Palette::text_prompt(prompt, ""),
                        previewing: false,
                    });
                    self.preedit = None;
                    host.request_redraw();
                }
                OverviewEffect::Go(target) => self.overview_go(host, st, target),
                OverviewEffect::Bring(b) => self.overview_bring(host, b),
                OverviewEffect::End(r) => self.overview_end(host, st, r),
                OverviewEffect::Rename(r) => self.overview_rename(host, st, r),
                OverviewEffect::Action(id) => {
                    st.closed = true;
                    if let Ok(a) = ActionRef::parse(id)
                        && let Err(e) = self.perform(host, &a)
                    {
                        self.show_banner(format!("{}: {e}", a.as_str()), BannerKind::Warning);
                    }
                    host.request_redraw();
                }
                OverviewEffect::Refuse(why) => self.overview_says(host, why.to_owned()),
            }
        }
    }

    /// Says `text` in the window's banner (above the overview's hint
    /// while it is open).
    fn overview_says(&mut self, host: &mut dyn Host, text: String) {
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
    }

    /// Makes the link to `t` (once); a refusal is that daemon's failure.
    fn overview_link(&mut self, st: &mut OverviewState, t: &OverviewTarget) -> Vec<OverviewEffect> {
        if st.links.contains_key(t) {
            return Vec::new();
        }
        let waker = self.pane().waker().clone();
        let made = match connector() {
            Some(c) => c.overview(t.clone(), waker),
            None => Err(crate::session::OVERVIEW_UNAVAILABLE.to_owned()),
        };
        match made {
            Ok(link) => {
                st.links.insert(t.clone(), link);
                Vec::new()
            }
            Err(why) => {
                st.failed.insert(t.clone());
                st.model.tree_arrived(t, Err(why), now_ms())
            }
        }
    }

    /// Asks `t` for its tree, unless it failed (the person refreshes or
    /// expands it to ask again); a missing link is made first.
    fn overview_ask_tree(
        &mut self,
        st: &mut OverviewState,
        t: &OverviewTarget,
        now: Instant,
    ) -> Vec<OverviewEffect> {
        if st.failed.contains(t) {
            return Vec::new();
        }
        let out = self.overview_link(st, t);
        if let Some(link) = st.links.get_mut(t) {
            link.ask_tree(true);
            let every = if *t == OverviewTarget::Local {
                LOCAL_TREE_EVERY
            } else {
                OTHER_TREE_EVERY
            };
            st.next_tree.insert(t.clone(), now + every);
        }
        out
    }

    /// Daemons the person asks again: a refresh asks every one, an
    /// expansion the one expanded.
    fn overview_retry(&mut self, st: &mut OverviewState, which: Option<&OverviewTarget>) {
        match which {
            Some(t) => {
                st.failed.remove(t);
            }
            None => st.failed.clear(),
        }
    }

    /// The overview's Enter.
    fn overview_go(&mut self, host: &mut dyn Host, st: &mut OverviewState, target: Target) {
        let (window, ask) = match target {
            Target::FocusLocal { window, tab, pane } => (window, FocusAsk::Local { tab, pane }),
            Target::RestoreParkedLocal { window, pane } => (window, FocusAsk::Parked(pane)),
            Target::FocusSessionWindow { window, focus } => {
                (window, FocusAsk::Session(focus.map(hint)))
            }
            open @ Target::OpenSession { .. } => {
                Self::open_for_overview(host, open);
                return;
            }
            Target::RaiseElsewhere {
                daemon,
                session,
                client,
                focus,
                open,
            } => {
                // The window that comes forward gets this window's right to
                // take the focus, where the desktop hands one out.
                let token = host.grant_activation();
                let sent = st
                    .links
                    .get_mut(&daemon)
                    .map(|l| l.raise_view(session, client, token, focus));
                match sent {
                    Some(Ok(call)) => {
                        let until = Instant::now() + RAISE_WAIT;
                        st.raise = Some(PendingRaise {
                            daemon,
                            call,
                            open: *open,
                            until,
                        });
                        host.schedule_wake(until);
                    }
                    _ => {
                        Self::open_for_overview(host, *open);
                        st.closed = true;
                    }
                }
                return;
            }
        };
        if window == self.id {
            self.focus_asked(host, ask, false, None);
        } else {
            let token = host.grant_activation();
            if !self
                .process
                .with_windows(|b| b.ask_focus(window, ask, token))
            {
                self.show_banner("That window has closed.".into(), BannerKind::Warning);
                host.request_redraw();
            }
        }
    }

    /// A new window for the session an [`Target::OpenSession`] names, with
    /// the pane to focus and what it says once it shows the session.
    fn open_for_overview(host: &mut dyn Host, open: Target) {
        let Target::OpenSession {
            daemon,
            session,
            focus,
            note,
        } = open
        else {
            return;
        };
        let mut w = session_window(&daemon, session, focus.map(|f| Box::new(hint(f))));
        w.note = note.as_deref().and_then(crate::launch::clean_note);
        host.request_window(WindowRequest {
            session: Some(w),
            ..WindowRequest::default()
        });
    }

    /// The daemon's answer to a raise: asked (the overview closes and says
    /// so), or not (a window of this process opens instead).
    fn raise_done(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        daemon: &OverviewTarget,
        call: u32,
        result: Result<bool, CallRefused>,
    ) {
        let ours = st
            .raise
            .as_ref()
            .is_some_and(|r| &r.daemon == daemon && r.call == call);
        if !ours {
            return;
        }
        let Some(r) = st.raise.take() else {
            return;
        };
        st.closed = true;
        if result == Ok(true) {
            self.show_toast(host, RAISE_ASKED.to_owned(), Instant::now());
        } else {
            Self::open_for_overview(host, r.open);
        }
        host.request_redraw();
    }

    /// Carries out what an overview asked of this window (its own, or
    /// another window's: then the window is brought to the front with the
    /// asking window's activation `token`). Its own overview closes.
    pub(super) fn focus_asked(
        &mut self,
        host: &mut dyn Host,
        ask: FocusAsk,
        present: bool,
        token: Option<String>,
    ) {
        self.close_overview(host);
        let failed = match ask {
            FocusAsk::Local { tab, pane } => {
                self.select_tab_id(host, tab);
                self.focus_pane(host, pane);
                None
            }
            FocusAsk::Parked(pane) => self
                .restore_parked(
                    host,
                    crate::park::TaskSelector::Id(pane.0),
                    super::park::RestoreTarget::Beside,
                )
                .err()
                .map(|e| match e {
                    crate::action::ActionError::Unavailable(why) => why.to_owned(),
                    e => e.to_string(),
                }),
            FocusAsk::Session(Some(h)) => self
                .session_focus(h, Instant::now())
                .err()
                .map(str::to_owned),
            FocusAsk::Session(None) => None,
            FocusAsk::Close(c) => self.close_asked(host, c),
            FocusAsk::Rename(r) => self.rename_asked(host, r),
        };
        if let Some(why) = failed {
            self.show_banner(sentence(&why), BannerKind::Warning);
        }
        if present {
            host.present_window(token.as_deref());
        }
        host.request_redraw();
    }

    /// This window's own pane of the daemon's id `wire` (shown or parked).
    fn local_pane_of(&self, wire: WirePane) -> Option<PaneId> {
        let mut ids = self.pane_ids();
        ids.extend(self.parked_panes());
        ids.into_iter()
            .find(|p| self.session_pane_facts(*p).is_some_and(|f| f.pane == wire))
    }

    /// The tab of this window that holds the pane of the daemon's id
    /// `wire`.
    fn local_tab_of(&self, wire: WirePane) -> Option<TabId> {
        let pane = self.local_pane_of(wire)?;
        let i = self.model.index_of_pane(pane)?;
        Some(self.model.tabs()[i].id())
    }

    /// Something of this window closes, or this window's session ends,
    /// through the question that goes with it. Returns why nothing was
    /// asked.
    fn close_asked(&mut self, host: &mut dyn Host, c: CloseAsk) -> Option<String> {
        let target = match c {
            CloseAsk::LocalPane(p) => CloseTarget::Pane(p),
            CloseAsk::LocalParked(p) => CloseTarget::Parked(p),
            CloseAsk::LocalTab(t) => CloseTarget::Tab(t),
            CloseAsk::Window => {
                self.close_window_action(host);
                return None;
            }
            CloseAsk::Session => {
                let name = self.session_info().map(|i| i.name).unwrap_or_default();
                let q = end_question(&crate::notify::sanitize(&name, 64), None, true);
                self.overview_ask(host, &q, OverviewAsk::EndOwn);
                return None;
            }
            CloseAsk::SessionPane(wire) => {
                let Some(p) = self.local_pane_of(wire) else {
                    return Some(PANE_GONE.to_owned());
                };
                if self.parked_panes().contains(&p) {
                    CloseTarget::Parked(p)
                } else {
                    CloseTarget::Pane(p)
                }
            }
            CloseAsk::SessionTab(wire) => match self.local_tab_of(wire) {
                Some(t) => CloseTarget::Tab(t),
                None => return Some(PANE_GONE.to_owned()),
            },
        };
        self.request_close(host, target);
        None
    }

    /// The rename prompt for something of this window. Returns why none
    /// opened.
    fn rename_asked(&mut self, host: &mut dyn Host, r: RenameAsk) -> Option<String> {
        let tab = match r {
            RenameAsk::Window => {
                self.open_window_name_prompt(host);
                return None;
            }
            RenameAsk::LocalTab(t) => t,
            RenameAsk::SessionTab(wire) => match self.local_tab_of(wire) {
                Some(t) => t,
                None => return Some(PANE_GONE.to_owned()),
            },
        };
        self.select_tab_id(host, tab);
        let rename = ActionRef::parse("rename_tab").ok()?;
        self.perform(host, &rename).err().map(|e| e.to_string())
    }

    /// Asks `q` through the shell; the answer comes to
    /// [`overview_prompt_answered`](Self::overview_prompt_answered).
    fn overview_ask(&mut self, host: &mut dyn Host, q: &ConfirmRequest, ask: OverviewAsk) {
        let pid = PromptId(self.next_token);
        self.next_token += 1;
        if host.confirm(pid, q) {
            self.reach.bring.asks.push((pid, ask));
        }
    }

    /// A daemon the person named in the overview's prompt ("Another
    /// host…", "Another account…"); `false` when no overview is open (the
    /// session picker takes it).
    pub(super) fn overview_daemon_chosen(
        &mut self,
        host: &mut dyn Host,
        which: OverviewTarget,
    ) -> bool {
        self.with_overview(host, |w, host, st| {
            w.overview_retry(st, Some(&which));
            let effects = st.model.add_and_open(which.clone());
            // Listed before: its link exists, so it is asked here.
            let mut effects = effects;
            if !effects
                .iter()
                .any(|e| matches!(e, OverviewEffect::AskTree(_)))
            {
                effects.push(OverviewEffect::AskTree(which));
            }
            w.overview_effects(host, st, effects);
        })
        .is_some()
    }

    // --------------------------------------------------------------- wake

    /// Once per wake while the overview is open: the paired daemons, the
    /// links' answers, this process's windows, the trees and the preview
    /// due. Returns whether to redraw.
    pub(super) fn overview_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        self.with_overview(host, |w, host, st| w.overview_tick(host, st, now))
            .unwrap_or(false)
    }

    fn overview_tick(&mut self, host: &mut dyn Host, st: &mut OverviewState, now: Instant) -> bool {
        let mut redraw = false;
        let mut effects = Vec::new();
        let ms = now_ms();
        if let Some(rx) = &st.known {
            match rx.try_recv() {
                Ok(paired) => {
                    st.known = None;
                    effects.extend(st.model.add_daemons(&paired));
                    st.paired = paired;
                    // Their session windows are listed under them now.
                    st.next_windows = now;
                }
                Err(TryRecvError::Disconnected) => st.known = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // The links' answers.
        let targets: Vec<OverviewTarget> = st.links.keys().cloned().collect();
        for t in targets {
            let answers = st
                .links
                .get_mut(&t)
                .map(|l| l.take_answers())
                .unwrap_or_default();
            for a in answers {
                match a {
                    OverviewAnswer::Tree(r) => {
                        if r.is_err() {
                            st.failed.insert(t.clone());
                        }
                        effects.extend(st.model.tree_arrived(&t, r, ms));
                    }
                    OverviewAnswer::Peek {
                        session,
                        pane,
                        result,
                    } => {
                        let src = PaneSource::Remote {
                            daemon: t.clone(),
                            session,
                            pane,
                        };
                        redraw |= Self::preview_answer(
                            st,
                            src,
                            result.map(|p| (p.cols, p.rows, *p.terminal)),
                        );
                    }
                    OverviewAnswer::Shown(list) => {
                        effects.extend(st.model.shown_arrived(&t, list));
                    }
                    OverviewAnswer::RaiseDone { call, result } => {
                        self.raise_done(host, st, &t, call, result);
                        redraw = true;
                    }
                }
            }
        }
        if st.closed {
            return true;
        }
        // A raise the daemon did not answer in time: a window of this
        // process instead.
        match st.raise.as_ref().map(|r| r.until) {
            Some(until) if now >= until => {
                if let Some(r) = st.raise.take() {
                    Self::open_for_overview(host, r.open);
                }
                st.closed = true;
                return true;
            }
            Some(until) => host.schedule_wake(until),
            None => {}
        }
        // This process's windows, at most twice a second.
        if now >= st.next_windows {
            st.next_windows = now + WINDOWS_EVERY;
            let windows = self.overview_local(&st.paired);
            if windows != st.windows {
                effects.extend(st.model.local_changed(windows.clone(), ms));
                st.windows = windows;
            }
        }
        host.schedule_wake(st.next_windows);
        // The trees due.
        let due: Vec<OverviewTarget> = st
            .next_tree
            .iter()
            .filter(|(_, at)| now >= **at)
            .map(|(t, _)| t.clone())
            .collect();
        for t in due {
            effects.extend(self.overview_ask_tree(st, &t, now));
        }
        if let Some(at) = st.next_tree.values().min() {
            host.schedule_wake(*at);
        }
        // The preview due.
        let selected = st.model.preview().and_then(|p| p.source.clone());
        if st.asking.as_ref().map(|(s, _)| s) != selected.as_ref() {
            st.asking = None;
        }
        if let Some((src, at)) = st.asking.clone() {
            if now >= at {
                let every = self.overview_ask_preview(st, &src);
                st.asking = Some((src, now + every));
                redraw = true;
            }
            if let Some((_, at)) = &st.asking {
                host.schedule_wake(*at);
            }
        }
        if !effects.is_empty() {
            redraw = true;
            self.overview_effects(host, st, effects);
        }
        redraw
    }

    /// Asks for `src`'s screen; returns when to ask again.
    fn overview_ask_preview(&mut self, st: &mut OverviewState, src: &PaneSource) -> Duration {
        match src {
            PaneSource::Local { window, pane } => {
                let r = self
                    .overview_preview(*window, *pane)
                    .map(|t| (t.size().cols, t.size().rows, t))
                    .ok_or_else(|| PANE_CLOSED.to_owned());
                Self::preview_answer(st, src.clone(), r);
                LOCAL_EVERY
            }
            PaneSource::Remote {
                daemon,
                session,
                pane,
            } => {
                // A daemon that failed is not reached again for a preview.
                if !st.failed.contains(daemon)
                    && let Some(link) = st.links.get_mut(daemon)
                {
                    link.ask_peek(*session, *pane);
                }
                REMOTE_EVERY
            }
        }
    }

    /// A preview arrived: kept when the model takes it. Returns whether it
    /// did (redraw).
    fn preview_answer(
        st: &mut OverviewState,
        src: PaneSource,
        r: Result<(u16, u16, Terminal), String>,
    ) -> bool {
        match r {
            Ok((cols, rows, term)) => {
                if st.model.preview_arrived(&src, Ok(PreviewOk { cols, rows })) {
                    st.shown = Some((src, term));
                    st.fresh = true;
                    true
                } else {
                    false
                }
            }
            Err(why) => st.model.preview_arrived(&src, Err(why)),
        }
    }

    // ------------------------------------------------------------- input

    /// An input event while the overview is open: `true` when the overview
    /// took it (every key, typed text and pointer event; a focus change,
    /// the palette's keys and pre-edit, and the wheel, which `scroll_at`
    /// gives the overview after the speed settings, go on).
    pub(super) fn overview_input(&mut self, host: &mut dyn Host, event: &InputEvent) -> bool {
        if self.overview.is_none() {
            return false;
        }
        let palette = self.palette.is_some();
        match event {
            InputEvent::Focus(_) => false,
            InputEvent::Key(_) | InputEvent::Ime(_) if palette => false,
            // The pre-edit shows in the filter (`grid_preedit` keeps it
            // off the panes' views, which are not drawn anyway).
            InputEvent::Ime(ImeEvent::Preedit { .. }) => false,
            InputEvent::Ime(ImeEvent::Commit(t)) => {
                self.preedit = None;
                let keys: Vec<OverviewKey> = super::strip_controls(t)
                    .chars()
                    .map(OverviewKey::Char)
                    .collect();
                self.overview_keys(host, keys);
                host.request_redraw();
                true
            }
            InputEvent::Key(k) => {
                self.overview_key(host, &k.event);
                true
            }
            InputEvent::Mouse(m) => {
                if !palette {
                    self.overview_mouse(host, m);
                }
                true
            }
            // The wheel is paced first and then given to the overview by
            // `scroll_at`.
            InputEvent::Scroll(_) => false,
        }
    }

    fn overview_key(&mut self, host: &mut dyn Host, ev: &KeyEvent) {
        if ev.kind == KeyEventKind::Release {
            self.consumed_keys.remove(&ev.key);
            return;
        }
        self.consumed_keys.insert(ev.key);
        if let Some(action) = self.keymap.lookup(ev)
            && STILL_BOUND.contains(&action.id())
        {
            if let Err(e) = self.perform(host, &action) {
                self.show_banner(format!("{}: {e}", action.as_str()), BannerKind::Warning);
                host.request_redraw();
            }
            return;
        }
        let held = ev.mods.0 & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0);
        let shift = ev.mods.0 & Modifiers::SHIFT.0 != 0;
        let k = match &ev.key {
            Key::Char(c)
                if held == Modifiers::CTRL.0
                    && (c.eq_ignore_ascii_case(&'r') || ev.base_layout == Some('r')) =>
            {
                Some(OverviewKey::Refresh)
            }
            Key::Named(NamedKey::Enter) if held == 0 && shift => Some(OverviewKey::Bring),
            Key::Named(NamedKey::Delete) if held == 0 => Some(OverviewKey::Delete),
            // A Mac keyboard's Delete key is Backspace, which edits the
            // filter: with Command it ends the row's session.
            Key::Named(NamedKey::Backspace) if held == Modifiers::SUPER.0 => {
                Some(OverviewKey::Delete)
            }
            Key::Named(NamedKey::F(2)) if held == 0 => Some(OverviewKey::Rename),
            Key::Named(n) if held == 0 => match n {
                NamedKey::Up => Some(OverviewKey::Up),
                NamedKey::Down => Some(OverviewKey::Down),
                NamedKey::PageUp => Some(OverviewKey::PageUp),
                NamedKey::PageDown => Some(OverviewKey::PageDown),
                NamedKey::Home => Some(OverviewKey::Home),
                NamedKey::End => Some(OverviewKey::End),
                NamedKey::Left => Some(OverviewKey::Left),
                NamedKey::Right => Some(OverviewKey::Right),
                NamedKey::Tab => Some(OverviewKey::Tab),
                NamedKey::Enter => Some(OverviewKey::Enter),
                NamedKey::Escape => Some(OverviewKey::Esc),
                NamedKey::Backspace => Some(OverviewKey::Backspace),
                _ => None,
            },
            _ => None,
        };
        match k {
            Some(k) => self.overview_keys(host, vec![k]),
            None => {
                if let Some(t) = crate::palette::typed_text(ev) {
                    self.overview_keys(host, t.chars().map(OverviewKey::Char).collect());
                }
            }
        }
    }

    /// Keys for the model, in order.
    fn overview_keys(&mut self, host: &mut dyn Host, keys: Vec<OverviewKey>) {
        self.with_overview(host, |w, host, st| {
            for k in keys {
                if st.closed {
                    break;
                }
                if k == OverviewKey::Refresh {
                    w.overview_retry(st, None);
                }
                let again = matches!(
                    k,
                    OverviewKey::Right | OverviewKey::Tab | OverviewKey::Enter
                )
                .then(|| Self::failed_collapsed(st))
                .flatten();
                let effects = st.model.key(k);
                w.overview_after(host, st, again, effects);
            }
        });
    }

    /// The selected row, when it is a failed daemon shown collapsed: one
    /// the person expands again.
    fn failed_collapsed(st: &OverviewState) -> Option<OverviewTarget> {
        let r = st.model.rows().get(st.model.selected_index()?)?;
        match &r.kind {
            NodeKind::Daemon { which } if !r.expanded && st.failed.contains(which) => {
                Some(which.clone())
            }
            _ => None,
        }
    }

    /// The model's effects after a key or a click; a failed daemon expanded
    /// again is asked again.
    fn overview_after(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        again: Option<OverviewTarget>,
        mut effects: Vec<OverviewEffect>,
    ) {
        if let Some(t) = again {
            self.overview_retry(st, Some(&t));
            effects.push(OverviewEffect::AskTree(t));
        }
        self.overview_effects(host, st, effects);
    }

    fn overview_mouse(&mut self, host: &mut dyn Host, m: &MouseInput) {
        self.mouse.pos = (m.x, m.y);
        // The strip (and a drawn caption) works as without the overview.
        if (self.strip_or_bar() || self.mouse.tab_drag.is_some()) && self.strip_mouse(host, m) {
            return;
        }
        if self.pointer != PointerShape::Default {
            self.pointer = PointerShape::Default;
            host.set_pointer(PointerShape::Default);
        }
        let right = match m.kind {
            MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Left) => false,
            MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Right) => true,
            _ => return,
        };
        let Some(index) = self.overview_row_at(m.x, m.y) else {
            return;
        };
        if right {
            // The row is selected, then its menu shows.
            self.with_overview(host, |w, host, st| {
                let effects = st.model.select_row(index);
                w.overview_effects(host, st, effects);
                if !st.closed {
                    w.overview_menu(host, st, index, (m.x, m.y));
                }
            });
            return;
        }
        let double = m.clicks >= 2;
        self.with_overview(host, |w, host, st| {
            let mut effects = st.model.select_row(index);
            let again = double.then(|| Self::failed_collapsed(st)).flatten();
            if double {
                effects.extend(st.model.key(OverviewKey::Enter));
            }
            w.overview_after(host, st, again, effects);
        });
    }

    /// The tree row under a surface point.
    fn overview_row_at(&self, x: f64, y: f64) -> Option<usize> {
        let f = self.overview_frame();
        let st = self.overview.as_ref()?;
        let left = f64::from(f.area[0]);
        let right = f64::from(f.area[0] + f.tree_cols * f.cw);
        let top = f64::from(f.y(1));
        let bottom = top + f64::from(f.list_rows * f.ch);
        if x < left || x >= right || y < top || y >= bottom {
            return None;
        }
        let line = ((y - top) / f64::from(f.ch)) as usize;
        let index = st.top + line;
        (index < st.model.rows().len()).then_some(index)
    }

    /// The wheel while the overview is open and the palette is not: the
    /// tree scrolls (`scroll_at` gives it the paced amount).
    pub(super) fn overview_scroll(&mut self, host: &mut dyn Host, s: &ScrollInput) {
        if !s.lines.is_finite() || s.lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum = (self.mouse.scroll_accum + s.lines).clamp(-1e6, 1e6);
        let lines = self.mouse.scroll_accum.trunc();
        if lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum -= lines;
        let f = self.overview_frame();
        let Some(st) = self.overview.as_mut() else {
            return;
        };
        let last = st.model.rows().len().saturating_sub(f.list_rows as usize);
        // Positive lines go up (towards the first row).
        let top = st.top as i64 - lines as i64;
        st.top = top.clamp(0, last as i64) as usize;
        host.request_redraw();
    }

    // ------------------------------------------------------------- render

    /// The overview's parts for the window's size and font.
    fn overview_frame(&self) -> Frame {
        let g = self.renderer.geometry();
        let area = self.bands().between_bars(g.surface.width, g.surface.height);
        let cw = u32::from(g.cell_width.max(1));
        let ch = u32::from(g.cell_height.max(1));
        let cols = (area[2] / cw).max(1);
        let rows = (area[3] / ch).max(1);
        let preview = cols >= MIN_COLS && rows >= MIN_ROWS;
        let tree_cols = if preview {
            (cols * 2 / 5).max(24).min(cols.saturating_sub(2))
        } else {
            cols
        };
        // Two hint lines, one in a short window, none in a tiny one; the
        // banner takes a line of its own above them.
        let hint_rows = match rows {
            10.. => 2,
            8..=9 => 1,
            _ => 0,
        };
        let banner = self.banner.is_some() && rows >= 6;
        let list_rows = rows
            .saturating_sub(1 + hint_rows + u32::from(banner))
            .max(1);
        Frame {
            area,
            cw,
            ch,
            cols,
            rows,
            tree_cols,
            preview,
            list_rows,
            hint_rows,
            banner,
        }
    }

    /// Where the preview terminal goes: its viewport, and the part of its
    /// grid drawn when it is larger than the area (its top-left part);
    /// a smaller one is centred.
    fn preview_place(f: &Frame, term: &Terminal) -> Option<(Viewport, Option<GridWindow>)> {
        if !f.preview {
            return None;
        }
        let (x, y, ac, ar) = f.preview_cells();
        if ac == 0 || ar == 0 {
            return None;
        }
        let size = term.size();
        let (tc, tr) = (u32::from(size.cols), u32::from(size.rows));
        let (c, r) = (tc.min(ac), tr.min(ar));
        let ox = (ac - c) / 2;
        let oy = (ar - r) / 2;
        let viewport = Viewport {
            rect: [x + ox * f.cw, y + oy * f.ch, c * f.cw, r * f.ch],
            padding: 0,
        };
        let window = (tc > ac || tr > ar).then(|| GridWindow {
            col: 0,
            row: 0,
            cols: u16::try_from(c).unwrap_or(u16::MAX),
            rows: u16::try_from(r).unwrap_or(u16::MAX),
        });
        Some((viewport, window))
    }

    /// Draws the overview instead of the panes (one branch of `render`).
    pub(super) fn render_overview<B: Backend>(
        &mut self,
        backend: &mut B,
        target: B::Target<'_>,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        let toast_wake = self.toast_frame(now);
        let Some(mut st) = self.overview.take() else {
            return Ok(RenderReport::default());
        };
        let f = self.overview_frame();
        st.model.set_page(f.list_rows as usize);
        // The selection stays in sight; the wheel moves the rows alone.
        let len = st.model.rows().len();
        let page = f.list_rows as usize;
        if let Some(sel) = st.model.selected_index()
            && st.placed_for != Some(sel)
        {
            if sel < st.top {
                st.top = sel;
            } else if sel >= st.top + page {
                st.top = sel + 1 - page;
            }
            st.placed_for = Some(sel);
        }
        st.top = st.top.min(len.saturating_sub(page));
        if st.fresh {
            let mut keep: Vec<ViewKey> = self.panes.keys().map(|p| ViewKey(p.0)).collect();
            keep.push(ViewKey::PRIMARY);
            self.renderer.retain_views(&keep);
            st.fresh = false;
        }
        let mut views = Vec::new();
        let mut outcome = CaptureOutcome::default();
        let ready = st
            .model
            .preview()
            .filter(|p| p.ready)
            .and_then(|p| p.source.clone());
        // The key sheet covers the preview: the preview is not drawn then.
        let help = st.model.help_open();
        if let Some((src, term)) = st.shown.as_mut()
            && !help
            && ready.as_ref() == Some(&*src)
            && let Some((viewport, window)) = Self::preview_place(&f, term)
        {
            let input = ViewInput {
                scroll_back: 0,
                selection: &[],
                preedit: None,
                banner: None,
                focused: false,
                cursor_blink_on: true,
                highlights: &[],
            };
            outcome = self
                .renderer
                .capture_view(PREVIEW, term, &input, viewport, now);
            views.push(SceneView {
                key: PREVIEW,
                viewport,
                dim: 0.0,
                window,
            });
        }
        let mut chrome = Vec::new();
        if self.strip_height_now() > 0 {
            chrome.extend(self.strip_chrome());
        }
        // The status bar stays, live; the overview is between the bands.
        chrome.extend(self.bar_items());
        chrome.extend(self.overview_items(&st, &f, !views.is_empty()));
        let mut overlay = self.toast_items();
        if let Some(p) = &self.palette {
            let area = f.area.map(|v| v as f32);
            let preedit = self.preedit.as_ref().map(|p| p.text.as_str());
            overlay.extend(p.palette.overlay(
                area,
                &self.overlay_metrics(),
                &self.overlay_style(),
                preedit,
            ));
        }
        self.overview = Some(st);
        let scene = Scene {
            views: &views,
            chrome: &chrome,
            overlay: &overlay,
            clear_outside_views: self.transparent_strip || self.glass,
        };
        let prepared = self.renderer.prepare_scene(backend.caps(), &scene);
        let result = backend.draw(&prepared.frame(), target);
        match result {
            Ok(_) => {}
            Err(BackendError::Lost) => {
                backend.reset();
                self.renderer.invalidate_gpu();
                return Err(BackendError::Lost);
            }
            Err(e) => return Err(e),
        }
        self.frames += 1;
        let wake_at = [toast_wake, outcome.wake_at].into_iter().flatten().min();
        Ok(RenderReport {
            drew: true,
            first_content: false,
            wake_at,
        })
    }

    /// The filter, the tree, the divider, the header, the preview's
    /// sentence and the hint, as chrome items.
    fn overview_items(&self, st: &OverviewState, f: &Frame, drawn: bool) -> Vec<ChromeItem> {
        let style = self.overlay_style();
        let m = self.overlay_metrics();
        let width = |s: &str| self.renderer.chrome_text_width(s) as f32;
        let (cw, ch) = (f.cw as f32, f.ch as f32);
        let mut out = Vec::new();
        let tree_w = f.tree_cols as f32 * cw;
        let area_h = f.area[3] as f32;
        out.push(rect([f.x(0), f.y(0), tree_w, area_h], style.background));
        // The filter line.
        let label_w = width(FILTER_LABEL) + cw;
        out.push(text(
            FILTER_LABEL,
            [f.x(1), f.y(0), label_w, ch],
            style.dim,
            TextAlign::Start,
            false,
        ));
        let fx = f.x(1) + label_w;
        let fw = (tree_w - label_w - 2.0 * cw).max(cw);
        let preedit = self.preedit.as_ref().map(|p| p.text.as_str());
        crate::palette::field(
            &mut out,
            [fx, f.y(0), fw, ch],
            st.model.filter(),
            preedit,
            style.foreground,
            &style,
            &m,
        );
        // The tree.
        let rows = st.model.rows();
        let selected = st.model.selected_index();
        let end = (st.top + f.list_rows as usize).min(rows.len());
        let bar = (f.cw / 4).max(2) as f32;
        let right = f.x(0) + tree_w - bar - cw / 2.0;
        for (line, i) in (st.top..end).enumerate() {
            let r = &rows[i];
            let y = f.y(1 + line as u32);
            if Some(i) == selected {
                out.push(rect([f.x(0), y, tree_w, ch], style.selected_background));
            }
            let mut x = f.x(1) + f32::from(r.depth) * 2.0 * cw;
            if r.expandable {
                let mark = if r.expanded { "\u{25be}" } else { "\u{25b8}" };
                out.push(text(
                    mark,
                    [x, y, cw, ch],
                    style.dim,
                    TextAlign::Start,
                    false,
                ));
            }
            x += 2.0 * cw;
            let color = if matches!(r.kind, NodeKind::Notice(_)) {
                style.dim
            } else {
                style.foreground
            };
            let mut put = |s: &str, color: [u8; 4], x: &mut f32| {
                if s.is_empty() || *x >= right {
                    return;
                }
                let w = width(s).min(right - *x);
                out.push(text(s, [*x, y, w, ch], color, TextAlign::Start, false));
                *x += w + 2.0 * cw;
            };
            put(&r.title, color, &mut x);
            let badges: Vec<String> = r
                .badges
                .iter()
                .map(super::overview_model::Badge::text)
                .collect();
            put(&badges.join(" \u{b7} "), style.accent, &mut x);
            put(&r.detail, style.dim, &mut x);
        }
        // Where the rows shown are among all of them.
        if rows.len() > f.list_rows as usize {
            let track = f.list_rows as f32 * ch;
            let h = (track * f.list_rows as f32 / rows.len() as f32).max(ch / 2.0);
            let y =
                f.y(1) + (track - h) * st.top as f32 / (rows.len() - f.list_rows as usize) as f32;
            out.push(rect([f.x(0) + tree_w - bar, y, bar, h], style.dim));
        }
        // The window's banner above the hint, which it never replaces.
        if f.banner
            && let Some(b) = self.banner.as_ref()
        {
            let y = f.y(f.rows - 1 - f.hint_rows);
            out.push(text(
                &b.text,
                [f.x(1), y, tree_w - 2.0 * cw, ch],
                style.foreground,
                TextAlign::Start,
                false,
            ));
        }
        let mac = cfg!(target_os = "macos");
        let lines = hint_lines(st.model.enter_does(), mac);
        for (i, line) in lines.iter().take(f.hint_rows as usize).enumerate() {
            let y = f.y(f.rows - f.hint_rows + i as u32);
            out.push(text(
                line,
                [f.x(1), y, tree_w - 2.0 * cw, ch],
                style.dim,
                TextAlign::Start,
                false,
            ));
        }
        if f.preview {
            // The divider, the header and the preview's sentence.
            let line = self.renderer.geometry().surface.scale.0.max(1.0).round();
            out.push(rect(
                [f.x(f.tree_cols) + (cw - line) / 2.0, f.y(0), line, area_h],
                style.border,
            ));
            let px = f.x(f.tree_cols + 1);
            let pw = (f.cols.saturating_sub(f.tree_cols + 1)) as f32 * cw;
            out.push(rect([px, f.y(0), pw, ch], style.background));
            if let Some(p) = st.model.preview() {
                out.push(text(
                    &p.header,
                    [px + cw, f.y(0), (pw - 2.0 * cw).max(cw), ch],
                    style.foreground,
                    TextAlign::Start,
                    true,
                ));
                if !drawn && let Some(e) = &p.error {
                    let (_, _, _, ar) = f.preview_cells();
                    out.push(text(
                        e,
                        [px + cw, f.y(1 + ar / 2), (pw - 2.0 * cw).max(cw), ch],
                        style.dim,
                        TextAlign::Center,
                        false,
                    ));
                }
            }
        }
        // The key sheet, over the preview (over the tree when there is no
        // room for a preview), last so that nothing covers it.
        if st.model.help_open() {
            self.key_sheet_items(&mut out, st, f);
        }
        out
    }

    /// The key sheet (`?`): a heading and one line per key of the
    /// overview.
    fn key_sheet_items(&self, out: &mut Vec<ChromeItem>, st: &OverviewState, f: &Frame) {
        let style = self.overlay_style();
        let (cw, ch) = (f.cw as f32, f.ch as f32);
        let (x0, cols) = if f.preview {
            (f.tree_cols + 1, f.cols.saturating_sub(f.tree_cols + 1))
        } else {
            (0, f.cols)
        };
        let x = f.x(x0);
        let w = cols as f32 * cw;
        out.push(rect([x, f.y(0), w, f.area[3] as f32], style.background));
        let mac = cfg!(target_os = "macos");
        let lines = key_sheet(st.model.enter_does(), mac);
        out.push(text(
            KEYS_HEADING,
            [x + cw, f.y(0), (w - 2.0 * cw).max(cw), ch],
            style.foreground,
            TextAlign::Start,
            true,
        ));
        for (i, line) in lines.iter().enumerate() {
            let row = 2 + i as u32;
            if row >= f.rows {
                break;
            }
            out.push(text(
                line,
                [x + cw, f.y(row), (w - 2.0 * cw).max(cw), ch],
                style.foreground,
                TextAlign::Start,
                false,
            ));
        }
    }
}

// ------------------------------------------------------------ bring here

impl TerminalWindow {
    /// Why `b` cannot be brought into this window now; `None` when it can
    /// (a window that is not a session becomes one first).
    pub(super) fn bring_refusal(&self, b: &BringTarget) -> Option<&'static str> {
        if b.dormant {
            return Some(BRING_SAVED);
        }
        if b.tmux {
            return Some(BRING_TMUX);
        }
        let Some(s) = self.session.as_ref() else {
            // The window becomes a session of this computer's daemon.
            if b.daemon != OverviewTarget::Local {
                return Some(BRING_PLAIN_REMOTE);
            }
            if self.reach.bring.waiting.is_some() {
                return Some(BRING_WAITING);
            }
            if self.reach_handing_over() {
                return Some(BRING_BUSY);
            }
            if !self.handover_possible() {
                return Some(BRING_PLAIN_CANNOT);
            }
            return None;
        };
        if s.link.guest_of().is_some() {
            return Some(BRING_GUEST);
        }
        if s.info.tmux {
            return Some(BRING_TMUX);
        }
        let Some(key) = self.overview_session() else {
            return Some(BRING_OTHER_DAEMON);
        };
        if key.daemon != b.daemon {
            return Some(BRING_OTHER_DAEMON);
        }
        if b.open_here == Some(self.id) || key.name == b.session_name {
            return Some(BRING_ALREADY);
        }
        if s.end.is_some() {
            return Some(BRING_ENDED);
        }
        let features = s.link.features();
        if features != 0 && features & crabitty_session_proto::features::MOVE_IN == 0 {
            return Some(BRING_OLDER);
        }
        if !matches!(s.info.state, ConnectionState::Connected { .. }) {
            return Some(BRING_NOT_CONNECTED);
        }
        None
    }

    /// Why a pane cannot come here as a tab of its own beyond why it
    /// cannot come at all: a session window whose daemon cannot move panes
    /// (a window that is not a session yet learns it once it is one).
    pub(super) fn as_tab_refusal(&self) -> Option<String> {
        let s = self.session.as_ref()?;
        (!s.link.pane_moves()).then(crate::session::pane_moves_older)
    }

    /// The overview's "bring here": refused with a sentence, asked first
    /// for a window that is not a session, else sent.
    pub(super) fn overview_bring(&mut self, host: &mut dyn Host, b: BringTarget) {
        if let Some(why) = self.bring_refusal(&b) {
            self.overview_says(host, why.to_owned());
            return;
        }
        if self.session.is_none() {
            let q = promote_question(&b.label);
            self.overview_ask(host, &q, OverviewAsk::Promote(b));
            return;
        }
        self.bring_send(host, b, false);
    }

    /// Asks the daemon to bring `b` in, its tab or pane selected; the
    /// answer comes as the link's `MovedIn`.
    fn bring_send(&mut self, host: &mut dyn Host, b: BringTarget, confirmed: bool) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        // A pane as a tab only to a daemon that can.
        if matches!(b.what, MoveWhat::PaneAsTab { .. }) && !s.link.pane_moves() {
            self.overview_says(host, crate::session::pane_moves_older());
            return;
        }
        match s.link.move_in(b.what, true, confirmed) {
            Ok(call) => self.reach.bring.moves.push((call, b)),
            Err(CallRefused::Unsupported) => self.overview_says(host, BRING_OLDER.to_owned()),
            Err(CallRefused::NotConnected) => {
                self.overview_says(host, BRING_NOT_CONNECTED.to_owned());
            }
        }
    }

    /// The person agreed that this window becomes a session for `b`: the
    /// hand-over starts, and `b` follows once the window shows the
    /// session.
    fn bring_promote(&mut self, host: &mut dyn Host, b: BringTarget) {
        if self.session.is_some() {
            // It became one meanwhile.
            match self.bring_refusal(&b) {
                Some(why) => self.overview_says(host, why.to_owned()),
                None => self.bring_send(host, b, false),
            }
            return;
        }
        if let Some(why) = self.bring_refusal(&b) {
            self.overview_says(host, why.to_owned());
            return;
        }
        match self.promote_for_request(host, true, None) {
            Ok(report) => {
                self.reach.bring.waiting = Some(Waiting {
                    target: b,
                    report: Some(report),
                });
                self.close_overview(host);
            }
            Err(why) => self.overview_says(host, promote_failed(&b.label, &why)),
        }
    }

    /// Once per wake: calls on threads that answered, and the bring that
    /// waits for this window to become a session. Returns whether to
    /// redraw.
    pub(super) fn bring_wake(&mut self, host: &mut dyn Host) -> bool {
        let mut redraw = false;
        for rx in std::mem::take(&mut self.reach.bring.jobs) {
            match rx.try_recv() {
                Ok(job) => {
                    self.job_done(host, job);
                    redraw = true;
                }
                Err(TryRecvError::Empty) => self.reach.bring.jobs.push(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        let report = match self.reach.bring.waiting.as_ref() {
            Some(Waiting {
                report: Some(rx), ..
            }) => Some(rx.try_recv()),
            _ => None,
        };
        match report {
            Some(Ok(HandoverReport::Session(_))) => {
                if let Some(w) = self.reach.bring.waiting.as_mut() {
                    w.report = None;
                }
            }
            Some(Ok(HandoverReport::Failed(why))) => {
                if let Some(w) = self.reach.bring.waiting.take() {
                    self.overview_says(host, promote_failed(&w.target.label, &why));
                }
                redraw = true;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                if let Some(w) = self.reach.bring.waiting.take() {
                    let why = "the hand-over ended without saying how";
                    self.overview_says(host, promote_failed(&w.target.label, why));
                }
                redraw = true;
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        redraw | self.bring_after_attach(host)
    }

    /// The bring that waited for this window to become a session goes once
    /// the window shows the session and its link is connected. Returns
    /// whether it went (or was dropped with a sentence).
    fn bring_after_attach(&mut self, host: &mut dyn Host) -> bool {
        let became = self
            .reach
            .bring
            .waiting
            .as_ref()
            .is_some_and(|w| w.report.is_none());
        let connected = self.session.as_ref().is_some_and(|s| {
            s.end.is_none() && matches!(s.info.state, ConnectionState::Connected { .. })
        });
        if !(became && connected) {
            return false;
        }
        let Some(w) = self.reach.bring.waiting.take() else {
            return false;
        };
        match self.bring_refusal(&w.target) {
            Some(why) => self.overview_says(host, why.to_owned()),
            None => self.bring_send(host, w.target, false),
        }
        true
    }

    /// The daemon's answer to a move the overview sent (`MovedIn`).
    /// Returns `false` for a call that is not the overview's (another part
    /// of the window sent it).
    pub(super) fn overview_moved_in(
        &mut self,
        host: &mut dyn Host,
        call: u32,
        outcome: MoveOutcome,
    ) -> bool {
        let Some(at) = self.reach.bring.moves.iter().position(|(c, _)| *c == call) else {
            return false;
        };
        let (_, b) = self.reach.bring.moves.remove(at);
        match outcome {
            MoveOutcome::Done {
                session,
                tabs,
                panes,
                source_ended,
                ..
            } => {
                self.close_overview(host);
                let tab = tabs.first().copied().filter(|_| tabs.len() == 1);
                let as_tab = matches!(b.what, MoveWhat::PaneAsTab { .. }) && panes.len() == 1;
                let last = tab.filter(|_| b.single_tab || as_tab).map(|tab| LastBring {
                    daemon: b.daemon.clone(),
                    into: session,
                    tab,
                    panes,
                    source: b.session,
                    source_name: b.session_name.clone(),
                    source_ended,
                    label: b.label.clone(),
                    as_tab,
                });
                let undo = last
                    .as_ref()
                    .is_some_and(|l| l.source_ended || alias_of(&l.daemon).is_ok());
                if last.is_some() {
                    self.reach.bring.last = last;
                }
                self.show_toast(host, brought(&b.label, undo), Instant::now());
            }
            MoveOutcome::NeedsConfirm(text) => {
                self.overview_ask(host, &move_question(&text), OverviewAsk::Confirm(b));
            }
            MoveOutcome::Refused { text, .. } => {
                self.overview_says(host, super::strip_controls(&text));
            }
        }
        host.request_redraw();
        true
    }

    /// This window's session was brought into `into_name` (`Merged`; the
    /// session's end follows). When a window of this process shows that
    /// session, this one closes quietly and is not brought back at the next
    /// start; otherwise it says where the session went and offers to go
    /// there.
    pub(super) fn overview_merged(&mut self, host: &mut dyn Host, into_name: &str) -> bool {
        let into = crate::notify::sanitize(into_name, super::overview_model::TITLE_CHARS);
        let mine = self.overview_session();
        // Its end is not a last shell that exited: the window stays to
        // say where the session went.
        if let Some(s) = self.session.as_mut() {
            s.auto = false;
        }
        let me = self.id;
        let shown = mine
            .as_ref()
            .is_some_and(|k| self.process.with_windows(|b| b.shows(me, &k.daemon, &into)));
        if shown {
            self.record_closed();
            self.detach_session();
            host.close(None);
            return true;
        }
        self.show_banner(merged_text(&into), BannerKind::Warning);
        let q = ConfirmRequest {
            title: "Go to the session it joined?".into(),
            detail: merged_text(&into),
            accept: "Go There".into(),
            destructive: false,
        };
        self.overview_ask(host, &q, OverviewAsk::GoThere { into });
        host.request_redraw();
        true
    }

    /// "Go there" after a merge: a window for the session that took this
    /// one's tabs, on the same daemon; this window closes.
    fn go_there(&mut self, host: &mut dyn Host, into: String) {
        let t = self
            .session
            .as_ref()
            .and_then(|s| s.target.clone())
            .unwrap_or_default();
        let w = SessionWindow {
            host: t.host,
            paired: t.paired,
            via: t.via,
            of: t.of,
            session: Some(into),
            ..SessionWindow::default()
        };
        host.request_window(WindowRequest {
            session: Some(w),
            ..WindowRequest::default()
        });
        self.record_closed();
        host.close(None);
    }

    /// Another client asked the daemon to bring this window to the front
    /// (`RaiseAsked`): the tab and pane it names (this process's ids) are
    /// shown, and the window comes forward with the asking window's
    /// activation token.
    pub(super) fn overview_raise_asked(
        &mut self,
        host: &mut dyn Host,
        token: Option<ActivationToken>,
        focus: Option<(TabId, PaneId)>,
    ) -> bool {
        self.close_overview(host);
        if let Some((tab, pane)) = focus
            && self.model.index_of(tab).is_some()
        {
            let now = Instant::now();
            let in_tab = self.model.index_of_pane(pane) == self.model.index_of(tab);
            if self.session.is_some() {
                self.session_intent(Intent::GotoTab { tab: wt(tab) }, now);
                if in_tab {
                    self.session_intent(Intent::FocusPane { pane: wp(pane) }, now);
                }
            } else {
                self.select_tab_id(host, tab);
                if in_tab {
                    self.focus_pane(host, pane);
                }
            }
        }
        host.present_window(token.as_ref().map(|t| t.0.as_str()));
        host.request_redraw();
        true
    }

    /// The window's link has attached (or attached again): the daemon
    /// learns which window of this process shows it and that it may be
    /// raised; the note it was opened with shows once; a bring that waited
    /// for the window to become a session goes.
    pub(super) fn overview_attached(&mut self, host: &mut dyn Host, now: Instant) {
        let window = self.id.0;
        let note = match self.session.as_mut() {
            Some(s) => {
                // Another account's daemon is told nothing of this
                // process; an older one cannot be told.
                let _ = s.link.client_place(window, true);
                s.target.as_mut().and_then(|t| t.note.take())
            }
            None => None,
        };
        if let Some(n) = note.as_deref().and_then(crate::launch::clean_note) {
            self.show_toast(host, n, now);
        }
        self.bring_after_attach(host);
    }

    // ------------------------------------------------------- end, rename

    /// Delete on a row: the session ends, or the pane, tab or window
    /// closes, each after its question, in the window that shows it.
    fn overview_end(&mut self, host: &mut dyn Host, st: &mut OverviewState, r: RowRef) {
        match r {
            RowRef::Session {
                daemon,
                id,
                name,
                open_here,
                programs,
                running,
                ..
            } => {
                let q = end_question(&name, programs, running);
                match open_here {
                    Some(w) if w == self.id => self.overview_ask(host, &q, OverviewAsk::EndOwn),
                    Some(w) => {
                        self.ask_other(host, st, w, FocusAsk::Close(CloseAsk::Session));
                    }
                    None if alias_of(&daemon).is_ok() => {
                        self.overview_ask(host, &q, OverviewAsk::EndById { daemon, id, name });
                    }
                    None => self.overview_says(host, END_ELSEWHERE.to_owned()),
                }
            }
            RowRef::SessionTab {
                pane, open_here, ..
            } => match (open_here, pane) {
                (Some(w), Some(p)) => self.close_in(host, st, w, CloseAsk::SessionTab(p)),
                (Some(_), None) => self.overview_says(host, PANE_GONE.to_owned()),
                (None, _) => self.overview_says(host, END_NOT_SHOWN.to_owned()),
            },
            RowRef::SessionPane {
                pane, open_here, ..
            } => match open_here {
                Some(w) => self.close_in(host, st, w, CloseAsk::SessionPane(pane)),
                None => self.overview_says(host, END_NOT_SHOWN.to_owned()),
            },
            RowRef::LocalPane { window, tab, pane } => {
                let c = if tab.is_some() {
                    CloseAsk::LocalPane(pane)
                } else {
                    CloseAsk::LocalParked(pane)
                };
                self.close_in(host, st, window, c);
            }
            RowRef::LocalTab { window, tab } => {
                self.close_in(host, st, window, CloseAsk::LocalTab(tab));
            }
            RowRef::LocalWindow { window } => self.close_in(host, st, window, CloseAsk::Window),
        }
    }

    /// Closes `c` in window `window` (this one, or another of this
    /// process, which comes forward to ask).
    fn close_in(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        window: crate::layout::WindowId,
        c: CloseAsk,
    ) {
        if window == self.id {
            if let Some(why) = self.close_asked(host, c) {
                self.overview_says(host, why);
            }
        } else {
            self.ask_other(host, st, window, FocusAsk::Close(c));
        }
    }

    /// Asks another window of this process to do `ask` and come forward;
    /// the overview closes.
    fn ask_other(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        window: crate::layout::WindowId,
        ask: FocusAsk,
    ) {
        let token = host.grant_activation();
        if self
            .process
            .with_windows(|b| b.ask_focus(window, ask, token))
        {
            st.closed = true;
        } else {
            self.overview_says(host, "That window has closed.".to_owned());
        }
    }

    /// F2 on a row: the existing rename prompt, in the window that shows
    /// what is renamed; a session no window here shows is renamed through
    /// its daemon.
    fn overview_rename(&mut self, host: &mut dyn Host, st: &mut OverviewState, r: RowRef) {
        match r {
            RowRef::Session {
                daemon,
                id,
                name,
                open_here,
                ..
            } => match open_here {
                Some(w) if w == self.id => self.open_window_name_prompt(host),
                Some(w) => self.ask_other(host, st, w, FocusAsk::Rename(RenameAsk::Window)),
                None if alias_of(&daemon).is_ok() => {
                    self.open_session_rename(
                        host,
                        SessionRename {
                            daemon,
                            id,
                            old: name,
                        },
                    );
                }
                None => self.overview_says(host, RENAME_ELSEWHERE.to_owned()),
            },
            RowRef::SessionTab {
                pane, open_here, ..
            } => match (open_here, pane) {
                (Some(w), Some(p)) => self.rename_in(host, st, w, RenameAsk::SessionTab(p)),
                (Some(_), None) => self.overview_says(host, PANE_GONE.to_owned()),
                (None, _) => self.overview_says(host, RENAME_NOT_SHOWN.to_owned()),
            },
            RowRef::LocalTab { window, tab } => {
                self.rename_in(host, st, window, RenameAsk::LocalTab(tab));
            }
            RowRef::LocalWindow { window } => {
                self.rename_in(host, st, window, RenameAsk::Window);
            }
            // The model names a pane's tab instead.
            RowRef::LocalPane { .. } | RowRef::SessionPane { .. } => {}
        }
    }

    /// Renames `r` in window `window` (this one, or another of this
    /// process, which comes forward with its prompt).
    fn rename_in(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        window: crate::layout::WindowId,
        r: RenameAsk,
    ) {
        if window == self.id {
            if let Some(why) = self.rename_asked(host, r) {
                self.overview_says(host, why);
            }
        } else {
            self.ask_other(host, st, window, FocusAsk::Rename(r));
        }
    }

    /// The name prompt for a session no window of this process shows.
    fn open_session_rename(&mut self, host: &mut dyn Host, r: SessionRename) {
        self.close_palette(host, false);
        self.palette = Some(super::PaletteState {
            palette: Palette::text_prompt(TextPrompt::WindowName { session: true }, &r.old),
            previewing: false,
        });
        self.preedit = None;
        self.reach.bring.rename = Some(r);
        host.request_redraw();
    }

    /// The window's own name prompt opens: a rename the overview's prompt
    /// was for is over.
    pub(super) fn overview_rename_dropped(&mut self) {
        self.reach.bring.rename = None;
    }

    /// The name prompt was answered: when it was the overview's for a
    /// session no window here shows, that session is renamed through its
    /// daemon and `true` is returned.
    pub(super) fn overview_rename_answered(&mut self, host: &mut dyn Host, text: &str) -> bool {
        let Some(r) = self.reach.bring.rename.take() else {
            return false;
        };
        let new = text.trim().to_owned();
        if new.is_empty() || new == r.old {
            return true;
        }
        if !super::promote::valid_name(&new) {
            self.overview_says(
                host,
                "A session name is 1 to 64 letters, digits, '.', '_' or '-'.".to_owned(),
            );
            return true;
        }
        let Ok(alias) = alias_of(&r.daemon) else {
            self.overview_says(host, RENAME_ELSEWHERE.to_owned());
            return true;
        };
        let (id, old) = (r.id, r.old);
        let spawned = self.spawn_job("overview-rename", move |c| {
            let result = c.rename_session(alias.as_deref(), id, &new);
            Job::Renamed { old, new, result }
        });
        if !spawned {
            self.overview_says(host, crate::session::OVERVIEW_UNAVAILABLE.to_owned() + ".");
        }
        true
    }

    /// Runs `f` with the session connector on a thread of its own; its
    /// answer is taken on a later wake ([`bring_wake`](Self::bring_wake)).
    /// `false`: no connector, or no thread.
    fn spawn_job(
        &mut self,
        name: &str,
        f: impl FnOnce(&dyn SessionConnector) -> Job + Send + 'static,
    ) -> bool {
        let Some(c) = connector() else {
            return false;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _ = tx.send(f(&*c));
                waker.wake();
            });
        if spawned.is_ok() {
            self.reach.bring.jobs.push(rx);
        }
        spawned.is_ok()
    }

    /// What a call on a thread came to, said.
    fn job_done(&mut self, host: &mut dyn Host, job: Job) {
        let now = Instant::now();
        match job {
            Job::Ended {
                name,
                result: Ok(()),
            } => self.show_toast(host, format!("Ended session '{name}'."), now),
            Job::Ended {
                name,
                result: Err(why),
            } => self.overview_says(
                host,
                format!(
                    "Session '{name}' could not be ended: {}",
                    sentence_lower(&why)
                ),
            ),
            Job::Renamed {
                old,
                new,
                result: Ok(()),
            } => self.show_toast(host, format!("Renamed '{old}' to '{new}'."), now),
            Job::Renamed {
                old,
                result: Err(why),
                ..
            } => self.overview_says(
                host,
                format!(
                    "Session '{old}' could not be renamed: {}",
                    sentence_lower(&why)
                ),
            ),
            Job::Undone {
                last,
                result: Ok(MoveOutcome::Done { .. }),
            } => self.show_toast(
                host,
                format!("Put '{}' back into '{}'.", last.label, last.source_name),
                now,
            ),
            Job::Undone {
                last,
                result: Ok(MoveOutcome::NeedsConfirm(text)),
            } => self.overview_ask(host, &move_question(&text), OverviewAsk::UndoConfirm(last)),
            Job::Undone {
                result: Ok(MoveOutcome::Refused { text, .. }),
                ..
            } => self.overview_says(host, super::strip_controls(&text)),
            Job::Undone {
                last,
                result: Err(why),
            } => self.overview_says(
                host,
                format!(
                    "'{}' could not be put back: {}",
                    last.label,
                    sentence_lower(&why)
                ),
            ),
        }
    }

    /// Puts the last tab brought here back: into the session it came from
    /// when that still runs, else out into a session of its own (named
    /// after the old one, as a tab moved to a new window is) with a window
    /// for it.
    fn overview_undo(&mut self, host: &mut dyn Host, confirmed: bool, last: LastBring) {
        self.reach.bring.last = None;
        if last.source_ended {
            let tab = last.panes.iter().find_map(|p| self.local_tab_of(*p));
            let broke = match (self.session.as_ref(), tab) {
                (Some(s), Some(t)) if self.model.len() > 1 => {
                    s.link.break_tab(t, &last.source_name)
                }
                _ => false,
            };
            if !broke {
                self.overview_says(host, format!("'{}' could not be put back.", last.label));
            }
            return;
        }
        let Ok(alias) = alias_of(&last.daemon) else {
            self.overview_says(host, UNDO_ELSEWHERE.to_owned());
            return;
        };
        let what = match last.panes.as_slice() {
            // A pane that came as a tab goes back as a pane.
            [pane] if last.as_tab => MoveWhat::Pane {
                session: last.into,
                pane: *pane,
                beside: None,
                axis: None,
            },
            _ => MoveWhat::Tab {
                session: last.into,
                tab: last.tab,
            },
        };
        let label = last.label.clone();
        let spawned = self.spawn_job("overview-undo", move |c| {
            let result = c.move_in(alias.as_deref(), last.source, what, confirmed);
            Job::Undone { last, result }
        });
        if !spawned {
            self.overview_says(host, format!("'{label}' could not be put back."));
        }
    }

    /// The person answered a question the overview asked; `false` for one
    /// it did not ask.
    pub(super) fn overview_prompt_answered(
        &mut self,
        host: &mut dyn Host,
        id: PromptId,
        yes: bool,
    ) -> bool {
        let Some(at) = self.reach.bring.asks.iter().position(|(p, _)| *p == id) else {
            return false;
        };
        let (_, ask) = self.reach.bring.asks.remove(at);
        if !yes {
            return true;
        }
        match ask {
            OverviewAsk::Promote(b) => self.bring_promote(host, b),
            OverviewAsk::Confirm(b) => match self.bring_refusal(&b) {
                Some(why) => self.overview_says(host, why.to_owned()),
                None => self.bring_send(host, b, true),
            },
            OverviewAsk::UndoConfirm(last) => self.overview_undo(host, true, last),
            OverviewAsk::EndOwn => self.kill_session(),
            OverviewAsk::EndById { daemon, id, name } => {
                let Ok(alias) = alias_of(&daemon) else {
                    self.overview_says(host, END_ELSEWHERE.to_owned());
                    return true;
                };
                let shown = name.clone();
                let spawned = self.spawn_job("overview-end", move |c| Job::Ended {
                    result: c.end_session(alias.as_deref(), id),
                    name,
                });
                if !spawned {
                    self.overview_says(host, format!("Session '{shown}' could not be ended."));
                }
            }
            OverviewAsk::GoThere { into } => self.go_there(host, into),
        }
        host.request_redraw();
        true
    }

    // ------------------------------------------------------------- menu

    /// The right-click menu of row `index`: each item greyed with its
    /// reason when it cannot be done.
    fn overview_menu(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        index: usize,
        at: (f64, f64),
    ) {
        let go = st.model.row_go(index);
        let bring = st.model.row_bring(index);
        let reference = st.model.row_ref(index);
        if go.is_none() && bring.is_none() && reference.is_none() {
            return;
        }
        let go_why = go.is_none().then_some(NO_GO);
        let bring_why = match &bring {
            Some(b) => self.bring_refusal(b),
            None => Some(super::overview_model::BRING_NOT_LISTED),
        };
        // A pane's row: it can come as a tab of its own too.
        let as_tab = bring.as_ref().and_then(as_tab_target);
        let as_tab_why: Option<String> = match (&as_tab, bring_why) {
            (_, Some(why)) => Some(why.to_owned()),
            (Some(_), None) => self.as_tab_refusal(),
            (None, None) => None,
        };
        let rename_why = match &reference {
            None => Some(NO_GO),
            Some(RowRef::Session {
                daemon, open_here, ..
            }) if open_here.is_none() && alias_of(daemon).is_err() => Some(RENAME_ELSEWHERE),
            Some(RowRef::SessionTab {
                open_here: None, ..
            }) => Some(RENAME_NOT_SHOWN),
            Some(RowRef::SessionPane {
                open_here: None,
                tab: Some(_),
                ..
            }) => Some(RENAME_NOT_SHOWN),
            Some(r) => super::overview_model::rename_target(r.clone()).err(),
        };
        let detach_why = match &reference {
            Some(RowRef::Session { open_here, .. }) if *open_here == Some(self.id) => None,
            _ => Some(DETACH_ONLY_HERE),
        };
        let end_why = match &reference {
            None => Some(NO_GO),
            Some(RowRef::Session {
                daemon, open_here, ..
            }) if open_here.is_none() && alias_of(daemon).is_err() => Some(END_ELSEWHERE),
            Some(
                RowRef::SessionTab {
                    open_here: None, ..
                }
                | RowRef::SessionPane {
                    open_here: None, ..
                },
            ) => Some(END_NOT_SHOWN),
            Some(_) => None,
        };
        let undo = match (&reference, &self.reach.bring.last) {
            (Some(RowRef::SessionTab { session, tab, .. }), Some(l))
                if *session == l.into && *tab == l.tab =>
            {
                Some(l.source_ended)
            }
            _ => None,
        };
        st.menu_serial += 1;
        let serial = st.menu_serial;
        let mut items = Vec::new();
        let mut tips = Vec::new();
        let mut add = |label: &str, id: &str, why: Option<&str>| {
            if let Ok(action) = ActionRef::parse(&format!("{id}:{serial}")) {
                items.push(MenuItem::Action {
                    label: label.to_owned(),
                    action,
                    chord: None,
                    enabled: why.is_none(),
                });
                tips.push(why.map(str::to_owned));
            }
        };
        add("Go There", MENU_GO, go_why);
        add("Bring Here", MENU_BRING, bring_why);
        if as_tab.is_some() {
            add("Bring Here as a Tab", MENU_BRING_TAB, as_tab_why.as_deref());
        }
        add("Rename\u{2026}", MENU_RENAME, rename_why);
        add("Detach", MENU_DETACH, detach_why);
        if let Some(ended) = undo {
            let label = if ended {
                "Move Back to a Window of Its Own"
            } else {
                "Put It Back"
            };
            add(label, MENU_UNDO, None);
        }
        items.push(MenuItem::Separator);
        tips.push(None);
        let mut add = |label: &str, id: &str, why: Option<&str>| {
            if let Ok(action) = ActionRef::parse(&format!("{id}:{serial}")) {
                items.push(MenuItem::Action {
                    label: label.to_owned(),
                    action,
                    chord: None,
                    enabled: why.is_none(),
                });
                tips.push(why.map(str::to_owned));
            }
        };
        add("End\u{2026}", MENU_END, end_why);
        st.menu = Some(MenuFor {
            serial,
            go,
            bring,
            reference,
        });
        host.show_menu_tipped(&items, &tips, at.0, at.1);
    }

    /// A native menu entry was chosen: `true` when it was one of the
    /// overview's menu (also one shown before the overview closed, which
    /// then does nothing).
    pub(super) fn overview_menu_chosen(&mut self, host: &mut dyn Host, action: &ActionRef) -> bool {
        let id = action.id();
        if ![
            MENU_GO,
            MENU_BRING,
            MENU_BRING_TAB,
            MENU_RENAME,
            MENU_DETACH,
            MENU_END,
            MENU_UNDO,
        ]
        .contains(&id)
        {
            return false;
        }
        let serial: Option<u64> = action.arg().and_then(|a| a.parse().ok());
        let id = id.to_owned();
        self.with_overview(host, |w, host, st| {
            let Some(m) = st.menu.take() else {
                return;
            };
            if Some(m.serial) != serial {
                return;
            }
            match id.as_str() {
                MENU_GO => {
                    if let Some(g) = m.go {
                        let raise = matches!(g, Target::RaiseElsewhere { .. });
                        let mut effects = vec![OverviewEffect::Go(g)];
                        if !raise {
                            effects.push(OverviewEffect::Close);
                        }
                        w.overview_effects(host, st, effects);
                    }
                }
                MENU_BRING => {
                    if let Some(b) = m.bring {
                        w.overview_bring(host, b);
                    }
                }
                MENU_BRING_TAB => {
                    if let Some(b) = m.bring.as_ref().and_then(as_tab_target) {
                        match w.as_tab_refusal() {
                            Some(why) => w.overview_says(host, why),
                            None => w.overview_bring(host, b),
                        }
                    }
                }
                MENU_RENAME => {
                    if let Some(r) = m.reference {
                        match super::overview_model::rename_target(r) {
                            Ok(r) => w.overview_rename(host, st, r),
                            Err(why) => w.overview_says(host, why.to_owned()),
                        }
                    }
                }
                MENU_DETACH => {
                    st.closed = true;
                    if let Ok(a) = ActionRef::parse("session_detach")
                        && let Err(e) = w.perform(host, &a)
                    {
                        w.overview_says(host, e.to_string());
                    }
                }
                MENU_END => {
                    if let Some(r) = m.reference {
                        w.overview_end(host, st, r);
                    }
                }
                MENU_UNDO => {
                    if let Some(last) = w.reach.bring.last.clone() {
                        st.closed = true;
                        w.overview_undo(host, false, last);
                    }
                }
                _ => {}
            }
        });
        true
    }
}
