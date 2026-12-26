//! Rust SDK for component plugins (`docs/specs/plugins.md` section 11;
//! author documentation in `docs/plugins/`).
//!
//! ```ignore
//! use crabitty_plugin_sdk::{ActionContext, Plugin, ui};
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
//! crabitty_plugin_sdk::export!(Hello);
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
//! without it returns [`Error::Denied`]. The generated host interfaces stay
//! available under [`host`]; the rest of the generated bindings is private
//! (the generated notification `delivery` record's `Debug` prints the
//! channel's secret; plugins get [`notify::Delivery`], whose `Debug` does
//! not).
//!
//! API 1.1 (remote sessions, WIT world `plugin-ext`): [`bus`] (event bus),
//! [`hooks`], [`channels`], [`notify`] (notification channel kinds),
//! [`sessions`] and [`terminal2`] (recording control and the 1.1 terminal
//! events), with defaults in [`Plugin`] for their exports. A plugin that
//! calls none of them builds a component that runs on 1.0 hosts too.
//!
//! API 1.2 (windows, WIT world `plugin-ext2`): [`windows`] and
//! [`sessions::create`], with a default in [`Plugin`] for window events.
//! Again a plugin that calls none of them runs on older hosts.
//!
//! API 1.3 (WIT world `plugin-ext3`): views in a tab (`host::views`, with
//! the answers in [`Plugin::search`], [`Plugin::timeline`],
//! [`Plugin::details`], [`Plugin::on_view_action`] and
//! [`Plugin::on_view_closed`]), capture of command output (`host::capture`,
//! events in [`Plugin::on_capture_events`]) and channels to a host
//! (`host::channels3`: `open_host` opens a channel to the local session
//! daemon or to a host by its ssh alias from the terminal window (a host
//! only for plugins that come with the terminal), whose session daemon
//! may be started for it and ends again by its own idle rule;
//! `close_detail` says why one closed; the session daemon answers
//! them `unsupported`). The other 1.3 calls answer `unsupported` on hosts
//! that do not have them yet. Defaults in [`Plugin`] answer nothing.
//!
//! API 1.4 (WIT world `plugin-ext4`): where a pane runs
//! ([`sessions::place`]): here, or the ids of its session and pane in the
//! session daemon that runs it.
//!
//! API 1.6 (WIT world `plugin-ext6`): files one plugin that comes with the
//! terminal publishes for another (`host::shares`), channels to a host
//! that never ask the person anything and why one closed as a kind
//! (`host::channels4`), panes that connect with ssh, built by the terminal
//! (`host::terminal3`, with [`Plugin::on_ssh_marks_failed`]), profiles
//! with ssh facts (`host::profiles2`), and what the terminal knows about
//! the connection of a pane ([`Plugin::on_pane_via`]), and which hit of a
//! view's search page is selected first ([`Plugin::selected_at_first`]).
//! Defaults in [`Plugin`] do nothing.
//!
//! API 1.7 (WIT world `plugin-ext7`): an icon from a fixed list and a
//! short text for a status item ([`ui::set_status_icon`], WIT interface
//! `ui2`), shown in place of the item's words where the person chose
//! icons. A component that calls it does not load on an older host.
//!
//! API 1.8 (WIT world `plugin-ext8`): the same with the icon `branch`
//! ([`ui::set_status_icon3`], WIT interface `ui3`). The other two
//! interfaces of API 1.8 are for service plugins only.
//!
//! Tests: build the component, then drive it from `cargo test` with the
//! test kit in `crates/plugin-testkit` (the real host with fake panes and
//! UI; `docs/plugins/testing.md`).
//!
//! The crate also compiles for the build machine's own target, so `cargo
//! check`, `clippy` and unit tests of pure logic work there; calling a
//! host function outside WebAssembly panics.

/// Generated bindings (`wit-bindgen`), private: the modules at the crate
/// root wrap them, [`host`] re-exports the host interfaces, and
/// [`bindings`] carries only what the `export!` macro expands to.
/// Regenerated from `crates/plugin-api/wit` on every build.
///
/// The generated code contains `unsafe` blocks for the canonical ABI
/// (lifting and lowering values across the component boundary, the export
/// symbols). Safety argument: the code is produced mechanically by
/// wit-bindgen from our WIT files at build time and is the reference
/// implementation of the canonical ABI for Rust guests; none of it is
/// hand-written here, and it is only ever executed inside a WebAssembly
/// sandbox, where a memory error stays inside the plugin's own instance.
#[allow(unsafe_code, missing_docs, clippy::all, clippy::pedantic)]
mod generated {
    wit_bindgen::generate!({
        path: "../../crates/plugin-api/wit",
        // API 1.8 (`plugin` plus the remote-sessions interfaces of 1.1,
        // the windows interfaces of 1.2, the views, capture and host
        // channels of 1.3, where a pane runs of 1.4, the shares, quiet
        // channels and ssh panes of 1.6, and the status icons of 1.7 and
        // 1.8). A
        // component imports only the interfaces it calls, and the later
        // exports carry their own types, so a plugin that uses only 1.0
        // interfaces still runs on a host serving the 1.0 `plugin` world.
        world: "plugin-ext8",
        pub_export_macro: true,
        default_bindings_module: "crabitty_plugin_sdk::bindings",
    });
}

