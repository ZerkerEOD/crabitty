//! The action registry (`docs/specs/daily-driver.md` section 6; ADR 0126).
//!
//! Every user action has a stable string id and a title. Key bindings
//! (`[keybinds]`), the command palette, native menus (context menu, the
//! new-tab menu, the Windows window menu) and, from Phase 4, plugins all
//! name actions through this one registry, so a binding can never refer to
//! something the palette cannot show and the reverse.
//!
//! - Built-in ids are snake_case words (`copy`, `new_tab`, `split_right`).
//! - Plugin ids (Phase 4) are namespaced with dots: `publisher.plugin.verb`.
//!   The config validator accepts any namespaced id syntactically; the
//!   registry reports unknown ones as warnings, because a plugin may be
//!   disabled.
//! - An invocation may carry one argument after a colon, `new_tab:Ubuntu`,
//!   `goto_tab:3`, `set_theme:crab-crimson`. [`ArgKind`] says what a
//!   built-in accepts.
//!
//! - Arguments are checked by [`ActionRegistry::resolve`], which also
//!   parses them ([`ActionArg`]) so the window's dispatcher does not parse
//!   strings again.
//!
//! The palette's rows come from [`ActionRegistry::palette_entries`]
//! (built-ins expanded to runnable invocations, plus the dynamic entries
//! other modules register with [`ActionRegistry::set_dynamic`]), ranked by
//! [`rank`] with the fuzzy scorer [`fuzzy_score`] and the per-process
//! most-recently-used list [`RecentActions`].

use std::borrow::Cow;

use crabitty_config::ActionRef;

use crate::keybind::{Keymap, System};
use crate::layout::Direction;
use crate::palette::PaletteMode;

/// Groups for the palette and the settings screen's key-binding page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    /// Copy, paste, select.
    Clipboard,
    /// Scrolling and prompt navigation.
    Scroll,
    /// Font size, theme.
    View,
    /// Tabs.
    Tab,
    /// Splits and pane focus.
    Pane,
    /// Windows.
    Window,
    /// Search.
    Search,
    /// Palette, settings, about, terminfo, theme import.
    App,
    /// Contributed by a plugin (Phase 4, `docs/specs/plugins.md` 9.1);
    /// the palette shows the plugin's name in this column.
    Plugin,
}

/// What argument a built-in action takes after the colon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArgKind {
    /// None; an argument is an error.
    None,
    /// Optional profile name (`new_tab`, `new_window`, `split_*`).
    Profile,
    /// A 1-based tab index, or `last`.
    TabIndex,
    /// A theme name.
    Theme,
    /// A palette mode (`open_palette:profiles`).
    PaletteMode,
    /// A direction: `left`, `right`, `up`, `down`.
    Direction,
    /// A parked task: none (the only one, else the picker), `N`, `last`
    /// or `id=K` (background-tasks spec 5).
    Parked,
    /// A shell job number, optional (background-tasks spec 7.2).
    Job,
    /// A part of the help window, optional: `keys` or a page's name
    /// (`help::part_names`).
    HelpPage,
}

/// Static description of one built-in action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSpec {
    /// Stable id, as written in `[keybinds]`.
    pub id: &'static str,
    /// Title shown in the palette and menus (English; localisation is not in
    /// scope for Phase 3).
    pub title: &'static str,
    /// Group.
    pub category: Category,
    /// Argument.
    pub arg: ArgKind,
    /// Default chords, merged under `[keybinds]` (Linux and Windows alike
    /// unless the spec says otherwise; section 6.3).
    pub default_chords: &'static [&'static str],
}

const fn a(
    id: &'static str,
    title: &'static str,
    category: Category,
    arg: ArgKind,
    default_chords: &'static [&'static str],
) -> ActionSpec {
    ActionSpec {
        id,
        title,
        category,
        arg,
        default_chords,
    }
}

use ArgKind as K;
use Category as C;

/// Default chord of `toggle_tray` (expand or collapse the parked-pane
/// tray).
///
/// This chord and [`SESSION_DETACH_CHORD`] were added to make two features
/// easier to find; they are kept here, together, so they are easy to
/// review or change. Both are Ctrl+Shift chords: with the legacy key
/// encoding a program cannot tell Ctrl+Shift+letter from Ctrl+letter, so
/// shells and programs in the terminal bind neither. Rejected for both:
///
/// - every Ctrl+Shift chord already in the default table (B, C, D, E, F,
///   J, N, P, T, V, W, Z, brackets, arrows, Page Up/Down, Tab);
/// - Ctrl+Shift+U (Unicode entry in GTK and IBus) and Ctrl+Shift+I (the
///   GTK inspector);
/// - Ctrl+Shift+Q (quits the window in several terminal emulators);
/// - Ctrl+Shift+A, G, H, K, L, M, O, R, S (often bound by other terminal
///   emulators, so a user may expect their meaning there);
/// - Alt+letter and Ctrl+letter (readline, Emacs and tmux use them);
/// - function keys (programs such as htop and Midnight Commander use
///   them).
pub const TOGGLE_TRAY_CHORD: &str = "ctrl+shift+y";

/// Default chord of `session_detach`. In a session window it detaches;
/// in a plain window it gives the window's programs to the session daemon
/// and closes the window. Where that is not possible the action is
/// unavailable and the key goes on to the program, as an unbound key
/// would. See [`TOGGLE_TRAY_CHORD`] for the chords that were rejected.
/// `session_promote` has no default chord: none of the Ctrl+Shift letters
/// left is clearly free.
pub const SESSION_DETACH_CHORD: &str = "ctrl+shift+x";

/// Default chord of `open_overview` (the overview of windows, sessions,
/// tabs and panes). No Ctrl+Shift letter is left (see
/// [`TOGGLE_TRAY_CHORD`]); with the legacy key encoding a program cannot
/// tell Ctrl+Shift+Space from Ctrl+Space either. Some input methods are
/// set to switch with it: they take the key before the window sees it, and
/// the action stays in the palette and the new-tab menu.
pub const OVERVIEW_CHORD: &str = "ctrl+shift+space";

/// Default chord of `open_help` (the help window with the key sheet), as
/// most programs have it. Not on macOS, where the Help menu of the menu
/// bar holds it ([`HELP_CHORDS`]). A program that uses F1 itself (htop,
/// Midnight Commander) gets it only when the binding is removed.
pub const HELP_CHORD: &str = "f1";

