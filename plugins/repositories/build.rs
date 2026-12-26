//! Windows: embeds the resources of the Repositories plugin's program
//! (manifest, icon, version information) through the winres crate. Nothing
//! happens for other targets.

use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[Program::new("repositories", "repositories plugin")]);
}
