//! The client's state machine (spec 9.3 to 9.6): it applies the link's
//! updates, turns decoded outer input into pane input, intents and client
//! actions, and composes frames. It never touches the process's terminal:
//! the event loop ([`super::run`]) feeds it bytes and writes what it
//! returns, and the tests drive it with a scripted link and an outer
//! vt-core engine.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crabitty_config::remote::StatusPosition;
use crabitty_core::calm::ProgramsHold;
use crabitty_core::keybind::Chord;
use crabitty_core::launch::control::{MOVE_FORMS, parse_move_source};
use crabitty_core::layout::{Axis, PaneId, SplitPath, TabId};
use crabitty_core::session::controls::{KickShown, KickStanding, kick_refusal, may_type};
use crabitty_core::session::{
    CONTROLS_MAX, ConnectionState, ControlMember, IntentId, Presence, Role, RosterMember,
    SessionInfoView, ViewMode,
};
use crabitty_core::session_layout::{
    CELL_PARAMS, ClientView, client_view, followed_cell, task_elapsed,
};
use crabitty_core::shown_time::{ShownZone, Zone};
use crabitty_core::status_bar::{BarInput, BarMarks, BarSpec, control_mark_text};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, MouseEvent, MouseEventKind, MouseTracking,
    NamedKey,
};

use super::Exit;
use super::actions::{self, Action, ScrollTo};
use super::bar::{self, Bar};
use super::copy::{CopyMode, CopyOutcome};
use super::history::{self, HistoryScreen, Outcome as HistoryOutcome, Switch};
use super::link::{
    Answer, AppPane, Choice, ClientLink, Cmd, EndAllEntry, EndAllReport, MoveAnswer, MoveOut,
    MoveSource, Outcome, RestoreHow, Update, ViewFacts, ViewJob, ViewLayout, lock,
};
use super::programs::{Programs, ProgramsKey};
use super::prompt::{AskKind, AskTicket, EditOutcome, LineEdit};
use super::status::{self, TabLabel};
use super::tray;
use crate::compose::{Compositor, Theme};
use crate::encode::{self, OuterColor};
use crate::input::{OuterInput, PrefixBindings, PrefixMachine, PrefixOutcome};
use crate::{
    CellRect, CursorSpot, OuterCaps, PaneView, StatusLine, StatusSegment, TrayBand, TuiScene,
};

/// How long a status-line message stays.
pub const MESSAGE_TIME: Duration = Duration::from_secs(3);

/// Wheel steps per notch, as rows or arrow keys.
pub const WHEEL_ROWS: i64 = 3;

/// Shown instead of the rename prompt on a connection that is no admin's.
pub const NOT_ADMIN_RENAME: &str = "only the owner or an admin device can rename this session";

/// What the status line says when another account's session asked a
/// question, which was declined without being shown.
pub const FOREIGN_QUESTION: &str = "a question from another account's session was declined";

/// The question when a pane or tab in which something runs is closed,
/// after the daemon's sentence about what runs.
pub const CLOSE_QUESTION: &str = "Detach or close? (d/c, Esc cancels)";

/// The prompt of `bring_here`.
pub const BRING_LABEL: &str = "Bring here (NAME, NAME:N or %ID):";

/// The word that ends every session.
pub const END_ALL_WORD: &str = "yes";

/// The prompt of a tab going to another session.
pub const MOVE_TAB_LABEL: &str = "Move tab to session (its name):";
/// The prompt of a pane going to another session.
pub const MOVE_PANE_LABEL: &str = "Move pane to session (its name):";
/// The pane is the only one of its tab.
pub const MOVE_ONLY_PANE: &str =
    "This pane is the only one in its tab, so it is a tab of its own already.";
/// Swapping the only pane of a tab.
pub const MOVE_SWAP_ALONE: &str =
    "This pane is the only one in its tab, so there is no pane to swap it with.";
/// The session has one tab.
pub const MOVE_NO_OTHER_TAB: &str = "This session has no other tab to move the pane into.";
/// A read-only attachment.
pub const MOVE_READ_ONLY: &str = "This client is attached read-only, so nothing in it can move.";
/// A tmux session.
pub const MOVE_TMUX: &str = "Tabs and panes of a tmux session cannot be moved.";
/// Another account's session.
pub const MOVE_GUEST: &str =
    "This is another account's session, so nothing can move out of it to another session.";
/// The tab number typed names no other tab.
pub const JOIN_WHICH: &str = "Type the number of another tab of this session.";
/// The pane went away before the answer.
pub const MOVE_PART_GONE: &str = "The pane to move has closed.";
/// The session named is this one.
pub const MOVE_SAME_SESSION: &str = "That is this session, so this is there already.";

/// What the client says once something moved to the session `name`.
#[must_use]
pub fn moved_to_text(name: &str) -> String {
    format!("Moved to '{}'.", status::clip(name, 64))
}

/// What the status line says when ending every session was not confirmed.
pub const END_ALL_KEPT: &str = "Nothing was ended.";

/// What the status line says when the config file changed but could not be
/// read (nothing of it is applied); the first problem follows it.
pub const CONFIG_REFUSED: &str = "Your config file has an error, so nothing changed.";

/// What a changed config file changed that the event loop acts on outside
/// the client's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reloaded {
    /// The capabilities in force before and after, when they differ: the
    /// outer terminal's modes follow ([`super::term::Restorer::change_modes`]).
    pub caps: Option<(OuterCaps, OuterCaps)>,
}

/// The client's settings (`[client]` and the keys it borrows).
#[derive(Clone, Debug, PartialEq)]
pub struct AppConfig {
    /// Prefix and keys after it.
    pub bindings: PrefixBindings,
    /// The prefix's label for the status line (`^B`).
    pub prefix_label: String,
    /// `[keybinds]` chords that work without the prefix
    /// (`client.direct_bindings`).
    pub direct: Vec<(Chord, String)>,
    /// The help text: keys after the prefix and their actions.
    pub help: Vec<(String, String)>,
    /// Status line position.
    pub status: StatusPosition,
    /// What the status line shows (`[status_bar]`, with the marks and the
    /// prefix always kept).
    pub bar: BarSpec,
    /// Copy when a mouse selection ends.
    pub copy_on_select: bool,
    /// The pane under the pointer takes the focus when the pointer moves
    /// (`client.focus_follows_mouse`); the outer terminal is then asked for
    /// every pointer move while it matters.
    pub focus_follows_mouse: bool,
    /// Ring the outer terminal's bell for a pane's bell.
    pub bell_forward: bool,
    /// Show deliveries as outer-terminal notifications.
    pub desktop_notifications: bool,
    /// Programs may set the clipboard (`clipboard.osc52_write`).
    pub osc52_write: bool,
    /// Search rules.
    pub search: crabitty_config::model::Search,
    /// Chrome colours.
    pub theme: Theme,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            bindings: PrefixBindings::defaults(),
            prefix_label: "^B".into(),
            direct: Vec::new(),
            help: crate::input::DEFAULT_PREFIX_KEYS
                .iter()
                .map(|(k, a)| ((*k).to_owned(), (*a).to_owned()))
                .collect(),
            status: StatusPosition::Bottom,
            bar: BarSpec::for_terminal_client(&crabitty_config::status_bar::StatusBar::default()),
            copy_on_select: true,
            focus_follows_mouse: false,
            bell_forward: true,
            desktop_notifications: false,
            osc52_write: true,
            search: crabitty_config::model::Search::default(),
            theme: Theme::default(),
        }
    }
}

/// `ctrl+b` → `^B`; other chords as written.
#[must_use]
pub fn prefix_label(chord: &str) -> String {
    let c = chord.trim().to_lowercase();
    match c.strip_prefix("ctrl+") {
        Some(k) if k.chars().count() == 1 => format!("^{}", k.to_uppercase()),
        _ => c,
    }
}

impl AppConfig {
    /// The client's settings from a loaded configuration; warnings for
    /// entries that do not apply (a bad prefix key is skipped, never fatal).
    #[must_use]
    pub fn from_config(c: &crabitty_config::Config, caps: &OuterCaps) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let client = &c.client;
        let mut bindings = PrefixBindings::defaults();
        if let Err(e) = bindings.set_prefix(&client.prefix) {
            warnings.push(format!("client.prefix: {e}"));
        }
        let effective = client.effective_prefix_keys();
        let mut help = Vec::new();
        for (k, a) in &client.prefix_keys {
            if let Err(e) = bindings.bind(k, a.as_str()) {
                warnings.push(format!("client.prefix_keys: {e}"));
            }
        }
        for (k, a) in &effective {
            help.push((k.clone(), a.as_str().to_owned()));
        }
        let mut direct = Vec::new();
        if client.direct_bindings {
            for (chord, action) in &c.keybinds {
                if let Ok(ch) = Chord::parse(chord)
                    && action.as_str() != "none"
                {
                    direct.push((ch, action.as_str().to_owned()));
                }
            }
        }
        let mut theme = Theme::default();
        if let Some(a) = c.colors.accent {
            theme.accent.fg = encode::rgb_at(caps.color, (a.r, a.g, a.b));
        }
        if let Some(l) = c.colors.letterbox {
            theme.letterbox.fg = encode::rgb_at(caps.color, (l.r, l.g, l.b));
        }
        let cfg = Self {
            bindings,
            prefix_label: if client.prefix_disabled() {
                String::new()
            } else {
                prefix_label(&client.prefix)
            },
            direct,
            help,
            status: client.status,
            bar: BarSpec::for_terminal_client(&c.status_bar),
            copy_on_select: client.copy_on_select,
            focus_follows_mouse: client.focus_follows_mouse,
            bell_forward: client.bell == crabitty_config::remote::Bell::Forward,
            desktop_notifications: client.desktop_notifications,
            osc52_write: c.clipboard.osc52_write == crabitty_config::model::Osc52Write::Allow,
            search: c.search.clone(),
            theme,
        };
        (cfg, warnings)
    }
}

