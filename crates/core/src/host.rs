//! What the core needs from a platform shell.

use std::time::Instant;

use crabitty_pty::ExitStatus;

/// Wakes the UI thread from any thread. The shell implements it on top of
/// its main loop (GTK: `glib::MainContext::invoke`; Win32: `PostMessageW`
/// of a private message) and coalesces: many `wake` calls before the UI
/// thread runs produce one [`TerminalWindow::on_wake`](crate::TerminalWindow::on_wake).
pub trait Waker: Send + Sync {
    /// Schedules a call to `on_wake` on the UI thread. Never blocks.
    fn wake(&self);
}

/// Which clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipboardKind {
    /// The clipboard (Ctrl+Shift+C/V, OSC 52 `c`).
    Clipboard,
    /// The primary selection (X11 and Wayland `primary-selection`; OSC 52
    /// `p` and `s`). Windows has none; the shell ignores it there.
    Primary,
}

/// Identifies an asynchronous clipboard read the shell answers with
/// [`TerminalWindow::clipboard_text`](crate::TerminalWindow::clipboard_text).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardToken(pub u64);

/// Identifies an OSC 52 read prompt the shell answers with
/// [`TerminalWindow::answer_clipboard_prompt`](crate::TerminalWindow::answer_clipboard_prompt).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptId(pub u64);

/// Pointer shapes the core asks for.
///
/// Shells map them with [`css_name`](Self::css_name) (GTK:
/// `gdk::Cursor::from_name`, whose names are the CSS cursor names) or
/// [`win32_cursor`](Self::win32_cursor) (Win32: `LoadCursorW(NULL,
/// IDC_*)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PointerShape {
    /// I-beam over the grid.
    #[default]
    Text,
    /// Arrow (mouse reporting active, the tab strip).
    Default,
    /// Hand over a hyperlink with the link modifier held.
    Link,
    /// Hidden while typing (`mouse.hide_while_typing`).
    Hidden,
    /// Over or dragging a divider between panes side by side
    /// (daily-driver spec 3.3).
    ColResize,
    /// Over or dragging a divider between panes above each other.
    RowResize,
    /// The shape a program chose with OSC 22 (daily-driver spec 13), shown
    /// while the pointer is over its pane and mouse reporting is on.
    Program(ProgramPointer),
}

/// The OSC 22 allow-list (daily-driver spec 13: CSS cursor names) as a
/// platform-neutral set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum ProgramPointer {
    Default,
    Text,
    Pointer,
    Crosshair,
    Move,
    NotAllowed,
    Wait,
    Progress,
    Help,
    ColResize,
    RowResize,
    EwResize,
    NsResize,
    Grab,
    Grabbing,
    Cell,
    VerticalText,
    ContextMenu,
    Alias,
    Copy,
    NoDrop,
    ZoomIn,
    ZoomOut,
}

/// The Win32 system cursors (`IDC_*`, Microsoft Learn "LoadCursorW") the
/// shapes map to, without a dependency on the `windows` crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Win32Cursor {
    /// `IDC_ARROW`.
    Arrow,
    /// `IDC_IBEAM`.
    IBeam,
    /// `IDC_HAND`.
    Hand,
    /// `IDC_CROSS`.
    Cross,
    /// `IDC_SIZEALL`.
    SizeAll,
    /// `IDC_NO`.
    No,
    /// `IDC_WAIT`.
    Wait,
    /// `IDC_APPSTARTING`.
    AppStarting,
    /// `IDC_HELP`.
    Help,
    /// `IDC_SIZEWE`.
    SizeWe,
    /// `IDC_SIZENS`.
    SizeNs,
}

impl ProgramPointer {
    /// Every shape, in allow-list order.
    pub const ALL: [Self; 23] = [
        Self::Default,
        Self::Text,
        Self::Pointer,
        Self::Crosshair,
        Self::Move,
        Self::NotAllowed,
        Self::Wait,
        Self::Progress,
        Self::Help,
        Self::ColResize,
        Self::RowResize,
        Self::EwResize,
        Self::NsResize,
        Self::Grab,
        Self::Grabbing,
        Self::Cell,
        Self::VerticalText,
        Self::ContextMenu,
        Self::Alias,
        Self::Copy,
        Self::NoDrop,
        Self::ZoomIn,
        Self::ZoomOut,
    ];

