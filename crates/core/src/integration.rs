//! Shell integration: injecting our scripts without editing the user's
//! files (`docs/specs/daily-driver.md` section 7; owner spec 5.5).
//!
//! The scripts live in `crates/core/shell-integration/` (added by work
//! package WP-I) and are compiled into the binary. Before a pane spawns a
//! recognised shell, [`prepare`] writes them, once per content hash, into a
//! private directory (`$XDG_RUNTIME_DIR/<DIR_NAME>/shell-integration/<hash>/`,
//! mode 0700, owner checked; Windows `%LOCALAPPDATA%\<DIR_NAME>\
//! shell-integration\<hash>\`) and returns how to change the command:
//!
//! | Shell | Injection |
//! |---|---|
//! | bash | `--rcfile <dir>/bash/<DIR_NAME>.bash`; the script sources the files bash would have read |
//! | zsh | `ZDOTDIR=<dir>/zsh`, the user's `ZDOTDIR` saved in `<ENV_PREFIX>_ZSH_ZDOTDIR` and restored by our `.zshenv` |
//! | fish | `<dir>` prepended to `XDG_DATA_DIRS` (fish reads `fish/vendor_conf.d`) |
//! | PowerShell | `-NoExit -Command ". '<dir>\<DIR_NAME>.ps1'"` appended when the user gave no `-Command`/`-File` |
//! | nushell | `<dir>` prepended to `XDG_DATA_DIRS` (vendor autoload directory) |
//! | cmd | `PROMPT` set to emit OSC 133 marks, only when unset |
//!
//! `<DIR_NAME>` and `<ENV_PREFIX>` are `hermitty_brand::DIR_NAME` and
//! `hermitty_brand::ENV_PREFIX`.
//!
//! **Skeleton status.** Types fixed; [`prepare`] returns
//! [`Injection::none`] until work package WP-I.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::profile::ShellKind;

/// Changes to a pane's command line and environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Injection {
    /// Arguments inserted before the user's arguments.
    pub prepend_args: Vec<OsString>,
    /// Arguments appended after them.
    pub append_args: Vec<OsString>,
    /// Variables set (after the user's `shell.env`, so the user can still
    /// override them deliberately).
    pub set_env: Vec<(OsString, OsString)>,
    /// The script directory, if one was written.
    pub dir: Option<PathBuf>,
}

impl Injection {
    /// No change.
    pub fn none() -> Self {
        Self::default()
    }
}

/// Why the scripts could not be prepared (the pane starts without them and
/// the reason is logged once).
#[derive(Debug)]
pub enum IntegrationError {
    /// No private directory could be made or verified.
    Directory(std::io::Error),
    /// Writing a script failed.
    Write(std::io::Error),
}

impl std::fmt::Display for IntegrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(e) => write!(f, "shell integration directory: {e}"),
            Self::Write(e) => write!(f, "shell integration script: {e}"),
        }
    }
}

impl std::error::Error for IntegrationError {}

/// The injection for `kind` started with `args` (the user's arguments, used
/// to detect PowerShell's `-Command`/`-File` and bash's `--rcfile`, which
/// turn injection off).
///
/// Skeleton: [`Injection::none`].
pub fn prepare(kind: ShellKind, args: &[String]) -> Result<Injection, IntegrationError> {
    let _ = (kind, args);
    Ok(Injection::none())
}