/// The default chords of `open_help` on this system: [`HELP_CHORD`], and
/// none on macOS ([`help_chords`] of [`System::current`]).
pub const HELP_CHORDS: &[&str] = help_chords(System::current());

/// The default chords of `open_help` on `system`: [`HELP_CHORD`], and none
/// on macOS.
pub const fn help_chords(system: System) -> &'static [&'static str] {
    match system {
        System::MacOs => &[],
        System::Linux | System::Windows => &[HELP_CHORD],
    }
}

impl ActionSpec {
    /// The default chords of this action on `system`: its
    /// [`default_chords`](Self::default_chords), which are this system's,
    /// except for `open_help`, whose chords differ by system
    /// ([`help_chords`]). The reference config file of another system is
    /// written with these.
    pub fn chords_on(&self, system: System) -> &'static [&'static str] {
        if self.id == "open_help" {
            help_chords(system)
        } else {
            self.default_chords
        }
    }
}

/// Every built-in action. Ids are the `[keybinds]` values; the Phase 2
/// ids keep their meaning. A test checks this list against
/// `crabitty_config::BUILTIN_ACTION_IDS` (the validator's list).
pub const BUILTIN_ACTIONS: &[ActionSpec] = &[
    a("none", "Unbind", C::App, K::None, &[]),
    // Phase 2.
    a(
        "copy",
        "Copy",
        C::Clipboard,
        K::None,
        &["ctrl+shift+c", "ctrl+insert"],
    ),
    a("paste", "Paste", C::Clipboard, K::None, &["ctrl+shift+v"]),
    a(
        "paste_selection",
        "Paste Primary Selection",
        C::Clipboard,
        K::None,
        &["shift+insert"],
    ),
    a(
        "increase_font_size",
        "Increase Font Size",
        C::View,
        K::None,
        &["ctrl+plus"],
    ),
    a(
        "decrease_font_size",
        "Decrease Font Size",
        C::View,
        K::None,
        &["ctrl+minus"],
    ),
    a(
        "reset_font_size",
        "Reset Font Size",
        C::View,
        K::None,
        &["ctrl+0"],
    ),
    a(
        "scroll_line_up",
        "Scroll Up One Line",
        C::Scroll,
        K::None,
        &[],
    ),
    a(
        "scroll_line_down",
        "Scroll Down One Line",
        C::Scroll,
        K::None,
        &[],
    ),
    a(
        "scroll_page_up",
        "Scroll Up One Page",
        C::Scroll,
        K::None,
        &["shift+page_up"],
    ),
    a(
        "scroll_page_down",
        "Scroll Down One Page",
        C::Scroll,
        K::None,
        &["shift+page_down"],
    ),
    a(
        "scroll_to_top",
        "Scroll to Top",
        C::Scroll,
        K::None,
        &["shift+home"],
    ),
    a(
        "scroll_to_bottom",
        "Scroll to Bottom",
        C::Scroll,
        K::None,
        &["shift+end"],
    ),
    // Phase 3: tabs.
    a("new_tab", "New Tab", C::Tab, K::Profile, &["ctrl+shift+t"]),
    a("close_tab", "Close Tab", C::Tab, K::None, &[]),
    a(
        "next_tab",
        "Next Tab",
        C::Tab,
        K::None,
        &["ctrl+tab", "ctrl+page_down"],
    ),
    a(
        "previous_tab",
        "Previous Tab",
        C::Tab,
        K::None,
        &["ctrl+shift+tab", "ctrl+page_up"],
    ),
    a("goto_tab", "Go to Tab", C::Tab, K::TabIndex, &[]),
    a(
        "move_tab_left",
        "Move Tab Left",
        C::Tab,
        K::None,
        &["ctrl+shift+page_up"],
    ),
    a(
        "move_tab_right",
        "Move Tab Right",
        C::Tab,
        K::None,
        &["ctrl+shift+page_down"],
    ),
    a("rename_tab", "Rename Tab", C::Tab, K::None, &[]),
    a("duplicate_tab", "Duplicate Tab", C::Tab, K::None, &[]),
    a("close_other_tabs", "Close Other Tabs", C::Tab, K::None, &[]),
    a(
        "move_tab_to_new_window",
        "Move Tab to New Window",
        C::Tab,
        K::None,
        &[],
    ),
    // Phase 3: panes.
    a(
        "split_right",
        "Split Right",
        C::Pane,
        K::Profile,
        &["ctrl+shift+d"],
    ),
    a(
        "split_down",
        "Split Down",
        C::Pane,
        K::Profile,
        &["ctrl+shift+e"],
    ),
    a(
        "close_pane",
        "Close Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+w"],
    ),
    a("focus_pane", "Focus Pane", C::Pane, K::Direction, &[]),
    a(
        "next_pane",
        "Next Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+]"],
    ),
    a(
        "previous_pane",
        "Previous Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+["],
    ),
    a("resize_pane", "Resize Pane", C::Pane, K::Direction, &[]),
    a(
        "toggle_zoom",
        "Zoom Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+z"],
    ),
    a(
        "equalize_panes",
        "Equalize Pane Sizes",
        C::Pane,
        K::None,
        &[],
    ),
    // Phase 3: windows.
    a(
        "new_window",
        "New Window",
        C::Window,
        K::Profile,
        &["ctrl+shift+n"],
    ),
    a("close_window", "Close Window", C::Window, K::None, &[]),
    // Listed and allowed only while the shell knows of windows from an
    // earlier run (`ProcessState::restore_available`).
    a(
        "restore_windows",
        crate::window_restore::ACTION_TITLE,
        C::Window,
        K::None,
        &[],
    ),
    a(
        "toggle_fullscreen",
        "Toggle Full Screen",
        C::Window,
        K::None,
        &["f11"],
    ),
    // Phase 3: search and prompts.
    a("search", "Find", C::Search, K::None, &["ctrl+shift+f"]),
    a("search_next", "Find Next", C::Search, K::None, &[]),
    a("search_previous", "Find Previous", C::Search, K::None, &[]),
    a(
        "scroll_to_previous_prompt",
        "Previous Prompt",
        C::Scroll,
        K::None,
        &["ctrl+shift+up"],
    ),
    a(
        "scroll_to_next_prompt",
        "Next Prompt",
        C::Scroll,
        K::None,
        &["ctrl+shift+down"],
    ),
    a(
        "select_command_output",
        "Select Command Output",
        C::Clipboard,
        K::None,
        &[],
    ),
    a(
        "copy_command_output",
        "Copy Command Output",
        C::Clipboard,
        K::None,
        &[],
    ),
    a("select_all", "Select All", C::Clipboard, K::None, &[]),
    a(
        "clear_scrollback",
        "Clear Scrollback",
        C::Scroll,
        K::None,
        &[],
    ),
    // Phase 3: app.
    a(
        "open_palette",
        "Command Palette",
        C::App,
        K::PaletteMode,
        &["ctrl+shift+p"],
    ),
    a("open_settings", "Settings", C::App, K::None, &["ctrl+,"]),
    a("open_config_file", "Open Config File", C::App, K::None, &[]),
    a("reload_config", "Reload Config", C::App, K::None, &[]),
    a("set_theme", "Change Theme", C::View, K::Theme, &[]),
    a("choose_theme", "Choose Theme\u{2026}", C::App, K::None, &[]),
    a("opacity_up", "More Opaque", C::App, K::None, &[]),
    a("opacity_down", "More Transparent", C::App, K::None, &[]),
    a("import_theme", "Import Theme…", C::App, K::None, &[]),
    a(
        "install_terminfo",
        "Install Terminfo Entry",
        C::App,
        K::None,
        &[],
    ),
    a("show_about", "About", C::App, K::None, &[]),
    // Closes every window, with one question at most for all of them
    // (`window::close`). No default chord: a key that ends every program
    // is the user's to choose.
    a("quit", "Quit", C::App, K::None, &[]),
    // Phase 6 pages (docs/specs/supporter-services.md 15; WP-GUI6): in a
    // session window they act on its host, elsewhere on the local daemon.
    a("pair_device", "Pair a Device\u{2026}", C::App, K::None, &[]),
    a(
        "pair_host",
        "Pair with a Host\u{2026}",
        C::App,
        K::None,
        &[],
    ),
    a("manage_devices", "Devices\u{2026}", C::App, K::None, &[]),
    a("manage_services", "Services\u{2026}", C::App, K::None, &[]),
    a("manage_sync", "Settings Sync\u{2026}", C::App, K::None, &[]),
    // Background tasks (docs/specs/background-tasks.md section 10).
    a(
        "park_pane",
        "Park Pane in the Tray",
        C::Pane,
        K::None,
        &["ctrl+shift+b"],
    ),
    // Beside the focused pane, along its longer side.
    a(
        "restore_parked",
        "Restore Parked Task",
        C::Pane,
        K::Parked,
        &["ctrl+shift+j"],
    ),
    // The same as `restore_parked`, kept for existing key bindings; not
    // listed in the palette.
    a(
        "restore_parked_split",
        "Restore Parked Task Beside",
        C::Pane,
        K::Parked,
        &[],
    ),
    // Swaps with the focused pane, which goes to the tray.
    a(
        "restore_parked_here",
        "Restore Parked Task Here (Swap)",
        C::Pane,
        K::Parked,
        &[],
    ),
    a(
        "restore_parked_tab",
        "Restore Parked Task in a New Tab",
        C::Pane,
        K::Parked,
        &[],
    ),
    a(
        "dismiss_parked",
        "Dismiss Parked Task",
        C::Pane,
        K::Parked,
        &[],
    ),
    a(
        "toggle_tray",
        "Expand or Collapse the Tray",
        C::Pane,
        K::None,
        &[TOGGLE_TRAY_CHORD],
    ),
    a(
        "job_foreground",
        "Bring Shell Job to Foreground",
        C::Pane,
        K::Job,
        &[],
    ),
    a(
        "job_background",
        "Continue Shell Job in Background",
        C::Pane,
        K::Job,
        &[],
    ),
    // Session windows (docs/specs/remote-sessions.md 10.1). Detaching a
    // plain window first makes it a session, as `session_promote` does;
    // the other two are unavailable in a plain window.
    a(
        "session_detach",
        "Detach This Window (Its Programs Keep Running)",
        C::Window,
        K::None,
        &[SESSION_DETACH_CHORD],
    ),
    a(
        "session_promote",
        "Make This Window a Session",
        C::Window,
        K::None,
        &[],
    ),
    // A plain window's name is the name of the session it becomes; a
    // session window renames its session.
    a(
        "rename_window",
        "Rename This Window or Its Session…",
        C::Window,
        K::None,
        &[],
    ),
    a(
        "session_kill",
        "Kill This Session…",
        C::Window,
        K::None,
        &[],
    ),
    // Every session with no client and no running program, after one
    // question (remote-sessions spec 27.5).
    a(
        "session_end_idle",
        "End Idle Sessions…",
        C::Window,
        K::None,
        &[],
    ),
    a(
        "session_follow",
        "Follow or Unfollow the Session's View",
        C::Window,
        K::None,
        &[],
    ),
    // This process's windows and the daemons' sessions, tabs and panes,
    // with a preview (remote-sessions spec 32).
    a(
        "open_overview",
        "Overview\u{2026}",
        C::Window,
        K::None,
        &[OVERVIEW_CHORD],
    ),
    // Every session of this computer's daemon the person may end, and
    // every window of this program, after two questions. No default
    // chord: a key that ends everything is the person's to choose.
    a(
        "session_end_all",
        "End All Sessions\u{2026}",
        C::Window,
        K::None,
        &[],
    ),
    // The focused pane into a session of its own that keeps running; in a
    // plain window it is handed to the local daemon.
    a("detach_pane", "Detach Pane", C::Pane, K::None, &[]),
    // The active tab into a session of its own, without a new window.
    a("detach_tab", "Detach Tab", C::Tab, K::None, &[]),
    // The help window: the key sheet made from the keymap, and short
    // pages shipped in the program.
    a(
        "open_help",
        "Help\u{2026}",
        C::App,
        K::HelpPage,
        HELP_CHORDS,
    ),
    // While a program in the pane uses the mouse, the right-click the
    // window kept to open its menu goes to the program after all.
    a(
        "send_right_click",
        "Send Right-Click to the Program",
        C::Pane,
        K::None,
        &[],
    ),
    // Moving panes and tabs: inside the window, and to another open
    // window. No program ends and no pane changes its id. No default key:
    // no chord free on every system fits, and an action with a direction
    // has none (`swap_pane`, as `focus_pane`).
    a("pane_to_tab", "Move Pane to New Tab", C::Pane, K::None, &[]),
    a(
        "move_pane_to_tab",
        "Move Pane to Tab\u{2026}",
        C::Pane,
        K::None,
        &[],
    ),
    a(
        "move_pane_to_window",
        "Move Pane to Window\u{2026}",
        C::Pane,
        K::None,
        &[],
    ),
    a(
        "move_tab_to_window",
        "Move Tab to Window\u{2026}",
        C::Tab,
        K::None,
        &[],
    ),
    a("swap_pane", "Swap Pane", C::Pane, K::Direction, &[]),
];

