//! Windows: embeds the resources of the session executable (manifest, icon,
//! version information) through `crabitty-winres`. Nothing happens for
//! other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new(
        crabitty_winres::brand::SESSION_BINARY_NAME,
        "session daemon",
    )]);
}
