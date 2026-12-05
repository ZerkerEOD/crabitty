//! The helper program: plugins, the audit log's offline checks, theme
//! import and the terminal description, behind one short command with
//! its own help (`crabitty_launch::helper`). Windows, tabs, sessions and
//! the daemon stay with the main executable.
//!
//! A console program on every system: the build script gives the window
//! subsystem to the main executable only.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;

use crabitty_launch::helper;

fn main() -> ExitCode {
    // The uid rule: one account, before anything else.
    if let Err(m) = crabitty_privilege::uid::check() {
        eprintln!("{}: {m}", crabitty_brand::HELPER_BINARY_NAME);
        return ExitCode::FAILURE;
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // The audit log's folders are looked up only for its commands (as
    // root, the lookup may say on standard error which variables it set
    // aside).
    let defaults = if args.iter().any(|a| a == "audit") {
        helper::default_audit_folders()
    } else {
        None
    };
    let defaults = defaults.as_ref().map(|d| d.as_slice());
    helper::run(helper::plan(&args, defaults), defaults)
}