    /// The CSS cursor name (also GTK's cursor name).
    pub fn css_name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Text => "text",
            Self::Pointer => "pointer",
            Self::Crosshair => "crosshair",
            Self::Move => "move",
            Self::NotAllowed => "not-allowed",
            Self::Wait => "wait",
            Self::Progress => "progress",
            Self::Help => "help",
            Self::ColResize => "col-resize",
            Self::RowResize => "row-resize",
            Self::EwResize => "ew-resize",
            Self::NsResize => "ns-resize",
            Self::Grab => "grab",
            Self::Grabbing => "grabbing",
            Self::Cell => "cell",
            Self::VerticalText => "vertical-text",
            Self::ContextMenu => "context-menu",
            Self::Alias => "alias",
            Self::Copy => "copy",
            Self::NoDrop => "no-drop",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
        }
    }

    /// The shape for an OSC 22 name (`None` for the empty name, which
    /// restores the default, and for names off the allow-list).
    pub fn from_css(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.css_name() == name)
    }

    /// The nearest Win32 system cursor (Win32 has no grab, cell, alias,
    /// copy, context-menu or zoom cursors: our choice of the nearest).
    pub fn win32_cursor(self) -> Win32Cursor {
        match self {
            Self::Text | Self::VerticalText => Win32Cursor::IBeam,
            Self::Pointer | Self::Grab => Win32Cursor::Hand,
            Self::Crosshair | Self::Cell => Win32Cursor::Cross,
            Self::Move | Self::Grabbing => Win32Cursor::SizeAll,
            Self::NotAllowed | Self::NoDrop => Win32Cursor::No,
            Self::Wait => Win32Cursor::Wait,
            Self::Progress => Win32Cursor::AppStarting,
            Self::Help => Win32Cursor::Help,
            Self::ColResize | Self::EwResize => Win32Cursor::SizeWe,
            Self::RowResize | Self::NsResize => Win32Cursor::SizeNs,
            Self::Default
            | Self::ContextMenu
            | Self::Alias
            | Self::Copy
            | Self::ZoomIn
            | Self::ZoomOut => Win32Cursor::Arrow,
        }
    }
}

impl PointerShape {
    /// The CSS (and GTK) cursor name; `"none"` hides the pointer.
    pub fn css_name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Default => "default",
            Self::Link => "pointer",
            Self::Hidden => "none",
            Self::ColResize => "col-resize",
            Self::RowResize => "row-resize",
            Self::Program(p) => p.css_name(),
        }
    }

    /// The Win32 system cursor; `None` hides the pointer.
    pub fn win32_cursor(self) -> Option<Win32Cursor> {
        Some(match self {
            Self::Text => Win32Cursor::IBeam,
            Self::Default => Win32Cursor::Arrow,
            Self::Link => Win32Cursor::Hand,
            Self::Hidden => return None,
            Self::ColResize => Win32Cursor::SizeWe,
            Self::RowResize => Win32Cursor::SizeNs,
            Self::Program(p) => p.win32_cursor(),
        })
    }
}

/// Callbacks into the shell's window, made on the UI thread from within
/// [`TerminalWindow`](crate::TerminalWindow) methods.
pub trait Host {
    /// Draw a frame soon (GTK: `GtkGLArea::queue_render`; Win32: render on
    /// the next message-loop turn). Coalesced by the shell.
    fn request_redraw(&mut self);

    /// Call `on_wake` again no later than `at` (cursor blink, sync timeout,
    /// selection autoscroll). A later request replaces an earlier one only
    /// if it is sooner.
    fn schedule_wake(&mut self, at: Instant);

    /// The window title changed (OSC 0/2; the shell may add the product
    /// name from the brand crate).
    fn set_title(&mut self, title: &str);

    /// BEL. Phase 2: the shell calls its platform bell or urgency hint
    /// (GTK: `gdk::Surface::beep`; Win32: `FlashWindowEx`).
    fn bell(&mut self);