/// What [`export!`] expands to (the export functions of each exported
/// interface), and nothing else: not an API. The generated notification
/// `Delivery` record is shadowed here, so a plugin cannot name it; its
/// `Debug` prints the channel's secret (plugins get [`notify::Delivery`]).
///
/// ```compile_fail
/// // The generated record (with its secret) is not reachable here.
/// fn secret(
///     d: crabitty_plugin_sdk::bindings::exports::crabitty::plugin::notify_channel::Delivery,
/// ) -> Option<String> {
///     d.secret
/// }
/// ```
#[doc(hidden)]
pub mod bindings {
    pub use crate::generated::export;

    /// See [`crate::bindings`].
    pub mod exports {
        /// See [`crate::bindings`]. (The module path is the WIT package's,
        /// which the expansion of `export!` names.)
        pub mod crabitty {
            /// See [`crate::bindings`].
            pub mod plugin {
                pub use crate::generated::exports::crabitty::plugin::{
                    capture_guest, capture2_guest, channels_guest, events2_guest, guest,
                    hooks_guest, links, terminal2_guest, terminal3_guest, views_guest,
                    views2_guest, windows_guest,
                };

                /// The `notify-channel` export functions; its `Delivery`
                /// record is not re-exported.
                pub mod notify_channel {
                    pub use crate::generated::exports::crabitty::plugin::notify_channel::*;

