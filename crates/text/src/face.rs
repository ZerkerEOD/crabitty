//! Face identity and the records cached for the next start.

use std::path::PathBuf;

/// A loaded face, valid within one [`FontSystem`](crate::FontSystem)
/// generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FaceId(pub u16);

impl FaceId {
    /// The primary regular face.
    pub const PRIMARY: Self = Self(0);
    /// Procedurally drawn glyphs ([`crate::builtin`]); the glyph id is the
    /// code point.
    pub const BUILTIN: Self = Self(u16::MAX);
    /// The replacement box drawn for a cluster no face covers.
    pub const MISSING: Self = Self(u16::MAX - 1);
}

/// Bold and italic, as selected by SGR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FaceStyle {
    /// Neither.
    #[default]
    Regular,
    /// SGR 1.
    Bold,
    /// SGR 3.
    Italic,
    /// SGR 1 and 3.
    BoldItalic,
}

/// Where a face lives on disk, plus what is needed to check that the file
/// did not change. Stored in the startup cache so the next start opens the
/// file directly (ADR 0102).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FaceRecord {
    /// Absolute path.
    pub path: PathBuf,
    /// Face index in a collection (`.ttc`), else 0.
    pub index: u32,
    /// File size in bytes when recorded.
    pub len: u64,
    /// Modification time in nanoseconds since the Unix epoch when recorded.
    pub mtime_ns: i128,
    /// The family name that selected it, for diagnostics.
    pub family: String,
}

impl FaceRecord {
    /// Records the face at `path` (absolute or relative to the working
    /// directory) with the file's current size and modification time.
    /// `family` is the configured family name that selected the face (empty
    /// for the platform default); [`FontSystem::new`](crate::FontSystem::new)
    /// reuses a record only for the same first configured family.
    pub fn from_path(
        path: impl Into<PathBuf>,
        index: u32,
        family: impl Into<String>,
    ) -> std::io::Result<Self> {
        let path = path.into();
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        let (len, mtime_ns) = file_stamp(&path)?;
        Ok(Self {
            path,
            index,
            len,
            mtime_ns,
            family: family.into(),
        })
    }

    /// Whether the file still has the recorded size and modification time.
    pub fn is_current(&self) -> bool {
        file_stamp(&self.path).is_ok_and(|stamp| stamp == (self.len, self.mtime_ns))
    }
}

/// Size and modification time (ns since the Unix epoch, negative before it).
pub(crate) fn file_stamp(path: &std::path::Path) -> std::io::Result<(u64, i128)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta.modified()?;
    let ns = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Ok((meta.len(), ns))
}

/// The four style faces of the primary family. Missing styles are
/// synthesised (embolden, slant) until discovery finds a real face.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FaceSet {
    /// Regular. `None` only before the first successful load.
    pub regular: Option<FaceRecord>,
    /// Bold.
    pub bold: Option<FaceRecord>,
    /// Italic.
    pub italic: Option<FaceRecord>,
    /// Bold italic.
    pub bold_italic: Option<FaceRecord>,
}
