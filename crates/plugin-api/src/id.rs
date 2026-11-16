//! Plugin and action identifiers (spec 5.2).
//!
//! A plugin id is reverse-DNS: at least three dot-separated segments of
//! `[a-z0-9][a-z0-9-]*`, 5 to 64 bytes (`dev.example.ssh-manager`). A
//! plugin's action is addressed as `<plugin-id>.<action-name>`, where the
//! action name is 1 to 32 bytes of `[a-z0-9_-]` without dots, so the owning
//! plugin is everything before the last dot. Both forms are valid
//! namespaced ids for the config's `ActionRef` (daily-driver spec 6.2).

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Longest plugin id.
pub const MAX_PLUGIN_ID: usize = 64;
/// Longest action name.
pub const MAX_ACTION_NAME: usize = 32;

/// Why an identifier is invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdError(pub String);

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IdError {}

/// A validated plugin id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PluginId(String);

impl PluginId {
    /// Validates `s`.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let bad = |why: &str| Err(IdError(format!("plugin id {:?}: {why}", clip(s))));
        if s.len() < 5 || s.len() > MAX_PLUGIN_ID {
            return bad("must be 5 to 64 bytes");
        }
        let segments: Vec<&str> = s.split('.').collect();
        if segments.len() < 3 {
            return bad("needs at least three dot-separated parts (reverse DNS)");
        }
        for seg in segments {
            let mut bytes = seg.bytes();
            match bytes.next() {
                Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit() => {}
                _ => return bad("each part starts with a-z or 0-9"),
            }
            if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return bad("parts contain only a-z, 0-9 and '-'");
            }
        }
        Ok(Self(s.to_owned()))
    }

    /// The id.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The fully qualified action id `<self>.<name>`.
    pub fn action(&self, name: &ActionName) -> String {
        format!("{}.{}", self.0, name.0)
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for PluginId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PluginId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// A validated action name (the part after the plugin id).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ActionName(String);

impl ActionName {
    /// Validates `s`.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        if s.is_empty() || s.len() > MAX_ACTION_NAME {
            return Err(IdError(format!("action name {:?}: 1 to 32 bytes", clip(s))));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(IdError(format!(
                "action name {:?}: only a-z, 0-9, '_' and '-'",
                clip(s)
            )));
        }
        Ok(Self(s.to_owned()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for ActionName {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ActionName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Splits a fully qualified plugin action id into plugin id and action name.
pub fn split_action(full: &str) -> Option<(PluginId, ActionName)> {
    let (plugin, name) = full.rsplit_once('.')?;
    Some((PluginId::parse(plugin).ok()?, ActionName::parse(name).ok()?))
}

/// At most 80 bytes of untrusted text for an error message.
pub(crate) fn clip(s: &str) -> &str {
    let mut end = s.len().min(80);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_ids() {
        for ok in ["dev.example.ssh", "io.x.y", "com.a1.b-2.c3"] {
            PluginId::parse(ok).unwrap();
        }
        for bad in [
            "",
            "a.b",
            "dev.example",
            "Dev.example.x",
            "dev..x",
            "dev.-x.y",
            "dev.ex_ample.y",
            "dev.example.x/",
            &"a.".repeat(40),
        ] {
            assert!(PluginId::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn actions() {
        let (p, a) = split_action("dev.example.ssh.connect").unwrap();
        assert_eq!(p.as_str(), "dev.example.ssh");
        assert_eq!(a.as_str(), "connect");
        assert_eq!(p.action(&a), "dev.example.ssh.connect");
        assert!(split_action("connect").is_none());
        assert!(split_action("dev.example.CONNECT").is_none());
    }
}
