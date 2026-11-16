//! API versions and the manifest's `api` range (spec 6.10).
//!
//! The host implements one API version, [`API_VERSION`]. A manifest names
//! the oldest API it needs as `api = "1.0"` (any 1.x from 1.0) or, while the
//! API is a pre-release, the exact pre-release (`api = "1.0.0-draft.1"`):
//! pre-releases promise nothing, so they match only themselves. A plugin
//! built for 1.N runs on a host with 1.M for every M ≥ N (additive
//! evolution); never across major versions.

use std::fmt;

use semver::Version;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The API version this build implements (the WIT package version).
pub const API_VERSION: &str = "1.0.0-draft.1";

/// The host's API version, parsed.
pub fn host_api() -> Version {
    // The constant is checked by a test; a literal that fails to parse is a
    // build error caught there, so fall back to 0.0.0 rather than panic.
    Version::parse(API_VERSION).unwrap_or(Version::new(0, 0, 0))
}

/// The manifest's `api` field.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ApiRange {
    /// `"MAJOR.MINOR"`: this or any later minor of the major.
    Minor {
        /// Major.
        major: u64,
        /// Lowest minor.
        minor: u64,
    },
    /// An exact pre-release (`"1.0.0-draft.1"`).
    Exact(Version),
}

impl ApiRange {
    /// Parses `"1.0"` or an exact pre-release version.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > 64 {
            return Err("api: at most 64 bytes".into());
        }
        if let Ok(v) = Version::parse(s) {
            if v.pre.is_empty() {
                return Err(format!(
                    "api {s:?}: write MAJOR.MINOR (\"{}.{}\") for a released API",
                    v.major, v.minor
                ));
            }
            return Ok(Self::Exact(v));
        }
        let (maj, min) = s
            .split_once('.')
            .ok_or_else(|| format!("api {:?}: expected MAJOR.MINOR", crate::id::clip(s)))?;
        let num = |p: &str| -> Result<u64, String> {
            if p.is_empty() || p.len() > 6 || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "api {:?}: expected MAJOR.MINOR",
                    crate::id::clip(s)
                ));
            }
            p.parse().map_err(|_| "api: number too large".to_owned())
        };
        Ok(Self::Minor {
            major: num(maj)?,
            minor: num(min)?,
        })
    }

    /// Whether a host implementing `host` runs this plugin.
    pub fn accepts(&self, host: &Version) -> bool {
        match self {
            Self::Exact(v) => v == host,
            Self::Minor { major, minor } => {
                host.pre.is_empty() && host.major == *major && host.minor >= *minor
            }
        }
    }
}

impl fmt::Display for ApiRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Minor { major, minor } => write!(f, "{major}.{minor}"),
            Self::Exact(v) => write!(f, "{v}"),
        }
    }
}

impl Serialize for ApiRange {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ApiRange {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_version_parses() {
        assert_eq!(host_api().to_string(), API_VERSION);
    }

    #[test]
    fn ranges() {
        let v = |s: &str| Version::parse(s).unwrap();
        let r = ApiRange::parse("1.2").unwrap();
        assert!(r.accepts(&v("1.2.0")));
        assert!(r.accepts(&v("1.7.3")));
        assert!(!r.accepts(&v("1.1.9")));
        assert!(!r.accepts(&v("2.0.0")));
        assert!(!r.accepts(&v("1.2.0-draft.1")));
        let d = ApiRange::parse(API_VERSION).unwrap();
        assert!(d.accepts(&host_api()));
        assert!(!d.accepts(&v("1.0.0-draft.2")));
        for bad in ["", "1", "1.0.0", "x.y", "1.-1", "99999999.0"] {
            assert!(ApiRange::parse(bad).is_err(), "{bad:?}");
        }
    }
}
