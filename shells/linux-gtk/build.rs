//! Sets `about_avatar` when the About animation asset is present
//! (daily-driver spec 17: `assets/about/avatar.gif`, added only after the
//! owner approves its licence). Without it the About window shows no
//! picture.
//!
//! Cargo reruns this script when the asset (or, while it is missing, the
//! `assets` directory or this file) changes; a missing path is never
//! named, because Cargo treats it as changed on every build.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(about_avatar)");
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo");
    let root = std::path::Path::new(&manifest).join("../..");
    let assets = root.join("assets");
    let asset = assets.join("about/avatar.gif");
    println!("cargo::rerun-if-changed=build.rs");
    if asset.is_file() {
        println!("cargo::rerun-if-changed={}", asset.display());
        println!("cargo::rustc-cfg=about_avatar");
    } else if assets.is_dir() {
        println!("cargo::rerun-if-changed={}", assets.display());
    }
}
