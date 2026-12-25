//! One terminal window's state on the UI thread: tabs of split panes
//! (`docs/specs/daily-driver.md` sections 3 and 4; ADR 0126).
//!
//! A window holds tabs; a tab holds a [`SplitTree`] of panes; every pane
//! keeps its own engine, threads, selection, scroll position, title,
//! working directory, bell, activity and prompt timing ([`PaneState`]).
//! The window has one renderer (fonts, glyph cache and atlas shared by its
//! panes), the chrome model and the per-window input state.
//!
//! **Phase 2 compatibility.** With one tab of one pane and no strip the
//! window takes exactly the Phase 2 path: the renderer's single view
//! ([`Renderer::capture`] / `prepare_frame`) fills the surface, and input,
//! resizing and DECCOLM behave as before. Everything else goes through
//! the multi-view scene ([`Renderer::capture_view`] / `prepare_scene`).
//!
//! Modules: `input` (keys, mouse, wheel, IME and the strip), `actions`
//! (`perform`, tabs, splits, closing), `events` (wakes, pane events,
//! config reloads), `overlays` (palette and search bars), `toast` (short
//! confirmations over the content), `services` (notifications, links,
//! themes, targeted font fallback, moving tabs between windows),
//! `status_bar` (the bar of `[status_bar]`: what it shows, its figures and
//! commands, its clicks). The window's bands (strip, bar, panes, tray) come
//! from one place, [`Bands`].

mod actions;
mod applied;
mod auto;
mod calm;
#[cfg(test)]
mod calm_tests;
mod close;
mod controls;
#[cfg(test)]
mod controls_tests;
mod events;
#[cfg(test)]
mod fallback_tests;
#[cfg(test)]
mod follow_tests;
mod input;
mod local_events;
#[cfg(test)]
mod local_events_tests;
mod model;
#[cfg(test)]
mod model_tests;
mod moves;
#[cfg(test)]
mod moves_tests;
mod opacity;
mod overlays;
mod overview;
pub mod overview_model;
#[cfg(test)]
mod overview_tests;
mod park;
mod plugin_glue;
#[cfg(test)]
mod plugin_tests;
mod plugins;
#[cfg(test)]
mod pointer_tests;
mod promote;
// Real programs through `/bin/sh`: every Unix.
#[cfg(all(test, unix))]
mod promote_tests;
pub mod reach;
mod registry;
#[cfg(all(test, target_os = "linux"))]
mod registry_tests;
#[cfg(test)]
mod reload_tests;
mod restored;
mod services;
mod session;
pub mod session_picker;
#[cfg(test)]
mod session_tests;
mod sessions_ui;
#[cfg(test)]
mod ssh_tests;
mod status_bar;
#[cfg(test)]
mod status_bar_tests;
#[cfg(test)]
mod strip_tests;
mod tab_drag;
#[cfg(test)]
mod tab_drag_tests;
#[cfg(test)]
mod texts_tests;
mod title;
mod toast;
mod views;
#[cfg(test)]
mod views_tests;
mod wheel;

pub use auto::{
    FellBack, Kept, SESSION_TAB_MOVE_REFUSED, fell_back_quietly, fell_back_reason, fell_back_text,
};
pub use close::{CloseState, QuitPlan, quit_plan};
pub(crate) use promote::next_window_name;
pub use registry::DesktopPlace;
pub use services::DetachedTab;
pub use tab_drag::TabDragEnd;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_render::{
    Backend, BackendError, CaptureOutcome, ChromeItem, GridGeometry, GridWindow, Highlight,
    HighlightKind, Preedit, RectKind, Renderer, Scene, SceneView, Span, SurfaceSize, ViewInput,
    ViewKey, Viewport,
};
use crabitty_text::{Discovery, FontSystem};
use crabitty_vt_core::event::ClipboardRequestId;
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::{Key, MouseButton};
use crabitty_vt_core::term::WorkingDirectory;

use crate::action::ActionRegistry;
use crate::chrome::{
    CaptionButton, CaptionMode, ChromeColors, ChromeHit, ChromeModel, ChromeState, StripLayout,
    TabChrome, TabProgress,
};
use crate::instance::{CommandLog, PaneSpawner, ProcessState, StartupInfo};
use crate::keybind::Keymap;
use crate::layout::{
    Layout, LayoutParams, MIN_CELLS, PaneId, Rect, SplitPath, SplitTree, TabId, WindowId,
};
use crate::links::LinkHover;
use crate::notify::CommandClock;
use crate::palette::Palette;
use crate::search::SearchBar;
use crate::selection::Selection;
use crate::startup::Startup;
use crate::{
    ClipboardKind, CoreError, Host, Pane, PointerShape, ProgramPointer, PromptId, apply, cache,
    trace,
};

/// What one [`TerminalWindow::render`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderReport {
    /// Something visible changed since the previous frame. The frame is
    /// drawn either way (GtkGLArea needs the whole area every frame); while
    /// a synchronized update holds, it shows the previous state.
    pub drew: bool,
    /// The frame contained program output for the first time (startup
    /// trace mark `first_content_presented` follows on presentation).
    pub first_content: bool,
    /// Render again no later than this (synchronized-update timeout, the
    /// end of a toast); the shell schedules a wake or a redraw.
    pub wake_at: Option<Instant>,
}

/// How long a warnings banner stays (renderer spec section 11.4).
const WARNING_BANNER: Duration = Duration::from_secs(10);

/// Selection autoscroll step interval (our choice).
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Most lines one autoscroll step moves.
const AUTOSCROLL_MAX_LINES: i64 = 20;

/// Poll interval for background font discovery (a backstop: finished
/// jobs wake the window themselves).
const DISCOVERY_POLL: Duration = Duration::from_millis(50);

/// A font discovery or fallback job running longer than this is given up
/// on for drawing: clusters waiting for it draw the replacement box
/// (daily-driver spec 14.3: a waiting cluster never stays blank).
const DISCOVERY_OVERDUE: Duration = Duration::from_secs(10);

/// The remembered-fallback cache, next to the startup cache (text crate
/// `remember`; daily-driver spec 14.3).
pub const FALLBACK_CACHE_FILE_NAME: &str = "font-fallback-v1.txt";

/// Output in a tab hidden for less than this does not set its activity
/// marker (spec section 3.7, our choice: a prompt redraw is not activity).
pub const ACTIVITY_GRACE: Duration = Duration::from_secs(2);

/// View state of panes not drawn for this long is dropped (spec section
/// 3.4, our choice); showing the tab again re-captures.
pub const VIEW_RETENTION: Duration = Duration::from_secs(30);

/// Panes of one window whose reported folder the shell has not asked for
/// yet; a further pane's report waits for the next ask (our choice: the
/// shell asks at every wake).
pub const MAX_REPORTED_FOLDERS: usize = 64;

/// A pane's PTY gets a new size only once the size has stayed the same
/// this long, so the sizes of a drag coalesce into its last one. The engine
/// follows every frame. A shell redraws its prompt for every size it is
/// told, and a redraw that arrives after the engine moved on to another
/// width wraps where the shell did not expect it and leaves rows behind;
/// with the debounce the shell draws once, for the size the engine has.
/// (kitty documents the same choice, `resize_debounce_time`, 0.1 s.)
pub const PTY_RESIZE_DEBOUNCE: Duration = Duration::from_millis(100);

/// How often the foreground program of a pane whose shell sends no prompt
/// marks is read for its tab title (our choice).
const FOREGROUND_POLL: Duration = Duration::from_secs(2);

/// The mouse grabs a divider within this many logical pixels (spec 3.3).
const DIVIDER_GRAB: f64 = 3.0;

#[derive(Clone, Debug, PartialEq, Eq)]
enum BannerKind {
    /// Config errors: until clicked or the next good load.
    Error,
    /// Config warnings and refused actions: 10 s.
    Warning,
}

#[derive(Clone, Debug)]
struct Banner {
    text: String,
    until: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadPurpose {
    Paste,
    Osc52(ClipboardRequestId),
    /// A session pane's OSC 52 read the user allowed (the link's request
    /// id; remote-sessions spec 5.8).
    Session(u64),
}

/// Fonts for background discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum DiscoveryPlan {
    /// The system's fonts (fontique), after the first frame.
    #[default]
    System,
    /// Only these files (tests, hermetic runs).
    Files(Vec<PathBuf>),
    /// None.
    Off,
}

/// Things that start after the first frame (renderer spec section 12).
#[derive(Debug, Default)]
struct Background {
    startup: Option<StartupInfo>,
    plan: DiscoveryPlan,
    started: bool,
    discovery: Option<Discovery>,
    /// When `discovery` started, and whether it was declared overdue.
    discovery_since: Option<Instant>,
    /// A targeted fallback search, or the load of remembered fallback
    /// faces (daily-driver spec 14.3), and when it started.
    fallback: Option<Discovery>,
    fallback_since: Option<Instant>,
    /// The remembered-fallback cache file (`None`: nothing remembered).
    fallback_cache: Option<PathBuf>,
    /// Attached to an instance: the process runs the watcher and the
    /// cache verifier.
    managed: bool,
    /// The profile detection cache, next to the startup cache (`None`:
    /// detection runs without a cache).
    detect_cache: Option<PathBuf>,
}

/// Mouse state between events.
#[derive(Clone, Debug, Default)]
struct MouseState {
    /// The button held down, for motion reports.
    held: Option<MouseButton>,
    /// Last reported cell (motion is reported once per cell).
    last_cell: Option<(u16, u16)>,
    /// A selection drag is in progress in this pane.
    selecting: Option<PaneId>,
    /// Fractional wheel lines not yet used.
    scroll_accum: f64,
    /// Fractional horizontal wheel columns not yet used.
    hscroll_accum: f64,
    /// How fast the wheel has been turning (`mouse.scroll_acceleration`).
    pace: wheel::WheelPace,
    /// Selection autoscroll while a drag is above (`> 0`, lines per step
    /// towards older output) or below (`< 0`) the grid.
    autoscroll: i64,
    /// When the next autoscroll step is due.
    autoscroll_at: Option<Instant>,
    /// The pointer during a selection drag, in physical pixels.
    drag_pos: (f64, f64),
    /// A divider being dragged (tab, split).
    divider: Option<(TabId, SplitPath)>,
    /// A tab being dragged to reorder.
    tab_drag: Option<TabId>,
    /// Whether that drag left the strip (`tab_drag`).
    tab_drag_out: tab_drag::DragOut,
    /// Where a tab dragged over this window would land: the x of the
    /// mark in the strip (physical pixels), while one is shown.
    drop_mark: Option<u32>,
    /// The release of a press the window took for itself (an edge marker,
    /// a link, a job chip, the right-click kept for the menu) is not
    /// passed on either.
    swallow: Option<MouseButton>,
    /// The pane a program's own press went to: the motion and the release
    /// of that button go there, wherever the pointer is by then.
    held_in: Option<PaneId>,
    /// The pointer position, physical pixels.
    pos: (f64, f64),
    /// The right button while a program reports the mouse (`input`).
    right: input::RightButton,
    /// What focus follows the pointer needs to know (`input`).
    hover: input::PointerFocus,
}

/// Prompt timing from OSC 133 marks (spec section 7.1).
#[derive(Clone, Debug, Default)]
struct PromptTiming {
    input: Option<Instant>,
    output: Option<Instant>,
    cwd: Option<String>,
    /// The row of the `B` mark.
    input_row: Option<RowId>,
    /// The command line (B..C), once `C` arrived.
    command: Option<String>,
    /// The command running since `C`, for plugins' capture events; kept
    /// across `B` (only `A`, `C`, `D` or the pane's end close it).
    running: Option<Box<crate::instance::RunningCommand>>,
}

