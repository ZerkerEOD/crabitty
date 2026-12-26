//! Process-level state for several windows and single-instance mode
//! (`docs/specs/daily-driver.md` sections 3.1, 10 and 20; ADR 0126).
//!
//! One process owns every window (single-instance mode) or one window
//! (`instance.mode = "multiple"`, or a launch that bypasses the instance).
//! What is per process rather than per window: the config snapshot and its
//! watcher ([`ConfigService`]), the startup-cache writer (the same
//! service), detected profiles, the theme list, the notification rate
//! limiter, the shell-integration command log ([`CommandLog`], the audit
//! seam of spec section 20) and the IPC listener (the ipc crate). Each
//! shell keeps one [`Instance`] on its UI thread and one `TerminalWindow`
//! per native window.
//!
//! How a shell with several windows uses it:
//!
//! ```text
//! let mut instance = Instance::new();
//! let id = instance.add_window();
//! window.attach_to_instance(id, instance.command_log());     // per window
//! // after the first frame of the first window:
//! if let Some(info) = window.take_startup_info() {
//!     instance.start_config_service(info, window.config().clone(),
//!                                   window.cached_faces(), waker);
//! }
//! // on every wake:
//! for ev in instance.take_reloads() { for w in windows { w.config_reloaded(host, ev.clone()) } }
//! ```
//!
//! A window that is never attached runs its own service exactly as in
//! Phase 2 (one window per process).
//!
//! Single-instance mode (spec 10), on the UI thread of the serving
//! process, after the first frame:
//!
//! ```text
//! let server = listener.serve(APP_VERSION, move || waker.wake())?;   // mark ipc_listening
//! // on every wake:
//! while let Some(incoming) = server.try_next() {
//!     trace::mark_instant("ipc_request_received", incoming.received, &[]);
//!     match &incoming.request {
//!         InstanceRequest::Open(open) => match instance.check_open(open, &config) {
//!             Err(message) => incoming.reply(Response::Failed(message)),
//!             Ok(target) => {
//!                 incoming.reply(Response::Done);       // never waits for a spawn
//!                 match target {
//!                     OpenTarget::Tab(id, req) => { /* window id: t.open_request(host, &req); raise */ }
//!                     OpenTarget::NewWindow(req) => { /* instance.startup_for(&req)?, then
//!                         Startup::spawn_pane(&req.launch_options(), ..) */ }
//!                 }
//!             }
//!         },
//!         InstanceRequest::Activate { activation_token } => { incoming.reply(Response::Done);
//!             /* present instance.most_recent() with the token */ }
//!     }
//! }
//! // on focus-in of a window: instance.note_focus(id)
//! ```

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crabitty_config::edit::{Edit, EditError};
use crabitty_config::model::InstanceOpen;
use crabitty_config::{Config, ReloadEvent, Sources};

use crate::layout::{PaneId, TabId, WindowId};
use crate::pane::lock;
use crate::profile::Detected;
use crate::{CoreError, Host, LaunchOptions, Pane, PaneLaunch, PaneOptions, Waker, cache, trace};

/// What a shell answers when another process asks for the open windows
/// or asks for one of them to become a session.
#[cfg(feature = "desktop")]
pub use crate::window::reach;

pub mod layouts;

/// A window or tab to open (from a key binding, the palette, a tab dragged
/// out, or another launch through IPC).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowRequest {
    /// Profile name (user or `auto:` id); `None` uses `default_profile`.
    pub profile: Option<String>,
    /// `-e` command line, replacing the profile's program.
    pub command: Vec<OsString>,
    /// Working directory.
    pub working_directory: Option<PathBuf>,
    /// Open as a tab of the most recently focused window instead.
    pub as_tab: bool,
    /// Wayland `xdg_activation_v1` token or X11 startup id from the
    /// launching process (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`),
    /// passed to the new window so the compositor lets it take focus.
    pub activation_token: Option<String>,
    /// Open a session window instead of a local one
    /// (`docs/specs/remote-sessions.md` 8.3, 10.1, 10.2). For a new
    /// session `profile`, `command` and `working_directory` describe its
    /// first pane.
    pub session: Option<crate::launch::SessionWindow>,
    /// The first pane is a connection a plugin asked for
    /// ([`LaunchOptions::remote`]); `command` is then not used.
    pub remote: Option<Box<crate::remote_launch::RemoteLaunch>>,
}

impl WindowRequest {
    /// The launch options of the window's first pane, for
    /// [`Startup::spawn_pane`](crate::Startup::spawn_pane): profile,
    /// command and working directory.
    pub fn launch_options(&self) -> LaunchOptions {
        LaunchOptions {
            profile: self.profile.clone(),
            command: self.command.clone(),
            working_directory: self.working_directory.clone(),
            remote: self.remote.clone(),
            ..LaunchOptions::default()
        }
    }
}

/// What [`Instance::open_request`] did with a request from another launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenOutcome {
    /// A tab opened in an existing window (the shell raises that window).
    Tab {
        /// The window.
        window: WindowId,
        /// The new tab.
        tab: TabId,
    },
    /// The shell must create a native window for this request (its first
    /// pane from [`WindowRequest::launch_options`]) and attach it. Boxed:
    /// a request is large beside a tab's two ids.
    NewWindow(Box<WindowRequest>),
}

/// Where [`Instance::check_open`] sends a request from another launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// A tab of this window (the most recently focused one): the shell
    /// opens it with that window's `TerminalWindow::open_request` and
    /// raises the window.
    Tab(WindowId, WindowRequest),
    /// A new native window (its first pane from
    /// [`WindowRequest::launch_options`], its start from
    /// [`Instance::startup_for`]).
    NewWindow(WindowRequest),
}

/// A pane a window wants started for a new tab or split
/// (`TerminalWindow::set_pane_spawner` replaces the default local PTY).
#[derive(Clone, Debug)]
pub struct PaneRequest {
    /// The profile asked for, if any (`new_tab:NAME`, `default_profile`).
    pub profile: Option<String>,
    /// The window's configuration with that profile applied.
    pub config: Config,
    /// `-e` command line; empty runs the profile's shell.
    pub command: Vec<OsString>,
    /// Working directory (spec section 3.6); `None` lets
    /// `shell.working_directory`, else the home directory, apply.
    pub working_directory: Option<PathBuf>,
    /// Initial size.
    pub size: crabitty_pty::WinSize,
    /// Lines shown in the pane before its program writes, one dim line
    /// each (a restored pane says what did not come back). Usually empty.
    pub notes: Vec<String>,
    /// Rows shown before the notes: the kept text of a restored pane
    /// (`kept_text`), already reduced to text and SGR by
    /// [`restore::restored_prefix`](crate::restore::restored_prefix).
    /// Usually empty.
    pub restored_text: Vec<u8>,
    /// A connection a plugin asked for (plugin API 1.6): the program is
    /// ssh, built from these facts ([`LaunchOptions::remote`]), and the
    /// pane keeps them. `command` is then not used.
    pub remote: Option<Box<crate::remote_launch::RemoteLaunch>>,
}

/// Starts a pane for a [`PaneRequest`] (`TerminalWindow::set_pane_spawner`).
pub type PaneSpawner = Box<dyn FnMut(&PaneRequest) -> Result<crate::Pane, crate::CoreError>>;

/// Starts a local pane for `req` the way the core does for new tabs,
/// splits and IPC requests: the command from
/// [`env::pane_command`](crate::env::pane_command) (shell integration
/// injected for a known shell when `shell_integration.enabled`), the
/// engine from the request's configuration, and the pane's
/// [`PaneLaunch`] (profile, integrated, the injection error if any; a
/// failed injection never prevents the program from starting).
pub fn spawn_request(
    req: &PaneRequest,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
) -> Result<Pane, CoreError> {
    spawn_request_in(req, injected, waker, None)
}

/// [`spawn_request`] for a pane of the ordinary window `window` (its
/// name): the pane carries `<P>_WINDOW` ([`crate::env::window_variable`]).
pub fn spawn_request_in(
    req: &PaneRequest,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
    window: Option<&str>,
) -> Result<Pane, CoreError> {
    let var = |k: &str| std::env::var_os(k);
    spawn_request_window(
        req,
        injected,
        waker,
        &crate::env::SpawnEnv {
            windows: cfg!(windows),
            var: &var,
            scripts_dir: None,
        },
        window,
    )
}

/// [`spawn_request`] with the environment and the scripts' directory
/// passed in (tests use a private directory).
pub fn spawn_request_with(
    req: &PaneRequest,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
    env: &crate::env::SpawnEnv<'_>,
) -> Result<Pane, CoreError> {
    spawn_request_window(req, injected, waker, env, None)
}

/// [`spawn_request_with`] for a pane of the ordinary window `window`.
pub fn spawn_request_window(
    req: &PaneRequest,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
    env: &crate::env::SpawnEnv<'_>,
    window: Option<&str>,
) -> Result<Pane, CoreError> {
    let launch = LaunchOptions {
        working_directory: req.working_directory.clone(),
        command: req.command.clone(),
        remote: req.remote.clone(),
        ..LaunchOptions::default()
    };
    let mut pc = crate::env::pane_command_with(&req.config, &launch, injected, env);
    if let Some(name) = window {
        crate::env::add_window_env(&mut pc.command, name);
    }
    let size = crabitty_vt_core::Size::new(req.size.cols, req.size.rows);
    let program = PaneLaunch::program_name(&pc.command.program);
    let options = PaneOptions {
        command: pc.command,
        size: req.size,
        engine: crate::apply::engine_config(&req.config, size),
    };
    let mut prelude = req.restored_text.clone();
    prelude.extend_from_slice(&crate::window_restore::notes_prelude(&req.notes));
    let mut pane = Pane::spawn_local_with_prelude(options, waker, &prelude)?;
    pane.set_launch(PaneLaunch {
        profile: req.profile.clone(),
        integrated: pc.integrated,
        integration_error: pc.error.map(|e| e.to_string()),
        warning: None,
        program,
        jobs_token: pc.jobs_token,
        remote: pc.remote,
    });
    pane.set_started_with(&req.command);
    Ok(pane)
}

/// The windows of this process, most recently focused last, plus the
/// per-process services.
#[derive(Clone, Debug, Default)]
pub struct Instance {
    windows: Vec<WindowId>,
    process: ProcessState,
    commands: Arc<CommandLog>,
}

impl Instance {
    /// No windows.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new window (ids are process-unique, never reused).
    pub fn add_window(&mut self) -> WindowId {
        let id = WindowId::next();
        self.windows.push(id);
        id
    }

    /// Registers `window` and connects it to the process: its id, the
    /// command log and the per-process state (config service, notification
    /// limiter and activations, recent actions, theme list). Call before
    /// the window's first frame.
    #[cfg(feature = "desktop")]
    pub fn attach(&mut self, window: &mut crate::TerminalWindow) -> WindowId {
        let id = self.add_window();
        window.attach_to_instance(id, self.command_log());
        window.share_process_state(self.process.clone());
        window.record_window();
        id
    }

    /// The state the windows of this process share.
    pub fn process_state(&self) -> &ProcessState {
        &self.process
    }

    /// The system appearance (portal `color-scheme`, Windows
    /// `AppsUseLightTheme`), after the first frame and on every change
    /// (daily-driver spec 9.5): reloads the configuration when a `theme =
    /// { dark, light }` choice depends on it, and records it in the startup
    /// cache for the next start.
    pub fn set_prefers_dark(&self, prefers_dark: Option<bool>) {
        self.process.config().set_prefers_dark(prefers_dark);
    }

    /// The window, tab and pane a clicked desktop notification is about
    /// (the shell then calls that window's `notification_clicked`).
    pub fn resolve_notification(
        &self,
        id: crate::notify::NotificationId,
    ) -> Option<(WindowId, TabId, PaneId)> {
        self.process.resolve_notification(id)
    }

    /// A window got focus.
    pub fn focused(&mut self, id: WindowId) {
        if let Some(i) = self.windows.iter().position(|w| *w == id) {
            let w = self.windows.remove(i);
            self.windows.push(w);
        }
        self.process.window_registry().note_focus(id);
    }

    /// A window got keyboard focus: it becomes the most recent (the target
    /// of `--tab` and of tab requests through IPC). Same as
    /// [`focused`](Self::focused).
    pub fn note_focus(&mut self, window: WindowId) {
        self.focused(window);
    }

    /// Checks a request from another launch (spec 10.3), already validated
    /// by the ipc crate, and decides where it goes, spawning and opening
    /// nothing: the profile (user or offered detected one; unknown → `Err`
    /// with the message for `Response::Failed`) and the working directory
    /// again (absolute, no control characters, an existing directory;
    /// never interpreted further); `as_tab: None` resolves against
    /// `instance.open` of `config` (the configuration in force). A tab
    /// goes to the most recently focused window; with no window registered
    /// a tab request becomes a window request. The command stays an
    /// argument vector; nothing reaches a shell interpreter.
    ///
    /// Shells reply to the launching process right after this (the reply
    /// never waits for a pane spawn), then open the target: a tab through
    /// that window's
    /// [`TerminalWindow::open_request`](crate::TerminalWindow::open_request)
    /// (a new window when that window cannot take part), a window from
    /// [`startup_for`](Self::startup_for).
    pub fn check_open(
        &self,
        request: &crabitty_ipc::OpenWindow,
        config: &Config,
    ) -> Result<OpenTarget, String> {
        if let Some(p) = &request.profile {
            let detected = self.process.detected();
            if !crate::profile::exists(config, p, &detected) {
                let shown: String = p.chars().filter(|c| !c.is_control()).take(64).collect();
                return Err(format!("no profile named \"{shown}\""));
            }
        }
        if let Some(d) = &request.working_directory
            && !working_directory_is_acceptable(d)
        {
            return Err("the working directory is not an existing absolute directory".into());
        }
        // A persistent profile opens a session window, never a tab of a
        // local one (remote-sessions 5.1, 10.2). A window that would be a
        // session only because new windows are kept running is still a
        // tab when a tab is asked for.
        let session = window_birth(
            config,
            &Birth::Ipc {
                profile: request.profile.as_deref(),
                command: !request.command.is_empty(),
            },
        );
        let as_tab = session.as_ref().is_none_or(|s| s.auto)
            && request
                .as_tab
                .unwrap_or(config.instance.open == InstanceOpen::Tab);
        let session = session.filter(|_| !as_tab || self.most_recent().is_none());
        let req = WindowRequest {
            profile: request.profile.clone(),
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            as_tab,
            activation_token: request.activation_token.clone(),
            session,
            remote: None,
        };
        Ok(match self.most_recent() {
            Some(target) if as_tab => OpenTarget::Tab(target, req),
            _ => OpenTarget::NewWindow(WindowRequest {
                as_tab: false,
                ..req
            }),
        })
    }

