//! Cell geometry in physical pixels.

/// Ratio of physical pixels to logical pixels. GTK and Win32 report it per
/// surface; it may be fractional (1.25, 1.5, ...).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale(pub f32);

impl Scale {
    /// Scale 1.
    pub const ONE: Self = Self(1.0);

    /// A usable scale: non-finite or non-positive values become 1, and the
    /// value is clamped to 0.5..=8.
    pub fn sanitized(self) -> Self {
        if self.0.is_finite() && self.0 > 0.0 {
            Self(self.0.clamp(0.5, 8.0))
        } else {
            Self::ONE
        }
    }
}

/// The grid cell and decoration geometry for the primary face at the current
/// size and scale. All values are whole physical pixels, so every cell edge
/// lands on a pixel boundary at every scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellMetrics {
    /// Cell width: the advance of `0` in the primary face, rounded.
    pub cell_width: u16,
    /// Cell height: ascent + descent + line gap, rounded.
    pub cell_height: u16,
    /// Baseline, measured down from the cell top.
    pub baseline: u16,
    /// Top of the underline, measured down from the cell top.
    pub underline_top: u16,
    /// Underline thickness, at least 1.
    pub underline_thickness: u16,
    /// Top of the strike-through, measured down from the cell top.
    pub strikeout_top: u16,
    /// Strike-through thickness, at least 1.
    pub strikeout_thickness: u16,
    /// Pixel size the primary face is rasterised at (em size), times 64.
    pub ppem_x64: u32,
}
