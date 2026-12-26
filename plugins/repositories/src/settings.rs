//! The plugin's settings as the screen uses them, read from the person's
//! config file with the manifest's defaults. r10: scan fills this.

use std::path::PathBuf;

/// Where Enter and the open keys put things.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenIn {
    /// A new tab.
    #[default]
    Tab,
    /// A split beside the screen's pane.
    Split,
    /// A new window.
    Window,
    /// In the screen's own pane; the screen comes back afterwards.
    Here,
}

/// The settings (internal spec section 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The locations: absolute, `~` expanded, no duplicates, at most 64.
    pub folders: Vec<PathBuf>,
    /// Folder levels read below a location (1 to 8).
    pub depth: u8,
    /// Folder names never entered.
    pub skip: Vec<String>,
    /// The editor's command line; empty means "work it out".
    pub editor: Vec<String>,
    /// Extra programs, one command line each.
    pub open_with: Vec<Vec<String>>,
    /// Where things open.
    pub open_in: OpenIn,
    /// Fetch in the background while the screen is open.
    pub fetch: bool,
    /// Least minutes between two fetches of one repository (5 to 1440).
    pub fetch_minutes: u32,
    /// Read pull requests and CI through `gh` when details open.
    pub github: bool,
    /// Whether the agents plugin is switched on in the config.
    pub agents_on: bool,
    /// Whether the audit log is switched on in the config.
    pub history_on: bool,
}

/// Why the list of locations could not be edited; each is shown as one
/// plain sentence with the line to add by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// The config file is a link or not a regular file.
    NotRegularFile(PathBuf),
    /// `local.toml` sets `folders`, so the edit would have no effect.
    LocalOverrides(PathBuf),
    /// The config file does not load: its first error.
    DoesNotLoad(String),
    /// It kept changing under the edit (5 tries).
    KeptChanging,
    /// The list is full (64) or the path is not usable: why.
    Refused(String),
    /// Reading or writing failed.
    Io(String),
}

impl Settings {
    /// Loads from the person's config (`Sources::platform_default`) with
    /// the manifest's defaults. Never fails: a config that does not load
    /// gives the defaults and one note.
    pub fn load() -> (Self, Vec<String>) {
        todo!("r10: scan fills this")
    }
}

/// Adds a location to `folders` in the person's config file: read, change
/// one entry, write with the stamp, again when the file changed.
pub fn add_folder(folder: &std::path::Path) -> Result<(), EditError> {
    let _ = folder;
    todo!("r10: scan fills this")
}

/// Removes a location the same way.
pub fn remove_folder(folder: &std::path::Path) -> Result<(), EditError> {
    let _ = folder;
    todo!("r10: scan fills this")
}

/// Calls `changed` (from another thread) whenever the config file changed
/// and loads again. Keep the returned value alive.
pub fn watch(changed: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    let _ = changed;
    todo!("r10: scan fills this")
}
