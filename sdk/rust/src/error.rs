//! The error every host call can return.

use crate::generated::crabitty::plugin::types as wit;

/// Why a host call failed (the WIT `error` variant).
///
/// `Display` gives `<case>` or `<case>: <message>` (`denied: ui.notify`,
/// `gone`), the same text as the Go SDK's `Error()`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Error {
    /// The capability the call needs is not granted (its name).
    Denied(String),
    /// An argument is malformed or over a limit (what was wrong).
    Invalid(String),
    /// The pane, tab, window, prompt or panel no longer exists.
    Gone,
    /// A rate limit was hit; the call may be retried later.
    Limited,
    /// A storage quota is full.
    Quota,
    /// The user declined.
    Cancelled,
    /// Not available on this platform, build or trust level (why).
    Unsupported(String),
    /// Anything else (a message for the plugin's log).
    Other(String),
}

impl Error {
    /// The case's WIT name (`denied`, `invalid`, ...).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Denied(_) => "denied",
            Self::Invalid(_) => "invalid",
            Self::Gone => "gone",
            Self::Limited => "limited",
            Self::Quota => "quota",
            Self::Cancelled => "cancelled",
            Self::Unsupported(_) => "unsupported",
            Self::Other(_) => "other",
        }
    }

    /// The case's message, for the cases that carry one.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Denied(m) | Self::Invalid(m) | Self::Unsupported(m) | Self::Other(m) => Some(m),
            _ => None,
        }
    }

    /// Whether this is [`Error::Denied`].
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Denied(_))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.message() {
            Some(m) => write!(f, "{}: {m}", self.kind()),
            None => f.write_str(self.kind()),
        }
    }
}

impl std::error::Error for Error {}

impl From<wit::Error> for Error {
    fn from(e: wit::Error) -> Self {
        match e {
            wit::Error::Denied(m) => Self::Denied(m),
            wit::Error::Invalid(m) => Self::Invalid(m),
            wit::Error::Gone => Self::Gone,
            wit::Error::Limited => Self::Limited,
            wit::Error::Quota => Self::Quota,
            wit::Error::Cancelled => Self::Cancelled,
            wit::Error::Unsupported(m) => Self::Unsupported(m),
            wit::Error::Other(m) => Self::Other(m),
        }
    }
}

/// The result of a host call.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Converts a generated result.
pub(crate) fn r<T>(x: std::result::Result<T, wit::Error>) -> Result<T> {
    x.map_err(Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_the_canonical_text() {
        assert_eq!(
            Error::Denied("ui.notify".into()).to_string(),
            "denied: ui.notify"
        );
        assert_eq!(Error::Gone.to_string(), "gone");
        assert_eq!(Error::Unsupported("x".into()).to_string(), "unsupported: x");
        assert_eq!(Error::from(wit::Error::Quota), Error::Quota);
    }
}
