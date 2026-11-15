//! The device interface every GPU backend implements (ADR 0102: "a thin
//! internal device trait with two implementations").

use std::fmt;

use crate::Frame;

/// Limits the renderer core must respect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BackendCaps {
    /// Largest texture edge the device accepts. Atlas pages never exceed
    /// `min(max_texture_size, 4096)`.
    pub max_texture_size: u32,
    /// Whether the target has an alpha channel the compositor honours
    /// (translucent windows; Phase 3 transparency attaches here).
    pub transparent: bool,
}

/// Per-frame counters for tests and the startup trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FrameStats {
    /// Draw calls issued.
    pub draw_calls: u32,
    /// Bytes uploaded to atlas pages.
    pub upload_bytes: u64,
}

/// Backend failures.
#[derive(Debug)]
#[non_exhaustive]
pub enum BackendError {
    /// Not implemented yet (Phase 2 skeleton).
    Unimplemented(&'static str),
    /// The context or device was lost. The caller calls
    /// [`Backend::reset`], then [`Renderer::invalidate_gpu`](crate::Renderer::invalidate_gpu),
    /// and draws again.
    Lost,
    /// The surface is out of date (resize race); skip this frame and draw
    /// again at the new size.
    Outdated,
    /// Any other device error, with its message.
    Device(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
            Self::Lost => f.write_str("GPU context lost"),
            Self::Outdated => f.write_str("surface out of date"),
            Self::Device(msg) => write!(f, "GPU error: {msg}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// A GPU (or CPU reference) device that draws [`Frame`]s.
///
/// The backend is owned and called by the platform shell on the thread that
/// owns its context (the GTK main thread for GL; the Win32 UI thread for
/// wgpu). It holds GPU resources only: atlas textures, instance buffers and
/// pipelines. It never shapes, rasterises or reads terminal state.
pub trait Backend {
    /// What the shell supplies per frame: a GL framebuffer for GtkGLArea
    /// (ADR 0109), a surface texture for wgpu, an image for the CPU backend.
    type Target<'t>;

    /// Device limits.
    fn caps(&self) -> BackendCaps;

    /// Applies the frame's atlas changes and draws its passes into `target`.
    fn draw(
        &mut self,
        frame: &Frame<'_>,
        target: Self::Target<'_>,
    ) -> Result<FrameStats, BackendError>;

    /// Drops every GPU resource after a context loss or before the context
    /// is destroyed (GtkGLArea `unrealize`).
    fn reset(&mut self);
}