    /// Puts text on a clipboard.
    fn set_clipboard(&mut self, kind: ClipboardKind, text: String);

    /// Starts an asynchronous clipboard read.
    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken);

    /// Asks the user, non-modally, whether the program may read the
    /// clipboard (OSC 52 read with `osc52_read = "ask"`; spec 5.5, 7). A
    /// shell without a prompt answers `false` at once.
    fn ask_clipboard_read(&mut self, id: PromptId);

    /// Pointer shape over the surface.
    fn set_pointer(&mut self, shape: PointerShape);

    /// Where the IME should place its candidate window: the cursor cell,
    /// `x, y, width, height` in physical pixels relative to the surface.
    fn set_ime_cursor_area(&mut self, rect: [u32; 4]);

    /// The program asked for a different grid size (DECCOLM). The shell
    /// resizes its window to this surface size in physical pixels if it
    /// can (not when maximised or tiled).
    fn request_surface_size(&mut self, width: u32, height: u32);

    /// Show or hide window decorations (`window.decorations`, live).
    fn set_decorations(&mut self, visible: bool);

    /// The pane ended and `shell.on_exit` says close.
    fn close(&mut self, status: Option<ExitStatus>);

    /// A desktop notification (OSC 9 / 777). Phase 2 ignores it; Phase 3
    /// local notifications attach here.
    fn notify(&mut self, title: &str, body: &str) {
        let _ = (title, body);
    }

    // ------------------------------------------------------------ Phase 3
    //
    // Every method below has a default body so a shell that does not
    // implement one still builds (daily-driver spec section 4.4 lists which
    // shell implements what). Calls arrive on the UI thread from within
    // `TerminalWindow` methods, like the ones above.

    /// Shows a local desktop notification the core's policy approved
    /// (daily-driver spec section 11). The shell answers a click with
    /// `TerminalWindow::notification_activated`. The default falls back to
    /// [`notify`](Self::notify).
    fn show_notification(&mut self, notification: &crate::notify::DesktopNotification) {
        self.notify(&notification.title, &notification.body);
    }

    /// Asks the user a yes/no question non-modally (close confirmation,
    /// multi-line paste, opening a link). Returns `false` when the shell has
    /// no prompt, which the core treats as "no"; otherwise the shell answers
    /// later with `TerminalWindow::answer_prompt(id, yes)`.
    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        let _ = (id, request);
        false
    }

    /// Asks what closing the window should do with its programs: detach
    /// (the default button), close or cancel, with a tick box that keeps
    /// the answer. Non-modal, like [`confirm`](Self::confirm); the shell
    /// answers later with `TerminalWindow::answer_close(id, answer)`.
    /// Returns `false` when the shell has no such dialog: the core then
    /// closes the window the way it did before this question existed.
    fn ask_close(&mut self, id: PromptId, prompt: &ClosePrompt) -> bool {
        let _ = (id, prompt);
        false
    }

    /// The question of [`ask_close`](Self::ask_close) with id `id` has
    /// changed while it is open: the list of other sessions arrived
    /// ([`ClosePrompt::others`]). The shell shows the new list in the open
    /// dialog and keeps everything the person did in it (the tick box, the
    /// name field). The default does nothing.
    fn update_close(&mut self, id: PromptId, prompt: &ClosePrompt) {
        let _ = (id, prompt);
    }

    /// Whether this shell can change a dialog that is open
    /// ([`update_close`](Self::update_close),
    /// [`update_close_all`](Self::update_close_all)). A shell whose dialogs
    /// run a modal loop that nothing can reach answers `false`: the core
    /// then waits a moment for the list before it asks. The default is
    /// `true`.
    fn updates_open_dialogs(&self) -> bool {
        true
    }

    /// Asks whether to end every session and close every window (the
    /// second, special confirmation of Close all): Cancel is the default,
    /// and the button that ends everything is enabled only while the tick
    /// box is set. Non-modal; the shell answers later with
    /// `TerminalWindow::answer_close_all(id, yes)`. Returns `false` when
    /// the shell has no such dialog: then nothing is ended.
    fn ask_close_all(&mut self, id: PromptId, prompt: &CloseAllPrompt) -> bool {
        let _ = (id, prompt);
        false
    }

    /// The question of [`ask_close_all`](Self::ask_close_all) with id `id`
    /// has changed while it is open (the list arrived, the number of
    /// sessions with it). The shell shows the new text and labels; the tick
    /// box is cleared when the number changed. The default does nothing.
    fn update_close_all(&mut self, id: PromptId, prompt: &CloseAllPrompt) {
        let _ = (id, prompt);
    }

    /// Closes every window of the application after Close all ended the
    /// sessions: the shell calls `TerminalWindow::close_for_end_all` on
    /// each, this one included. Returns `false` when the shell cannot:
    /// the core then closes only this window that way.
    fn close_all_windows(&mut self) -> bool {
        false
    }

    /// Closes every window of the application (`quit`). The shell asks at
    /// most one question for all of them: it collects each window's
    /// `TerminalWindow::close_state`, shows what `quit_plan` says and
    /// gives every window the answer through `TerminalWindow::quit_close`.
    /// Returns `false` when the shell cannot do that: the core then
    /// closes the window the action ran in.
    fn quit(&mut self) -> bool {
        false
    }

    /// Opens a URI the core's link policy approved (GTK `UriLauncher`;
    /// Win32 `ShellExecuteExW` with the "open" verb for http, https and
    /// mailto only).
    fn open_uri(&mut self, uri: &str) {
        let _ = uri;
    }

    /// Shows a local file in the file manager without opening it.
    fn reveal_path(&mut self, path: &std::path::Path) {
        let _ = path;
    }

    /// The chrome model or the strip height changed: Win32 recomputes its
    /// non-client area; GTK redraws.
    fn chrome_changed(&mut self) {}

    /// The tooltip for what the pointer is over in the strip (a tab's full
    /// title), or none. GTK: the drawing area's tooltip text. Win32: not
    /// shown yet (no tooltip control).
    fn set_tooltip(&mut self, text: Option<&str>) {
        let _ = text;
    }

    /// Starts an interactive window move from the current pointer press
    /// (GTK `gdk_toplevel_begin_move`; Win32 uses `HTCAPTION` instead).
    fn begin_move(&mut self) {}

    /// Starts an interactive resize from a drawn caption's border.
    fn begin_resize(&mut self, edge: crate::chrome::Edge) {
        let _ = edge;
    }

    /// Minimises the window.
    fn minimize(&mut self) {}

    /// Maximises or restores the window.
    fn toggle_maximize(&mut self) {}

    /// Enters or leaves full screen.
    fn toggle_fullscreen(&mut self) {}

    /// Shows the system window menu at a surface position (physical
    /// pixels).
    fn show_window_menu(&mut self, x: f64, y: f64) {
        let _ = (x, y);
    }

    /// Shows a native popup menu (context menu, new-tab profile menu) at a
    /// surface position; the shell answers with
    /// `TerminalWindow::menu_selected` or nothing when dismissed.
    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        let _ = (items, x, y);
    }

    /// [`show_menu`](Self::show_menu) with a tooltip per item (`tips[i]`
    /// goes with `items[i]`): why a greyed item cannot be chosen. The
    /// default shows the menu without them.
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        let _ = tips;
        self.show_menu(items, x, y);
    }

    /// Taskbar or dock progress (Windows `ITaskbarList3`; GTK has no API
    /// and ignores it).
    fn set_progress(&mut self, progress: Option<crate::chrome::TabProgress>) {
        let _ = progress;
    }

    /// Opens the settings window (`open_settings`; lazily built, never
    /// before the first frame) from `Instance::settings_model`, writing
    /// through `Instance::apply_setting`. The default does nothing (a trait
    /// default cannot know the config file); a shell without a settings
    /// window opens the user file with
    /// [`open_file`](Self::open_file)`(Instance::user_config_path)`.
    fn open_settings(&mut self) {}

    /// Opens the shell's own theme chooser (`choose_theme`: a window with
    /// the theme list and sample output, built only now, never before the
    /// first frame) and returns `true`. The default returns `false`: a
    /// shell without such a window, for which the core opens the themes
    /// palette instead.
    fn open_theme_chooser(&mut self) -> bool {
        false
    }

    /// The window now shows `colors` with `look` without a config reload
    /// behind it: the palette's theme preview, and its undo. A shell whose
    /// other windows follow the theme restyles them; the default does
    /// nothing.
    fn colors_shown(
        &mut self,
        _colors: &crabitty_config::model::Colors,
        _look: crate::apply::WindowLook,
    ) {
    }

    /// Brings back the windows of an earlier run (`restore_windows`; the
    /// window only asks while
    /// [`ProcessState::restore_available`](crate::instance::ProcessState::restore_available)
    /// says there are some). The default does nothing: a shell without
    /// window restore.
    fn restore_windows(&mut self) {}

    /// Opens the About dialog (`show_about`: palette, context menu, the
    /// Windows window menu; the animation asset is loaded only now).
    fn show_about(&mut self) {}

    /// Asks the shell for a file (theme import); answered with
    /// `TerminalWindow::file_picked`.
    fn pick_file(&mut self, token: ClipboardToken, purpose: FilePurpose) {
        let _ = (token, purpose);
    }

    /// Bring this window to the front for a request from another launch
    /// that turned out to mean this window (a plain window named where a
    /// session was asked for). `activation_token` is the launching
    /// program's, so the desktop lets the window take focus. The default
    /// does nothing.
    fn present_window(&mut self, activation_token: Option<&str>) {
        let _ = activation_token;
    }

    /// A token with which another window (of this process or another one)
    /// may take the focus from this one, asked for right after the user's
    /// key press or click in this window: on Wayland an xdg-activation
    /// token, on X11 a startup id. Passed to the other window's
    /// [`present_window`](Self::present_window). The default has none.
    fn grant_activation(&mut self) -> Option<String> {
        None
    }

    /// A plugin's call about windows that only the shell can carry out
    /// (plugin API 1.2). A shell that takes it answers later through
    /// `PluginBridge::window_reply` with the same token, and returns
    /// `true`. The default takes nothing: the core then answers that this
    /// build cannot do it.
    fn plugin_window_call(
        &mut self,
        plugin: &str,
        token: u64,
        call: crate::plugins::windows::WindowCall,
    ) -> bool {
        let _ = (plugin, token, call);
        false
    }

    /// The core wants another window in this process (`new_window`, a
    /// tab dragged out, a single-instance request).
    fn request_window(&mut self, request: crate::instance::WindowRequest) {
        let _ = request;
    }

    /// The person asked for a new window (the `new_window` action): as
    /// [`request_window`](Self::request_window), which the default calls.
    /// A shell that offers a project's layout file in a new window it
    /// opens tells this window apart from the others here.
    fn request_new_window(&mut self, request: crate::instance::WindowRequest) {
        self.request_window(request);
    }

    /// `move_tab_to_new_window`: the shell creates a window around `tab`
    /// with `TerminalWindow::from_detached_tab` (the panes keep running;
    /// their wakes go to the new window's waker from then on). The default
    /// returns the tab, which the core puts back where it was and shows a
    /// banner.
    #[cfg(feature = "desktop")]
    fn move_tab_to_new_window(
        &mut self,
        tab: crate::DetachedTab,
    ) -> Result<(), crate::DetachedTab> {
        Err(tab)
    }

    /// A tab drag left its strip: the shell starts the platform's drag
    /// (drag and drop on GTK, a dragging session on macOS, the captured
    /// pointer on Windows) and from then on reports to the windows where it
    /// is (`TerminalWindow::tab_drag_over`, `tab_drag_left`) and to this
    /// window how it ended (`TerminalWindow::tab_drag_ended`). `false`: no
    /// platform drag started; the core goes on reordering inside the strip.
    #[cfg(feature = "desktop")]
    fn begin_tab_drag(&mut self, drag: &TabDrag) -> bool {
        let _ = drag;
        false
    }

    /// `move_tab_to_window` and `move_pane_to_window` between two ordinary
    /// windows of this process: the shell finds `window` and hands it the
    /// tab with `TerminalWindow::adopt_tab` (the panes keep running; their
    /// wakes go to that window's waker from then on), and returns what that
    /// answers. The default returns the tab, which the core puts back
    /// where it was and says why.
    #[cfg(feature = "desktop")]
    fn move_tab_to_window(
        &mut self,
        window: crate::layout::WindowId,
        tab: crate::DetachedTab,
    ) -> Result<(), crate::DetachedTab> {
        let _ = window;
        Err(tab)
    }

    /// `open_config_file`: opens the user's config file in the system's
    /// handler for TOML files or text (GTK `FileLauncher`, Win32
    /// `ShellExecuteExW` "open"). The core creates the file first when it
    /// does not exist. Returns `false` when the shell cannot, and the core
    /// shows the path in a banner instead.
    fn open_file(&mut self, path: &std::path::Path) -> bool {
        let _ = path;
        false
    }

    // ------------------------------------------------------------ Phase 4
    //
    // Plugin UI (`docs/specs/plugins.md` section 6.6). Defaults do nothing:
    // a shell without panels shows a banner "this plugin's window is not
    // available on this platform yet" (the core does that when the method
    // returns `false`).

    /// Opens or replaces a plugin panel: a native window per platform built
    /// from the model, like the settings screen. The shell reports button
    /// presses, row activations, submissions and closing through
    /// `TerminalWindow::plugin_ui_event`. Returns `false` when the shell
    /// has no panel support.
    fn show_plugin_panel(&mut self, panel: &crate::plugins::PanelModel) -> bool {
        let _ = panel;
        false
    }

    /// Closes a plugin panel, if open.
    fn close_plugin_panel(&mut self, plugin: &str, panel: &str) {
        let _ = (plugin, panel);
    }

    /// Whether this shell shows plugin views as tabs of the window (plugin
    /// API 1.3). Without them the core refuses a view with a banner.
    fn view_tabs(&self) -> bool {
        false
    }

    /// Asks the user for a file on a plugin's behalf (the platform file
    /// dialog, titled with the plugin's name); answered with
    /// `TerminalWindow::plugin_ui_event(UiEvent::FileChosen | Cancelled)`.
    /// Returns `false` when the shell cannot.
    fn choose_plugin_file(&mut self, plugin: &str, prompt: u64, save: bool, title: &str) -> bool {
        let _ = (plugin, prompt, save, title);
        false
    }

    /// [`Self::choose_plugin_file`] with the file name the plugin
    /// suggested (a bare file name the host checked: no separators, not
    /// `.` or `..`; a save dialog starts with it). The default ignores the
    /// name.
    fn choose_plugin_file_named(
        &mut self,
        plugin: &str,
        prompt: u64,
        save: bool,
        title: &str,
        suggested: Option<&str>,
    ) -> bool {
        let _ = suggested;
        self.choose_plugin_file(plugin, prompt, save, title)
    }

    /// Shows a bar over the window's terminal that asks something, drawn
    /// as the shell draws its other offers (the windows of an earlier run,
    /// a project's layout file): `lines` of plain text, the first one the
    /// title, and up to three `buttons`. The bar never takes the keyboard.
    /// The shell takes the bar away when a button is pressed or the window
    /// closes, and answers through
    /// [`TerminalWindow::offer_answered`](crate::TerminalWindow::offer_answered)
    /// with the index of the button pressed, or `None` when the bar went
    /// without one. Returns whether a bar shows; the default shows none
    /// and the window says what it would have asked in a banner instead.
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        let _ = (id, lines, buttons);
        false
    }

    /// Takes the bar of question `id` away, when
    /// [`show_offer`](Self::show_offer) shows it: the question no longer
    /// stands (what it asked about was settled somewhere else). The shell
    /// gives no answer for it (no `offer_answered`). Nothing happens when
    /// no such bar shows; the default does nothing, as its `show_offer`
    /// shows no bar.
    fn hide_offer(&mut self, id: PromptId) {
        let _ = id;
    }

    /// Opens the help window (`open_help`), built from
    /// [`HelpModel::for_process`](crate::help::HelpModel::for_process), at
    /// `page`: a part name of [`help::part_names`](crate::help::part_names)
    /// (`keys`, `closing`, `overview`, ...); `None` shows the part it showed
    /// last, the key sheet at first. One help window per process: when it
    /// is open already, it comes forward at that part. Returns whether a
    /// window shows; the default shows none, and the window says so in a
    /// banner.
    fn open_help(&mut self, page: Option<&str>) -> bool {
        let _ = page;
        false
    }
}

