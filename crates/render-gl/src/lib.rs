//! OpenGL ES 3.0 backend (ADR 0109).
//!
//! **Phase 2 status: fixed interfaces, stub bodies** (renderer spec section
//! 5.4; work package G).
//!
//! The backend draws on a GL context it does not own. On Linux that is the
//! context of a `GtkGLArea`: GTK makes it current before emitting `render`
//! and binds the area's framebuffer, which is not framebuffer 0 (GTK
//! documentation for `GtkGLArea`). The shell therefore passes the bound
//! framebuffer and the viewport with every frame ([`GlTarget`]).
//!
//! Requirements on the context: OpenGL ES 3.0 or later, or desktop GL 3.3
//! core (GTK may hand out either; the GLSL is generated for ES 3.00 and for
//! GLSL 330 at build time). Every GL call goes through [`gl`], the only
//! module allowed to use `unsafe`.

use hermitty_render::{Backend, BackendCaps, BackendError, Frame, FrameStats};

pub mod gl;

/// Where to draw this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlTarget {
    /// The framebuffer bound by the context owner; `None` means the
    /// default framebuffer (offscreen tests bind their own).
    pub framebuffer: Option<glow::NativeFramebuffer>,
    /// Viewport `x, y, width, height` in pixels (GL's bottom-left origin).
    pub viewport: [i32; 4],
}

/// The GL backend.
pub struct GlBackend {
    gl: glow::Context,
}

impl std::fmt::Debug for GlBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlBackend").finish_non_exhaustive()
    }
}

impl GlBackend {
    /// Wraps a context. The context must be current on the calling thread
    /// now and whenever any other method is called. Compiles the shaders and
    /// creates the buffers; fails if the context is older than GLES 3.0 /
    /// GL 3.3.
    pub fn new(gl: glow::Context) -> Result<Self, BackendError> {
        Ok(Self { gl })
    }

    /// The wrapped context.
    pub fn context(&self) -> &glow::Context {
        &self.gl
    }
}

impl Backend for GlBackend {
    type Target<'t> = GlTarget;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: 2048,
            transparent: true,
        }
    }

    fn draw(&mut self, frame: &Frame<'_>, target: GlTarget) -> Result<FrameStats, BackendError> {
        let _ = (frame, target);
        Err(BackendError::Unimplemented("GlBackend::draw"))
    }

    fn reset(&mut self) {}
}
