//! Windows build steps for the three programs of this package. Nothing
//! happens for other targets.
//!
//! 1. The resources of each program, written by `crabitty-winres`: the
//!    application manifest generated from the brand crate (its settings
//!    and sources are listed in that crate), the icon, and the version
//!    information with the program's own description and the file name it
//!    is installed under. The console build is installed as
//!    `<launcher>.com` beside the launcher's `.exe`, so that a console
//!    finds it first.
//! 2. Release builds (of the main executable only) use the GUI subsystem
//!    (no console window flashes when started from Explorer),
//!    set through the linker so `main.rs` stays platform-neutral:
//!    `/SUBSYSTEM:WINDOWS` with the console entry point `mainCRTStartup`
//!    (Rust's `main` is unchanged). `--version`, `--help` and argument
//!    errors then go through `AttachConsole(ATTACH_PARENT_PROCESS)`:
//!    `main` calls `crabitty_shell_windows::attach_parent_console` first.
//!    Debug builds keep the console subsystem (and so a console window
//!    when started from Explorer).

use std::env;

use crabitty_brand::{BINARY_NAME, CONSOLE_BINARY_NAME, HELPER_BINARY_NAME};
use crabitty_winres::Program;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    crabitty_winres::embed(&[
        Program::new(BINARY_NAME, ""),
        Program::new(HELPER_BINARY_NAME, "helper"),
        Program::new(CONSOLE_BINARY_NAME, "for the console")
            .installed_as(&format!("{BINARY_NAME}.com")),
    ]);
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc && env::var("PROFILE").as_deref() == Ok("release") {
        // The main executable only: the helper and the console build are
        // console programs.
        println!("cargo:rustc-link-arg-bin={BINARY_NAME}=/SUBSYSTEM:WINDOWS");
        println!("cargo:rustc-link-arg-bin={BINARY_NAME}=/ENTRY:mainCRTStartup");
    }
}