/// What the client shows over the panes and status line, taking keys.
enum Overlay {
    /// A line prompt.
    Prompt {
        label: String,
        edit: LineEdit,
        purpose: PromptFor,
    },
    /// A yes/no question.
    Confirm { text: String, purpose: ConfirmFor },
    /// An askpass prompt during the alternate screen.
    Ask { ticket: AskTicket, edit: LineEdit },
    /// Key help in the band.
    Help,
    /// Picking a tray card.
    TrayPick { action: TrayAction },
    /// The programs that control the session (in the band).
    Programs(Box<Programs>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayAction {
    Restore(RestoreHow),
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PromptFor {
    RenameTab(TabId),
    RenameSession,
    MonitorSilence(PaneId),
    Palette,
    Job {
        pane: PaneId,
        background: bool,
    },
    /// The session picker: the daemon's sessions' names.
    Session(Vec<String>),
    /// What to bring into this session.
    Bring,
    /// The number of the tab the pane joins.
    JoinTab(PaneId),
    /// The session a tab or a pane goes to.
    MoveTo(MoveOut),
    /// The word that ends every session listed in the label.
    EndAll,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfirmFor {
    Intent(Cmd),
    Plugin {
        id: u64,
        always: bool,
    },
    /// The daemon asks before bringing this here (the source and the text
    /// it was typed as).
    Bring(MoveSource, String),
    /// The daemon asks before moving this to the session named.
    MoveTo(MoveOut, String),
    /// A pane or tab in which something runs: leave it running as a
    /// session of its own, or close it.
    Close {
        close: Cmd,
        detach: Leaving,
    },
}

/// What leaves as a session of its own when the person answers "detach"
/// to the close question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaving {
    Pane(PaneId),
    Tab(TabId),
}

/// Where ending every session stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum EndAll {
    /// Nothing asked.
    #[default]
    Idle,
    /// The list was asked for.
    Listing,
    /// The list is shown and the word is awaited.
    Asked,
    /// The sessions are being ended; how the client would have left
    /// meanwhile (its own session ending, the link closing) waits for the
    /// report.
    Ending(Option<Exit>),
}

/// Where things were drawn last, for mouse hit tests.
#[derive(Clone, Debug, Default)]
struct Geometry {
    status_row: Option<u16>,
    tray_top: u16,
    tray_cards: Vec<usize>,
    /// The session's area on the outer screen.
    area: CellRect,
    view: ClientView,
    /// Visible panes in session cells.
    panes: Vec<(PaneId, CellRect)>,
    /// Dividers in session cells, with their split paths.
    dividers: Vec<(SplitPath, CellRect)>,
    tab_hits: Vec<(u16, u16, usize)>,
}

impl Geometry {
    /// Outer cell → session cell, if inside the shown part.
    fn to_session(&self, col: u16, row: u16) -> Option<(u16, u16)> {
        let a = self.area;
        if col < a.x
            || row < a.y
            || col >= a.x + self.view.shown.cols
            || row >= a.y + self.view.shown.rows
        {
            return None;
        }
        Some((
            col - a.x + self.view.origin.0,
            row - a.y + self.view.origin.1,
        ))
    }

    fn pane_at(&self, x: u16, y: u16) -> Option<(PaneId, CellRect)> {
        self.panes.iter().copied().find(|(_, r)| inside(*r, x, y))
    }

    fn divider_at(&self, x: u16, y: u16) -> Option<SplitPath> {
        self.dividers
            .iter()
            .find(|(_, r)| inside(*r, x, y))
            .map(|(p, _)| p.clone())
    }
}

fn inside(r: CellRect, x: u16, y: u16) -> bool {
    x >= r.x && y >= r.y && x < r.x.saturating_add(r.cols) && y < r.y.saturating_add(r.rows)
}

/// A divider being dragged.
#[derive(Clone, Debug)]
struct Drag {
    tab: TabId,
    path: SplitPath,
    axis: Axis,
}

/// A mouse selection that entered copy mode.
#[derive(Clone, Copy, Debug)]
struct MouseSelect {
    pane: PaneId,
    moved: bool,
}

/// How long a focus change the pointer asked for is waited for before the
/// pointer may ask for the same pane again.
pub const POINTER_FOCUS_WAIT: Duration = Duration::from_secs(1);

/// How far (in cells, the larger of the column and row distance) the
/// pointer travels from where it rested before it takes the focus again
/// after a focus change that did not come from it.
pub const POINTER_REST_CELLS: u16 = 2;

/// Focus that follows the pointer (`client.focus_follows_mouse`), and the
/// guard that keeps a pointer that did not move from undoing a focus
/// change made by a key or a command.
#[derive(Clone, Debug, Default)]
struct PointerFocus {
    /// The outer cell of the last pointer event; none before the first
    /// one and after the outer terminal lost the focus (the next event
    /// only places the pointer).
    last: Option<(u16, u16)>,
    /// This event is in another cell than the last one.
    moved: bool,
    /// The focus as the pointer last saw it.
    seen: Option<PaneId>,
    /// The pane the pointer gave the focus to, until the focus is seen
    /// there: that change is the pointer's own.
    made: Option<PaneId>,
    /// Where the pointer rested when the focus changed without it; while
    /// set, the pointer takes the focus only after it travelled
    /// [`POINTER_REST_CELLS`] from there.
    rest: Option<(u16, u16)>,
    /// The focus change the pointer asked for and waits for: the pane, its
    /// intent and when it was sent.
    asked: Option<(PaneId, IntentId, Instant)>,
    /// The pointer's intents whose answer is still to come, with their
    /// panes: a refusal of one says nothing.
    quiet: VecDeque<(IntentId, PaneId)>,
}

/// At most this many of the pointer's intents are remembered as quiet.
const QUIET_INTENTS: usize = 16;

impl PointerFocus {
    /// Notes a pointer event at `cell` while the focus is `focus`: the
    /// lazy check that a focus change without the pointer leaves it at
    /// rest, and how far it moved.
    fn note(&mut self, cell: (u16, u16), focus: Option<PaneId>, now: Instant) {
        if self
            .asked
            .is_some_and(|(_, _, at)| now.saturating_duration_since(at) >= POINTER_FOCUS_WAIT)
        {
            // Not given in time: the pointer may ask again.
            self.asked = None;
            self.made = None;
        }
        if focus != self.seen {
            if focus.is_some() && focus == self.made {
                // The pointer's own change arrived.
                self.made = None;
                self.seen = focus;
            } else if self.asked.is_none() {
                // A key, a command or another client moved the focus: the
                // pointer rests where it was until it really travels.
                if self.seen.is_some() {
                    self.rest = self.last;
                }
                self.seen = focus;
                // A later change to the pane the pointer once asked for is
                // not the pointer's.
                self.made = None;
            }
        }
        if self
            .rest
            .is_some_and(|r| cells_apart(r, cell) >= POINTER_REST_CELLS)
        {
            self.rest = None;
        }
        self.moved = self.last.is_some_and(|l| l != cell);
        self.last = Some(cell);
    }

    /// The answer to intent `id` came (`refused`: it was not applied):
    /// whether it was the pointer's, whose refusal says nothing.
    fn answered(&mut self, id: IntentId, refused: bool) -> bool {
        if self.asked.is_some_and(|(_, asked, _)| asked == id) {
            self.asked = None;
        }
        let Some(i) = self.quiet.iter().position(|(q, _)| *q == id) else {
            return false;
        };
        if let Some((_, pane)) = self.quiet.remove(i)
            && refused
            && self.made == Some(pane)
        {
            // The focus stays where it is: a later change to that pane
            // is not the pointer's.
            self.made = None;
        }
        true
    }
}

/// The larger of the column and row distance between two cells.
fn cells_apart(a: (u16, u16), b: (u16, u16)) -> u16 {
    a.0.abs_diff(b.0).max(a.1.abs_diff(b.1))
}

fn is_wheel(button: Option<MouseButton>) -> bool {
    matches!(
        button,
        Some(
            MouseButton::WheelUp
                | MouseButton::WheelDown
                | MouseButton::WheelLeft
                | MouseButton::WheelRight
        )
    )
}

/// The in-terminal client.
pub struct App {
    cfg: AppConfig,
    link: Box<dyn ClientLink>,
    caps: OuterCaps,
    /// What the probe found, before `[client.caps]` forced anything: a
    /// changed config file forces again from these.
    detected: OuterCaps,
    size: (u16, u16),
    comp: Compositor,
    prefix: PrefixMachine,
    layout: Option<ViewLayout>,
    facts: HashMap<PaneId, ViewFacts>,
    clock: (u64, Instant),
    panes: HashMap<PaneId, Box<dyn AppPane>>,
    jobs: HashMap<PaneId, Vec<ViewJob>>,
    previews: HashMap<PaneId, Vec<String>>,
    session_size: Option<(u16, u16)>,
    info: SessionInfoView,
    copy: Option<CopyMode>,
    overlay: Option<Overlay>,
    queue: VecDeque<Overlay>,
    tray_open: bool,
    tray_sel: usize,
    message: Option<(String, Instant)>,
    pending: HashMap<IntentId, Cmd>,
    origin: (u16, u16),
    title: String,
    reported: Option<(u16, u16, (u16, u16))>,
    presence: Option<Presence>,
    exit: Option<Exit>,
    any_motion: bool,
    /// An independent view's own tab and focused pane (spec 5.5).
    indep: Option<(TabId, PaneId)>,
    focused: bool,
    last_input: Instant,
    geo: Geometry,
    drag: Option<Drag>,
    mouse_select: Option<MouseSelect>,
    /// A press forwarded to a program: its motion and release go to this
    /// pane wherever the pointer is.
    program_press: Option<PaneId>,
    /// Focus that follows the pointer.
    pointer: PointerFocus,
    extra: Vec<u8>,
    detached: bool,
    /// Who is attached to the session, as the daemon last said.
    roster: Vec<RosterMember>,
    /// The programs that control the session, as the daemon last said.
    /// Never counted as clients.
    controls: Vec<ControlMember>,
    /// The programs mark, held for `crabitty_core::calm::HOLD` after the
    /// last program left (a program that reads a pane for a moment every
    /// few seconds is one steady mark).
    controls_hold: ProgramsHold,
    /// What to say on leaving when the owner of another account's session
    /// ended this client's access.
    farewell: Option<String>,
    /// The link said a window with this session would appear in front of
    /// the user: the key for it is shown and works.
    window_offered: bool,
    /// A window was asked for and the answer is not in yet.
    window_opening: bool,
    redraw_requested: bool,
    last_render: Instant,
    /// The status line's figures, times and commands.
    bar: Bar,
    /// A bring-here on its way: the source and the text it was typed as.
    bringing: Option<(MoveSource, String)>,
    /// A move to another session on its way: what and where.
    moving: Option<(MoveOut, String)>,
    /// Ending every session.
    end_all: EndAll,
    /// The home folder a pane's folder is shown under as `~`: this
    /// machine's, for a session of this machine's daemon reached directly;
    /// none for a session over SSH or of another account.
    home: Option<String>,
    /// The History screen, while it is open (it covers the panes).
    history: Option<HistoryScreen>,
    /// Where the History screen drew last: its display terminal, and the
    /// switches on the status line (`start..end` columns).
    history_geo: Option<(CellRect, Vec<SwitchHit>)>,
}

/// A switch of the History screen on the status line: its columns
/// (`start..end`) and which switch it is.
type SwitchHit = (u16, u16, Switch);

/// One step of the client's output: what to write to the outer terminal.
impl App {
    /// A client over `link` for an outer terminal of `size` with `caps`.
    #[must_use]
    pub fn new(
        cfg: AppConfig,
        link: Box<dyn ClientLink>,
        caps: OuterCaps,
        size: (u16, u16),
        now: Instant,
    ) -> Self {
        let mut comp = Compositor::default();
        comp.set_theme(cfg.theme);
        let prefix = PrefixMachine::new(cfg.bindings.clone());
        let info = link.info();
        let mut bar = Bar::new(cfg.bar.clone(), Zone::try_local_shared());
        let home = (info.alias.is_none() && link.guest_of().is_none())
            .then(status::home_folder)
            .flatten();
        // Only a line that is shown asks for figures or runs commands; a
        // read-only attachment and another account's session run none.
        if cfg.status != StatusPosition::Off {
            let may_run = info.role != Role::ReadOnly && link.guest_of().is_none();
            bar.start(link.as_ref(), may_run, now);
        }
        // Only a terminal that says it is this product can show the
        // session in a window of its own; the link checks the rest.
        if caps
            .version
            .as_deref()
            .is_some_and(crate::caps::names_this_product)
        {
            link.window_offer();
        }
        Self {
            cfg,
            link,
            detected: caps.clone(),
            caps,
            size,
            comp,
            prefix,
            layout: None,
            facts: HashMap::new(),
            clock: (0, now),
            panes: HashMap::new(),
            jobs: HashMap::new(),
            previews: HashMap::new(),
            session_size: None,
            info,
            copy: None,
            overlay: None,
            queue: VecDeque::new(),
            tray_open: false,
            tray_sel: 0,
            message: None,
            pending: HashMap::new(),
            origin: (0, 0),
            title: String::new(),
            reported: None,
            presence: None,
            exit: None,
            any_motion: false,
            indep: None,
            focused: true,
            last_input: now,
            geo: Geometry::default(),
            drag: None,
            mouse_select: None,
            program_press: None,
            pointer: PointerFocus::default(),
            extra: Vec::new(),
            detached: false,
            roster: Vec::new(),
            controls: Vec::new(),
            controls_hold: ProgramsHold::new(),
            farewell: None,
            window_offered: false,
            window_opening: false,
            redraw_requested: false,
            last_render: now,
            bar,
            bringing: None,
            moving: None,
            end_all: EndAll::Idle,
            home,
            history: None,
            history_geo: None,
        }
    }

    /// The History screen is open.
    #[must_use]
    pub fn history_open(&self) -> bool {
        self.history.is_some()
    }

    /// The History screen, while it is open (tests).
    #[must_use]
    pub fn history_screen(&self) -> Option<&HistoryScreen> {
        self.history.as_ref()
    }

    /// The History screen's rectangles in an outer terminal of the current
    /// size: its two lines, its display terminal, and the status row
    /// (the status line's, or the area's last row when the status line is
    /// off).
    fn history_rects(&self, g: &Geometry) -> (CellRect, CellRect, u16) {
        let area = g.area;
        let (status_row, rows) = match g.status_row {
            Some(r) => (r, area.rows),
            None => (
                area.y + area.rows.saturating_sub(1),
                area.rows.saturating_sub(1),
            ),
        };
        let head = history::HEADER_ROWS.min(rows);
        let header = CellRect {
            x: area.x,
            y: area.y,
            cols: area.cols,
            rows: head,
        };
        let display = CellRect {
            x: area.x,
            y: area.y + head,
            cols: area.cols,
            rows: rows.saturating_sub(head).max(1),
        };
        (header, display, status_row)
    }

    /// `history`: opens the screen, or closes it when it is open. Only the
    /// owner's own read-write attachment reads the audit log; the daemon
    /// refuses the rest anyway, so the client does not offer it.
    fn toggle_history(&mut self, now: Instant) {
        if self.history.take().is_some() {
            self.history_geo = None;
            return;
        }
        if self.link.guest_of().is_some() || !self.link.admin() || self.info.role == Role::ReadOnly
        {
            self.say(history::NOT_OWNER, now);
            return;
        }
        match self.link.history() {
            Ok(reader) => {
                let g = self.geometry(0);
                let (_, display, _) = self.history_rects(&g);
                // Copy mode of a pane ends: the panes are covered.
                self.copy = None;
                self.mouse_select = None;
                self.drag = None;
                self.program_press = None;
                self.history = Some(HistoryScreen::open(
                    reader,
                    ShownZone::machine(),
                    display.cols,
                    display.rows,
                    self.cfg.search.clone(),
                ));
            }
            Err(why) => self.say(status::clip(&why, 200), now),
        }
    }

    /// What the History screen's key or click did.
    fn history_outcome(&mut self, o: HistoryOutcome, now: Instant) {
        match o {
            HistoryOutcome::Stay => {}
            HistoryOutcome::Close => {
                self.history = None;
                self.history_geo = None;
            }
            HistoryOutcome::Copy(text) => self.copy_text(&text, now),
        }
    }

    /// What wakes the event loop when a command of the status line has
    /// finished on this machine.
    pub fn set_waker(&mut self, waker: std::sync::Arc<dyn crabitty_core::Waker>) {
        self.bar.set_waker(waker);
    }

    /// The status line's figures and commands (tests).
    #[must_use]
    pub fn bar(&self) -> &Bar {
        &self.bar
    }

    /// What the probe found before `[client.caps]` forced anything; a
    /// changed config file forces again from these. Without this call the
    /// capabilities given to [`App::new`] count as found.
    pub fn set_detected_caps(&mut self, caps: OuterCaps) {
        self.detected = caps;
    }

    /// The client's settings in force (tests).
    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.cfg
    }

    /// The config file changed while attached: applies again everything
    /// the client took from it when it started (see
    /// [`super::reload::FOLLOWED`]): the forced capabilities, the prefix
    /// and the keys after it, the direct bindings, the status line's place
    /// and lists, copy on select, the bell, notifications, clipboard
    /// writes, search and the chrome colours. Returns what the event loop
    /// must change on the outer terminal, and warnings about entries that
    /// were skipped (as at the start).
    pub fn reload(&mut self, c: &crabitty_config::Config, now: Instant) -> (Reloaded, Vec<String>) {
        let mut out = Reloaded::default();
        let mut caps = self.detected.clone();
        super::run::caps_overrides(&c.client.caps).apply(&mut caps);
        if caps != self.caps {
            out.caps = Some((self.caps.clone(), caps.clone()));
            self.caps = caps;
            // Colours, links and images are written again for the new
            // capabilities: images go and come back as the terminal can
            // show them, or as placeholders.
            self.invalidate();
        }
        let (cfg, warnings) = AppConfig::from_config(c, &self.caps);
        if cfg == self.cfg {
            return (out, warnings);
        }
        self.prefix.set_bindings(cfg.bindings.clone());
        self.comp.set_theme(cfg.theme);
        if let Some(copy) = &mut self.copy {
            copy.set_rules(&cfg.search);
        }
        let shown = |s: StatusPosition| s != StatusPosition::Off;
        let bar_changed = cfg.bar != self.cfg.bar || shown(cfg.status) != shown(self.cfg.status);
        if cfg.status != self.cfg.status {
            // The panes' area moves: the next frame is drawn whole, and the
            // new area is reported with it.
            self.invalidate();
        }
        self.cfg = cfg;
        if bar_changed {
            self.bar.stop(self.link.as_ref());
            let renewed = self.bar.renewed(self.cfg.bar.clone());
            self.bar = renewed;
            if shown(self.cfg.status) && !self.detached && self.exit.is_none() {
                let may_run = self.info.role != Role::ReadOnly && self.link.guest_of().is_none();
                self.bar.start(self.link.as_ref(), may_run, now);
            }
        }
        (out, warnings)
    }

    /// The config file could not be read: the settings in force stay, and
    /// the status line says so for a moment, with the first problem.
    pub fn config_refused(&mut self, first: Option<&crabitty_config::Diagnostic>, now: Instant) {
        let lead = CONFIG_REFUSED.trim_end_matches('.');
        let text = match first {
            Some(d) if d.line > 0 => format!("{lead}: line {}: {}", d.line, d.message),
            Some(d) => format!("{lead}: {}", d.message),
            None => CONFIG_REFUSED.to_owned(),
        };
        self.notice(&text, now);
    }

    /// Leaves the session: the figures are no longer asked for, and the
    /// link detaches (the session lives on).
    fn leave(&mut self) {
        // The History screen's reading ends with the attachment.
        self.history = None;
        self.history_geo = None;
        self.bar.stop(self.link.as_ref());
        self.detached = true;
        self.link.detach();
    }

    /// Why the client should stop, once it should.
    #[must_use]
    pub fn exit(&self) -> Option<&Exit> {
        self.exit.as_ref()
    }

    /// The outer terminal's capabilities.
    #[must_use]
    pub fn caps(&self) -> &OuterCaps {
        &self.caps
    }

    /// The user asked for a redraw (`prefix r`): the event loop re-reads
    /// the outer size. Cleared by reading it.
    pub fn take_redraw_request(&mut self) -> bool {
        std::mem::take(&mut self.redraw_requested)
    }

    /// The link (tests).
    #[must_use]
    pub fn link(&self) -> &dyn ClientLink {
        self.link.as_ref()
    }

    /// The prefix is armed.
    #[must_use]
    pub fn prefix_armed(&self) -> bool {
        self.prefix.armed()
    }

    /// Copy mode is on.
    #[must_use]
    pub fn in_copy_mode(&self) -> bool {
        self.copy.is_some()
    }

    /// The tray band is shown.
    #[must_use]
    pub fn tray_shown(&self) -> bool {
        self.tray_open || matches!(self.overlay, Some(Overlay::TrayPick { .. }))
    }

    /// The outer terminal changed size.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        if (cols, rows) != self.size {
            self.size = (cols, rows);
            self.comp.invalidate();
        }
    }

    /// The outer terminal's size.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    fn say(&mut self, m: impl Into<String>, now: Instant) {
        self.message = Some((m.into(), now));
    }

    /// Shows a message in the status line for a few seconds.
    pub fn notice(&mut self, m: &str, now: Instant) {
        self.say(status::clip(m, 200), now);
    }

    /// Ends the attachment if the user did not detach (the client is
    /// stopping for another reason); the session lives on.
    pub fn shutdown(&mut self) {
        if !self.detached {
            self.leave();
        } else {
            self.bar.stop(self.link.as_ref());
        }
    }

    /// Whether a key typed now has a pane to go to: the session's layout
    /// and the engine of its focused pane are here.
    pub(super) fn ready_for_keys(&self) -> bool {
        self.focused_pane()
            .is_some_and(|p| self.panes.contains_key(&p))
    }

    fn focused_pane(&self) -> Option<PaneId> {
        self.layout.as_ref().and_then(ViewLayout::focused)
    }

    fn active_tab(&self) -> Option<TabId> {
        self.layout
            .as_ref()
            .and_then(ViewLayout::active_tab)
            .map(|t| t.id)
    }

    fn send(&mut self, c: Cmd) {
        if self.independent_nav(&c) {
            return;
        }
        let confirmable = matches!(
            c,
            Cmd::ClosePane {
                confirmed: false,
                ..
            } | Cmd::CloseTab {
                confirmed: false,
                ..
            }
        );
        let id = self.link.send(c.clone());
        if confirmable {
            self.pending.insert(id, c);
        }
    }

    /// In an independent view (spec 5.5) navigation is this client's own:
    /// the tab and focus change here and are reported with
    /// `independent_focus`, never as session intents (the daemon refuses
    /// those for an independent client). `false`: not a navigation, or a
    /// following view.
    fn independent_nav(&mut self, c: &Cmd) -> bool {
        if self.info.view != ViewMode::Independent {
            return false;
        }
        let session = self.session_size.unwrap_or(self.size);
        let Some(l) = self.layout.as_mut() else {
            return matches!(
                c,
                Cmd::GotoTab { .. }
                    | Cmd::FocusPane { .. }
                    | Cmd::CyclePane { .. }
                    | Cmd::FocusDirection { .. }
            );
        };
        match c {
            Cmd::GotoTab { tab } => match l.tabs.iter().position(|t| t.id == *tab) {
                Some(i) => l.active = i,
                None => return true,
            },
            Cmd::FocusPane { pane } => match l.tabs.iter().position(|t| t.tree.contains(*pane)) {
                Some(i) => {
                    l.active = i;
                    let _ = l.tabs[i].tree.focus(*pane);
                }
                None => return true,
            },
            Cmd::CyclePane { forward } => {
                if let Some(t) = l.tabs.get_mut(l.active) {
                    t.tree.focus_cycle(*forward);
                }
            }
            Cmd::FocusDirection { dir } => {
                if let Some(t) = l.tabs.get_mut(l.active) {
                    let bounds = [0, 0, u32::from(session.0), u32::from(session.1)];
                    let geo = t.tree.layout(bounds, &CELL_PARAMS);
                    let _ = t.tree.focus_direction(*dir, &geo);
                }
            }
            _ => return false,
        }
        if let Some(t) = l.active_tab() {
            let (tab, pane) = (t.id, t.tree.focused());
            self.indep = Some((tab, pane));
            self.link.independent_focus(tab, pane);
        }
        true
    }

    /// Keeps an independent view's own tab and focus across the session's
    /// layout updates (while they still exist).
    fn keep_independent_focus(&mut self) {
        if self.info.view != ViewMode::Independent {
            self.indep = None;
            return;
        }
        let (Some((tab, pane)), Some(l)) = (self.indep, self.layout.as_mut()) else {
            return;
        };
        match l.tabs.iter().position(|t| t.id == tab) {
            Some(i) => {
                l.active = i;
                let _ = l.tabs[i].tree.focus(pane);
            }
            None => self.indep = None,
        }
    }

    /// The session's name: the layout's (current after a rename), else the
    /// link's.
    fn session_name(&self) -> String {
        self.layout
            .as_ref()
            .map(|l| l.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.info.name.clone())
    }

    // ------------------------------------------------------------ updates

    /// Applies everything the link reported.
    pub fn poll_link(&mut self, now: Instant) {
        for u in self.link.take_updates() {
            self.apply(u, now);
        }
        self.poll_history(now);
        self.bar.poll();
        self.info = self.link.info();
        let mut bell = false;
        for p in self.panes.values() {
            bell |= p.take_bell();
        }
        if bell && self.cfg.bell_forward {
            encode::bell(&mut self.extra);
        }
    }

    /// What the History screen's reader sent.
    fn poll_history(&mut self, now: Instant) {
        let Some(h) = &mut self.history else {
            return;
        };
        match h.poll(now) {
            Ok(false) => {}
            Ok(true) => {
                self.history = None;
                self.history_geo = None;
            }
            Err(why) => {
                self.history = None;
                self.history_geo = None;
                self.say(status::clip(&why, 200), now);
            }
        }
    }

    fn apply(&mut self, u: Update, now: Instant) {
        match u {
            Update::Layout {
                layout,
                facts,
                daemon_now_ms,
                received,
            } => {
                self.facts = facts.into_iter().collect();
                self.clock = (daemon_now_ms, received);
                let n = layout.tray.len();
                self.tray_sel = self.tray_sel.min(n.saturating_sub(1));
                if let Some(c) = &self.copy
                    && !layout.tabs.iter().any(|t| t.tree.contains(c.pane))
                {
                    self.copy = None;
                }
                self.layout = Some(layout);
                self.keep_independent_focus();
                // The focus the pointer asked for is in this document, or
                // was not given.
                self.pointer.asked = None;
            }
            Update::PaneAdded { pane, handle } => {
                self.panes.insert(pane, handle);
            }
            Update::PaneGone { pane } => {
                self.panes.remove(&pane);
                if self.copy.as_ref().is_some_and(|c| c.pane == pane) {
                    self.copy = None;
                }
                if self.mouse_select.is_some_and(|ms| ms.pane == pane) {
                    self.mouse_select = None;
                }
                if self.program_press == Some(pane) {
                    self.program_press = None;
                }
            }
            Update::Size { cols, rows } => self.session_size = Some((cols, rows)),
            Update::Meta { pane, jobs } => {
                self.jobs.insert(pane, jobs);
            }
            Update::TrayPreview { pane, lines } => {
                self.previews.insert(pane, lines);
            }
            Update::IntentResult { id, outcome } => {
                let cmd = self.pending.remove(&id);
                // A focus change the pointer asked for that is refused says
                // nothing: the pointer only passed by.
                let refused = matches!(
                    outcome,
                    Outcome::Forbidden | Outcome::Limited | Outcome::Failed(_)
                );
                if self.pointer.answered(id, refused) && refused {
                    return;
                }
                match outcome {
                    Outcome::Applied | Outcome::Stale => {}
                    Outcome::NeedsConfirm(text) => {
                        if let Some(c) = cmd {
                            // Something runs in the pane or tab: it may
                            // leave as a session of its own and keep
                            // running, or close.
                            let (close, detach) = match c {
                                Cmd::ClosePane { pane, .. } => (
                                    Cmd::ClosePane {
                                        pane,
                                        confirmed: true,
                                    },
                                    Some(Leaving::Pane(pane)),
                                ),
                                Cmd::CloseTab { tab, .. } => (
                                    Cmd::CloseTab {
                                        tab,
                                        confirmed: true,
                                    },
                                    Some(Leaving::Tab(tab)),
                                ),
                                other => (other, None),
                            };
                            let text = status::clip(&text, 200);
                            self.push_overlay(match detach {
                                Some(detach) => Overlay::Confirm {
                                    text: format!("{text} {CLOSE_QUESTION}"),
                                    purpose: ConfirmFor::Close { close, detach },
                                },
                                None => Overlay::Confirm {
                                    text: format!("{text} Close anyway? (y/n)"),
                                    purpose: ConfirmFor::Intent(close),
                                },
                            });
                        }
                    }
                    Outcome::Forbidden => self.say("not allowed: attached read-only", now),
                    Outcome::Limited => self.say("too many changes at once; try again", now),
                    Outcome::Failed(m) => self.say(status::clip(&m, 200), now),
                }
            }
            Update::Notify { title, body } => {
                // Another account's session: never the outer terminal's
                // notification, only this client's own status line.
                let shown = self.link.guest_of().is_none()
                    && self.cfg.desktop_notifications
                    && encode::notify(&self.caps, &title, &body, &mut self.extra);
                if !shown {
                    self.say(
                        format!("{}: {}", status::clip(&title, 60), status::clip(&body, 120)),
                        now,
                    );
                }
            }
            Update::ClipboardWrite {
                pane,
                primary,
                data,
            } => {
                let _ = pane;
                // Another account's session never reaches this account's
                // clipboard.
                if primary || !self.cfg.osc52_write || self.link.guest_of().is_some() {
                    return;
                }
                if !encode::clipboard_write(&self.caps, &data, &mut self.extra) {
                    self.say("a program set the clipboard: clipboard unavailable", now);
                }
            }
            Update::ClipboardRead { id, pane } => {
                // The client has no access to the outer clipboard (it would
                // have to pass a query through): every read is refused, and
                // the user is told (threat model 9 item 7).
                self.link.answer(Answer::Clipboard { id, data: None });
                self.say(
                    format!(
                        "pane {} asked to read the clipboard: refused (not available here)",
                        pane.0
                    ),
                    now,
                );
            }
            Update::Confirm { id, .. } if self.link.guest_of().is_some() => {
                // A question another account's service asks is never put
                // to this account's user: declined at once.
                self.link.answer(Answer::Confirm {
                    id,
                    choice: Choice::Decline,
                });
                self.say(FOREIGN_QUESTION, now);
            }
            Update::Confirm {
                id,
                title,
                detail,
                always,
            } => {
                let mut text = status::clip(&title, 80);
                if !detail.is_empty() {
                    text.push_str(": ");
                    text.push_str(&status::clip(&detail, 200));
                }
                text.push_str(if always { " (y/n/a)" } else { " (y/n)" });
                self.push_overlay(Overlay::Confirm {
                    text,
                    purpose: ConfirmFor::Plugin { id, always },
                });
            }
            Update::Connection(state) => {
                if let ConnectionState::Closed(text) = &state
                    && self.exit.is_none()
                {
                    let exit = if self.detached {
                        self.farewell.take().map_or(Exit::Detached, Exit::Removed)
                    } else {
                        Exit::Closed(status::clip(text, 200))
                    };
                    self.leave_with(exit);
                }
                self.info.state = state;
            }
            Update::Detached { by_other } => {
                // The link closes next; that close is a detach (exit 0).
                self.detached = true;
                if by_other && let Some(owner) = self.link.guest_of() {
                    self.farewell = Some(status::removed_text(&owner));
                }
            }
            Update::Roster(members) => self.roster = members,
            // The programs that control the session; another account's
            // session shows none (the daemon sends a guest no list).
            Update::Controls(mut list) => {
                if self.link.guest_of().is_none() {
                    list.truncate(CONTROLS_MAX);
                    self.controls = list;
                    self.controls_hold.observe(
                        now,
                        self.controls.len(),
                        self.controls.iter().any(may_type),
                    );
                    let open = self.overlay.iter_mut().chain(self.queue.iter_mut());
                    for o in open {
                        if let Overlay::Programs(p) = o {
                            p.list_changed();
                        }
                    }
                }
            }
            // Believed on the daemon's answer only.
            Update::ControlKicked { outcome, .. } => match kick_refusal(
                &outcome,
                KickStanding {
                    read_only: self.info.role == Role::ReadOnly,
                    admin: self.link.admin(),
                },
                KickShown::Line,
            ) {
                None => self.say("the program was disconnected", now),
                Some(sentence) => self.say(sentence, now),
            },
            Update::Ended(code) => {
                if let EndAll::Ending(held) = &mut self.end_all {
                    // Its own session ended with the others: the report
                    // says so when it comes.
                    *held = Some(Exit::SessionEnded(code));
                } else if self.exit.is_none() || matches!(self.exit, Some(Exit::Closed(_))) {
                    self.exit = Some(Exit::SessionEnded(code));
                }
            }
            Update::Sessions(names) => {
                let current = self.info.name.clone();
                let names: Vec<String> = names
                    .into_iter()
                    .map(|n| status::clip(&n, 64))
                    .filter(|n| *n != current)
                    .take(64)
                    .collect();
                if names.is_empty() {
                    self.say("no other sessions", now);
                } else {
                    let list = names.join(", ");
                    self.push_overlay(Overlay::Prompt {
                        label: format!("session ({}):", status::clip(&list, 120)),
                        edit: LineEdit::new("", false),
                        purpose: PromptFor::Session(names),
                    });
                }
            }
            Update::WindowOffer(yes) => self.window_offered = yes,
            Update::WindowOpened(result) => {
                if !std::mem::take(&mut self.window_opening) {
                    // Nothing was asked for: not an answer to act on.
                    return;
                }
                match result {
                    // The window shows the session now: this client
                    // leaves it, as `detach` does.
                    Ok(()) => {
                        self.leave();
                        self.exit = Some(Exit::Detached);
                    }
                    Err(why) => self.say(
                        format!("the window was not opened: {}", status::clip(&why, 160)),
                        now,
                    ),
                }
            }
            Update::HostStats(f) => self.bar.host_stats(*f),
            Update::Brought(answer) => {
                let Some((source, typed)) = self.bringing.take() else {
                    // Nothing was asked for: not an answer to act on.
                    return;
                };
                match answer {
                    MoveAnswer::Done { .. } => {
                        self.say(format!("Brought {} here.", status::clip(&typed, 64)), now);
                    }
                    MoveAnswer::NeedsConfirm(text) => self.push_overlay(Overlay::Confirm {
                        text: format!("{} Bring it here? (y/n)", status::clip(&text, 200)),
                        purpose: ConfirmFor::Bring(source, typed),
                    }),
                    MoveAnswer::Refused(why) => self.say(status::clip(&why, 200), now),
                }
            }
            Update::MovedTo(answer) => {
                let Some((what, name)) = self.moving.take() else {
                    // Nothing was asked for: not an answer to act on.
                    return;
                };
                match answer {
                    MoveAnswer::Done { name } => self.say(moved_to_text(&name), now),
                    MoveAnswer::NeedsConfirm(text) => self.push_overlay(Overlay::Confirm {
                        text: format!("{} Move it? (y/n)", status::clip(&text, 200)),
                        purpose: ConfirmFor::MoveTo(what, name),
                    }),
                    MoveAnswer::Refused(why) => self.say(status::clip(&why, 200), now),
                }
            }
            Update::PaneDetached(answer) | Update::TabDetached(answer) => match answer {
                MoveAnswer::Done { name } => self.say(detached_text(&name), now),
                // A pane or tab that leaves asks nothing: a question here is
                // a refusal.
                MoveAnswer::NeedsConfirm(why) | MoveAnswer::Refused(why) => {
                    self.say(status::clip(&why, 200), now);
                }
            },
            Update::Merged { into_name } => {
                // Its tabs and panes run on in the other session: this
                // client leaves and says how to reach them.
                self.leave_with(Exit::Away(merged_text(&into_name)));
            }
            Update::EndAllList(list) => {
                if self.end_all != EndAll::Listing {
                    return;
                }
                match list {
                    Ok(list) if list.is_empty() => {
                        self.end_all = EndAll::Idle;
                        self.say("No session is running.", now);
                    }
                    Ok(list) => {
                        self.end_all = EndAll::Asked;
                        self.push_overlay(Overlay::Prompt {
                            label: end_all_label(&list),
                            edit: LineEdit::new("", false),
                            purpose: PromptFor::EndAll,
                        });
                    }
                    Err(why) => {
                        self.end_all = EndAll::Idle;
                        self.say(status::clip(&why, 200), now);
                    }
                }
            }
            Update::EndAllDone(result) => {
                if !matches!(self.end_all, EndAll::Ending(_)) {
                    // Nothing was asked for: not an answer to act on.
                    return;
                }
                let EndAll::Ending(held) = std::mem::take(&mut self.end_all) else {
                    return;
                };
                match result {
                    Ok(report) => self.leave_with(Exit::Away(end_all_text(&report))),
                    Err(why) => match held {
                        // Nothing could be asked, yet the session went away
                        // meanwhile: leave as that said.
                        Some(exit) => self.leave_with(exit),
                        None => self.say(status::clip(&why, 200), now),
                    },
                }
            }
        }
    }

    /// Leaves with `exit`, unless the client is ending every session (then
    /// the report decides, and `exit` waits for it).
    fn leave_with(&mut self, exit: Exit) {
        if let EndAll::Ending(held) = &mut self.end_all {
            if held.is_none() {
                *held = Some(exit);
            }
            return;
        }
        // The event loop's shutdown detaches what is still attached.
        self.bar.stop(self.link.as_ref());
        self.exit = Some(exit);
    }

    fn push_overlay(&mut self, o: Overlay) {
        if self.overlay.is_none() {
            self.overlay = Some(o);
        } else {
            self.queue.push_back(o);
        }
    }

    fn close_overlay(&mut self) {
        self.overlay = self.queue.pop_front();
    }

    /// Shows an askpass prompt (a reconnect asked while attached); its
    /// thread waits until the user answers or cancels.
    pub fn ask(&mut self, ticket: AskTicket) {
        let edit = LineEdit::new("", ticket.request.secret());
        self.push_overlay(Overlay::Ask { ticket, edit });
    }

    // ------------------------------------------------------------ input

    /// Applies decoded outer input.
    pub fn input(&mut self, ev: OuterInput, now: Instant) {
        self.input_inner(ev, now);
        self.copy_history();
    }

    /// Copy mode near the oldest rows its pane's mirror holds asks the
    /// daemon for older history; a search asks for all of it (spec 6.6,
    /// 9.6). The link sends at most one request per pane at a time.
    fn copy_history(&mut self) {
        if let Some(c) = &self.copy {
            let top = if c.searching() { 0 } else { c.top_row() };
            self.link.want_history(c.pane, top);
        }
    }

    fn input_inner(&mut self, ev: OuterInput, now: Instant) {
        self.last_input = now;
        match ev {
            OuterInput::Key(k) => self.key(k, now),
            OuterInput::Mouse(m) => self.mouse(m, now),
            OuterInput::Paste(text) => self.paste(&text),
            OuterInput::Focus(f) => {
                // Reported as presence; the daemon's engine writes the
                // focus reports programs asked for (5.5).
                self.focused = f;
                if !f {
                    self.prefix.reset();
                    // The pointer is elsewhere meanwhile: its next event
                    // only places it.
                    self.pointer.last = None;
                }
            }
            OuterInput::Unknown => {}
        }
    }

    fn paste(&mut self, text: &str) {
        match &mut self.overlay {
            Some(Overlay::Prompt { edit, .. } | Overlay::Ask { edit, .. }) => {
                edit.insert(text);
                return;
            }
            Some(_) => return,
            None => {}
        }
        if let Some(h) = &mut self.history {
            // Into the query; never to a pane behind the screen.
            let o = h.paste(text, Instant::now());
            self.history_outcome(o, Instant::now());
            return;
        }
        if let Some(c) = &mut self.copy {
            if let Some(s) = &mut c.search {
                s.edit.insert(text);
            }
            return;
        }
        if let Some(p) = self.focused_pane().and_then(|p| self.panes.get(&p)) {
            let mut b = Vec::new();
            lock(p.terminal()).encode_paste(text, &mut b);
            if !b.is_empty() {
                p.write(b);
            }
        }
    }

    fn key(&mut self, ev: KeyEvent, now: Instant) {
        if self.overlay.is_some() {
            self.overlay_key(&ev, now);
            return;
        }
        let ev = match self.prefix.key(ev) {
            PrefixOutcome::Forward(ev) => ev,
            PrefixOutcome::Action(a) => {
                self.run_action(&a, now);
                return;
            }
            PrefixOutcome::Armed | PrefixOutcome::Cancelled | PrefixOutcome::Ignored => return,
        };
        // The History screen takes every key the prefix did not: none
        // reaches a pane behind it.
        if let Some(h) = &mut self.history {
            let o = h.key(&ev, now);
            self.history_outcome(o, now);
            return;
        }
        if ev.kind != KeyEventKind::Release
            && let Some(a) = self
                .cfg
                .direct
                .iter()
                .find(|(c, _)| c.matches(&ev))
                .map(|(_, a)| a.clone())
            && actions::parse(&a).is_some_and(|x| !matches!(x, Action::Unavailable(_)))
        {
            self.run_action(&a, now);
            return;
        }
        if let Some(mut c) = self.copy.take() {
            let Some(p) = self.panes.get(&c.pane) else {
                return;
            };
            let term = p.terminal().clone();
            let outcome = c.key(&ev, &lock(&term));
            match outcome {
                CopyOutcome::Stay => self.copy = Some(c),
                CopyOutcome::Leave => {}
                CopyOutcome::Copy(text) => self.copy_text(&text, now),
            }
            return;
        }
        self.forward_key(&ev);
    }

    fn forward_key(&mut self, ev: &KeyEvent) {
        if let Some(p) = self.focused_pane().and_then(|p| self.panes.get(&p)) {
            let mut b = Vec::new();
            if lock(p.terminal()).encode_key(ev, &mut b) && !b.is_empty() {
                p.write(b);
            }
        }
    }

    fn copy_text(&mut self, text: &str, now: Instant) {
        if text.is_empty() {
            return;
        }
        if encode::clipboard_write(&self.caps, text.as_bytes(), &mut self.extra) {
            self.say(format!("copied {} characters", text.chars().count()), now);
        } else {
            self.say("clipboard unavailable", now);
        }
    }

    fn overlay_key(&mut self, ev: &KeyEvent, now: Instant) {
        if ev.kind == KeyEventKind::Release {
            return;
        }
        let Some(o) = self.overlay.take() else {
            return;
        };
        let ch = typed_char(ev);
        let escape = matches!(ev.key, Key::Named(NamedKey::Escape))
            || (ev.mods.contains(Modifiers::CTRL) && matches!(ev.key, Key::Char('c' | 'g')));
        match o {
            Overlay::Prompt {
                label,
                mut edit,
                purpose,
            } => match edit.key(ev) {
                EditOutcome::Editing => {
                    self.overlay = Some(Overlay::Prompt {
                        label,
                        edit,
                        purpose,
                    });
                }
                EditOutcome::Cancel => {
                    self.close_overlay();
                    if purpose == PromptFor::EndAll {
                        self.end_all = EndAll::Idle;
                        self.say(END_ALL_KEPT, now);
                    }
                }
                EditOutcome::Submit(text) => {
                    self.close_overlay();
                    self.prompt_done(purpose, text, now);
                }
            },
            Overlay::Confirm {
                text,
                purpose: ConfirmFor::Close { close, detach },
            } => match ch {
                Some('d' | 'D') => {
                    self.close_overlay();
                    self.detach_part(detach, now);
                }
                Some('c' | 'C') => {
                    self.close_overlay();
                    self.send(close);
                }
                Some('n' | 'N') => self.close_overlay(),
                _ if escape => self.close_overlay(),
                _ => {
                    self.overlay = Some(Overlay::Confirm {
                        text,
                        purpose: ConfirmFor::Close { close, detach },
                    });
                }
            },
            Overlay::Confirm { text, purpose } => {
                let choice = match ch {
                    Some('y' | 'Y') => Some(Choice::Accept),
                    Some('a' | 'A')
                        if matches!(purpose, ConfirmFor::Plugin { always: true, .. }) =>
                    {
                        Some(Choice::AcceptAlways)
                    }
                    Some('n' | 'N') => Some(Choice::Decline),
                    _ if escape => Some(Choice::Decline),
                    _ => None,
                };
                match choice {
                    None => self.overlay = Some(Overlay::Confirm { text, purpose }),
                    Some(choice) => {
                        self.close_overlay();
                        match purpose {
                            ConfirmFor::Intent(c) => {
                                if choice != Choice::Decline {
                                    self.send(c);
                                }
                            }
                            ConfirmFor::Plugin { id, .. } => {
                                self.link.answer(Answer::Confirm { id, choice });
                            }
                            ConfirmFor::Bring(source, typed) => {
                                if choice != Choice::Decline {
                                    self.ask_bring(source, typed, true, now);
                                }
                            }
                            ConfirmFor::MoveTo(what, name) => {
                                if choice != Choice::Decline {
                                    self.ask_move_to(what, name, true, now);
                                }
                            }
                            // Answered above.
                            ConfirmFor::Close { .. } => {}
                        }
                    }
                }
            }
            Overlay::Ask { ticket, mut edit } => match ticket.request.kind {
                AskKind::Text => match edit.key(ev) {
                    EditOutcome::Editing => self.overlay = Some(Overlay::Ask { ticket, edit }),
                    EditOutcome::Cancel => {
                        ticket.answer(None);
                        self.close_overlay();
                    }
                    EditOutcome::Submit(t) => {
                        ticket.answer(Some(t));
                        self.close_overlay();
                    }
                },
                AskKind::Confirm => match ch {
                    Some('y' | 'Y') => {
                        ticket.answer(Some(String::new()));
                        self.close_overlay();
                    }
                    Some('n' | 'N') => {
                        ticket.answer(None);
                        self.close_overlay();
                    }
                    _ if escape => {
                        ticket.answer(None);
                        self.close_overlay();
                    }
                    _ => self.overlay = Some(Overlay::Ask { ticket, edit }),
                },
                AskKind::Notice => {
                    ticket.answer(Some(String::new()));
                    self.close_overlay();
                }
            },
            Overlay::Help => self.close_overlay(),
            Overlay::Programs(mut p) => match p.key(ev, ch, escape) {
                ProgramsKey::Stay => self.overlay = Some(Overlay::Programs(p)),
                ProgramsKey::Close => self.close_overlay(),
                ProgramsKey::Disconnect(control) => {
                    self.close_overlay();
                    if !self.link.control_kick(control) {
                        self.say("this client cannot disconnect a program", now);
                    }
                }
            },
            Overlay::TrayPick { action } => {
                let n = self.layout.as_ref().map_or(0, |l| l.tray.len());
                match (&ev.key, ch) {
                    (Key::Named(NamedKey::Up), _) | (_, Some('k')) => {
                        self.tray_sel = self.tray_sel.saturating_sub(1);
                        self.overlay = Some(Overlay::TrayPick { action });
                    }
                    (Key::Named(NamedKey::Down), _) | (_, Some('j')) => {
                        self.tray_sel = (self.tray_sel + 1).min(n.saturating_sub(1));
                        self.overlay = Some(Overlay::TrayPick { action });
                    }
                    (Key::Named(NamedKey::Enter), _) => {
                        self.close_overlay();
                        self.tray_act(action, self.tray_sel);
                    }
                    (_, Some('x')) => {
                        self.close_overlay();
                        self.tray_act(TrayAction::Dismiss, self.tray_sel);
                    }
                    (_, Some(d)) if d.is_ascii_digit() && d != '0' => {
                        self.close_overlay();
                        let i = usize::from(d as u8 - b'1');
                        if i < n {
                            self.tray_sel = i;
                            self.tray_act(action, i);
                        }
                    }
                    _ if escape || ch == Some('q') => self.close_overlay(),
                    _ => self.overlay = Some(Overlay::TrayPick { action }),
                }
            }
        }
    }

    fn tray_act(&mut self, action: TrayAction, i: usize) {
        let Some(card) = self.layout.as_ref().and_then(|l| l.tray.get(i)) else {
            return;
        };
        let pane = card.pane;
        self.send(match action {
            TrayAction::Restore(how) => Cmd::RestoreParked { pane, how },
            TrayAction::Dismiss => Cmd::DismissParked { pane },
        });
    }

    fn prompt_done(&mut self, purpose: PromptFor, text: String, now: Instant) {
        match purpose {
            PromptFor::RenameTab(tab) => {
                let name = text.trim();
                self.send(Cmd::RenameTab {
                    tab,
                    name: (!name.is_empty()).then(|| name.to_owned()),
                });
            }
            PromptFor::RenameSession => {
                let name = text.trim();
                if valid_session_name(name) {
                    self.send(Cmd::RenameSession {
                        name: name.to_owned(),
                    });
                } else {
                    self.say(
                        "session names are 1 to 64 characters of A-Z a-z 0-9 . _ -",
                        now,
                    );
                }
            }
            PromptFor::MonitorSilence(pane) => match text.trim().parse::<u32>() {
                Ok(s) if s <= 86_400 => {
                    let activity = self.facts.get(&pane).is_some_and(|f| f.monitor_activity);
                    self.send(Cmd::SetMonitor {
                        pane,
                        activity,
                        silence_s: s,
                    });
                    self.say(
                        if s == 0 {
                            "silence monitor off".to_owned()
                        } else {
                            format!("silence monitor: {s} s")
                        },
                        now,
                    );
                }
                _ => self.say("seconds from 0 (off) to 86400", now),
            },
            PromptFor::Palette => {
                let t = text.trim();
                let pick = if actions::parse(t).is_some() {
                    Some(t.to_owned())
                } else {
                    actions::palette_matches(t).first().map(|s| (*s).to_owned())
                };
                match pick {
                    Some(a) => self.run_action(&a, now),
                    None => self.say(format!("no action matches {}", status::clip(t, 40)), now),
                }
            }
            PromptFor::Job { pane, background } => match text.trim().parse::<u16>() {
                Ok(n) => self.send(Cmd::Job {
                    pane,
                    number: n,
                    background,
                }),
                Err(_) => self.say("a job number", now),
            },
            PromptFor::Session(names) => {
                // Spec 8.2: exact name, else the unique prefix.
                let t = text.trim();
                let exact = names.iter().find(|n| *n == t);
                let mut prefixed = names.iter().filter(|n| n.starts_with(t));
                let pick = exact.or_else(|| match (prefixed.next(), prefixed.next()) {
                    (Some(n), None) => Some(n),
                    _ => None,
                });
                match pick {
                    Some(name) if !t.is_empty() => {
                        let name = name.clone();
                        self.leave();
                        self.exit = Some(Exit::Switch(name));
                    }
                    _ => self.say(
                        format!("no single session matches {}", status::clip(t, 40)),
                        now,
                    ),
                }
            }
            PromptFor::Bring => {
                let t = text.trim();
                if t.is_empty() {
                    return;
                }
                match parse_move_source("bring here", t) {
                    Ok(source) => self.ask_bring(source, t.to_owned(), false, now),
                    Err(_) => self.say(format!("Name what to bring here: {MOVE_FORMS}."), now),
                }
            }
            PromptFor::JoinTab(pane) => {
                let tab = text
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| self.layout.as_ref()?.tabs.get(i))
                    .map(|t| t.id);
                let own = self
                    .layout
                    .as_ref()
                    .and_then(|l| l.tab_of(pane))
                    .map(|t| t.id);
                match (tab, own) {
                    (_, None) => self.say(MOVE_PART_GONE, now),
                    (Some(t), Some(o)) if t != o => self.send(Cmd::JoinPane { pane, tab: t }),
                    _ => self.say(JOIN_WHICH, now),
                }
            }
            PromptFor::MoveTo(what) => {
                let name = text.trim();
                if name.is_empty() {
                    return;
                }
                if valid_session_name(name) {
                    self.ask_move_to(what, name.to_owned(), false, now);
                } else {
                    self.say(
                        "session names are 1 to 64 characters of A-Z a-z 0-9 . _ -",
                        now,
                    );
                }
            }
            PromptFor::EndAll => {
                if text.trim().eq_ignore_ascii_case(END_ALL_WORD) {
                    match self.link.end_all() {
                        Ok(()) => {
                            self.end_all = EndAll::Ending(None);
                            self.say("Ending every session…", now);
                        }
                        Err(why) => {
                            self.end_all = EndAll::Idle;
                            self.say(status::clip(&why, 200), now);
                        }
                    }
                } else {
                    self.end_all = EndAll::Idle;
                    self.say(END_ALL_KEPT, now);
                }
            }
        }
    }

    /// Asks the link to bring `source` (typed as `typed`) here.
    fn ask_bring(&mut self, source: MoveSource, typed: String, confirmed: bool, now: Instant) {
        if self.bringing.is_some() {
            self.say("Something is already being brought here; wait for it.", now);
            return;
        }
        match self.link.bring_here(source.clone(), confirmed) {
            Ok(()) => {
                self.say(format!("Bringing {} here…", status::clip(&typed, 64)), now);
                self.bringing = Some((source, typed));
            }
            Err(why) => self.say(status::clip(&why, 200), now),
        }
    }

    /// Asks the link to move `what` to the session `name`.
    fn ask_move_to(&mut self, what: MoveOut, name: String, confirmed: bool, now: Instant) {
        if self.moving.is_some() {
            self.say("Something is already being moved; wait for it.", now);
            return;
        }
        if name == self.session_name() {
            self.say(MOVE_SAME_SESSION, now);
            return;
        }
        match self.link.move_to(&name, what, confirmed) {
            Ok(()) => {
                self.say(format!("Moving to '{}'…", status::clip(&name, 64)), now);
                self.moving = Some((what, name));
            }
            Err(why) => self.say(status::clip(&why, 200), now),
        }
    }

    /// Why a moving action cannot run now; `None` when it can.
    fn move_refusal(&self, a: &Action) -> Option<String> {
        let to_session = matches!(a, Action::MovePaneToWindow | Action::MoveTabToWindow);
        if self.info.tmux {
            return Some(MOVE_TMUX.into());
        }
        if self.info.role == Role::ReadOnly {
            return Some(MOVE_READ_ONLY.into());
        }
        if to_session && self.link.guest_of().is_some() {
            return Some(MOVE_GUEST.into());
        }
        let layout = self.layout.as_ref()?;
        let single = layout.active_tab().is_none_or(|t| t.tree.is_single());
        let panes = match a {
            Action::MoveTabToWindow => false,
            Action::MovePaneToWindow => !single,
            _ => true,
        };
        if panes && !self.link.pane_moves() {
            return Some(crabitty_core::session::pane_moves_older());
        }
        match a {
            Action::PaneToTab if single => Some(MOVE_ONLY_PANE.into()),
            Action::SwapPane(_) if single => Some(MOVE_SWAP_ALONE.into()),
            Action::MovePaneToTab if layout.tabs.len() < 2 => Some(MOVE_NO_OTHER_TAB.into()),
            _ => None,
        }
    }

    /// Runs a moving action (`pane_to_tab`, `swap_pane`, `move_pane_to_tab`,
    /// `move_pane_to_window`, `move_tab_to_window`).
    fn run_move(&mut self, a: &Action, now: Instant) {
        if let Some(why) = self.move_refusal(a) {
            self.say(why, now);
            return;
        }
        let (Some(pane), Some(tab), Some(layout)) =
            (self.focused_pane(), self.active_tab(), self.layout.as_ref())
        else {
            return;
        };
        let single = layout.active_tab().is_none_or(|t| t.tree.is_single());
        let only = layout.tabs.len() == 1;
        match a {
            Action::PaneToTab => self.send(Cmd::PaneToTab { pane }),
            Action::SwapPane(dir) => self.send(Cmd::SwapPane { pane, dir: *dir }),
            Action::MovePaneToTab => {
                let others: Vec<(usize, TabId)> = layout
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.id != tab)
                    .map(|(i, t)| (i + 1, t.id))
                    .collect();
                if let [(_, t)] = others.as_slice() {
                    let t = *t;
                    self.send(Cmd::JoinPane { pane, tab: t });
                } else {
                    let numbers: Vec<String> = others.iter().map(|(n, _)| n.to_string()).collect();
                    self.push_overlay(Overlay::Prompt {
                        label: format!("move pane to tab ({}):", numbers.join(", ")),
                        edit: LineEdit::new("", false),
                        purpose: PromptFor::JoinTab(pane),
                    });
                }
            }
            Action::MovePaneToWindow | Action::MoveTabToWindow => {
                let what = match a {
                    Action::MovePaneToWindow if !single => MoveOut::Pane(pane),
                    _ if only => MoveOut::Session,
                    _ => MoveOut::Tab(tab),
                };
                let label = match what {
                    MoveOut::Pane(_) => MOVE_PANE_LABEL,
                    MoveOut::Tab(_) | MoveOut::Session => MOVE_TAB_LABEL,
                };
                self.push_overlay(Overlay::Prompt {
                    label: label.into(),
                    edit: LineEdit::new("", false),
                    purpose: PromptFor::MoveTo(what),
                });
            }
            _ => {}
        }
    }

    /// The pane or tab leaves as a session of its own, running on.
    fn detach_part(&mut self, what: Leaving, now: Instant) {
        let asked = match what {
            Leaving::Pane(pane) => {
                let name = self.facts.get(&pane).and_then(|f| name_after(&f.program));
                self.link.detach_pane(pane, name)
            }
            Leaving::Tab(tab) => {
                let stem = self.session_name();
                self.link.detach_tab(tab, &stem)
            }
        };
        match asked {
            Ok(()) => self.say("Detaching…", now),
            Err(why) => self.say(status::clip(&why, 200), now),
        }
    }

    /// Runs an action id (from the prefix table, a direct binding or the
    /// palette).
    pub fn run_action(&mut self, action: &str, now: Instant) {
        let Some(a) = actions::parse(action) else {
            self.say(
                format!(
                    "{} is not available in the terminal client",
                    status::clip(action, 60)
                ),
                now,
            );
            return;
        };
        let focused = self.focused_pane();
        let tab = self.active_tab();
        // While the History screen covers the panes, copy mode, its search
        // and scrolling act on what the screen shows.
        if let Some(h) = &mut self.history {
            match a {
                Action::CopyMode | Action::Search => {
                    h.copy_mode(a == Action::Search);
                    return;
                }
                Action::Scroll(to) => {
                    let page = i64::from(h.size().1.saturating_sub(1).max(1));
                    let rows = match to {
                        ScrollTo::LineUp => -1,
                        ScrollTo::LineDown => 1,
                        ScrollTo::PageUp => -page,
                        ScrollTo::PageDown => page,
                        ScrollTo::Top => i64::MIN / 2,
                        ScrollTo::Bottom => i64::MAX / 2,
                    };
                    h.scroll_by(rows, now);
                    return;
                }
                _ => {}
            }
        }
        match a {
            Action::Nothing => {}
            Action::History => self.toggle_history(now),
            Action::Detach => {
                self.leave();
                self.exit = Some(Exit::Detached);
            }
            Action::NewTab => self.send(Cmd::NewTab),
            Action::CloseTab => {
                if let Some(tab) = tab {
                    self.send(Cmd::CloseTab {
                        tab,
                        confirmed: false,
                    });
                }
            }
            Action::NextTab | Action::PreviousTab => {
                if let Some(l) = &self.layout
                    && l.tabs.len() > 1
                {
                    let n = l.tabs.len();
                    let i = if a == Action::NextTab {
                        (l.active + 1) % n
                    } else {
                        (l.active + n - 1) % n
                    };
                    let tab = l.tabs[i].id;
                    self.send(Cmd::GotoTab { tab });
                }
            }
            Action::GotoTab(n) => {
                if let Some(t) = self.layout.as_ref().and_then(|l| l.tabs.get(n - 1)) {
                    let tab = t.id;
                    self.send(Cmd::GotoTab { tab });
                }
            }
            Action::MoveTab { right } => {
                if let (Some(l), Some(tab)) = (&self.layout, tab) {
                    let i = l.active;
                    let to = if right {
                        (i + 1).min(l.tabs.len().saturating_sub(1))
                    } else {
                        i.saturating_sub(1)
                    };
                    if to != i {
                        self.send(Cmd::MoveTab {
                            tab,
                            index: u16::try_from(to).unwrap_or(u16::MAX),
                        });
                    }
                }
            }
            Action::RenameTab => {
                if let Some(tab) = tab {
                    let cur = self
                        .layout
                        .as_ref()
                        .and_then(|l| l.tabs.iter().find(|t| t.id == tab))
                        .and_then(|t| t.name.clone())
                        .unwrap_or_default();
                    self.push_overlay(Overlay::Prompt {
                        label: "rename tab:".into(),
                        edit: LineEdit::new(&cur, false),
                        purpose: PromptFor::RenameTab(tab),
                    });
                }
            }
            Action::DuplicateTab => {
                if let Some(tab) = tab {
                    self.send(Cmd::DuplicateTab { tab });
                }
            }
            Action::SplitRight | Action::SplitDown => {
                if let Some(pane) = focused {
                    let axis = if a == Action::SplitRight {
                        Axis::Horizontal
                    } else {
                        Axis::Vertical
                    };
                    self.send(Cmd::Split { pane, axis });
                }
            }
            Action::ClosePane => {
                if let Some(pane) = focused {
                    self.send(Cmd::ClosePane {
                        pane,
                        confirmed: false,
                    });
                }
            }
            Action::FocusPane(dir) => self.send(Cmd::FocusDirection { dir }),
            Action::CyclePane { forward } => self.send(Cmd::CyclePane { forward }),
            Action::ResizePane(dir) => self.send(Cmd::ResizePane { dir }),
            Action::ToggleZoom => {
                if let Some(tab) = tab {
                    self.send(Cmd::ToggleZoom { tab });
                }
            }
            Action::Equalize => {
                if let Some(tab) = tab {
                    self.send(Cmd::Equalize { tab });
                }
            }
            Action::RenameSession if !self.link.admin() => {
                self.say(NOT_ADMIN_RENAME, now);
            }
            Action::RenameSession => {
                let cur = self.session_name();
                self.push_overlay(Overlay::Prompt {
                    label: "rename session:".into(),
                    edit: LineEdit::new(&cur, false),
                    purpose: PromptFor::RenameSession,
                });
            }
            Action::ParkPane => {
                if let Some(pane) = focused {
                    self.send(Cmd::Park { pane });
                }
            }
            Action::ToggleTray => {
                self.tray_open = !self.tray_open;
                if self.tray_open {
                    self.send(Cmd::ToggleTraySeen);
                }
            }
            Action::RestoreParked(how) => self.tray_pick(TrayAction::Restore(how), now),
            Action::DismissParked => self.tray_pick(TrayAction::Dismiss, now),
            Action::MonitorActivity => {
                if let Some(pane) = focused {
                    let f = self.facts.get(&pane).cloned().unwrap_or_default();
                    let on = !f.monitor_activity;
                    self.send(Cmd::SetMonitor {
                        pane,
                        activity: on,
                        silence_s: f.monitor_silence_s,
                    });
                    self.say(
                        if on {
                            "activity monitor on"
                        } else {
                            "activity monitor off"
                        },
                        now,
                    );
                }
            }
            Action::MonitorSilence => {
                if let Some(pane) = focused {
                    let cur = self.facts.get(&pane).map_or(0, |f| f.monitor_silence_s);
                    self.push_overlay(Overlay::Prompt {
                        label: "silence monitor seconds (0 off):".into(),
                        edit: LineEdit::new(&cur.to_string(), false),
                        purpose: PromptFor::MonitorSilence(pane),
                    });
                }
            }
            Action::Job { background } => {
                let Some(pane) = focused else { return };
                let jobs = self.jobs.get(&pane).cloned().unwrap_or_default();
                match jobs.as_slice() {
                    [] => self.say("no jobs in this pane", now),
                    [only] => self.send(Cmd::Job {
                        pane,
                        number: only.number,
                        background,
                    }),
                    many => {
                        let list: Vec<String> = many
                            .iter()
                            .map(|j| format!("{}: {}", j.number, status::clip(&j.command, 20)))
                            .collect();
                        self.push_overlay(Overlay::Prompt {
                            label: format!("job ({}):", list.join(", ")),
                            edit: LineEdit::new("", false),
                            purpose: PromptFor::Job { pane, background },
                        });
                    }
                }
            }
            Action::CopyMode => {
                if let Some(pane) = focused {
                    self.enter_copy(pane);
                }
            }
            Action::Search => {
                if let Some(pane) = focused {
                    self.enter_copy(pane);
                }
                if let Some(c) = &mut self.copy {
                    c.open_search(false);
                }
            }
            Action::Scroll(to) => {
                if let Some(pane) = focused {
                    self.enter_copy(pane);
                }
                self.scroll_copy(to);
            }
            Action::SessionPicker => {
                self.link.list_sessions();
                self.say("listing sessions…", now);
            }
            Action::OpenAsWindow => {
                if self.window_offered {
                    if !self.window_opening {
                        self.window_opening = true;
                        self.link.open_window();
                    }
                    self.say("opening this session in a window…", now);
                } else {
                    self.say("this session cannot be opened as a window from here", now);
                }
            }
            Action::Palette => self.push_overlay(Overlay::Prompt {
                label: "action:".into(),
                edit: LineEdit::new("", false),
                purpose: PromptFor::Palette,
            }),
            Action::Redraw => {
                self.comp.invalidate();
                self.redraw_requested = true;
                self.title.clear();
                self.reported = None;
            }
            Action::KeyHelp => self.push_overlay(Overlay::Help),
            Action::SessionPrograms => {
                let list: &[ControlMember] = if self.link.guest_of().is_none() {
                    &self.controls
                } else {
                    &[]
                };
                match Programs::new(list, self.may_manage(), &ShownZone::machine()) {
                    Some(p) => self.push_overlay(Overlay::Programs(Box::new(p))),
                    None => self.say("no program controls this session now", now),
                }
            }
            Action::BringHere => self.push_overlay(Overlay::Prompt {
                label: BRING_LABEL.into(),
                edit: LineEdit::new("", false),
                purpose: PromptFor::Bring,
            }),
            Action::DetachPane => {
                if let Some(pane) = focused {
                    self.detach_part(Leaving::Pane(pane), now);
                }
            }
            Action::EndAllSessions => {
                if self.link.guest_of().is_some() {
                    self.say("Another account's sessions are not ended from here.", now);
                } else if self.info.role == Role::ReadOnly {
                    self.say(
                        "This client is attached read-only, so it ends no sessions.",
                        now,
                    );
                } else if self.end_all != EndAll::Idle {
                    self.say("Ending every session is already under way.", now);
                } else {
                    match self.link.end_all_list() {
                        Ok(()) => {
                            self.end_all = EndAll::Listing;
                            self.say("Listing the sessions…", now);
                        }
                        Err(why) => self.say(status::clip(&why, 200), now),
                    }
                }
            }
            Action::PaneToTab
            | Action::SwapPane(_)
            | Action::MovePaneToTab
            | Action::MovePaneToWindow
            | Action::MoveTabToWindow => self.run_move(&a, now),
            Action::Unavailable(id) => {
                self.say(format!("{id} is not available in the terminal client"), now);
            }
        }
    }

    fn tray_pick(&mut self, action: TrayAction, now: Instant) {
        let n = self.layout.as_ref().map_or(0, |l| l.tray.len());
        match n {
            0 => self.say("no parked tasks", now),
            1 => self.tray_act(action, 0),
            _ => {
                self.tray_sel = self.tray_sel.min(n - 1);
                self.push_overlay(Overlay::TrayPick { action });
            }
        }
    }

    /// Opens copy mode in `pane` (keys open it in the focused pane, a
    /// press with the mouse in the pane pressed). Copy mode open in
    /// another pane closes first; open in this one, it stays as it is.
    fn enter_copy(&mut self, pane: PaneId) {
        if let Some(c) = &self.copy {
            if c.pane == pane {
                return;
            }
            self.copy = None;
            self.mouse_select = None;
        }
        let Some(p) = self.panes.get(&pane) else {
            return;
        };
        let term = p.terminal().clone();
        self.copy = Some(CopyMode::new(pane, &lock(&term), &self.cfg.search));
    }

    fn scroll_copy(&mut self, to: ScrollTo) {
        let Some(c) = &mut self.copy else { return };
        let Some(p) = self.panes.get(&c.pane) else {
            return;
        };
        let term = p.terminal().clone();
        let t = lock(&term);
        let page = i64::from(t.size().rows.saturating_sub(1).max(1));
        match to {
            ScrollTo::LineUp => c.scroll_by(&t, -1),
            ScrollTo::LineDown => c.scroll_by(&t, 1),
            ScrollTo::PageUp => c.scroll_by(&t, -page),
            ScrollTo::PageDown => c.scroll_by(&t, page),
            ScrollTo::Top => c.scroll_by(&t, i64::MIN / 2),
            ScrollTo::Bottom => c.scroll_by(&t, i64::MAX / 2),
        }
    }

    // ------------------------------------------------------------ mouse

    fn mouse(&mut self, m: MouseEvent, now: Instant) {
        let focus = self.focused_pane();
        self.pointer.note((m.col, m.row), focus, now);
        if self.captured(m, now) {
            return;
        }
        if m.kind == MouseEventKind::Press && !is_wheel(m.button) {
            // A new press: what an earlier one began and whose release was
            // never seen ends here.
            self.program_press = None;
            self.mouse_select = None;
        }
        if self.overlay.is_some() && !matches!(self.overlay, Some(Overlay::TrayPick { .. })) {
            return;
        }
        if self.history.is_some() {
            self.history_mouse(m, now);
            return;
        }
        let g = self.geo.clone();
        // The status line: tab clicks.
        if g.status_row == Some(m.row) {
            if m.kind == MouseEventKind::Press
                && m.button == Some(MouseButton::Left)
                && let Some(&(_, _, i)) = g
                    .tab_hits
                    .iter()
                    .find(|(s, e, _)| m.col >= *s && m.col < *e)
                && let Some(t) = self.layout.as_ref().and_then(|l| l.tabs.get(i))
            {
                let tab = t.id;
                self.send(Cmd::GotoTab { tab });
            }
            return;
        }
        // The tray band: restore or dismiss a card.
        if self.tray_shown()
            && m.row >= g.tray_top
            && usize::from(m.row - g.tray_top) < g.tray_cards.len()
        {
            if m.kind == MouseEventKind::Press {
                let i = g.tray_cards[usize::from(m.row - g.tray_top)];
                if matches!(self.overlay, Some(Overlay::TrayPick { .. })) {
                    self.close_overlay();
                }
                match m.button {
                    Some(MouseButton::Left) => {
                        // Beside the focused pane, as `restore_parked`.
                        self.tray_sel = i;
                        self.tray_act(TrayAction::Restore(RestoreHow::Split), i);
                    }
                    Some(MouseButton::Middle | MouseButton::Right) => {
                        self.tray_act(TrayAction::Dismiss, i);
                    }
                    _ => {}
                }
            }
            return;
        }
        // A divider being dragged.
        if let Some(d) = self.drag.clone() {
            match m.kind {
                MouseEventKind::Motion => {
                    if let Some((x, y)) = g.to_session(m.col, m.row) {
                        let pos = if d.axis == Axis::Horizontal { x } else { y };
                        self.send(Cmd::DragDivider {
                            tab: d.tab,
                            path: d.path.0.clone(),
                            pos,
                        });
                    }
                }
                MouseEventKind::Release => self.drag = None,
                MouseEventKind::Press => {}
            }
            return;
        }
        let Some((x, y)) = g.to_session(m.col, m.row) else {
            return;
        };
        if let Some((pane, rect)) = g.pane_at(x, y) {
            self.pane_mouse(m, pane, rect, now);
            return;
        }
        if m.kind == MouseEventKind::Press
            && m.button == Some(MouseButton::Left)
            && let Some(path) = g.divider_at(x, y)
            && let Some(t) = self.layout.as_ref().and_then(ViewLayout::active_tab)
            && let Some(axis) = t.tree.axis_at(&path)
        {
            self.drag = Some(Drag {
                tab: t.id,
                path,
                axis,
            });
        }
    }

    /// The pointer while the History screen is open: a click on a switch
    /// in the status line turns it; in the screen's content the wheel
    /// scrolls, a click selects the hit or command under it and a double
    /// click opens it. Nothing reaches a pane behind the screen.
    fn history_mouse(&mut self, m: MouseEvent, now: Instant) {
        let Some((display, switches)) = self.history_geo.clone() else {
            return;
        };
        let Some(h) = &mut self.history else {
            return;
        };
        if self.geo.status_row == Some(m.row) {
            if m.kind == MouseEventKind::Press
                && m.button == Some(MouseButton::Left)
                && let Some((_, _, which)) =
                    switches.iter().find(|(s, e, _)| m.col >= *s && m.col < *e)
            {
                h.flip(*which);
            }
            return;
        }
        if !inside(display, m.col, m.row) {
            return;
        }
        let o = h.mouse(&m, m.row - display.y, m.col - display.x, now);
        self.history_outcome(o, now);
    }

    /// The motion and release of a press that a pane took: a press
    /// forwarded to a program goes on to that program, and a selection
    /// with the mouse goes on in the pane it began in, wherever the pointer
    /// is (beyond the pane's edge it counts as at the edge). `true` when
    /// the event was taken so.
    fn captured(&mut self, m: MouseEvent, now: Instant) -> bool {
        let drag = m.kind == MouseEventKind::Motion && m.button.is_some() && !is_wheel(m.button);
        let release = m.kind == MouseEventKind::Release;
        if m.kind == MouseEventKind::Motion && m.button.is_none() {
            // No button is held: the release of a forwarded press was not
            // seen, and the program gets nothing more of it.
            self.program_press = None;
        }
        if !(drag || release) {
            return false;
        }
        if let Some(pane) = self.program_press {
            if release {
                self.program_press = None;
            }
            if let (Some(local), Some(p)) = (self.local_in(pane, &m), self.panes.get(&pane)) {
                let mut b = Vec::new();
                if lock(p.terminal()).encode_mouse(&local, &mut b) && !b.is_empty() {
                    p.write(b);
                }
            }
            return true;
        }
        let Some(ms) = self.mouse_select else {
            return false;
        };
        let local = self.local_in(ms.pane, &m);
        let term = self.panes.get(&ms.pane).map(|p| p.terminal().clone());
        let (Some(local), Some(term)) = (local, term) else {
            // The pane is no longer shown: the selection ends.
            self.mouse_select = None;
            return true;
        };
        if release {
            self.mouse_select = None;
            self.finish_select(ms, &term, now);
        } else if m.button == Some(MouseButton::Left)
            && let Some(c) = self.copy.as_mut().filter(|c| c.pane == ms.pane)
        {
            c.point(&lock(&term), local.row, local.col, false);
            if let Some(ms) = &mut self.mouse_select {
                ms.moved = true;
            }
        }
        true
    }

    /// `m` in the cells of `pane` (shown in the active tab), the pointer
    /// held to the pane's edges; `None` when the pane is not shown.
    fn local_in(&self, pane: PaneId, m: &MouseEvent) -> Option<MouseEvent> {
        let g = &self.geo;
        let (_, rect) = g.panes.iter().find(|(p, _)| *p == pane)?;
        let shown = g.view.shown;
        if rect.cols == 0 || rect.rows == 0 || shown.cols == 0 || shown.rows == 0 {
            return None;
        }
        let col = m
            .col
            .clamp(g.area.x, g.area.x.saturating_add(shown.cols - 1));
        let row = m
            .row
            .clamp(g.area.y, g.area.y.saturating_add(shown.rows - 1));
        let x = (col - g.area.x).saturating_add(g.view.origin.0);
        let y = (row - g.area.y).saturating_add(g.view.origin.1);
        Some(MouseEvent {
            col: x.saturating_sub(rect.x).min(rect.cols - 1),
            row: y.saturating_sub(rect.y).min(rect.rows - 1),
            ..*m
        })
    }

    /// The release of a selection with the mouse: the text selected in
    /// the pane it began in is copied (`client.copy_on_select`), and a
    /// click without a drag goes back to the live view.
    fn finish_select(
        &mut self,
        ms: MouseSelect,
        term: &std::sync::Arc<std::sync::Mutex<Terminal>>,
        now: Instant,
    ) {
        let Some(c) = self.copy.as_ref().filter(|c| c.pane == ms.pane) else {
            return;
        };
        let text = if ms.moved {
            c.selected_text(&lock(term))
        } else {
            None
        };
        if let Some(text) = text {
            if self.cfg.copy_on_select {
                self.copy_text(&text, now);
                self.copy = None;
            }
        } else {
            // A click without a drag: back to the live view.
            self.copy = None;
        }
    }

    /// The pointer takes the focus for `pane`: one focus change per pane
    /// while it is waited for. In an independent view the focus is this
    /// client's own and changes at once.
    fn pointer_focus(&mut self, pane: PaneId, now: Instant) {
        if self.pointer.asked.is_some_and(|(p, _, _)| p == pane) {
            return;
        }
        let c = Cmd::FocusPane { pane };
        self.pointer.made = Some(pane);
        if self.independent_nav(&c) {
            self.pointer.asked = None;
            return;
        }
        let id = self.link.send(c);
        self.pointer.asked = Some((pane, id, now));
        self.pointer.quiet.push_back((id, pane));
        while self.pointer.quiet.len() > QUIET_INTENTS {
            self.pointer.quiet.pop_front();
        }
    }

    /// A move of the pointer with no button over `pane`: it takes the
    /// focus when focus follows the pointer, the pointer entered another
    /// cell, the outer terminal has the focus, nothing else takes the
    /// pointer or the keys (an overlay, the History screen, copy mode, a
    /// drag, a selection, a pending prefix), the tab shows more than one
    /// pane, and after a focus change that did not come from the pointer
    /// it travelled far enough from where it rested.
    fn hover(&mut self, pane: PaneId, now: Instant) {
        if !self.cfg.focus_follows_mouse
            || !self.pointer.moved
            || !self.focused
            || self.overlay.is_some()
            || self.history.is_some()
            || self.copy.is_some()
            || self.drag.is_some()
            || self.mouse_select.is_some()
            || self.program_press.is_some()
            || self.prefix.armed()
            || self.pointer.rest.is_some()
            || self.geo.panes.len() < 2
            || self.focused_pane() == Some(pane)
        {
            return;
        }
        self.pointer_focus(pane, now);
    }

    fn pane_mouse(&mut self, m: MouseEvent, pane: PaneId, rect: CellRect, now: Instant) {
        let focused = self.focused_pane() == Some(pane);
        let wheel = is_wheel(m.button);
        if m.kind == MouseEventKind::Motion && m.button.is_none() {
            self.hover(pane, now);
        }
        if m.kind != MouseEventKind::Press && !focused {
            // Motion, and a release whose press was elsewhere, are not
            // reported to a pane without the focus.
            return;
        }
        if m.kind == MouseEventKind::Press && !wheel {
            // Copy mode of another pane ends at a press here.
            if self.copy.as_ref().is_some_and(|c| c.pane != pane) {
                self.copy = None;
            }
            if !focused {
                // The press focuses the pane and acts as in a focused pane
                // (daily-driver 3.2): nothing of it is swallowed.
                self.pointer_focus(pane, now);
            }
        }
        let Some(p) = self.panes.get(&pane) else {
            return;
        };
        let term = p.terminal().clone();
        let local = MouseEvent {
            col: m.col.saturating_sub(self.geo.area.x) + self.geo.view.origin.0 - rect.x,
            row: m.row.saturating_sub(self.geo.area.y) + self.geo.view.origin.1 - rect.y,
            ..m
        };
        let (tracking, alt_scroll) = {
            let t = lock(&term);
            let modes = t.input_modes();
            (
                modes.mouse_tracking != MouseTracking::Off,
                modes.alternate_screen && modes.alternate_scroll,
            )
        };
        let shift = m.mods.contains(Modifiers::SHIFT);
        if tracking && !shift && self.copy.is_none() {
            let mut b = Vec::new();
            if lock(&term).encode_mouse(&local, &mut b) && !b.is_empty() {
                p.write(b);
            }
            if m.kind == MouseEventKind::Press && !wheel {
                // Its motion and release follow it here.
                self.program_press = Some(pane);
            }
            return;
        }
        if wheel {
            let up = m.button == Some(MouseButton::WheelUp);
            if !matches!(
                m.button,
                Some(MouseButton::WheelUp | MouseButton::WheelDown)
            ) {
                return;
            }
            if alt_scroll && self.copy.is_none() {
                let ev = KeyEvent {
                    key: Key::Named(if up { NamedKey::Up } else { NamedKey::Down }),
                    mods: Modifiers::NONE,
                    kind: KeyEventKind::Press,
                    shifted: None,
                    base_layout: None,
                    text: String::new(),
                };
                // The arrows go to the program under the pointer, focused
                // or not.
                let mut b = Vec::new();
                {
                    let t = lock(&term);
                    for _ in 0..WHEEL_ROWS {
                        let _ = t.encode_key(&ev, &mut b);
                    }
                }
                if !b.is_empty() {
                    p.write(b);
                }
                return;
            }
            if !focused {
                return;
            }
            self.enter_copy(pane);
            if let Some(c) = &mut self.copy {
                let t = lock(&term);
                c.scroll_by(&t, if up { -WHEEL_ROWS } else { WHEEL_ROWS });
                if !up && c.at_bottom(&t) && !c.selecting() {
                    drop(t);
                    self.copy = None;
                }
            }
            return;
        }
        // Selection with the mouse (copy mode): a left press starts it in
        // this pane; its motion and release are taken by
        // [`App::captured`].
        if m.kind == MouseEventKind::Press && m.button == Some(MouseButton::Left) {
            self.enter_copy(pane);
            if let Some(c) = self.copy.as_mut().filter(|c| c.pane == pane) {
                c.point(&lock(&term), local.row, local.col, true);
                self.mouse_select = Some(MouseSelect { pane, moved: false });
            }
        }
    }

    // ------------------------------------------------------------ frame

    fn geometry(&self, band_rows: u16) -> Geometry {
        let (cols, rows) = self.size;
        let status_row = match self.cfg.status {
            StatusPosition::Off => None,
            StatusPosition::Top => Some(0),
            StatusPosition::Bottom => Some(rows.saturating_sub(1)),
        };
        let status_rows = u16::from(status_row.is_some());
        let top = u16::from(self.cfg.status == StatusPosition::Top);
        let avail_rows = rows.saturating_sub(status_rows).saturating_sub(band_rows);
        let tray_top = top + avail_rows;
        let area = CellRect {
            x: 0,
            y: top,
            cols,
            rows: avail_rows,
        };
        let session = self.session_size.unwrap_or((cols, avail_rows));
        let mut g = Geometry {
            status_row,
            tray_top,
            area,
            ..Geometry::default()
        };
        if let Some(t) = self.layout.as_ref().and_then(ViewLayout::active_tab) {
            let bounds = [0, 0, u32::from(session.0), u32::from(session.1)];
            let l = t.tree.layout(bounds, &CELL_PARAMS);
            let cr = |r: [u32; 4]| CellRect {
                x: u16::try_from(r[0]).unwrap_or(u16::MAX),
                y: u16::try_from(r[1]).unwrap_or(u16::MAX),
                cols: u16::try_from(r[2]).unwrap_or(u16::MAX),
                rows: u16::try_from(r[3]).unwrap_or(u16::MAX),
            };
            g.panes = l.panes.into_iter().map(|(p, r)| (p, cr(r))).collect();
            g.dividers = l.dividers.into_iter().map(|(p, r)| (p, cr(r))).collect();
        }
        // The viewport follows the focused pane's cursor (5.3, 9.3).
        let cursor = self.focused_pane().and_then(|p| {
            let c = lock(self.panes.get(&p)?.terminal()).cursor();
            followed_cell(&g.panes, Some(p), Some((c.col, c.row)), false)
        });
        g.view = client_view(session, (area.cols, area.rows), cursor, self.origin);
        g
    }

    /// Composes a frame and everything else due (bell, clipboard, title,
    /// notifications) into `out`; also reports the area and presence to the
    /// link when they changed.
    pub fn render(&mut self, now: Instant, out: &mut Vec<u8>) {
        if let Some((_, at)) = &self.message
            && now.duration_since(*at) >= MESSAGE_TIME
        {
            self.message = None;
        }
        out.append(&mut self.extra);
        // The status line's commands that are due on this machine.
        self.bar.tick(now);
        if self.history.is_some() {
            self.render_history(now, out);
            return;
        }
        let (cols, rows) = self.size;
        // The tray band (or the help) above the status line.
        let help_lines = self.help_lines();
        let band = if let Some(Overlay::Programs(p)) = &mut self.overlay {
            Some(p.band(usize::from(rows.saturating_sub(4)).max(3)))
        } else if matches!(self.overlay, Some(Overlay::Help)) {
            Some(tray::Band {
                cards: vec![0; help_lines.len()],
                lines: help_lines,
                selected: None,
            })
        } else if self.tray_shown() {
            let cards = self
                .layout
                .as_ref()
                .map(|l| l.tray.clone())
                .unwrap_or_default();
            let (now_ms, at) = self.clock;
            let elapsed = |c: &super::link::ViewCard| {
                task_elapsed(c.started_ms, now_ms, now.saturating_duration_since(at))
            };
            let max = usize::from(rows.saturating_sub(4) / 2).max(1);
            Some(tray::band(
                &cards,
                self.tray_sel,
                &self.previews,
                &elapsed,
                max,
            ))
        } else {
            None
        };
        let band_rows = band
            .as_ref()
            .map_or(0, |b| u16::try_from(b.lines.len()).unwrap_or(u16::MAX))
            .min(rows.saturating_sub(2));
        let mut g = self.geometry(band_rows);
        self.origin = g.view.origin;
        // Report the available area when it changed (5.3).
        let area = (g.area.cols, g.area.rows, self.caps.cell_px);
        if self.reported != Some(area) && g.area.cols > 0 && g.area.rows > 0 {
            self.link.report_area(area.0, area.1, area.2);
            self.reported = Some(area);
        }
        // Presence (12.4): sent when what it says changes; the idle time
        // is as of that moment.
        let presence = Presence {
            focused: self.focused,
            idle_ms: 0,
            visible_panes: g.panes.iter().map(|(p, _)| *p).collect(),
            tray_expanded: self.tray_open,
        };
        if self.presence.as_ref() != Some(&presence) {
            let idle = now.saturating_duration_since(self.last_input);
            self.link.presence(Presence {
                idle_ms: u64::try_from(idle.as_millis()).unwrap_or(u64::MAX),
                ..presence.clone()
            });
            self.presence = Some(presence);
        }
        self.last_render = now;
        // The title: "<session>: <tab title>" (9.2), sanitised by the
        // encoder.
        let tab_labels = self.tab_labels();
        let title = {
            let t = tab_labels
                .iter()
                .find(|t| t.active)
                .map(|t| t.title.clone())
                .unwrap_or_default();
            format!("{}: {}", self.session_name(), status::clip(&t, 64))
        };
        if title != self.title {
            encode::title(&title, out);
            self.title = title;
        }
        // Mouse: any-motion tracking while the focused pane asked for it,
        // or while focus follows the pointer and there is a pane to move
        // to (the outer terminal has the focus and the tab shows more than
        // one pane). Otherwise the outer terminal gets it back.
        let asked = self
            .focused_pane()
            .and_then(|p| self.panes.get(&p))
            .is_some_and(|p| {
                lock(p.terminal()).input_modes().mouse_tracking == MouseTracking::AnyEvent
            });
        let any = asked || (self.cfg.focus_follows_mouse && self.focused && g.panes.len() > 1);
        if any != self.any_motion {
            encode::mouse_any_motion(any, out);
            self.any_motion = any;
        }
        // The status line.
        let status_row = g.status_row.unwrap_or(rows.saturating_sub(1));
        let (mut status_line, hits) = self.status_line(&tab_labels, &g, status_row, cols);
        if g.status_row.is_none() && status_line.banner.is_none() {
            status_line = StatusLine::default();
        }
        g.tab_hits = if status_line.banner.is_none() {
            hits
        } else {
            Vec::new()
        };
        let tray_band = band.map(|b| {
            g.tray_cards.clone_from(&b.cards);
            TrayBand {
                top: g.tray_top,
                lines: b.lines,
                selected: b.selected,
            }
        });
        // Panes, locked for the frame.
        let focused = self.focused_pane();
        let shown = g.view.shown;
        let mut locked = Vec::new();
        for (pane, r) in &g.panes {
            let Some(p) = self.panes.get(pane) else {
                continue;
            };
            let x0 = r.x.max(g.view.origin.0);
            let y0 = r.y.max(g.view.origin.1);
            let x1 = (r.x + r.cols).min(g.view.origin.0 + shown.cols);
            let y1 = (r.y + r.rows).min(g.view.origin.1 + shown.rows);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let rect = CellRect {
                x: g.area.x + x0 - g.view.origin.0,
                y: g.area.y + y0 - g.view.origin.1,
                cols: x1 - x0,
                rows: y1 - y0,
            };
            let origin = (x0 - r.x, y0 - r.y);
            locked.push((*pane, rect, origin, lock(p.terminal())));
        }
        let mut cursor = None;
        let mut views = Vec::new();
        for (pane, rect, origin, t) in &locked {
            let copy = self.copy.as_ref().filter(|c| c.pane == *pane);
            let scroll = copy.map_or(0, |c| c.scroll(t));
            if Some(*pane) == focused && self.overlay.is_none() {
                // Grid coordinates minus the part clipped left and top
                // (`origin`), within the shown rectangle.
                let spot = |col: u16, row: u16, visible: bool| {
                    let col = col.checked_sub(origin.0)?;
                    let row = row.checked_sub(origin.1)?;
                    (col < rect.cols && row < rect.rows).then_some(CursorSpot {
                        col: rect.x + col,
                        row: rect.y + row,
                        visible,
                    })
                };
                cursor = match copy {
                    Some(c) => c.cursor(t).and_then(|(r, col)| spot(col, r, true)),
                    None => {
                        let c = t.cursor();
                        spot(c.col, c.row, c.visible)
                    }
                };
            }
            views.push(PaneView {
                pane: *pane,
                rect: *rect,
                origin: *origin,
                terminal: t,
                scroll,
                focused: Some(*pane) == focused,
                selection: copy.and_then(|c| c.selection(t)),
                placeholders: !self.caps.kitty_graphics,
            });
        }
        if let Some(Overlay::Prompt { .. } | Overlay::Ask { .. }) = &self.overlay {
            // The cursor sits at the end of the prompt's text.
            let w = status_line
                .banner
                .as_ref()
                .map_or(0, |b| status::width(&b.text));
            cursor = Some(CursorSpot {
                col: w.min(cols.saturating_sub(1)),
                row: status_row,
                visible: true,
            });
        }
        let letterbox = g
            .view
            .letterbox
            .iter()
            .map(|r| CellRect {
                x: r.x + g.area.x,
                y: r.y + g.area.y,
                ..*r
            })
            .collect();
        let scene = TuiScene {
            size: self.size,
            session_area: CellRect {
                x: g.area.x,
                y: g.area.y,
                cols: shown.cols,
                rows: shown.rows,
            },
            panes: views,
            status: status_line,
            tray: tray_band,
            letterbox,
            cursor,
        };
        self.comp.set_foreign(self.link.guest_of().is_some());
        self.comp.frame_at(&scene, &self.caps, now, out);
        drop(scene);
        drop(locked);
        self.geo = g;
    }

    /// A frame while the History screen covers the panes: its two lines
    /// on top, its display terminal below them, its status and switches
    /// on the status line. The session's area is still reported as without
    /// the screen (the session keeps its size); no pane is visible.
    fn render_history(&mut self, now: Instant, out: &mut Vec<u8>) {
        let (cols, rows) = self.size;
        let g = self.geometry(0);
        self.origin = g.view.origin;
        let area = (g.area.cols, g.area.rows, self.caps.cell_px);
        if self.reported != Some(area) && g.area.cols > 0 && g.area.rows > 0 {
            self.link.report_area(area.0, area.1, area.2);
            self.reported = Some(area);
        }
        let presence = Presence {
            focused: self.focused,
            idle_ms: 0,
            visible_panes: Vec::new(),
            tray_expanded: false,
        };
        if self.presence.as_ref() != Some(&presence) {
            let idle = now.saturating_duration_since(self.last_input);
            self.link.presence(Presence {
                idle_ms: u64::try_from(idle.as_millis()).unwrap_or(u64::MAX),
                ..presence.clone()
            });
            self.presence = Some(presence);
        }
        self.last_render = now;
        let title = format!("{}: {}", self.session_name(), history::TITLE);
        if title != self.title {
            encode::title(&title, out);
            self.title = title;
        }
        // No pane is under the pointer: the outer terminal reports only
        // presses and releases.
        if self.any_motion {
            encode::mouse_any_motion(false, out);
            self.any_motion = false;
        }
        let (header, display, status_row) = self.history_rects(&g);
        if let Some(h) = &mut self.history {
            h.tick(now);
            h.layout(display.cols, display.rows, now);
        }
        // Key help and the programs list take their band above the status
        // line, as without the screen.
        let help_lines = self.help_lines();
        let band = if let Some(Overlay::Programs(p)) = &mut self.overlay {
            Some(p.band(usize::from(rows.saturating_sub(4)).max(3)))
        } else if matches!(self.overlay, Some(Overlay::Help)) {
            Some(tray::Band {
                cards: vec![0; help_lines.len()],
                lines: help_lines,
                selected: None,
            })
        } else {
            None
        };
        let (status, switches) = self.history_status(status_row, cols);
        let Some(h) = &self.history else {
            return;
        };
        let tray = match band {
            Some(b) => {
                let n = u16::try_from(b.lines.len())
                    .unwrap_or(u16::MAX)
                    .min(rows.saturating_sub(2));
                TrayBand {
                    top: status_row.saturating_sub(n),
                    lines: b.lines.into_iter().take(usize::from(n)).collect(),
                    selected: b.selected,
                }
            }
            None => {
                let (top, _) = h.top_line();
                TrayBand {
                    top: header.y,
                    lines: [top, h.sources_line(usize::from(header.cols))]
                        .into_iter()
                        .take(usize::from(header.rows))
                        .collect(),
                    selected: None,
                }
            }
        };
        let cursor = match &self.overlay {
            Some(Overlay::Prompt { .. } | Overlay::Ask { .. }) => {
                let w = status.banner.as_ref().map_or(0, |b| status::width(&b.text));
                Some(CursorSpot {
                    col: w.min(cols.saturating_sub(1)),
                    row: status_row,
                    visible: true,
                })
            }
            Some(_) => None,
            None => match (h.copy_cursor(), h.top_line().1) {
                (Some((r, c)), _) => Some(CursorSpot {
                    col: display.x + c,
                    row: display.y + r,
                    visible: true,
                }),
                (None, Some(caret)) if header.rows > 0 => Some(CursorSpot {
                    col: header.x
                        + u16::try_from(caret)
                            .unwrap_or(u16::MAX)
                            .min(cols.saturating_sub(1)),
                    row: header.y,
                    visible: true,
                }),
                _ => None,
            },
        };
        let view = PaneView {
            pane: history::DISPLAY_PANE,
            rect: display,
            origin: (0, 0),
            terminal: h.display(),
            scroll: h.scroll(),
            focused: false,
            selection: h.selection(),
            placeholders: true,
        };
        let scene = TuiScene {
            size: self.size,
            session_area: display,
            panes: vec![view],
            status,
            tray: Some(tray),
            letterbox: Vec::new(),
            cursor,
        };
        self.comp.set_foreign(false);
        self.comp.frame_at(&scene, &self.caps, now, out);
        drop(scene);
        self.geo = Geometry {
            status_row: Some(status_row),
            area: g.area,
            view: g.view,
            ..Geometry::default()
        };
        self.history_geo = Some((display, switches));
    }

    /// The status line under the History screen: a prompt, a question or
    /// a message as always; else the screen's status on the left and the
    /// two switches on the right, with where each lies.
    fn history_status(&self, row: u16, cols: u16) -> (StatusLine, Vec<SwitchHit>) {
        let banner_first = self.message.is_some()
            || matches!(
                self.overlay,
                Some(
                    Overlay::Prompt { .. }
                        | Overlay::Confirm { .. }
                        | Overlay::Ask { .. }
                        | Overlay::TrayPick { .. }
                        | Overlay::Programs(_)
                )
            );
        if banner_first {
            let (line, _) = self.status_line(&[], &self.geo, row, cols);
            return (line, Vec::new());
        }
        let Some(h) = &self.history else {
            return (StatusLine::default(), Vec::new());
        };
        let labels = h.switch_labels();
        let gap = 2u16;
        let total: u16 = labels
            .iter()
            .map(|(t, _)| status::width(t))
            .fold(0u16, |a, w| a.saturating_add(w))
            .saturating_add(gap.saturating_mul(u16::try_from(labels.len()).unwrap_or(0)));
        let mut col = cols.saturating_sub(total);
        let mut right = Vec::new();
        let mut hits = Vec::new();
        for (text, which) in labels {
            let w = status::width(&text);
            if col.saturating_add(w) > cols {
                break;
            }
            hits.push((col, col + w, which));
            right.push(StatusSegment {
                text,
                highlight: false,
                col: Some(col),
            });
            col = col.saturating_add(w + gap);
        }
        let room = hits.first().map_or(cols, |(s, _, _)| *s).saturating_sub(1);
        let (text, error) = h.status();
        let left = vec![StatusSegment {
            text: status::clip(&text, usize::from(room)),
            highlight: error,
            col: Some(0),
        }];
        (
            StatusLine {
                row: Some(row),
                left,
                right,
                ..StatusLine::default()
            },
            hits,
        )
    }

    fn help_lines(&self) -> Vec<String> {
        let mut v = vec![format!(
            " keys after {} (any key closes):",
            if self.cfg.prefix_label.is_empty() {
                "the prefix".to_owned()
            } else {
                self.cfg.prefix_label.clone()
            }
        )];
        let mut row = String::new();
        for (k, a) in &self.cfg.help {
            // Shown only where the window would appear.
            if !self.window_offered && actions::parse(a) == Some(Action::OpenAsWindow) {
                continue;
            }
            let item = format!("{k} {a}");
            if row.len() + item.len() + 3 > usize::from(self.size.0).max(20) {
                v.push(std::mem::take(&mut row));
            }
            row.push_str("   ");
            row.push_str(&item);
        }
        if !row.is_empty() {
            v.push(row);
        }
        // The actions with no key: run from the palette, or given a key in
        // `[client.prefix_keys]`.
        let bound: Vec<Action> = self
            .cfg
            .help
            .iter()
            .map(|(_, a)| a.as_str())
            .chain(self.cfg.direct.iter().map(|(_, a)| a.as_str()))
            .filter_map(actions::parse)
            .collect();
        let unbound: Vec<&str> = actions::PALETTE_IDS
            .iter()
            .copied()
            .filter(|id| actions::parse(id).is_some_and(|a| !bound.contains(&a)))
            .collect();
        if !unbound.is_empty() {
            let palette = self
                .cfg
                .help
                .iter()
                .find(|(_, a)| actions::parse(a) == Some(Action::Palette))
                .map(|(k, _)| k.clone());
            v.push(match palette {
                Some(k) => format!(" without a key, from the palette ({k}):"),
                None => " without a key:".to_owned(),
            });
            let mut row = String::new();
            for id in unbound {
                if !row.is_empty() && row.len() + id.len() + 3 > usize::from(self.size.0).max(20) {
                    v.push(std::mem::take(&mut row));
                }
                row.push_str("   ");
                row.push_str(id);
            }
            if !row.is_empty() {
                v.push(row);
            }
        }
        v
    }

    fn tab_labels(&self) -> Vec<TabLabel> {
        let Some(l) = &self.layout else {
            return Vec::new();
        };
        l.tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let focused = t.tree.focused();
                let title = t
                    .name
                    .clone()
                    .or_else(|| {
                        self.panes
                            .get(&focused)
                            .map(|p| lock(p.terminal()).title().to_owned())
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| self.facts.get(&focused).map(|f| f.program.clone()))
                    .unwrap_or_default();
                TabLabel {
                    title,
                    active: i == l.active,
                    zoomed: t.tree.zoomed().is_some(),
                    bell: t.bell,
                    activity: t.activity,
                }
            })
            .collect()
    }

    fn status_line(
        &self,
        tabs: &[TabLabel],
        g: &Geometry,
        row: u16,
        cols: u16,
    ) -> (StatusLine, Vec<(u16, u16, usize)>) {
        match &self.overlay {
            Some(Overlay::Programs(p)) => {
                return (status::banner(row, &p.banner(), true), Vec::new());
            }
            Some(Overlay::Prompt { label, edit, .. }) => {
                let mut text = format!("{label} {}", edit.shown());
                if let Some(PromptFor::Palette) = self.prompt_purpose()
                    && let Some(best) = actions::palette_matches(edit.text()).first()
                {
                    text = format!("{label} {}  → {best}", edit.shown());
                    return (status::banner(row, &text, true), Vec::new());
                }
                return (status::banner(row, &text, true), Vec::new());
            }
            Some(Overlay::Confirm { text, .. }) => {
                return (status::banner(row, text, true), Vec::new());
            }
            Some(Overlay::Ask { ticket, edit }) => {
                let suffix = match ticket.request.kind {
                    AskKind::Text => edit.shown(),
                    AskKind::Confirm => "(y/n)".into(),
                    AskKind::Notice => "(any key)".into(),
                };
                let text = format!("ssh: {} {suffix}", ticket.request.shown());
                return (status::banner(row, &text, true), Vec::new());
            }
            Some(Overlay::TrayPick { action }) => {
                let what = match action {
                    TrayAction::Restore(_) => "restore",
                    TrayAction::Dismiss => "dismiss",
                };
                let text = format!("{what} which task? arrows and Enter, 1-9, x dismiss, Esc");
                return (status::banner(row, &text, true), Vec::new());
            }
            Some(Overlay::Help) | None => {}
        }
        if let Some(c) = &self.copy {
            if let Some(s) = &c.search {
                let text = format!(
                    "{}{}",
                    if s.forward {
                        "search down: "
                    } else {
                        "search up: "
                    },
                    s.edit.shown()
                );
                return (status::banner(row, &text, true), Vec::new());
            }
            if let Some(m) = &c.message {
                return (status::banner(row, m, false), Vec::new());
            }
        }
        if let Some((m, _)) = &self.message {
            return (status::banner(row, m, false), Vec::new());
        }
        let focused = self.focused_pane();
        let mut input = BarInput {
            session: self.session_name(),
            host: self.info.host.clone(),
            tabs: tabs.to_vec(),
            tray: self
                .layout
                .as_ref()
                .map(|l| l.tray.iter().map(|c| c.state).collect())
                .unwrap_or_default(),
            jobs: focused.and_then(|p| self.jobs.get(&p)).map_or(0, Vec::len),
            mode: self.copy.as_ref().map(|_| "COPY".to_owned()),
            marks: BarMarks {
                viewport: g.view.clipped,
                shared: status::shared_text(
                    &self.roster,
                    self.link.guest_of().as_deref(),
                    self.info.role,
                ),
                // Held as the window's mark is (`crabitty_core::calm`).
                control: if self.link.guest_of().is_none() {
                    self.controls_hold
                        .mark(self.last_render)
                        .and_then(|h| control_mark_text(h.count, h.can_type))
                } else {
                    None
                },
                // Another account's session says how it is shared instead.
                read_only: self.info.role == Role::ReadOnly && self.link.guest_of().is_none(),
                connection: Some(self.info.state.clone()),
                ..BarMarks::default()
            },
            prefix: self.prefix.armed().then(|| self.cfg.prefix_label.clone()),
            // The folder the focused pane's program last reported (OSC 7),
            // as its mirror holds it; none when it never reported one.
            folder: focused
                .and_then(|p| self.panes.get(&p))
                .and_then(|p| {
                    lock(p.terminal())
                        .working_directory()
                        .map(|w| w.path.clone())
                })
                .map(|path| status::folder_text(&path, self.home.as_deref())),
            program: focused
                .and_then(|p| self.facts.get(&p))
                .map(|f| f.program.clone())
                .filter(|p| !p.is_empty()),
            ..BarInput::default()
        };
        self.bar.fill(&mut input, bar::wall_ms());
        status::build(self.bar.spec(), &input, row, cols)
    }

    /// Whether this client may manage the session (disconnect a program
    /// from it): attached read-write on a connection the daemon called an
    /// admin's. The daemon decides; this keeps the client from offering
    /// what it would refuse.
    fn may_manage(&self) -> bool {
        self.info.role != Role::ReadOnly && self.link.admin() && self.link.guest_of().is_none()
    }

    fn prompt_purpose(&self) -> Option<&PromptFor> {
        match &self.overlay {
            Some(Overlay::Prompt { purpose, .. }) => Some(purpose),
            _ => None,
        }
    }

    /// Forgets the last frame: the next one repaints everything.
    pub fn invalidate(&mut self) {
        self.comp.invalidate();
        self.title.clear();
    }

    /// The commands that remove the client's images (before leaving).
    pub fn release(&mut self, out: &mut Vec<u8>) {
        self.comp.release(out);
    }

    /// Cancels every waiting askpass prompt (the client is ending).
    pub fn cancel_prompts(&mut self) {
        let mut all: Vec<Overlay> = self.overlay.take().into_iter().collect();
        all.extend(self.queue.drain(..));
        for o in all {
            if let Overlay::Ask { ticket, .. } = o {
                ticket.answer(None);
            }
        }
    }

    /// The last frame (tests).
    #[must_use]
    pub fn last_frame(&self) -> Option<&crate::encode::Frame> {
        self.comp.last_frame()
    }

    /// Accent colour in use (tests).
    #[must_use]
    pub fn accent(&self) -> OuterColor {
        self.cfg.theme.accent.fg
    }

    /// When the next timed change is due: a message expiring, or the 1 Hz
    /// clock of elapsed times while the tray band shows them (spec 9.8).
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        let msg = self.message.as_ref().map(|(_, at)| *at + MESSAGE_TIME);
        let clock = self
            .tray_shown()
            .then(|| self.last_render + Duration::from_secs(1));
        // The status line's time items and its commands on this machine.
        let bar = (self.cfg.status != StatusPosition::Off)
            .then(|| self.bar.deadline(self.last_render))
            .flatten();
        // A search typed in the History screen, sent after its pause.
        let typed = self.history.as_ref().and_then(HistoryScreen::deadline);
        // The programs mark leaves at the end of its hold.
        let held = self.controls_hold.next_change(self.last_render);
        [msg, clock, bar, typed, held].into_iter().flatten().min()
    }

    /// The focused pane's engine (tests).
    #[must_use]
    pub fn focused_terminal(&self) -> Option<std::sync::Arc<std::sync::Mutex<Terminal>>> {
        self.focused_pane()
            .and_then(|p| self.panes.get(&p))
            .map(|p| p.terminal().clone())
    }
}

