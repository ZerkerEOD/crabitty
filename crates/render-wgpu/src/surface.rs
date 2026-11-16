//! The only module of this crate allowed to use `unsafe`: creating a wgpu
//! surface from raw platform handles (`Instance::create_surface_unsafe`,
//! wgpu 30.0.2).
//!
//! Safety contract, upheld by the shells: the window (or composition
//! visual) outlives the backend that owns the surface. The Win32 shell
//! drops the backend in `WM_DESTROY` before the window is gone; wgpu takes
//! its own reference on an `IDCompositionVisual` (wgpu 30.0.2
//! `SurfaceTargetUnsafe::CompositionVisual` documentation: "Its refcount
//! will be incremented internally and kept live as long as the resulting
//! Surface is live").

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
///
/// The caller (the shell, through
/// [`WgpuBackend::with_surface`](crate::WgpuBackend::with_surface))
/// guarantees that the handles are valid and that the window or visual
/// outlives the returned surface (module docs).
pub(crate) fn create(
    instance: &wgpu::Instance,
    target: SurfaceTarget,
) -> Result<wgpu::Surface<'static>, BackendError> {
    let unsafe_target = match target {
        SurfaceTarget::Window { display, window } => wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(display),
            raw_window_handle: window,
        },
        #[cfg(windows)]
        SurfaceTarget::CompositionVisual(visual) => {
            wgpu::SurfaceTargetUnsafe::CompositionVisual(visual.as_ptr())
        }
    };
    // SAFETY: wgpu requires that raw window and display handles are valid
    // and stay valid until the surface is dropped, and that a composition
    // visual is a valid `IDCompositionVisual` (wgpu then holds its own
    // reference). The shells create these handles for live objects and
    // drop the backend, and with it the surface, before destroying the
    // window (module docs); `NonNull` rules out a null visual.
    unsafe { instance.create_surface_unsafe(unsafe_target) }
        .map_err(|e| BackendError::Device(format!("cannot create a surface: {e}")))
}
