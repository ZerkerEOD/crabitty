//! The phone's render surface (`docs/specs/mobile.md` 11.4, 11.7, 13;
//! ADR 0134): attaches the shared renderer to an Android `ANativeWindow`
//! (Vulkan, then GLES) or an iOS `CAMetalLayer` (Metal), owns one render
//! thread per surface, draws only on a vsync tick from the shell and only
//! when the [`FrameSource`] is dirty (`PresentMode::Fifo`, one frame in
//! flight).
//!
//! On Android this crate also registers the one hand-written JNI entry
//! (`JNI_OnLoad` with `RegisterNatives` on `<ANDROID_PACKAGE>/core/
//! NativeSurface`, the class name built at run time from the brand
//! constant; 11.4).
//!
//! The public signatures are fixed by W0 (integration-owned, spec 23.1);
//! MSURF fills the bodies and adds private modules. Until then
//! [`SurfaceRenderer::new`] answers [`SurfaceError::NotImplemented`].

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;

use hermitty_render::{BackendCaps, GridGeometry, PreparedFrame, Renderer};

/// What a surface draws: the phone core's attached session implements it
/// (MTERM; mobile spec 11.5). Called on the render thread.
///
/// W0 fixed the exact shape against the renderer's API: the frame borrows
/// the renderer (`'r`), not the source.
pub trait FrameSource: Send + Sync {
    /// Whether anything changed since the last [`FrameSource::draw`].
    fn dirty(&self) -> bool;
    /// Captures the focused pane into `renderer` (under the pane's
    /// terminal lock, the render spec's two-step capture) and prepares a
    /// frame; `None` when there is nothing to draw.
    fn draw<'r>(
        &self,
        renderer: &'r mut Renderer,
        caps: BackendCaps,
        now: Instant,
    ) -> Option<PreparedFrame<'r>>;
    /// The surface's grid geometry changed (resize, scale, font size).
    fn set_geometry(&self, geometry: GridGeometry);
}

/// The native object a surface draws into (11.2's `RenderSurface`
/// constructors).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeTarget {
    /// An `ANativeWindow*` the surface holds its own reference to.
    Android {
        /// The window.
        window: NonNull<c_void>,
    },
    /// An unretained `CAMetalLayer*` the shell keeps alive.
    Ios {
        /// The layer.
        layer: NonNull<c_void>,
    },
}

/// The terminal font (13.2): the bundled family in `dir`, with the
/// platform's fallback for missing glyphs.
#[derive(Clone, Debug, PartialEq)]
pub struct FontSetup {
    /// The directory holding the bundled font files.
    pub dir: PathBuf,
    /// The family name.
    pub family: String,
    /// The size in points (6 to 32; default 12).
    pub size_pt: f32,
    /// Whether the platform's fonts back up missing glyphs.
    pub system_fallback: bool,
}

/// Why a surface could not be made or drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceError {
    /// No usable adapter for any allowed backend.
    NoAdapter,
    /// Surface creation or configuration failed.
    Surface(String),
    /// The font could not be loaded.
    Font(String),
    /// W0 stub: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapter => f.write_str("no usable graphics adapter"),
            Self::Surface(m) => write!(f, "surface: {m}"),
            Self::Font(m) => write!(f, "font: {m}"),
            Self::NotImplemented => f.write_str("not implemented"),
        }
    }
}

impl std::error::Error for SurfaceError {}

/// One surface's renderer and render thread (11.7). `Send + Sync`: the
/// phone core's `RenderSurface` object is shared with the shells.
#[derive(Debug)]
pub struct SurfaceRenderer {
    _private: (),
}

impl SurfaceRenderer {
    /// Creates the GPU surface for `target` and starts the render thread.
    ///
    /// # Safety
    /// `target` is live and outlives the renderer (the shells' contract,
    /// mobile spec 11.2: Android passes a window it acquired, the surface
    /// takes its own reference; iOS keeps the layer alive until `release`).
    #[allow(unsafe_code)]
    pub unsafe fn new(
        target: NativeTarget,
        width: u32,
        height: u32,
        scale: f32,
        fonts: FontSetup,
    ) -> Result<Self, SurfaceError> {
        let _ = (target, width, height, scale, fonts);
        Err(SurfaceError::NotImplemented)
    }

    /// Sets (or clears) what the surface draws.
    pub fn set_source(&self, s: Option<Arc<dyn FrameSource>>) {
        let _ = s;
    }

    /// The view's new size in pixels and scale.
    pub fn resize(&self, width: u32, height: u32, scale: f32) {
        let _ = (width, height, scale);
    }

    /// A vsync tick from the shell (Choreographer, `CADisplayLink`).
    pub fn vsync(&self, frame_time_nanos: u64) {
        let _ = frame_time_nanos;
    }

    /// Stops (false) or resumes (true) drawing.
    pub fn set_visible(&self, v: bool) {
        let _ = v;
    }

    /// The terminal font size in points.
    pub fn set_font_size(&self, pt: f32) {
        let _ = pt;
    }

    /// `"vulkan"`, `"gles"` or `"metal"`.
    #[must_use]
    pub fn backend(&self) -> &'static str {
        "none"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_renderer_is_shareable_and_the_stub_refuses() {
        fn shareable<T: Send + Sync>() {}
        shareable::<SurfaceRenderer>();
        let fonts = FontSetup {
            dir: PathBuf::new(),
            family: String::new(),
            size_pt: 12.0,
            system_fallback: true,
        };
        let target = NativeTarget::Ios {
            layer: NonNull::dangling(),
        };
        // SAFETY: the stub dereferences nothing.
        #[allow(unsafe_code)]
        let r = unsafe { SurfaceRenderer::new(target, 1, 1, 1.0, fonts) };
        assert_eq!(r.err(), Some(SurfaceError::NotImplemented));
    }
}
