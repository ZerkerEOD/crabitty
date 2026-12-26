//! The screen: the guardian, the loop, drawing, keys, opening things.
//! r10: screen fills this.

use std::ffi::OsString;
use std::process::ExitCode;

/// Runs the screen role. `args` are the arguments after `screen`:
/// `[--at FOLDER] [--page activity]`, and the guardian's own inner word.
pub fn main(args: Vec<OsString>) -> ExitCode {
    let _ = args;
    eprintln!("repositories: the screen is not built yet");
    ExitCode::from(1)
}
