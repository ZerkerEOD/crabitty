//! The GPU side of a surface (mobile spec 13.2): a wgpu device and surface
//! for the native target, trying the backends render-wgpu enables in
//! order (Vulkan, then GLES on Android; Metal on iOS). A backend is
//! skipped when it has no adapter or device, or when the surface cannot be
//! created or offers no usable format (old or broken Vulkan drivers).
//!
//! Only Android and Apple targets have a native target; elsewhere (host
//! tests) the opening code is compiled but unused.

#![cfg_attr(
    not(any(target_os = "android", target_vendor = "apple")),
    allow(dead_code, unused_imports)
)]

use std::future::Future;
use std::sync::Arc;

use crabitty_render::{Backend, BackendCaps, BackendError, Frame, FrameStats};
use crabitty_render_wgpu::{GpuContext, SurfaceTarget, WgpuBackend, WgpuTarget};

use crate::worker::Device;
use crate::{NativeTarget, SurfaceError};

/// The order backends are tried in, from the set `enabled`.
pub(crate) fn backend_order(enabled: wgpu::Backends) -> Vec<wgpu::Backends> {
    [
        wgpu::Backends::METAL,
        wgpu::Backends::VULKAN,
        wgpu::Backends::GL,
        wgpu::Backends::DX12,
    ]
    .into_iter()
    .filter(|b| enabled.contains(*b))
    .collect()
}

/// The name [`SurfaceRenderer::backend`](crate::SurfaceRenderer::backend)
/// reports.
pub(crate) fn backend_name(b: wgpu::Backend) -> &'static str {
    match b {
        wgpu::Backend::Vulkan => "vulkan",
        wgpu::Backend::Gl => "gles",
        wgpu::Backend::Metal => "metal",
        wgpu::Backend::Dx12 => "dx12",
        _ => "none",
    }
}

/// Why one backend could not be used.
#[derive(Debug)]
pub(crate) enum Attempt {
    /// No adapter.
    Adapter,
    /// An adapter, but no device on it (limits, features, driver).
    Device(String),
    /// The adapter exists but the surface failed.
    Surface(String),
}

/// The first backend in `order` for which `attempt` succeeds. Fails with
/// [`SurfaceError::NoAdapter`] when no backend had an adapter, otherwise
/// with the last device or surface error (its cause kept).
pub(crate) fn first_working<T>(
    order: &[wgpu::Backends],
    mut attempt: impl FnMut(wgpu::Backends) -> Result<T, Attempt>,
) -> Result<T, SurfaceError> {
    let mut surface_error = None;
    for &b in order {
        match attempt(b) {
            Ok(v) => return Ok(v),
            Err(Attempt::Adapter) => {}
            Err(Attempt::Device(m) | Attempt::Surface(m)) => surface_error = Some(m),
        }
    }
    Err(surface_error.map_or(SurfaceError::NoAdapter, SurfaceError::Surface))
}

/// Runs a wgpu future on this thread (native futures are ready at once or
/// after a device poll; nothing else runs here).
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(v) => return v,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

/// A device and adapter on exactly the backends `b`.
fn context(b: wgpu::Backends) -> Result<GpuContext, Attempt> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = b;
    desc.flags = wgpu::InstanceFlags::from_build_config().with_env();
    let instance = wgpu::Instance::new(desc);
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .map_err(|_| Attempt::Adapter)?;
    GpuContext::with_adapter(instance, adapter).map_err(|e| Attempt::Device(e.to_string()))
}

/// The wgpu surface of a phone view.
#[derive(Debug)]
pub(crate) struct WgpuDevice {
    // Dropped first: the surface goes before the window reference below.
    backend: WgpuBackend,
    /// The surface's own reference to the `ANativeWindow` (11.2).
    #[cfg(target_os = "android")]
    _window: ndk::native_window::NativeWindow,
}

impl Device for WgpuDevice {
    fn caps(&self) -> BackendCaps {
        BackendCaps {
            // Opaque surfaces on phones (13.2), whatever the compositor
            // offers.
            transparent: false,
            ..self.backend.caps()
        }
    }

    fn present(&mut self, frame: &Frame<'_>) -> Result<FrameStats, BackendError> {
        self.backend.draw(frame, WgpuTarget::Surface)
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.backend.resize(width, height);
    }

    fn reset(&mut self) {
        self.backend.reset();
    }
}

