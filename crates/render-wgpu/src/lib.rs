//! wgpu backend (ADR 0102, ADR 0110).
//!
//! **Phase 2 status: fixed interfaces, stub bodies** (renderer spec section
//! 5.5; work package G).
//!
//! Device creation is slow relative to the startup budget, so it runs on a
//! worker thread started at process launch ([`GpuContext::create`]), in
//! parallel with window creation and the PTY spawn (ADR 0102). On Windows
//! the surface is a DXGI swapchain on a DirectComposition visual
//! (`Dx12SwapchainKind::DxgiFromVisual`, wgpu-types 30.0.2), which is what
//! makes per-pixel alpha over Mica possible (ADR 0110). Offscreen targets
//! serve the image tests: WARP on Windows CI, Vulkan on Linux developer
//! machines.
//!
//! Only [`surface`] may use `unsafe` (creating a surface from raw handles).

use hermitty_render::{Backend, BackendCaps, BackendError, Frame, FrameStats, Image};

pub mod surface;

pub use surface::SurfaceTarget;

/// Device selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuOptions {
    /// Prefer the low-power adapter (ADR 0102). Default true.
    pub low_power: bool,
    /// Use the software adapter (WARP on Windows); for CI image tests.
    pub force_fallback_adapter: bool,
}

impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            low_power: true,
            force_fallback_adapter: false,
        }
    }
}

/// An instance, adapter, device and queue. `Send`, so it can be created on
/// a worker thread and moved to the UI thread.
#[derive(Debug)]
pub struct GpuContext {
    /// The instance.
    pub instance: wgpu::Instance,
    /// The adapter.
    pub adapter: wgpu::Adapter,
    /// The device, created with `MemoryHints::MemoryUsage` (ADR 0102).
    pub device: wgpu::Device,
    /// Its queue.
    pub queue: wgpu::Queue,
}

impl GpuContext {
    /// Creates the device, blocking the calling thread. Call it on a worker
    /// thread.
    pub fn create(options: GpuOptions) -> Result<Self, BackendError> {
        let _ = options;
        Err(BackendError::Unimplemented("GpuContext::create"))
    }
}

/// What to draw into this frame.
#[derive(Debug)]
pub enum WgpuTarget<'t> {
    /// The next texture of the configured surface, presented after drawing.
    Surface,
    /// An offscreen texture of the image's size, read back into the image
    /// (tests).
    Readback(&'t mut Image),
}

/// The wgpu backend.
#[derive(Debug)]
pub struct WgpuBackend {
    ctx: GpuContext,
    surface: Option<wgpu::Surface<'static>>,
}

impl WgpuBackend {
    /// A backend drawing to a window surface of `width` by `height` physical
    /// pixels with premultiplied alpha.
    pub fn with_surface(
        ctx: GpuContext,
        target: SurfaceTarget,
        width: u32,
        height: u32,
    ) -> Result<Self, BackendError> {
        let surface = surface::create(&ctx.instance, target)?;
        let mut backend = Self {
            ctx,
            surface: Some(surface),
        };
        backend.resize(width, height);
        Ok(backend)
    }

    /// A backend without a surface; only [`WgpuTarget::Readback`] works.
    pub fn offscreen(ctx: GpuContext) -> Self {
        Self { ctx, surface: None }
    }

    /// Reconfigures the surface after a resize or DPI change.
    pub fn resize(&mut self, width: u32, height: u32) {
        let _ = (width, height, &self.surface);
    }

    /// The device context.
    pub fn context(&self) -> &GpuContext {
        &self.ctx
    }
}

impl Backend for WgpuBackend {
    type Target<'t> = WgpuTarget<'t>;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: self.ctx.device.limits().max_texture_dimension_2d,
            transparent: self.surface.is_some(),
        }
    }

    fn draw(
        &mut self,
        frame: &Frame<'_>,
        target: WgpuTarget<'_>,
    ) -> Result<FrameStats, BackendError> {
        let _ = (frame, target);
        Err(BackendError::Unimplemented("WgpuBackend::draw"))
    }

    fn reset(&mut self) {}
}