/// The spec of a built-in id.
pub fn builtin(id: &str) -> Option<&'static ActionSpec> {
    BUILTIN_ACTIONS.iter().find(|s| s.id == id)
}

impl Category {
    /// Name shown in the palette's category column.
    pub fn title(self) -> &'static str {
        match self {
            Self::Clipboard => "Clipboard",
            Self::Scroll => "Scroll",
            Self::View => "View",
            Self::Tab => "Tab",
            Self::Pane => "Pane",
            Self::Window => "Window",
            Self::Search => "Search",
            Self::App => "App",
            Self::Plugin => "Plugin",
        }
    }
}

/// A palette-visible entry: a built-in, or a dynamic entry (one per
/// profile for `new_tab:<name>`, one per theme for `set_theme:<name>`;
/// Phase 4 plugin contributions).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// What runs.
    pub action: ActionRef,
    /// Title shown.
    pub title: Cow<'static, str>,
    /// Extra words matched by the palette but not shown (profile program,
    /// theme variant).
    pub keywords: Cow<'static, str>,
    /// Group.
    pub category: Category,
    /// The chord currently bound to exactly this invocation, for display.
    pub chord: Option<String>,
}

impl Entry {
    /// An entry for `action` with the given title, no keywords and no chord.
    pub fn new(action: ActionRef, title: impl Into<Cow<'static, str>>, category: Category) -> Self {
        Self {
            action,
            title: title.into(),
            keywords: Cow::Borrowed(""),
            category,
            chord: None,
        }
    }

