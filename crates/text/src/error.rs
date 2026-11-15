//! Errors.

use std::fmt;
use std::path::PathBuf;

/// What can go wrong in the text stack. Every variant is recoverable: the
/// caller falls back (to the last good font, to a fallback face, or to the
/// replacement box) and never panics.
#[derive(Debug)]
#[non_exhaustive]
pub enum TextError {
    /// Not implemented yet (Phase 2 skeleton).
    Unimplemented(&'static str),
    /// A font file could not be read or mapped.
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The file is not a usable font, or the face index does not exist.
    InvalidFont {
        /// The file.
        path: PathBuf,
        /// What the parser reported.
        reason: String,
    },
    /// None of the configured families exists and no system monospace face
    /// was found.
    NoUsableFace,
    /// Background discovery failed (for example fontconfig is missing).
    Discovery(String),
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::InvalidFont { path, reason } => write!(f, "{}: {reason}", path.display()),
            Self::NoUsableFace => f.write_str("no usable monospace font face found"),
            Self::Discovery(msg) => write!(f, "font discovery failed: {msg}"),
        }
    }
}

impl std::error::Error for TextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
