//! Rust SDK for component plugins (`docs/specs/plugins.md` section 11;
//! author documentation in `docs/plugins/`).
//!
//! ```ignore
//! use hermitty_plugin_sdk::{ActionContext, Plugin, ui};
//!
//! struct Hello;
//!
//! impl Plugin for Hello {
//!     fn run_action(id: String, argument: Option<String>, _: ActionContext)
//!         -> Result<(), String>
//!     {
//!         let who = argument.unwrap_or_else(|| "world".into());
//!         ui::notify("Hello", &format!("Hello, {who}!")).map_err(|e| e.to_string())
//!     }
//! }
//!
//! hermitty_plugin_sdk::export!(Hello);
//! ```
//!
//! Build with `cargo build --release --target wasm32-wasip2`; the result is
//! a WebAssembly component. Every export has a default in [`Plugin`], so a
//! plugin implements only what it uses. Plugins never start threads or
//! timers of their own: use [`timers`] (ADR 0103).
//!
//! One module per host interface ([`ui`], [`terminal`], [`events`],
//! [`storage`], [`settings`], [`secrets`], [`net`], [`clipboard`],
//! [`timers`], [`log`], [`files`], [`palette`], [`profiles`]); each
//! function's documentation names the capability it needs, and a call
//! without it returns [`Error::Denied`]. The raw generated bindings stay
//! available under [`host`] and [`bindings`].
//!
//! API 1.1 (remote sessions, WIT world `plugin-ext`): [`bus`] (event bus),
//! [`hooks`], [`channels`], [`notify`] (notification channel kinds),
//! [`sessions`] and [`terminal2`] (recording control and the 1.1 terminal
//! events), with defaults in [`Plugin`] for their exports. A plugin that
//! calls none of them builds a component that runs on 1.0 hosts too.
//!
//! Tests: build the component, then drive it from `cargo test` with the
//! test kit in `crates/plugin-testkit` (the real host with fake panes and
//! UI; `docs/plugins/testing.md`).
//!
//! The crate also compiles for the build machine's own target, so `cargo
//! check`, `clippy` and unit tests of pure logic work there; calling a
//! host function outside WebAssembly panics.

/// Generated bindings (`wit-bindgen`), for paths the SDK does not
/// re-export. Regenerated from `crates/plugin-api/wit` on every build.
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
        // API 1.1 (`plugin` plus the remote-sessions interfaces). A
        // component imports only the interfaces it calls, and the 1.1
        // exports carry their own types, so a plugin that uses only 1.0
        // interfaces still runs on a host serving the 1.0 `plugin` world.
        world: "plugin-ext",
        pub_export_macro: true,
        default_bindings_module: "hermitty_plugin_sdk::bindings",
    });
}

mod error;
pub mod events;
pub mod profiles;
mod remote;
pub mod settings;
mod small;
pub mod storage;
pub mod terminal;
pub mod ui;

pub use error::{Error, Result};
pub use remote::{bus, channels, hooks, notify, sessions, terminal2};
pub use small::{clipboard, files, log, net, palette, secrets, timers};

use bindings::exports::hermitty::plugin::channels_guest as cg;
use bindings::exports::hermitty::plugin::events2_guest as eg;
use bindings::exports::hermitty::plugin::guest as g;
use bindings::exports::hermitty::plugin::hooks_guest as hg;
use bindings::exports::hermitty::plugin::links as l;
use bindings::exports::hermitty::plugin::notify_channel as nc;
use bindings::exports::hermitty::plugin::terminal2_guest as tg;

/// The generated host interfaces as wit-bindgen produced them (each
/// function's doc comment names the capability it needs). The modules at
/// the crate root wrap these with the SDK's [`Error`] and builders.
pub mod host {
    pub use crate::bindings::hermitty::plugin::{
        channels, clipboard, events, events2, files, hooks, log, net, palette, profiles, secrets,
        sessions, settings, storage, terminal, terminal2, timers, ui,
    };
}

pub use bindings::export;
pub use bindings::hermitty::plugin::types;
pub use g::{ActionContext, Activation, Event, UiEvent};

