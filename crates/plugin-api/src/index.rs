//! The manifest index (spec 4.1): one file the GUI reads after its first
//! frame, so installed plugins cost one small read at start and nothing
//! else. It holds every installed plugin's parsed manifest, its trust level,
//! whether it is enabled, the hashes the AOT cache is keyed by, and the
//! dynamic contributions a plugin made last time (palette entries,
//! profiles), so those exist before the plugin activates.
//!
//! Format: [`INDEX_MAGIC`], a little-endian `u32` [`INDEX_VERSION`], then
//! the postcard encoding of [`ManifestIndex`]. A file with another magic or
//! version, or that fails to decode, is ignored and rebuilt from the plugin
//! directories (never an error the user sees). The index is a cache: the
//! plugin directories and the install records are the truth, and a
//! background check after the first frame compares every entry's
//! [`FileStamp`] with the file on disk.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::manifest::Manifest;
use crate::trust::TrustLevel;

/// First bytes of the index file.
pub const INDEX_MAGIC: [u8; 8] = *b"HTPLGIDX";
/// Layout version; bumped whenever [`ManifestIndex`] or [`Manifest`]
/// changes shape (4: the manifest's `[[views]]` and `part_of`; 5: a
/// choice setting's labels and a served channel's `peers`; 6: a service's
/// macOS executable; 7: the manifest's `[[share]]` and a profile's ssh
/// facts).
pub const INDEX_VERSION: u32 = 7;
/// Largest index file read (64 plugins at the manifest maximum plus
/// dynamic entries fit comfortably).
pub const MAX_INDEX_BYTES: u64 = 16 << 20;

/// Size and modification time of a file, to notice changes without
/// reading it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    /// Bytes.
    pub len: u64,
    /// Modification time, nanoseconds since the Unix epoch (0 if unknown).
    pub mtime_ns: u128,
}

impl FileStamp {
    /// The stamp of `path` now.
    pub fn of(path: &Path) -> std::io::Result<Self> {
        let md = std::fs::metadata(path)?;
        let mtime_ns = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Ok(Self {
            len: md.len(),
            mtime_ns,
        })
    }
}

/// A palette entry a plugin set last time (`palette.set-entries`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedEntry {
    /// Action name of this plugin.
    pub action: String,
    /// Argument.
    pub argument: Option<String>,
    /// Title.
    pub title: String,
    /// Keywords.
    pub keywords: String,
}

/// A profile a plugin contributed last time (`profiles.set-profiles`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedProfile {
    /// Name (shown as `<plugin name>: <name>`).
    pub name: String,
    /// Program and arguments.
    pub argv: Vec<String>,
    /// Starting directory.
    pub cwd: Option<String>,
    /// Extra environment.
    pub env: Vec<(String, String)>,
    /// Palette keywords.
    pub keywords: String,
    /// Theme.
    pub theme: Option<String>,
    /// The ssh facts of a profile contributed with `profiles2` (API 1.6):
    /// `argv` is then the plain connection the host built.
    pub ssh: Option<CachedSsh>,
}

/// What a contributed profile connects to (`profiles2`, API 1.6), checked
/// and cleaned by the host when the plugin set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSsh {
    /// The ssh alias.
    pub alias: String,
    /// The WSL distribution it connects from.
    pub wsl_distro: Option<String>,
    /// What is sent to the host.
    pub marks: CachedMarks,
    /// `user@hostname:port`.
    pub target: Option<String>,
    /// The jump hosts.
    pub jump: Option<String>,
    /// The plugin's group of the host.
    pub group: Option<String>,
}

/// What a profile's connection sends to the host (`terminal3.ssh-marks`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CachedMarks {
    /// Nothing.
    Plain,
    /// Marks for a POSIX login shell.
    Posix,
    /// Marks for a Windows server's PowerShell.
    PowerShell,
}

/// One installed plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// The manifest, validated at install.
    pub manifest: Manifest,
    /// Trust level established at install.
    pub trust: TrustLevel,
    /// Enabled (`plugins.disabled` in the config file wins; this mirrors
    /// it so a disabled plugin's stubs are not shown before the config is
    /// read).
    pub enabled: bool,
    /// The plugin's directory.
    pub dir: PathBuf,
    /// Stamp of `plugin.toml` when indexed.
    pub manifest_stamp: FileStamp,
    /// SHA-256 of the entry file (`.wasm` or service executable) recorded
    /// at install: the AOT cache key and the integrity check (spec 4.3).
    pub entry_sha256: [u8; 32],
    /// Palette entries from the last session.
    pub palette: Vec<CachedEntry>,
    /// Profiles from the last session.
    pub profiles: Vec<CachedProfile>,
}

/// Every installed plugin.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ManifestIndex {
    /// The API version of the host that wrote it.
    pub api_version: String,
    /// Plugins, in load order (spec 4.4).
    pub entries: Vec<IndexEntry>,
}

