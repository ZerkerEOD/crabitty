//! Sources, layering, parsing and validation.

use std::fmt;
use std::path::PathBuf;

use crate::Config;

/// A config layer, lowest precedence first (spec 5.4). Phase 2 loads
/// `Defaults`, `System`, `User` and `CommandLine`; Phase 3 adds `Profile`
/// (per shell, host or directory) and `Session` between `User` and
/// `CommandLine` without changing this order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Layer {
    /// Built-in defaults ([`Config::default`]).
    Defaults,
    /// `/etc/xdg/<dir>/config.toml` (first entry of `XDG_CONFIG_DIRS`);
    /// Windows `%PROGRAMDATA%\<dir>\config.toml`.
    System,
    /// `$XDG_CONFIG_HOME/<dir>/config.toml` (else `~/.config/...`);
    /// Windows `%APPDATA%\<dir>\config.toml`. Or the `--config` path.
    User,
    /// A named profile (Phase 3).
    Profile(String),
    /// Session overrides (Phase 3).
    Session,
    /// `-o key=value` options from the command line.
    CommandLine,
}

/// Where the layers come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    /// System file, if it exists.
    pub system: Option<PathBuf>,
    /// User file (it need not exist yet; the watcher watches its
    /// directory).
    pub user: Option<PathBuf>,
    /// `key.path=value` overrides, value in TOML syntax.
    pub overrides: Vec<String>,
}

impl Sources {
    /// The platform's default locations for the directory named by
    /// `hermitty_brand::DIR_NAME`, plus `explicit_user` (`--config`) when
    /// given, which replaces the user file. Reads environment variables
    /// only; no file system access.
    pub fn platform_default(explicit_user: Option<PathBuf>) -> Self {
        Self {
            system: None,
            user: explicit_user,
            overrides: Vec::new(),
        }
    }

    /// The directories the watcher watches (each existing parent of a
    /// source file; editors replace files by rename, so files are not
    /// watched directly).
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// Error or warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Severity {
    /// The file was rejected; the previous snapshot stays in force.
    Error,
    /// Applied, but something was ignored (an unknown key).
    Warning,
}

/// A located message (spec 5.4: "a non-blocking error with line and
/// column").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// Which layer.
    pub layer: Layer,
    /// The file, for file layers.
    pub file: Option<PathBuf>,
    /// 1-based line; 0 when unknown.
    pub line: u32,
    /// 1-based column in characters; 0 when unknown.
    pub column: u32,
    /// Human-readable message.
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}:", file.display())?;
        }
        if self.line > 0 {
            write!(f, "{}:{}:", self.line, self.column)?;
        }
        write!(f, " {}", self.message)
    }
}

/// A successful load.
#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    /// The resolved configuration.
    pub config: Config,
    /// Warnings (unknown keys, deprecated values).
    pub warnings: Vec<Diagnostic>,
}

/// A rejected load: at least one [`Severity::Error`].
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    /// Every diagnostic found, errors first.
    pub diagnostics: Vec<Diagnostic>,
}

/// Loads, merges and validates every layer.
///
/// Rules (renderer spec section 11.3):
/// - A missing file is not an error. An unreadable file is.
/// - Tables merge key by key; arrays and scalar values replace.
/// - Unknown keys are warnings, so a newer config works with an older
///   build. Wrong types, out-of-range values and unparsable TOML are
///   errors, and any error rejects the whole load (all or nothing).
/// - Files are read with a size cap of 1 MiB (config is attacker-reachable
///   through dotfile repositories).
pub fn load(sources: &Sources) -> Result<Loaded, Rejected> {
    let _ = sources;
    Ok(Loaded {
        config: Config::default(),
        warnings: Vec::new(),
    })
}

/// Parses one TOML document as a full layer, for tests and for the
/// settings screen (Phase 3).
pub fn parse_str(text: &str, layer: Layer) -> Result<Loaded, Rejected> {
    let _ = (text, layer);
    Err(Rejected {
        diagnostics: Vec::new(),
    })
}
