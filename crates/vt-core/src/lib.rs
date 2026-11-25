//! The VT engine.
//!
//! **Phase 1 status: fixed interfaces, stub bodies.** The module split, the
//! public types and the crate-internal seams between work packages are fixed
//! by `docs/specs/vt-core.md` and ADR 0124. The bodies are stubs that return
//! defaults and never panic; the Phase 1 work packages fill them in without
//! changing the signatures. A signature change needs a spec amendment.
//!
//! Data flow:
//!
//! ```text
//! bytes ──► parser::Parser ──(parser::Perform)──► term (executor) ──► grid::Grid
//!                                                    │
//!                                                    ├─► event::Event queue, reply bytes, damage
//!                                                    └─► input encoders read the modes
//! ```
//!
//! - [`parser`]: DEC-compatible escape-sequence state machine with UTF-8
//!   decoding, bounded buffers and an ASCII fast path.
//! - [`term`]: the executor. [`Terminal`] is the type embedders use.
//! - [`grid`]: cells, rows, screens, scrollback, reflow, damage.
//! - [`input`]: key, mouse, focus and paste encoding.
//! - [`unicode`]: character width and grapheme cluster boundaries, pinned to
//!   [`unicode::UNICODE_VERSION`].
//! - [`event`]: what the embedder must act on.
//! - [`snapshot`]: save and restore for the session daemon (spec 5.8, ADR 0115).
//! - [`config`]: configuration and every security limit.
//! - [`Engine`]: the object-safe test trait shared with the conformance rig
//!   (ADR 0118). [`NullEngine`] is its empty implementation.
//!
//! This crate has no dependencies and no `unsafe` code. It reads no clock, no
//! environment and no randomness: the same bytes, resizes and configuration
//! always produce the same state (spec 5.8).

#![forbid(unsafe_code)]

pub mod config;
mod engine;
pub mod event;
pub mod graphics;
pub mod grid;
pub mod input;
mod null;
pub mod parser;
pub mod snapshot;
pub mod term;
pub mod unicode;

pub use config::{Config, EngineParams, Limits};
pub use engine::{CellState, CellWidth, CursorState, Engine};
pub use event::Event;
pub use grid::{Attributes, Color, Screen, Size, Style, Underline};
pub use null::NullEngine;
pub use term::{Mode, Pin, PinLoss, Terminal};

/// Engine conformance revision.
///
/// Bumped by every change that can make the same bytes produce a different
/// state: parser or executor behaviour, reflow rules, and the Unicode tables.
/// The session daemon replays bytes into a client engine only when both sides
/// report the same value (ADR 0115, resume condition 3); otherwise it sends
/// snapshots (screen mode, remote-sessions spec 6.5).
///
/// Revision 10: reflow rule 8, the live prompt (a shell's prompt and input
/// line after `OSC 133 ; A` and `B`, before `C`) is cut or padded on a
/// width change instead of rewrapped (ADR 0133).
///
/// Revision 9 (Phase 5): an image's memory charge is fixed when the image
/// is stored and no longer changes when decoding finishes or fails, so which
/// image a transmission evicts depends only on the bytes (remote-sessions
/// spec 6.5). Revision 8: Kitty graphics (APC G). Revision 7: OSC 9;4, 22
/// and 99.
pub const CONFORMANCE_REV: u32 = 10;
