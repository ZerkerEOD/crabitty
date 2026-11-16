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

    /// The `[plugins]` settings and the `[plugin."<id>"]` tables, right
    /// after [`start`](Self::start) and after every reload that changed
    /// them (live limits, `settings.get-all`, the `settings` event). The
    /// core itself turns changes of `plugins.disabled` into
    /// [`set_enabled`](Self::set_enabled) calls and `plugins.enabled =
    /// false` into [`shutdown`](Self::shutdown). Default: ignored.
    fn configure(&mut self, config: &PluginsConfig) {
        let _ = config;
    }

    /// The answer to [`PluginRequest::OpenPane`]: the pane that opened, or
    /// why none did. Default: ignored.
    fn pane_opened(&mut self, plugin: &str, token: u64, result: Result<PaneId, String>) {
        let _ = (plugin, token, result);
    }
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
    /// Settings pages: one per enabled plugin that declares `[[settings]]`
    /// (spec 9.5), from the manifest index, before activation.
    pub settings: Vec<PluginSettingsPage>,
}

/// One plugin's settings page (spec 9.5), generated from its manifest's
/// `[[settings]]`; the values live in `[plugin."<id>"]` of the user's
/// config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSettingsPage {
    /// Plugin id.
    pub plugin: String,
    /// Plugin name (the page title).
    pub name: String,
    /// The declared settings, in manifest order.
    pub settings: Vec<PluginSetting>,
}

/// One declared setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSetting {
    /// Key (`[a-z0-9_]`, at most 32 bytes).
    pub key: String,
    /// Row title.
    pub title: String,
    /// Help text.
    pub description: String,
    /// Type.
    pub kind: PluginSettingKind,
    /// Default, as TOML text of the type (`true`, `5`, `"x"`).
    pub default: String,
}

/// The type of a declared setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginSettingKind {
    /// `true` / `false`.
    Bool,
    /// An integer in `min..=max`.
    Integer {
        /// Minimum.
        min: i64,
        /// Maximum.
        max: i64,
    },
    /// A string.
    String,
    /// One of these strings.
    Choice(Vec<String>),
    /// A list of strings.
    StringList,
}

impl PluginSetting {
    /// Whether `value` fits this setting's type, range and choices.
    pub fn accepts(&self, value: &PluginValue) -> bool {
        match (&self.kind, value) {
            (PluginSettingKind::Bool, PluginValue::Bool(_)) => true,
            (PluginSettingKind::Integer { min, max }, PluginValue::Integer(i)) => {
                (*min..=*max).contains(i)
            }
            (PluginSettingKind::String, PluginValue::String(_)) => true,
            (PluginSettingKind::Choice(c), PluginValue::String(s)) => c.contains(s),
            (PluginSettingKind::StringList, PluginValue::StringList(_)) => true,
            _ => false,
        }
    }

    /// The declared default as a value (`None` when the manifest's text
    /// does not parse as the type; the host's manifest check prevents it).
    pub fn default_value(&self) -> Option<PluginValue> {
        PluginValue::parse_toml_text(&self.default).filter(|v| self.accepts(v))
    }
}

pub use hermitty_config::plugin::{PluginTable, PluginValue};

/// A plugin's settings in force: every declared key with the value from
/// `[plugin."<id>"]` when it fits the declaration, else the default; and
/// one problem line per value that did not fit (shown on the plugin's page;
/// keys the manifest does not declare are kept in the file and ignored).
/// This is what `settings.get-all` returns to the plugin.
pub fn effective_settings(
    page: &PluginSettingsPage,
    table: Option<&PluginTable>,
) -> (Vec<(String, PluginValue)>, Vec<String>) {
    let mut values = Vec::with_capacity(page.settings.len());
    let mut problems = Vec::new();
    for s in &page.settings {
        let configured = table.and_then(|t| t.get(&s.key));
        let value = match configured {
            Some(v) if s.accepts(v) => Some(v.clone()),
            Some(v) => {
                problems.push(format!(
                    "{}: {} does not fit; using the default",
                    s.key,
                    v.to_toml_text()
                ));
                s.default_value()
            }
            None => s.default_value(),
        };
        if let Some(v) = value {
            values.push((s.key.clone(), v));
        }
    }
    (values, problems)
}

