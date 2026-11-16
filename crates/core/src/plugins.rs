//! The plugin seam of the core (`docs/specs/plugins.md` section 9, ADR
//! 0127). No WebAssembly runtime and no plugin code lives here: the core
//! only defines what it offers to, and accepts from, a plugin host.
//!
//! - The shell creates the host (crate `crates/plugin-host`, which links
//!   the runtime) **after its first frame** and hands it to the process as a
//!   [`PluginBridge`] ([`crate::instance::ProcessState::set_plugin_bridge`]).
//!   The launcher never links the host; neither does this crate.
//! - The UI thread calls the bridge only through non-blocking methods: each
//!   one enqueues work for the host's threads and returns.
//! - The host answers with [`PluginRequest`]s, drained on the UI thread
//!   after a wake ([`PluginBridge::take_requests`]). The window turns them
//!   into notifications, status segments, prompts, panels and panes.
//! - Plugin threads read panes only through [`PaneAccess`], which the core
//!   implements with the same batched, bounded lock holds as search
//!   (daily-driver spec 5.2): a plugin can never hold a pane lock or block
//!   the UI thread.

use std::sync::Arc;

use hermitty_config::ActionRef;

use crate::action::{ActionError, Entry};
use crate::host::ConfirmRequest;
use crate::layout::{PaneId, TabId, WindowId};

/// What the core hands the host when it starts.
pub struct BridgeStart {
    /// Wakes the UI thread when requests are queued.
    pub waker: Arc<dyn crate::Waker>,
    /// Read access to panes for plugin threads.
    pub panes: Arc<dyn PaneAccess>,
    /// The audit seam (daily-driver spec 20): finished commands, with gap
    /// markers when nobody was attached.
    pub commands: Arc<crate::events::CommandLog>,
}

impl std::fmt::Debug for BridgeStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeStart").finish_non_exhaustive()
    }
}

/// Why the host did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// Called before the first frame was presented (plugins spec 4.1).
    BeforeFirstFrame,
    /// `plugins.enabled = false`.
    Disabled,
    /// Anything else (shown once in a banner).
    Other(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeFirstFrame => f.write_str("plugins cannot start before the first frame"),
            Self::Disabled => f.write_str("plugins are disabled"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for BridgeError {}

/// The plugin host as the UI thread sees it. Every method returns at once.
pub trait PluginBridge: Send {
    /// Starts the host: reads the manifest index on a worker thread, then
    /// publishes contributions and activates `onStartupFinished` plugins by
    /// priority band. Must fail with [`BridgeError::BeforeFirstFrame`]
    /// unless [`crate::trace::first_frame_presented`].
    fn start(&mut self, start: BridgeStart) -> Result<(), BridgeError>;

    /// The current contributions (cheap: an `Arc` clone). Changes are
    /// announced with [`PluginRequest::ContributionsChanged`].
    fn contributions(&self) -> Arc<Contributions>;

    /// Runs a plugin action (activating the plugin first if needed).
    /// Errors only for an unknown or disabled plugin; the outcome of the
    /// call itself arrives later (a failing action is shown as a banner).
    fn run_action(&mut self, action: &ActionRef, context: Invocation) -> Result<(), ActionError>;

    /// The user answered a plugin's prompt or used its panel.
    fn ui_event(&mut self, plugin: &str, event: UiEvent);

    /// Something happened in the terminal. Never blocks: the host drops
    /// events nobody subscribed to and counts losses.
    fn core_event(&mut self, event: CoreEvent);

    /// Enables or disables a plugin live: disabling deactivates it, removes
    /// its contributions and closes its panels and prompts (owner spec
    /// 5.6).
    fn set_enabled(&mut self, plugin: &str, enabled: bool);

    /// Requests queued for the UI thread, oldest first.
    fn take_requests(&mut self) -> Vec<PluginRequest>;

    /// Deactivates every plugin (bounded by the call deadline) and stops
    /// the host's threads. Called before the process exits.
    fn shutdown(&mut self);
}

/// Where an action or event came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Invocation {
    /// Window.
    pub window: Option<WindowId>,
    /// Focused pane.
    pub pane: Option<PaneId>,
}

/// Everything the enabled plugins contribute, as the UI shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contributions {
    /// Bumped on every change.
    pub generation: u64,
    /// Palette entries: one per declared action (stubs until activation)
    /// plus dynamic entries, with [`crate::action::Category::Plugin`].
    pub palette: Vec<Entry>,
    /// Default key bindings: (chord, action), merged under the user's
    /// `[keybinds]`; a chord already bound by a built-in or the user is
    /// skipped and reported on the plugin page.
    pub keybinds: Vec<(String, ActionRef)>,
    /// Menu entries.
    pub menus: Vec<MenuContribution>,
    /// Status segments with their current content.
    pub status: Vec<StatusSegment>,
    /// Profiles (`<plugin-id>/<name>`).
    pub profiles: Vec<ProfileContribution>,
    /// One summary per installed plugin (the plugin page and the palette).
    pub plugins: Vec<PluginSummary>,
}

