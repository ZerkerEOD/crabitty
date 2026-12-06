//! Configuration: TOML schema v1, layering, validation, hot reload.
//!
//! The schema types in [`model`] and the scope table [`SETTINGS`] are the
//! v1 contract (renderer spec section 11, ADR 0125). [`load`] layers and
//! validates the sources, [`diff`] turns two snapshots into typed changes,
//! [`Watcher`] hot-reloads, and [`encode_snapshot`] / [`decode_snapshot`]
//! with [`Sources::fingerprint`] serve the startup cache (section 11.5).
//! `example-config.toml` next to this crate's manifest documents every key
//! with its default.
//!
//! Config is declarative (spec 5.4: "No logic in config"). Files are
//! untrusted input: every value is range-checked and every file read is
//! capped. Loading never writes the user's file; the settings screen writes
//! through the lossless editor in [`edit`] (Phase 3). Profile layers are
//! resolved by [`profile`]. The Phase 5 tables (sessions, the daemon, the
//! in-terminal client, notification rules, the relay, tmux) are in
//! [`remote`], their value types in [`units`]. The Phase 6 tables (the
//! network listener, the broker link, service addresses, settings sync)
//! are in [`services`]; which keys are synced, host-only, or may come from
//! a managed document is in [`placement`]. The list of other accounts that
//! may attach to sessions, and the lookup of an account's uid, are in
//! [`sharing`]. The `Local` layer
//! (`local.toml`, never synced) sits between the user file and profiles.
//!
//! The status bar's table and the daemon's table of status commands are
//! in [`status_bar`]. [`EXAMPLE_CONFIG`] is the commented reference the
//! program writes when a person opens a configuration file that does not
//! exist yet.
//!
//! Layout files are not configuration but live beside it: [`layout`]
//! reads, checks and writes them, and [`layout_trust`] records which
//! files from outside the user's own layouts folder were trusted.

#![forbid(unsafe_code)]

pub mod account;
mod action_ref;
mod cache;
mod color;
mod diff;
pub mod dirs;
pub mod edit;
#[cfg(test)]
mod fuzz;
mod keys;
pub mod layout;
pub mod layout_trust;
mod load;
pub mod model;
pub mod placement;
pub mod plugin;
pub mod profile;
pub mod remote;
mod scope;
pub mod services;
pub mod sharing;
pub mod status_bar;
pub mod units;
mod validate;
mod watch;

pub use action_ref::{ActionRef, ActionRefError, BUILTIN_ACTION_IDS, MAX_ACTION_REF_BYTES};
pub use cache::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION, decode_snapshot, encode_snapshot};

pub use color::{ColorValue, InvalidColor};
pub use diff::{Change, Section, diff};
pub use load::{
    Diagnostic, LOCAL_FILE_NAME, Layer, Loaded, Rejected, Severity, Sources, load, load_with_theme,
    parse_str, theme_colors,
};
pub use model::{Action, Config, SCHEMA_VERSION};
pub use scope::{
    ApplyScope, DaemonScope, Reader, SETTINGS, Setting, System, Systems, scope_of, setting,
};
pub use validate::validate;
pub use watch::{DEBOUNCE, ReloadEvent, WatchError, Watcher};

/// The commented reference configuration (`example-config.toml` next to
/// this crate's manifest): every key with its default and one line on what
/// it does, and a `[keybinds]` section listing every default key binding,
/// commented out. Loaded as it is, it gives [`Config::default`]; a test in
/// the core crate checks its key bindings against the defaults there.
pub const EXAMPLE_CONFIG: &str = include_str!("../example-config.toml");

/// The JSON Schema of [`Config`], generated from the Rust types (spec 5.4).
/// It is committed as `docs/config/config-v1.schema.json`; a test fails
/// when that file is stale (`BLESS=1` rewrites it).
pub fn json_schema() -> schemars::Schema {
    schemars::schema_for!(Config)
}
