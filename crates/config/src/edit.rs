//! The lossless editor the settings screen writes through (spec 5.4: "writes
//! to the same TOML file with a lossless editor so comments survive";
//! `docs/specs/daily-driver.md` section 12.4).
//!
//! Rules (fixed here, implemented by work package WP-S with `toml_edit`):
//! - Only the user file is ever written, never the system file or a
//!   `--config` file named on the command line unless it is the user layer.
//! - [`apply_edits`] is pure: original text in, new text out. Comments,
//!   blank lines, key order, quoting style and unrelated tables are kept
//!   byte for byte; a changed value keeps the comment on its line; a new key
//!   is appended to its table (the table is created at the end of the file
//!   when absent); [`EditValue::Unset`] removes the key and its own line
//!   comment, and an emptied table header is kept (the user may have
//!   commented it).
//! - The result is parsed and validated with [`crate::parse_str`] before it
//!   is written; an edit that would make the file invalid is refused.
//! - [`write_user_file`] replaces the file atomically (write a sibling
//!   temporary file, flush, rename over the original; on Windows
//!   `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`), keeps the original's
//!   permissions, and refuses when the file changed since `expected` (the
//!   caller re-reads and re-applies). The watcher then reloads the file like
//!   any other save.

use std::path::Path;

/// A dotted key path: a [`SETTINGS`](crate::SETTINGS) path, or
/// `profile.NAME.KEY`, or `keybinds."CHORD"` (the chord is quoted by the
/// editor as needed).
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    /// The key.
    pub path: Vec<String>,
    /// What to do.
    pub value: EditValue,
}

/// The new value.
#[derive(Clone, Debug, PartialEq)]
pub enum EditValue {
    /// Set to this TOML value.
    Set(toml::Value),
    /// Remove the key (the layer below applies again).
    Unset,
}

/// What the file looked like when the settings screen read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    /// Length in bytes.
    pub len: u64,
    /// 64-bit FNV-1a of the bytes.
    pub hash: u64,
}

/// Why an edit was not applied.
#[derive(Debug)]
pub enum EditError {
    /// The original text is not valid TOML (the user must fix it by hand).
    Unparsable(String),
    /// The path is not a known key.
    UnknownKey(String),
    /// The edited file would not validate; the diagnostics' first message.
    Invalid(String),
    /// The file changed since it was read.
    Changed,
    /// Reading or writing failed.
    Io(std::io::Error),
    /// Skeleton: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparsable(m) => write!(f, "the config file cannot be parsed: {m}"),
            Self::UnknownKey(k) => write!(f, "unknown key `{k}`"),
            Self::Invalid(m) => write!(f, "the change would make the config invalid: {m}"),
            Self::Changed => f.write_str("the config file changed on disk; try again"),
            Self::Io(e) => write!(f, "{e}"),
            Self::NotImplemented => f.write_str("editing the config file is not implemented yet"),
        }
    }
}

impl std::error::Error for EditError {}

/// Applies `edits` to `original`, keeping everything else byte for byte.
///
/// Skeleton: [`EditError::NotImplemented`].
pub fn apply_edits(original: &str, edits: &[Edit]) -> Result<String, EditError> {
    let _ = (original, edits);
    Err(EditError::NotImplemented)
}

/// Reads `path`, applies `edits`, validates and replaces the file
/// atomically. `expected` is the stamp from when the screen read the file
/// (`None`: the file did not exist).
///
/// Skeleton: [`EditError::NotImplemented`].
pub fn write_user_file(
    path: &Path,
    expected: Option<FileStamp>,
    edits: &[Edit],
) -> Result<FileStamp, EditError> {
    let _ = (path, expected, edits);
    Err(EditError::NotImplemented)
}