/// The character a key types, for single-key answers.
fn typed_char(ev: &KeyEvent) -> Option<char> {
    if ev.mods.contains(Modifiers::CTRL) || ev.mods.contains(Modifiers::ALT) {
        return None;
    }
    if let Some(c) = ev.text.chars().next() {
        return Some(c);
    }
    match ev.key {
        Key::Char(c) if ev.mods.contains(Modifiers::SHIFT) => {
            Some(ev.shifted.unwrap_or_else(|| c.to_ascii_uppercase()))
        }
        Key::Char(c) => Some(c),
        Key::Named(_) => None,
    }
}

/// What the status line says when a pane or tab left as the session
/// `name`.
#[must_use]
pub fn detached_text(name: &str) -> String {
    format!("Detached as '{}'.", status::clip(name, 64))
}

/// What the client says on leaving when its session was brought into the
/// session `into`: where its tabs and panes are, and how to reach them.
#[must_use]
pub fn merged_text(into: &str) -> String {
    let name = status::clip(into, 64);
    if valid_session_name(&name) {
        format!(
            "This session was brought into '{name}'. To reach it: {} attach -t {name}",
            crabitty_brand::BINARY_NAME
        )
    } else {
        format!("This session was brought into '{name}'.")
    }
}

/// A session name after a program's name (`vim` from `/usr/bin/vim`),
/// for a pane that leaves as a session of its own; `None` when nothing of
/// it fits the name rule.
#[must_use]
pub fn name_after(program: &str) -> Option<String> {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    let name: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    valid_session_name(&name).then_some(name)
}

