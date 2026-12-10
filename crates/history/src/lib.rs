//! The history search outside the window: what the history command, the
//! MCP tools and the text client share.
//!
//! The search itself (query words, which computers a search reads, the
//! merged search, cleaning) is the audit log's library; this crate drives
//! it without a plugin host:
//!
//! - [`host`]: [`host::ClientHost`], the library's host calls answered by
//!   this process: the session daemon's `audit` channel over its local
//!   socket or named pipe (never started for a search), a host's daemon
//!   over ssh that never asks anything (batch mode, a connect timeout, a
//!   deadline, at most [`host::MAX_DIALS`] at once), and the daemon's log
//!   read from disk when the daemon does not run.
//! - [`offline`]: this computer's logs read from their folders without
//!   writing anything there, and the output key read from the keyring only
//!   when stored output is asked for.
//! - [`pins`]: the window's key pins of hosts, read, and created only when
//!   none exists (never replaced).
//! - [`hosts`]: the SSH Manager's published list of marked computers.
//! - [`sources`]: one reading session over all of it ([`sources::Reading`]):
//!   search, one record with its proof and output, a pane's commands, the
//!   panes, the marked computers.
//! - [`convert`]: the plugin's view answers as the core's view types.
//! - [`print`]: the table for people, JSON lines, and stored output as
//!   text ([`print::replay_to_text`]): never the stored bytes.
//!
//! Nothing here writes into a log's folder, except a new key pin of a
//! host. Every string printed is cleaned of control and bidirectional
//! characters.

#![forbid(unsafe_code)]

pub mod convert;
pub mod host;
pub mod hosts;
pub mod offline;
pub mod pins;
pub mod print;
pub mod sources;

pub use sources::{Reading, ReadingOptions};