/// A yes/no question for [`Host::confirm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Short question (dialog heading).
    pub title: String,
    /// Detail (plain text; the shell escapes it).
    pub detail: String,
    /// Label of the affirmative button ("Close", "Paste", "Open").
    pub accept: String,
    /// The affirmative choice is destructive (styled as such where the
    /// toolkit can).
    pub destructive: bool,
}

/// The question a window asks before it closes ([`Host::ask_close`]):
/// Detach, Close and (for a whole window) Close all, a tick box, the list
/// of the other sessions and a short text on the difference. The cancel
/// button is the shell's own. A pane or a tab is asked with the same
/// dialog: two choices, no tick box, no list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosePrompt {
    /// Short question (dialog heading).
    pub title: String,
    /// What each choice does and how to come back (plain text; the shell
    /// escapes it).
    pub detail: String,
    /// Label of the button that keeps the programs running. It is the
    /// default button. Not shown when [`no_detach`](Self::no_detach) says
    /// why there is no such choice.
    pub detach: String,
    /// Label of the button that ends the programs (destructive).
    pub close: String,
    /// Label of the third button, which ends every session and closes
    /// every window after a confirmation of its own
    /// ([`Host::ask_close_all`]). `None`: no third button (a pane or a
    /// tab).
    pub close_all: Option<String>,
    /// Why there is no Detach here, in one line shown in its place; `None`
    /// when Detach is offered.
    pub no_detach: Option<String>,
    /// Label of the tick box that stores the answer; empty: no tick box (a
    /// pane or a tab). Stores Detach or Close only: with Close all the tick
    /// is ignored, and a shell greys it while that button is the one about
    /// to be pressed.
    pub remember: String,
    /// The other sessions; `None`: the question shows no list.
    pub others: Option<SessionList>,
    /// Label of what opens [`difference`](Self::difference) ("What is the
    /// difference?"); the text is folded away behind it.
    pub difference_label: String,
    /// What Detach, Close and Close all each do, in a few sentences.
    pub difference: String,
    /// The name Detach gives the new session, which the person may
    /// change: the shell shows it in an editable field labelled
    /// [`name_label`](Self::name_label) and returns the text in
    /// [`CloseAnswer::name`]. While the text breaks the name rule
    /// ([`ClosePrompt::name_ok`]) Detach is disabled and
    /// [`name_rule`](Self::name_rule) shows. `None`: no field (a session
    /// window, several windows).
    pub name: Option<String>,
    /// Label of the name field.
    pub name_label: String,
    /// What a valid name is, shown while the field's text is not one.
    pub name_rule: String,
}

