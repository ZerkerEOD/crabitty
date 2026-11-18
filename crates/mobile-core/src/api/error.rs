//! The two error types of the interface (mobile spec 11.2).

/// Every error a core call returns. Messages are the core's own plain
/// sentences (5.3 item 4); a service's refusal text is never shown (8.2
/// item 6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Error)]
pub enum CoreError {
    /// Malformed URI, code, URL or argument.
    Invalid {
        /// What was wrong.
        message: String,
    },
    /// Network, DNS or a timeout.
    Unreachable {
        /// What failed.
        message: String,
    },
    /// The daemon or a service refused (fixed texts, 8.2).
    Refused {
        /// Why.
        message: String,
    },
    /// The pinned key did not match (6.5).
    KeyChanged {
        /// The host (daemon key id).
        host: String,
    },
    /// An invitation or ticket expired.
    Expired {
        /// What expired.
        message: String,
    },
    /// Already paired with another key.
    Exists {
        /// Details.
        message: String,
    },
    /// A limit was reached.
    Limited {
        /// Which.
        message: String,
    },
    /// An input or intent on a read-only attachment.
    ReadOnly,
    /// The host is not paired.
    NotPaired {
        /// The host id given.
        host: String,
    },
    /// A foreign trait failed (keystore, signer, trust).
    Platform {
        /// What failed.
        message: String,
    },
    /// A state file is damaged or unwritable.
    Storage {
        /// Which and why.
        message: String,
    },
    /// W0 stubs only: the owning package has not filled this in yet.
    NotImplemented,
    /// A bug or an impossible state.
    Internal {
        /// Details.
        message: String,
    },
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { message }
            | Self::Unreachable { message }
            | Self::Refused { message }
            | Self::Expired { message }
            | Self::Exists { message }
            | Self::Limited { message }
            | Self::Platform { message }
            | Self::Storage { message }
            | Self::Internal { message } => f.write_str(message),
            Self::KeyChanged { .. } => {
                f.write_str("the host's key changed: forget it and pair again")
            }
            Self::ReadOnly => f.write_str("this pairing is view only"),
            Self::NotPaired { .. } => f.write_str("this host is not paired"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for CoreError {}

impl CoreError {
    /// `Internal` with `message`.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }

    /// `Platform` with `message`.
    #[must_use]
    pub fn platform(message: impl Into<String>) -> Self {
        Self::Platform {
            message: message.into(),
        }
    }
}

/// What a foreign trait (implemented by a shell) reports.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Error)]
pub enum PlatformError {
    /// The facility is missing (no keystore, no Secure Enclave, ...).
    Unavailable {
        /// Details.
        message: String,
    },
    /// The user cancelled.
    Cancelled,
    /// Permission denied.
    Denied {
        /// Details.
        message: String,
    },
    /// Anything else.
    Failed {
        /// Details.
        message: String,
    },
}

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable { message } => write!(f, "unavailable: {message}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Denied { message } => write!(f, "denied: {message}"),
            Self::Failed { message } => write!(f, "failed: {message}"),
        }
    }
}

impl std::error::Error for PlatformError {}

/// A foreign implementation threw something other than a `PlatformError`
/// (UniFFI's requirement for errors of foreign traits).
impl From<uniffi::UnexpectedUniFFICallbackError> for PlatformError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed { message: e.reason }
    }
}

impl From<PlatformError> for CoreError {
    fn from(e: PlatformError) -> Self {
        Self::Platform {
            message: e.to_string(),
        }
    }
}
