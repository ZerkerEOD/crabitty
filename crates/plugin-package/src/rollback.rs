//! Install records and update rules (spec 7.5).

use crabitty_plugin_api::{PluginId, TrustLevel};
use serde::{Deserialize, Serialize};

/// What the host remembers about an installed plugin, beyond its files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// Id.
    pub id: PluginId,
    /// Installed version.
    pub version: semver::Version,
    /// The highest version ever installed (survives a user-chosen
    /// downgrade, so a later update cannot silently go lower again).
    pub highest: semver::Version,
    /// Trust at install.
    pub trust: TrustLevel,
    /// The signing key, pinned (Signed and Trusted).
    pub key: Option<String>,
    /// SHA-256 of the archive, hex (also in the lock file).
    pub archive_sha256: String,
    /// SHA-256 of the component (`entry.component`), hex: the AOT cache
    /// key's first half and the index's `entry_sha256`. `None` for
    /// service plugins.
    #[serde(default)]
    pub entry_sha256: Option<String>,
    /// The signing key was revoked or is no longer endorsed: the plugin
    /// dropped from Trusted to Signed (spec 7.4) and is flagged.
    #[serde(default)]
    pub revoked: bool,
    /// Seconds since the Unix epoch of the install or last update.
    #[serde(default)]
    pub installed_at: u64,
}

/// An update candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Version offered.
    pub version: semver::Version,
    /// Trust it verified at.
    pub trust: TrustLevel,
    /// Its signing key.
    pub key: Option<String>,
}

/// What the user must confirm, or why the update is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheck {
    /// Newer, same or better trust, same key or an endorsed key.
    Allowed,
    /// Same version: nothing to do.
    Current,
    /// Lower than the highest installed: only with an explicit
    /// "install older version" choice and a warning.
    Downgrade,
    /// A Signed plugin changed keys: refused unless the user confirms a
    /// key change (strong warning; the old key is replaced).
    KeyChanged,
    /// The candidate is less trusted than the installed plugin (signed
    /// to unsigned, trusted to signed): treated as a key change.
    TrustDropped,
}

impl UpdateCheck {
    /// What the user is told.
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Allowed => "update allowed",
            Self::Current => "this version is already installed",
            Self::Downgrade => {
                "this is older than a version installed before (install the older version only \
                 if you mean to)"
            }
            Self::KeyChanged => {
                "the package is signed by a different key than the installed version (the \
                 publisher's key changed, or someone else signed it)"
            }
            Self::TrustDropped => {
                "the package is less trusted than the installed version (unsigned, or no longer \
                 endorsed)"
            }
        }
    }
}

/// Applies the rules of spec 7.5.
pub fn check_update(installed: &InstallRecord, cand: &Candidate) -> UpdateCheck {
    if cand.version == installed.version {
        return UpdateCheck::Current;
    }
    if cand.version < installed.highest {
        return UpdateCheck::Downgrade;
    }
    if cand.trust > installed.trust {
        // Ord: Bundled < Trusted < Signed < Unsigned; greater = less trusted.
        return UpdateCheck::TrustDropped;
    }
    if installed.trust == TrustLevel::Signed
        && cand.trust == TrustLevel::Signed
        && cand.key != installed.key
    {
        return UpdateCheck::KeyChanged;
    }
    UpdateCheck::Allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(v: &str, trust: TrustLevel, key: &str) -> InstallRecord {
        InstallRecord {
            id: PluginId::parse("dev.example.x").unwrap(),
            version: v.parse().unwrap(),
            highest: v.parse().unwrap(),
            trust,
            key: Some(key.into()),
            archive_sha256: String::new(),
            entry_sha256: None,
            revoked: false,
            installed_at: 0,
        }
    }

    fn cand(v: &str, trust: TrustLevel, key: &str) -> Candidate {
        Candidate {
            version: v.parse().unwrap(),
            trust,
            key: Some(key.into()),
        }
    }

    #[test]
    fn rules() {
        let r = rec("1.2.0", TrustLevel::Signed, "A");
        assert_eq!(
            check_update(&r, &cand("1.3.0", TrustLevel::Signed, "A")),
            UpdateCheck::Allowed
        );
        assert_eq!(
            check_update(&r, &cand("1.2.0", TrustLevel::Signed, "A")),
            UpdateCheck::Current
        );
        assert_eq!(
            check_update(&r, &cand("1.1.9", TrustLevel::Signed, "A")),
            UpdateCheck::Downgrade
        );
        assert_eq!(
            check_update(&r, &cand("1.3.0", TrustLevel::Signed, "B")),
            UpdateCheck::KeyChanged
        );
        assert_eq!(
            check_update(&r, &cand("1.3.0", TrustLevel::Unsigned, "A")),
            UpdateCheck::TrustDropped
        );
        assert_eq!(
            check_update(&r, &cand("1.3.0", TrustLevel::Trusted, "B")),
            UpdateCheck::Allowed
        );
        let mut d = rec("1.0.0", TrustLevel::Trusted, "A");
        d.highest = "2.0.0".parse().unwrap();
        assert_eq!(
            check_update(&d, &cand("1.5.0", TrustLevel::Trusted, "A")),
            UpdateCheck::Downgrade
        );
    }
}
