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