    /// `new_tab:<profile>`, titled "New Tab: <profile>", for the profile
    /// list (`keywords`: the program, the detection source). `None` when the
    /// name is not a valid argument (empty, over 200 bytes, control
    /// characters).
    pub fn profile(name: &str, keywords: &str) -> Option<Self> {
        let action = ActionRef::parse(&format!("new_tab:{name}")).ok()?;
        Some(Self {
            keywords: Cow::Owned(keywords.to_owned()),
            ..Self::new(action, format!("New Tab: {name}"), Category::Tab)
        })
    }

    /// `set_theme:<name>`, titled "Theme: <name>" (`keywords`: variant,
    /// author). `None` when the name is not a valid argument.
    pub fn theme(name: &str, keywords: &str) -> Option<Self> {
        let action = ActionRef::parse(&format!("set_theme:{name}")).ok()?;
        Some(Self {
            keywords: Cow::Owned(keywords.to_owned()),
            ..Self::new(action, format!("Theme: {name}"), Category::View)
        })
    }
}

/// Why an invocation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// No built-in or registered action has this id.
    Unknown(String),
    /// The argument does not fit [`ArgKind`].
    BadArgument(String),
    /// Not available in this context (no selection, no shell integration).
    Unavailable(&'static str),
    /// Not implemented yet (skeleton).
    NotImplemented,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(id) => write!(f, "unknown action {id:?}"),
            Self::BadArgument(m) => write!(f, "bad argument: {m}"),
            Self::Unavailable(why) => write!(f, "not available: {why}"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for ActionError {}

/// `goto_tab`'s argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TabIndex {
    /// 1-based position.
    Nth(u16),
    /// The last tab.
    Last,
}

/// Largest `goto_tab:N` accepted (our choice; far beyond any real window).
pub const MAX_TAB_INDEX: u16 = 9999;

/// The parsed argument of a valid invocation ([`ActionRegistry::resolve`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ActionArg {
    /// No argument ([`ArgKind::None`]).
    None,
    /// [`ArgKind::Profile`]: `None` = the default profile.
    Profile(Option<String>),
    /// [`ArgKind::TabIndex`].
    Tab(TabIndex),
    /// [`ArgKind::Theme`].
    Theme(String),
    /// [`ArgKind::PaletteMode`]: `open_palette` alone is
    /// [`PaletteMode::Actions`].
    Mode(PaletteMode),
    /// [`ArgKind::Direction`].
    Direction(Direction),
    /// [`ArgKind::Parked`].
    Parked(crate::park::TaskSelector),
    /// [`ArgKind::Job`]: `None` = the only eligible job, else the picker.
    Job(Option<u16>),
    /// [`ArgKind::HelpPage`]: `None` = where the window was, or the keys.
    HelpPage(Option<String>),
    /// A registered namespaced (plugin) action, with its raw argument.
    Plugin(Option<String>),
}

/// Length of the most-recently-used list (spec section 6.4).
pub const MAX_RECENT: usize = 32;

/// Most recently run actions, most recent first, at most [`MAX_RECENT`]
/// (spec section 6.4: in memory, per process, not persisted in Phase 3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentActions {
    list: Vec<ActionRef>,
}

impl RecentActions {
    /// Empty.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `action` ran (moves it to the front).
    pub fn record(&mut self, action: &ActionRef) {
        self.list.retain(|a| a != action);
        self.list.insert(0, action.clone());
        self.list.truncate(MAX_RECENT);
    }

    /// Most recent first.
    pub fn as_slice(&self) -> &[ActionRef] {
        &self.list
    }
}

/// Built-ins plus the dynamic entries of one window (profiles, themes;
/// plugins from Phase 4).
#[derive(Clone, Debug, Default)]
pub struct ActionRegistry {
    dynamic: Vec<Entry>,
    /// Plugin contributions (Phase 4): declared actions as stubs from the
    /// manifest index, and plugins' dynamic palette entries. Kept apart
    /// from `dynamic` so a profile or theme refresh never drops them.
    plugin: Vec<Entry>,
}

