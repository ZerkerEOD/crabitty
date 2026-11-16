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
//! capped. The crate never writes the user's file; the lossless editor for
//! the settings screen (Phase 3, `toml_edit`) attaches next to [`load`].

#![forbid(unsafe_code)]

mod cache;
mod color;
mod diff;
#[cfg(test)]
mod fuzz;
mod keys;
mod load;
pub mod model;
mod scope;
mod validate;
mod watch;

pub use cache::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION, decode_snapshot, encode_snapshot};

pub use color::{ColorValue, InvalidColor};
pub use diff::{Change, Section, diff};
pub use load::{Diagnostic, Layer, Loaded, Rejected, Severity, Sources, load, parse_str};
pub use model::{Action, Config, SCHEMA_VERSION};
pub use scope::{ApplyScope, SETTINGS, Setting, scope_of};
pub use validate::validate;
pub use watch::{DEBOUNCE, ReloadEvent, WatchError, Watcher};

/// The JSON Schema of [`Config`], generated from the Rust types (spec 5.4).
/// It is committed as `docs/config/config-v1.schema.json`; a test fails
/// when that file is stale (`BLESS=1` rewrites it).
pub fn json_schema() -> schemars::Schema {
    schemars::schema_for!(Config)
}