/// One answer to a [`ClosePrompt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloseChoice {
    /// Keep the programs running in a session and close the window.
    Detach,
    /// End the programs (a session window: end its session) and close
    /// the window.
    Close,
    /// End every session and close every window, after the confirmation
    /// of [`Host::ask_close_all`]. Never stored.
    CloseAll,
    /// Do nothing (also a dialog that was dismissed).
    Cancel,
}

/// One session as a close question lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionLine {
    /// Its name (cleaned).
    pub name: String,
    /// What runs in it, as a few words ("vim, cargo", "nothing is
    /// running").
    pub runs: String,
    /// Where it is: "detached", or where it is open.
    pub place: String,
}

impl SessionLine {
    /// The line a dialog shows: `name: runs, place`.
    #[must_use]
    pub fn text(&self) -> String {
        format!("{}: {}, {}", self.name, self.runs, self.place)
    }
}

/// The list of sessions a close question shows, which arrives a moment
/// after the dialog opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionList {
    /// Not known yet: the dialog says it is looking.
    Looking,
    /// The sessions, possibly none.
    Listed(Vec<SessionLine>),
    /// The list could not be had: why, as one sentence.
    Failed(String),
}

impl SessionList {
    /// What a dialog shows while it looks.
    pub const LOOKING: &'static str = "Looking for other sessions\u{2026}";
    /// What a dialog shows when no other session runs.
    pub const NONE: &'static str = "No other session is running.";

