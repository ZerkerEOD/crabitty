//! The frame contract between the renderer core and every GPU backend.
//!
//! A [`Frame`] is plain data: atlas changes plus instance arrays in physical
//! pixels. Backends upload and draw it and make no decisions of their own,
//! so the GL backend (GtkGLArea), the wgpu backend (Win32, later mobile) and
//! the CPU reference backend produce the same image up to rasterisation
//! tolerance. The instance layouts are `#[repr(C)]` and match the WGSL
//! vertex inputs in `crates/render/shaders/terminal.wgsl` one to one; changing a field
//! is a spec amendment (renderer spec section 5.3).
//!
//! Colours are 8-bit sRGB, **premultiplied** by alpha. Blending is
//! `ONE, ONE_MINUS_SRC_ALPHA` in sRGB space (no linear-light conversion; our
//! choice, section 7.4 of the spec).

use bytemuck::{Pod, Zeroable};

/// What a [`RectInstance`] draws. Stored as `u32` in the instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum RectKind {
    /// A filled rectangle (backgrounds, selection, block cursor, single
    /// underline, strike-through, overline, bar and underline cursors).
    Solid = 0,
    /// A rectangle outline, `param[0]` pixels thick (unfocused cursor).
    Hollow = 1,
    /// A sine-like wave filling the rectangle; `param[0]` is the stroke
    /// thickness, `param[1]` the period in pixels.
    Curly = 2,
    /// Dots of `param[0]` pixels with equal gaps.
    Dotted = 3,
    /// Dashes of `param[1]` pixels with `param[1] / 2` gaps.
    Dashed = 4,
}

/// A rectangle in physical pixels. 32 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct RectInstance {
    /// `x, y, width, height`, top-left origin.
    pub rect: [f32; 4],
    /// Premultiplied sRGB RGBA.
    pub color: [u8; 4],
    /// A [`RectKind`] as `u32`.
    pub kind: u32,
    /// Kind-specific parameters (see [`RectKind`]).
    pub param: [f32; 2],
}

/// A glyph quad sampling the atlas. 32 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct GlyphInstance {
    /// Destination `x, y, width, height` in physical pixels; `x` and `y`
    /// are whole numbers (the core snaps them).
    pub rect: [f32; 4],
    /// Source `x, y, width, height` in atlas texels.
    pub uv: [u16; 4],
    /// Text colour, premultiplied sRGB RGBA. For colour glyphs only the
    /// alpha is used (as an opacity multiplier).
    pub color: [u8; 4],
    /// Atlas page the glyph is on.
    pub page: u16,
    /// 0: coverage mask tinted with `color`; 1: premultiplied colour bitmap.
    pub format: u16,
}

/// Pixel format of an atlas page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtlasFormat {
    /// One byte of coverage per texel (`R8` / `GL_R8`).
    Mask8,
    /// Premultiplied sRGB RGBA, 4 bytes per texel (`RGBA8`, not an sRGB
    /// texture format: values are sampled as stored).
    Rgba8Premul,
}

impl AtlasFormat {
    /// Bytes per texel.
    pub const fn bytes_per_texel(self) -> usize {
        match self {
            Self::Mask8 => 1,
            Self::Rgba8Premul => 4,
        }
    }
}

/// A page the backend must create before applying uploads to it. Pages are
/// numbered from 0 without gaps and are never resized; a full atlas reset
/// ([`Frame::reset_atlas`]) drops every page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AtlasPageDesc {
    /// Page number.
    pub page: u16,
    /// Texel format.
    pub format: AtlasFormat,
    /// Width in texels.
    pub width: u16,
    /// Height in texels.
    pub height: u16,
}

/// New texels for a rectangle of one page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasUpload<'a> {
    /// Page number.
    pub page: u16,
    /// `x, y, width, height` in texels.
    pub rect: [u16; 4],
    /// Tightly packed rows, `width * bytes_per_texel` bytes each.
    pub data: &'a [u8],
}

/// One drawing pass: rectangles below the glyphs, the glyphs, then
/// rectangles above them. Passes are drawn in order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pass<'a> {
    /// Backgrounds, selection, block cursor.
    pub below: &'a [RectInstance],
    /// Glyphs.
    pub glyphs: &'a [GlyphInstance],
    /// Underlines, strike-through, overline, bar/underline/hollow cursor.
    pub above: &'a [RectInstance],
}

/// Everything a backend needs for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame<'a> {
    /// Target size in physical pixels.
    pub size: [u32; 2],
    /// Clear colour, premultiplied sRGB RGBA (the default background with
    /// the window opacity applied).
    pub clear: [u8; 4],
    /// Drop every atlas page before anything else (font, size or scale
    /// change, or atlas eviction).
    pub reset_atlas: bool,
    /// Pages to create, after a reset if any.
    pub new_pages: &'a [AtlasPageDesc],
    /// Texel uploads, applied in order before drawing.
    pub uploads: &'a [AtlasUpload<'a>],
    /// Passes: `[grid, overlay]` in Phase 2 (overlay = IME pre-edit and the
    /// config error banner).
    pub passes: &'a [Pass<'a>],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_layouts_are_fixed() {
        assert_eq!(std::mem::size_of::<RectInstance>(), 32);
        assert_eq!(std::mem::size_of::<GlyphInstance>(), 32);
        assert_eq!(std::mem::align_of::<RectInstance>(), 4);
        assert_eq!(std::mem::align_of::<GlyphInstance>(), 4);
    }
}