/// The `[plugins]` settings and every `[plugin."<id>"]` table, as the core
/// hands them to the host at start and after every reload
/// ([`PluginBridge::configure`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginsConfig {
    /// `[plugins]`.
    pub plugins: hermitty_config::model::Plugins,
    /// `[plugin."<id>"]` tables.
    pub tables: std::collections::BTreeMap<String, PluginTable>,
}

impl PluginsConfig {
    /// From a configuration.
    pub fn of(config: &hermitty_config::Config) -> Self {
        Self {
            plugins: config.plugins.clone(),
            tables: config.plugin.clone(),
        }
    }
}

/// Creates the plugin host. The GUI executable installs one with
/// [`set_bridge_factory`] before its first window; the core calls it after
/// the first frame was presented, only when `plugins.enabled` is true, so
/// no plugin crate is touched before then (plugins spec 4.1). A process
/// without a factory (tests, the launcher) never runs plugins.
pub trait BridgeFactory: Send + Sync {
    /// A host for this process, not started.
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge>;
}

static FACTORY: std::sync::Mutex<Option<Arc<dyn BridgeFactory>>> = std::sync::Mutex::new(None);

/// Installs the process's [`BridgeFactory`] (replacing any earlier one).
pub fn set_bridge_factory(factory: Arc<dyn BridgeFactory>) {
    *FACTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(factory);
}

/// The installed [`BridgeFactory`], if any.
pub fn bridge_factory() -> Option<Arc<dyn BridgeFactory>> {
    FACTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The per-user directories the plugin store uses (spec 7.6), from the
/// environment: Linux `$XDG_DATA_HOME`, `$XDG_STATE_HOME`,
/// `$XDG_CACHE_HOME` and `$XDG_CONFIG_HOME` (else `~/.local/share`,
/// `~/.local/state`, `~/.cache`, `~/.config`), each with the brand's
/// directory name; Windows `%APPDATA%` (data, config) and
/// `%LOCALAPPDATA%` (state, cache). Relative values are ignored (XDG Base
/// Directory specification). Bundled plugins: `<exe dir>/plugins` on
/// Windows, `<prefix>/lib/<dir>/plugins` on Linux (the GUI binary lives in
/// `<prefix>/lib/<dir>/` or next to the launcher in `<prefix>/bin`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDirs {
    /// Data.
    pub data: std::path::PathBuf,
    /// State.
    pub state: std::path::PathBuf,
    /// Cache.
    pub cache: std::path::PathBuf,
    /// Config.
    pub config: std::path::PathBuf,
    /// Bundled plugins, if a candidate directory exists.
    pub bundled: Option<std::path::PathBuf>,
}

impl PluginDirs {
    /// For this user and executable; `None` without a home directory.
    pub fn from_env() -> Option<Self> {
        let exe = std::env::current_exe().ok();
        Self::resolve(cfg!(windows), &|k| std::env::var_os(k), exe.as_deref())
    }