/// One pane and everything the window keeps about it.
pub(crate) struct PaneState {
    pane: Pane,
    selection: Option<Selection>,
    /// Viewport top while scrolled back; `None` at the bottom.
    scroll_top: Option<RowId>,
    /// The program exited (and the pane holds, or is closing).
    exited: Option<Option<ExitStatus>>,
    /// The hold banner of an exited pane.
    exit_banner: Option<String>,
    /// OSC 0/2 title, control characters removed.
    title: String,
    /// The program's file name (title fallback).
    program: String,
    /// The profile it was started with.
    profile: Option<String>,
    /// Shell integration was injected (spec 7): prompt marks are expected.
    integrated: bool,
    /// That profile's title.
    profile_title: Option<String>,
    /// Started in WSL: never inherit a directory into it (spec 3.6).
    wsl: bool,
    /// OSC 7 directory, as reported (untrusted).
    cwd: Option<WorkingDirectory>,
    /// OSC 9;4 progress.
    progress: Option<TabProgress>,
    /// Cell pixels last given to the engine.
    cell_pixels: (u16, u16),
    /// The PTY size last applied.
    pty_sent: Option<WinSize>,
    /// A PTY size held back by [`PTY_RESIZE_DEBOUNCE`], and when the size
    /// last changed.
    pty_pending: Option<(WinSize, Instant)>,
    prompt: PromptTiming,
    /// When this pane was last drawn (view retention).
    last_drawn: Option<Instant>,
    /// The search bar, while open (spec section 5).
    search: Option<SearchBar>,
    /// Times commands for notifications (spec section 11.1).
    clock: CommandClock,
    /// The pointer shape the program chose (OSC 22).
    program_pointer: Option<ProgramPointer>,
    /// The shell's job table and the typing gate
    /// (`docs/specs/background-tasks.md` 7).
    jobs: crate::jobs::PaneJobs,
    /// The terminal's foreground program as the system reports it
    /// (`argv`), for the tab title of shells that send no prompt marks.
    foreground: Option<Vec<String>>,
    /// When to read [`foreground`](Self::foreground) again.
    foreground_due: Option<Instant>,
    /// The shell sent an OSC 133 mark: its command lines name the
    /// foreground program, so the system is not asked.
    marks_seen: bool,
    /// Input kept while a hand-over holds the window's input
    /// (`promote`); `None` when input goes straight to the pane.
    hold: std::sync::Mutex<Option<promote::Wiped>>,
    /// The connection this window started in the pane, when it is one
    /// (`events`: its fact, marks mode, flood rule and fast failure).
    ssh: Option<Box<crate::instance::ViaPane>>,
    /// Entries under the running command (`events`).
    inner: crate::instance::InnerCommands,
}

impl PaneState {
    fn new(pane: Pane) -> Self {
        let launch = pane.launch().clone();
        Self {
            pane,
            selection: None,
            scroll_top: None,
            exited: None,
            exit_banner: None,
            title: String::new(),
            program: launch.program,
            profile: launch.profile,
            integrated: launch.integrated,
            profile_title: None,
            wsl: false,
            cwd: None,
            progress: None,
            cell_pixels: (0, 0),
            pty_sent: None,
            pty_pending: None,
            prompt: PromptTiming::default(),
            last_drawn: None,
            search: None,
            clock: CommandClock::default(),
            program_pointer: None,
            jobs: crate::jobs::PaneJobs::with_token(launch.jobs_token),
            foreground: None,
            foreground_due: None,
            marks_seen: false,
            hold: std::sync::Mutex::new(None),
            ssh: launch
                .remote
                .map(|r| Box::new(crate::instance::ViaPane::new(r, Instant::now()))),
            inner: crate::instance::InnerCommands::default(),
        }
    }

    fn scroll_back_in(&self, t: &crabitty_vt_core::Terminal) -> u32 {
        let Some(top) = self.scroll_top else { return 0 };
        let grid = t.grid();
        let bottom = grid.active_row_id(0).0;
        let top = top.0.max(grid.oldest_row_id().0);
        let sb = bottom.saturating_sub(top).min(grid.history_len() as u64);
        sb as u32
    }

    fn viewport_top(&self, t: &crabitty_vt_core::Terminal) -> RowId {
        RowId(t.grid().active_row_id(0).0 - u64::from(self.scroll_back_in(t)))
    }

    fn scroll_by(&mut self, lines: i64) {
        let t = self.pane.lock();
        let hist = t.grid().history_len() as i64;
        let sb = (i64::from(self.scroll_back_in(&t)) + lines).clamp(0, hist);
        let bottom = t.grid().active_row_id(0).0;
        drop(t);
        self.scroll_top = (sb > 0).then(|| RowId(bottom - sb as u64));
    }

    /// Runs `f` on the locked terminal and writes any replies it produced.
    fn with_term<R>(&self, f: impl FnOnce(&mut crabitty_vt_core::Terminal) -> R) -> R {
        let mut replies = Vec::new();
        let r = {
            let mut t = self.pane.lock();
            let r = f(&mut t);
            t.take_replies(&mut replies);
            r
        };
        self.pane.write(replies);
        r
    }
}

/// What a close confirmation is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseTarget {
    Pane(PaneId),
    Tab(TabId),
    /// Every tab but this one (`close_other_tabs`).
    OtherTabs(TabId),
    Window,
    /// A parked pane (`dismiss_parked`; background-tasks spec 5).
    Parked(PaneId),
}

/// What a [`Host::confirm`] question is about.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Close(CloseTarget),
    /// The question of `Host::ask_close`: what closing the window does
    /// with its programs (`close`).
    CloseWindow,
    /// Open this link target once allowed (spec section 14.2).
    Link(String),
    /// A plugin's yes/no prompt (plugins spec 6.6).
    PluginConfirm {
        plugin: String,
        prompt: u64,
    },
    /// A plugin's multi-line paste, once confirmed
    /// (`clipboard.confirm_multiline_paste`, plugins spec 6.4).
    PluginPaste {
        pane: PaneId,
        text: String,
    },
    /// A session intent the daemon wants confirmed, resent with
    /// `confirmed = true` on yes (remote-sessions spec 5.6).
    SessionIntent(crabitty_session_proto::intent::Intent),
    /// A daemon plugin's or grant's question (`ConfirmRequest`).
    SessionConfirm(u64),
    /// A session pane's clipboard read (spec 5.8).
    SessionClipboard {
        id: u64,
        kind: ClipboardKind,
    },
    /// Kill the session (spec 10.1).
    KillSession,
    /// End these idle detached sessions on a daemon (its SSH alias;
    /// `None` the local one).
    EndIdle {
        host: Option<String>,
        sessions: Vec<(crabitty_session_proto::ids::SessionId, String)>,
    },
    /// An SSH yes/no prompt (spec 7.2).
    Askpass(u64),
    /// "Pair again" for a paired daemon whose key changed
    /// (supporter-services 7.7): opens the pairing dialog.
    PairAgain,
    /// Disconnect the program with this control id from the session
    /// (session-control 4.4).
    DisconnectProgram(u64),
}

/// The palette while it is open.
#[derive(Debug)]
struct PaletteState {
    palette: Palette,
    /// Themes mode previews colours; closing without running restores
    /// the configuration's.
    previewing: bool,
}

/// The hovered link (spec section 14.2).
#[derive(Clone, Debug, Default)]
struct LinkState {
    /// The pane the pointer is over.
    pane: Option<PaneId>,
    /// The cell, viewport coordinates.
    cell: Option<(u16, u16)>,
    hover: LinkHover,
    /// The link modifier was held at the last pointer event.
    held: bool,
}

/// One window: tabs of split panes.
///
/// Every method runs on the UI thread. The shell calls:
/// - [`handle_input`](Self::handle_input) for every translated input event;
/// - [`surface_changed`](Self::surface_changed) on resize and scale change;
/// - [`on_wake`](Self::on_wake) when its [`Waker`](crate::Waker) fires or a
///   scheduled wake is due;
/// - [`render`](Self::render) from its draw callback;
/// - Phase 3: [`chrome_hit`](Self::chrome_hit) for hit tests of a drawn
///   caption, [`answer_prompt`](Self::answer_prompt),
///   [`menu_selected`](Self::menu_selected),
///   [`notification_activated`](Self::notification_activated) and
///   [`file_picked`](Self::file_picked) to answer [`Host`] requests, and
///   [`close_requested`](Self::close_requested) when the user closes the
///   native window.
pub struct TerminalWindow {
    /// A hand-over to the session daemon in progress (`promote`). The
    /// first field, so it is dropped before the panes: its drop decides
    /// whether theirs may signal the programs.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    promote: Option<Box<promote::Promote>>,
    /// This window's own way to the daemon for a hand-over, instead of
    /// the process's.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    handover: Option<Arc<dyn crate::session::handover::HandoverConnector>>,
    /// The window's name (`promote`): the session it becomes has it.
    name: promote::WindowName,
    /// The window's place among its process's windows (`reach`).
    reach: reach::Place,
    id: WindowId,
    /// Tabs, split trees, focus, zoom, markers and parked panes: the
    /// layout model shared with session windows (`model`).
    model: model::Model,
    panes: HashMap<PaneId, PaneState>,
    renderer: Renderer,
    /// What the window shows: `file_config` with its profile's look
    /// ([`config`](TerminalWindow::config)).
    config: Config,
    /// The configuration of the files, as the last load gave it.
    file_config: Config,
    /// The profile of the window's first pane, whose font and opacity the
    /// window takes (`profile::window_config`).
    window_profile: Option<String>,
    keymap: Keymap,
    preedit: Option<Preedit>,
    focused: bool,
    blink_on: bool,
    next_blink: Option<Instant>,
    banner: Option<Banner>,
    /// The confirmation showing (`toast`).
    toast: Option<toast::Toast>,
    /// A toast appeared, was replaced or went since the last frame.
    toast_changed: bool,
    /// The background opacity an opacity action last saved, in percent,
    /// and when: the next step starts from it until the reload shows it.
    opacity_saved: Option<(u8, Instant)>,
    font_size: Option<f32>,
    next_token: u64,
    reads: HashMap<u64, (PaneId, ReadPurpose)>,
    prompt: Option<(PromptId, PaneId, ClipboardRequestId, ClipboardKind)>,
    pending_prompt_read: Option<(PaneId, ClipboardRequestId, ClipboardKind)>,
    closes: HashMap<PromptId, Pending>,
    /// What a close request left behind for the next one (`close`).
    closing: close::Closing,
    mouse: MouseState,
    pointer: PointerShape,
    consumed_keys: HashSet<Key>,
    frames: u64,
    first_content_done: bool,
    ime_area: Option<[u32; 4]>,
    background: Background,
    /// The window title last sent to the host.
    title: String,
    /// The taskbar progress last sent to the host.
    progress: Option<TabProgress>,
    redraw_pending: bool,
    /// A DECCOLM size request is out; the shell answers with
    /// `surface_changed` (or never, when it cannot resize: maximised).
    awaiting_surface: bool,
    /// [`PTY_RESIZE_DEBOUNCE`] unless a test changed it.
    pty_debounce: Duration,
    /// How tab titles are made (`tabs.title`).
    title_mode: title::TitleMode,
    caption: CaptionMode,
    maximized: bool,
    fullscreen: bool,
    /// The monitor and what the desktop told of the window's place.
    place: registry::KnownPlace,
    /// A key or composed text has gone to this window (`restored`).
    touched: bool,
    chrome_state: ChromeState,
    /// The strip and caption are drawn without their opaque bar, so a
    /// system backdrop shows through (Windows Mica, Mica Alt, Acrylic;
    /// daily-driver spec 4.3, 16). Default false.
    transparent_strip: bool,
    /// The shell shows the window as glass
    /// ([`set_glass`](TerminalWindow::set_glass)). Default false.
    glass: bool,
    /// Strip height last reported through `Host::chrome_changed`.
    strip_height: u32,
    spawner: Option<PaneSpawner>,
    injected: Vec<OsString>,
    commands: Arc<CommandLog>,
    /// Built-in and dynamic actions (profiles, themes).
    registry: ActionRegistry,
    /// What the windows of the process share.
    process: ProcessState,
    /// The theme list generation the registry holds.
    themes_seen: u64,
    /// The detected-profiles generation the registry holds.
    profiles_seen: u64,
    palette: Option<PaletteState>,
    link: LinkState,
    /// The plugin host as this window sees it (`plugins`).
    plugin: plugins::WindowPlugins,
    plugin_ui: plugin_glue::PluginUiState,
    /// Plugins' views shown as tabs of this window (`views`).
    views: views::ViewTabs,
    /// The parked panes as the window shows them
    /// (`docs/specs/background-tasks.md`): order, state and markers follow
    /// the model's tray (`park::sync_tray`); previews, times and the
    /// expanded flag are the window's own.
    tray: crate::park::Tray,
    /// Pointer and timer state of the tray band.
    tray_ui: park::TrayUi,
    /// A session window's link (`session`; remote-sessions spec 10.1);
    /// `None` for a local window.
    session: Option<Box<session::SessionView>>,
    /// The banner shown is the session's state banner.
    session_state_banner_shown: bool,
    /// Session clipboard reads waiting for the host (token, kind).
    pending_session_reads: Vec<(u64, ClipboardKind)>,
    /// The session picker and host listing (`sessions_ui`).
    sessions_ui: sessions_ui::SessionsUi,
    /// The list of programs that control the session, while open
    /// (`controls`).
    programs_ui: controls::ProgramsUi,
    /// The calm rules of the status pills: the programs mark's hold and
    /// each pill's room (`calm`).
    calm: calm::CalmState,
    /// Local panes' events for the GUI's rule engine
    /// (`local_events`; remote-sessions spec 12.3).
    local: local_events::LocalState,
    /// The overview, while it fills the window instead of the panes
    /// (`overview`; remote-sessions spec 32).
    overview: Option<Box<overview::OverviewState>>,
    /// Panes whose shell reported another folder since the shell last
    /// asked, each with its latest folder (`events`); ordinary windows
    /// only, at most [`MAX_REPORTED_FOLDERS`].
    reported_folders: Vec<(PaneId, PathBuf)>,
    /// Why the window became an ordinary window in place of a session, as
    /// the link or the connector said it (`auto`): the notice says it in
    /// plain words, this keeps the words for logs and tests.
    fell_back_why: Option<String>,
    /// The status bar (`[status_bar]`): its spec, where its figures and
    /// command lines come from, and the line last drawn (`status_bar`).
    bar: status_bar::BarState,
    /// Moving panes and tabs to another tab or window: the list open, the
    /// moves sent and the questions asked (`moves`).
    moves: moves::MoveState,
}

