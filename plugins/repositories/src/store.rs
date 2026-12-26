//! The reading side as the screen sees it: one [`Store`] that reads
//! locations and repositories in the background, asks the other plugins,
//! fetches when the setting says so, and hands out immutable snapshots.
//! r10: scan fills this.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::{Activity, Details, NodeId, Snapshot};
use crate::settings::Settings;

/// Called from a background thread whenever a new snapshot, details or
/// activity is ready; the screen wakes its loop and asks again.
pub type Wake = Box<dyn Fn() + Send + Sync>;

/// The reading side. Dropping it ends every background thread and every
/// git, `gh` and product command it started.
pub struct Store {
    _private: (),
}

impl Store {
    /// Starts reading. Rows appear at once from the kept answers of an
    /// earlier run (the state folder), then are read again.
    pub fn start(settings: Settings, wake: Wake) -> Self {
        let _ = (settings, wake);
        todo!("r10: scan fills this")
    }

    /// The newest snapshot. Cheap; call it after every wake.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        todo!("r10: scan fills this")
    }

    /// New settings (the config file changed): locations are read again
    /// when `folders`, `depth` or `skip` differ.
    pub fn set_settings(&self, settings: Settings) {
        let _ = settings;
        todo!("r10: scan fills this")
    }

    /// The rows now on screen, by folder: they are read first and kept
    /// fresh most often.
    pub fn set_visible(&self, folders: &[PathBuf]) {
        let _ = folders;
        todo!("r10: scan fills this")
    }

    /// Whether the screen's pane has the keyboard: the 30 s question to
    /// the agents plugin is asked only then.
    pub fn set_focused(&self, focused: bool) {
        let _ = focused;
        todo!("r10: scan fills this")
    }

    /// Reads everything again and asks the other plugins again (`R`).
    /// Also lets a fetch that needed the person be tried again.
    pub fn read_all_again(&self) {
        todo!("r10: scan fills this")
    }

    /// Reads a repository whose config is not plain, once (`t`), or
    /// trusts it until its config changes (`T`, `always`).
    pub fn read_not_plain(&self, folder: &Path, always: bool) {
        let _ = (folder, always);
        todo!("r10: scan fills this")
    }

    /// Asks for the detail side of a row; the answer comes with a wake.
    /// Asking again for the same row within its keep time costs nothing.
    pub fn want_details(&self, node: NodeId) {
        let _ = node;
        todo!("r10: scan fills this")
    }

    /// The details asked for last, as far as they are read.
    pub fn details(&self) -> Option<Arc<Details>> {
        todo!("r10: scan fills this")
    }

    /// Asks for the activity page of a row and everything below it
    /// (`None`: everything).
    pub fn want_activity(&self, scope: Option<&Path>, everybody: bool) {
        let _ = (scope, everybody);
        todo!("r10: scan fills this")
    }

    /// The activity asked for last, as far as it is read.
    pub fn activity(&self) -> Option<Arc<Activity>> {
        todo!("r10: scan fills this")
    }
}