    /// [`from_env`](Self::from_env) with the environment and executable
    /// given (tests).
    pub fn resolve(
        windows: bool,
        env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
        exe: Option<&std::path::Path>,
    ) -> Option<Self> {
        use std::path::PathBuf;
        let abs = |k: &str| {
            env(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| {
                    if windows {
                        let s = p.to_string_lossy();
                        let b = s.as_bytes();
                        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':')
                            || s.starts_with("\\\\")
                    } else {
                        p.is_absolute()
                    }
                })
        };
        let dir = hermitty_brand::DIR_NAME;
        let (data, state, cache, config) = if windows {
            let roaming = abs("APPDATA")?;
            let local = abs("LOCALAPPDATA").unwrap_or_else(|| roaming.clone());
            (
                roaming.join(dir),
                local.join(dir).join("state"),
                local.join(dir),
                roaming.join(dir),
            )
        } else {
            let home = abs("HOME");
            let base =
                |var: &str, rel: &str| abs(var).or_else(|| home.as_ref().map(|h| h.join(rel)));
            (
                base("XDG_DATA_HOME", ".local/share")?.join(dir),
                base("XDG_STATE_HOME", ".local/state")?.join(dir),
                base("XDG_CACHE_HOME", ".cache")?.join(dir),
                base("XDG_CONFIG_HOME", ".config")?.join(dir),
            )
        };
        let bundled = exe.and_then(std::path::Path::parent).and_then(|bin| {
            let candidates = if windows {
                vec![bin.join("plugins")]
            } else {
                vec![
                    bin.join("plugins"),
                    bin.parent()
                        .map(|p| p.join("lib").join(dir).join("plugins"))
                        .unwrap_or_default(),
                ]
            };
            candidates.into_iter().find(|c| c.is_dir())
        });
        Some(Self {
            data,
            state,
            cache,
            config,
            bundled,
        })
    }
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

    /// `count` completed rows the pane's IO thread skipped without reading
    /// them (a burst larger than one delivery), to be counted as lost like
    /// lines the sink drops. Default: ignored.
    fn lost(&self, pane: PaneId, count: u64) {
        let _ = (pane, count);
    }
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

    /// Starts (or with `None` stops) raw output recording for a pane the
    /// user switched recording on (the audit seam, spec 6.5 `recording`
    /// and 9.5): the pane's IO thread hands every chunk of program output,
    /// before parsing, to `sink` with its running byte offset. Never
    /// input. `false` when not supported or the pane is gone.
    fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
        let _ = (pane, sink);
        false
    }
}

/// Raw output of a recorded pane (the audit seam). Every method has a
/// no-op default, so a host implements only what it uses.
pub trait RecordSink: Send + Sync {
    /// Program output bytes starting at `offset` (bytes recorded so far in
    /// this recording). Must not block; drop and count when full.
    fn bytes(&self, pane: PaneId, offset: u64, data: &[u8]) {
        let _ = (pane, offset, data);
    }

    /// The recording ended (unsubscribed, or the pane closed) after
    /// `total` bytes.
    fn ended(&self, pane: PaneId, total: u64) {
        let _ = (pane, total);
    }
}

/// Most lines a [`BoundedOutput`] holds (plugins spec 4.6: 1024 events).
pub const OUTPUT_QUEUE_LINES: usize = 1024;
/// Most bytes a [`BoundedOutput`] holds (spec 4.6: 1 MiB).
pub const OUTPUT_QUEUE_BYTES: usize = 1 << 20;
/// Longest line delivered (spec 6.5: 4 KiB; longer lines are clipped at a
/// character boundary).
pub const OUTPUT_LINE_BYTES: usize = 4096;

/// A bounded [`OutputSink`]: pane IO threads push completed lines and never
/// block; when the queue holds [`OUTPUT_QUEUE_LINES`] lines or
/// [`OUTPUT_QUEUE_BYTES`] bytes, new lines are dropped and counted; the
/// consumer drains a batch and the count of lines lost since the last
/// drain (the WIT `lost` event).
#[derive(Debug, Default)]
pub struct BoundedOutput {
    inner: std::sync::Mutex<OutputQueue>,
}

#[derive(Debug, Default)]
struct OutputQueue {
    lines: std::collections::VecDeque<(PaneId, String)>,
    bytes: usize,
    lost: u64,
}

impl BoundedOutput {
    /// Empty.
    pub fn new() -> Self {
        Self::default()
    }

    /// At most `max` lines, oldest first, and the number of lines dropped
    /// since the previous drain.
    pub fn drain(&self, max: usize) -> (Vec<(PaneId, String)>, u64) {
        let mut q = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = max.min(q.lines.len());
        let out: Vec<_> = q.lines.drain(..n).collect();
        q.bytes -= out.iter().map(|(_, l)| l.len()).sum::<usize>();
        (out, std::mem::take(&mut q.lost))
    }

    /// Lines queued now.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lines
            .len()
    }

    /// Whether nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl OutputSink for BoundedOutput {
    fn lines(&self, pane: PaneId, lines: &[String]) {
        let mut q = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for l in lines {
            let len = l.len().min(OUTPUT_LINE_BYTES);
            if q.lines.len() >= OUTPUT_QUEUE_LINES || q.bytes + len > OUTPUT_QUEUE_BYTES {
                q.lost += 1;
                continue;
            }
            q.bytes += len;
            q.lines.push_back((pane, clip_to(l, OUTPUT_LINE_BYTES)));
        }
    }

    fn lost(&self, _pane: PaneId, count: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lost += count;
    }
}

