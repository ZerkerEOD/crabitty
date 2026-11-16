//! The SSH manager's model (owner spec 5.7; plugins spec 12.1).
//!
//! - [`config`]: a lossless `ssh_config` document. Parsing then writing an
//!   unmodified file is byte-identical (owner spec 11), whatever its
//!   comments, indentation, line endings, `Include` and `Match` blocks.
//! - [`alias`]: host-alias validation and the argv for a connection
//!   (option injection: aliases never start with `-`, and `--` always
//!   precedes them).
//!
//! What the service does with them (spec 12.1): reads `~/.ssh/config` and
//! its `Include`s through brokered `fs.read`, writes only
//! `~/.ssh/config.d/<dir>.conf` through brokered `fs.write` after showing a
//! diff, inserts one `Include` at the top of the main config with the
//! user's consent, runs `ssh -G` before and after through brokered
//! `process.spawn`, and contributes one profile per host
//! (`ssh -- <alias>`), opened in a tab or split by the core.

#![forbid(unsafe_code)]

pub mod alias;
pub mod config;
