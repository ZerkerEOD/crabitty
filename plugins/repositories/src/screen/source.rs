//! Where the screen's data comes from: the reading side behind a small
//! trait, so that a test can hold snapshots it made by hand.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::{Activity, Details, Shared};
use crate::settings::Settings;
use crate::store::Store;

/// The reading side as the screen's loop uses it; every method is the one
/// of [`Store`] with the same name.
pub trait Source {
    /// The newest snapshot.
    fn snapshot(&self) -> Shared;
    /// New settings.
    fn set_settings(&self, settings: Settings);
    /// The rows on screen, by folder.
    fn set_visible(&self, folders: &[PathBuf]);
    /// Whether the pane has the keyboard.
    fn set_focused(&self, focused: bool);
    /// Reads everything again.
    fn read_all_again(&self);
    /// Reads a repository that has settings of its own.
    fn read_not_plain(&self, folder: &Path, always: bool);
    /// Asks for the detail side of the row in this folder.
    fn want_details(&self, folder: &Path);
    /// The details asked for last.
    fn details(&self) -> Option<Arc<Details>>;
    /// Asks for the activity page.
    fn want_activity(&self, scope: Option<&Path>, everybody: bool);
    /// The activity asked for last.
    fn activity(&self) -> Option<Arc<Activity>>;
}

impl Source for Store {
    fn snapshot(&self) -> Shared {
        Store::snapshot(self)
    }
    fn set_settings(&self, settings: Settings) {
        Store::set_settings(self, settings);
    }
    fn set_visible(&self, folders: &[PathBuf]) {
        Store::set_visible(self, folders);
    }
    fn set_focused(&self, focused: bool) {
        Store::set_focused(self, focused);
    }
    fn read_all_again(&self) {
        Store::read_all_again(self);
    }
    fn read_not_plain(&self, folder: &Path, always: bool) {
        Store::read_not_plain(self, folder, always);
    }
    fn want_details(&self, folder: &Path) {
        Store::want_details(self, folder);
    }
    fn details(&self) -> Option<Arc<Details>> {
        Store::details(self)
    }
    fn want_activity(&self, scope: Option<&Path>, everybody: bool) {
        Store::want_activity(self, scope, everybody);
    }
    fn activity(&self) -> Option<Arc<Activity>> {
        Store::activity(self)
    }
}
