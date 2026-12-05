//! What both GUI executables (this crate's Linux host and the Windows
//! shell) add to the core for remote sessions (`docs/specs/remote-sessions.md`
//! 3.1, 7.2, 10): the [`SessionConnector`](crabitty_core::session::SessionConnector)
//! over `session-client`, with SSH prompts through the core's askpass
//! broker. The core cannot link `session-client` (which links the core), so
//! the executables install the connector at start with [`install`].
//!
//! Also the GUI's local event bus ([`events`], remote-sessions spec 12.3):
//! local panes' events evaluated with `[notify]` through the `notify`
//! crate, installed with [`events::install`].
//!
//! On Linux, macOS and Windows also the window's side of the daemon's
//! hand-over endpoint ([`handover`], `docs/specs/window-handover.md` 4,
//! 5), installed with [`handover::install`] (the Windows window compiles
//! the same file itself).
//!
//! No cryptography and no TLS here or below (`just session-guards`).

#![forbid(unsafe_code)]

pub mod connector;
pub mod events;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod handover;
pub mod manage;
pub mod models;
#[cfg(target_os = "linux")]
pub mod pages;
#[cfg(target_os = "macos")]
pub mod pages_macos;

pub use connector::{Connector, install};