/// Palette-only entries that open a palette mode.
const MODE_ENTRIES: &[(&str, &str, Category)] = &[
    ("open_palette:tabs", "Switch to Tab…", Category::Tab),
    (
        "open_palette:profiles",
        "New Tab with Profile…",
        Category::Tab,
    ),
    ("open_palette:themes", "Change Theme…", Category::View),
    ("open_palette:parked", "Parked Tasks…", Category::Pane),
    ("open_palette:jobs", "Shell Jobs…", Category::Pane),
    // The attach UI (docs/specs/remote-sessions.md 10.1).
    (
        "open_palette:sessions",
        "Sessions: Attach…",
        Category::Window,
    ),
    (
        "open_palette:session_new",
        "Sessions: New…",
        Category::Window,
    ),
    (
        "open_palette:session_hosts",
        "Sessions on Host…",
        Category::Window,
    ),
    // The programs that control the session (session-control 4.4).
    (
        "open_palette:session_programs",
        "Sessions: Programs in Control…",
        Category::Window,
    ),
];

impl ActionRegistry {
    /// The built-ins only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the dynamic entries (after profile detection, a theme
    /// directory change or a config reload).
    pub fn set_dynamic(&mut self, entries: Vec<Entry>) {
        self.dynamic = entries;
    }

    /// The dynamic entries.
    pub fn dynamic(&self) -> &[Entry] {
        &self.dynamic
    }

    /// Replaces the plugin entries (`docs/specs/plugins.md` 9.1): one per
    /// declared action of every enabled plugin (from the manifest index,
    /// before the plugin activates) and the plugins' dynamic palette
    /// entries. Only namespaced ids are kept; anything else is dropped, so
    /// a plugin can never shadow a built-in.
    pub fn set_plugin_entries(&mut self, entries: Vec<Entry>) {
        self.plugin = entries
            .into_iter()
            .filter(|e| e.action.is_namespaced())
            .collect();
    }

    /// The plugin entries.
    pub fn plugin_entries(&self) -> &[Entry] {
        &self.plugin
    }

    /// Whether `action` names a built-in or a registered entry and its
    /// argument fits ([`resolve`](Self::resolve) without the value).
    pub fn check(&self, action: &ActionRef) -> Result<(), ActionError> {
        self.resolve(action).map(|_| ())
    }

    /// Checks `action` and parses its argument (spec section 6.2).
    ///
    /// - Built-ins: the argument must fit [`ArgKind`]; profile and theme
    ///   names are not checked against the lists, because hidden profiles
    ///   and themes not yet listed are still valid by name.
    /// - Namespaced ids: valid only while a dynamic entry with that id is
    ///   registered (a plugin may be disabled); otherwise
    ///   [`ActionError::Unknown`], which callers show as a warning.
    pub fn resolve(&self, action: &ActionRef) -> Result<ActionArg, ActionError> {
        let id = action.id();
        let arg = action.arg();
        if action.is_namespaced() {
            return if self
                .dynamic
                .iter()
                .chain(&self.plugin)
                .any(|e| e.action.id() == id)
            {
                Ok(ActionArg::Plugin(arg.map(str::to_owned)))
            } else {
                Err(ActionError::Unknown(id.to_owned()))
            };
        }
        let Some(spec) = builtin(id) else {
            return Err(ActionError::Unknown(id.to_owned()));
        };
        let bad = |why: &str| ActionError::BadArgument(format!("{id}: {why}"));
        match spec.arg {
            ArgKind::None => match arg {
                None => Ok(ActionArg::None),
                Some(_) => Err(bad("takes no argument")),
            },
            ArgKind::Profile => Ok(ActionArg::Profile(arg.map(str::to_owned))),
            ArgKind::Theme => match arg {
                Some(name) => Ok(ActionArg::Theme(name.to_owned())),
                None => Err(bad("needs a theme name")),
            },
            ArgKind::PaletteMode => match arg {
                None => Ok(ActionArg::Mode(PaletteMode::Actions)),
                Some(m) => PaletteMode::parse(m).map(ActionArg::Mode).ok_or_else(|| {
                    bad(
                        "expected actions, tabs, profiles, themes, parked, jobs, sessions, \
                         session_new, session_hosts or session_programs",
                    )
                }),
            },
            ArgKind::Direction => arg
                .and_then(Direction::parse)
                .map(ActionArg::Direction)
                .ok_or_else(|| bad("expected left, right, up or down")),
            ArgKind::TabIndex => parse_tab_index(arg)
                .map(ActionArg::Tab)
                .ok_or_else(|| bad("expected a tab number from 1, or `last`")),
            ArgKind::Parked => crate::park::TaskSelector::parse(arg)
                .map(ActionArg::Parked)
                .ok_or_else(|| bad("expected a task number from 1, `last` or `id=K`")),
            ArgKind::Job => match arg {
                None => Ok(ActionArg::Job(None)),
                Some(n) => crate::jobs::parse_job_number(n)
                    .map(|n| ActionArg::Job(Some(n)))
                    .ok_or_else(|| bad("expected a job number from 1 to 9999")),
            },
            ArgKind::HelpPage => match arg {
                None => Ok(ActionArg::HelpPage(None)),
                Some(p) if crate::help::is_part(p) => Ok(ActionArg::HelpPage(Some(p.to_owned()))),
                Some(_) => Err(bad(&format!(
                    "expected {}",
                    crate::help::part_names().join(", ")
                ))),
            },
        }
    }