/// One session in the list of what ending every session would end:
/// `name` and, when programs other than a shell run in it, `(a, b)`.
fn end_all_entry(e: &EndAllEntry) -> String {
    let name = status::clip(&e.name, 32);
    if e.programs.is_empty() {
        return name;
    }
    let programs: Vec<String> = e
        .programs
        .iter()
        .take(3)
        .map(|p| status::clip(p, 16))
        .collect();
    let more = if e.programs.len() > 3 { ", …" } else { "" };
    format!("{name} ({}{more})", programs.join(", "))
}

/// The prompt that lists what ending every session would end and asks for
/// the word.
#[must_use]
pub fn end_all_label(list: &[EndAllEntry]) -> String {
    let shown: Vec<String> = list.iter().map(end_all_entry).collect();
    let what = status::clip(&shown.join(", "), 160);
    let n = list.len();
    let sessions = if n == 1 { "session" } else { "sessions" };
    format!("This ends {n} {sessions}: {what}. Type {END_ALL_WORD} to end them:")
}

/// What the client says on leaving after ending every session: what ended
/// and what did not.
#[must_use]
pub fn end_all_text(r: &EndAllReport) -> String {
    let names = |v: &[String]| -> String {
        let all: Vec<String> = v.iter().map(|n| status::clip(n, 32)).collect();
        status::clip(&all.join(", "), 400)
    };
    let mut out = if r.ended.is_empty() {
        "No session was ended.".to_owned()
    } else {
        format!("Ended {} session(s): {}.", r.ended.len(), names(&r.ended))
    };
    if !r.refused.is_empty() {
        let kept: Vec<String> = r
            .refused
            .iter()
            .map(|(n, why)| format!("{} ({})", status::clip(n, 32), status::clip(why, 120)))
            .collect();
        out.push_str(&format!(
            " Not ended: {}.",
            status::clip(&kept.join("; "), 600)
        ));
    }
    if !r.appeared.is_empty() {
        out.push_str(&format!(
            " Started meanwhile and left running: {}.",
            names(&r.appeared)
        ));
    }
    out
}

/// Spec 8.2's session name rule.
#[must_use]
pub fn valid_session_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