    /// [`check_open`](Self::check_open), then opens the tab in the target
    /// window when it is among `windows` (`host` is that window's host),
    /// or returns the [`WindowRequest`] the shell realises as a new native
    /// window (also when the target window is not in `windows`).
    #[cfg(feature = "desktop")]
    pub fn open_request(
        &mut self,
        host: &mut dyn Host,
        windows: &mut [&mut crate::TerminalWindow],
        request: &crabitty_ipc::OpenWindow,
        config: &Config,
    ) -> Result<OpenOutcome, String> {
        let req = match self.check_open(request, config)? {
            OpenTarget::Tab(target, req) => {
                if let Some(w) = windows.iter_mut().find(|w| w.id() == target) {
                    let tab = w.open_request(host, &req).map_err(|e| e.to_string())?;
                    return Ok(OpenOutcome::Tab {
                        window: target,
                        tab,
                    });
                }
                WindowRequest {
                    as_tab: false,
                    ..req
                }
            }
            OpenTarget::NewWindow(req) => req,
        };
        Ok(OpenOutcome::NewWindow(Box::new(req)))
    }

    /// The [`Startup`](crate::Startup) of a new window of this process for
    /// `request`: the configuration in force (reloads and the runtime
    /// theme included) with the request's profile applied, the process's
    /// sources and the cached primary face (no font lookup while it is
    /// valid). Nothing is read from disk except the detection cache for an
    /// `auto:` profile when detection has not run yet. `Err` before any
    /// window recorded its configuration, or for an unknown profile.
    pub fn startup_for(&self, request: &WindowRequest) -> Result<crate::Startup, String> {
        let svc = self.process.config();
        let current = svc
            .current()
            .ok_or_else(|| "no configuration is known yet".to_string())?;
        let sources = svc.sources().unwrap_or_default();
        let cache_path = svc.cache_path().or_else(cache::default_path);
        let config = match &request.profile {
            Some(p) => {
                let mut detected = self.process.detected();
                if detected.is_empty() && crate::profile::needs_detected(&current, p) {
                    let from_cache = cache_path
                        .as_ref()
                        .map(|c| c.with_file_name(crate::profile::CACHE_FILE_NAME))
                        .and_then(|c| {
                            crate::profile::load_cache(&c, crate::profile::inputs_fingerprint())
                        })
                        .unwrap_or_default();
                    detected = Arc::new(from_cache);
                }
                crate::profile::pane_config(&current, Some(p), &detected, Some(&sources))
                    .map_err(|e| e.to_string())?
                    .1
            }
            None => current,
        };
        Ok(crate::Startup {
            config,
            fingerprint: sources.fingerprint(),
            sources,
            from_cache: true,
            load_ok: true,
            diagnostics: Vec::new(),
            primary_face: svc.primary_face(),
            cache_path,
        })
    }

    /// Profiles detected so far (from the detection cache, then from
    /// detection after the first frame; spec 8.3).
    pub fn detected_profiles(&self) -> Arc<Vec<Detected>> {
        self.process.detected()
    }

    /// The profiles menus show, in menu order (user profiles, then the
    /// offered detected ones): what the new-tab drop-down and the palette's
    /// profiles mode list.
    pub fn profile_entries(&self, config: &Config) -> Vec<crate::profile::ProfileEntry> {
        crate::profile::entries(config, &self.process.detected())
    }

    // ------------------------------------------------------------ settings

    /// The settings screen's model (spec 12) for the configuration in
    /// force, with each value's source read from the files now. Call when
    /// the settings window opens (it reads the config files), never before
    /// the first frame.
    pub fn settings_model(&self) -> crate::settings::SettingsModel {
        self.settings_model_with(&crate::settings::effect::Facts::unknown(
            crabitty_config::System::current(),
        ))
    }

    /// [`settings_model`](Self::settings_model) for the system and with
    /// the notes of `facts` (what the shell and the window it opened from
    /// know: blur, the Windows build, the focused pane, the session daemon,
    /// the notification rules; `crate::settings::effect`).
    pub fn settings_model_with(
        &self,
        facts: &crate::settings::effect::Facts,
    ) -> crate::settings::SettingsModel {
        let svc = self.process.config();
        let config = svc.current().unwrap_or_default();
        let layers = svc
            .base_sources()
            .map(|s| crate::settings::LayerValues::read(&s))
            .unwrap_or_default()
            .with_session_theme(svc.theme().as_deref());
        // One page per enabled plugin with settings (plugins spec 9.5).
        let pages = self
            .process
            .with_plugin_bridge(|b| b.contributions().settings.clone())
            .unwrap_or_default();
        crate::settings::SettingsModel::build_with_plugins_for(
            &config,
            &layers,
            &pages,
            facts.system,
        )
        .with_facts(&config, facts)
    }

    /// The user config file the settings screen writes (`None` before the
    /// sources are known, or when the platform has no config directory).
    pub fn user_config_path(&self) -> Option<PathBuf> {
        self.process.config().sources().and_then(|s| s.user)
    }

    /// Writes `edits` to the user config file (spec 12.4): reads it with
    /// its stamp, writes through [`apply_edits_to`] (lossless, atomic,
    /// validated; the file goes on holding every setting and default key), and on `EditError::Changed` (another writer saved
    /// between the read and the write) reads and applies once more. The
    /// running config watcher then delivers the reload to every window like
    /// any other save; nothing is applied here. An edit of `theme` (the
    /// settings screen's theme picker) also drops the session's theme
    /// choice (`set_theme` from the palette), so the saved theme shows.
    pub fn apply_setting(&mut self, edits: &[Edit]) -> Result<(), EditError> {
        let path = self.user_config_path().ok_or_else(|| {
            EditError::Io(std::io::Error::other(
                "no user config file location is known",
            ))
        })?;
        apply_edits_to(&path, edits)?;
        crate::settings::apply_after_save(edits);
        if edits.iter().any(|e| e.path == ["theme"]) {
            self.process.config().set_theme(None);
        }
        Ok(())
    }

    /// A window closed; returns whether it was the last (the process ends).
    pub fn remove_window(&mut self, id: WindowId) -> bool {
        self.windows.retain(|w| *w != id);
        self.windows.is_empty()
    }

    /// The window a tab request goes to.
    pub fn most_recent(&self) -> Option<WindowId> {
        self.windows.last().copied()
    }

    /// Every window, least recently focused first.
    pub fn windows(&self) -> &[WindowId] {
        &self.windows
    }

    /// Starts the process's config watcher and cache verifier, once (later
    /// calls do nothing). Call after the first frame of the first window
    /// (renderer spec section 12).
    pub fn start_config_service(
        &mut self,
        info: StartupInfo,
        config: Config,
        faces: [Option<cache::CachedFace>; 4],
        waker: Arc<dyn Waker>,
    ) -> Result<(), String> {
        self.process.config().start(info, config, faces, waker)
    }

    /// Reload events since the last call, in order. The shell hands each
    /// one to every window's `config_reloaded`.
    pub fn take_reloads(&self) -> Vec<ReloadEvent> {
        self.process.config().take()
    }

    /// The command log shared by every window of the process.
    pub fn command_log(&self) -> Arc<CommandLog> {
        self.commands.clone()
    }

    /// Runs `f` with the process's notification rate limiter (spec section
    /// 11.3).
    pub fn with_limiter<R>(&self, f: impl FnOnce(&mut crate::notify::RateLimiter) -> R) -> R {
        self.process.with(|u| f(&mut u.limiter))
    }

    /// Stops the watcher and the plugin host (process exit).
    pub fn shutdown(&mut self) {
        self.process.config().stop();
        self.process.clear_plugin_bridge();
        self.process.window_registry().shutdown();
        self.process.kept_text().shutdown();
    }
}

/// [`Instance::apply_setting`] for an explicit file. The program's own
/// saves keep the file holding every setting and default key: a missing
/// file starts as the reference config file of this system, and the saved
/// file is filled in from it (`edit::write_user_file_filled`; no line of
/// the person's is changed but the edited ones).
pub fn apply_edits_to(path: &Path, edits: &[Edit]) -> Result<(), EditError> {
    use crabitty_config::edit;
    let reference = crate::settings::reference::reference_text(crate::keybind::System::current());
    let mut retried = false;
    loop {
        let file = edit::read_config_file(path)?;
        match edit::write_user_file_filled(path, file.stamp, edits, &reference) {
            Ok(_) => return Ok(()),
            Err(EditError::Changed) if !retried => retried = true,
            Err(e) => return Err(e),
        }
    }
}

/// A working directory from another launch, checked again on the UI
/// thread: absolute, no control characters, an existing directory now.
pub(crate) fn working_directory_is_acceptable(d: &Path) -> bool {
    d.is_absolute()
        && !d.to_string_lossy().chars().any(char::is_control)
        && std::fs::metadata(d).is_ok_and(|m| m.is_dir())
}

// --------------------------------------------------------- process state

/// What every window of a process shares (spec section 3.1): the config
/// service, the notification rate limiter and the map of shown
/// notifications, the most-recently-run actions of the palette and the
/// theme list. Cheap to clone (one `Arc`). A window that is not attached
/// to an [`Instance`] has its own.
#[derive(Clone, Default)]
pub struct ProcessState {
    inner: Arc<ProcessInner>,
}

#[derive(Default)]
struct ProcessInner {
    config: ConfigService,
    ui: Mutex<ProcessUi>,
    /// The plugin host, once the shell started it after the first frame
    /// (`docs/specs/plugins.md` 9.1). Used on the UI thread only.
    plugins: Mutex<Option<Box<dyn crate::plugins::PluginBridge>>>,
    /// What the windows share about plugins besides the host: the pane
    /// registry plugin threads read, request routing, start-up state
    /// (`crate::plugin_runtime`).
    pub(crate) plugin_rt: crate::plugin_runtime::PluginRuntime,
    /// What the windows know of each other (`crate::window::reach`).
    #[cfg(feature = "desktop")]
    windows: Mutex<crate::window::reach::Board>,
    /// The record of this process's windows for the next start; off until
    /// the shell turns it on.
    registry: crate::window_registry::Recorder,
    /// The kept text of this process's plain windows; off until the shell
    /// turns it on.
    kept_text: crate::kept_text::KeptText,
    /// The shell found windows of an earlier run that can come back.
    restore_available: std::sync::atomic::AtomicBool,
}

/// The mutable part of [`ProcessState`], used on the UI thread.
#[derive(Debug, Default)]
pub(crate) struct ProcessUi {
    pub(crate) limiter: crate::notify::RateLimiter,
    pub(crate) activations: crate::notify::Activations,
    pub(crate) recent: crate::action::RecentActions,
    /// The theme list (`Sources::list_themes`), once listed.
    pub(crate) themes: Option<Arc<Vec<ThemeInfo>>>,
    /// Bumped whenever `themes` changes.
    pub(crate) themes_generation: u64,
    /// A listing is running.
    pub(crate) listing: bool,
    /// Detected profiles (cache, then detection), once known.
    pub(crate) detected: Option<Arc<Vec<Detected>>>,
    /// Bumped whenever `detected` changes.
    pub(crate) detected_generation: u64,
    /// Detection started (or was replaced by `set_detected`): once per
    /// process.
    pub(crate) detecting: bool,
    /// A shell-integration failure was shown (once per process).
    pub(crate) integration_reported: bool,
    /// The first-park hint was shown (once per process).
    pub(crate) park_hinted: bool,
    /// The reattach banner's check ran (once per process; remote-sessions
    /// spec 10.2).
    pub(crate) reattach_checked: bool,
    /// Profiles contributed by enabled plugins (plugins spec 9.4).
    pub(crate) plugin_profiles: Arc<Vec<Detected>>,
}

/// The colours of a [`ThemeInfo`] for swatches, and the colour type they
/// are made of, for shells that draw a theme list.
pub use crabitty_theme::{Preview as ThemePreview, Rgb as ThemeRgb};

/// One theme of the list, for the palette, the menus and a theme
/// chooser. It carries what a list row shows, so a shell parses nothing;
/// every colour of one theme comes from [`ProcessState::theme_colors`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    /// The name for `theme = "..."` and `set_theme:NAME`.
    pub name: String,
    /// The title.
    pub title: String,
    /// The family the theme belongs to ("Catppuccin"), for themes of
    /// other projects. Themes of one family follow each other in the
    /// list. Our own themes and most user themes have none.
    pub family: Option<String>,
    /// A light theme.
    pub light: bool,
    /// A user theme (from the theme directory); otherwise bundled.
    pub user: bool,
    /// Who made the theme, when its file says.
    pub author: Option<String>,
    /// The theme's licence (an SPDX identifier), when its file says.
    pub license: Option<String>,
    /// Background, foreground, cursor, accent, selection and the sixteen
    /// ANSI colours, for swatches.
    pub preview: ThemePreview,
}

