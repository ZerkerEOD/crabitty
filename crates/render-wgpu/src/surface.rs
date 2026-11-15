//! The only module of this crate allowed to use `unsafe`: creating a wgpu
//! surface from raw platform handles (`Instance::create_surface_unsafe`,
//! wgpu 30.0.2).
//!
//! Safety contract, upheld by the shells: the window (or composition
//! visual) outlives the backend that owns the surface. The Win32 shell
//! drops the backend in `WM_DESTROY` before the window is gone; wgpu takes
//! its own reference on an `IDCompositionVisual` (wgpu 30.0.2
//! `SurfaceTargetUnsafe::CompositionVisual` documentation).

#![allow(unsafe_code)]

use hermitty_render::BackendError;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

/// A surface to draw into.
#[derive(Debug)]
pub enum SurfaceTarget {
    /// A window by raw handles (mobile later; Linux experiments).
    Window {
        /// Display handle.
        display: RawDisplayHandle,
        /// Window handle.
        window: RawWindowHandle,
    },
    /// An `IDCompositionVisual*` created by the Win32 shell; the swapchain
    /// is created for composition (`DxgiFromVisual`), which supports
    /// per-pixel transparency (ADR 0110).
    #[cfg(windows)]
    CompositionVisual(std::ptr::NonNull<std::ffi::c_void>),
}

/// Creates the surface.
pub(crate) fn create(
    instance: &wgpu::Instance,
    target: SurfaceTarget,
) -> Result<wgpu::Surface<'static>, BackendError> {
    let _ = (instance, target);
    Err(BackendError::Unimplemented("surface::create"))
}
