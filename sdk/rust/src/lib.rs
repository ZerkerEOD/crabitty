//! Rust SDK for component plugins (`docs/specs/plugins.md` section 11).
//!
//! ```ignore
//! use hermitty_plugin_sdk::{Plugin, host::{log, ui}, types::LogLevel};
//!
//! struct Hello;
//!
//! impl Plugin for Hello {
//!     fn run_action(id: String, argument: Option<String>, _: hermitty_plugin_sdk::ActionContext)
//!         -> Result<(), String>
//!     {
//!         let who = argument.unwrap_or_else(|| "world".into());
//!         ui::notify("Hello", &format!("Hello, {who}!"), ui::Urgency::Normal)
//!             .map_err(|e| format!("{e:?}"))
//!     }
//! }
//!
//! hermitty_plugin_sdk::export!(Hello);
//! ```
//!
//! Build with `cargo build --release --target wasm32-wasip2`; the result is
//! a WebAssembly component. Every export has a default in [`Plugin`], so a
//! plugin implements only what it uses. Plugins never start threads or
//! timers of their own: use `host::timers` (ADR 0103).
//!
//! The crate also compiles for the build machine's own target, so `cargo
//! check`, `clippy` and unit tests of pure logic work there; calling a
//! host function outside WebAssembly panics.

/// Generated bindings (`wit-bindgen`), for paths the SDK does not
/// re-export.
///
/// The generated code contains `unsafe` blocks for the canonical ABI
/// (lifting and lowering values across the component boundary, the export
/// symbols). Safety argument: the code is produced mechanically by
/// wit-bindgen from our WIT files at build time and is the reference
/// implementation of the canonical ABI for Rust guests; none of it is
/// hand-written here, and it is only ever executed inside a WebAssembly
/// sandbox, where a memory error stays inside the plugin's own instance.
#[allow(unsafe_code, missing_docs, clippy::all, clippy::pedantic)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../crates/plugin-api/wit",
        world: "plugin",
        pub_export_macro: true,
        default_bindings_module: "hermitty_plugin_sdk::bindings",
    });
}

use bindings::exports::hermitty::plugin::guest as g;

/// Host interfaces a plugin calls (each function's doc comment names the
/// capability it needs).
pub mod host {
    pub use crate::bindings::hermitty::plugin::{
        clipboard, events, files, log, net, palette, profiles, secrets, settings, storage,
        terminal, timers, ui,
    };
}

pub use bindings::export;
pub use bindings::hermitty::plugin::types;
pub use g::{ActionContext, Activation, Event, UiEvent};

/// A plugin. Implement the functions you need; the rest do nothing.
pub trait Plugin {
    /// First call of an instance. Subscribe to events and set up here.
    fn activate(info: Activation) -> Result<(), String> {
        let _ = info;
        Ok(())
    }
    /// Last call of an instance (not guaranteed: a crashed or killed
    /// plugin gets none).
    fn deactivate() {}
    /// One of the manifest's actions ran.
    fn run_action(
        id: String,
        argument: Option<String>,
        context: ActionContext,
    ) -> Result<(), String> {
        let _ = (argument, context);
        Err(format!("action {id} is not implemented"))
    }
    /// Subscribed events.
    fn on_events(batch: Vec<Event>) {
        let _ = batch;
    }
    /// A timer fired.
    fn on_timer(id: u64) {
        let _ = id;
    }
    /// A prompt was answered or a panel used.
    fn on_ui(event: UiEvent) {
        let _ = event;
    }
    /// Developer mode: state for the next instance after a reload.
    fn save_state() -> Option<Vec<u8>> {
        None
    }
}

impl<T: Plugin> g::Guest for T {
    fn activate(info: Activation) -> Result<(), String> {
        T::activate(info)
    }
    fn deactivate() {
        T::deactivate()
    }
    fn run_action(
        id: String,
        argument: Option<String>,
        context: ActionContext,
    ) -> Result<(), String> {
        T::run_action(id, argument, context)
    }
    fn on_events(batch: Vec<Event>) {
        T::on_events(batch)
    }
    fn on_timer(id: u64) {
        T::on_timer(id)
    }
    fn on_ui(event: UiEvent) {
        T::on_ui(event)
    }
    fn save_state() -> Option<Vec<u8>> {
        T::save_state()
    }
}

/// The API version these bindings were generated from.
pub const API_VERSION: &str = "1.0.0-draft.1";

#[cfg(test)]
mod tests {
    #[test]
    fn api_version_matches_the_wit() {
        let types = include_str!("../../../crates/plugin-api/wit/types.wit");
        assert!(types.contains(&format!("@{};", super::API_VERSION)));
    }
}
