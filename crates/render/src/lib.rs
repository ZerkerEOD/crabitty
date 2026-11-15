//! Backend-neutral terminal renderer core.
//!
//! **Phase 2 status: fixed interfaces, stub bodies.** Fixed by
//! `docs/specs/renderer-window.md` sections 4 and 5 and ADR 0125. Work
//! package R fills the bodies; the [`Frame`] layout and the [`Backend`]
//! trait change only by spec amendment, because work package G (the GPU
//! backends) codes against them in parallel.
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

mod backend;
mod frame;
mod geometry;
mod renderer;
mod soft;
mod sync;
mod view;

pub use backend::{Backend, BackendCaps, BackendError, FrameStats};
pub use frame::{
    AtlasFormat, AtlasPageDesc, AtlasUpload, Frame, GlyphInstance, Pass, RectInstance, RectKind,
};
pub use geometry::{CellHit, GridGeometry, SurfaceSize};
pub use renderer::{CaptureOutcome, Renderer};
pub use soft::{Image, SoftBackend};
pub use sync::{SYNC_TIMEOUT, SyncDecision, SyncGate};
pub use view::{Preedit, RenderOptions, Span, ViewInput};
