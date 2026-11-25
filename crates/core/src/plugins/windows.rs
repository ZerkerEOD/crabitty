//! Windows as plugins see them (plugin API 1.2): the snapshot of a window,
//! window events, and the calls a plugin's host files for the UI thread.
//!
//! A snapshot carries what a window is and where it is, never a title or a
//! folder: those belong to panes and need another capability. Every call
//! here was checked by the plugin host (capability, limits, the shape of
//! each argument) before it was filed; the shell checks again what only it
//! can know (whether a window exists, whether a folder is there).

use std::path::PathBuf;

use crate::layout::{PaneId, WindowId};

/// How a window is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowShown {
    /// Neither maximized nor full screen.
    #[default]
    Normal,
    /// Maximized.
    Maximized,
    /// Full screen.
    Fullscreen,
}

/// One window of the process as plugin threads see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSnapshot {
    /// The window.
    pub id: WindowId,
    /// It shows a session of a session daemon.
    pub session: bool,
    /// The window's name (never a title).
    pub name: String,
    /// Number of tabs.
    pub tabs: u32,
    /// Its panes, in tab order.
    pub panes: Vec<PaneId>,
    /// Columns of the window's cell area.
    pub columns: u32,
    /// Rows of the window's cell area.
    pub rows: u32,
    /// Normal, maximized or full screen.
    pub state: WindowShown,
    /// The monitor's connector name, when the shell recorded one.
    pub monitor: Option<String>,
    /// The workspace's name, when the shell recorded one.
    pub workspace: Option<String>,
    /// The window has the keyboard focus.
    pub focused: bool,
}

/// Something happened to a window (the plugin host turns these into the
/// events of plugins that may see windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowEvent {
    /// A window opened.
    Opened(WindowId),
    /// A window closed.
    Closed(WindowId),
    /// Something a [`WindowSnapshot`] tells changed.
    Changed(WindowId),
    /// A window got the keyboard focus.
    Focused(WindowId),
    /// Windows of the last run can be brought back (how many).
    RestoreAvailable(u32),
}

/// A set of the parts of a placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parts(pub u8);

impl Parts {
    /// The workspace.
    pub const WORKSPACE: u8 = 1;
    /// The monitor.
    pub const MONITOR: u8 = 1 << 1;
    /// Normal, maximized or full screen.
    pub const STATE: u8 = 1 << 2;
    /// The size in cells.
    pub const SIZE: u8 = 1 << 3;
    /// Floating or tiled.
    pub const FLOATING: u8 = 1 << 4;
    /// The position.
    pub const POSITION: u8 = 1 << 5;
    /// Every part.
    pub const ALL: u8 = (1 << 6) - 1;

    /// Whether `part` is in the set.
    #[must_use]
    pub const fn has(self, part: u8) -> bool {
        self.0 & part != 0
    }

    /// The set with `part` when `on`.
    #[must_use]
    pub const fn with(self, part: u8, on: bool) -> Self {
        if on { Self(self.0 | part) } else { self }
    }
}

/// Where a plugin wants a window. `None` leaves a part as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowWant {
    /// A workspace by name or number (a checked place name).
    pub workspace: Option<String>,
    /// A monitor by connector name (a checked place name).
    pub monitor: Option<String>,
    /// Normal, maximized or full screen.
    pub state: Option<WindowShown>,
    /// Columns and rows, at least 2 by 1.
    pub size: Option<(u16, u16)>,
    /// Floating or tiled.
    pub floating: Option<bool>,
    /// The position of a floating window.
    pub position: Option<(i32, i32)>,
}

impl WindowWant {
    /// The parts this asks for.
    #[must_use]
    pub const fn asked(&self) -> Parts {
        Parts(0)
            .with(Parts::WORKSPACE, self.workspace.is_some())
            .with(Parts::MONITOR, self.monitor.is_some())
            .with(Parts::STATE, self.state.is_some())
            .with(Parts::SIZE, self.size.is_some())
            .with(Parts::FLOATING, self.floating.is_some())
            .with(Parts::POSITION, self.position.is_some())
    }
}

/// What the desktop lets the application do with a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaceSupport {
    /// The desktop's name, or empty.
    pub desktop: String,
    /// Parts a snapshot can tell.
    pub read: Parts,
    /// Parts a window can get before it is shown.
    pub before_show: Parts,
    /// Parts a window on screen can get.
    pub after_show: Parts,
    /// One sentence for the user, or empty.
    pub note: String,
}

/// A call about windows a plugin made, for the UI thread. The plugin host
/// checked the capability, the limits and every argument before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowCall {
    /// Open a window. The answer is [`WindowAnswer::Opened`].
    Open {
        /// A profile by name.
        profile: Option<String>,
        /// A program and its arguments (the host checked `pane.open` for
        /// it); empty: the profile's program.
        argv: Vec<String>,
        /// Show this session of the local session daemon instead. Never
        /// one on another machine and never a tmux session.
        session: Option<String>,
        /// The folder the program starts in (absolute).
        cwd: Option<PathBuf>,
        /// Where it should be.
        want: WindowWant,
    },
    /// Move or resize a window of this process.
    Place {
        /// The window.
        window: WindowId,
        /// Where it should be.
        want: WindowWant,
    },
    /// What the desktop lets the application do.
    Support,
    /// How many windows of the last run can be brought back.
    RestorePending,
    /// Bring back the windows of the last run.
    Restore,
    /// Open a layout of the user. The host made the path from a checked
    /// layout name (never from a path a plugin gave) and hashed the bytes
    /// the user was asked about; the shell admits the file as it admits
    /// one from the command line, which refuses other bytes.
    ApplyLayout {
        /// The file in the user's layouts folder.
        path: PathBuf,
        /// The SHA-256 of the bytes that were read.
        file_hash: [u8; 32],
    },
    /// The open windows as the text of a layout file that starts no
    /// program. The answer is [`WindowAnswer::LayoutText`].
    LayoutText,
}

/// The answer to a [`WindowCall`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAnswer {
    /// A window opened.
    Opened {
        /// The window.
        window: WindowId,
        /// Its first pane.
        pane: PaneId,
        /// The parts of the wanted place the window got.
        placed: Parts,
    },
    /// The parts of a placement that were done.
    Placed(Parts),
    /// What the desktop lets the application do.
    Support(PlaceSupport),
    /// A number of windows.
    Count(u32),
    /// The text of a layout file.
    LayoutText(String),
}

/// Why a [`WindowCall`] failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowError {
    /// An argument does not hold (what was wrong).
    Invalid(String),
    /// The window is gone.
    Gone,
    /// The user said no, or did not answer.
    Cancelled,
    /// Not possible on this desktop or in this build (why).
    Unsupported(String),
    /// Anything else.
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asked_parts() {
        let w = WindowWant {
            workspace: Some("2".into()),
            size: Some((80, 24)),
            ..WindowWant::default()
        };
        let p = w.asked();
        assert!(p.has(Parts::WORKSPACE) && p.has(Parts::SIZE));
        assert!(!p.has(Parts::MONITOR) && !p.has(Parts::STATE));
        assert!(!p.has(Parts::FLOATING) && !p.has(Parts::POSITION));
        assert_eq!(WindowWant::default().asked(), Parts(0));
    }
}
