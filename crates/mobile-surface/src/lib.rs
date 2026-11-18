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
//! MSURF fills the bodies and adds private modules: `pacing` (the frame
//! pacing state machine), `fonts` (the bundled family and its discovery),
//! `worker` (the render thread), `gpu` (the wgpu device and the backend
//! order) and, on Android, `natives` (`JNI_OnLoad`).

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use hermitty_render::{BackendCaps, GridGeometry, PreparedFrame, Renderer};

mod fonts;
mod gpu;
#[cfg(target_os = "android")]
mod natives;
mod pacing;
#[cfg(test)]
mod tests_surface;
mod worker;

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

/// A native target the surface crate holds (11.2), made from the handle
/// the shell passed to `RenderSurface::android` / `RenderSurface::ios`:
///
/// - **Android:** the handle is `NativeSurface.acquire`'s `ANativeWindow*`;
///   [`HeldTarget::android`] takes this crate's own reference at once
///   (`ANativeWindow_acquire`), so the shell may release its handle right
///   after the constructor returns; the reference goes when the target
///   drops.
/// - **iOS:** the handle is an unretained `CAMetalLayer*` the shell keeps
///   alive until `RenderSurface::release` (the 11.2 contract); nothing is
///   retained here.
///
/// On a platform the target does not belong to (host tests), the handle is
/// only recorded and [`SurfaceRenderer::on_held`] refuses it before
/// anything dereferences it.
pub struct HeldTarget {
    held: Held,
}

enum Held {
    #[cfg(target_os = "android")]
    Android(ndk::native_window::NativeWindow),
    #[cfg(not(target_os = "android"))]
    Android(NonNull<c_void>),
    Ios(NonNull<c_void>),
}

impl std::fmt::Debug for HeldTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.held {
            Held::Android(_) => "android",
            Held::Ios(_) => "ios",
        };
        f.debug_struct("HeldTarget")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

// SAFETY: the held value is a native handle, not Rust data: on Android a
// counted `ANativeWindow` reference (thread-safe in the NDK: acquire and
// release may happen on any thread), on iOS a pointer this crate never
// dereferences except on the render thread through wgpu's Metal surface
// (which wgpu itself treats as `Send + Sync`). The shells' contract
// (mobile spec 11.2) keeps the iOS layer alive while the target exists.
#[allow(unsafe_code)]
unsafe impl Send for HeldTarget {}
// SAFETY: as for `Send`; no method mutates through a shared reference.
#[allow(unsafe_code)]
unsafe impl Sync for HeldTarget {}

fn handle_ptr(handle: u64) -> Result<NonNull<c_void>, SurfaceError> {
    let addr = usize::try_from(handle)
        .map_err(|_| SurfaceError::Surface("the native handle is out of range".into()))?;
    NonNull::new(std::ptr::with_exposed_provenance_mut::<c_void>(addr))
        .ok_or_else(|| SurfaceError::Surface("no native surface".into()))
}

impl HeldTarget {
    /// `NativeSurface.acquire(surface)`'s handle (an `ANativeWindow*`);
    /// takes this crate's own reference now (11.2).
    ///
    /// The handle must be one the shell acquired and has not released yet
    /// (the 11.2 contract the exported constructor states); a zero handle
    /// is refused.
    pub fn android(window: u64) -> Result<Self, SurfaceError> {
        let ptr = handle_ptr(window)?;
        #[cfg(target_os = "android")]
        {
            // SAFETY: under the 11.2 contract `ptr` is a live
            // `ANativeWindow*` the shell holds a reference to for the
            // duration of this call; `clone_from_ptr` takes our own
            // reference (`ANativeWindow_acquire`), released on drop.
            #[allow(unsafe_code)]
            let own = unsafe { ndk::native_window::NativeWindow::clone_from_ptr(ptr.cast()) };
            Ok(Self {
                held: Held::Android(own),
            })
        }
        #[cfg(not(target_os = "android"))]
        Ok(Self {
            held: Held::Android(ptr),
        })
    }

    /// An unretained `CAMetalLayer*` the shell keeps alive until
    /// `RenderSurface::release` (11.2); a zero handle is refused.
    pub fn ios(layer: u64) -> Result<Self, SurfaceError> {
        Ok(Self {
            held: Held::Ios(handle_ptr(layer)?),
        })
    }