/// Menu location of a contribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuPlace {
    /// Terminal context menu.
    Context,
    /// Tab menu.
    Tab,
    /// New-tab menu.
    NewTab,
}

/// A contributed menu entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuContribution {
    /// Where.
    pub place: MenuPlace,
    /// Label (the shell appends nothing; the plugin's name is in the
    /// submenu the shell groups plugin entries under).
    pub label: String,
    /// What runs.
    pub action: ActionRef,
    /// Owning plugin.
    pub plugin: String,
}

/// Tone of a status segment or banner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// Normal.
    #[default]
    Normal,
    /// Accent.
    Accent,
    /// Warning.
    Warning,
    /// Error.
    Error,
}

/// A status segment (renderer-drawn in the chrome; daily-driver spec 20:
/// `ChromeModel` gains status segments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSegment {
    /// Owning plugin.
    pub plugin: String,
    /// Item id from the manifest.
    pub item: String,
    /// `None` = every window.
    pub window: Option<WindowId>,
    /// Text (at most 48 characters, sanitised by the host).
    pub text: String,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Run on click.
    pub action: Option<ActionRef>,
    /// Tone.
    pub tone: Tone,
    /// Right side (else left).
    pub right: bool,
    /// Order within the side.
    pub priority: i16,
}

/// A contributed profile (`docs/specs/plugins.md` 9.4; the
/// `ProfileProvider` seam of daily-driver spec 20).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileContribution {
    /// `<plugin-id>/<name>`, the value of `new_tab:<profile>`.
    pub id: String,
    /// Display name (`<plugin name>: <name>`).
    pub title: String,
    /// Program and arguments (validated by the host against the plugin's
    /// `pane.open:` list; never run through a shell).
    pub argv: Vec<String>,
    /// Starting directory.
    pub cwd: Option<String>,
    /// Extra environment.
    pub env: Vec<(String, String)>,
    /// Theme.
    pub theme: Option<String>,
    /// Palette keywords.
    pub keywords: String,
}

/// Lifecycle state shown on the plugin page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginState {
    /// Installed, enabled, not running (stubs only).
    Idle,
    /// Activating.
    Activating,
    /// Running.
    Active,
    /// Disabled by the user.
    Disabled,
    /// Stopped after a trap, timeout or limit; the reason.
    Failed(String),
    /// Will not load (incompatible API, missing dependency, sandbox
    /// unavailable); the reason.
    Unavailable(String),
}

/// One installed plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSummary {
    /// Id.
    pub id: String,
    /// Name.
    pub name: String,
    /// Version.
    pub version: String,
    /// Trust label (`bundled`, `trusted`, ...).
    pub trust: &'static str,
    /// Untrusted badge.
    pub untrusted: bool,
    /// State.
    pub state: PluginState,
    /// A high-risk capability (`scrollback.read`, `pty.write`,
    /// `terminal.commands`) was used in the last 10 seconds: the chrome
    /// shows the indicator (owner spec 5.6).
    pub high_risk_active: bool,
}

/// Something the terminal did, for plugin events and activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    /// A pane opened.
    PaneOpened {
        /// Window.
        window: WindowId,
        /// Tab.
        tab: TabId,
        /// Pane.
        pane: PaneId,
    },
    /// A pane closed.
    PaneClosed(PaneId),
    /// Focus moved to a pane.
    PaneFocused(PaneId),
    /// A pane's title changed.
    TitleChanged(PaneId, String),
    /// A pane's OSC 7 directory changed.
    CwdChanged(PaneId, String),
    /// BEL.
    Bell(PaneId),
    /// The configuration was reloaded (plugin settings may have changed).
    ConfigReloaded,
    /// Light/dark appearance changed (`true` = dark).
    Appearance(bool),
    /// A link with a scheme no built-in handles was opened (`onUri:`).
    UriOpened(String),
}

