//! Trust levels (spec 7.3; owner spec 5.6 "Trust model").
//!
//! The owner spec names three levels: Core, Trusted and Untrusted. We split
//! Untrusted into [`TrustLevel::Signed`] (a valid signature by a key that
//! is not endorsed: the key is pinned at install, so updates must come from
//! the same key) and [`TrustLevel::Unsigned`] (no signature, or a local
//! development directory). Both behave as "Untrusted" for prompts, badges
//! and `plugins.allow_untrusted`.

use serde::{Deserialize, Serialize};

/// How far a plugin is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// Shipped with the application in its install prefix (owner spec:
    /// "Core"). Enabled by default, can be disabled.
    Bundled,
    /// Signed by a publisher key the project root key endorses (owner spec:
    /// "Trusted").
    Trusted,
    /// Signed by a key that is not endorsed (owner spec: "Untrusted"; the
    /// key is pinned for updates).
    Signed,
    /// No valid signature, or loaded from a development directory (owner
    /// spec: "Untrusted").
    Unsigned,
}

impl TrustLevel {
    /// Owner spec "Untrusted": warning before install, badge, high-risk
    /// capabilities confirmed one by one, blocked by
    /// `plugins.allow_untrusted = false`.
    pub fn is_untrusted(self) -> bool {
        matches!(self, Self::Signed | Self::Unsigned)
    }

    /// Short label for badges and `+plugin list`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::Trusted => "trusted",
            Self::Signed => "signed (not endorsed)",
            Self::Unsigned => "unsigned",
        }
    }

    /// Whether a service-tier plugin at this level may start when the OS
    /// sandbox is weaker than required (no Landlock on Linux; spec 8.4).
    pub fn may_run_unsandboxed_service(self) -> bool {
        matches!(self, Self::Bundled | Self::Trusted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_levels() {
        assert!(!TrustLevel::Bundled.is_untrusted());
        assert!(!TrustLevel::Trusted.is_untrusted());
        assert!(TrustLevel::Signed.is_untrusted());
        assert!(TrustLevel::Unsigned.is_untrusted());
        assert!(!TrustLevel::Unsigned.may_run_unsandboxed_service());
    }
}