    /// Every runnable built-in invocation as a palette entry: built-ins
    /// without a required argument as themselves, the direction actions
    /// once per direction, `goto_tab:last`, and entries that open the
    /// tabs, profiles and themes modes. `none` and `set_theme` (whose
    /// invocations are the dynamic theme entries) are not listed. Keywords
    /// hold the id, so typing `split_right` finds "Split Right".
    pub fn builtin_entries() -> Vec<Entry> {
        let mut out = Vec::with_capacity(BUILTIN_ACTIONS.len() + 12);
        for spec in BUILTIN_ACTIONS {
            let mut push = |action: &str, title: Cow<'static, str>| {
                if let Ok(a) = ActionRef::parse(action) {
                    out.push(Entry {
                        keywords: Cow::Borrowed(spec.id),
                        ..Entry::new(a, title, spec.category)
                    });
                }
            };
            match spec.arg {
                _ if spec.id == "none" => {}
                ArgKind::None | ArgKind::Profile | ArgKind::PaletteMode | ArgKind::HelpPage => {
                    push(spec.id, Cow::Borrowed(spec.title));
                }
                ArgKind::Direction => {
                    for (d, name) in [
                        ("left", "Left"),
                        ("right", "Right"),
                        ("up", "Up"),
                        ("down", "Down"),
                    ] {
                        push(
                            &format!("{}:{d}", spec.id),
                            Cow::Owned(format!("{} {name}", spec.title)),
                        );
                    }
                }
                ArgKind::TabIndex => push(
                    &format!("{}:last", spec.id),
                    Cow::Borrowed("Go to Last Tab"),
                ),
                ArgKind::Theme => {}
                // An alias of `restore_parked`: one palette row is enough.
                ArgKind::Parked if spec.id == "restore_parked_split" => {}
                ArgKind::Parked => {
                    push(spec.id, Cow::Borrowed(spec.title));
                    if spec.id == "restore_parked" {
                        push(
                            "restore_parked:last",
                            Cow::Borrowed("Restore Most Recent Parked Task"),
                        );
                    }
                }
                ArgKind::Job => push(spec.id, Cow::Borrowed(spec.title)),
            }
        }
        for (action, title, category) in MODE_ENTRIES {
            if let Ok(a) = ActionRef::parse(action) {
                out.push(Entry {
                    keywords: Cow::Borrowed("open_palette"),
                    ..Entry::new(a, *title, *category)
                });
            }
        }
        out
    }

    /// Built-in entries plus every dynamic entry, unranked.
    pub fn entries(&self) -> Vec<Entry> {
        let mut out = Self::builtin_entries();
        out.extend(self.dynamic.iter().cloned());
        out.extend(self.plugin.iter().cloned());
        out
    }

    /// The candidates of a palette mode, with each entry's bound chord
    /// filled from `keymap` where the entry has none:
    /// - [`PaletteMode::Actions`]: every entry ([`Self::entries`]);
    /// - [`PaletteMode::Profiles`]: dynamic `new_tab:<profile>` entries;
    /// - [`PaletteMode::Themes`]: dynamic `set_theme:<name>` entries;
    /// - [`PaletteMode::Tabs`]: `tabs`, which the window builds (one entry
    ///   per tab or pane, typically `goto_tab:N`).
    pub fn palette_entries(
        &self,
        mode: PaletteMode,
        keymap: Option<&Keymap>,
        tabs: &[Entry],
    ) -> Vec<Entry> {
        let mut out: Vec<Entry> = match mode {
            PaletteMode::Actions => self.entries(),
            PaletteMode::Tabs
            | PaletteMode::Parked
            | PaletteMode::Jobs
            | PaletteMode::Sessions
            | PaletteMode::SessionHosts
            | PaletteMode::SessionNew
            | PaletteMode::SessionPrograms => tabs.to_vec(),
            PaletteMode::Profiles => self.dynamic_with_id("new_tab"),
            PaletteMode::Themes => self.dynamic_with_id("set_theme"),
        };
        if let Some(k) = keymap {
            for e in &mut out {
                if e.chord.is_none() {
                    e.chord = k.chord_for(&e.action).map(|c| c.to_string());
                }
            }
        }
        out
    }

    fn dynamic_with_id(&self, id: &str) -> Vec<Entry> {
        self.dynamic
            .iter()
            .filter(|e| e.action.id() == id && e.action.arg().is_some())
            .cloned()
            .collect()
    }

    /// Palette rows for `query`, best first, at most `limit`, ranked by
    /// [`fuzzy_score`] then by recent use (`recent`, most recent first),
    /// then alphabetically ([`rank`] over [`entries`](Self::entries)).
    pub fn search(&self, query: &str, recent: &[ActionRef], limit: usize) -> Vec<Entry> {
        rank(self.entries(), query, recent, limit)
    }
}

fn parse_tab_index(arg: Option<&str>) -> Option<TabIndex> {
    match arg? {
        "last" => Some(TabIndex::Last),
        n if !n.is_empty() && n.len() <= 5 && n.bytes().all(|b| b.is_ascii_digit()) => n
            .parse::<u16>()
            .ok()
            .filter(|n| (1..=MAX_TAB_INDEX).contains(n))
            .map(TabIndex::Nth),
        _ => None,
    }
}

/// Ranks `entries` for `query` (spec section 6.4): entries whose title or
/// keywords match ([`fuzzy_score`], the better of the two), by score, then
/// most recently run (`recent`, most recent first; entries not in it after
/// those in it), then title in byte order, then the action string. At most
/// `limit` entries.
pub fn rank(
    entries: impl IntoIterator<Item = Entry>,
    query: &str,
    recent: &[ActionRef],
    limit: usize,
) -> Vec<Entry> {
    let mut scored: Vec<(u32, usize, Entry)> = entries
        .into_iter()
        .filter_map(|e| {
            let t = fuzzy_score(query, &e.title);
            let k = if e.keywords.is_empty() {
                None
            } else {
                fuzzy_score(query, &e.keywords)
            };
            let score = t.max(k)?;
            let mru = recent
                .iter()
                .position(|r| *r == e.action)
                .unwrap_or(usize::MAX);
            Some((score, mru, e))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.title.as_bytes().cmp(b.2.title.as_bytes()))
            .then_with(|| a.2.action.as_str().cmp(b.2.action.as_str()))
    });
    scored.truncate(limit);
    scored.into_iter().map(|(_, _, e)| e).collect()
}

/// Longest query the scorer considers, in characters; longer queries never
/// match.
pub const FUZZY_MAX_QUERY: usize = 128;

/// Characters of a candidate the scorer considers; the rest is ignored
/// (bounds work on hostile names from theme files and profiles).
pub const FUZZY_MAX_CANDIDATE: usize = 512;

/// Unicode simple lower-case mapping of one character, without locale
/// rules: the single-character full mapping, or for U+0130 (the only
/// character whose unconditional full mapping is longer) its simple mapping
/// U+0069.
pub fn simple_lowercase(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    if c == '\u{130}' {
        return 'i';
    }
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '_' | '-' | '.' | ':' | '/')
}