    /// The text a dialog shows: one line per session, or the sentence of
    /// [`LOOKING`](Self::LOOKING), [`NONE`](Self::NONE) or the failure.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Looking => Self::LOOKING.to_owned(),
            Self::Listed(l) if l.is_empty() => Self::NONE.to_owned(),
            Self::Listed(l) => l
                .iter()
                .map(SessionLine::text)
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Failed(why) => why.clone(),
        }
    }
}

/// The second, special confirmation of Close all ([`Host::ask_close_all`]):
/// what ends, what is not touched and why, a tick box that must be set
/// before the button that ends everything can be pressed, and Cancel as the
/// default. There is never a "do not ask again".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseAllPrompt {
    /// Short question (dialog heading): "End all sessions?".
    pub title: String,
    /// What happens, in a sentence or two.
    pub detail: String,
    /// The sessions and windows that end, with what runs in each and who
    /// else is attached; [`SessionList::Looking`] until the list arrived.
    pub ending: SessionList,
    /// What is not touched, one line each, with the reason.
    pub kept: Vec<String>,
    /// How many sessions end; `None` while the list is not known (the
    /// button then stays disabled whatever the tick box says).
    pub count: Option<usize>,
    /// Label of the tick box.
    pub tick: String,
    /// Label of the button that ends everything (destructive; enabled only
    /// while the tick box is set and [`count`](Self::count) is known).
    pub accept: String,
    /// Label of the default button, which ends nothing.
    pub cancel: String,
}

