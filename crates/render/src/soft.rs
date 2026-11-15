//! The CPU reference backend.
//!
//! It draws a [`Frame`] into an RGBA image with exactly the semantics the
//! WGSL shaders implement (premultiplied sRGB, `ONE, ONE_MINUS_SRC_ALPHA`,
//! nearest texel sampling, the [`RectKind`](crate::RectKind) patterns). It
//! is deterministic on every platform, so image goldens produced with it are
//! byte-exact in Linux and Windows CI. The GL and wgpu backends are compared
//! against it with a tolerance (renderer spec section 13.2).

use crate::{Backend, BackendCaps, BackendError, Frame, FrameStats};

/// An RGBA8 image, premultiplied sRGB, rows top to bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

impl Image {
    /// A transparent image.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width as usize * height as usize * 4],
        }
    }
}

/// The CPU backend. Keeps its own copy of every atlas page.
#[derive(Debug, Default)]
pub struct SoftBackend {
    _private: (),
}

impl SoftBackend {
    /// A backend with no pages.
    pub fn new() -> Self {
        Self::default()
    }
}

impl Backend for SoftBackend {
    type Target<'t> = &'t mut Image;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: 4096,
            transparent: true,
        }
    }

    fn draw(&mut self, frame: &Frame<'_>, target: &mut Image) -> Result<FrameStats, BackendError> {
        let _ = (frame, target);
        Err(BackendError::Unimplemented("SoftBackend::draw"))
    }

    fn reset(&mut self) {}
}
