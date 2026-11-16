//! Embeds the About animation only when the owner-approved asset exists
//! at the path daily-driver spec 17 names (`assets/about/avatar.gif` at
//! the workspace root): sets the `about_avatar` cfg and `ABOUT_AVATAR_PATH`
//! for `include_bytes!`. Without the file nothing is embedded and the
//! dialog shows its text only. Nothing is downloaded.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(about_avatar)");
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let asset = dir.join("../../assets/about/avatar.gif");
    // A missing path would rerun this script on every build, so only an
    // existing directory is watched (adding `assets/` later is noticed
    // through `build.rs` changes or a clean build).
    println!("cargo::rerun-if-changed=build.rs");
    for watched in [dir.join("../../assets/about"), dir.join("../../assets")] {
        if watched.is_dir() {
            println!("cargo::rerun-if-changed={}", watched.display());
            break;
        }
    }
    if asset.is_file() {
        println!("cargo::rustc-cfg=about_avatar");
        println!("cargo::rustc-env=ABOUT_AVATAR_PATH={}", asset.display());
    }
}
