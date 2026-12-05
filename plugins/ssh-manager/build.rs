//! Windows: embeds the resources of the SSH manager plugin's program (manifest, icon,
//! version information) through `crabitty-winres`. Nothing happens for
//! other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new("ssh-manager", "SSH manager plugin")]);
}
