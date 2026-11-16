//! Errors.

use std::fmt;

/// Failures surfaced to the shell. The shell shows them in the window (a
/// pane that could not start) or on standard error (no window yet).
#[derive(Debug)]
#[non_exhaustive]
pub enum CoreError {
    /// Not implemented yet (Phase 2 skeleton).
    Unimplemented(&'static str),
    /// The PTY or the program could not start.
    Pty(hermitty_pty::PtyError),
    /// No usable font.
    Text(hermitty_text::TextError),
    /// The configuration was rejected at startup (defaults are used and the
    /// diagnostics shown).
    Config(hermitty_config::Rejected),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
            Self::Pty(e) => e.fmt(f),
            Self::Text(e) => e.fmt(f),
            Self::Config(r) => {
                f.write_str("invalid configuration")?;
                for d in &r.diagnostics {
                    write!(f, "\n{d}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for CoreError {}

impl From<hermitty_pty::PtyError> for CoreError {
    fn from(e: hermitty_pty::PtyError) -> Self {
        Self::Pty(e)
    }
}

impl From<hermitty_text::TextError> for CoreError {
    fn from(e: hermitty_text::TextError) -> Self {
        Self::Text(e)
    }
}