impl std::fmt::Debug for ProcessState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessState")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl ProcessState {
    /// A fresh state (a window on its own).
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh state whose window registry writes only when a test tells
    /// it to.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_manual_registry() -> Self {
        Self {
            inner: Arc::new(ProcessInner {
                registry: crate::window_registry::Recorder::manual(),
                ..ProcessInner::default()
            }),
        }
    }

    /// The process's config service.
    pub fn config(&self) -> &ConfigService {
        &self.inner.config
    }

    /// The recorder of this process's windows
    /// ([`crate::window_registry`]). Off until the shell turns it on with
    /// [`Recorder::set_recording`](crate::window_registry::Recorder::set_recording).
    pub fn window_registry(&self) -> &crate::window_registry::Recorder {
        &self.inner.registry
    }

    /// The kept text of this process's plain windows
    /// ([`crate::kept_text`]). Off until the shell turns it on with
    /// [`KeptText::set_on`](crate::kept_text::KeptText::set_on).
    pub fn kept_text(&self) -> &crate::kept_text::KeptText {
        &self.inner.kept_text
    }

    /// Windows of an earlier run can be brought back: the palette lists
    /// `restore_windows` and the action is allowed. Set by the shell from
    /// what it found in the state folder; `false` until then.
    #[must_use]
    pub fn restore_available(&self) -> bool {
        self.inner
            .restore_available
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Says whether windows of an earlier run can be brought back
    /// ([`restore_available`](Self::restore_available)).
    pub fn set_restore_available(&self, yes: bool) {
        self.inner
            .restore_available
            .store(yes, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut ProcessUi) -> R) -> R {
        f(&mut lock(&self.inner.ui))
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn with_windows<R>(
        &self,
        f: impl FnOnce(&mut crate::window::reach::Board) -> R,
    ) -> R {
        f(&mut lock(&self.inner.windows))
    }

    /// Installs the plugin host (the shell, after the first frame). The
    /// previous one, if any, is shut down. Every window re-reads the
    /// contributions on its next wake.
    pub fn set_plugin_bridge(&self, bridge: Box<dyn crate::plugins::PluginBridge>) {
        let old = lock(&self.inner.plugins).replace(bridge);
        self.inner.plugin_rt.bridge_changed();
        if let Some(mut old) = old {
            old.shutdown();
        }
    }

    /// Removes and shuts down the plugin host (`plugins.enabled = false`,
    /// process exit). Its contributions vanish from every window on the
    /// next wake.
    pub fn clear_plugin_bridge(&self) {
        let old = lock(&self.inner.plugins).take();
        self.inner.plugin_rt.bridge_changed();
        if let Some(mut old) = old {
            old.shutdown();
        }
    }

    /// Whether a plugin host is installed.
    pub fn has_plugin_bridge(&self) -> bool {
        lock(&self.inner.plugins).is_some()
    }

    /// The panes as plugin threads see them (the process's
    /// [`PaneAccess`](crate::plugins::PaneAccess)).
    pub fn plugin_panes(&self) -> Arc<crate::pane_access::PaneRegistry> {
        self.inner.plugin_rt.panes()
    }

    pub(crate) fn plugin_rt(&self) -> &crate::plugin_runtime::PluginRuntime {
        &self.inner.plugin_rt
    }

    /// Runs `f` with the plugin host, if one is installed. The UI thread
    /// only; every bridge method returns at once.
    pub fn with_plugin_bridge<R>(
        &self,
        f: impl FnOnce(&mut dyn crate::plugins::PluginBridge) -> R,
    ) -> Option<R> {
        lock(&self.inner.plugins).as_mut().map(|b| f(b.as_mut()))
    }

    /// The window, tab and pane of a shown notification.
    pub fn resolve_notification(
        &self,
        id: crate::notify::NotificationId,
    ) -> Option<(WindowId, TabId, PaneId)> {
        self.with(|u| u.activations.resolve(id))
    }

    /// Most recently run actions, most recent first.
    pub fn recent_actions(&self) -> Vec<crabitty_config::ActionRef> {
        self.with(|u| u.recent.as_slice().to_vec())
    }

    /// The listed themes, once listed.
    pub fn themes(&self) -> Option<Arc<Vec<ThemeInfo>>> {
        self.with(|u| u.themes.clone())
    }

    pub(crate) fn themes_generation(&self) -> u64 {
        self.with(|u| u.themes_generation)
    }

    /// Every colour the theme `name` (a [`ThemeInfo::name`]) gives under
    /// the configuration in force, as the palette's theme preview shows
    /// it: colours the user's files set explicitly still win. For a
    /// chooser's sample pane. A name that is no theme gives the default
    /// theme's colours, as loading the configuration does.
    ///
    /// This reads the configuration files and parses the one theme, so
    /// call it when the selection changes, never while drawing a frame.
    /// The window's own colours do not change.
    pub fn theme_colors(
        &self,
        name: &str,
    ) -> Result<crabitty_config::model::Colors, crabitty_config::Rejected> {
        let sources = self.config().sources();
        crabitty_config::theme_colors(
            sources.as_ref(),
            &crabitty_config::model::ThemeSetting::Name(name.to_owned()),
        )
    }

    /// Detected profiles known so far (empty before the cache was read),
    /// followed by the profiles enabled plugins contribute
    /// (`<plugin-id>/<name>`, plugins spec 9.4), which resolve the same
    /// way.
    pub fn detected(&self) -> Arc<Vec<Detected>> {
        self.with(|u| {
            let d = u.detected.clone().unwrap_or_default();
            if u.plugin_profiles.is_empty() {
                d
            } else {
                Arc::new(d.iter().chain(u.plugin_profiles.iter()).cloned().collect())
            }
        })
    }

    /// Replaces the plugins' profiles (from the contributions); windows
    /// refresh their profile lists on the next wake.
    pub(crate) fn set_plugin_profiles(&self, profiles: Vec<Detected>) {
        self.with(|u| {
            if *u.plugin_profiles != profiles {
                u.plugin_profiles = Arc::new(profiles);
                u.detected_generation += 1;
            }
        });
    }

    pub(crate) fn detected_generation(&self) -> u64 {
        self.with(|u| u.detected_generation)
    }

    /// Replaces the detected profiles and stops detection from running in
    /// this process (tests, hermetic runs, a shell with its own source).
    pub fn set_detected(&self, detected: Vec<Detected>) {
        self.with(|u| {
            u.detecting = true;
            u.detected = Some(Arc::new(detected));
            u.detected_generation += 1;
        });
    }

    /// Profile detection, once per process (spec 8.3), after the first
    /// frame: the cache at `cache` is read at once on this thread (no
    /// process is spawned) so menus and the palette have the profiles
    /// immediately; then [`profile::detect`](crate::profile::detect) runs
    /// on a thread, the cache is rewritten when the result differs, the
    /// list is stored, `profiles_detected` is marked and `waker` woken.
    pub(crate) fn start_detection(&self, cache: Option<PathBuf>, waker: Arc<dyn Waker>) {
        if self.with(|u| std::mem::replace(&mut u.detecting, true)) {
            return;
        }
        let fingerprint = crate::profile::inputs_fingerprint();
        let cached = cache
            .as_deref()
            .and_then(|p| crate::profile::load_cache(p, fingerprint));
        if let Some(list) = cached.clone() {
            self.with(|u| {
                if u.detected.is_none() {
                    u.detected = Some(Arc::new(list));
                    u.detected_generation += 1;
                }
            });
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("profile-detect".into())
            .spawn(move || {
                let list = crate::profile::detect();
                if cached.as_ref() != Some(&list)
                    && let Some(p) = &cache
                {
                    let _ = crate::profile::store_cache(p, fingerprint, &list);
                }
                me.with(|u| {
                    if u.detected.as_deref() != Some(&list) {
                        u.detected = Some(Arc::new(list));
                        u.detected_generation += 1;
                    }
                });
                trace::mark_once("profiles_detected");
                waker.wake();
            });
        if spawned.is_err() {
            self.with(|u| u.detecting = false);
        }
    }

    /// Whether a shell-integration failure still needs showing (true once
    /// per process).
    pub(crate) fn report_integration_once(&self) -> bool {
        !self.with(|u| std::mem::replace(&mut u.integration_reported, true))
    }

    /// Whether the reattach banner's check still has to run (true once per
    /// process; remote-sessions spec 10.2).
    pub(crate) fn reattach_check_once(&self) -> bool {
        !self.with(|u| std::mem::replace(&mut u.reattach_checked, true))
    }

    /// Lists the themes of `sources` on a thread (spec 9: bundled and
    /// user themes), marks `themes_listed`, stores the list and wakes
    /// `waker`. Does nothing while a listing runs. This is the only place
    /// that parses every bundled theme, and it runs after the first frame.
    pub(crate) fn list_themes(&self, sources: Sources, waker: Arc<dyn Waker>) {
        if self.with(|u| std::mem::replace(&mut u.listing, true)) {
            return;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("theme-list".into())
            .spawn(move || {
                let list: Vec<ThemeInfo> = sources
                    .list_themes()
                    .into_iter()
                    .map(|l| ThemeInfo {
                        light: l.variant == crabitty_theme::Variant::Light,
                        user: l.origin == crabitty_theme::Origin::User,
                        name: l.name,
                        title: l.title,
                        family: l.family,
                        author: l.author,
                        license: l.license,
                        preview: l.preview,
                    })
                    .collect();
                trace::mark_once("themes_listed");
                me.with(|u| {
                    u.listing = false;
                    if u.themes.as_deref() != Some(&list) {
                        u.themes = Some(Arc::new(list));
                        u.themes_generation += 1;
                    }
                });
                waker.wake();
            });
        if spawned.is_err() {
            self.with(|u| u.listing = false);
        }
    }
}

// --------------------------------------------------------- config service

/// How the process's config was loaded, for the watcher and the cache
/// verifier.
#[derive(Clone, Debug)]
pub struct StartupInfo {
    /// The files and overrides the config came from.
    pub sources: Sources,
    /// The start used the startup cache.
    pub from_cache: bool,
    /// The TOML files loaded without errors.
    pub load_ok: bool,
    /// Where the startup cache lives.
    pub cache_path: Option<PathBuf>,
}

impl StartupInfo {
    /// From a [`Startup`](crate::Startup).
    pub fn of(startup: &crate::Startup) -> Self {
        Self {
            sources: startup.sources.clone(),
            from_cache: startup.from_cache,
            load_ok: startup.load_ok,
            cache_path: startup.cache_path.clone(),
        }
    }
}

/// The config watcher and the startup-cache verifier (renderer spec
/// sections 11.4 and 11.5), moved out of the window so one process runs
/// one of each however many windows it has (spec section 3.1). Events
/// queue here until [`take`](Self::take).
#[derive(Clone, Default)]
pub struct ConfigService {
    inner: Arc<Mutex<ServiceInner>>,
}

#[derive(Default)]
struct ServiceInner {
    started: bool,
    watcher: Option<crabitty_config::Watcher>,
    channel: Option<(Sender<ReloadEvent>, Receiver<ReloadEvent>)>,
    /// The sources in force, with the runtime theme override in
    /// `overrides`.
    sources: Option<Sources>,
    /// The command-line overrides the process started with.
    base_overrides: Vec<String>,
    /// The configuration in force (the windows' start, then every reload
    /// taken), for the settings screen.
    current: Option<Config>,
    /// `set_theme`'s choice, kept above the files until the process ends.
    theme: Option<String>,
    cache_path: Option<PathBuf>,
    faces: [Option<cache::CachedFace>; 4],
}

impl ServiceInner {
    fn overrides(&self) -> Vec<String> {
        let mut o = self.base_overrides.clone();
        if let Some(t) = &self.theme {
            // Valid theme names are lower-case words joined by `-`, so the
            // value needs no escaping.
            o.push(format!("theme=\"{t}\""));
        }
        o
    }
}

impl std::fmt::Debug for ConfigService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let i = lock(&self.inner);
        f.debug_struct("ConfigService")
            .field("started", &i.started)
            .field("watching", &i.watcher.is_some())
            .finish()
    }
}

impl ConfigService {
    /// Not started.
    pub fn new() -> Self {
        Self::default()
    }

    fn sender(&self) -> Sender<ReloadEvent> {
        let mut i = lock(&self.inner);
        i.channel.get_or_insert_with(mpsc::channel).0.clone()
    }

    /// Records where the configuration comes from before the service
    /// starts (theme previews and `set_theme` before the first frame).
    /// Later calls do nothing.
    pub fn know_sources(&self, sources: &Sources) {
        let mut i = lock(&self.inner);
        if i.sources.is_none() {
            i.base_overrides = sources.overrides.clone();
            let mut s = sources.clone();
            s.overrides = i.overrides();
            i.sources = Some(s);
        }
    }

    /// The sources in force (with the runtime theme choice), once known.
    pub fn sources(&self) -> Option<Sources> {
        lock(&self.inner).sources.clone()
    }

    /// The sources without the runtime theme choice (what the files and
    /// the command line say).
    pub fn base_sources(&self) -> Option<Sources> {
        let i = lock(&self.inner);
        let mut s = i.sources.clone()?;
        s.overrides = i.base_overrides.clone();
        Some(s)
    }

    /// Records the configuration in force (a window's start). Later calls
    /// do nothing; reloads update it through [`take`](Self::take).
    pub fn know_config(&self, config: &Config) {
        let mut i = lock(&self.inner);
        if i.current.is_none() {
            i.current = Some(config.clone());
        }
    }

    /// The configuration in force, once known.
    pub fn current(&self) -> Option<Config> {
        lock(&self.inner).current.clone()
    }

    /// The cached regular face recorded when the service started (`None`
    /// before).
    pub fn primary_face(&self) -> Option<crabitty_text::FaceRecord> {
        lock(&self.inner).faces[0]
            .as_ref()
            .map(cache::CachedFace::to_record)
    }

    /// The startup cache file, once the service started.
    pub fn cache_path(&self) -> Option<PathBuf> {
        lock(&self.inner).cache_path.clone()
    }

    /// The runtime theme choice (`set_theme`), if any.
    pub fn theme(&self) -> Option<String> {
        lock(&self.inner).theme.clone()
    }

    /// `set_theme:NAME` for the whole process: the theme is put above the
    /// files (as a command-line override, so explicit `[colors]` keys in
    /// the files still win, spec 9.2) and survives later reloads until the
    /// process ends; `None` returns to the files' choice. Returns `true`
    /// when the running watcher reloads (the result arrives as a reload
    /// event); `false` when there is no watcher and the caller applies the
    /// change itself.
    pub fn set_theme(&self, name: Option<String>) -> bool {
        let mut i = lock(&self.inner);
        i.theme = name;
        let overrides = i.overrides();
        if let Some(s) = i.sources.as_mut() {
            s.overrides = overrides.clone();
        }
        match &i.watcher {
            Some(w) => {
                w.set_overrides(overrides);
                true
            }
            None => false,
        }
    }

    /// Whether the watcher runs: a change to a config file then arrives
    /// as a reload event by itself.
    pub fn watching(&self) -> bool {
        lock(&self.inner).watcher.is_some()
    }

    /// The system appearance changed or became known (spec 9.5): the
    /// watcher reloads when it differs, and the startup cache records it
    /// (with the configuration it resolves to) for the next start. Before
    /// the service starts, the value is kept for the start.
    pub fn set_prefers_dark(&self, prefers_dark: Option<bool>) {
        let mut i = lock(&self.inner);
        let Some(s) = i.sources.as_mut() else {
            return;
        };
        if s.prefers_dark == prefers_dark {
            return;
        }
        s.prefers_dark = prefers_dark;
        let mut sources = s.clone();
        if let Some(w) = &i.watcher {
            w.set_prefers_dark(prefers_dark);
        }
        if !i.started {
            return;
        }
        // Record the new value for the next start, without the runtime
        // theme choice (the files' configuration).
        let Some(path) = i.cache_path.clone() else {
            return;
        };
        sources.overrides = i.base_overrides.clone();
        let faces = i.faces.clone();
        let _ = std::thread::Builder::new()
            .name("cache-store".into())
            .spawn(move || {
                if let Ok(loaded) = crabitty_config::load(&sources) {
                    let mut c =
                        cache::StartupCache::new(sources.fingerprint(), loaded.config, faces);
                    c.prefers_dark = sources.prefers_dark;
                    let _ = cache::store(&path, &c);
                }
            });
    }

    /// Spawns the watcher (marks `config_watch_started`) and the cache
    /// verifier, once. A watcher that cannot start is reported as the
    /// error text (the window shows it as a warning banner); the verifier
    /// still runs.
    pub fn start(
        &self,
        info: StartupInfo,
        current: Config,
        faces: [Option<cache::CachedFace>; 4],
        waker: Arc<dyn Waker>,
    ) -> Result<(), String> {
        self.know_sources(&info.sources);
        let mut info = info;
        {
            let mut i = lock(&self.inner);
            if std::mem::replace(&mut i.started, true) {
                return Ok(());
            }
            i.cache_path = info.cache_path.clone();
            i.faces = faces.clone();
            // The appearance may have been reported before the start.
            if let Some(s) = &i.sources {
                info.sources.prefers_dark = s.prefers_dark;
            }
        }
        let watched = self.sources().unwrap_or_else(|| info.sources.clone());
        let tx = self.sender();
        let w = waker.clone();
        let watch_tx = tx.clone();
        let result = match crabitty_config::Watcher::spawn(
            watched,
            current.clone(),
            Box::new(move |ev| {
                let _ = watch_tx.send(ev);
                w.wake();
            }),
        ) {
            Ok(watcher) => {
                lock(&self.inner).watcher = Some(watcher);
                trace::mark("config_watch_started");
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        };
        let _ = std::thread::Builder::new()
            .name("cache-verify".into())
            .spawn({
                let inner = self.inner.clone();
                move || verify_and_store(info, current, faces, &tx, waker.as_ref(), &inner)
            });
        result
    }

    /// Queued events, in order.
    pub fn take(&self) -> Vec<ReloadEvent> {
        let mut i = lock(&self.inner);
        let Some((_, rx)) = &i.channel else {
            return Vec::new();
        };
        let events: Vec<ReloadEvent> = rx.try_iter().collect();
        if let Some(ReloadEvent::Applied { config, .. }) = events
            .iter()
            .rev()
            .find(|e| matches!(e, ReloadEvent::Applied { .. }))
        {
            i.current = Some((**config).clone());
        }
        events
    }

    /// Stops the watcher; queued events stay.
    pub fn stop(&self) {
        let w = lock(&self.inner).watcher.take();
        drop(w);
    }
}

/// The cache verifier (renderer spec section 11.5): re-reads the TOML
/// sources, hands any difference to the UI thread like a hot reload, and
/// writes the cache for the next start.
///
/// It runs beside the windows, so what is in force may have changed since
/// the start (`set_theme`, the system's appearance): what it hands over is
/// read with the sources in force now, under the service's lock, so that a
/// choice made meanwhile is either in it or applied after it, never undone
/// by it. The cache keeps what the files alone say.
fn verify_and_store(
    info: StartupInfo,
    current: Config,
    faces: [Option<cache::CachedFace>; 4],
    tx: &Sender<ReloadEvent>,
    waker: &dyn Waker,
    inner: &Mutex<ServiceInner>,
) {
    let fingerprint = info.sources.fingerprint();
    match crabitty_config::load(&info.sources) {
        Ok(loaded) => {
            let same = loaded.config == current;
            if !same {
                let sent = {
                    let service = lock(inner);
                    let in_force = service.sources.clone().filter(|s| {
                        s.overrides != info.sources.overrides
                            || s.prefers_dark != info.sources.prefers_dark
                    });
                    let config = match in_force {
                        // Not readable with what is in force: the watcher
                        // says so itself.
                        Some(s) => crabitty_config::load(&s).ok().map(|l| l.config),
                        None => Some(loaded.config.clone()),
                    };
                    config.is_some_and(|config| {
                        let changes = crabitty_config::diff(&current, &config);
                        tx.send(ReloadEvent::Applied {
                            config: Box::new(config),
                            changes,
                            warnings: Vec::new(),
                        })
                        .is_ok()
                    })
                };
                if sent {
                    waker.wake();
                }
            }
            if !(same && info.from_cache)
                && let Some(path) = &info.cache_path
            {
                let mut c = cache::StartupCache::new(fingerprint, loaded.config, faces);
                c.prefers_dark = info.sources.prefers_dark;
                let _ = cache::store(path, &c);
            }
        }
        Err(rejected) => {
            // Shown here only when the start used the cache; a start from
            // the TOML files showed it already.
            if info.load_ok && info.from_cache {
                let _ = tx.send(ReloadEvent::Rejected {
                    diagnostics: rejected.diagnostics,
                });
                waker.wake();
            }
        }
    }
}

// ------------------------------------------------------------ commands

/// One command a shell reported through OSC 133 (spec sections 7.1 and
/// 20: the audit seam). Everything here came from the program side and is
/// untrusted: the exit code and the directory are only ever displayed or
/// logged, never acted on. Times are the terminal's own clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRecord {
    /// Where it ran.
    pub window: WindowId,
    /// Its tab when it finished.
    pub tab: TabId,
    /// Its pane.
    pub pane: PaneId,
    /// `OSC 133 ; B` (command line start), if seen.
    pub input_started: Option<Instant>,
    /// `OSC 133 ; C` (output start), if seen; a `D` without `C` (an empty
    /// command line) has none.
    pub output_started: Option<Instant>,
    /// `OSC 133 ; D`.
    pub finished: Instant,
    /// `finished - output_started`.
    pub duration: Option<Duration>,
    /// Wall-clock time of `D`, for logs.
    pub finished_at: SystemTime,
    /// `D ; n`.
    pub exit_code: Option<i32>,
    /// The pane's OSC 7 directory when the command started (or finished,
    /// when no start was seen), as reported.
    pub cwd: Option<String>,
    /// The command line as the grid shows it between `OSC 133 ; B` and
    /// `; C` (what the user typed, echoed by the shell; wrapped rows
    /// joined, at most [`MAX_COMMAND_LINE`] bytes; plugins spec 6.5). Read
    /// when `C` arrives; `None` without both marks. It may hold secrets:
    /// only plugins granted `terminal.commands` ever see it.
    pub command: Option<String>,
    /// Who and where, as known when it started (all empty for a `D`
    /// without a start).
    pub facts: CommandFacts,
    /// How it ended, with the strongest elevated mark seen.
    pub outcome: CommandOutcome,
}

/// Longest command line kept in a [`CommandRecord`] (plugins spec 6.5).
pub const MAX_COMMAND_LINE: usize = 4096;

/// Longest host name kept in [`CommandFacts::host`], in bytes.
pub const MAX_HOST: usize = 255;

/// Longest title or profile name kept in [`CommandFacts`], in bytes.
pub const MAX_FACT: usize = 256;

/// Who and where a command ran, as known when it started (the audit
/// log's `begin` fields). Program-side text (host, titles) is cleaned
/// and bounded; all of it is a claim, only ever logged and shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandFacts {
    /// Names the command in its capture events; unique in the process
    /// run ([`CommandLog::next_capture`]). 0: not captured.
    pub capture: u64,
    /// The pane's command count in this run, from 1.
    pub cmd: u64,
    /// The host the shell reported (the host part of its OSC 7 report).
    pub host: Option<String>,
    /// The pane's profile.
    pub profile: Option<String>,
    /// The session (daemon panes).
    pub session: Option<u64>,
    /// Its name (daemon panes).
    pub session_name: Option<String>,
    /// The window's title when the command started.
    pub window_title: Option<String>,
    /// The tab's title when the command started.
    pub tab_title: Option<String>,
    /// The local account that owns the pane (the process's account).
    pub user: Option<String>,
    /// The pane's size at the start.
    pub cols: u16,
    /// See `cols`.
    pub rows: u16,
    /// The connection the terminal itself started in the pane, when it
    /// is one ([`crate::PaneLaunch::remote`]): known from the launch,
    /// never from output, so a host cannot forge it (unlike `host`).
    pub via: Option<Box<RemoteVia>>,
    /// The command this one is an entry under ([`InnerCommands`]): that
    /// command's `cmd`. `None` for every command of the pane's own shell.
    pub parent: Option<u64>,
}

