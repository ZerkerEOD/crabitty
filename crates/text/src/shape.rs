//! Row shaping input and output.

use crate::{FaceStyle, GlyphKey};

/// One grapheme cluster of a row, as the renderer captured it from vt-core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapeCluster<'a> {
    /// First column of the cluster.
    pub col: u16,
    /// Cells it occupies: 1, or 2 for a wide cluster.
    pub width: u8,
    /// The cluster's text (one or more code points).
    pub text: &'a str,
    /// Bold and italic.
    pub style: FaceStyle,
}

/// One row to shape. Clusters are in column order and do not overlap; blank
/// cells are simply absent.
#[derive(Clone, Copy, Debug)]
pub struct ShapeRow<'a> {
    /// The clusters.
    pub clusters: &'a [ShapeCluster<'a>],
    /// Shaping runs never cross these columns (sorted). The renderer puts the
    /// cursor column here so a ligature never spans the cursor, and every
    /// colour change so a ligature never spans two colours (our choice).
    ///
    /// A run boundary falls immediately before each listed column (between
    /// `col - 1` and `col`). A colour change therefore lists the first column
    /// of the new colour; to keep a ligature off one cell, such as the
    /// cursor's, list both that column and the next.
    pub breaks: &'a [u16],
    /// Columns in the row (the grid's width). A cluster in the last column
    /// has no next cell for an icon to spread into.
    pub cols: u16,
}

/// One positioned glyph, locked to the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShapedGlyph {
    /// Column of the cell the glyph is anchored to (the first cell of its
    /// cluster or ligature).
    pub col: u16,
    /// Cells the glyph covers (a ligature of `->` covers 2).
    pub cells: u16,
    /// What to rasterise.
    pub key: GlyphKey,
    /// Offset from the anchor cell's pen position, in 1/64 pixel (the
    /// shaper's offsets plus centring for wide clusters; advances are
    /// ignored because the grid fixes them). `(x, y)` with x to the right and
    /// y **down**, like every other frame coordinate. The pen position is
    /// the cell's left edge on its baseline; within a cluster or ligature,
    /// later glyphs (combining marks) include the advances of the glyphs
    /// before them.
    pub offset_x64: (i32, i32),
}
