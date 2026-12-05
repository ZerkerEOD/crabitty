//! Windows: embeds the resources of the plugin tool (manifest, icon,
//! version information) through `crabitty-winres`. Nothing happens for
//! other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new(
        crabitty_winres::brand::PLUGIN_TOOL_BINARY_NAME,
        "plugin tool",
    )]);
}