/// What a window or the session daemon follows of the entries under a
/// pane's running command (session-control spec 2.3): the rule
/// ([`crate::capture::MarkNest`], shared with the capture), the entry's
/// command line start and the entry running now. One per pane.
#[derive(Clone, Debug, Default)]
pub struct InnerCommands {
    /// The rule every mark of the pane goes through.
    pub nest: crate::capture::MarkNest,
    /// The row of the entry's command line start (B), when one came since
    /// its last prompt start and output start.
    pub typed: Option<crabitty_vt_core::grid::RowId>,
    /// When that mark came.
    pub input: Option<Instant>,
    /// The entry running now.
    pub running: Option<Box<RunningCommand>>,
}

/// What one mark of an entry asks of whoever keeps the records
/// ([`InnerCommands::mark`]).
#[derive(Debug, Default)]
pub struct InnerStep {
    /// The entry that ended, with how it ended.
    pub ended: Option<(Box<RunningCommand>, EndState)>,
    /// An entry starts: the row of its command line start, when one came.
    pub starts: Option<Option<crabitty_vt_core::grid::RowId>>,
}

impl InnerCommands {
    /// One mark the rule routed to the entries ([`MarkRoute::Inner`] or
    /// [`MarkRoute::Flooded`](crate::capture::MarkRoute::Flooded)), as the
    /// pane's own marks go (an entry running when a prompt or another
    /// entry starts lost its end mark), except that a start the flood rule
    /// does not follow starts nothing.
    ///
    /// [`MarkRoute::Inner`]: crate::capture::MarkRoute::Inner
    pub fn mark(
        &mut self,
        kind: crabitty_vt_core::grid::PromptKind,
        row: crabitty_vt_core::grid::RowId,
        followed: bool,
        now: Instant,
    ) -> InnerStep {
        use crabitty_vt_core::grid::PromptKind;
        let mut step = InnerStep::default();
        if !followed {
            if kind == PromptKind::OutputStart {
                self.typed = None;
                step.ended = self.running.take().map(|r| (r, EndState::Superseded));
            }
            return step;
        }
        match kind {
            PromptKind::PromptStart => {
                self.typed = None;
                self.input = None;
                step.ended = self.running.take().map(|r| (r, EndState::Superseded));
            }
            PromptKind::CommandStart => {
                self.typed = Some(row);
                self.input = Some(now);
            }
            PromptKind::OutputStart => {
                step.ended = self.running.take().map(|r| (r, EndState::Superseded));
                step.starts = Some(self.typed.take());
            }
            PromptKind::CommandEnd => {
                self.typed = None;
                self.input = None;
                step.ended = self.running.take().map(|r| (r, EndState::Finished));
            }
        }
        step
    }

    /// The command the entries were under ended (a mark of the shell, or
    /// the pane's program): the entry still running, which lost its end.
    pub fn outer_ended(&mut self) -> Option<Box<RunningCommand>> {
        self.typed = None;
        self.input = None;
        self.running.take()
    }
}

/// What the terminal knows of the connection of a command's pane: the
/// facts of the launch and what became of the command marks
/// ([`ViaPane::mode`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteVia {
    /// The connection as it was started.
    pub launch: crate::remote_launch::RemoteLaunch,
    /// The marks mode when the command started.
    pub marks: crate::remote_launch::ViaMarks,
}

/// A pane with a connection's fact ends "fast" when its program ends
/// within this long of the start (`ViaPane::fast_failure`).
pub const FAST_FAILURE: Duration = Duration::from_secs(3);

/// What a window or the session daemon follows of a pane it connected
/// with ssh: the launch's facts, the marks mode told last, whether a mark
/// came, and the rule against a flood of marks
/// ([`crate::capture::MarkFlood`]). Made from the pane's launch only.
#[derive(Clone, Debug)]
pub struct ViaPane {
    /// The connection as it was started (marks lowered when integration
    /// was off).
    pub launch: crate::remote_launch::RemoteLaunch,
    /// The mode told last; `None` before the first telling.
    pub told: Option<crate::remote_launch::ViaMarks>,
    /// When the pane was started.
    pub opened: Instant,
    /// A prompt mark came from the host.
    pub mark_seen: bool,
    /// The flood rule.
    pub flood: crate::capture::MarkFlood,
    /// Its program ended as a fast failure ([`Self::fast_failure`]).
    pub failed: bool,
    /// The connection was taken over running (a live upgrade, a window
    /// that became a session): its start was elsewhere, so its end is
    /// never a fast failure here.
    pub handed: bool,
}

impl ViaPane {
    /// A pane started now with `launch`.
    #[must_use]
    pub fn new(launch: crate::remote_launch::RemoteLaunch, now: Instant) -> Self {
        Self {
            launch,
            told: None,
            opened: now,
            mark_seen: false,
            flood: crate::capture::MarkFlood::default(),
            failed: false,
            handed: false,
        }
    }

    /// A connection taken over running at `now` (a live upgrade, a window
    /// that became a session), with `marked`: a command mark had come on
    /// it already, so its marks mode is what it was.
    #[must_use]
    pub fn handed(launch: crate::remote_launch::RemoteLaunch, marked: bool, now: Instant) -> Self {
        Self {
            mark_seen: marked,
            handed: true,
            ..Self::new(launch, now)
        }
    }

    /// The marks mode: `injected` once a mark came after a launch with
    /// marks; else `fallback-enter` (entries cut at each Enter), or
    /// `plain` when the capture keeps no pane without marks (`unmarked`
    /// off).
    #[must_use]
    pub fn mode(&self, unmarked: bool) -> crate::remote_launch::ViaMarks {
        use crate::remote_launch::{RemoteMarks, ViaMarks};
        if self.launch.marks != RemoteMarks::Plain && self.mark_seen {
            ViaMarks::Injected
        } else if unmarked {
            ViaMarks::FallbackEnter
        } else {
            ViaMarks::Plain
        }
    }