/// `s` clipped to at most `max` bytes at a character boundary.
pub fn clip_to(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn plugin_dirs_follow_the_platform_rules() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(*v))
            }
        };
        let dir = hermitty_brand::DIR_NAME;
        let linux = PluginDirs::resolve(
            false,
            &env(&[
                ("HOME", "/h"),
                ("XDG_CACHE_HOME", "/c"),
                ("XDG_DATA_HOME", "rel"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(linux.cache, PathBuf::from("/c").join(dir));
        assert_eq!(
            linux.data,
            Path::new("/h/.local/share").join(dir),
            "relative ignored"
        );
        assert_eq!(linux.state, Path::new("/h/.local/state").join(dir));
        assert_eq!(linux.config, Path::new("/h/.config").join(dir));
        assert_eq!(linux.bundled, None);
        assert_eq!(PluginDirs::resolve(false, &env(&[]), None), None);
        let win = PluginDirs::resolve(
            true,
            &env(&[("APPDATA", r"C:\R"), ("LOCALAPPDATA", r"C:\L")]),
            None,
        )
        .unwrap();
        assert_eq!(win.data, PathBuf::from(r"C:\R").join(dir));
        assert_eq!(win.cache, PathBuf::from(r"C:\L").join(dir));
        assert_eq!(
            PluginDirs::resolve(true, &env(&[("APPDATA", "rel")]), None),
            None
        );
    }

    #[test]
    fn bounded_output_drops_and_counts() {
        let q = BoundedOutput::new();
        let p = PaneId(1);
        let lines: Vec<String> = (0..OUTPUT_QUEUE_LINES + 3).map(|i| i.to_string()).collect();
        q.lines(p, &lines);
        q.lost(p, 2);
        let (got, lost) = q.drain(10);
        assert_eq!(got.len(), 10);
        assert_eq!(lost, 5);
        assert_eq!(q.drain(usize::MAX).0.len(), OUTPUT_QUEUE_LINES - 10);
        assert_eq!(q.drain(1), (Vec::new(), 0));
        // Byte bound, and lines clipped to 4 KiB at a character boundary.
        let big = "é".repeat(OUTPUT_LINE_BYTES);
        q.lines(p, &vec![big; 300]);
        let (got, lost) = q.drain(usize::MAX);
        assert!(got.iter().all(|(_, l)| l.len() <= OUTPUT_LINE_BYTES));
        assert_eq!(got.len(), OUTPUT_QUEUE_BYTES / OUTPUT_LINE_BYTES);
        assert_eq!(lost, 300 - got.len() as u64);
    }

    #[test]
    fn effective_settings_fall_back_to_defaults() {
        let page = PluginSettingsPage {
            plugin: "com.example.x".into(),
            name: "X".into(),
            settings: vec![
                PluginSetting {
                    key: "n".into(),
                    title: "N".into(),
                    description: String::new(),
                    kind: PluginSettingKind::Integer { min: 1, max: 9 },
                    default: "3".into(),
                },
                PluginSetting {
                    key: "mode".into(),
                    title: "Mode".into(),
                    description: String::new(),
                    kind: PluginSettingKind::Choice(vec!["a".into(), "b".into()]),
                    default: "\"a\"".into(),
                },
            ],
        };
        let mut t = PluginTable::default();
        t.0.insert("n".into(), PluginValue::Integer(42));
        t.0.insert("mode".into(), PluginValue::String("b".into()));
        t.0.insert("undeclared".into(), PluginValue::Bool(true));
        let (values, problems) = effective_settings(&page, Some(&t));
        assert_eq!(
            values,
            [
                ("n".to_owned(), PluginValue::Integer(3)),
                ("mode".to_owned(), PluginValue::String("b".into()))
            ]
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        let (values, _) = effective_settings(&page, None);
        assert_eq!(values[0].1, PluginValue::Integer(3));
    }
}