    fn native(&self) -> NativeTarget {
        match &self.held {
            #[cfg(target_os = "android")]
            Held::Android(w) => NativeTarget::Android {
                window: w.ptr().cast(),
            },
            #[cfg(not(target_os = "android"))]
            Held::Android(p) => NativeTarget::Android { window: *p },
            Held::Ios(p) => NativeTarget::Ios { layer: *p },
        }
    }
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
///
/// Every method only posts to the render thread's inbox and returns at
/// once. Dropping the renderer stops the thread and waits for it, so the
/// GPU surface (and on Android the window reference) is gone when the drop
/// returns (the shell calls `release` before `surfaceDestroyed` returns,
/// 13.2).
pub struct SurfaceRenderer {
    shared: Arc<worker::Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    backend: &'static str,
}

impl std::fmt::Debug for SurfaceRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SurfaceRenderer")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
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
        // Fonts first: a missing font fails before any GPU work.
        let (system, fonts) = fonts::Fonts::load(&fonts, scale)?;
        // SAFETY: forwarded from this function's own contract.
        let (device, backend) = unsafe { gpu::open(target, width, height) }?;
        Self::start(device, backend, system, fonts, (width, height, scale))
    }

    /// [`SurfaceRenderer::new`] on a [`HeldTarget`]: safe, because the
    /// target's liveness is the held reference (Android) or the shells'
    /// 11.2 contract (iOS) that the target's constructor took on. The
    /// renderer takes a further window reference of its own on Android, so
    /// the target may drop before or after the renderer. A target of
    /// another platform is refused before it is dereferenced.
    pub fn on_held(
        target: &HeldTarget,
        width: u32,
        height: u32,
        scale: f32,
        fonts: FontSetup,
    ) -> Result<Self, SurfaceError> {
        // SAFETY: `HeldTarget` keeps the Android window alive (its own
        // reference) for the duration of this call, after which the device
        // holds another; the iOS layer stays alive under the 11.2 contract
        // `HeldTarget::ios` documents; `gpu::open` refuses a target of
        // another platform without dereferencing it.
        #[allow(unsafe_code)]
        unsafe {
            Self::new(target.native(), width, height, scale, fonts)
        }
    }

    /// Starts the render thread over any device (the wgpu surface, or the
    /// software backend in host tests).
    fn start<D: worker::Device>(
        device: D,
        backend: &'static str,
        system: hermitty_text::FontSystem,
        fonts: fonts::Fonts,
        (width, height, scale): (u32, u32, f32),
    ) -> Result<Self, SurfaceError> {
        let (shared, thread) = worker::spawn(device, system, fonts, width, height, scale)
            .map_err(|e| SurfaceError::Surface(format!("render thread: {e}")))?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
            backend,
        })
    }

    /// Sets (or clears) what the surface draws.
    pub fn set_source(&self, s: Option<Arc<dyn FrameSource>>) {
        self.shared.source(s);
    }

    /// The view's new size in pixels and scale.
    pub fn resize(&self, width: u32, height: u32, scale: f32) {
        self.shared.resize(width, height, scale);
    }

    /// A vsync tick from the shell (Choreographer, `CADisplayLink`).
    pub fn vsync(&self, frame_time_nanos: u64) {
        self.shared.tick(frame_time_nanos);
    }

    /// Stops (false) or resumes (true) drawing.
    pub fn set_visible(&self, v: bool) {
        self.shared.visible(v);
    }

    /// The terminal font size in points.
    pub fn set_font_size(&self, pt: f32) {
        self.shared.font_size(pt);
    }

    /// `"vulkan"`, `"gles"` or `"metal"`.
    #[must_use]
    pub fn backend(&self) -> &'static str {
        self.backend
    }
}

impl Drop for SurfaceRenderer {
    fn drop(&mut self) {
        self.shared.shutdown();
        let thread = self
            .thread
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(t) = thread {
            // A panic on the render thread is not raised again here.
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_renderer_is_shareable() {
        fn shareable<T: Send + Sync>() {}
        shareable::<SurfaceRenderer>();
    }

    #[test]
    fn a_target_of_another_platform_is_refused() {
        let fonts = FontSetup {
            dir: hermitty_text::test_fonts::dir(),
            family: "TestMono".into(),
            size_pt: 12.0,
            system_fallback: false,
        };
        let target = NativeTarget::Android {
            window: NonNull::dangling(),
        };
        // SAFETY: on the host an Android target is refused before anything
        // dereferences it.
        #[allow(unsafe_code)]
        let r = unsafe { SurfaceRenderer::new(target, 1, 1, 1.0, fonts) };
        assert!(matches!(r, Err(SurfaceError::Surface(_))));
    }

    #[test]
    fn a_held_target_is_shareable_and_refuses_a_zero_handle() {
        fn shareable<T: Send + Sync>() {}
        shareable::<HeldTarget>();
        assert!(matches!(
            HeldTarget::android(0),
            Err(SurfaceError::Surface(_))
        ));
        assert!(matches!(HeldTarget::ios(0), Err(SurfaceError::Surface(_))));
    }

    #[cfg(not(any(target_os = "android", target_vendor = "apple")))]
    #[test]
    fn a_held_target_of_another_platform_is_refused_safely() {
        let fonts = || FontSetup {
            dir: hermitty_text::test_fonts::dir(),
            family: "TestMono".into(),
            size_pt: 12.0,
            system_fallback: false,
        };
        let a = HeldTarget::android(0x1000).expect("recorded");
        let r = SurfaceRenderer::on_held(&a, 1, 1, 1.0, fonts());
        assert!(matches!(r, Err(SurfaceError::Surface(_))));
        let i = HeldTarget::ios(0x1000).expect("recorded");
        let r = SurfaceRenderer::on_held(&i, 1, 1, 1.0, fonts());
        assert!(matches!(r, Err(SurfaceError::Surface(_))));
    }

    #[test]
    fn a_missing_font_fails_before_the_gpu() {
        let fonts = FontSetup {
            dir: PathBuf::from("/nonexistent-font-dir"),
            family: "TestMono".into(),
            size_pt: 12.0,
            system_fallback: true,
        };
        let target = NativeTarget::Ios {
            layer: NonNull::dangling(),
        };
        // SAFETY: the font error comes first; the target is never used.
        #[allow(unsafe_code)]
        let r = unsafe { SurfaceRenderer::new(target, 1, 1, 1.0, fonts) };
        assert!(matches!(r, Err(SurfaceError::Font(_))));
    }
}