    /// The mode now, when it differs from the one told last (it is then
    /// the one told).
    pub fn changed(&mut self, unmarked: bool) -> Option<crate::remote_launch::ViaMarks> {
        let now = self.mode(unmarked);
        (self.told != Some(now)).then(|| {
            self.told = Some(now);
            now
        })
    }

    /// The fact for a command that starts now.
    #[must_use]
    pub fn via(&self, unmarked: bool) -> Box<RemoteVia> {
        Box::new(RemoteVia {
            launch: self.launch.clone(),
            marks: self.mode(unmarked),
        })
    }

    /// Whether the program's end at `now` with `code` or `signal` is the
    /// fast failure of command marks the host did not accept: a launch
    /// with marks started here (not [`Self::handed`]), an end within
    /// [`FAST_FAILURE`] of the start, the exit status of the command on
    /// the host (not 0, and not [`SSH_OWN_FAILURE`]), and no mark seen.
    /// Each condition alone is not one.
    ///
    /// `ssh` ends with the status of the remote command, or with 255 when
    /// it failed itself (ssh(1), "EXIT STATUS"): a host that is down, a
    /// name that does not resolve, a key or password that was refused, a
    /// connection the person gave up at the password prompt. None of
    /// those says anything about the marks, and neither does a signal
    /// that ended `ssh` here: the host is not set to connect without them
    /// for it.
    #[must_use]
    pub fn fast_failure(&self, now: Instant, code: Option<i32>, signal: Option<i32>) -> bool {
        self.launch.marks != crate::remote_launch::RemoteMarks::Plain
            && !self.handed
            && now.saturating_duration_since(self.opened) < FAST_FAILURE
            && signal.is_none()
            && code.is_some_and(|c| c != 0 && c != SSH_OWN_FAILURE)
            && !self.mark_seen
    }

    /// The same connection without command marks (what "Connect without
    /// command marks" opens).
    #[must_use]
    pub fn plain(&self) -> crate::remote_launch::RemoteLaunch {
        let mut l = self.launch.clone();
        l.marks = crate::remote_launch::RemoteMarks::Plain;
        l
    }
}

/// The exit status `ssh` ends with when it failed itself, whatever the
/// host would have run (ssh(1), "EXIT STATUS").
pub const SSH_OWN_FAILURE: i32 = 255;

/// What a pane's end banner says when the host did not accept the command
/// marks (a fast failure, [`ViaPane::fast_failure`]), before the action.
pub const MARKS_REFUSED: &str = "The host did not accept the command marks.";

/// The action of that banner.
pub const CONNECT_WITHOUT_MARKS: &str = "Connect without command marks";

/// The whole end banner of a fast failure: what happened and the keys.
#[must_use]
pub fn marks_refused_banner() -> String {
    format!(
        "{MARKS_REFUSED} Press Enter to {} or another key to close.",
        CONNECT_WITHOUT_MARKS.to_lowercase()
    )
}

/// How a command's record closed (session-control spec 2.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EndState {
    /// The shell's end mark.
    #[default]
    Finished,
    /// A new prompt or a new command started without an end mark.
    Superseded,
    /// The pane's program ended first.
    PaneExited,
}

impl EndState {
    /// The name the audit log writes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Superseded => "superseded",
            Self::PaneExited => "pane-exited",
        }
    }
}

/// How a command ended, beyond its exit status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    /// Why its record closed.
    pub state: EndState,
    /// The strongest elevated mark seen (`root`, `user:<name>`,
    /// `requested`, `root-shell`).
    pub elevated: Option<String>,
    /// The program that changed the user, when seen.
    pub elevated_by: Option<String>,
    /// Which clients typed into the pane before it started (the session
    /// daemon only; at most 8).
    pub typed_by: Vec<String>,
}

/// Cleans and bounds a fact (control characters removed, cut on a
/// character boundary); `None` when nothing is left.
pub fn clean_fact(s: &str, max: usize) -> Option<String> {
    crate::elevation::clean(s, max)
}

/// This process's run: 64 random bits, made once (the session daemon
/// gives its plugin host its daemon epoch instead, which survives a live
/// upgrade). With it a pane id is unambiguous.
pub fn process_run() -> u64 {
    static RUN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *RUN.get_or_init(|| {
        let mut b = [0u8; 8];
        if getrandom::getrandom(&mut b).is_err() {
            let t = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            return t ^ u64::from(std::process::id()).rotate_left(32);
        }
        u64::from_le_bytes(b)
    })
}

/// A run as plugins see it: 16 lower-case hex digits.
pub fn run_text(run: u64) -> String {
    format!("{run:016x}")
}

/// A command between its start mark and its end, as a window or the
/// session daemon keeps it for plugins.
#[derive(Clone, Debug)]
pub struct RunningCommand {
    /// What was known at the start (sent as the capture `begin`).
    pub start: crate::plugins::CommandStart,
    /// `OSC 133 ; B`, if seen.
    pub input_started: Option<Instant>,
    /// `OSC 133 ; C`.
    pub output_started: Instant,
    /// When to look for elevated rights, and what was seen.
    pub elevation: crate::elevation::Sampler,
}

impl RunningCommand {
    /// Its record, closed `state` at `now` with `exit_code`.
    pub fn close(
        self,
        state: EndState,
        exit_code: Option<i32>,
        now: Instant,
        typed_by: Vec<String>,
    ) -> CommandRecord {
        let best = self.elevation.strongest().cloned();
        CommandRecord {
            window: self.start.window,
            tab: self.start.tab,
            pane: self.start.pane,
            input_started: self.input_started,
            output_started: Some(self.output_started),
            finished: now,
            duration: Some(now.saturating_duration_since(self.output_started)),
            finished_at: SystemTime::now(),
            exit_code: if state == EndState::Finished {
                exit_code
            } else {
                None
            },
            cwd: self.start.cwd,
            command: self.start.command_line,
            facts: self.start.facts,
            outcome: CommandOutcome {
                state,
                elevated: best.as_ref().map(|m| m.how.clone()),
                elevated_by: best.and_then(|m| m.by),
                typed_by,
            },
        }
    }
}

/// An entry of the [`CommandLog`].
#[derive(Clone, Debug, PartialEq, Eq)]
// The queue is bounded (`MAX_COMMAND_EVENTS`) and its records are taken
// apart by pattern in several crates: kept unboxed.
#[allow(clippy::large_enum_variant)]
pub enum CommandEvent {
    /// A finished command.
    Finished(CommandRecord),
    /// Records were lost here: no subscriber was attached, or the log was
    /// full. Explicit, so an audit log can show the gap (spec section 20).
    Gap {
        /// How many records are missing.
        missed: u64,
    },
}

/// Most entries a [`CommandLog`] holds before it counts losses as a gap.
pub const MAX_COMMAND_EVENTS: usize = 1024;

/// Most finished records, and most capture events, a [`CommandLog`] keeps
/// while it is held for a plugin that is starting ([`CommandLog::hold`]):
/// the plugin host's queue of one plugin holds as many, so everything held
/// fits the queue of the plugin it was held for.
pub const MAX_HELD_EVENTS: usize = 1024;

/// Most bytes (estimated as the plugin host's queue counts them) of
/// finished records, and of capture events, kept while held: the plugin
/// host's byte limit of one plugin's queue.
pub const MAX_HELD_BYTES: usize = 1 << 20;

/// An in-process event list of finished commands that Phase 4 plugins
/// (audit and logging) subscribe to. While nobody is attached, records are
/// only counted; attaching or draining after losses yields a
/// [`CommandEvent::Gap`] first.
#[derive(Debug, Default)]
pub struct CommandLog {
    inner: Mutex<LogInner>,
}

#[derive(Debug, Default)]
struct LogInner {
    attached: bool,
    /// Held for a plugin that is starting: nothing is drained, and the
    /// queues keep at most [`MAX_HELD_EVENTS`] and [`MAX_HELD_BYTES`] each.
    held: bool,
    /// Estimated bytes of the finished records queued.
    queue_bytes: usize,
    /// Estimated bytes of the capture events queued.
    capture_bytes: usize,
    /// Commands whose capture events were not kept while held (over the
    /// held bounds), since the last drain.
    held_lost: u64,
    /// A capture event was over the held bounds: every later one is not
    /// kept either until the next drain, so what is kept stays in order.
    held_full: bool,
    /// The first `begin` not kept since then: an `end` of an earlier
    /// command is a command of its own lost, a later one is counted with
    /// its `begin`.
    held_first_begin: Option<u64>,
    /// Attached and held by [`CommandLog::hold_for_start`] until then,
    /// unless a host claims it first ([`CommandLog::claim`]).
    start_hold_until: Option<Instant>,
    queue: VecDeque<CommandEvent>,
    missed: u64,
    /// Capture events (API 1.3), apart from the 1.0 queue.
    capture: VecDeque<crate::plugins::CaptureEvent>,
    /// Capture events dropped while attached (the queue was full).
    capture_missed: u64,
    /// The last capture id given; 0 before the first.
    last_capture: u64,
    /// Commands per pane in this run.
    cmds: std::collections::BTreeMap<u64, u64>,
    /// Command starts of connected panes not followed in a flood of marks
    /// (`capture::MarkFlood`), not drained yet.
    flood: u64,
}

/// Most capture events a [`CommandLog`] holds; more are counted as lost.
pub const MAX_CAPTURE_EVENTS: usize = 4096;

/// Longest time a log stays attached and held for a plugin host that is
/// starting ([`CommandLog::hold_for_start`]) when the host never claims
/// it; the plugin host holds it as long for a plugin that is starting.
pub const MAX_START_HOLD: Duration = Duration::from_secs(10);

/// Most panes whose command count a [`CommandLog`] keeps (the lowest id,
/// the oldest pane, is forgotten first).
pub const MAX_COUNTED_PANES: usize = 4096;

/// Capture events taken from a [`CommandLog`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureDrain {
    /// Oldest first.
    pub events: Vec<crate::plugins::CaptureEvent>,
    /// Events dropped because the queue was full, since the last drain.
    pub lost: u64,
    /// Command starts a pane the terminal connected with ssh sent faster
    /// than they are followed (more than
    /// [`MAX_MARKS_PER_SECOND`](crate::capture::MAX_MARKS_PER_SECOND) a
    /// second), since the last drain: one gap each flood. The host tells
    /// them as a loss of its own limit.
    pub flood: u64,
    /// Commands whose capture events were not kept while the log was held
    /// for a plugin that was starting (over [`MAX_HELD_EVENTS`] or
    /// [`MAX_HELD_BYTES`]), since the last drain.
    pub held_lost: u64,
}

/// The size of a finished record as the plugin host's queue estimates its
/// `command-finished` event.
fn record_size(r: &CommandRecord) -> usize {
    96 + r.command.as_ref().map_or(0, String::len) + r.cwd.as_ref().map_or(0, String::len)
}

/// The words of a command's facts, as a capture event carries them.
fn facts_size(f: &CommandFacts) -> usize {
    let o = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    o(&f.host)
        + o(&f.profile)
        + o(&f.session_name)
        + o(&f.window_title)
        + o(&f.tab_title)
        + o(&f.user)
        + if f.via.is_some() { 512 } else { 0 }
}

/// The size of a capture event, about as the plugin host's queue counts
/// it.
fn capture_event_size(e: &crate::plugins::CaptureEvent) -> usize {
    use crate::plugins::CaptureEvent as E;
    let o = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    match e {
        E::Begin(b) => 160 + o(&b.command_line) + o(&b.cwd) + facts_size(&b.facts),
        E::End(r) => {
            64 + o(&r.command)
                + o(&r.cwd)
                + facts_size(&r.facts)
                + r.outcome
                    .typed_by
                    .iter()
                    .map(|t| t.len() + 8)
                    .sum::<usize>()
        }
        E::Elevated(x) => 48 + x.how.len() + o(&x.by),
        E::Data { bytes, .. } => 32 + bytes.len(),
        E::Cut { sgr, .. } => 32 + sgr.len(),
        _ => 48,
    }
}

impl LogInner {
    /// Queues the gap of the records missed so far. Not while held: then
    /// the records missed over the held bounds stay counted (every later
    /// one is missed too, so the order holds) until the hold ends.
    fn flush_gap(&mut self) {
        if self.missed > 0 && self.queue.len() < MAX_COMMAND_EVENTS && !self.held {
            self.queue.push_back(CommandEvent::Gap {
                missed: std::mem::take(&mut self.missed),
            });
        }
    }

    fn detach(&mut self) {
        self.attached = false;
        self.held = false;
        self.start_hold_until = None;
        // A queued gap stands for the records it counted, not for one.
        self.missed += self
            .queue
            .iter()
            .map(|e| match e {
                CommandEvent::Finished(_) => 1,
                CommandEvent::Gap { missed } => *missed,
            })
            .sum::<u64>();
        self.queue.clear();
        self.queue_bytes = 0;
        // The 1.0 gap covers them: capture events are only for listeners.
        self.capture.clear();
        self.capture_bytes = 0;
        self.capture_missed = 0;
        self.held_lost = 0;
        self.held_full = false;
        self.held_first_begin = None;
    }

    /// A start hold nobody claimed in time ends as if nobody had been
    /// attached: what it kept is counted as missed.
    fn expire(&mut self, now: Instant) {
        if self.start_hold_until.is_some_and(|t| now >= t) {
            self.detach();
        }
    }
}

impl CommandLog {
    /// Empty, nobody attached.
    pub fn new() -> Self {
        Self::default()
    }

    /// A subscriber attached: records are kept from now on.
    pub fn attach(&self) {
        let mut i = lock(&self.inner);
        i.start_hold_until = None;
        i.attached = true;
        i.flush_gap();
    }

    /// The subscriber left: records are counted only.
    pub fn detach(&self) {
        lock(&self.inner).detach();
    }

    /// Whether a subscriber is attached.
    pub fn is_attached(&self) -> bool {
        let mut i = lock(&self.inner);
        i.expire(Instant::now());
        i.attached
    }

    /// A plugin host is about to start (its thread has not read which
    /// plugins it has yet): the log is attached and held from now, so a
    /// command a pane runs before the host has started a plugin that
    /// listens to commands is kept for it (within the held bounds). The
    /// host claims the log when it starts ([`Self::claim`]) and then ends
    /// the hold by its own rules; unclaimed by `until`, the log is let go
    /// as if nobody had been attached. Nothing changes when the log is
    /// already attached.
    pub fn hold_for_start(&self, until: Instant) {
        let mut i = lock(&self.inner);
        i.expire(Instant::now());
        if i.attached {
            return;
        }
        i.attached = true;
        i.flush_gap();
        i.held = true;
        i.start_hold_until = Some(until);
    }

