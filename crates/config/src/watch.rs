//! Hot reload: watch, debounce, parse, validate, diff, dispatch (spec 5.4).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{EventKind, RecursiveMode, Watcher as _};

use crate::{Change, Config, Diagnostic, Sources, diff, load};

/// Quiet period after the last file event before reloading. Our choice:
/// editors write a file in several steps (truncate, write, rename) within
/// a few milliseconds; 100 ms covers that without a noticeable delay.
pub const DEBOUNCE: Duration = Duration::from_millis(100);

/// The outcome of one reload.
#[derive(Clone, Debug, PartialEq)]
pub enum ReloadEvent {
    /// The new snapshot is in force.
    Applied {
        /// The new configuration.
        config: Box<Config>,
        /// What changed. Empty only when the load has warnings to show (a
        /// new unknown key) or when it follows a [`ReloadEvent::Rejected`]
        /// (so the error banner clears); a save that changes nothing and
        /// says nothing sends no event.
        changes: Vec<Change>,
        /// Warnings to show.
        warnings: Vec<Diagnostic>,
    },
    /// The files are invalid; the previous snapshot stays in force.
    Rejected {
        /// The errors (and warnings) to show.
        diagnostics: Vec<Diagnostic>,
    },
}

/// Watcher failures.
#[derive(Debug)]
#[non_exhaustive]
pub enum WatchError {
    /// Not implemented yet (Phase 2 skeleton).
    Unimplemented,
    /// The platform watcher could not start.
    Backend(String),
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented => f.write_str("config watching is not implemented yet"),
            Self::Backend(msg) => write!(f, "cannot watch the config directory: {msg}"),
        }
    }
}

impl std::error::Error for WatchError {}

enum Msg {
    Fs(notify::Result<notify::Event>),
    /// The system appearance changed (daily-driver spec 9.2).
    PrefersDark(Option<bool>),
    /// The command-line layer changed (a runtime `set_theme`).
    Overrides(Vec<String>),
    Stop,
}

/// A running watcher on its own thread. Dropping it stops the thread (and
/// waits for it, so `on_event` is never called after the drop).
pub struct Watcher {
    stop: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Watcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watcher")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl Watcher {
    /// Watches `sources` starting from `current` (the snapshot in force).
    /// After each debounced burst of events it reloads and calls `on_event`
    /// from the watcher thread; the callback forwards the event to the UI
    /// thread (a channel plus the shell's waker).
    ///
    /// Each source's directory is watched, not the file, so saves by
    /// rename and delete-then-recreate are seen. A directory that does not
    /// exist yet is covered by watching its nearest existing ancestor until
    /// it appears. Only events naming a source file (or a directory on the
    /// way to one), the user theme directory or a theme file in it
    /// (daily-driver spec 9.6) trigger a reload; swap and backup files do
    /// not.
    pub fn spawn(
        sources: Sources,
        current: Config,
        on_event: Box<dyn FnMut(ReloadEvent) + Send>,
    ) -> Result<Self, WatchError> {
        let (tx, rx) = mpsc::channel();
        let fs_tx = tx.clone();
        let backend = notify::recommended_watcher(move |res| {
            let _ = fs_tx.send(Msg::Fs(res));
        })
        .map_err(|e| WatchError::Backend(e.to_string()))?;
        let mut worker = Worker {
            backend,
            watched: BTreeSet::new(),
            sources,
            current,
            on_event,
            last_rejected: false,
        };
        worker.rewatch().map_err(WatchError::Backend)?;
        let thread = std::thread::Builder::new()
            .name("config-watch".into())
            .spawn(move || worker.run(&rx))
            .map_err(|e| WatchError::Backend(e.to_string()))?;
        Ok(Self {
            stop: tx,
            thread: Some(thread),
        })
    }
}

impl Watcher {
    /// The system appearance changed (the portal's `color-scheme` or
    /// Windows' `AppsUseLightTheme`, daily-driver spec 9.5): reloads like a
    /// file change when the value differs from the current one. The
    /// shells call this; it does not block.
    pub fn set_prefers_dark(&self, prefers_dark: Option<bool>) {
        let _ = self.stop.send(Msg::PrefersDark(prefers_dark));
    }

