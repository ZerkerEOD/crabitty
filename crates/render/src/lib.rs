//! Backend-neutral terminal renderer core.
//!
//! Specified by `docs/specs/renderer-window.md` sections 4 and 5 and ADR
//! 0125. The [`Frame`] layout and the [`Backend`] trait change only by spec
//! amendment, because the GPU backends code against them.
//!
//! ```text
//!  Terminal (locked) ──capture──► row snapshots ──prepare──► shaping (text) ──► CPU atlas
//!                                                     │                            │
//!                                                     └──► instance arrays ◄───────┘
//!                                                                │
//!                                                     Frame ─────┴──► Backend::draw (GL | wgpu | soft)
//! ```
//!
//! This crate has no GPU API, no clock (callers pass `Instant`s) and no
//! `unsafe`.

#![forbid(unsafe_code)]

mod atlas;
mod backend;
#[cfg(test)]
mod bench;
mod build;
mod capture;
mod color;
mod contrast;
mod frame;
mod geometry;
mod images;
#[cfg(test)]
mod realfont;
mod renderer;
mod scene;
mod soft;
mod source;
mod sync;
#[cfg(test)]
mod testfont;
#[cfg(test)]
mod tests;
mod view;

pub use backend::{Backend, BackendCaps, BackendError, FrameStats};
pub use contrast::{MAX_CONTRAST, contrast_ratio, ensure_contrast, keeps_its_colour, seen_through};
/// The colour type of [`RenderOptions`], [`HighlightColors`] and
/// [`ensure_contrast`], re-exported so their callers need not depend on
/// the engine crate for it.
pub use crabitty_vt_core::grid::Rgb;
pub use frame::{
    AtlasFormat, AtlasPageDesc, AtlasUpload, Frame, GlyphInstance, ImageInstance, ImageTextureDesc,
    ImageUpload, Pass, RectInstance, RectKind,
};
pub use geometry::{CellHit, GridGeometry, SurfaceSize};
pub use renderer::{CaptureOutcome, PreparedFrame, RenderStats, Renderer};
pub use scene::{
    ChromeIcon, ChromeItem, ChromeText, GridWindow, OverlayLayer, Scene, SceneView, TextAlign,
    ViewKey, Viewport,
};
pub use soft::{Image, SoftBackend, image_runs, validate_images};
pub use source::GlyphSource;
pub use sync::{SYNC_TIMEOUT, SyncDecision, SyncGate};
pub use view::{
    Highlight, HighlightColors, HighlightKind, Preedit, RenderOptions, Span, ViewInput,
};