    /// The host that was to start did not: a start hold is let go (as if
    /// nobody had been attached). Nothing else changes.
    pub fn cancel_start_hold(&self) {
        let mut i = lock(&self.inner);
        if i.start_hold_until.is_some() {
            i.detach();
        }
    }

    /// The plugin host takes over a log that was held for its start
    /// ([`Self::hold_for_start`]): the hold no longer ends on its own, and
    /// the host decides from here whether it stays attached. `true` when
    /// there was such a hold (the log is then attached and held). `false`
    /// when there was none, or it ran out: the log is as it was, and a
    /// host that did not get it this way leaves alone whoever attached it.
    pub fn claim(&self) -> bool {
        let mut i = lock(&self.inner);
        i.expire(Instant::now());
        i.start_hold_until.take().is_some()
    }

    /// Holds the log for a plugin that is starting (`true`), or ends the
    /// hold. While held, the reader does not drain it, and it keeps at
    /// most [`MAX_HELD_EVENTS`] records and as many capture events, each
    /// queue at most [`MAX_HELD_BYTES`]; more records are counted as
    /// missed (a gap), and from the first capture event over the bounds
    /// none is kept until the next drain: their commands are counted as
    /// [`CaptureDrain::held_lost`].
    pub fn hold(&self, on: bool) {
        lock(&self.inner).held = on;
    }

    /// Whether the log is held for a plugin that is starting.
    pub fn is_held(&self) -> bool {
        lock(&self.inner).held
    }

    /// Finished records queued and counted as missed: the commands a
    /// plugin that stops starting now would not be given.
    pub fn pending_commands(&self) -> u64 {
        let i = lock(&self.inner);
        let queued = i
            .queue
            .iter()
            .map(|e| match e {
                CommandEvent::Finished(_) => 1,
                CommandEvent::Gap { missed } => *missed,
            })
            .sum::<u64>();
        queued + i.missed
    }

    /// Adds a record (or counts it as missed): `true` when it was kept,
    /// so that a subscriber will be handed it.
    pub fn push(&self, record: CommandRecord) -> bool {
        let mut i = lock(&self.inner);
        i.expire(Instant::now());
        if !i.attached {
            i.missed += 1;
            return false;
        }
        i.flush_gap();
        let size = record_size(&record);
        let over_held =
            i.held && (i.queue.len() >= MAX_HELD_EVENTS || i.queue_bytes + size > MAX_HELD_BYTES);
        if i.missed > 0 || i.queue.len() >= MAX_COMMAND_EVENTS || over_held {
            i.missed += 1;
            return false;
        }
        i.queue_bytes += size;
        i.queue.push_back(CommandEvent::Finished(record));
        true
    }

    /// Everything queued, oldest first.
    pub fn drain(&self) -> Vec<CommandEvent> {
        let mut i = lock(&self.inner);
        let out: Vec<_> = i.queue.drain(..).collect();
        i.queue_bytes = 0;
        if i.attached {
            i.flush_gap();
        }
        out
    }

    /// Adds a capture event (API 1.3 `begin`, `elevated`, `end`): kept
    /// only while a subscriber is attached, counted as lost when the
    /// queue is full. `true` when it was kept.
    pub fn push_capture(&self, event: crate::plugins::CaptureEvent) -> bool {
        let mut i = lock(&self.inner);
        i.expire(Instant::now());
        if !i.attached {
            return false;
        }
        let size = capture_event_size(&event);
        if i.held
            && (i.held_full
                || i.capture.len() >= MAX_HELD_EVENTS
                || i.capture_bytes + size > MAX_HELD_BYTES)
        {
            i.held_full = true;
            // Counted in commands: a `begin`, or an `end` whose `begin`
            // was kept.
            use crate::plugins::CaptureEvent as E;
            match &event {
                E::Begin(b) => {
                    i.held_lost += 1;
                    if i.held_first_begin.is_none() {
                        i.held_first_begin = Some(b.facts.capture);
                    }
                }
                E::End(r) if i.held_first_begin.is_none_or(|f| r.facts.capture < f) => {
                    i.held_lost += 1;
                }
                _ => {}
            }
            return false;
        }
        if i.capture.len() >= MAX_CAPTURE_EVENTS {
            i.capture_missed += 1;
            return false;
        }
        i.capture_bytes += size;
        i.capture.push_back(event);
        true
    }

    /// The capture events queued, oldest first, and how many were lost.
    pub fn drain_capture(&self) -> CaptureDrain {
        let mut i = lock(&self.inner);
        i.capture_bytes = 0;
        i.held_full = false;
        i.held_first_begin = None;
        CaptureDrain {
            events: i.capture.drain(..).collect(),
            lost: std::mem::take(&mut i.capture_missed),
            flood: std::mem::take(&mut i.flood),
            held_lost: std::mem::take(&mut i.held_lost),
        }
    }

    /// `n` command starts of a connected pane were not followed in a flood
    /// that ended (kept only while a subscriber is attached, as capture
    /// events are).
    pub fn note_flood(&self, n: u64) {
        let mut i = lock(&self.inner);
        if i.attached {
            i.flood = i.flood.saturating_add(n);
        }
    }