    /// Replaces the `key.path=value` override layer ([`Sources::overrides`])
    /// and reloads at once when it differs (the core's runtime `set_theme`
    /// adds `theme = "NAME"` there, so the choice survives later reloads of
    /// the files). Does not block.
    pub fn set_overrides(&self, overrides: Vec<String>) {
        let _ = self.stop.send(Msg::Overrides(overrides));
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Worker {
    backend: notify::RecommendedWatcher,
    watched: BTreeSet<PathBuf>,
    sources: Sources,
    current: Config,
    on_event: Box<dyn FnMut(ReloadEvent) + Send>,
    last_rejected: bool,
}

impl Worker {
    fn run(mut self, rx: &Receiver<Msg>) {
        loop {
            // Wait for the first relevant event.
            match rx.recv() {
                Ok(Msg::Fs(ev)) if self.relevant(&ev) => {}
                Ok(Msg::Fs(_)) => continue,
                Ok(Msg::PrefersDark(v)) => {
                    // Not a burst of file events: reload at once.
                    if v != self.sources.prefers_dark {
                        self.sources.prefers_dark = v;
                        self.reload();
                    }
                    continue;
                }
                Ok(Msg::Overrides(v)) => {
                    if v != self.sources.overrides {
                        self.sources.overrides = v;
                        self.reload();
                    }
                    continue;
                }
                Ok(Msg::Stop) | Err(_) => return,
            }
            // Debounce: reload once the directory has been quiet for
            // DEBOUNCE.
            let mut deadline = Instant::now() + DEBOUNCE;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(Msg::Fs(ev)) => {
                        if self.relevant(&ev) {
                            deadline = Instant::now() + DEBOUNCE;
                        }
                    }
                    // Taken into the reload that follows.
                    Ok(Msg::PrefersDark(v)) => self.sources.prefers_dark = v,
                    Ok(Msg::Overrides(v)) => self.sources.overrides = v,
                    Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => break,
                }
            }
            // Directories may have appeared or been replaced; the reload
            // below reads whatever is there now, so nothing written between
            // the events and the new watches is lost.
            let _ = self.rewatch();
            self.reload();
        }
    }

    /// The paths to watch: each source's parent, or its nearest existing
    /// ancestor while the parent does not exist (on macOS the files too).
    fn wanted(&self) -> BTreeSet<PathBuf> {
        let mut dirs: BTreeSet<PathBuf> = self
            .sources
            .files()
            .iter()
            .filter_map(|f| f.ancestors().skip(1).find(|d| d.is_dir()))
            .map(Path::to_path_buf)
            .collect();
        // The user theme directory (spec 9.6) once it exists; until then
        // its parent, the user file's directory, is watched above and its
        // creation is a relevant event.
        if let Some(d) = self.sources.theme_dir().filter(|d| d.is_dir()) {
            dirs.insert(d);
        }
        // macOS's kqueue reports a change of a folder's entries (a file
        // made, removed or renamed) but not a write to a file already in
        // it, so the files themselves are watched there as well: each
        // source that exists and each theme file. A file replaced by a
        // rename gets a new watch at the rewatch after its event.
        if cfg!(target_os = "macos") {
            dirs.extend(self.sources.files().into_iter().filter(|f| f.is_file()));
            dirs.extend(self.sources.theme_files());
        }
        dirs
    }

    /// Re-arms every watch. Re-adding existing ones too: a watched
    /// directory that was deleted and recreated has a dead watch.
    fn rewatch(&mut self) -> Result<(), String> {
        for d in std::mem::take(&mut self.watched) {
            let _ = self.backend.unwatch(&d);
        }
        let mut first_error = None;
        for d in self.wanted() {
            match self.backend.watch(&d, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched.insert(d);
                }
                Err(e) => {
                    first_error.get_or_insert_with(|| format!("{}: {e}", d.display()));
                }
            }
        }
        match first_error {
            Some(e) if self.watched.is_empty() => Err(e),
            _ => Ok(()),
        }
    }

    /// Whether an event can affect the config: it names a source file, a
    /// directory on the path to one, the theme directory or a theme file,
    /// or it carries no path (overflow, rescan, backend error).
    fn relevant(&self, ev: &notify::Result<notify::Event>) -> bool {
        let Ok(ev) = ev else { return true };
        // Our own reads (open/close without write) must not loop.
        if matches!(ev.kind, EventKind::Access(_)) {
            return false;
        }
        if ev.paths.is_empty() || ev.need_rescan() {
            return true;
        }
        let files = self.sources.files();
        let names: Vec<OsString> = files
            .iter()
            .filter_map(|f| f.file_name().map(OsString::from))
            .collect();
        ev.paths.iter().any(|p| {
            p.file_name().is_some_and(|n| names.iter().any(|m| m == n))
                || files.iter().any(|f| f != p && f.starts_with(p))
                || self.sources.is_theme_path(p)
        })
    }

    fn reload(&mut self) {
        match load(&self.sources) {
            Ok(loaded) => {
                let changes = diff(&self.current, &loaded.config);
                let send = !changes.is_empty() || !loaded.warnings.is_empty() || self.last_rejected;
                self.last_rejected = false;
                self.current = loaded.config.clone();
                if send {
                    (self.on_event)(ReloadEvent::Applied {
                        config: Box::new(loaded.config),
                        changes,
                        warnings: loaded.warnings,
                    });
                }
            }
            Err(rejected) => {
                self.last_rejected = true;
                (self.on_event)(ReloadEvent::Rejected {
                    diagnostics: rejected.diagnostics,
                });
            }
        }
    }
}
