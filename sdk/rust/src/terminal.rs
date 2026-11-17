//! Panes: listing, reading, writing and opening them (WIT interface
//! `terminal`, spec 6.4). Everything from a pane (titles, directories,
//! text) is program-supplied and untrusted.

use crate::error::{Result, r};
use crate::generated::hermitty::plugin::terminal as wit;
use crate::types::{PaneId, WindowId};

pub use wit::{PaneInfo, Placement, SendMode};

/// Every open pane, in window, tab and split order.
/// Capability: `terminal.info`.
pub fn list_panes() -> Result<Vec<PaneInfo>> {
    r(wit::list_panes())
}

/// One pane. Capability: `terminal.info`.
pub fn pane(id: PaneId) -> Result<PaneInfo> {
    r(wit::pane(id))
}

/// The focused pane, if any. Capability: `terminal.info`.
pub fn focused_pane() -> Result<Option<PaneInfo>> {
    Ok(list_panes()?.into_iter().find(|p| p.focused))
}

/// The text of `count` rows of a pane, starting `start` rows above the
/// bottom of the screen (0 = the last screen row). Wrapped rows are
/// joined; at most 1000 rows and 1 MiB per call.
/// Capability: `scrollback.read` (high risk).
pub fn read_rows(pane: PaneId, start: u32, count: u32) -> Result<Vec<String>> {
    r(wit::read_rows(pane, start, count))
}

/// Writes text to a pane's program (at most 64 KiB). Capability:
/// `pty.write` (panes this plugin opened) or `pty.write:any` (high risk).
pub fn send_text(pane: PaneId, text: &str, mode: SendMode) -> Result<()> {
    r(wit::send_text(pane, text, mode))
}

/// Focuses a pane. Capability: `terminal.info`.
pub fn focus(pane: PaneId) -> Result<()> {
    r(wit::focus(pane))
}

/// A pane to open.
///
/// ```ignore
/// let pane = terminal::Open::argv(["ssh", "--", "web1"]).placement(Placement::SplitRight).open()?;
/// ```
#[derive(Clone, Debug)]
#[must_use = "call .open()"]
pub struct Open(wit::OpenRequest);

impl Open {
    fn empty() -> wit::OpenRequest {
        wit::OpenRequest {
            profile: None,
            argv: None,
            cwd: None,
            placement: Placement::NewTab,
            window: None,
        }
    }
    /// Opens a profile (a user profile, a detected one or one this plugin
    /// contributed). Capability: `pane.open`.
    pub fn profile(name: impl Into<String>) -> Self {
        let mut o = Self::empty();
        o.profile = Some(name.into());
        Self(o)
    }
    /// Runs a program directly, never through a shell. Capability:
    /// `pane.open:<basename of the executable>`.
    pub fn argv<S: Into<String>>(argv: impl IntoIterator<Item = S>) -> Self {
        let mut o = Self::empty();
        o.argv = Some(argv.into_iter().map(Into::into).collect());
        Self(o)
    }
    /// An absolute starting directory.
    pub fn cwd(mut self, dir: impl Into<String>) -> Self {
        self.0.cwd = Some(dir.into());
        self
    }
    /// Where the pane goes (default: a new tab).
    pub fn placement(mut self, p: Placement) -> Self {
        self.0.placement = p;
        self
    }
    /// The target window (default: the most recently focused one).
    pub fn window(mut self, w: WindowId) -> Self {
        self.0.window = Some(w);
        self
    }
    /// Opens it and returns the new pane.
    pub fn open(&self) -> Result<PaneId> {
        r(wit::open(&self.0))
    }
}