    /// A new capture id, unique in this process run and, for the session
    /// daemon's run, across a live upgrade: the ids start at the process's
    /// start in milliseconds times 4096, so a later process starts above
    /// the ids an earlier one gave unless that one gave more than 4096 a
    /// millisecond of its life.
    pub fn next_capture(&self) -> u64 {
        let mut i = lock(&self.inner);
        if i.last_capture == 0 {
            let ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| {
                    u64::try_from(d.as_millis()).unwrap_or(u64::MAX >> 13)
                });
            i.last_capture = ms.saturating_mul(4096);
        }
        i.last_capture = i.last_capture.saturating_add(1);
        i.last_capture
    }

    /// The next command count of `pane` in this run, from 1.
    pub fn next_cmd(&self, pane: PaneId) -> u64 {
        let mut i = lock(&self.inner);
        if !i.cmds.contains_key(&pane.0) && i.cmds.len() >= MAX_COUNTED_PANES {
            i.cmds.pop_first();
        }
        let n = i.cmds.entry(pane.0).or_insert(0);
        *n += 1;
        *n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_accounts_window_attaches_as_a_guest_and_never_creates() {
        let w = crate::launch::SessionWindow {
            session: Some("build".into()),
            of: Some("#1001".into()),
            read_only: true,
            ..crate::launch::SessionWindow::default()
        };
        let guest = crate::session::AttachTarget::Guest {
            owner: "#1001".into(),
            session: Some("build".into()),
        };
        assert_eq!(session_target(&w, None), guest);
        // Whatever else the request says, nothing new and no launch goes
        // to the other account.
        let odd = crate::launch::SessionWindow {
            new: true,
            tmux: true,
            host: Some("box".into()),
            paired: Some("phone".into()),
            ..w
        };
        let launch = crabitty_session_proto::intent::Launch {
            profile: Some("mine".into()),
            cwd: Some("/home/me".into()),
            argv: Some(vec!["sh".into()]),
        };
        assert_eq!(session_target(&odd, Some(launch)), guest);
    }

    // Broken, this would show the IPC accepting a note longer (or shorter)
    // than a session window keeps: the two crates hold the number apart.
    #[test]
    fn the_ipc_note_cap_is_the_windows_note_cap() {
        assert_eq!(crabitty_ipc::MAX_NOTE_BYTES, crate::launch::NOTE_MAX);
    }

    // Broken, this would show the note of a session window that another
    // launch asked for lost on its way into the window request, or
    // reaching the window with control or direction characters in it.
    #[test]
    fn a_session_request_from_another_launch_keeps_its_note_cleaned() {
        let o = crabitty_ipc::OpenSessionWindow {
            session: Some("work".into()),
            read_only: true,
            note: Some("  Also open in:\na phone.\u{1b}[2J\u{202e}\u{7} ".into()),
            ..crabitty_ipc::OpenSessionWindow::default()
        };
        let r = session_request(&o);
        let w = r.session.expect("a session window");
        assert_eq!(w.note.as_deref(), Some("Also open in: a phone.[2J"));
        assert_eq!(w.session.as_deref(), Some("work"));
        assert!(w.read_only && !w.new);
        // Nothing left once cleaned, or no note at all: none.
        for note in [Some(" \u{1b}\u{7}\t ".to_owned()), None] {
            let o = crabitty_ipc::OpenSessionWindow {
                note,
                ..crabitty_ipc::OpenSessionWindow::default()
            };
            assert_eq!(session_request(&o).session.unwrap().note, None);
        }
        // The longest note the IPC lets through stays whole.
        let most = "n".repeat(crabitty_ipc::MAX_NOTE_BYTES);
        let o = crabitty_ipc::OpenSessionWindow {
            note: Some(most.clone()),
            ..crabitty_ipc::OpenSessionWindow::default()
        };
        assert_eq!(session_request(&o).session.unwrap().note, Some(most));
    }

    #[test]
    fn most_recently_focused_window() {
        let mut i = Instance::new();
        let a = i.add_window();
        let b = i.add_window();
        assert_eq!(i.most_recent(), Some(b));
        assert_eq!(i.windows(), [a, b]);
        i.focused(a);
        assert_eq!(i.most_recent(), Some(a));
        assert!(!i.remove_window(a));
        assert!(i.remove_window(b));
    }

    fn record(n: i32) -> CommandRecord {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let now = *BASE.get_or_init(Instant::now);
        CommandRecord {
            window: WindowId(1),
            tab: TabId(2),
            pane: PaneId(3),
            input_started: None,
            output_started: Some(now),
            finished: now,
            duration: Some(Duration::ZERO),
            finished_at: SystemTime::UNIX_EPOCH,
            exit_code: Some(n),
            cwd: None,
            command: None,
            facts: CommandFacts::default(),
            outcome: CommandOutcome::default(),
        }
    }

    #[test]
    fn capture_events_wait_for_a_listener_and_ids_rise() {
        use crate::plugins::{CaptureEvent, CommandElevated};
        let log = CommandLog::new();
        let ev = |n: u64| {
            CaptureEvent::Elevated(CommandElevated {
                capture: n,
                pane: PaneId(1),
                how: "root".into(),
                by: None,
            })
        };
        assert!(!log.push_capture(ev(1)), "nobody attached");
        log.attach();
        assert!(log.push_capture(ev(2)));
        for n in 0..MAX_CAPTURE_EVENTS as u64 {
            log.push_capture(ev(n));
        }
        let d = log.drain_capture();
        assert_eq!(d.events.len(), MAX_CAPTURE_EVENTS);
        assert_eq!(d.events[0], ev(2));
        assert_eq!(d.lost, 1);
        assert_eq!(log.drain_capture(), CaptureDrain::default());
        log.push_capture(ev(3));
        log.detach();
        assert!(log.drain_capture().events.is_empty(), "dropped at detach");
        let a = log.next_capture();
        assert!(a > 1 << 40, "{a}");
        assert_eq!(log.next_capture(), a + 1);
        assert_eq!(log.next_cmd(PaneId(7)), 1);
        assert_eq!(log.next_cmd(PaneId(7)), 2);
        assert_eq!(log.next_cmd(PaneId(8)), 1);
        assert_eq!(run_text(0xab), "00000000000000ab");
        assert_eq!(process_run(), process_run());
    }

    #[test]
    fn command_log_marks_gaps() {
        let log = CommandLog::new();
        log.push(record(1));
        log.push(record(2));
        assert!(log.drain().is_empty(), "nobody attached");
        log.attach();
        log.push(record(3));
        assert_eq!(
            log.drain(),
            [
                CommandEvent::Gap { missed: 2 },
                CommandEvent::Finished(record(3))
            ]
        );
        for n in 0..MAX_COMMAND_EVENTS as i32 + 5 {
            log.push(record(n));
        }
        let first = log.drain();
        assert_eq!(first.len(), MAX_COMMAND_EVENTS);
        log.push(record(-1));
        assert_eq!(
            log.drain(),
            [
                CommandEvent::Gap { missed: 5 },
                CommandEvent::Finished(record(-1))
            ]
        );
        log.push(record(-2));
        assert_eq!(log.drain(), [CommandEvent::Finished(record(-2))]);
        log.detach();
        assert!(!log.is_attached());
        // A gap still queued when the listener leaves stands for the
        // records it counted, not for one (a plugin that starts, has not
        // subscribed yet and subscribes a moment later is told of every
        // record from before it ran).
        let log = CommandLog::new();
        log.push(record(1));
        log.push(record(2));
        log.attach();
        log.push(record(3));
        log.detach();
        log.attach();
        assert_eq!(log.drain(), [CommandEvent::Gap { missed: 3 }]);
    }

    /// Broken, this shows a log handed to a starting plugin host not kept
    /// (a command before the host's first turn counted as missed), kept
    /// for ever when the host never takes it, or left attached after a
    /// host that did not start.
    #[test]
    fn a_start_hold_keeps_commands_until_the_host_takes_it_or_lets_them_go() {
        let log = CommandLog::new();
        log.hold_for_start(Instant::now() + Duration::from_secs(3600));
        assert!(log.is_attached() && log.is_held());
        assert!(log.push(record(1)));
        assert!(log.claim());
        log.hold(false);
        assert_eq!(log.drain(), [CommandEvent::Finished(record(1))]);
        // Never taken: let go when its time is up, what it kept missed.
        let log = CommandLog::new();
        log.hold_for_start(Instant::now() + Duration::from_millis(20));
        assert!(log.push(record(2)));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!log.push(record(3)));
        assert!(!log.is_attached() && !log.is_held());
        assert!(!log.claim());
        log.attach();
        assert_eq!(log.drain(), [CommandEvent::Gap { missed: 2 }]);
        // The host did not start.
        let log = CommandLog::new();
        log.hold_for_start(Instant::now() + Duration::from_secs(3600));
        log.cancel_start_hold();
        assert!(!log.is_attached());
        // Already attached: nothing changes either way.
        log.attach();
        log.hold_for_start(Instant::now() + Duration::from_secs(3600));
        assert!(!log.is_held());
        log.cancel_start_hold();
        assert!(log.is_attached());
        // And there is nothing for a host to take over: the log stays
        // with whoever attached it (a host that took it over would let it
        // go when none of its plugins listens).
        assert!(!log.claim());
        assert!(log.is_attached() && !log.is_held());
    }

    /// Broken, this shows records or capture events of a log held for a
    /// starting plugin dropped inside the bound, kept past it, a gap put
    /// in front of later records instead of after the kept ones, or the
    /// earlier gap (before anyone listened) lost.
    #[test]
    fn a_held_log_keeps_its_bound_then_counts_a_gap_in_order() {
        use crate::plugins::{CaptureEvent, CommandElevated};
        let ev = |n: u64| {
            CaptureEvent::Elevated(CommandElevated {
                capture: n,
                pane: PaneId(1),
                how: "root".into(),
                by: None,
            })
        };
        let log = CommandLog::new();
        log.push(record(1));
        log.attach();
        log.hold(true);
        assert!(log.is_held());
        for n in 0..MAX_HELD_EVENTS as i32 + 3 {
            log.push(record(n));
        }
        for n in 0..MAX_HELD_EVENTS as u64 {
            log.push_capture(ev(n));
        }
        let begin = |capture: u64| {
            CaptureEvent::Begin(Box::new(crate::plugins::CommandStart {
                window: WindowId(1),
                tab: TabId(1),
                pane: PaneId(1),
                command_line: None,
                cwd: None,
                started_at: SystemTime::UNIX_EPOCH,
                facts: CommandFacts {
                    capture,
                    ..CommandFacts::default()
                },
            }))
        };
        let end = |capture: u64| {
            let mut r = record(0);
            r.facts.capture = capture;
            CaptureEvent::End(Box::new(r))
        };
        // Over the bound: a new command (counted at its `begin`, not again
        // at its `end`), the `end` of one begun before (counted), and
        // everything after the first is not kept.
        assert!(!log.push_capture(begin(5000)));
        assert!(!log.push_capture(end(5000)));
        assert!(!log.push_capture(end(10)));
        assert!(!log.push_capture(ev(7)));
        assert_eq!(log.pending_commands(), 1 + MAX_HELD_EVENTS as u64 + 3);
        log.hold(false);
        let first = log.drain();
        assert_eq!(first[0], CommandEvent::Gap { missed: 1 }, "before the hold");
        assert_eq!(first.len(), MAX_HELD_EVENTS, "the gap and 1023 records");
        assert_eq!(first[1], CommandEvent::Finished(record(0)));
        let c = log.drain_capture();
        assert_eq!(c.events.len(), MAX_HELD_EVENTS);
        assert_eq!(c.events[0], ev(0));
        assert_eq!((c.lost, c.held_lost), (0, 2), "two commands");
        // The records past the bound come after the kept ones, as a gap.
        assert_eq!(
            log.drain(),
            [CommandEvent::Gap { missed: 4 }],
            "the records over the bound (the first gap took one place)"
        );
        // Not held: the usual bound again.
        for n in 0..MAX_HELD_EVENTS as u64 + 2 {
            log.push_capture(ev(n));
        }
        assert_eq!(log.drain_capture().events.len(), MAX_HELD_EVENTS + 2);
        // The byte bound: a few very long command lines fill it.
        log.hold(true);
        let mut long = record(7);
        long.command = Some("x".repeat(MAX_HELD_BYTES / 2));
        assert!(log.push(long.clone()));
        assert!(!log.push(long), "over the byte bound");
        log.hold(false);
        assert_eq!(log.drain().len(), 1);
        assert_eq!(log.drain(), [CommandEvent::Gap { missed: 1 }]);
    }

    #[test]
    fn the_theme_list_carries_what_a_chooser_shows() {
        struct Flag(Sender<()>);
        impl Waker for Flag {
            fn wake(&self) {
                let _ = self.0.send(());
            }
        }
        let dir = std::env::temp_dir().join(format!("core-themes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("themes")).unwrap();
        let user = dir.join("config.toml");
        std::fs::write(&user, "").unwrap();
        std::fs::write(
            dir.join("themes/kelp.toml"),
            "name = \"kelp\"\nvariant = \"light\"\nfamily = \"Seaweed\"\n\
             [colors]\nbackground = \"#f0f1f2\"\nforeground = \"#101112\"\n",
        )
        .unwrap();
        let sources = Sources {
            system: None,
            user: Some(user),
            overrides: Vec::new(),
            prefers_dark: None,
        };
        let state = ProcessState::new();
        assert!(state.themes().is_none());
        let (tx, rx) = mpsc::channel();
        state.list_themes(sources, Arc::new(Flag(tx)));
        rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let list = state.themes().unwrap();
        let bundled = crabitty_theme::bundled();
        assert_eq!(list.len(), bundled.len() + 1);
        for (info, b) in list.iter().zip(bundled) {
            let t = b.theme().unwrap();
            assert_eq!(info.name, b.name);
            assert_eq!(info.title, t.title);
            assert_eq!(info.family, t.family);
            assert_eq!(info.author, t.author);
            assert_eq!(info.license, t.license);
            assert_eq!(info.light, t.variant == crabitty_theme::Variant::Light);
            assert!(!info.user);
            assert_eq!(info.preview, t.preview());
        }
        // Our own themes have no family; a theme of another project
        // names its family, its author and its licence.
        assert_eq!(list[0].name, crabitty_theme::DEFAULT_THEME);
        assert_eq!(list[0].family, None);
        let mocha = list.iter().find(|t| t.name == "catppuccin-mocha").unwrap();
        assert_eq!(mocha.family.as_deref(), Some("Catppuccin"));
        assert_eq!(mocha.license.as_deref(), Some("MIT"));
        assert!(mocha.author.is_some());
        assert!(!mocha.light);
        let kelp = list.last().unwrap();
        assert_eq!(kelp.name, "kelp");
        assert!(kelp.user && kelp.light);
        assert_eq!(kelp.family.as_deref(), Some("Seaweed"));
        assert_eq!(kelp.preview.background, ThemeRgb(0xf0, 0xf1, 0xf2));

        // Every colour of one theme, on demand. No sources are known to
        // this state, so the theme stands over the defaults.
        let c = state.theme_colors("dracula").unwrap();
        let dracula = crabitty_theme::find_bundled("dracula")
            .unwrap()
            .theme()
            .unwrap();
        let rgb = |v: crabitty_config::ColorValue| ThemeRgb(v.r, v.g, v.b);
        assert_eq!(Some(rgb(c.background)), dracula.colors.background);
        assert_eq!(Some(rgb(c.foreground)), dracula.colors.foreground);
        assert_eq!(c.accent.map(rgb), dracula.colors.accent);
        assert_eq!(
            c.palette.iter().copied().map(rgb).collect::<Vec<_>>(),
            dracula.colors.palette
        );
        // A name that is no theme gives the default theme, as the
        // loader does.
        let fallback = state.theme_colors("no-such-theme").unwrap();
        assert_eq!(
            fallback,
            state.theme_colors(crabitty_theme::DEFAULT_THEME).unwrap()
        );
        assert_ne!(fallback, c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_service_starts_once_and_queues_reloads() {
        struct NoWake;
        impl Waker for NoWake {
            fn wake(&self) {}
        }
        let dir = std::env::temp_dir().join(format!("core-instance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("config.toml");
        std::fs::write(&user, "[font]\nsize = 13.0\n").unwrap();
        let info = StartupInfo {
            sources: Sources {
                system: None,
                user: Some(user),
                overrides: Vec::new(),
                prefers_dark: None,
            },
            from_cache: true,
            load_ok: true,
            cache_path: None,
        };
        let mut i = Instance::new();
        // The snapshot in force differs from the file: the verifier sends
        // the file's config as a reload.
        i.start_config_service(
            info.clone(),
            Config::default(),
            Default::default(),
            Arc::new(NoWake),
        )
        .unwrap();
        i.start_config_service(
            info,
            Config::default(),
            Default::default(),
            Arc::new(NoWake),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while got.is_empty() && Instant::now() < deadline {
            got = i.take_reloads();
            std::thread::sleep(Duration::from_millis(10));
        }
        match got.first() {
            Some(ReloadEvent::Applied { config, .. }) => assert_eq!(config.font.size, 13.0),
            other => panic!("{other:?}"),
        }
        i.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken, the check of the start-up cache would hand the windows what
    /// the files alone say when it finishes after a theme was chosen: the
    /// chosen theme would be gone until the next change of a file (seen as
    /// a test that failed once in a hundred runs, when the check was slow).
    #[test]
    fn the_start_up_check_keeps_a_theme_chosen_meanwhile() {
        struct NoWake;
        impl Waker for NoWake {
            fn wake(&self) {}
        }
        let dir = std::env::temp_dir().join(format!("core-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("config.toml");
        std::fs::write(&user, "theme = \"classic\"\n[scrollback]\nlines = 1234\n").unwrap();
        let at_start = Sources {
            system: None,
            user: Some(user),
            overrides: Vec::new(),
            prefers_dark: None,
        };
        let info = StartupInfo {
            sources: at_start.clone(),
            from_cache: true,
            load_ok: true,
            cache_path: None,
        };
        let bg = |o: &[String]| {
            let s = Sources {
                overrides: o.to_vec(),
                ..at_start.clone()
            };
            crabitty_config::load(&s).unwrap().config.colors.background
        };
        let chosen = vec!["theme=\"coral-reef\"".to_owned()];
        assert_ne!(bg(&[]), bg(&chosen));
        let handed = |in_force: Option<Sources>| {
            let inner = Mutex::new(ServiceInner {
                sources: in_force,
                ..ServiceInner::default()
            });
            let (tx, rx) = std::sync::mpsc::channel();
            verify_and_store(
                info.clone(),
                Config::default(),
                Default::default(),
                &tx,
                &NoWake,
                &inner,
            );
            match rx.try_recv() {
                Ok(ReloadEvent::Applied { config, .. }) => config,
                other => panic!("{other:?}"),
            }
        };
        // A theme chosen since the start is in what the check hands over.
        let with = handed(Some(Sources {
            overrides: chosen.clone(),
            ..at_start.clone()
        }));
        assert_eq!(with.colors.background, bg(&chosen));
        assert_eq!(with.scrollback.lines.get(), Some(1234), "and the file");
        // Nothing chosen, or a service that knows no sources yet: the files.
        for same in [Some(at_start.clone()), None] {
            assert_eq!(handed(same).colors.background, bg(&[]));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ------------------------------------------------------------- sessions

static CONNECTOR: Mutex<Option<Arc<dyn crate::session::SessionConnector>>> = Mutex::new(None);

/// Installs the GUI executable's session connector (`crates/gui` on Linux,
/// `shells/windows` on Windows; spec 3.1). Without one, session windows,
/// the session picker and persistent profiles report that sessions are
/// not available.
pub fn set_session_connector(c: Option<Arc<dyn crate::session::SessionConnector>>) {
    *lock(&CONNECTOR) = c;
}

/// The installed session connector.
pub fn session_connector() -> Option<Arc<dyn crate::session::SessionConnector>> {
    lock(&CONNECTOR).clone()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
static HANDOVER: Mutex<Option<Arc<dyn crate::session::handover::HandoverConnector>>> =
    Mutex::new(None);

/// Installs the GUI executable's hand-over connector: with it a plain
/// window can give its programs to the local session daemon. Without one
/// the two actions say that sessions are not available.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn set_handover_connector(c: Option<Arc<dyn crate::session::handover::HandoverConnector>>) {
    *lock(&HANDOVER) = c;
}

/// The installed hand-over connector.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn handover_connector() -> Option<Arc<dyn crate::session::handover::HandoverConnector>> {
    lock(&HANDOVER).clone()
}

/// What attaching for `w` means (spec 8.1, 8.3); a new session's first
/// pane is `launch`. A new session named with a trailing `-` is numbered
/// by the connector (spec 10.2; see [`AttachTarget`](crate::session::AttachTarget)).
pub fn session_target(
    w: &crate::launch::SessionWindow,
    launch: Option<crabitty_session_proto::intent::Launch>,
) -> crate::session::AttachTarget {
    use crate::session::AttachTarget;
    // Another account's session: never new, never anything but its
    // shared socket, whatever else the request says (so it is looked at
    // first).
    if let Some(owner) = &w.of {
        return AttachTarget::Guest {
            owner: owner.clone(),
            session: w.session.clone(),
        };
    }
    if w.tmux {
        return AttachTarget::Tmux {
            alias: w.host.clone(),
            session: w.session.clone(),
        };
    }
    let launch = launch.filter(|_| w.new);
    if let Some(daemon) = &w.paired {
        return AttachTarget::PairedByName {
            daemon: daemon.clone(),
            via: w.via,
            session: w.session.clone(),
            new: w.new,
            launch,
        };
    }
    match &w.host {
        Some(alias) => AttachTarget::Ssh {
            alias: alias.clone(),
            session: w.session.clone(),
            new: w.new,
            launch,
        },
        None => AttachTarget::Local {
            session: w.session.clone(),
            new: w.new,
            launch,
        },
    }
}

/// The launch of a new session's first pane from a window request.
pub fn session_launch(request: &WindowRequest) -> crabitty_session_proto::intent::Launch {
    crabitty_session_proto::intent::Launch {
        profile: request.profile.clone(),
        cwd: request
            .working_directory
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned),
        argv: (!request.command.is_empty()).then(|| {
            request
                .command
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        }),
    }
}

/// Attaches for a session window request through the installed
/// connector; returns at once with a link in the `Connecting` state.
///
/// # Errors
/// No connector is installed, or the target is refused before any
/// connection (a bad alias).
pub fn open_session(
    request: &WindowRequest,
    waker: Arc<dyn Waker>,
) -> Result<Box<dyn crate::session::SessionLink>, String> {
    let Some(w) = &request.session else {
        return Err("not a session window request".into());
    };
    let c = session_connector().ok_or("sessions are not available in this build")?;
    let role = if w.read_only {
        crate::session::Role::ReadOnly
    } else {
        crate::session::Role::ReadWrite
    };
    let view = if w.independent {
        crate::session::ViewMode::Independent
    } else {
        crate::session::ViewMode::Follow
    };
    c.attach(
        session_target(w, Some(session_launch(request))),
        role,
        view,
        waker,
    )
}

/// How a window comes to be: what [`window_birth`] decides by.
#[derive(Clone, Copy, Debug)]
pub enum Birth<'a> {
    /// The first window of a process, from its command line. `--config`,
    /// `-o` and `-e` keep it ordinary; `--session` is used as given.
    Launch(&'a LaunchOptions),
    /// Another launch asks the running process for a window or a tab
    /// ([`Instance::check_open`]).
    Ipc {
        /// The profile asked for.
        profile: Option<&'a str>,
        /// A one-off command was given (`-e`).
        command: bool,
    },
    /// The `new_window` action.
    NewWindow {
        /// The profile asked for.
        profile: Option<&'a str>,
    },
    /// A new tab (or a tab of `instance.open = "tab"`) asked for in a
    /// window: only a persistent profile takes it to a window of its own.
    NewTabFromPlain {
        /// The profile asked for.
        profile: Option<&'a str>,
    },
    /// A window brought back from its record. Its kept text and the lines
    /// a restored window shows above a prompt travel to the session
    /// (`NewSessionLayout2`); a service too old to show kept text leaves
    /// such a window ordinary when it answers.
    Restore,
    /// A restored window that was a session only because new windows were
    /// kept running, whose session still lives: it attaches to that
    /// session as its own again (`auto`), whatever the default says now.
    RestoreOwn {
        /// The session's name, from the record.
        session: &'a str,
    },
    /// A plain window of a layout file (a window the file names a session
    /// for opens that session, as before).
    Layout,
    /// A tab moved out of its window into a new one.
    TabMove {
        /// The window it left is a session window, and whether that
        /// session was `auto`; `None`: an ordinary window, whose programs
        /// run in this process and stay there.
        from_session: Option<bool>,
    },
    /// A window a plugin asks for.
    Plugin {
        /// The profile asked for.
        profile: Option<&'a str>,
        /// A command was given.
        command: bool,
    },
}

/// The one place that decides whether a new window is a session window,
/// and which: every way a window comes to be asks it ([`Birth`]). Nothing
/// else reads `[sessiond] default_persistent` or a profile's
/// `persistent`.
///
/// - A profile with `persistent = true` opens a new session that is not
///   `auto` (the person chose it), named after the profile.
/// - With `default_persistent` on, a window is a new `auto` session of
///   the local service, unless it is started with `--config`, `-o` or a
///   one-off command, is a new tab, or is a tab of an ordinary window that
///   moves out.
/// - A tab of a session window that moves out is always a session (its
///   programs run in the service); the window that shows it gets the name
///   from the service later, so the session here names none.
#[must_use]
pub fn window_birth(config: &Config, birth: &Birth<'_>) -> Option<crate::launch::SessionWindow> {
    let default = config.sessiond.default_persistent;
    let auto = |profile: Option<&str>| {
        default.then(|| crate::launch::SessionWindow {
            auto: true,
            ..stem_session(config, profile)
        })
    };
    match *birth {
        Birth::Launch(launch) => {
            // As given: from a command line never `auto` (the flag does
            // not travel there); from a shell's request as decided.
            if let Some(w) = &launch.session {
                return Some(w.clone());
            }
            let profile = launch.profile.as_deref();
            if persistent_profile(config, profile) {
                return Some(stem_session(config, profile));
            }
            let one_off = launch.config.is_some()
                || !launch.overrides.is_empty()
                || !launch.command.is_empty();
            if one_off { None } else { auto(profile) }
        }
        Birth::Ipc { profile, command } | Birth::Plugin { profile, command } => {
            if persistent_profile(config, profile) {
                Some(stem_session(config, profile))
            } else if command {
                None
            } else {
                auto(profile)
            }
        }
        Birth::NewWindow { profile } => {
            if persistent_profile(config, profile) {
                Some(stem_session(config, profile))
            } else {
                auto(profile)
            }
        }
        Birth::NewTabFromPlain { profile } => {
            persistent_profile(config, profile).then(|| stem_session(config, profile))
        }
        Birth::Restore => auto(None),
        Birth::RestoreOwn { session } => Some(crate::launch::SessionWindow {
            session: Some(session.to_owned()),
            new: false,
            auto: true,
            ..crate::launch::SessionWindow::default()
        }),
        Birth::Layout => auto(None),
        Birth::TabMove { from_session } => from_session.map(|auto| crate::launch::SessionWindow {
            auto,
            ..crate::launch::SessionWindow::default()
        }),
    }
}

/// Whether `profile` (else `default_profile`) is a user profile with
/// `persistent = true`.
fn persistent_profile(config: &Config, profile: Option<&str>) -> bool {
    profile
        .or(config.default_profile.as_deref())
        .and_then(|n| config.profile.get(n))
        .is_some_and(|p| p.persistent)
}

/// The stem of the name a new window's session gets with no profile named
/// (`default_profile`, else `session`): the session is called `stem-1`,
/// else the next free number. A tab that leaves its session for a window
/// of its own is named the same way.
#[must_use]
pub fn session_stem(config: &Config) -> String {
    let mut stem = stem_session(config, None).session.unwrap_or_default();
    stem.pop();
    stem
}

/// A new session of the local daemon, named after `profile` (else
/// `default_profile`, else `session`) and a counter: the trailing `-`
/// asks the connector for the first free name (spec 10.2).
fn stem_session(config: &Config, profile: Option<&str>) -> crate::launch::SessionWindow {
    let name = profile.or(config.default_profile.as_deref());
    let mut stem: String = name
        .unwrap_or("session")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    stem = stem.trim_matches('-').to_owned();
    if stem.is_empty() || stem.starts_with('.') {
        stem = "session".into();
    }
    stem.push('-');
    crate::launch::SessionWindow {
        host: None,
        session: Some(stem),
        new: true,
        ..crate::launch::SessionWindow::default()
    }
}

// ------------------------------------------------------------- askpass

/// What an SSH prompt asks (`session_transport::askpass::AskKind`, spec
/// 7.2), as the window shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskpassKind {
    /// A passphrase, password or PIN (`secret`), or a host-key question
    /// (`secret == false`: the answer is shown while typed).
    Text {
        /// Hide what is typed.
        secret: bool,
    },
    /// A yes/no question.
    Confirm,
    /// A notice (touch your security key).
    Notice,
}

/// One SSH prompt waiting for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskpassPrompt {
    /// Prompt id.
    pub id: u64,
    /// What `ssh` asks (untrusted; control characters removed).
    pub text: String,
    /// Kind.
    pub kind: AskpassKind,
}

#[derive(Default)]
struct AskpassQueue {
    next: u64,
    waiting: VecDeque<AskpassPrompt>,
    answers: std::collections::HashMap<u64, Sender<Option<String>>>,
    waker: Option<Arc<dyn Waker>>,
}

static ASKPASS: Mutex<Option<AskpassQueue>> = Mutex::new(None);

/// How long a prompt waits for the user before it counts as cancelled.
pub const ASKPASS_TIMEOUT: Duration = Duration::from_secs(300);

fn askpass_with<R>(f: impl FnOnce(&mut AskpassQueue) -> R) -> R {
    f(lock(&ASKPASS).get_or_insert_with(AskpassQueue::default))
}

/// The waker that tells the windows a prompt waits (the GUI executable's
/// connector sets it with each attachment).
pub fn set_askpass_waker(w: Arc<dyn Waker>) {
    askpass_with(|q| q.waker = Some(w));
}

/// Asks the user through the next window that wakes (spec 7.2: the GUI's
/// SSH prompts); blocks the caller (the askpass endpoint's thread) until
/// the user answers, cancels, or [`ASKPASS_TIMEOUT`] passes (`None`).
/// The answer goes back to `ssh` only; nothing here logs it.
pub fn askpass_ask(text: &str, kind: AskpassKind) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    let waker = askpass_with(|q| {
        q.next += 1;
        let id = q.next;
        q.waiting.push_back(AskpassPrompt {
            id,
            text: crate::notify::sanitize(text, 1024),
            kind,
        });
        q.answers.insert(id, tx);
        q.waker.clone()
    });
    if let Some(w) = waker {
        w.wake();
    }
    rx.recv_timeout(ASKPASS_TIMEOUT).ok().flatten()
}

/// The next prompt a window should show.
pub(crate) fn askpass_next() -> Option<AskpassPrompt> {
    askpass_with(|q| q.waiting.pop_front())
}

/// Answers prompt `id` (`None`: cancelled).
pub(crate) fn askpass_answer(id: u64, answer: Option<String>) {
    if let Some(tx) = askpass_with(|q| q.answers.remove(&id)) {
        let _ = tx.send(answer);
    }
}

/// The window request of an `OpenSession` from another launch (IPC
/// version 2; spec 8.3: `attach --window`, `new --window`), or of an
/// `OpenSessionNoted` (version 5), whose note the new window shows once:
/// the IPC checked only its length, so it is cleaned here
/// ([`crate::launch::clean_note`]) as the GUI's command line cleans it.
pub fn session_request(o: &crabitty_ipc::OpenSessionWindow) -> WindowRequest {
    WindowRequest {
        profile: o.profile.clone(),
        command: o.command.clone(),
        working_directory: o.working_directory.clone(),
        as_tab: false,
        activation_token: o.activation_token.clone(),
        session: Some(crate::launch::SessionWindow {
            host: o.host.clone(),
            session: o.session.clone(),
            new: o.new,
            tmux: o.tmux,
            read_only: o.read_only,
            independent: o.independent,
            note: o.note.as_deref().and_then(crate::launch::clean_note),
            ..crate::launch::SessionWindow::default()
        }),
        remote: None,
    }
}

/// The session window a launch opens instead of a local one, as
/// [`window_birth`] decides for [`Birth::Launch`]: its `--session`
/// options (spec 8.3), else a persistent profile's session (spec 10.2),
/// else with `[sessiond] default_persistent` an `auto` session, unless
/// `--config`, `-o` or `-e` was given.
///
/// A shell also calls this for a window it builds from a
/// [`WindowRequest`] (its `session` carried in `launch.session`): the
/// request was decided already, and a request without a session that is
/// still decided again here is decided the same way.
pub fn launch_session(launch: &LaunchOptions, config: &Config) -> Option<WindowRequest> {
    let session = window_birth(config, &Birth::Launch(launch))?;
    Some(WindowRequest {
        profile: launch.profile.clone(),
        command: launch.command.clone(),
        working_directory: launch.working_directory.clone(),
        as_tab: false,
        activation_token: None,
        session: Some(session),
        remote: None,
    })
}

#[cfg(test)]
mod via_tests {
    use super::*;
    use crate::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks, ViaMarks};

    fn via(marks: RemoteMarks, now: Instant) -> ViaPane {
        ViaPane::new(
            RemoteLaunch::new("web", RemoteEnv::Native, marks, None, None, None, "p.x.y").unwrap(),
            now,
        )
    }

    /// Broken, this shows one of the conditions of a fast failure enough
    /// on its own (a person who logs out at once, a host without marks
    /// asked for, a slow failure, a host that did mark) to offer a plain
    /// connection and tell the plugin that marks failed; or a host that
    /// is down, a refused key or a connection given up at the password
    /// prompt (ssh's own status 255, or a signal) taken for a host that
    /// did not accept the marks, so that the host would be set to connect
    /// without them for a reason that has nothing to do with them.
    #[test]
    fn a_fast_failure_needs_every_condition() {
        let t0 = Instant::now();
        let soon = t0 + Duration::from_millis(500);
        let v = via(RemoteMarks::Posix, t0);
        // The command on the host failed: not found, not allowed, refused.
        for code in [1, 126, 127] {
            assert!(v.fast_failure(soon, Some(code), None), "{code}");
        }
        assert!(
            !v.fast_failure(soon, Some(SSH_OWN_FAILURE), None),
            "ssh failed itself: nothing is known about the marks"
        );
        assert!(!v.fast_failure(soon, None, Some(2)), "given up with Ctrl+C");
        assert!(!v.fast_failure(soon, None, Some(9)), "a signal");
        assert!(!v.fast_failure(soon, Some(127), Some(15)), "a signal");
        assert!(!v.fast_failure(soon, Some(0), None), "status 0");
        assert!(!v.fast_failure(soon, None, None), "no status known");
        assert!(
            !v.fast_failure(t0 + FAST_FAILURE, Some(127), None),
            "too late"
        );
        assert!(!via(RemoteMarks::Plain, t0).fast_failure(soon, Some(127), None));
        let mut marked = via(RemoteMarks::PowerShell, t0);
        marked.mark_seen = true;
        assert!(!marked.fast_failure(soon, Some(127), None), "a mark came");
        assert_eq!(v.plain().marks, RemoteMarks::Plain);
        assert_eq!(v.plain().alias, "web");
    }

    /// Broken, this shows `injected` claimed before a mark came or for a
    /// launch without marks, the capture's choice not to keep unmarked
    /// panes ignored, or an unchanged mode told again.
    #[test]
    fn the_marks_mode_follows_the_launch_the_marks_and_the_capture() {
        let t0 = Instant::now();
        let mut v = via(RemoteMarks::Posix, t0);
        assert_eq!(v.changed(true), Some(ViaMarks::FallbackEnter));
        assert_eq!(v.changed(true), None, "told once");
        assert_eq!(v.changed(false), Some(ViaMarks::Plain));
        v.mark_seen = true;
        assert_eq!(v.changed(false), Some(ViaMarks::Injected));
        assert_eq!(v.via(true).marks, ViaMarks::Injected);
        let mut p = via(RemoteMarks::Plain, t0);
        p.mark_seen = true;
        assert_eq!(p.mode(true), ViaMarks::FallbackEnter);
        assert_eq!(p.mode(false), ViaMarks::Plain);
        // What the person reads names the action.
        let b = marks_refused_banner();
        assert!(b.starts_with(MARKS_REFUSED), "{b}");
        assert!(b.contains("connect without command marks"), "{b}");
    }

    /// Broken, this shows a connection taken over running (a live
    /// upgrade, a window that became a session) losing its marks mode, or
    /// its end soon after the take-over taken for a host that refused the
    /// marks (the person would be offered a plain connection for nothing).
    #[test]
    fn a_handed_connection_keeps_its_mode_and_never_fails_fast() {
        let t0 = Instant::now();
        let soon = t0 + Duration::from_millis(500);
        let launch = via(RemoteMarks::Posix, t0).launch;
        let marked = ViaPane::handed(launch.clone(), true, t0);
        assert_eq!(marked.mode(true), ViaMarks::Injected);
        assert!(!marked.fast_failure(soon, Some(127), None));
        let quiet = ViaPane::handed(launch, false, t0);
        assert_eq!(quiet.mode(true), ViaMarks::FallbackEnter);
        assert!(!quiet.fast_failure(soon, Some(127), None));
    }
}
