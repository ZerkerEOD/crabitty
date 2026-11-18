//! `RenderSurface`'s bodies (MTERM, over MSURF's
//! `hermitty_mobile_surface::SurfaceRenderer`; mobile spec 11.2, 13).
//! W0 stubs with the final signatures.

use crate::api::CoreError;

/// A surface (`RenderSurface`'s inner value). `Send + Sync`.
#[derive(Debug)]
pub struct Surface {}

/// See `RenderSurface::android`.
pub fn android(
    window: u64,
    width_px: u32,
    height_px: u32,
    scale: f32,
) -> Result<Surface, CoreError> {
    let _ = (window, width_px, height_px, scale);
    Err(CoreError::NotImplemented)
}

/// See `RenderSurface::ios`.
pub fn ios(layer: u64, width_px: u32, height_px: u32, scale: f32) -> Result<Surface, CoreError> {
    let _ = (layer, width_px, height_px, scale);
    Err(CoreError::NotImplemented)
}

/// See `RenderSurface::resize`.
pub fn resize(s: &Surface, width_px: u32, height_px: u32, scale: f32) {
    let _ = (s, width_px, height_px, scale);
}

/// See `RenderSurface::vsync`.
pub fn vsync(s: &Surface, frame_time_nanos: u64) {
    let _ = (s, frame_time_nanos);
}

/// See `RenderSurface::set_visible`.
pub fn set_visible(s: &Surface, visible: bool) {
    let _ = (s, visible);
}

/// See `RenderSurface::backend`.
pub fn backend(s: &Surface) -> String {
    let _ = s;
    String::new()
}

/// See `RenderSurface::release` (idempotent).
pub fn release(s: &Surface) {
    let _ = s;
}
