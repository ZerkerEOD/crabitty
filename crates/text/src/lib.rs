//! Fonts for the terminal grid.
//!
//! The public types and signatures are fixed by
//! `docs/specs/renderer-window.md` section 6 and ADR 0125.
//!
//! Responsibilities:
//!
//! - Open the primary face from a known path before the first frame
//!   ([`FontSystem::new`]); never enumerate system fonts on that path
//!   (spec 5.2, ADR 0102: enumeration costs 35-50 ms warm, seconds cold).
//! - Discover styles and fallback faces on a background thread
//!   ([`Discovery`]) and install the result later
//!   ([`FontSystem::install_discovery`]).
//! - Shape one grid row at a time with OpenType features and ligatures
//!   ([`FontSystem::shape_row`]); glyphs stay locked to the cell grid.
//! - Rasterise glyphs on first use ([`FontSystem::rasterize`]) into
//!   coverage masks or premultiplied colour bitmaps. Atlas packing and GPU
//!   upload belong to the render crate.
//! - Draw box-drawing and block elements procedurally ([`builtin`]) so that
//!   TUIs join seamlessly at every cell size.
//!
//! The crate has no GPU code, no clock and no network access. It is `unsafe`
//! free except [`sys`], which memory-maps font files.

mod colr;
mod config;
mod coverage;
mod discovery;
mod draw;
mod error;
mod face;
mod loaded;
mod metrics;
mod raster;
mod remember;
mod resolve;
mod shape;
mod system;

pub mod builtin;
pub mod sys;
#[cfg(feature = "test-fonts")]
pub mod test_fonts;
#[cfg(test)]
mod tests;

pub use config::{FontConfig, FontFeature, Hinting};
pub use discovery::{Discovery, DiscoveryResult, FallbackRequest};
pub use error::TextError;
pub use face::{FaceId, FaceRecord, FaceSet, FaceStyle};
pub use metrics::{CellMetrics, Scale};
pub use raster::{GlyphFlags, GlyphFormat, GlyphKey, RasterizedGlyph};
pub use remember::LearnedFallbacks;
pub use shape::{ShapeCluster, ShapeRow, ShapedGlyph};
pub use system::FontSystem;