/// Why an index could not be read (callers rebuild it).
#[derive(Debug)]
pub enum IndexError {
    /// No file.
    Missing,
    /// Reading failed.
    Io(std::io::Error),
    /// Wrong magic, version or size, or it does not decode.
    Stale(&'static str),
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no plugin index"),
            Self::Io(e) => write!(f, "plugin index: {e}"),
            Self::Stale(why) => write!(f, "plugin index ignored: {why}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl ManifestIndex {
    /// Encodes the index file's bytes.
    pub fn encode(&self) -> Result<Vec<u8>, postcard::Error> {
        let body = postcard::to_stdvec(self)?;
        let mut out = Vec::with_capacity(body.len() + 12);
        out.extend_from_slice(&INDEX_MAGIC);
        out.extend_from_slice(&INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decodes an index file's bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err(IndexError::Stale("too large"));
        }
        let rest = bytes
            .strip_prefix(&INDEX_MAGIC)
            .ok_or(IndexError::Stale("not an index"))?;
        let (ver, body) = rest
            .split_at_checked(4)
            .ok_or(IndexError::Stale("truncated"))?;
        if ver != INDEX_VERSION.to_le_bytes() {
            return Err(IndexError::Stale("another version"));
        }
        postcard::from_bytes(body).map_err(|_| IndexError::Stale("does not decode"))
    }

    /// Reads the index file (after the first frame; never on the path to
    /// it).
    pub fn read(path: &Path) -> Result<Self, IndexError> {
        use std::io::Read as _;
        let f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(IndexError::Missing),
            Err(e) => return Err(IndexError::Io(e)),
        };
        let mut bytes = Vec::new();
        f.take(MAX_INDEX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(IndexError::Io)?;
        Self::decode(&bytes)
    }

    /// The entry for `id`.
    pub fn get(&self, id: &str) -> Option<&IndexEntry> {
        self.entries.iter().find(|e| e.manifest.id.as_str() == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rejects() {
        let manifest = Manifest::parse(crate::manifest::tests::HELLO.as_bytes()).unwrap();
        let idx = ManifestIndex {
            api_version: crate::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest,
                trust: TrustLevel::Unsigned,
                enabled: true,
                dir: PathBuf::from("/x"),
                manifest_stamp: FileStamp::default(),
                entry_sha256: [7; 32],
                palette: vec![],
                profiles: vec![],
            }],
        };
        let bytes = idx.encode().unwrap();
        assert_eq!(ManifestIndex::decode(&bytes).unwrap(), idx);
        let mut wrong = bytes.clone();
        wrong[8] ^= 1;
        assert!(matches!(
            ManifestIndex::decode(&wrong),
            Err(IndexError::Stale(_))
        ));
        for cut in [0, 5, 12, bytes.len() / 2] {
            assert!(ManifestIndex::decode(&bytes[..cut]).is_err());
        }
    }

    /// A choice setting's labels survive the index.
    #[test]
    fn choice_labels_survive_the_index() {
        let text = crate::manifest::tests::with_choices(
            r#"[{ value = "marker", label = "Only how long it ran" }, "keep"]"#,
        );
        let manifest = Manifest::parse(text.as_bytes()).unwrap();
        let idx = ManifestIndex {
            api_version: crate::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest: manifest.clone(),
                trust: TrustLevel::Bundled,
                enabled: true,
                dir: PathBuf::from("/x"),
                manifest_stamp: FileStamp::default(),
                entry_sha256: [1; 32],
                palette: vec![],
                profiles: vec![],
            }],
        };
        let back = ManifestIndex::decode(&idx.encode().unwrap()).unwrap();
        assert_eq!(back.entries[0].manifest, manifest);
        assert_eq!(
            back.entries[0].manifest.settings[0].choices[0].label,
            "Only how long it ran"
        );
    }

    /// Broken, this shows an index written before `[[share]]` and a
    /// profile's ssh facts (version 6) decoded with the new shape (wrong
    /// fields, or a failure the user sees) instead of being ignored and
    /// rebuilt; or the shares and the ssh facts lost on the way through
    /// the index.
    #[test]
    fn index_version_7_rejects_6() {
        assert_eq!(INDEX_VERSION, 7);
        let text = format!(
            "{}\n[[share]]\nname = \"search-hosts\"\n",
            crate::manifest::tests::HELLO
        );
        let manifest = Manifest::parse(text.as_bytes()).unwrap();
        let idx = ManifestIndex {
            api_version: crate::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest: manifest.clone(),
                trust: TrustLevel::Bundled,
                enabled: true,
                dir: PathBuf::from("/x"),
                manifest_stamp: FileStamp::default(),
                entry_sha256: [1; 32],
                palette: vec![],
                profiles: vec![CachedProfile {
                    name: "web".into(),
                    argv: vec!["ssh".into(), "--".into(), "web".into()],
                    cwd: None,
                    env: vec![],
                    keywords: String::new(),
                    theme: None,
                    ssh: Some(CachedSsh {
                        alias: "web".into(),
                        wsl_distro: None,
                        marks: CachedMarks::Posix,
                        target: Some("me@web.example:22".into()),
                        jump: None,
                        group: Some("Clients".into()),
                    }),
                }],
            }],
        };
        let mut bytes = idx.encode().unwrap();
        assert_eq!(bytes[8..12], 7u32.to_le_bytes());
        let back = ManifestIndex::decode(&bytes).unwrap();
        assert_eq!(back, idx);
        assert!(back.entries[0].manifest.publishes_share("search-hosts"));
        bytes[8..12].copy_from_slice(&6u32.to_le_bytes());
        assert!(matches!(
            ManifestIndex::decode(&bytes),
            Err(IndexError::Stale("another version"))
        ));
    }

    /// An index written before a service could name its macOS executable
    /// (version 5) is stale: ignored and rebuilt, never decoded with the new
    /// shape.
    #[test]
    fn index_version_6_rejects_5() {
        let manifest = Manifest::parse(crate::manifest::tests::HELLO.as_bytes()).unwrap();
        let idx = ManifestIndex {
            api_version: crate::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest,
                trust: TrustLevel::Bundled,
                enabled: true,
                dir: PathBuf::from("/x"),
                manifest_stamp: FileStamp::default(),
                entry_sha256: [1; 32],
                palette: vec![],
                profiles: vec![],
            }],
        };
        let mut bytes = idx.encode().unwrap();
        assert_eq!(bytes[8..12], INDEX_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&5u32.to_le_bytes());
        assert!(matches!(
            ManifestIndex::decode(&bytes),
            Err(IndexError::Stale("another version"))
        ));
    }
}
