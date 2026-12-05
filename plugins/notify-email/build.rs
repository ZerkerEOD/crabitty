//! Windows: embeds the resources of the e-mail notification plugin's program (manifest, icon,
//! version information) through `crabitty-winres`. Nothing happens for
//! other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new("notify-email", "e-mail notification plugin")]);
}
