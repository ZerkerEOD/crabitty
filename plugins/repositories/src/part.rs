//! The plugin part: palette entry, key, menus, settings, the branch mark.
//! Runs in the plugin's box; never reads a repository itself.
//! r10: part fills this (second wave).

use std::process::ExitCode;

/// Runs the service until the host ends it.
pub fn main() -> ExitCode {
    eprintln!(
        "repositories: a plugin that the application starts; to open the screen, give `screen`"
    );
    ExitCode::from(2)
}
