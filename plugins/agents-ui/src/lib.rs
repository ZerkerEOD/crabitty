//! The agents plugin, GUI side (remote-sessions spec 17.1, 17.7): a
//! component that shows the agent sessions of every attached session
//! daemon and asks the user about held permission requests, over the
//! `agents` channel served by `plugins/agents`.
//!
//! - [`schema`]: the channel's messages (the daemon plugin's own file).
//! - [`cmdline`]: the command lines that resume an agent (its own file too).
//! - [`model`]: the views, built from messages; tested natively.
//! - [`glue`]: host calls around the model (compiled everywhere so it is
//!   checked; exported only in the WebAssembly build).
//!
//! Build the component with `build.sh` (wasm32-wasip2); the committed
//! `pkg/agents-ui.wasm` is what ships and what the tests load.

#![deny(unsafe_code)]

#[path = "../../agents/src/cmdline.rs"]
pub mod cmdline;
#[path = "../../agents/src/sanitize.rs"]
pub mod sanitize;
#[path = "../../agents/src/schema.rs"]
pub mod schema;

pub mod model;
pub mod registry;

pub mod glue;

// The export macro's generated code (wit-bindgen's canonical ABI glue) is
// the SDK's; see `crabitty_plugin_sdk::bindings` for its safety argument.
#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod exports {
    use crate::glue::AgentsUi;
    crabitty_plugin_sdk::export!(AgentsUi);
}