/// What the user did in a plugin's UI (mirrors the WIT `ui-event`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiEvent {
    /// A confirm prompt was answered.
    Confirmed(u64, bool),
    /// A text prompt was answered.
    Text(u64, String),
    /// A pick prompt was answered (item id).
    Picked(u64, String),
    /// A prompt or file dialog was dismissed.
    Cancelled(u64),
    /// A panel button.
    Button {
        /// Panel.
        panel: String,
        /// Button id.
        button: String,
    },
    /// A list row was activated.
    Row {
        /// Panel.
        panel: String,
        /// Row id.
        row: String,
        /// Row action id (empty for Enter or double-click).
        action: String,
    },
    /// A form was submitted.
    Submitted {
        /// Panel.
        panel: String,
        /// Button id.
        button: String,
        /// Field values.
        values: Vec<(String, String)>,
    },
    /// The user closed a panel.
    PanelClosed(String),
    /// A file dialog answered (prompt id, the chosen path; the host turns
    /// it into a handle for the plugin).
    FileChosen(u64, std::path::PathBuf),
}

/// A request from the host to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginRequest {
    /// Contributions changed: re-read [`PluginBridge::contributions`] and
    /// refresh the palette registry, keymap, menus, status and profiles.
    ContributionsChanged,
    /// A desktop notification through the core's policy and rate limits
    /// (the body ends with "from <plugin name>").
    Notify {
        /// Plugin.
        plugin: String,
        /// Title.
        title: String,
        /// Body.
        body: String,
        /// 0 low, 1 normal, 2 critical.
        urgency: u8,
    },
    /// A yes/no prompt (answered with [`UiEvent::Confirmed`]).
    Confirm {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Question.
        request: ConfirmRequest,
    },
    /// A one-line text prompt in the palette's prompt line.
    TextPrompt {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Label.
        label: String,
        /// Initial text.
        initial: String,
        /// Do not echo.
        secret: bool,
    },
    /// A pick prompt in the palette: (item id, title, detail, keywords).
    Pick {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Items.
        items: Vec<(String, String, Option<String>, String)>,
    },
    /// Close a prompt.
    ClosePrompt {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
    },
    /// Open or replace a panel window.
    ShowPanel(PanelModel),
    /// Close a panel window.
    ClosePanel {
        /// Plugin.
        plugin: String,
        /// Panel id.
        panel: String,
    },
    /// Ask for a file (answered with [`UiEvent::FileChosen`]).
    ChooseFile {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Save (else open).
        save: bool,
        /// Dialog title.
        title: String,
        /// Suggested file name.
        suggested: Option<String>,
    },
    /// Open a pane (validated by the host: profile or allow-listed argv).
    OpenPane {
        /// Plugin.
        plugin: String,
        /// Reply token (the host learns the pane id from the reply).
        token: u64,
        /// Profile.
        profile: Option<String>,
        /// Explicit argv.
        argv: Option<Vec<String>>,
        /// Directory.
        cwd: Option<String>,
        /// Window.
        window: Option<WindowId>,
        /// 0 tab, 1 split right, 2 split down, 3 window.
        placement: u8,
    },
    /// Focus a pane.
    Focus(PaneId),
    /// Type or paste into a pane (`pty.write`, checked by the host).
    SendText {
        /// Pane.
        pane: PaneId,
        /// Text (at most 64 KiB).
        text: String,
        /// Paste (bracketed when enabled) rather than typed.
        paste: bool,
    },
    /// Put text on the clipboard.
    SetClipboard(String),
    /// A plugin stopped or misbehaved: show a banner with "Restart" and
    /// "Disable" (spec 4.7).
    Problem {
        /// Plugin.
        plugin: String,
        /// What happened, plain text.
        message: String,
    },
}

/// A panel (a native window per platform, rendered from this model like
/// the settings screen; plugins spec 6.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelModel {
    /// Plugin.
    pub plugin: String,
    /// Panel id from the manifest.
    pub panel: String,
    /// Title (the shell adds the plugin's name).
    pub title: String,
    /// Window it belongs to (`None` = the focused one).
    pub window: Option<WindowId>,
    /// Content.
    pub content: PanelContent,
    /// Buttons: (id, label, tone).
    pub buttons: Vec<(String, String, Tone)>,
}