/// A plugin. Implement the functions you need; the rest do nothing.
pub trait Plugin {
    /// First call of an instance. Subscribe to events and set up here. An
    /// error deactivates the plugin and is shown on its page.
    fn activate(info: Activation) -> Result<(), String> {
        let _ = info;
        Ok(())
    }
    /// Last call of an instance (not guaranteed: a crashed or killed
    /// plugin gets none).
    fn deactivate() {}
    /// One of the manifest's actions ran (`id` is the action's name, without
    /// the plugin id). An error is shown to the user as a banner.
    fn run_action(
        id: String,
        argument: Option<String>,
        context: ActionContext,
    ) -> Result<(), String> {
        let _ = (argument, context);
        Err(format!("action {id} is not implemented"))
    }
    /// Subscribed events, oldest first.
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
    /// A link with one of the plugin's `onUri:<scheme>` schemes was opened
    /// (an OSC 8 hyperlink or a detected URL; untrusted text from a
    /// program's output, at most 2048 bytes). An error is shown to the user
    /// as a banner naming the plugin. The default refuses the link, so a
    /// plugin that declares `onUri:` must implement this.
    fn on_uri(uri: String) -> Result<(), String> {
        let _ = uri;
        Err("this plugin does not open links".into())
    }
    /// API 1.1: bus events of [`bus::subscribe`], oldest first; `dropped`
    /// counts events lost since the previous batch.
    fn on_bus_events(batch: Vec<bus::BusEvent>, dropped: u64) {
        let _ = (batch, dropped);
    }
    /// API 1.1: a program ran one of the manifest's hooks (session daemon).
    /// The default answers [`hooks::HookReply::None`] (no decision).
    fn on_hook(call: hooks::HookCall) -> hooks::HookReply {
        let _ = call;
        hooks::HookReply::None
    }
    /// API 1.1: a channel opened, a message arrived, or a channel closed.
    fn on_channel(event: channels::ChannelEvent) {
        let _ = event;
    }
    /// API 1.1: checks a notification channel's options for one of the
    /// manifest's `[[channel_kind]]`s. The default refuses every kind.
    fn validate_channel(kind: String, options_json: String) -> Result<(), String> {
        let _ = options_json;
        Err(format!("this plugin provides no channel kind {kind:?}"))
    }
    /// API 1.1: delivers one event to one configured channel. The default
    /// fails without retry.
    fn deliver(delivery: notify::Delivery) -> Result<notify::Delivered, notify::DeliveryError> {
        Err(notify::DeliveryError::fatal(format!(
            "this plugin provides no channel kind {:?}",
            delivery.kind
        )))
    }
    /// API 1.1: events of the kinds of [`terminal2::subscribe`], oldest
    /// first.
    fn on_terminal_events(batch: Vec<terminal2::TerminalEvent>) {
        let _ = batch;
    }
}

impl<T: Plugin> eg::Guest for T {
    fn on_bus_events(batch: Vec<bus::BusEvent>, dropped: u64) {
        T::on_bus_events(batch, dropped)
    }
}

impl<T: Plugin> hg::Guest for T {
    fn on_hook(call: hooks::HookCall) -> hooks::HookReply {
        T::on_hook(call)
    }
}

impl<T: Plugin> cg::Guest for T {
    fn on_channel(event: channels::ChannelEvent) {
        T::on_channel(event)
    }
}

impl<T: Plugin> nc::Guest for T {
    fn validate(kind: String, options_json: String) -> Result<(), String> {
        T::validate_channel(kind, options_json)
    }
    fn deliver(
        delivery: nc::Delivery,
    ) -> Result<notify::Delivered, notify::DeliveryError> {
        T::deliver(delivery.into())
    }
}

impl<T: Plugin> tg::Guest for T {
    fn on_terminal_events(batch: Vec<terminal2::TerminalEvent>) {
        T::on_terminal_events(batch)
    }
}

impl<T: Plugin> l::Guest for T {
    fn on_uri(uri: String) -> Result<(), String> {
        T::on_uri(uri)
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

impl Activation {
    /// Whether a capability (a manifest string such as `ui.notify`) is
    /// granted for this activation.
    pub fn has(&self, capability: &str) -> bool {
        self.granted.iter().any(|g| g == capability)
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
