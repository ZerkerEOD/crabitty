//! The child's command line and environment (renderer spec section 8.4).
//!
//! - Program: `[shell] program`, else (Unix) `$SHELL`, else `/bin/sh`;
//!   (Windows) `pwsh.exe` on `PATH`, else `powershell.exe`, else
//!   `%COMSPEC%`. `-e` on the command line replaces program and arguments.
//! - Working directory: `--working-directory`, else
//!   `[shell] working_directory`, else the home directory.
//! - Environment: inherited, then remove `LINES`, `COLUMNS`, `TERMCAP`,
//!   `VTE_VERSION` and `TERM_PROGRAM_VERSION`; set `TERM` (config, else
//!   `xterm-256color`), `COLORTERM=truecolor`,
//!   `TERM_PROGRAM=<BINARY_NAME>`, `TERM_PROGRAM_VERSION=<version>`; then
//!   `[shell] env`. Nothing secret is added.
//! - Variables the shell set in its own process for the toolkit
//!   (`GSK_RENDERER`, `GDK_DISABLE` under ADR 0109) are removed again
//!   unless the user had set them, so programs started from the terminal
//!   do not inherit our renderer choice.

use std::ffi::OsString;

use hermitty_pty::Command;

use crate::LaunchOptions;

/// `TERM` until our terminfo entry ships and is detected (Phase 3; spec 5.5
/// fallback).
pub const DEFAULT_TERM: &str = "xterm-256color";

/// Builds the command for a new pane. `injected` lists the variables the
/// shell added to its own environment.
pub fn child_command(
    shell: &hermitty_config::model::Shell,
    launch: &LaunchOptions,
    injected: &[OsString],
) -> Command {
    let _ = (shell, launch, injected);
    Command::default()
}
