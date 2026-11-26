//! The bundled layouts plugin: palette and menu entries that save the open
//! windows as a named layout, open a saved layout and bring back the
//! windows from last time, and, when its setting asks for it, a layout
//! named `last` kept up to date.
//!
//! It holds policy only. Recording the windows, restoring them, the
//! question at start, the layout files, their checks and the limits are
//! the core's and the plugin host's; with this plugin disabled all of that
//! still works.
//!
//! - [`names`]: layout names, checked before a call.
//! - [`keep_last`]: when the layout `last` is saved.
//! - [`text`]: every sentence the user reads, and what each host error
//!   turns into.
//! - [`glue`]: host calls around them (compiled everywhere so it is
//!   checked; exported only in the WebAssembly build).
//!
//! Build the component with `build.sh` (wasm32-wasip2); the committed
//! `layouts.wasm` is what ships and what the tests load.

#![deny(unsafe_code)]

pub mod glue;
pub mod keep_last;
pub mod names;
pub mod text;

// The export macro's generated code (wit-bindgen's canonical ABI glue) is
// the SDK's; see `crabitty_plugin_sdk::bindings` for its safety argument.
#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod exports {
    use crate::glue::Layouts;
    crabitty_plugin_sdk::export!(Layouts);
}