                    /// Shadows the generated record (see
                    /// [`crate::bindings`]); never constructed.
                    #[doc(hidden)]
                    pub enum Delivery {}
                }
            }
        }
    }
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
pub mod windows;

pub use error::{Error, Result};
pub use remote::{bus, channels, hooks, notify, sessions, terminal2};
pub use small::{clipboard, files, log, net, palette, secrets, timers};

use generated::exports::crabitty::plugin::channels_guest as cg;
use generated::exports::crabitty::plugin::events2_guest as eg;
use generated::exports::crabitty::plugin::guest as g;
use generated::exports::crabitty::plugin::hooks_guest as hg;
use generated::exports::crabitty::plugin::links as l;
use generated::exports::crabitty::plugin::notify_channel as nc;
use generated::exports::crabitty::plugin::terminal2_guest as tg;
use generated::exports::crabitty::plugin::views2_guest as vg2;
use generated::exports::crabitty::plugin::windows_guest as wg;
use generated::exports::crabitty::plugin::{capture_guest as capg, views_guest as vg};
use generated::exports::crabitty::plugin::{capture2_guest as cap2g, terminal3_guest as t3g};

/// The generated host interfaces as wit-bindgen produced them (each
/// function's doc comment names the capability it needs). The modules at
/// the crate root wrap these with the SDK's [`Error`] and builders.
pub mod host {
    pub use crate::generated::crabitty::plugin::{
        capture, channels, channels3, channels4, clipboard, events, events2, files, hooks, log,
        net, palette, profiles, profiles2, secrets, sessions, sessions2, sessions3, settings,
        shares, storage, terminal, terminal2, terminal3, timers, ui, ui2, ui3, views, windows,
    };
}

pub use g::{ActionContext, Activation, Event, UiEvent};

/// The types of the answers a plugin gives for its views (API 1.3, WIT
/// interface `views-guest`): hits, timeline pages and details.
pub mod view_answers {
    pub use crate::generated::exports::crabitty::plugin::views_guest::{
        Block, BlockDetails, Body, Direction, FieldValue, Hit, Hits, Output, OutputTail, Page, Tone,
    };
}

/// The captured events a plugin receives (API 1.3, WIT interface
/// `capture-guest`).
pub mod captured {
    pub use crate::generated::exports::crabitty::plugin::capture_guest::{
        CaptureEvent, CommandBegin, CommandEnd, Elevation, EndState, FullscreenSpan, LostOutput,
        OutputCut, OutputData, PaneResize, SliceBegin, SliceFinish,
    };
    /// What the terminal knows about the connection of a pane (API 1.6,
    /// WIT interface `capture2-guest`).
    pub use crate::generated::exports::crabitty::plugin::capture2_guest::PaneVia;
}
pub use generated::crabitty::plugin::types;
pub use generated::export;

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
    /// API 1.2: something happened to a window of this process. Arrives
    /// only with the capability `windows.read`.
    fn on_window_event(event: windows::WindowEvent) {
        let _ = event;
    }
    /// API 1.3: a search in one of the manifest's views (`[[views]]`). An
    /// empty query asks for the sources, newest first. The default finds
    /// nothing.
    fn search(
        view: String,
        query: String,
        next: Option<String>,
        max: u32,
    ) -> Result<view_answers::Hits, String> {
        let _ = (view, query, next, max);
        Ok(view_answers::Hits {
            hits: Vec::new(),
            next: None,
            note: None,
            pending: false,
        })
    }
    /// API 1.6: the hit to select when the first page that [`Plugin::search`]
    /// just answered for `view` and `query` is shown (an index into its
    /// hits); asked right after that answer. The default, `None`, selects
    /// the page's first hit.
    fn selected_at_first(view: String, query: String) -> Option<u32> {
        let _ = (view, query);
        None
    }
    /// API 1.3: a page of one source's timeline in a view. The default is
    /// an empty page.
    fn timeline(
        view: String,
        source: String,
        anchor: Option<String>,
        direction: view_answers::Direction,
        max: u32,
    ) -> Result<view_answers::Page, String> {
        let _ = (view, anchor, direction, max);
        Ok(view_answers::Page {
            title: source,
            blocks: Vec::new(),
            older: false,
            newer: false,
            note: None,
            pending: false,
        })
    }
    /// API 1.3: the details of one block of a view. The default has none.
    fn details(
        view: String,
        source: String,
        block: String,
    ) -> Result<view_answers::BlockDetails, String> {
        let _ = (view, source, block);
        Err("this plugin shows no details".into())
    }
    /// API 1.3: a details action of a view was chosen. The default does
    /// nothing.
    fn on_view_action(
        view: String,
        source: String,
        block: String,
        action: String,
    ) -> Result<(), String> {
        let _ = (view, source, block, action);
        Ok(())
    }
    /// API 1.3: the last tab of a view closed.
    fn on_view_closed(view: String) {
        let _ = view;
    }
    /// API 1.3: captured command output, in order per pane. Arrives only
    /// with the capability `terminal.capture` (bundled plugins only).
    fn on_capture_events(events: Vec<captured::CaptureEvent>) {
        let _ = events;
    }
    /// API 1.6: what the terminal knows about the connection of ssh
    /// panes, at most 256 at once. Arrives only with the capability
    /// `terminal.capture`, while capture is on.
    fn on_pane_via(vias: Vec<captured::PaneVia>) {
        let _ = vias;
    }
    /// API 1.6: a pane this plugin opened with `terminal3.open-ssh` and
    /// command marks ended at once without one; offer to connect again
    /// without marks.
    fn on_ssh_marks_failed(pane: u64, alias: String) {
        let _ = (pane, alias);
    }
}

impl<T: Plugin> vg::Guest for T {
    fn search(
        view: String,
        query: String,
        next: Option<String>,
        max: u32,
    ) -> Result<view_answers::Hits, String> {
        T::search(view, query, next, max)
    }
    fn timeline(
        view: String,
        source: String,
        anchor: Option<String>,
        direction: view_answers::Direction,
        max: u32,
    ) -> Result<view_answers::Page, String> {
        T::timeline(view, source, anchor, direction, max)
    }
    fn details(
        view: String,
        source: String,
        block: String,
    ) -> Result<view_answers::BlockDetails, String> {
        T::details(view, source, block)
    }
    fn on_view_action(
        view: String,
        source: String,
        block: String,
        action: String,
    ) -> Result<(), String> {
        T::on_view_action(view, source, block, action)
    }
    fn on_view_closed(view: String) {
        T::on_view_closed(view);
    }
}

impl<T: Plugin> vg2::Guest for T {
    fn selected_at_first(view: String, query: String) -> Option<u32> {
        T::selected_at_first(view, query)
    }
}

impl<T: Plugin> capg::Guest for T {
    fn on_capture_events(events: Vec<captured::CaptureEvent>) {
        T::on_capture_events(events);
    }
}

impl<T: Plugin> cap2g::Guest for T {
    fn on_pane_via(vias: Vec<captured::PaneVia>) {
        T::on_pane_via(vias);
    }
}

impl<T: Plugin> t3g::Guest for T {
    fn on_ssh_marks_failed(pane: u64, alias: String) {
        T::on_ssh_marks_failed(pane, alias);
    }
}

impl<T: Plugin> wg::Guest for T {
    fn on_window_event(event: windows::WindowEvent) {
        T::on_window_event(event);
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
    fn deliver(delivery: nc::Delivery) -> Result<notify::Delivered, notify::DeliveryError> {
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
