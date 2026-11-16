//! tmux control mode (`docs/specs/remote-sessions.md` 11; ADR 0107 as
//! amended): minimum tmux 3.2 with feature gates for 3.3, 3.4 and 3.8, `-C`
//! over pipes, a strict block parser, `send-keys -H`, `refresh-client -C`
//! and `pause-after`.
//!
//! Implemented from the tmux manual's control-mode description and format
//! variables only; no tmux source is read or copied (AGENTS.md). Behaviour
//! the manual does not pin down is marked "unverified against a real tmux"
//! where it is relied on.
//!
//! - [`ControlParser`]: the line protocol (reply blocks, notifications,
//!   `%output` unescaping), bounded on hostile input.
//! - [`Notification`]: the notifications this client maps.
//! - [`layout_to_tree`] / [`Layout`]: layout strings to our split tree.
//! - [`ServerModel`]: sessions, windows and panes kept in step.
//! - [`Commands`]: command lines from ids and validated values only.

#![forbid(unsafe_code)]

pub mod commands;
#[doc(hidden)]
pub mod fuzz;
pub mod layout;
pub mod model;
pub mod parser;

pub use commands::{Command, CommandError, Commands, TmuxVersion};
pub use layout::{Layout, LayoutParseError, TreeSpec, Unrepresentable, layout_to_tree};
pub use model::{Change, ServerModel};
pub use parser::{ControlParser, Expect, Limits, MAX_LINE, Notification, ParseError};
