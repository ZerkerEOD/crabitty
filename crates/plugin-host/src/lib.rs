//! The plugin host (`docs/specs/plugins.md`, ADR 0127).
//!
//! Threads (spec 9.1):
//! - **UI thread**: calls [`PluginHost`] through the core's
//!   [`PluginBridge`](crabitty_core::plugins::PluginBridge); every call
//!   enqueues and returns.
//! - **Host thread** ([`hostloop`]): the manifest index, activation and
//!   load order, contributions, timers, event fan-out and the request
//!   queue to the UI thread. Owns the [`runtime::Runtime`] (one
//!   `wasmtime::Engine`, created at the first activation).
//! - **Plugin workers** ([`worker`]): one per active component plugin;
//!   each owns its `Store` and runs that plugin's calls one at a time,
//!   bounded by the epoch deadline; host calls ([`ctx`]) check
//!   capabilities ([`caps`]) on that thread. A trap, timeout or limit
//!   kills only that store.
//! - **Epoch ticker**: increments the engine epoch every
//!   [`runtime::EPOCH_TICK`] while any call is in flight; parked otherwise.
//! - **Service supervisors**: one per running service plugin; owns the
//!   process, its RPC channel and the brokered operations (`service`).
//!
//! Nothing here runs before the first frame: [`PluginHost::start`] refuses
//! unless `crabitty_core::trace::first_frame_presented()`, the engine is
//! created on the host thread at the first activation, and nothing is
//! compiled in this process at all (components are compiled by the plugin
//! tool, `crates/plugin-tool`, into the AOT cache; this crate links
//! wasmtime without a compiler).

pub mod activation;
pub mod aot;
pub mod bindings;
pub mod bridge;
pub mod calls_1_3;
pub mod calls_1_6;
pub mod calls_1_7;
pub mod calls_1_8;
pub mod caps;
pub mod capture;
pub mod ctx;
pub mod env;
pub mod events;
pub mod guest_ext;
pub mod hostloop;
pub mod indexio;
pub mod limits;
pub mod net;
pub mod net_connect;
pub mod net_helper;
pub mod order;
pub mod platform;
pub mod pluginlog;
pub mod remote;
#[cfg(test)]
mod remote_tests;
pub mod runtime;
pub mod sanitize;
pub mod seams;
pub mod service;
pub mod service_argv;
/// The askpass endpoint lives in the transport crate, which the session
/// executable links without the plugin host; this path stays for the
/// host's own users.
pub use crabitty_session_transport::askpass as service_askpass;
pub mod service_broker;
pub mod service_calls;
pub mod service_fs;
pub mod service_procs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod service_unix;
#[cfg(windows)]
pub mod service_windows;
pub mod service_worker;
pub mod storage;
pub mod view_calls;
pub mod wasi;
pub mod window_calls;
#[cfg(test)]
mod window_tests;
pub mod worker;

pub use bridge::{HostMode, HostOptions, PluginHost};
pub use env::{HostServices, ServiceOptions};