/// What a panel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelContent {
    /// Plain text in the terminal font.
    Text(String),
    /// A filterable list.
    List {
        /// Rows.
        rows: Vec<PanelRow>,
        /// Row actions: (id, label, tone).
        row_actions: Vec<(String, String, Tone)>,
    },
    /// A form, built from the settings screen's widgets.
    Form(Vec<FormField>),
}

/// A list row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelRow {
    /// Id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Detail.
    pub detail: Option<String>,
    /// Group heading.
    pub group: Option<String>,
    /// Badges.
    pub badges: Vec<String>,
    /// Tone.
    pub tone: Tone,
}

/// A form field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    /// Id.
    pub id: String,
    /// Label.
    pub label: String,
    /// Help text.
    pub help: Option<String>,
    /// Widget.
    pub kind: FieldKind,
    /// Value as text.
    pub value: String,
    /// Validation message.
    pub error: Option<String>,
}

/// Form widgets (the settings screen's `Widget` kinds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// One line; `true` = secret.
    Text(bool),
    /// Several lines.
    Multiline,
    /// On/off.
    Toggle,
    /// Integer in range.
    Integer(i64, i64),
    /// One of (value, label).
    Choice(Vec<(String, String)>),
}

/// A pane as plugin threads see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSnapshot {
    /// Pane.
    pub pane: PaneId,
    /// Tab.
    pub tab: TabId,
    /// Window.
    pub window: WindowId,
    /// Title.
    pub title: String,
    /// OSC 7 directory.
    pub cwd: Option<String>,
    /// Foreground process basename.
    pub foreground: Option<String>,
    /// Profile.
    pub profile: Option<String>,
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
    /// Focused.
    pub focused: bool,
    /// Shell integration active.
    pub integrated: bool,
}

/// Why a pane read failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneAccessError {
    /// The pane closed.
    Gone,
    /// Over a size limit.
    TooLarge,
    /// Not implemented in the skeleton.
    NotImplemented,
}

/// Completed output lines of a pane, delivered from its IO thread.
pub trait OutputSink: Send + Sync {
    /// New completed lines. Must not block; a full queue drops and counts.
    fn lines(&self, pane: PaneId, lines: &[String]);
}

/// Read access to panes for plugin threads (implemented by the core over
/// its window registry; plugins spec 9.2).
pub trait PaneAccess: Send + Sync {
    /// Every open pane.
    fn panes(&self) -> Vec<PaneSnapshot>;

    /// Text of `count` rows starting `start` rows above the bottom of the
    /// screen, at most `max_bytes` in total. Takes the pane's lock in
    /// bounded batches, never for longer than search does.
    fn read_rows(
        &self,
        pane: PaneId,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError>;

    /// Starts (or with `None` stops) completed-line delivery for a pane.
    /// The pane's IO thread checks one atomic flag per read when nobody
    /// listens, so an unsubscribed pane pays nothing. `false` when not
    /// supported.
    fn subscribe_output(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
        let _ = (pane, sink);
        false
    }
}

/// The skeleton's [`PaneAccess`]: no panes.
#[derive(Debug, Default)]
pub struct NoPanes;

impl PaneAccess for NoPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Vec::new()
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Err(PaneAccessError::NotImplemented)
    }
}

/// A bridge that has no plugins (multiple-instance tests, `plugins.enabled
/// = false`, and every shell until the host is integrated).
#[derive(Debug, Default)]
pub struct NullBridge {
    contributions: Arc<Contributions>,
}

impl PluginBridge for NullBridge {
    fn start(&mut self, _start: BridgeStart) -> Result<(), BridgeError> {
        if crate::trace::first_frame_presented() {
            Ok(())
        } else {
            Err(BridgeError::BeforeFirstFrame)
        }
    }
    fn contributions(&self) -> Arc<Contributions> {
        self.contributions.clone()
    }
    fn run_action(&mut self, action: &ActionRef, _context: Invocation) -> Result<(), ActionError> {
        Err(ActionError::Unknown(action.id().to_owned()))
    }
    fn ui_event(&mut self, _plugin: &str, _event: UiEvent) {}
    fn core_event(&mut self, _event: CoreEvent) {}
    fn set_enabled(&mut self, _plugin: &str, _enabled: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}