/// The window's horizontal bands, physical pixel heights, top to bottom:
/// the tab strip, a status bar at the top, the panes (what is left), the
/// tray of parked panes and a status bar at the bottom. Every part of the
/// window that needs the panes' area or one of the bands asks one of
/// these, so a band added or taken away moves everything else with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Bands {
    /// The tab strip (0 when hidden).
    pub(crate) strip: u32,
    /// A status bar under the strip (0 unless `[status_bar] show = "top"`).
    pub(crate) bar_top: u32,
    /// A status bar along the bottom edge (0 unless `show = "bottom"`).
    pub(crate) bar_bottom: u32,
    /// The tray band, above a bottom bar (0 when hidden).
    pub(crate) tray: u32,
}

impl Bands {
    /// Where the panes' area starts.
    pub(crate) fn top(&self) -> u32 {
        self.strip + self.bar_top
    }

    /// The panes' area of a `width` × `height` surface.
    pub(crate) fn content(&self, width: u32, height: u32) -> Rect {
        let top = self.top();
        [
            0,
            top,
            width,
            height.saturating_sub(top + self.tray + self.bar_bottom),
        ]
    }

    /// The area between the strip and top bar above and the bottom bar
    /// below, the tray's band included: what the overview fills.
    pub(crate) fn between_bars(&self, width: u32, height: u32) -> Rect {
        let top = self.top();
        [0, top, width, height.saturating_sub(top + self.bar_bottom)]
    }

    /// The status bar's box, when it shows.
    pub(crate) fn bar(&self, width: u32, height: u32) -> Option<Rect> {
        if self.bar_top > 0 {
            Some([0, self.strip, width, self.bar_top])
        } else if self.bar_bottom > 0 {
            Some([
                0,
                height.saturating_sub(self.bar_bottom),
                width,
                self.bar_bottom,
            ])
        } else {
            None
        }
    }

    /// The tray's band, when it shows: right above a bottom bar.
    pub(crate) fn tray_band(&self, width: u32, height: u32) -> Option<Rect> {
        (self.tray > 0).then(|| {
            [
                0,
                height.saturating_sub(self.bar_bottom + self.tray),
                width,
                self.tray,
            ]
        })
    }
}

impl std::fmt::Debug for TerminalWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalWindow")
            .field("id", &self.id)
            .field("tabs", &self.model.len())
            .field("panes", &self.panes.len())
            .field("geometry", &self.renderer.geometry())
            .finish_non_exhaustive()
    }
}

