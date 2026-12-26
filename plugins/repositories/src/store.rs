//! The reading side as the screen sees it: one [`Store`] that reads
//! locations and repositories in the background, asks the other plugins,
//! fetches when the setting says so, and hands out immutable snapshots.
//!
//! What is known is in one place behind one lock, held only to
//! look and to put answers in, never while a folder is read or a program
//! runs. The threads wait on one bell. The screen's own
//! calls take the finished answers from places of their own.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::model::{Activity, Details, NodeId, Snapshot};
use crate::scan::paths;
use crate::settings::Settings;

#[path = "activity.rs"]
pub mod activity;
#[path = "fetch.rs"]
pub mod fetch;
#[path = "github.rs"]
pub mod github;
#[path = "keep.rs"]
pub mod keep;
#[path = "read/outside.rs"]
pub mod outside;
#[path = "read/state.rs"]
mod state;
#[path = "read/threads.rs"]
mod threads;

pub use outside::Parts;
use threads::Shared;

/// Called from a background thread whenever a new snapshot, details or
/// activity is ready; the screen wakes its loop and asks again.
pub type Wake = Box<dyn Fn() + Send + Sync>;

/// How long a closing store waits for its threads. One that waits for git
/// goes on for at most git's own time limit and changes nothing any more.
const LEAVE: Duration = Duration::from_millis(500);

/// The reading side. Dropping it ends every background thread and every
/// `gh` and product command it started; a git command that is running ends
/// by its own limit.
pub struct Store {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    publisher: Option<JoinHandle<()>>,
}

impl Store {
    /// Starts reading. Rows appear at once from the kept answers of an
    /// earlier run (the state folder), then are read again.
    pub fn start(settings: Settings, wake: Wake) -> Self {
        Self::start_with(settings, wake, Parts::system())
    }

    /// [`start`](Self::start) with everything outside this program given:
    /// git, the other programs, the folders and the clock's pace.
    pub fn start_with(settings: Settings, wake: Wake, parts: Parts) -> Self {
        let shared = Arc::new(Shared::new(settings, wake, parts));
        let mut threads = Vec::new();
        let spawn = |name: &str, body: fn(&Shared)| {
            let s = shared.clone();
            // A thread the system does not give leaves its part unread;
            // the screen goes on with the others.
            std::thread::Builder::new()
                .name(name.to_owned())
                .spawn(move || body(&s))
                .ok()
        };
        let publisher = spawn("rows", Shared::publish);
        for _ in 0..shared.parts.workers.max(1) {
            threads.extend(spawn("read", Shared::read_repositories));
        }
        threads.extend(spawn("folders", Shared::read_folders));
        threads.extend(spawn("stamps", Shared::watch_stamps));
        threads.extend(spawn("agents", Shared::ask_agents));
        threads.extend(spawn("history", Shared::ask_history));
        threads.extend(spawn("details", Shared::read_details));
        threads.extend(spawn("fetch", Shared::fetch));
        threads.extend(spawn("activity", Shared::read_activity));
        Self {
            shared,
            threads,
            publisher,
        }
    }

    /// The newest snapshot. Cheap; call it after every wake.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snapshot()
    }

    /// New settings (the config file changed): locations are read again
    /// when `folders`, `depth` or `skip` differ.
    pub fn set_settings(&self, settings: Settings) {
        self.shared.change(|s, g| s.set_settings(settings, g));
    }

    /// The rows now on screen, by folder: they are read first and kept
    /// fresh most often.
    pub fn set_visible(&self, folders: &[PathBuf]) {
        let keys = folders.iter().map(|f| paths::key(f)).collect();
        self.shared.change(|s, _| s.set_visible(keys));
    }

    /// Whether the screen's pane has the keyboard: the 30 s question to
    /// the agents plugin is asked only then.
    pub fn set_focused(&self, focused: bool) {
        self.shared.change(|s, _| s.focused = focused);
    }

    /// Reads everything again and asks the other plugins again (`R`).
    /// Also lets a fetch that needed the person be tried again.
    pub fn read_all_again(&self) {
        self.shared.change(state::State::read_all_again);
    }

    /// Reads a repository whose config is not plain, once (`t`), or
    /// trusts it until its config changes (`T`, `always`).
    pub fn read_not_plain(&self, folder: &Path, always: bool) {
        self.shared.change(|s, _| s.permit(folder, always));
    }

    /// Asks for the detail side of a row; the answer comes with a wake.
    /// Asking again for the same row within its keep time costs nothing.
    pub fn want_details(&self, node: NodeId) {
        let path = self
            .snapshot()
            .nodes
            .get(node as usize)
            .map(|n| n.path.clone());
        if let Some(path) = path {
            self.shared.want_details(&path);
        }
    }

    /// The details asked for last, as far as they are read.
    pub fn details(&self) -> Option<Arc<Details>> {
        self.shared
            .details
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Asks for the activity page of a row and everything below it
    /// (`None`: everything).
    pub fn want_activity(&self, scope: Option<&Path>, everybody: bool) {
        self.shared.want_activity(scope, everybody);
    }

    /// The activity asked for last, as far as it is read.
    pub fn activity(&self) -> Option<Arc<Activity>> {
        self.shared
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shared
            .change(|_, g| g.gone.store(true, Ordering::Relaxed));
        // It writes the kept answers last.
        if let Some(p) = self.publisher.take() {
            let _ = p.join();
        }
        let until = Instant::now() + LEAVE;
        for t in self.threads.drain(..) {
            while !t.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
#[path = "read/store_tests.rs"]
mod tests;
