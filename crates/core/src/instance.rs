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

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use hermitty_config::{Config, ReloadEvent, Sources};

use crate::layout::{PaneId, TabId, WindowId};
use crate::pane::lock;
use crate::{Waker, cache, trace};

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
    pub size: hermitty_pty::WinSize,
}

/// Starts a pane for a [`PaneRequest`] (`TerminalWindow::set_pane_spawner`).
pub type PaneSpawner = Box<dyn FnMut(&PaneRequest) -> Result<crate::Pane, crate::CoreError>>;

/// The windows of this process, most recently focused last, plus the
/// per-process services.
#[derive(Clone, Debug, Default)]
pub struct Instance {
    windows: Vec<WindowId>,
    config: ConfigService,
    commands: Arc<CommandLog>,
    limiter: crate::notify::RateLimiter,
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

    /// A window got focus.
    pub fn focused(&mut self, id: WindowId) {
        if let Some(i) = self.windows.iter().position(|w| *w == id) {
            let w = self.windows.remove(i);
            self.windows.push(w);
        }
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
        self.config.start(info, config, faces, waker)
    }

    /// Reload events since the last call, in order. The shell hands each
    /// one to every window's `config_reloaded`.
    pub fn take_reloads(&self) -> Vec<ReloadEvent> {
        self.config.take()
    }

    /// The command log shared by every window of the process.
    pub fn command_log(&self) -> Arc<CommandLog> {
        self.commands.clone()
    }

    /// The process's notification rate limiter (spec section 11.3).
    pub fn limiter_mut(&mut self) -> &mut crate::notify::RateLimiter {
        &mut self.limiter
    }

    /// Stops the watcher (process exit).
    pub fn shutdown(&mut self) {
        self.config.stop();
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
    watcher: Option<hermitty_config::Watcher>,
    channel: Option<(Sender<ReloadEvent>, Receiver<ReloadEvent>)>,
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
        if std::mem::replace(&mut lock(&self.inner).started, true) {
            return Ok(());
        }
        let tx = self.sender();
        let w = waker.clone();
        let watch_tx = tx.clone();
        let result = match hermitty_config::Watcher::spawn(
            info.sources.clone(),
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
            .spawn(move || verify_and_store(info, current, faces, &tx, waker.as_ref()));
        result
    }

    /// Queued events, in order.
    pub fn take(&self) -> Vec<ReloadEvent> {
        let i = lock(&self.inner);
        let Some((_, rx)) = &i.channel else {
            return Vec::new();
        };
        rx.try_iter().collect()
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
fn verify_and_store(
    info: StartupInfo,
    current: Config,
    faces: [Option<cache::CachedFace>; 4],
    tx: &Sender<ReloadEvent>,
    waker: &dyn Waker,
) {
    let fingerprint = info.sources.fingerprint();
    match hermitty_config::load(&info.sources) {
        Ok(loaded) => {
            let same = loaded.config == current;
            if !same {
                let changes = hermitty_config::diff(&current, &loaded.config);
                let _ = tx.send(ReloadEvent::Applied {
                    config: Box::new(loaded.config.clone()),
                    changes,
                    warnings: Vec::new(),
                });
                waker.wake();
            }
            if !(same && info.from_cache)
                && let Some(path) = &info.cache_path
            {
                let _ = cache::store(
                    path,
                    &cache::StartupCache::new(fingerprint, loaded.config, faces),
                );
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
}

/// An entry of the [`CommandLog`].
#[derive(Clone, Debug, PartialEq, Eq)]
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
    queue: VecDeque<CommandEvent>,
    missed: u64,
}

impl LogInner {
    fn flush_gap(&mut self) {
        if self.missed > 0 && self.queue.len() < MAX_COMMAND_EVENTS {
            self.queue.push_back(CommandEvent::Gap {
                missed: std::mem::take(&mut self.missed),
            });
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
        i.attached = true;
        i.flush_gap();
    }

    /// The subscriber left: records are counted only.
    pub fn detach(&self) {
        let mut i = lock(&self.inner);
        i.attached = false;
        i.missed += i.queue.len() as u64;
        i.queue.clear();
    }

    /// Whether a subscriber is attached.
    pub fn is_attached(&self) -> bool {
        lock(&self.inner).attached
    }

    /// Adds a record (or counts it as missed).
    pub fn push(&self, record: CommandRecord) {
        let mut i = lock(&self.inner);
        if !i.attached {
            i.missed += 1;
            return;
        }
        i.flush_gap();
        if i.missed > 0 || i.queue.len() >= MAX_COMMAND_EVENTS {
            i.missed += 1;
            return;
        }
        i.queue.push_back(CommandEvent::Finished(record));
    }

    /// Everything queued, oldest first.
    pub fn drain(&self) -> Vec<CommandEvent> {
        let mut i = lock(&self.inner);
        let out: Vec<_> = i.queue.drain(..).collect();
        if i.attached {
            i.flush_gap();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }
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
}
