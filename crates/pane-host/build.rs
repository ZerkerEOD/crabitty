//! Windows: embeds the resources of the pane host (manifest, icon,
//! version information) through `crabitty-winres`. Nothing happens for
//! other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new(
        crabitty_winres::brand::PANE_HOST_BINARY_NAME,
        "pane host",
    )]);
}