/// Opens the surface of `target` at `width` by `height` pixels; returns
/// the device and the backend's name.
///
/// # Safety
/// `target` is live and outlives the device (the contract of
/// [`SurfaceRenderer::new`](crate::SurfaceRenderer::new)).
#[allow(unsafe_code)]
pub(crate) unsafe fn open(
    target: NativeTarget,
    width: u32,
    height: u32,
) -> Result<(WgpuDevice, &'static str), SurfaceError> {
    let order = backend_order(crabitty_render_wgpu::enabled_backends());
    match target {
        #[cfg(target_os = "android")]
        NativeTarget::Android { window } => {
            use raw_window_handle::{
                AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
            };
            // SAFETY: the caller guarantees `window` is a live
            // `ANativeWindow*`; `clone_from_ptr` takes the surface's own
            // reference (`ANativeWindow_acquire`), released when the
            // device drops after its wgpu surface.
            let own = unsafe { ndk::native_window::NativeWindow::clone_from_ptr(window.cast()) };
            first_working(&order, |b| {
                let ctx = context(b)?;
                let name = backend_name(ctx.adapter.get_info().backend);
                let target = SurfaceTarget::Window {
                    display: RawDisplayHandle::Android(AndroidDisplayHandle::new()),
                    window: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(
                        own.ptr().cast(),
                    )),
                };
                WgpuBackend::with_surface(ctx, target, width, height)
                    .map(|backend| (backend, name))
                    .map_err(|e| Attempt::Surface(e.to_string()))
            })
            .map(|(backend, name)| {
                (
                    WgpuDevice {
                        backend,
                        _window: own,
                    },
                    name,
                )
            })
        }
        #[cfg(target_vendor = "apple")]
        NativeTarget::Ios { layer } => first_working(&order, |b| {
            let ctx = context(b)?;
            let name = backend_name(ctx.adapter.get_info().backend);
            WgpuBackend::with_surface(ctx, SurfaceTarget::CoreAnimationLayer(layer), width, height)
                .map(|backend| (WgpuDevice { backend }, name))
                .map_err(|e| Attempt::Surface(e.to_string()))
        }),
        #[allow(unreachable_patterns)]
        _ => {
            let _ = (order, width, height);
            Err(SurfaceError::Surface(
                "this native target does not exist on this platform".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backends_are_tried_in_the_mobile_order() {
        use wgpu::Backends as B;
        assert_eq!(backend_order(B::VULKAN | B::GL), vec![B::VULKAN, B::GL]);
        assert_eq!(backend_order(B::METAL), vec![B::METAL]);
        assert_eq!(
            backend_order(B::GL | B::VULKAN | B::METAL),
            vec![B::METAL, B::VULKAN, B::GL]
        );
        assert!(backend_order(B::empty()).is_empty());
    }

    #[test]
    fn this_build_enables_the_platform_backends() {
        let order = backend_order(crabitty_render_wgpu::enabled_backends());
        if cfg!(target_os = "android") {
            assert_eq!(order, vec![wgpu::Backends::VULKAN, wgpu::Backends::GL]);
        } else if cfg!(target_vendor = "apple") {
            assert_eq!(order, vec![wgpu::Backends::METAL]);
        } else if !cfg!(windows) {
            assert_eq!(order, vec![wgpu::Backends::VULKAN]);
        }
    }

    #[test]
    fn gles_is_used_when_vulkan_has_no_adapter_or_surface() {
        use wgpu::Backends as B;
        let order = [B::VULKAN, B::GL];
        let mut tried = Vec::new();
        let r = first_working(&order, |b| {
            tried.push(b);
            if b == B::VULKAN {
                Err(Attempt::Adapter)
            } else {
                Ok("gles")
            }
        });
        assert_eq!(r, Ok("gles"));
        assert_eq!(tried, order);
        let r = first_working(&order, |b| {
            if b == B::VULKAN {
                Err(Attempt::Surface("no format".into()))
            } else {
                Ok("gles")
            }
        });
        assert_eq!(r, Ok("gles"), "a broken Vulkan surface falls back");
        let r = first_working(&order, |_| Ok::<_, Attempt>("vulkan"));
        assert_eq!(r, Ok("vulkan"), "Vulkan first");
    }

    #[test]
    fn errors_name_the_stage_that_failed() {
        use wgpu::Backends as B;
        let order = [B::VULKAN, B::GL];
        let r: Result<(), _> = first_working(&order, |_| Err(Attempt::Adapter));
        assert_eq!(r, Err(SurfaceError::NoAdapter));
        let r: Result<(), _> = first_working(&order, |b| {
            if b == B::VULKAN {
                Err(Attempt::Surface("vk".into()))
            } else {
                Err(Attempt::Adapter)
            }
        });
        assert_eq!(r, Err(SurfaceError::Surface("vk".into())));
        // A device refused on an adapter is reported with its cause, not
        // as "no usable graphics adapter".
        let r: Result<(), _> = first_working(&order, |b| {
            if b == B::VULKAN {
                Err(Attempt::Adapter)
            } else {
                Err(Attempt::Device("no GPU device: limits".into()))
            }
        });
        assert_eq!(
            r,
            Err(SurfaceError::Surface("no GPU device: limits".into()))
        );
        let r: Result<(), _> = first_working(&[], |_| Ok(()));
        assert_eq!(r, Err(SurfaceError::NoAdapter));
    }

    #[test]
    fn backend_names_match_the_interface() {
        assert_eq!(backend_name(wgpu::Backend::Vulkan), "vulkan");
        assert_eq!(backend_name(wgpu::Backend::Gl), "gles");
        assert_eq!(backend_name(wgpu::Backend::Metal), "metal");
    }
}
