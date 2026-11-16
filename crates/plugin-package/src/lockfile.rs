//! `plugins.lock` in the config directory (owner spec 5.6: "Clients pin by
//! hash in a lockfile"; spec 7.6). Copying the config directory and the
//! lock file to another machine reproduces the same plugin set: `+plugin
//! sync` installs exactly these archives (by hash) when the user asks.

use serde::{Deserialize, Serialize};

/// Current lock file format.
pub const LOCK_FORMAT: u32 = 1;

/// Where an archive came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "at")]
pub enum Source {
    /// A registry base URL.
    Registry(String),
    /// A local file the user installed.
    File(String),
    /// Shipped with the application.
    Bundled,
}

/// One pinned plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockEntry {
    /// Plugin id.
    pub id: String,
    /// Version.
    pub version: String,
    /// SHA-256 of the archive, lower-case hex.
    pub sha256: String,
    /// Source.
    pub source: Source,
}

/// The lock file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockFile {
    /// [`LOCK_FORMAT`].
    pub format: u32,
    /// Entries, sorted by id.
    #[serde(default, rename = "plugin")]
    pub plugins: Vec<LockEntry>,
}

impl LockFile {
    /// Parses the file (at most 1 MiB; callers cap the read).
    pub fn parse(text: &str) -> Result<Self, String> {
        let l: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if l.format != LOCK_FORMAT {
            return Err(format!("lock file format {} is not supported", l.format));
        }
        Ok(l)
    }

    /// Serialises with entries sorted, so the file diffs cleanly.
    pub fn to_toml(&self) -> String {
        let mut l = self.clone();
        l.format = LOCK_FORMAT;
        l.plugins.sort_by(|a, b| a.id.cmp(&b.id));
        toml::to_string(&l).unwrap_or_default()
    }

    /// Adds or replaces the entry for `entry.id`.
    pub fn pin(&mut self, entry: LockEntry) {
        self.plugins.retain(|e| e.id != entry.id);
        self.plugins.push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut l = LockFile::default();
        l.pin(LockEntry {
            id: "dev.example.b".into(),
            version: "1.0.0".into(),
            sha256: "00".repeat(32),
            source: Source::Registry("https://plugins.example".into()),
        });
        l.pin(LockEntry {
            id: "dev.example.a".into(),
            version: "2.0.0".into(),
            sha256: "11".repeat(32),
            source: Source::Bundled,
        });
        let text = l.to_toml();
        let back = LockFile::parse(&text).unwrap();
        assert_eq!(back.plugins[0].id, "dev.example.a");
        assert_eq!(back.plugins.len(), 2);
    }
}