/// The palette's fuzzy match (spec section 6.4): `query` must be a
/// case-insensitive subsequence of `candidate`; the score rewards matches
/// at word starts and consecutive runs and penalises gaps. `None` when it
/// does not match. The exact rule is fixed by the spec so ranking is
/// deterministic and testable.
///
/// Both strings are lower-cased per character ([`simple_lowercase`]). An
/// alignment scores, for each matched character, 16, plus 24 if it starts
/// a word (the candidate's first character, or after a space, `_`, `-`,
/// `.`, `:` or `/`, or a lower-to-upper case change in the original
/// candidate), plus 12 if it directly follows the previous match; minus 1
/// per skipped candidate character between two matches (at most 8 per
/// gap); plus 32 if the first match is the candidate's first character.
/// Characters before the first match are not penalised. The spec does not
/// say which alignment counts when the query fits several ways; this
/// returns the best-scoring one (our choice), so the result does not depend
/// on a search order. An empty query matches with 0. Work is bounded by
/// [`FUZZY_MAX_QUERY`] × [`FUZZY_MAX_CANDIDATE`] × 10 steps.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    const NONE: i64 = i64::MIN;
    let q: Vec<char> = query.chars().map(simple_lowercase).collect();
    if q.is_empty() {
        return Some(0);
    }
    if q.len() > FUZZY_MAX_QUERY {
        return None;
    }
    let orig: Vec<char> = candidate.chars().take(FUZZY_MAX_CANDIDATE).collect();
    let n = orig.len();
    if q.len() > n {
        return None;
    }
    let low: Vec<char> = orig.iter().copied().map(simple_lowercase).collect();
    let base: Vec<i64> = (0..n)
        .map(|j| {
            let word_start = j == 0
                || is_separator(orig[j - 1])
                || (orig[j - 1].is_lowercase() && orig[j].is_uppercase());
            16 + if word_start { 24 } else { 0 }
        })
        .collect();
    // prev[j]: best score of the query prefix so far with its last
    // character matched at candidate position j.
    let mut prev: Vec<i64> = (0..n)
        .map(|j| {
            if low[j] == q[0] {
                base[j] + if j == 0 { 32 } else { 0 }
            } else {
                NONE
            }
        })
        .collect();
    let mut cur = vec![NONE; n];
    for &qc in &q[1..] {
        // Best prev[k] over k <= j - 10: a gap of 9 or more, penalty 8.
        let mut far = NONE;
        for j in 0..n {
            if j >= 10 {
                far = far.max(prev[j - 10]);
            }
            cur[j] = NONE;
            if low[j] != qc {
                continue;
            }
            let mut best = if far == NONE { NONE } else { far - 8 };
            for gap in 0..9usize {
                let Some(k) = j.checked_sub(gap + 1) else {
                    break;
                };
                if prev[k] == NONE {
                    continue;
                }
                let s = prev[k] + if gap == 0 { 12 } else { -(gap as i64) };
                best = best.max(s);
            }
            if best != NONE {
                cur[j] = best + base[j];
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let best = prev.into_iter().max().filter(|&s| s != NONE)?;
    u32::try_from(best).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn ids_are_unique_and_match_the_config_list() {
        let ids: BTreeSet<_> = BUILTIN_ACTIONS.iter().map(|s| s.id).collect();
        assert_eq!(ids.len(), BUILTIN_ACTIONS.len(), "duplicate id");
        let config: BTreeSet<_> = crabitty_config::BUILTIN_ACTION_IDS
            .iter()
            .copied()
            .collect();
        assert_eq!(ids, config, "core and config disagree on built-in ids");
    }

    #[test]
    fn default_chords_parse() {
        for spec in BUILTIN_ACTIONS {
            for chord in spec.default_chords {
                assert!(
                    crate::keybind::Chord::parse(chord).is_ok(),
                    "{}: {chord}",
                    spec.id
                );
            }
        }
    }

    /// No chord of the default table runs two actions, and the chords
    /// added for the tray and for detaching are where the table says.
    #[test]
    fn default_chords_never_collide() {
        let all = crate::keybind::default_bindings();
        for (i, (c, a)) in all.iter().enumerate() {
            for (d, b) in &all[i + 1..] {
                assert!(c != d, "{c} is bound to {} and {}", a.as_str(), b.as_str());
            }
        }
        for (chord, id) in [
            (TOGGLE_TRAY_CHORD, "toggle_tray"),
            (SESSION_DETACH_CHORD, "session_detach"),
            (OVERVIEW_CHORD, "open_overview"),
        ] {
            let c = crate::keybind::Chord::parse(chord).unwrap();
            let bound: Vec<_> = all.iter().filter(|(d, _)| *d == c).collect();
            assert_eq!(bound.len(), 1, "{chord}");
            assert_eq!(bound[0].1.as_str(), id);
            // Ctrl+Shift and a letter, or Space for the overview: nothing
            // a program sees as its own with the legacy encoding.
            assert_eq!(
                c.mods,
                crabitty_vt_core::input::Modifiers(
                    crabitty_vt_core::input::Modifiers::CTRL.0
                        | crabitty_vt_core::input::Modifiers::SHIFT.0
                ),
                "{chord}"
            );
        }
    }

    /// Broken, this shows one of the actions for ending every session,
    /// detaching a pane or a tab, or help missing from the registry,
    /// titled with an internal name, given a key nobody chose, or F1
    /// taken by another action (or kept on macOS, where the Help menu has
    /// it).
    #[test]
    fn the_new_actions_and_their_keys() {
        for (id, title, category) in [
            (
                "session_end_all",
                "End All Sessions\u{2026}",
                Category::Window,
            ),
            ("detach_pane", "Detach Pane", Category::Pane),
            ("detach_tab", "Detach Tab", Category::Tab),
            ("open_help", "Help\u{2026}", Category::App),
        ] {
            let spec = builtin(id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(spec.title, title, "{id}");
            assert_eq!(spec.category, category, "{id}");
            let arg = if id == "open_help" {
                ArgKind::HelpPage
            } else {
                ArgKind::None
            };
            assert_eq!(spec.arg, arg, "{id}");
            let want: &[&str] = if id == "open_help" { HELP_CHORDS } else { &[] };
            assert_eq!(spec.default_chords, want, "{id}");
            assert!(
                ActionRegistry::builtin_entries()
                    .iter()
                    .any(|e| e.action.as_str() == id && e.title == title),
                "{id} is not in the palette"
            );
        }
        assert_eq!(HELP_CHORDS.is_empty(), cfg!(target_os = "macos"));
        let f1 = crate::keybind::Chord::parse(HELP_CHORD).unwrap();
        let all = crate::keybind::default_bindings();
        let bound: Vec<&str> = all
            .iter()
            .filter(|(c, _)| *c == f1)
            .map(|(_, a)| a.as_str())
            .collect();
        if cfg!(target_os = "macos") {
            assert!(bound.is_empty(), "{bound:?}");
        } else {
            assert_eq!(bound, ["open_help"]);
        }
    }

    /// Broken, this shows one of the actions that move panes and tabs
    /// missing from the registry or the palette, titled otherwise than the
    /// menus name it, in the wrong group, or given a key nobody chose; or
    /// swapping without its four directions in the palette.
    #[test]
    fn the_moving_actions_and_their_titles() {
        for (id, title, category) in [
            ("pane_to_tab", "Move Pane to New Tab", Category::Pane),
            (
                "move_pane_to_tab",
                "Move Pane to Tab\u{2026}",
                Category::Pane,
            ),
            (
                "move_pane_to_window",
                "Move Pane to Window\u{2026}",
                Category::Pane,
            ),
            (
                "move_tab_to_window",
                "Move Tab to Window\u{2026}",
                Category::Tab,
            ),
        ] {
            let spec = builtin(id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(spec.title, title, "{id}");
            assert_eq!(spec.category, category, "{id}");
            assert_eq!(spec.arg, ArgKind::None, "{id}");
            assert!(spec.default_chords.is_empty(), "{id}");
            assert!(
                ActionRegistry::builtin_entries()
                    .iter()
                    .any(|e| e.action.as_str() == id && e.title == title),
                "{id} is not in the palette"
            );
        }
        let swap = builtin("swap_pane").expect("swap_pane");
        assert_eq!(swap.arg, ArgKind::Direction);
        assert!(swap.default_chords.is_empty());
        let entries = ActionRegistry::builtin_entries();
        for (d, title) in [
            ("left", "Swap Pane Left"),
            ("right", "Swap Pane Right"),
            ("up", "Swap Pane Up"),
            ("down", "Swap Pane Down"),
        ] {
            let id = format!("swap_pane:{d}");
            assert!(
                entries
                    .iter()
                    .any(|e| e.action.as_str() == id && e.title == title),
                "{id}"
            );
        }
        let reg = ActionRegistry::new();
        assert!(reg.check(&ActionRef::parse("swap_pane").unwrap()).is_err());
        assert!(
            reg.check(&ActionRef::parse("pane_to_tab:x").unwrap())
                .is_err()
        );
    }

    /// The `[keybinds]` section of the shipped example, with the binding
    /// lines it holds commented out, in table order.
    fn example_keybinds() -> (Vec<(String, String)>, &'static str) {
        let ex = crabitty_config::EXAMPLE_CONFIG;
        let head = "\n[keybinds]\n";
        let start = ex.find(head).expect("the example has a [keybinds] section") + head.len();
        let section = &ex[start..];
        assert!(
            !section.lines().any(|l| l.starts_with('[')),
            "[keybinds] is the example's last section"
        );
        let lines = section
            .lines()
            .filter_map(|l| l.strip_prefix("# \""))
            .filter_map(|rest| rest.split_once("\" = \""))
            .map(|(chord, action)| (chord.to_owned(), action.trim_end_matches('"').to_owned()))
            .collect();
        (lines, section)
    }

    /// The default bindings of Linux (and of Windows, the same), in table
    /// order: what the shipped example lists.
    fn documented_defaults() -> Vec<(String, String)> {
        let mut out = Vec::new();
        for spec in BUILTIN_ACTIONS {
            for c in spec.chords_on(System::Linux) {
                out.push(((*c).to_owned(), spec.id.to_owned()));
            }
        }
        out
    }

    /// The example lists every default binding of Linux, in table order,
    /// and names every other action. Broken, this shows the shipped example
    /// gone stale: a binding changed in the table and not in the file, a
    /// new action missing from it. (The config file a person gets is
    /// generated per system, `settings::reference`, and tested there.)
    #[test]
    fn the_example_lists_every_default_binding() {
        let (lines, section) = example_keybinds();
        assert_eq!(lines, documented_defaults());
        let words: BTreeSet<&str> = section
            .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .filter(|w| !w.is_empty())
            .collect();
        for id in crabitty_config::BUILTIN_ACTION_IDS {
            if *id != "none" {
                assert!(
                    words.contains(id),
                    "{id} is not named in the example's [keybinds]"
                );
            }
        }
    }

    /// Uncommented, the example's bindings load and give exactly the
    /// default key map. Broken, this shows a line a person uncomments
    /// failing to load, or meaning something else than the default.
    #[test]
    fn the_example_bindings_load_when_uncommented() {
        let (lines, section) = example_keybinds();
        let ex = crabitty_config::EXAMPLE_CONFIG;
        let before = &ex[..ex.len() - section.len()];
        let uncommented: String = section
            .lines()
            .map(|l| match l.strip_prefix("# \"") {
                Some(rest) if rest.contains("\" = \"") => format!("\"{rest}\n"),
                _ => format!("{l}\n"),
            })
            .collect();
        let loaded = crabitty_config::parse_str(
            &format!("{before}{uncommented}"),
            crabitty_config::Layer::User,
        )
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
        assert!(loaded.warnings.is_empty(), "{:#?}", loaded.warnings);
        assert_eq!(loaded.config.keybinds.len(), lines.len());
        let (map, errors) = crate::keybind::Keymap::build(&loaded.config.keybinds);
        assert!(errors.is_empty(), "{errors:?}");
        let want: Vec<(crate::keybind::Chord, ActionRef)> = documented_defaults()
            .iter()
            .map(|(c, a)| {
                (
                    crate::keybind::Chord::parse(c).unwrap(),
                    ActionRef::parse(a).unwrap(),
                )
            })
            .collect();
        // On macOS the menu bar's chords are defaults too.
        assert_eq!(
            map.bindings().len(),
            want.len() + crate::keybind::menu_chords(System::current()).len()
        );
        for w in &want {
            assert!(map.bindings().contains(w), "{w:?}");
        }
    }
}
