//! Cell geometry in physical pixels.

use skrifa::instance::Size;
use skrifa::metrics::{GlyphMetrics, Metrics};

use crate::loaded::Face;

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

/// Pixels per em for a size in points at a scale: one point is 96/72
/// logical pixels (spec 6.5, our choice).
pub(crate) fn ppem_for(size_pt: f32, scale: Scale) -> f32 {
    let size_pt = if size_pt.is_finite() && size_pt > 0.0 {
        size_pt.clamp(1.0, 500.0)
    } else {
        11.0
    };
    size_pt * (96.0 / 72.0) * scale.sanitized().0
}

/// Cell geometry of `face` at `ppem`. Every value is rounded to whole
/// pixels independently, so equal inputs give equal cells everywhere.
pub(crate) fn cell_metrics(face: &Face, ppem: f32) -> CellMetrics {
    let font = face.font_ref();
    let size = Size::new(ppem);
    let m = Metrics::new(&font, size, face.location());
    let glyphs = GlyphMetrics::new(&font, size, face.location());

    let advance = |c: char| {
        face.glyph(c)
            .and_then(|g| glyphs.advance_width(g))
            .filter(|a| *a > 0.0)
    };
    let width = advance('0')
        .or_else(|| advance('M'))
        .or_else(|| advance(' '))
        .or(m.average_width.filter(|w| *w > 0.0))
        .unwrap_or(ppem * 0.6);
    // Font files are untrusted: absurd metrics are capped at a few ems so a
    // hostile face cannot make cells (and builtin glyph bitmaps) enormous.
    let cell_width = px(width.min(ppem * 3.0)).max(1);

    let ascent = px(m.ascent.clamp(0.0, ppem * 3.0));
    let descent = px((-m.descent).clamp(0.0, ppem * 2.0));
    let gap = px(m.leading.clamp(0.0, ppem));
    let cell_height = (ascent + descent + gap).max(1);
    let baseline = (ascent + gap / 2).min(cell_height);

    let (ul_offset, ul_thickness) = match m.underline {
        Some(d) if d.thickness > 0.0 => (d.offset, d.thickness),
        _ => (-ppem / 10.0, ppem / 14.0),
    };
    let underline_thickness = px(ul_thickness).max(1);
    let underline_top = clamp_line(
        i32::from(baseline) - i32::from(px_signed(ul_offset)),
        underline_thickness,
        cell_height,
    );

    let (st_offset, st_thickness) = match m.strikeout {
        Some(d) if d.thickness > 0.0 => (d.offset, d.thickness),
        _ => (
            m.x_height.unwrap_or(ppem * 0.5) / 2.0 + ul_thickness / 2.0,
            ul_thickness,
        ),
    };
    let strikeout_thickness = px(st_thickness).max(1);
    let strikeout_top = clamp_line(
        i32::from(baseline) - i32::from(px_signed(st_offset)),
        strikeout_thickness,
        cell_height,
    );

    CellMetrics {
        cell_width,
        cell_height,
        baseline,
        underline_top,
        underline_thickness,
        strikeout_top,
        strikeout_thickness,
        ppem_x64: (ppem * 64.0).round() as u32,
    }
}

/// Rounds a non-negative pixel length.
fn px(v: f32) -> u16 {
    v.round().clamp(0.0, f32::from(u16::MAX)) as u16
}

/// Rounds a signed pixel offset.
fn px_signed(v: f32) -> i16 {
    v.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Keeps a line of `thickness` inside the cell.
fn clamp_line(top: i32, thickness: u16, cell_height: u16) -> u16 {
    let max = i32::from(cell_height.saturating_sub(thickness));
    top.clamp(0, max) as u16
}
