//! Configuration: TOML schema v1, layering, validation, hot reload.
//!
//! **Phase 2 status: fixed interfaces, stub bodies.** The schema types in
//! [`model`] and the scope table [`SETTINGS`] are the v1 contract
//! (renderer spec section 11, ADR 0125); [`load`], [`diff`] and [`Watcher`]
//! are stubs for work package C.
//!
//! Config is declarative (spec 5.4: "No logic in config"). Files are
//! untrusted input: every value is range-checked and every file read is
//! capped. The crate never writes the user's file; the lossless editor for
//! the settings screen (Phase 3, `toml_edit`) attaches next to [`load`].

#![forbid(unsafe_code)]

mod color;
mod diff;
mod load;
pub mod model;
mod scope;
mod watch;

pub use color::{ColorValue, InvalidColor};
pub use diff::{Change, Section, diff};
pub use load::{Diagnostic, Layer, Loaded, Rejected, Severity, Sources, load, parse_str};
pub use model::{Action, Config, SCHEMA_VERSION};
pub use scope::{ApplyScope, SETTINGS, Setting, scope_of};
pub use watch::{DEBOUNCE, ReloadEvent, WatchError, Watcher};

/// The JSON Schema of [`Config`], generated from the Rust types (spec 5.4).
/// Work package C commits it as `docs/config/config-v1.schema.json` and a
/// test keeps that file current.
pub fn json_schema() -> schemars::Schema {
    schemars::schema_for!(Config)
}
