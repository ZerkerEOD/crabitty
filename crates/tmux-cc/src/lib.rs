//! tmux control mode (`docs/specs/remote-sessions.md` 11; ADR 0107 as
//! amended): minimum tmux 3.2 with feature gates for 3.3, 3.4 and 3.8, `-C`
//! over pipes, a strict block parser, `send-keys -H`, `refresh-client -C`
//! and `pause-after`.
//!
//! Implemented from the tmux manual's control-mode description only; no
//! tmux source is read or copied (AGENTS.md).
//!
//! WP-0 skeleton: the types and signatures are fixed; WP-TMUX implements
//! them. Until then the parser yields nothing and the layout conversion
//! answers "not implemented".

#![forbid(unsafe_code)]

#[doc(hidden)]
pub mod fuzz;

/// Largest line the parser accepts (bytes); longer lines are an error.
pub const MAX_LINE: usize = 1 << 20;

/// One control-mode notification or command reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notification {
    /// `%begin … %end` / `%error`: a command's reply.
    Reply {
        /// The command number tmux echoed.
        number: u64,
        /// `%error` rather than `%end`.
        error: bool,
        /// Body lines.
        lines: Vec<Vec<u8>>,
    },
    /// `%output %P …` (unescaped bytes).
    Output {
        /// tmux pane id (`%P`).
        pane: u32,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// `%layout-change @W …`.
    LayoutChange {
        /// tmux window id (`@W`).
        window: u32,
        /// The window layout string.
        layout: String,
        /// `window_zoomed_flag`.
        zoomed: bool,
    },
    /// `%exit`.
    Exit {
        /// Reason, if tmux gave one.
        reason: Option<String>,
    },
    /// Any other notification WP-TMUX maps (`%window-add`, `%pause`, …),
    /// kept raw until then.
    Other(Vec<u8>),
}

/// Why the control stream was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A line over [`MAX_LINE`], a forged `%end`, a bad escape.
    Malformed(&'static str),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported,
}

/// The strict control-mode parser.
#[derive(Debug, Default)]
pub struct ControlParser {
    _skeleton: (),
}

impl ControlParser {
    /// Feeds bytes from tmux's standard output.
    ///
    /// WP-0 skeleton: refuses (WP-TMUX).
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Notification>, ParseError> {
        let _ = bytes;
        Err(ParseError::Unsupported)
    }
}

/// A split tree from a tmux layout (n-ary rows and columns become
/// right-nested binary splits whose ratios reproduce the cell sizes).
#[derive(Clone, Debug, PartialEq)]
pub enum TreeSpec {
    /// A pane.
    Pane {
        /// tmux pane id.
        id: u32,
        /// Width in cells.
        cols: u16,
        /// Height in cells.
        rows: u16,
    },
    /// Two children.
    Split {
        /// `true`: side by side; `false`: stacked.
        horizontal: bool,
        /// Share of the first child in `(0, 1)`.
        ratio: f32,
        /// Left or top.
        first: Box<TreeSpec>,
        /// Right or bottom.
        second: Box<TreeSpec>,
    },
}

/// Why a layout string was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutParseError {
    /// Malformed or inconsistent sizes.
    Malformed(&'static str),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported,
}

/// Converts a tmux `window_layout` string.
///
/// WP-0 skeleton: refused (WP-TMUX).
pub fn layout_to_tree(s: &str) -> Result<TreeSpec, LayoutParseError> {
    let _ = s;
    Err(LayoutParseError::Unsupported)
}

/// What the client knows about the tmux server (sessions, windows, panes).
#[derive(Clone, Debug, Default)]
pub struct ServerModel {
    _skeleton: (),
}

/// Builds control-mode command lines from ids and validated values only
/// (spec 11.2); never interpolates free text.
#[derive(Clone, Debug, Default)]
pub struct Commands {
    _skeleton: (),
}
