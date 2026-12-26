//! The in-terminal session client (`docs/specs/remote-sessions.md` 9).
//!
//! A compositor, never a pass-through (principle 6): every byte written to
//! the user's real terminal is generated here from cell data, sanitised
//! metadata and image pixels; program bytes are parsed by the mirrors and
//! never reach the outer terminal.
//!
//! Ownership (spec 26): this file is the integration owner's and holds the
//! scene types both packages meet on (complete). WP-TUIR owns [`caps`],
//! [`probe`], [`input`], [`compose`], [`encode`] and [`image`]; WP-TUIC
//! owns [`app`] (prefix keys, status line content, copy mode, the event
//! loop) and the session binary's `client` subcommand.
//!
//! WP-0 skeleton: the scene types are complete; the modules are stubs.

#![forbid(unsafe_code)]

pub mod app;
pub mod canvas;
pub mod caps;
pub mod compose;
pub mod encode;
#[doc(hidden)]
pub mod fuzz;
pub mod image;
pub mod input;
pub mod probe;

pub use caps::OuterCaps;
pub use compose::Compositor;
pub use crabitty_core::layout::PaneId;
pub use crabitty_core::session_layout::CellRect;
pub use input::{InputDecoder, OuterInput};
pub use probe::{Probe, ProbeState};

use crabitty_vt_core::Terminal;

/// One pane as the compositor draws it.
pub struct PaneView<'a> {
    /// The pane (keys its image placement ids on the outer terminal, so
    /// they stay stable while its mirror is rebuilt or moved).
    pub pane: PaneId,
    /// Where, in outer-screen cells (already offset by the viewport).
    pub rect: CellRect,
    /// The first column and row of the pane's own grid that `rect` shows:
    /// `(0, 0)` unless the viewport clips the pane on its left or top.
    pub origin: (u16, u16),
    /// The mirror's engine (locked by the caller for the frame).
    pub terminal: &'a Terminal,
    /// Rows scrolled back from the bottom (copy mode); 0 shows the active
    /// area.
    pub scroll: usize,
    /// The session's focused pane (its border segments use the accent).
    pub focused: bool,
    /// A selection in copy mode, in this pane's grid coordinates
    /// (start row, start column, end row, end column; rows relative to the
    /// top of the shown rows).
    pub selection: Option<(u16, u16, u16, u16)>,
    /// The pane's images are still `Deferred` or no Kitty graphics: draw
    /// placeholders (spec 9.7).
    pub placeholders: bool,
}

/// A segment of the status line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSegment {
    /// Text (sanitised and clipped by whoever builds it).
    pub text: String,
    /// Highlighted (the active tab, an armed prefix).
    pub highlight: bool,
    /// The column it starts at, as the status bar's model placed it;
    /// `None`: the compositor packs the group's segments one cell apart.
    pub col: Option<u16>,
}

/// The status line (spec 9.3): left, middle (tabs) and right parts. Empty
/// when `client.status = "off"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusLine {
    /// Row on the outer screen (top or bottom), if shown.
    pub row: Option<u16>,
    /// Session name and host.
    pub left: Vec<StatusSegment>,
    /// Tabs.
    pub middle: Vec<StatusSegment>,
    /// Tray summary, jobs chip, transport state, prefix indicator.
    pub right: Vec<StatusSegment>,
    /// A banner that takes the whole line instead (transport lost,
    /// confirmations, prompts); input hidden when `secret`.
    pub banner: Option<StatusSegment>,
    /// What goes between two placed segments of one group (`[status_bar]
    /// separator`, already cleaned); empty leaves the gap blank.
    pub separator: String,
}

/// The tray band (spec 9.3), above the status line when expanded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayBand {
    /// First row on the outer screen.
    pub top: u16,
    /// One line per row, already laid out (cards or collapsed rows).
    pub lines: Vec<String>,
    /// The highlighted card's line, if any.
    pub selected: Option<usize>,
}

/// Where the outer cursor goes and how it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorSpot {
    /// Column on the outer screen.
    pub col: u16,
    /// Row on the outer screen.
    pub row: u16,
    /// Shown (the focused pane's cursor is visible and inside the view).
    pub visible: bool,
}

/// One frame's content (spec 9.1): the compositor diffs it against the
/// previous frame and writes the minimal update.
pub struct TuiScene<'a> {
    /// Outer terminal size (columns, rows).
    pub size: (u16, u16),
    /// The session's area on the outer screen (after the viewport): the
    /// cells in it that no pane covers are dividers, drawn as borders with
    /// junctions chosen from their four neighbours (spec 9.3).
    pub session_area: CellRect,
    /// Visible panes.
    pub panes: Vec<PaneView<'a>>,
    /// The status line.
    pub status: StatusLine,
    /// The tray band, when expanded.
    pub tray: Option<TrayBand>,
    /// Areas beyond the session size (a right strip and a bottom strip at
    /// most), filled with the letterbox pattern.
    pub letterbox: Vec<CellRect>,
    /// The cursor.
    pub cursor: Option<CursorSpot>,
}
