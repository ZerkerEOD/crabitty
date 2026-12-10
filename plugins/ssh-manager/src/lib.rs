//! The SSH manager (owner spec 5.7; plugins spec 12.1), a service-tier
//! plugin.
//!
//! - [`config`]: a lossless `ssh_config` document and its line editor.
//!   Parsing then writing an unmodified file is byte-identical (owner spec
//!   11), whatever its comments, indentation, quoting, line endings,
//!   `Include` and `Match` blocks.
//! - [`include`]: the `Include` graph, read through the broker within the
//!   granted globs (depth limit, cycles, globs, relative paths).
//! - [`hosts`]: the host inventory (aliases, jump hosts, identity file
//!   paths, forwards as data); [`effective`]: what `ssh -G` says.
//! - [`meta`]: groups, tags, environment, notes, last connection and the
//!   marks (history search, command marks), kept in the plugin's own
//!   storage; [`publish`]: the host list published for the history search.
//! - [`classify`]: the table-driven stderr classifier (ADR 0105);
//!   [`known_hosts`]: recorded host-key fingerprints.
//! - [`keys`]: `ssh-keygen` and `ssh-add` commands and output.
//! - [`alias`]: host-alias validation and `ssh -- <alias>`.
//! - [`platform`]: Windows paths and WSL environments (ADR 0104).
//! - [`ui`]: the WIT UI, profile, palette and pane types and calls.
//! - [`sessions`]: "Attach sessions": a host's session list and the
//!   command that opens one in a session window (remote-sessions spec 10.1).
//! - [`app`]: the behaviour; [`service`]: the RPC loop; [`host`]: the
//!   host as the plugin sees it; [`fake`]: an in-memory host for tests.
//! - [`diff`]: the review diff; [`glob`]: pattern matching; [`fuzz`]:
//!   the hostile-input body shared by the stable mutation test and the
//!   cargo-fuzz target.

#![deny(unsafe_code)]

pub mod alias;
pub mod app;
pub mod classify;
pub mod config;
pub mod diff;
pub mod effective;
pub mod fake;
pub mod fuzz;
pub mod glob;
pub mod host;
pub mod hosts;
pub mod include;
pub mod keys;
pub mod known_hosts;
pub mod meta;
pub mod platform;
pub mod publish;
pub mod service;
pub mod sessions;
pub mod ui;