fn strip_controls(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

impl TerminalWindow {
    /// Assembles a window from a pane spawned early and a renderer created
    /// once the surface (and so the scale) is known. The window has one
    /// tab holding `pane`.
    pub fn new(config: Config, pane: Pane, renderer: Renderer) -> Self {
        let id = PaneId::next();
        let mut panes = HashMap::new();
        panes.insert(id, PaneState::new(pane));
        let model = model::Model::new(id, TabId::next());
        let mut w = Self::assemble(config, model, panes, renderer);
        w.adopt_first_pane(id);
        w
    }

    /// The first pane's start (its [`PaneLaunch`](crate::PaneLaunch)): the
    /// profile's title and WSL flag, and a warning banner for an unknown
    /// `--profile` or a failed integration injection.
    fn adopt_first_pane(&mut self, id: PaneId) {
        let launch = self.state(id).pane.launch().clone();
        let config = match launch.profile.as_deref() {
            Some(p) => {
                crate::profile::pane_config(&self.config, Some(p), &self.process.detected(), None)
                    .map(|(_, c)| c)
                    .unwrap_or_else(|_| self.config.clone())
            }
            None => self.config.clone(),
        };
        let title = self.profile_title_of(launch.profile.as_deref());
        self.name_after_profile(launch.profile.as_deref());
        if let Some(st) = self.panes.get_mut(&id) {
            st.profile_title = title;
            st.wsl = crate::profile::is_wsl(launch.profile.as_deref(), &config);
        }
        self.model.set_profile(id, launch.profile.clone());
        self.report_launch(&launch);
        self.take_profile_look(launch.profile);
    }

    /// The window takes the look of `profile`, its first pane's: its
    /// configuration becomes [`profile::window_config`](crate::profile::window_config)
    /// of the files' one, and the fonts and the renderer's options follow
    /// at once (the window was made with the files' look). Reloads keep it
    /// (`config_reloaded`).
    fn take_profile_look(&mut self, profile: Option<String>) {
        self.window_profile = profile;
        let config = self.window_config_of(&self.file_config);
        if config == self.config {
            return;
        }
        let fonts_changed = config.font != self.config.font;
        self.config = config;
        if fonts_changed {
            let fc = apply::font_config(&self.config, self.font_size);
            match self.renderer.fonts_mut().set_config(&fc) {
                Ok(_) => {
                    let surface = self.renderer.geometry().surface;
                    self.renderer.relayout(surface);
                }
                Err(e) => self.show_banner(e.to_string(), BannerKind::Warning),
            }
        }
        let options = self.render_options();
        if *self.renderer.options() != options {
            self.renderer.set_options(options);
        }
        self.sync_grid();
    }

    /// Shows a pane start's problems: a warning always, an integration
    /// failure once per process (the pane runs without integration).
    fn report_launch(&mut self, launch: &crate::PaneLaunch) {
        if let Some(w) = &launch.warning {
            self.show_banner(w.clone(), BannerKind::Warning);
        }
        if let Some(e) = &launch.integration_error
            && self.process.report_integration_once()
        {
            self.show_banner(
                format!("Shell integration is off for this shell: {e}"),
                BannerKind::Warning,
            );
        }
    }

    /// A profile's title (user profiles: `title`; detected ones: theirs).
    fn profile_title_of(&self, profile: Option<&str>) -> Option<String> {
        let p = profile?;
        if let Some(u) = self
            .config
            .profile
            .get(p)
            .filter(|_| !p.starts_with(crate::profile::DETECTED_PREFIX))
        {
            return u.title.clone();
        }
        self.process
            .detected()
            .iter()
            .find(|d| d.id == p)
            .and_then(|d| d.profile.title.clone())
    }

    fn assemble(
        config: Config,
        mut model: model::Model,
        panes: HashMap<PaneId, PaneState>,
        mut renderer: Renderer,
    ) -> Self {
        model.set_rules(
            config.tabs.new_tab_position == crabitty_config::model::NewTabPosition::AfterCurrent,
        );
        let mut registry = ActionRegistry::new();
        registry.set_dynamic(services::profile_entries(&config, &[]));
        // No plugin host yet: bindings to plugin actions are inert until
        // its manifest index is read (plugins spec 4.1 item 4).
        let (keymap, warnings, _) =
            Keymap::build_with_plugins(&config.keybinds, &registry, &[], false);
        renderer.set_highlight_colors(apply::highlight_colors(&config));
        let bar = status_bar::BarState::new(&config.status_bar);
        let mut w = Self {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            promote: None,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            handover: None,
            name: promote::WindowName::new(None),
            reach: reach::Place::default(),
            id: WindowId::next(),
            model,
            panes,
            renderer,
            keymap,
            preedit: None,
            focused: true,
            blink_on: true,
            next_blink: None,
            banner: None,
            toast: None,
            toast_changed: false,
            opacity_saved: None,
            font_size: None,
            next_token: 1,
            reads: HashMap::new(),
            prompt: None,
            pending_prompt_read: None,
            closes: HashMap::new(),
            closing: close::Closing::default(),
            mouse: MouseState::default(),
            pointer: PointerShape::Text,
            consumed_keys: HashSet::new(),
            frames: 0,
            first_content_done: false,
            ime_area: None,
            background: Background::default(),
            title: String::new(),
            progress: None,
            redraw_pending: false,
            awaiting_surface: false,
            pty_debounce: PTY_RESIZE_DEBOUNCE,
            title_mode: title::TitleMode::Auto,
            caption: CaptionMode::System,
            maximized: false,
            fullscreen: false,
            place: registry::KnownPlace::default(),
            touched: false,
            chrome_state: ChromeState::default(),
            transparent_strip: false,
            glass: false,
            strip_height: 0,
            spawner: None,
            injected: Vec::new(),
            commands: Arc::new(CommandLog::new()),
            registry,
            process: ProcessState::new(),
            themes_seen: 0,
            profiles_seen: 0,
            palette: None,
            link: LinkState::default(),
            plugin: plugins::WindowPlugins::default(),
            plugin_ui: plugin_glue::PluginUiState::default(),
            views: views::ViewTabs::default(),
            tray: crate::park::Tray::default(),
            tray_ui: park::TrayUi::default(),
            session: None,
            session_state_banner_shown: false,
            pending_session_reads: Vec::new(),
            sessions_ui: sessions_ui::SessionsUi::default(),
            programs_ui: controls::ProgramsUi::default(),
            calm: calm::CalmState::default(),
            local: local_events::LocalState::new(crate::notify::local_events()),
            overview: None,
            reported_folders: Vec::new(),
            fell_back_why: None,
            bar,
            moves: moves::MoveState::default(),
            file_config: config.clone(),
            window_profile: None,
            config,
        };
        let title_setting = w.config.tabs.title.clone();
        w.set_tab_title_mode(&title_setting);
        if let Some(e) = warnings.first() {
            w.show_banner(e.to_string(), BannerKind::Warning);
        }
        // Discovery runs after the first frame: until it and the fallback
        // searches answer, clusters no face covers draw blank, also in the
        // first frame (daily-driver spec 14.3). `disable_discovery` undoes
        // it.
        w.renderer.fonts_mut().expect_discovery(true);
        w.sync_grid();
        w
    }

    /// The whole window from a [`Startup`]: loads the primary face (from
    /// the cached record when valid; marks `primary_font_ready`), builds
    /// the renderer for `surface`, shows any config diagnostics, and
    /// arranges the after-first-frame work (font discovery, config
    /// watcher, cache verification and write).
    pub fn create(startup: Startup, pane: Pane, surface: SurfaceSize) -> Result<Self, CoreError> {
        let fonts = startup.load_fonts(surface.scale)?;
        Ok(Self::create_with_fonts(startup, pane, fonts, surface))
    }

    /// [`create`](Self::create) with fonts the shell loaded already with
    /// [`Startup::load_fonts`] (to size its window from
    /// [`Startup::surface_size`] before the surface exists).
    pub fn create_with_fonts(
        startup: Startup,
        pane: Pane,
        fonts: FontSystem,
        surface: SurfaceSize,
    ) -> Self {
        let renderer = Renderer::new(fonts, apply::render_options(&startup.config), surface);
        let banner = startup.banner();
        let error = !startup.load_ok;
        let mut w = Self::new(startup.config.clone(), pane, renderer);
        if let Some(b) = banner {
            w.show_banner(
                b,
                if error {
                    BannerKind::Error
                } else {
                    BannerKind::Warning
                },
            );
        }
        w.process.config().know_sources(&startup.sources);
        w.process.config().know_config(&startup.config);
        w.background.detect_cache = startup
            .cache_path
            .as_ref()
            .map(|p| p.with_file_name(crate::profile::CACHE_FILE_NAME));
        w.background.fallback_cache = startup
            .cache_path
            .as_ref()
            .map(|p| p.with_file_name(FALLBACK_CACHE_FILE_NAME));
        w.background.startup = Some(StartupInfo::of(&startup));
        w
    }

    /// The GPU context was lost and recreated (GL context loss, device
    /// removal): the next frame resets the atlas and uploads every glyph
    /// again. The shell calls it before drawing with a new backend.
    pub fn gpu_reset(&mut self) {
        self.renderer.invalidate_gpu();
    }

    /// Searches only `files` for styles and fallback fonts instead of the
    /// system's fonts (tests and hermetic environments); call before the
    /// first frame.
    pub fn set_discovery_files(&mut self, files: Vec<PathBuf>) {
        self.background.plan = DiscoveryPlan::Files(files);
        self.renderer.fonts_mut().expect_discovery(true);
    }

    /// Disables background font discovery (tests): missing clusters draw
    /// the replacement box at once.
    pub fn disable_discovery(&mut self) {
        self.background.plan = DiscoveryPlan::Off;
        if self.renderer.fonts_mut().expect_discovery(false) {
            self.renderer.invalidate_rows();
        }
    }

    // ------------------------------------------------- Phase 3: identity

    /// This window's id (process-unique).
    pub fn id(&self) -> WindowId {
        self.id
    }

    /// Joins a multi-window process: the window takes `id` from the
    /// [`Instance`](crate::instance::Instance) registry, logs commands to
    /// the process's `log`, and leaves the config watcher and the cache
    /// verifier to the instance (which the shell starts with
    /// [`take_startup_info`](Self::take_startup_info) and fans out with
    /// [`config_reloaded`](Self::config_reloaded)). Call before the first
    /// frame.
    pub fn attach_to_instance(&mut self, id: WindowId, log: Arc<CommandLog>) {
        self.id = id;
        self.commands = log;
        self.background.managed = true;
    }

    /// Shares the process's state (config service, notification limiter
    /// and activations, recent actions, theme list) with this window
    /// ([`Instance::attach`](crate::instance::Instance::attach) calls it).
    /// The sources this window was created from are recorded in the
    /// shared config service if it knows none yet.
    pub fn share_process_state(&mut self, process: ProcessState) {
        if let Some(s) = self.process.config().sources() {
            process.config().know_sources(&s);
        }
        process.config().know_config(&self.config);
        self.plugins_shutdown();
        self.process = process;
        self.themes_seen = 0;
        self.profiles_seen = 0;
        self.plugin = plugins::WindowPlugins::default();
    }

    /// The state this window shares with the other windows of its
    /// process.
    pub fn process_state(&self) -> &ProcessState {
        &self.process
    }

    /// The action registry (built-ins plus profiles and themes).
    pub fn registry(&self) -> &ActionRegistry {
        &self.registry
    }

    /// The key bindings in force.
    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// The startup facts the process's config service needs, once.
    pub fn take_startup_info(&mut self) -> Option<StartupInfo> {
        self.background.startup.take()
    }

    /// The loaded faces as the startup cache records them.
    pub fn cached_faces(&self) -> [Option<cache::CachedFace>; 4] {
        let f = self.renderer.fonts().faces();
        [&f.regular, &f.bold, &f.italic, &f.bold_italic]
            .map(|r| r.as_ref().map(cache::CachedFace::from_record))
    }

    /// The command log this window writes to.
    pub fn command_log(&self) -> &Arc<CommandLog> {
        &self.commands
    }

    /// Replaces how panes for new tabs and splits are started (tests,
    /// shells that wrap the command). The default is
    /// [`instance::spawn_request`](crate::instance::spawn_request): a local
    /// PTY, the command from [`env::pane_command`](crate::env::pane_command)
    /// (shell integration included) and the shell's waker. A spawner that
    /// injects integration itself records it with
    /// [`Pane::set_launch`](crate::Pane::set_launch).
    pub fn set_pane_spawner(&mut self, spawner: PaneSpawner) {
        self.spawner = Some(spawner);
    }

    /// Whether shell integration was injected into a pane's program (the
    /// prompt actions need it unless the program sends prompt marks
    /// itself).
    pub fn pane_integrated(&self, id: PaneId) -> Option<bool> {
        self.panes.get(&id).map(|s| s.integrated)
    }

    /// The profile a pane was started with.
    pub fn pane_profile(&self, id: PaneId) -> Option<&str> {
        self.panes.get(&id)?.profile.as_deref()
    }

    /// The variables the shell added to its own environment (as passed to
    /// [`Startup::spawn_pane`]); removed from the environment of panes the
    /// window starts later.
    pub fn set_injected_env(&mut self, injected: Vec<OsString>) {
        self.injected = injected;
    }

    // ------------------------------------------------------ accessors

    /// Sets how long a pane's size must stay the same before its PTY gets
    /// it ([`PTY_RESIZE_DEBOUNCE`] by default; zero applies every size at
    /// once, which tests that query the size from the shell use).
    pub fn set_pty_resize_debounce(&mut self, debounce: Duration) {
        self.pty_debounce = debounce;
    }

    /// How tab titles are made: `"auto"` (the default), `"program"`
    /// (exactly what the program sets) or a template (the `tabs.title`
    /// setting; `window::title`).
    pub fn set_tab_title_mode(&mut self, setting: &str) {
        self.title_mode = title::TitleMode::parse(setting);
    }

    /// The focused pane's layout (hit testing, IME area, window sizing).
    /// With one pane and no strip this is the renderer's whole-surface
    /// geometry, as in Phase 2.
    pub fn geometry(&self) -> GridGeometry {
        self.pane_geometry(self.focused_pane())
            .unwrap_or_else(|| self.renderer.geometry())
    }

    /// The configuration in force for this window: the configuration of
    /// the files with the look of the profile its first pane runs laid
    /// over it ([`profile::window_config`](crate::profile::window_config):
    /// the font and the background opacity). What the window draws and
    /// what a shell shows it with (see-through, blur) come from here.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The configuration as the files (and the command line) give it,
    /// without this window's profile look: what a new window or a tab that
    /// leaves this window starts from.
    pub fn file_config(&self) -> &Config {
        &self.file_config
    }

    /// The profile whose look the window takes (its first pane's), if any.
    pub fn window_profile(&self) -> Option<&str> {
        self.window_profile.as_deref()
    }

    /// The configuration of the files, `file`, as this window shows it
    /// (its profile's look laid over it).
    fn window_config_of(&self, file: &Config) -> Config {
        crate::profile::window_config(file, self.window_profile.as_deref())
    }

    /// The edit that saves background opacity `value`: the window's
    /// profile's `opacity` when that profile sets one (it is what the
    /// window shows), else `window.opacity`.
    pub(super) fn opacity_edit(&self, value: f64) -> crabitty_config::edit::Edit {
        use crabitty_config::edit::Edit;
        match self.window_profile.as_deref() {
            Some(name)
                if !name.starts_with(crate::profile::DETECTED_PREFIX)
                    && self
                        .file_config
                        .profile
                        .get(name)
                        .is_some_and(|p| p.opacity.is_some()) =>
            {
                Edit::set_in(&["profile", name, "opacity"], value)
            }
            _ => Edit::set("window.opacity", value),
        }
    }

    /// The cursor shape pane `id` draws while its program has not chosen
    /// one, when its profile names one (`None`: the window's
    /// `cursor.shape`). Looked up in the configuration on each use, so a
    /// reload that changes the profile shows at the next frame.
    fn pane_cursor_shape(&self, id: PaneId) -> Option<crabitty_vt_core::term::CursorShape> {
        let profile = self.panes.get(&id)?.profile.as_deref();
        apply::pane_cursor_shape(&self.config, profile)
    }

    /// Whether `window.decorations` asks for a title bar and frame (the
    /// initial state; later changes arrive as [`Host::set_decorations`]).
    pub fn decorations(&self) -> bool {
        self.config.window.decorations == crabitty_config::model::Decorations::Auto
    }

    /// The focused pane.
    pub fn pane(&self) -> &Pane {
        &self.state(self.focused_pane()).pane
    }

    /// The focused pane's selection, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.state(self.focused_pane()).selection
    }

    /// The focused pane's selected text, as copy would put it on the
    /// clipboard.
    pub fn selection_text(&self) -> Option<String> {
        self.selection_text_of(self.focused_pane())
    }

    fn selection_text_of(&self, id: PaneId) -> Option<String> {
        let st = self.pane_state(id)?;
        let s = st.selection?;
        let t = st.pane.lock();
        let text = s.text_with(
            &t,
            self.config.clipboard.trim_trailing_spaces,
            &self.config.selection.word_separators,
        );
        (!text.is_empty()).then_some(text)
    }

    /// Rows the focused pane is scrolled back into history (0 at the
    /// bottom).
    pub fn scroll_back(&self) -> u32 {
        let st = self.state(self.focused_pane());
        let t = st.pane.lock();
        st.scroll_back_in(&t)
    }

    /// The banner text the focused pane shows, if any: a window banner
    /// (config diagnostics, refused actions), else the pane's exit banner.
    pub fn banner(&self) -> Option<&str> {
        self.banner
            .as_ref()
            .map(|b| b.text.as_str())
            .or_else(|| self.state(self.focused_pane()).exit_banner.as_deref())
    }

    /// The focused pane's program exited (and it holds, or is closing).
    pub fn exit_status(&self) -> Option<Option<ExitStatus>> {
        self.state(self.focused_pane()).exited
    }

    /// The renderer (statistics, tests).
    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    /// Tabs in strip order.
    pub fn tabs(&self) -> Vec<TabId> {
        self.model.tabs().iter().map(|t| t.id()).collect()
    }

    /// The selected tab.
    pub fn active_tab(&self) -> TabId {
        self.model.active_tab().id()
    }

    /// The panes of `tab` in tree order.
    pub fn tab_panes(&self, tab: TabId) -> Vec<PaneId> {
        self.tab(tab).map(|t| t.tree().panes()).unwrap_or_default()
    }

    /// The split tree of `tab`.
    pub fn tab_tree(&self, tab: TabId) -> Option<&SplitTree> {
        self.tab(tab).map(|t| t.tree())
    }

    /// The window's layout model: tabs, split trees, focus, zoom, markers
    /// and the parked panes, as a session window's layout is
    /// (`docs/specs/remote-sessions.md` 5.1).
    pub fn session_layout(&self) -> &crate::session_layout::SessionLayout {
        self.model.layout()
    }

    /// The focused pane of the selected tab (keyboard input goes there).
    pub fn focused_pane(&self) -> PaneId {
        self.model.focused()
    }

    /// Every pane of the window's tabs (parked panes are not included).
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.model
            .tabs()
            .iter()
            .flat_map(|t| t.tree().panes())
            .collect()
    }

    /// A pane by id.
    pub fn pane_by_id(&self, id: PaneId) -> Option<&Pane> {
        self.pane_state(id).map(|s| &s.pane)
    }

    /// A pane's OSC 0/2 title.
    pub fn pane_title(&self, id: PaneId) -> Option<&str> {
        self.panes.get(&id).map(|s| s.title.as_str())
    }

    /// A pane's OSC 7 directory as the program reported it (untrusted;
    /// used only after the checks of spec section 3.6).
    pub fn pane_working_directory(&self, id: PaneId) -> Option<&WorkingDirectory> {
        self.panes.get(&id)?.cwd.as_ref()
    }

    /// A pane's selection.
    pub fn pane_selection(&self, id: PaneId) -> Option<Selection> {
        self.panes.get(&id).and_then(|s| s.selection)
    }

    /// A pane's exit status, once its program ended.
    pub fn pane_exit_status(&self, id: PaneId) -> Option<Option<ExitStatus>> {
        self.panes.get(&id).and_then(|s| s.exited)
    }

    /// A tab's title (spec section 3.7): the user's name for it, else
    /// what `window::title` makes of its focused pane under `tabs.title`
    /// (by default: the program's title when it says more than a bare
    /// directory, else the foreground program and the directory), else the
    /// profile title, else the program's file name, else `Tab N` (its
    /// position; a spawner that did not name its program). Never empty for
    /// a tab of this window.
    pub fn tab_title(&self, tab: TabId) -> Option<String> {
        let index = self.model.index_of(tab)?;
        let t = &self.model.tabs()[index];
        if let Some(n) = t.name().filter(|n| !n.trim().is_empty()) {
            return Some(n.to_owned());
        }
        let st = self.panes.get(&t.tree().focused());
        let profile = st
            .and_then(|st| st.profile_title.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let facts = st.map(Self::title_facts);
        let program_title = facts
            .as_ref()
            .filter(|f| !f.program_title.trim().is_empty())
            .filter(|f| !title::is_bare_directory(&f.program_title, &f.shell));
        // An informative program title, then the profile's own title, then
        // what is known about the pane.
        let made = match (&self.title_mode, program_title, profile) {
            (title::TitleMode::Auto, None, Some(p)) => Some(p.to_owned()),
            _ => facts
                .as_ref()
                .and_then(|f| title::compose(f, &self.title_mode)),
        };
        let program = st.map(|st| st.program.trim()).filter(|s| !s.is_empty());
        Some(match made.as_deref().or(profile).or(program) {
            Some(s) => s.to_owned(),
            None => format!("Tab {}", index + 1),
        })
    }

    /// Reads the foreground program of each tab's focused pane whose shell
    /// sends no prompt marks (its tab title), at most every
    /// [`FOREGROUND_POLL`]; returns whether one changed.
    pub(super) fn foreground_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let focused: Vec<PaneId> = self
            .model
            .tabs()
            .iter()
            .map(|t| t.tree().focused())
            .collect();
        let mut changed = false;
        let mut next: Option<Instant> = None;
        for id in focused {
            let Some(st) = self.panes.get_mut(&id) else {
                continue;
            };
            if st.marks_seen || st.exited.is_some() {
                st.foreground_due = None;
                continue;
            }
            let Some(pid) = st.pane.process_id() else {
                continue;
            };
            if st.foreground_due.is_none_or(|d| now >= d) {
                let fg = crate::pane::proc_info::foreground_argv(pid);
                if fg != st.foreground {
                    st.foreground = fg;
                    changed = true;
                }
                st.foreground_due = Some(now + FOREGROUND_POLL);
            }
            if let Some(d) = st.foreground_due {
                next = Some(next.map_or(d, |n| n.min(d)));
            }
        }
        if let Some(n) = next {
            host.schedule_wake(n);
        }
        changed
    }

    /// What is known about a pane for its tab's title.
    fn title_facts(st: &PaneState) -> title::TitleFacts {
        let shell = title::program_name(&st.program);
        let local = actions::local_host_name();
        let remote_host = st
            .cwd
            .as_ref()
            .and_then(|w| w.host.clone())
            .filter(|h| !h.eq_ignore_ascii_case("localhost"))
            .filter(|h| local.as_deref().is_none_or(|l| !h.eq_ignore_ascii_case(l)));
        // The running command: from the prompt marks (the command line
        // between B and C) when the shell sends them, else the system's
        // foreground process group.
        let argv: Option<Vec<String>> = if st.marks_seen {
            st.prompt
                .output
                .and(st.prompt.command.as_deref())
                .map(title::command_words)
        } else {
            st.foreground.clone()
        };
        let (foreground, ssh_destination) = match argv.as_deref() {
            Some([program, args @ ..]) => {
                let name = title::program_name(program);
                if name.is_empty() || name == shell {
                    (None, None)
                } else {
                    let dest = (name == "ssh")
                        .then(|| title::ssh_destination(args))
                        .flatten();
                    (Some(name), dest)
                }
            }
            _ => (None, None),
        };
        title::TitleFacts {
            program_title: st.title.clone(),
            shell,
            cwd: st.cwd.as_ref().map(|w| w.path.clone()),
            remote_host,
            home: title::home_dir(),
            foreground,
            ssh_destination,
        }
    }

    /// The grid geometry of a pane where its tab lays it out (`None` for an
    /// unknown pane or a pane hidden by a zoom).
    pub fn pane_geometry(&self, id: PaneId) -> Option<GridGeometry> {
        if let Some(l) = self.view_layout().filter(|l| l.rect_of(id).is_some()) {
            return l.rect_of(id).map(|r| self.geometry_in(r));
        }
        if self.single_view() {
            return self
                .panes
                .contains_key(&id)
                .then(|| self.renderer.geometry());
        }
        if let Some(l) = self.session_layout_px() {
            return l.rect_of(id).map(|r| {
                let mut g = self.geometry_in(r);
                // A pane shown in part: its rectangle is that part's, and
                // the grid starts at the first cell shown.
                if let Some(c) = l.cut_of(id) {
                    g.first = (c.x, c.y);
                }
                g
            });
        }
        let tab = self.model.tabs().iter().find(|t| t.tree().contains(id))?;
        let rect = tab
            .tree()
            .layout(self.content_bounds(), &self.layout_params())
            .rect_of(id)?;
        Some(self.geometry_in(rect))
    }

    /// The selected tab's layout (pane and divider rectangles, surface
    /// coordinates).
    pub fn layout(&self) -> Layout {
        if let Some(l) = self.view_layout() {
            return l;
        }
        if let Some(l) = self.session_layout_px() {
            return l;
        }
        self.model
            .active_tab()
            .tree()
            .layout(self.content_bounds(), &self.layout_params())
    }

    // ---------------------------------------------------------- chrome

    /// What the strip shows (spec section 4.2).
    pub fn chrome_model(&self) -> ChromeModel {
        ChromeModel {
            tabs: self
                .model
                .tabs()
                .iter()
                .map(|t| TabChrome {
                    id: t.id(),
                    title: self.tab_title(t.id()).unwrap_or_default(),
                    bell: t.bell(),
                    activity: t.activity(),
                    progress: self.tab_progress(t.tree()),
                    panes: u16::try_from(t.tree().pane_count()).unwrap_or(u16::MAX),
                    zoomed: t.tree().zoomed().is_some(),
                    view: false,
                })
                .chain(self.view_chrome_tabs())
                .collect(),
            active: self.strip_active(),
            visible: self.strip_visible(self.model.len() + self.views.len()),
            caption: self.caption,
            maximized: self.maximized,
            focused: self.focused,
            status: {
                // A session window's chip first (remote-sessions 10.1).
                let mut s = self.session_status();
                s.extend(self.status_chrome());
                // Each pill with the room it keeps (`calm`).
                for p in &mut s {
                    p.min_width = self.pill_room(p.key.as_ref());
                }
                // What the status bar shows instead leaves the strip.
                match self.strip_status_kept() {
                    Some(kept) => kept.iter().filter_map(|i| s.get(*i).cloned()).collect(),
                    None => s,
                }
            },
            indicator: self.plugin_ui.indicator.clone(),
        }
    }

    /// The tooltip for a strip part: a tab's full title (with its pane
    /// count in words), a status item's tooltip from its plugin, the
    /// indicator's sentence naming each plugin and what it is doing, a
    /// status bar item's tooltip, and what a button of the strip does with
    /// its key (`button_tooltip`); nothing elsewhere.
    pub fn chrome_tooltip(&self, hit: ChromeHit) -> Option<String> {
        match hit {
            ChromeHit::Tab(id) => self
                .chrome_model()
                .tabs
                .iter()
                .find(|t| t.id == id)
                .map(crate::chrome::tab_tooltip),
            ChromeHit::Status(i) => self.status_tooltip(i),
            ChromeHit::Indicator => self.indicator_tooltip(),
            ChromeHit::Bar(i) => self.bar_tooltip(i),
            _ => self.button_tooltip(hit),
        }
    }

    /// The strip's geometry for the current surface.
    pub fn strip_layout(&self) -> StripLayout {
        let model = self.chrome_model();
        let g = self.renderer.geometry();
        StripLayout::compute(&model, g.surface.width, g.surface.scale.0, &|s| {
            self.renderer.chrome_text_width(s)
        })
    }

    /// What is at a surface point (physical pixels): Win32 maps it to
    /// `WM_NCHITTEST` codes, GTK starts moves and resizes from presses on
    /// [`ChromeHit::Drag`] and the edges (spec section 4.5).
    ///
    /// The status bar is asked first ([`ChromeHit::Bar`]). A
    /// [`ChromeHit::Status`] is always an index into the whole status list
    /// (the window's label, its marks, then the plugins' segments), also
    /// while the bar has taken some of them out of the strip.
    pub fn chrome_hit(&self, x: f64, y: f64) -> ChromeHit {
        if let Some(hit) = self.bar_hit(x, y) {
            return hit;
        }
        if self.strip_height_now() == 0 {
            return ChromeHit::Client;
        }
        match self.strip_layout().hit(x, y) {
            ChromeHit::Status(i) => ChromeHit::Status(self.status_index_of_strip(i)),
            hit => hit,
        }
    }

    /// Whether we draw the caption (Windows always; GTK where the
    /// compositor prefers client-side decorations).
    pub fn set_caption_mode(&mut self, host: &mut dyn Host, mode: CaptionMode) {
        self.caption = mode;
        self.chrome_update(host);
    }

    /// Whether the strip and caption leave their background bar out so a
    /// system backdrop behind the window shows through (the Windows shell
    /// sets it while Mica, Mica Alt or Acrylic is in effect; spec 16).
    /// Tabs, buttons and text are drawn as before. Default false.
    pub fn set_transparent_strip(&mut self, host: &mut dyn Host, transparent: bool) {
        if self.transparent_strip != transparent {
            self.transparent_strip = transparent;
            host.request_redraw();
        }
    }

    /// Whether the strip is drawn without its bar
    /// ([`set_transparent_strip`](Self::set_transparent_strip)).
    pub fn transparent_strip(&self) -> bool {
        self.transparent_strip
    }

    /// Whether the shell shows the window as glass (`window.style`): a
    /// see-through surface that the compositor may blur. The surface is
    /// then cleared transparent, each pane draws its own background at
    /// [`glass_opacity`](crate::apply::glass_opacity), and the strip, the
    /// tray, the palette and the search bar are drawn as tinted glass
    /// ([`crate::chrome::glass`]). A shell that cannot show a see-through
    /// window does not call this, and nothing changes. Default false.
    pub fn set_glass(&mut self, host: &mut dyn Host, glass: bool) {
        if self.glass != glass {
            self.glass = glass;
            self.renderer.set_options(self.render_options());
            host.request_redraw();
        }
    }

    /// Whether the window is drawn as glass ([`set_glass`](Self::set_glass)).
    pub fn glass(&self) -> bool {
        self.glass
    }

    /// What the settings window opened from this window needs to know
    /// about it, for the notes of its rows (`settings::effect`): whether it
    /// is a session, whether the program in the focused pane chose its own
    /// cursor, whether it is shown as glass and whether a backdrop
    /// material shows through its tab bar.
    pub fn settings_facts(&self) -> crate::settings::effect::WindowFacts {
        crate::settings::effect::WindowFacts {
            session: self.is_session(),
            cursor_chosen_by_program: self.pane().lock().cursor().shape_chosen,
            glass_shown: self.glass,
            backdrop_shown: self.transparent_strip,
        }
    }

    /// Puts into `facts` everything this window knows for the notes of the
    /// settings rows: itself ([`settings_facts`](Self::settings_facts)),
    /// the session daemon behind it (how its build stands to this
    /// program's and its word on the config file; `None` for a window that
    /// is no session of this account's own daemon here) and the problems
    /// in its notification rules. A shell sets what only it knows (blur,
    /// the Windows build, the placement note) and calls this for the
    /// window the settings were opened from.
    pub fn fill_settings_facts(&self, facts: &mut crate::settings::effect::Facts) {
        facts.window = Some(self.settings_facts());
        facts.daemon = self.session_daemon_state().map(|(order, config_problem)| {
            crate::settings::effect::DaemonFacts {
                order,
                config_problem,
            }
        });
        facts.notify_problems = self.notify_problems();
    }

    /// The renderer's options for the configuration and the glass state.
    pub(super) fn render_options(&self) -> crabitty_render::RenderOptions {
        apply::render_options_for(&self.config, self.glass)
    }

    /// The strip's and the tray's colours, as glass when the window is.
    pub(super) fn chrome_colors(&self) -> ChromeColors {
        if self.glass {
            ChromeColors::glass(&self.config.colors)
        } else {
            ChromeColors::from_config(&self.config.colors)
        }
    }

    /// The window was maximised or restored (the maximise button's icon,
    /// the resize band).
    pub fn set_maximized(&mut self, host: &mut dyn Host, maximized: bool) {
        self.maximized = maximized;
        self.record_sync();
        self.chrome_update(host);
    }

    /// The window entered or left full screen (a drawn caption is hidden
    /// in full screen).
    pub fn set_fullscreen(&mut self, host: &mut dyn Host, fullscreen: bool) {
        self.fullscreen = fullscreen;
        self.record_sync();
        self.chrome_update(host);
    }

    /// Hover and press state of the caption buttons when the shell tracks
    /// them itself (Win32 non-client messages, spec section 4.5).
    pub fn set_caption_buttons(
        &mut self,
        host: &mut dyn Host,
        hover: Option<CaptionButton>,
        pressed: Option<CaptionButton>,
    ) {
        let state = ChromeState {
            hover: hover.map(ChromeHit::Caption),
            pressed: pressed.map(ChromeHit::Caption),
        };
        if state != self.chrome_state {
            self.chrome_state = state;
            host.request_redraw();
        }
    }

    /// A tab's progress: its focused pane's, else any of its panes'
    /// (the window reads it from its panes; the model's tab progress is
    /// the daemon's).
    fn tab_progress(&self, tree: &SplitTree) -> Option<TabProgress> {
        let focused = self.panes.get(&tree.focused()).and_then(|s| s.progress);
        focused.or_else(|| {
            tree.panes()
                .iter()
                .find_map(|p| self.panes.get(p).and_then(|s| s.progress))
        })
    }

    /// Whether the strip shows with `tabs` tabs (`tabs.show`; a drawn
    /// caption is always shown outside full screen).
    fn strip_visible(&self, tabs: usize) -> bool {
        use crabitty_config::model::TabBarMode;
        let caption = self.caption == CaptionMode::Drawn && !self.fullscreen;
        // A session window always shows its strip: the chip names the
        // session and its connection (remote-sessions 10.1). When the
        // status bar carries the label, `tabs.show` decides as for any
        // window.
        caption
            || (self.session.is_some() && !self.label_in_bar())
            || match self.config.tabs.show {
                TabBarMode::Auto => tabs > 1,
                TabBarMode::Always => true,
                TabBarMode::Never => false,
            }
    }

    fn strip_height_for(&self, tabs: usize) -> u32 {
        let g = self.renderer.geometry();
        let show = if self.session.is_some() && !self.label_in_bar() {
            crabitty_config::model::TabBarMode::Always
        } else {
            self.config.tabs.show
        };
        crate::chrome::strip_height(show, self.caption, self.fullscreen, tabs, g.surface.scale.0)
            .min(g.surface.height.saturating_sub(1))
    }

    fn strip_height_now(&self) -> u32 {
        self.strip_height_for(self.model.len() + self.views.len())
    }

    /// The bands with `tabs` tabs (and views) and `tasks` parked tasks.
    pub(crate) fn bands_for(&self, tabs: usize, tasks: usize) -> Bands {
        self.bands_with(self.strip_height_for(tabs), self.tray_height_for(tasks))
    }

    /// The bands now.
    pub(crate) fn bands(&self) -> Bands {
        self.bands_for(self.model.len() + self.views.len(), self.tray.len())
    }

    /// The bands with a strip of `strip` and a tray of `tray` pixels, and
    /// the status bar where `[status_bar] show` puts it.
    pub(crate) fn bands_with(&self, strip: u32, tray: u32) -> Bands {
        let bar = self.bar_height_with(strip);
        let top = self.config.status_bar.show == crabitty_config::status_bar::BarShow::Top;
        Bands {
            strip,
            bar_top: if top { bar } else { 0 },
            bar_bottom: if top { 0 } else { bar },
            tray,
        }
    }

    /// The status bar's height below a strip of `strip` pixels: 0 while it
    /// is off; never so tall that nothing is left of the surface.
    pub(crate) fn bar_height_with(&self, strip: u32) -> u32 {
        let g = self.renderer.geometry();
        crate::chrome::bar_height(self.config.status_bar.show, g.surface.scale.0)
            .min(g.surface.height.saturating_sub(strip + 1))
    }

    /// The status bar's height now.
    pub(crate) fn bar_height_now(&self) -> u32 {
        self.bar_height_with(self.strip_height_now())
    }

    /// The strip or the status bar shows: pointer events go through the
    /// strip's handler first.
    pub(crate) fn strip_or_bar(&self) -> bool {
        self.strip_height_now() > 0 || self.bar_height_now() > 0
    }

    /// One tab of one pane, no strip, no status bar and no tray band: the
    /// Phase 2 single view.
    fn single_view(&self) -> bool {
        self.model.len() == 1
            && self.model.tabs()[0].tree().is_single()
            && self.strip_height_now() == 0
            && self.bar_height_now() == 0
            && self.tray_height_now() == 0
            && self.views.active().is_none()
    }

    /// Tells the shell when the strip or the status bar appeared, vanished
    /// or changed height; the window title and taskbar progress follow the
    /// tab.
    fn chrome_update(&mut self, host: &mut dyn Host) {
        let h = self.strip_height_now();
        let bar = self.bar_height_now();
        if h != self.strip_height || bar != self.bar.height {
            self.strip_height = h;
            self.bar.height = bar;
            host.chrome_changed();
        }
        self.update_title(host);
        let progress = self.tab_progress(self.model.active_tab().tree());
        if progress != self.progress {
            self.progress = progress;
            host.set_progress(progress);
        }
        host.request_redraw();
    }

    fn update_title(&mut self, host: &mut dyn Host) {
        let title = self
            .views
            .active_title()
            .or_else(|| self.tab_title(self.active_tab()))
            .unwrap_or_default();
        if title != self.title {
            host.set_title(&title);
            self.title = title;
        }
    }

    // --------------------------------------------------------- geometry

    fn state(&self, id: PaneId) -> &PaneState {
        self.pane_state(id).expect("pane")
    }

    fn tab(&self, id: TabId) -> Option<&crate::session_layout::LayoutTab> {
        self.model.tab(id)
    }

    fn tab_index_of_pane(&self, id: PaneId) -> Option<usize> {
        self.model.index_of_pane(id)
    }

    /// The area below the strip and a top status bar and above the tray
    /// band and a bottom status bar, physical pixels.
    fn content_bounds(&self) -> Rect {
        let g = self.renderer.geometry();
        self.bands().content(g.surface.width, g.surface.height)
    }

    fn layout_params(&self) -> LayoutParams {
        let g = self.renderer.geometry();
        let scale = g.surface.scale.0;
        LayoutParams {
            divider: crate::chrome::px(self.config.splits.divider_width.max(1), scale).max(1),
            cell: (u32::from(g.cell_width), u32::from(g.cell_height)),
            min_cells: MIN_CELLS,
        }
    }

    fn viewport(&self, rect: Rect) -> Viewport {
        // Session panes sit at their exact cell rectangles; the window's
        // padding is around the whole session (`session`).
        let padding = if self.session_layout_px().is_some() {
            0
        } else {
            self.config.window.padding
        };
        Viewport { rect, padding }
    }

    fn geometry_in(&self, rect: Rect) -> GridGeometry {
        GridGeometry::compute_in(
            self.renderer.geometry().surface,
            self.viewport(rect),
            &self.renderer.metrics(),
        )
    }

    /// Resizes every visible pane's engine to its rectangle and schedules
    /// its PTY size (renderer spec section 8.5 order: engine under the
    /// lock, then PTY, then cell pixels; the PTY after
    /// [`PTY_RESIZE_DEBOUNCE`], applied by `render`). Hidden panes keep their size until shown (a zoom
    /// or a hidden tab causes no `SIGWINCH` storm).
    fn sync_grid(&mut self) {
        // A view tab shown is sized like a pane, in a session window too.
        self.views_sync();
        if self.session.is_some() {
            // The daemon sizes session panes (records); the window reports
            // its area (remote-sessions 5.3, 10.3).
            self.session_sync();
            return;
        }
        if self.handover_busy() {
            // The panes are on their way to the daemon with the sizes they
            // have: a change here would leave the daemon's copy of a
            // screen and its terminal at two sizes. The next frame after
            // the outcome brings the panes that stay up to date.
            return;
        }
        if self.single_view() {
            let id = self.focused_pane();
            let g = self.renderer.geometry();
            self.sync_pane(id, g, true);
            return;
        }
        let layout = self.layout();
        for (id, rect) in layout.panes {
            let g = self.geometry_in(rect);
            self.sync_pane(id, g, false);
        }
    }

    /// Applies the PTY sizes held back by [`PTY_RESIZE_DEBOUNCE`] that
    /// have stayed the same long enough; returns when to look again.
    fn flush_pty_sizes(&mut self, now: Instant) -> Option<Instant> {
        if self.handover_busy() {
            return None;
        }
        let debounce = self.pty_debounce;
        let mut next: Option<Instant> = None;
        for st in self.panes.values_mut() {
            let Some((ws, changed)) = st.pty_pending else {
                continue;
            };
            let due = changed + debounce;
            if now >= due {
                st.pty_pending = None;
                if st.pty_sent != Some(ws) {
                    st.pane.resize(ws);
                    st.pty_sent = Some(ws);
                }
            } else {
                next = Some(next.map_or(due, |n| n.min(due)));
            }
        }
        next
    }

    fn sync_pane(&mut self, id: PaneId, g: GridGeometry, single: bool) {
        let awaiting = single && self.awaiting_surface;
        let debounce = self.pty_debounce;
        let Some(st) = self.pane_state_mut(id) else {
            return;
        };
        if !st.pane.owns_geometry() {
            return;
        }
        let size = g.grid;
        let px = (g.cell_width, g.cell_height);
        let mut replies = Vec::new();
        let resized = {
            let mut t = st.pane.lock();
            // While the shell resizes the window for a program's DECCOLM,
            // keep the program's size instead of resizing it back.
            if awaiting && t.size() != size {
                false
            } else if t.size() != size {
                t.resize(size);
                t.take_replies(&mut replies);
                true
            } else {
                false
            }
        };
        if resized {
            // Row ids change with the geometry epoch.
            st.selection = None;
            st.scroll_top = None;
        }
        // A pixel-only change (scale, font) reaches the PTY too
        // (`ws_xpixel`); the first cell size is the spawn's own.
        if resized || (st.cell_pixels != (0, 0) && st.cell_pixels != px) {
            let ws = WinSize {
                cols: size.cols,
                rows: size.rows,
                pixel_width: size.cols.saturating_mul(px.0),
                pixel_height: size.rows.saturating_mul(px.1),
            };
            if debounce.is_zero() {
                st.pty_pending = None;
                if st.pty_sent != Some(ws) {
                    st.pane.resize(ws);
                    st.pty_sent = Some(ws);
                }
            } else {
                st.pty_pending = Some((ws, Instant::now()));
            }
        }
        if resized || st.cell_pixels != px {
            st.cell_pixels = px;
            let mut t = st.pane.lock();
            t.set_cell_pixels(px.0, px.1);
            t.take_replies(&mut replies);
        }
        st.pane.write(replies);
    }

    // -------------------------------------------------------------- model

    /// Applies a layout intent to the model (`model`), as the session
    /// daemon would, with the configuration's tab position rule; the tray
    /// as shown follows. The caller carries out the effects.
    fn apply_intent(
        &mut self,
        i: &crabitty_session_proto::intent::Intent,
        now: Instant,
    ) -> Result<Vec<crate::session_layout::Effect>, crate::session_layout::IntentError> {
        self.apply_intent_geo(i, now, None)
    }

    /// [`apply_intent`](Self::apply_intent) in the window's own geometry
    /// (content bounds and layout parameters in pixels): for `ResizePane`
    /// and `DragDivider`, whose outcome depends on it.
    fn apply_intent_in(
        &mut self,
        i: &crabitty_session_proto::intent::Intent,
        now: Instant,
    ) -> Result<Vec<crate::session_layout::Effect>, crate::session_layout::IntentError> {
        let bounds = self.content_bounds();
        self.apply_intent_geo(i, now, Some(bounds))
    }

    /// [`apply_intent_in`](Self::apply_intent_in) against `bounds`, the
    /// area the panes will have once the intent is applied: restoring a
    /// parked pane beside the focused one (its card leaves the tray, so
    /// the band may shrink or go).
    fn apply_intent_within(
        &mut self,
        i: &crabitty_session_proto::intent::Intent,
        now: Instant,
        bounds: Rect,
    ) -> Result<Vec<crate::session_layout::Effect>, crate::session_layout::IntentError> {
        self.apply_intent_geo(i, now, Some(bounds))
    }

    fn apply_intent_geo(
        &mut self,
        i: &crabitty_session_proto::intent::Intent,
        now: Instant,
        bounds: Option<Rect>,
    ) -> Result<Vec<crate::session_layout::Effect>, crate::session_layout::IntentError> {
        if self.session.is_some() {
            // The daemon applies it and sends the new layout
            // (`session`); nothing changes here until then.
            self.session_intent(i.clone(), now);
            return Ok(Vec::new());
        }
        if self.handover_busy() {
            // The layout was sent to the session daemon as it is.
            return Err(crate::session_layout::IntentError::Refused(
                "this window is being moved to a session".into(),
            ));
        }
        let after_current = self.config.tabs.new_tab_position
            == crabitty_config::model::NewTabPosition::AfterCurrent;
        self.model.set_rules(after_current);
        let r = if let Some(bounds) = bounds {
            let params = self.layout_params();
            self.model.apply_in(i, &self.panes, now, bounds, &params)
        } else {
            self.model.apply(i, &self.panes, now)
        };
        if r.is_ok() {
            self.sync_tray(now);
            self.record_sync();
        }
        r
    }

    // ------------------------------------------------------------- banner

    fn show_banner(&mut self, text: String, kind: BannerKind) {
        let until = (kind == BannerKind::Warning).then(|| Instant::now() + WARNING_BANNER);
        self.banner = Some(Banner {
            text: strip_controls(&text),
            until,
        });
    }

    /// Shows `text` as the window's warning notice: an error of the
    /// shell's own that a person must see (the macOS app, started from the
    /// Finder, has a standard error nobody reads).
    pub fn show_warning(&mut self, host: &mut dyn Host, text: String) {
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
    }

    // ------------------------------------------------------------- render

    /// Captures (under each pane's lock) and draws one frame with
    /// `backend`.
    ///
    /// The frame is drawn on every call (GtkGLArea needs the whole area);
    /// while a synchronized update holds, it shows the previous state and
    /// [`RenderReport::wake_at`] says when to render again. A lost device
    /// is handled here: the backend is reset, the renderer's GPU state
    /// invalidated, and `BackendError::Lost` returned so the shell draws
    /// again.
    pub fn render<B: Backend>(
        &mut self,
        backend: &mut B,
        target: B::Target<'_>,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        // The calm rules first (`calm`): the mark's hold and the pills'
        // rooms as of this frame, and when either may change by time.
        let (_, calm_wake) = self.calm_update(now);
        // The status bar's line for this frame, and when it must be drawn
        // again (`status_bar`): only a window that is drawn asks for that.
        let (bar_changed, bar_wake) = self.bar_frame(now);
        // The overview fills the window instead of the panes (`overview`).
        if self.overview.is_some() {
            let mut report = self.render_overview(backend, target, now)?;
            report.drew |= bar_changed;
            report.wake_at = [report.wake_at, bar_wake, calm_wake]
                .into_iter()
                .flatten()
                .min();
            return Ok(report);
        }
        self.sync_grid();
        let pty_wake = self.flush_pty_sizes(now);
        self.record_resized(pty_wake.is_none());
        let toast_wake = self.toast_frame(now);
        let overlay = self.overlay_items();
        let (had_output, outcome, result) = if self.single_view() {
            let (had_output, outcome) = self.capture_single(now);
            // Views of panes shown before (a split that closed) are stale
            // once this view consumed their damage.
            self.renderer.retain_views(&[ViewKey::PRIMARY]);
            for st in self.panes.values_mut() {
                st.last_drawn = None;
            }
            if overlay.is_empty() {
                // The Phase 2 frame.
                let prepared = self.renderer.prepare_frame(backend.caps());
                (had_output, outcome, backend.draw(&prepared.frame(), target))
            } else {
                let g = self.renderer.geometry();
                let views = [SceneView {
                    key: ViewKey::PRIMARY,
                    viewport: self.viewport([0, 0, g.surface.width, g.surface.height]),
                    dim: 0.0,
                    window: None,
                }];
                let scene = Scene {
                    views: &views,
                    chrome: &[],
                    overlay: &overlay,
                    clear_outside_views: false,
                };
                let prepared = self.renderer.prepare_scene(backend.caps(), &scene);
                (had_output, outcome, backend.draw(&prepared.frame(), target))
            }
        } else {
            let (had_output, outcome, views, chrome) = self.capture_scene(now);
            // A transparent strip or a glass window: only the panes keep
            // the window's background.
            let scene = Scene {
                views: &views,
                chrome: &chrome,
                overlay: &overlay,
                clear_outside_views: self.transparent_strip || self.glass,
            };
            let prepared = self.renderer.prepare_scene(backend.caps(), &scene);
            (had_output, outcome, backend.draw(&prepared.frame(), target))
        };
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
        if self.frames == 1 {
            trace::mark_with("first_frame_submitted", &[trace::Field::Int("frame", 1)]);
            // Start the after-first-frame work on the next wake.
            self.pane().waker().wake();
        }
        // Clusters this frame queued for a fallback search: ask for them
        // on the next wake rather than on whatever wakes the window next
        // (daily-driver spec 14.3).
        if self.background.started
            && self.background.fallback.is_none()
            && self.renderer.fonts().fallback_ready(now)
        {
            self.pane().waker().wake();
        }
        let first_content = had_output && !self.first_content_done && !outcome.held_by_sync;
        if first_content {
            self.first_content_done = true;
            trace::mark_with(
                "first_content_submitted",
                &[trace::Field::Int(
                    "frame",
                    i64::try_from(self.frames).unwrap_or(i64::MAX),
                )],
            );
        }
        // Image textures over the per-frame upload budget wait for the next
        // frame (inline-images spec 8.4): ask for one at once.
        let wake_at = if self.renderer.stats().image_uploads_deferred > 0 {
            Some(outcome.wake_at.map_or(now, |w| w.min(now)))
        } else {
            outcome.wake_at
        };
        let wake_at = [pty_wake, toast_wake, bar_wake, calm_wake]
            .into_iter()
            .flatten()
            .fold(wake_at, |at, w| Some(at.map_or(w, |a| a.min(w))));
        Ok(RenderReport {
            drew: outcome.changed | std::mem::take(&mut self.toast_changed) | bar_changed,
            first_content,
            wake_at,
        })
    }

    /// Selection spans of a pane in viewport coordinates.
    fn spans_of(
        st: &PaneState,
        t: &crabitty_vt_core::Terminal,
        sb: u32,
        separators: &str,
    ) -> Vec<Span> {
        match &st.selection {
            Some(s) => {
                let size = t.size();
                let top = RowId(t.grid().active_row_id(0).0 - u64::from(sb));
                s.spans_with(t, top, size.rows, size.cols, separators)
            }
            None => Vec::new(),
        }
    }

    /// Search matches and the hovered link of a pane, viewport coordinates,
    /// sorted by row (spec sections 5.4 and 14.2). Read under the pane's
    /// lock.
    fn highlights_of(
        &self,
        id: PaneId,
        st: &PaneState,
        t: &crabitty_vt_core::Terminal,
        sb: u32,
    ) -> Vec<Highlight> {
        let mut out = Vec::new();
        if let Some(s) = st.search.as_ref().and_then(SearchBar::searcher) {
            let view = crate::search::ViewRows::of(t, sb as usize);
            s.highlights(&view, &mut out);
        }
        if self.link.held
            && self.link.pane == Some(id)
            && let Some(l) = self.link.hover.link()
        {
            for r in &l.runs {
                out.push(Highlight {
                    span: Span {
                        row: u16::try_from(r.row).unwrap_or(u16::MAX),
                        start: r.start,
                        end: r.end,
                    },
                    kind: HighlightKind::LinkHover,
                });
            }
            out.sort_by_key(|h| (h.span.row, h.span.start));
        }
        self.view_highlights(id, t, sb, &mut out);
        out
    }

    /// The pre-edit goes to the palette or search field while one has the
    /// keyboard, else to the focused pane.
    fn grid_preedit(&self) -> Option<&Preedit> {
        if self.palette.is_some() || self.search_has_keyboard() || self.views.active().is_some() {
            None
        } else {
            self.preedit.as_ref()
        }
    }

    /// The banner a pane shows: the window's on the focused pane, else its
    /// own exit banner.
    fn banner_for<'a>(
        banner: &'a Option<Banner>,
        st: &'a PaneState,
        focused: bool,
    ) -> Option<&'a str> {
        match banner {
            Some(b) if focused => Some(&b.text),
            _ => st.exit_banner.as_deref(),
        }
    }

    /// The Phase 2 capture of the one pane filling the surface.
    fn capture_single(&mut self, now: Instant) -> (bool, CaptureOutcome) {
        let id = self.focused_pane();
        let shape = self.pane_cursor_shape(id);
        self.renderer.set_view_cursor_shape(ViewKey::PRIMARY, shape);
        let st = &self.panes[&id];
        // Output parsed before this capture is in this frame.
        let had_output = st.pane.had_output();
        st.pane.take_dirty();
        let mut t = st.pane.lock();
        let sb = st.scroll_back_in(&t);
        let spans = Self::spans_of(st, &t, sb, &self.config.selection.word_separators);
        let highlights = self.highlights_of(id, st, &t, sb);
        let grid_pre = self.grid_preedit().is_some();
        let view = ViewInput {
            scroll_back: sb,
            selection: &spans,
            preedit: self.preedit.as_ref().filter(|_| grid_pre),
            banner: Self::banner_for(&self.banner, st, true),
            focused: self.focused,
            cursor_blink_on: self.blink_on,
            highlights: &highlights,
        };
        let outcome = self.renderer.capture(&mut t, &view, now);
        (had_output, outcome)
    }

    /// Captures every visible pane of the selected tab and builds the
    /// chrome (strip, dividers).
    fn capture_scene(
        &mut self,
        now: Instant,
    ) -> (bool, CaptureOutcome, Vec<SceneView>, Vec<ChromeItem>) {
        let layout = self.layout();
        let focused = self.key_pane();
        let dim = self.config.splits.inactive_dim.clamp(0.0, 0.8);
        let mut had_output = false;
        let mut total = CaptureOutcome::default();
        let mut views = Vec::with_capacity(layout.panes.len());
        for (id, rect) in &layout.panes {
            let viewport = self.viewport(*rect);
            let shape = self.pane_cursor_shape(*id);
            self.renderer.set_view_cursor_shape(ViewKey(id.0), shape);
            let Some(st) = self.panes.get(id).or_else(|| self.views.state(*id)) else {
                continue;
            };
            had_output |= st.pane.had_output();
            st.pane.take_dirty();
            let is_focused = *id == focused;
            let outcome = {
                let mut t = st.pane.lock();
                let sb = st.scroll_back_in(&t);
                let spans = Self::spans_of(st, &t, sb, &self.config.selection.word_separators);
                let highlights = self.highlights_of(*id, st, &t, sb);
                let grid_pre = self.grid_preedit().is_some();
                let view = ViewInput {
                    scroll_back: sb,
                    selection: &spans,
                    preedit: self.preedit.as_ref().filter(|_| is_focused && grid_pre),
                    banner: Self::banner_for(&self.banner, st, is_focused),
                    focused: self.focused && is_focused,
                    cursor_blink_on: !is_focused || self.blink_on,
                    highlights: &highlights,
                };
                self.renderer
                    .capture_view(ViewKey(id.0), &mut t, &view, viewport, now)
            };
            total.changed |= outcome.changed;
            total.held_by_sync |= outcome.held_by_sync;
            total.wake_at = match (total.wake_at, outcome.wake_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            views.push(SceneView {
                key: ViewKey(id.0),
                viewport,
                dim: if is_focused { 0.0 } else { dim },
                window: layout.cut_of(*id).map(|c| GridWindow {
                    col: c.x,
                    row: c.y,
                    cols: c.cols,
                    rows: c.rows,
                }),
            });
            if let Some(st) = self.pane_state_mut(*id) {
                st.last_drawn = Some(now);
            }
        }
        // Drop the view state of panes not drawn for a while.
        let keep: Vec<ViewKey> = self
            .panes
            .iter()
            .filter(|(_, s)| {
                s.last_drawn
                    .is_some_and(|t| now.saturating_duration_since(t) < VIEW_RETENTION)
            })
            .map(|(id, _)| ViewKey(id.0))
            .chain(self.views.drawn_keys(now))
            .collect();
        self.renderer.retain_views(&keep);
        let mut chrome = self.session_chrome();
        chrome.extend(self.chrome_items(&layout));
        chrome.extend(self.tray_chrome(now));
        chrome.extend(self.bar_items());
        (had_output, total, views, chrome)
    }

    /// The strip's items, with the pointer's state in the strip's own
    /// numbering of its status items (the status bar may have taken some).
    pub(super) fn strip_chrome(&self) -> Vec<ChromeItem> {
        let colors = self.chrome_colors();
        let scale = self.renderer.geometry().surface.scale.0;
        let model = self.chrome_model();
        let strip = self.strip_layout();
        let mut items = crate::chrome::strip_items(
            &model,
            &strip,
            &colors,
            &self.strip_state(),
            scale,
            self.transparent_strip,
        );
        // Where a tab dragged over this window would land (`tab_drag`).
        items.extend(
            self.mouse
                .drop_mark
                .and_then(|x| crate::chrome::drop_mark(&strip, x, &colors, scale)),
        );
        items
    }

    /// Strip, divider and focus-border items for the frame.
    fn chrome_items(&self, layout: &Layout) -> Vec<ChromeItem> {
        let colors = self.chrome_colors();
        let mut items = self.strip_chrome();
        for (_, r) in &layout.dividers {
            items.push(crate::chrome::solid(*r, colors.divider));
        }
        // The focused pane's border, in the accent colour, when several
        // panes show (our choice: as wide as a divider, inside the pane).
        if layout.panes.len() > 1
            && let Some(r) = layout.rect_of(self.focused_pane())
        {
            let b = self.layout_params().divider as f32;
            items.push(ChromeItem::Rect {
                rect: r.map(|v| v as f32),
                color: colors.accent,
                kind: RectKind::Hollow,
                border: b,
            });
        }
        items
    }

    // --------------------------------------------------------- background

    fn start_background(&mut self) {
        self.background.started = true;
        self.start_discovery();
        // The reattach banner (remote-sessions 10.2), once per process.
        self.start_reattach_check();
        self.list_themes();
        let waker = self.pane().waker().clone();
        self.process
            .start_detection(self.background.detect_cache.clone(), waker);
        if self.profiles_wake() && self.palette.is_some() {
            self.redraw_pending = true;
        }
        if self.background.managed {
            return;
        }
        let Some(info) = self.background.startup.clone() else {
            return;
        };
        // The window's own config watcher and cache verifier (one window
        // per process, as in Phase 2); `on_wake` drains its events.
        let waker = self.pane().waker().clone();
        let faces = self.cached_faces();
        if let Err(e) = self
            .process
            .config()
            .start(info, self.config.clone(), faces, waker)
        {
            self.show_banner(e, BannerKind::Warning);
        }
    }

    fn start_discovery(&mut self) {
        let fc = apply::font_config(&self.config, self.font_size);
        let waker = self.pane().waker().clone();
        let bg = &mut self.background;
        bg.discovery = match &bg.plan {
            DiscoveryPlan::System => Some(Discovery::spawn(&fc)),
            DiscoveryPlan::Files(files) => Some(Discovery::spawn_from_files(&fc, files.clone())),
            DiscoveryPlan::Off => None,
        };
        let Some(job) = bg.discovery.as_mut() else {
            return;
        };
        let now = Instant::now();
        let w = waker.clone();
        job.notify_when_done(move || w.wake());
        bg.discovery_since = Some(now);
        // The faces that drew fallback clusters last time, loaded on their
        // own thread beside the discovery (daily-driver spec 14.3); the
        // file is read there, never here.
        if bg.fallback.is_none()
            && let Some(cache) = bg.fallback_cache.clone()
        {
            trace::mark_once("font_remembered_start");
            let mut job = Discovery::spawn_remembered(&fc, cache);
            let w = waker.clone();
            job.notify_when_done(move || w.wake());
            bg.fallback = Some(job);
            bg.fallback_since = Some(now);
        }
        // Clusters no face covers wait for the searches (blank, not the
        // box) from now on.
        self.renderer.fonts_mut().expect_discovery(true);
        waker.wake();
    }

    /// Terminates every pane (window closing) and writes the startup trace
    /// if it is still pending.
    pub fn shutdown(&mut self) {
        // The bar's figures stop first: the subscription ends while the
        // link still carries it, the local sampler loses this window.
        self.bar_stop();
        // A session window detaches; its session lives on (spec 10.1).
        self.detach_session();
        self.record_closed();
        self.views_shutdown();
        self.plugins_shutdown();
        if !self.background.managed {
            self.process.config().stop();
            // The only window of its process: the plugin host goes too.
            self.process.clear_plugin_bridge();
        }
        for st in self.panes.values() {
            st.pane.terminate();
        }
        trace::finish();
    }
}

/// A host that ignores everything, for answers that arrive without one.
struct NoHost;

impl Host for NoHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: crate::ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
}