impl CloseAllPrompt {
    /// The text under the heading: the detail, what ends and what is kept.
    #[must_use]
    pub fn body(&self) -> String {
        let mut out = self.detail.clone();
        out.push_str("\n\n");
        out.push_str(&self.ending.text());
        if !self.kept.is_empty() {
            out.push_str("\n\n");
            out.push_str(&self.kept.join("\n"));
        }
        out
    }

    /// Whether the button that ends everything may be enabled now, with
    /// the tick box `ticked`.
    #[must_use]
    pub fn may_accept(&self, ticked: bool) -> bool {
        ticked && self.count.is_some()
    }
}

/// The user's answer to a [`ClosePrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CloseAnswer {
    /// The button.
    pub choice: CloseChoice,
    /// The tick box was set: the choice is stored and not asked again.
    /// Ignored with [`CloseChoice::Cancel`].
    pub remember: bool,
    /// The text of the name field ([`ClosePrompt::name`]) when the
    /// question had one; `None` otherwise.
    pub name: Option<String>,
}

/// A tab that left its strip in a drag, for [`Host::begin_tab_drag`].
#[derive(Clone, Debug, PartialEq)]
pub struct TabDrag {
    /// The tab.
    pub tab: crate::layout::TabId,
    /// Its title, for the picture that follows the pointer (cleaned,
    /// short).
    pub title: String,
    /// Where the pointer is now, in the units of pointer events.
    pub x: f64,
    /// As `x`.
    pub y: f64,
}

/// One entry of a native menu for [`Host::show_menu`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    /// Runs an action.
    Action {
        /// Label.
        label: String,
        /// What runs.
        action: crabitty_config::ActionRef,
        /// Chord shown as the accelerator text.
        chord: Option<String>,
        /// Greyed out.
        enabled: bool,
    },
    /// A separator.
    Separator,
}

/// Why the core asks for a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilePurpose {
    /// A colour scheme to import (iTerm2, Base16/24, Ghostty, Windows
    /// Terminal, Kitty, Alacritty).
    ImportTheme,
}
