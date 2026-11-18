//! `RenderSurface`'s bodies (MTERM, over MSURF's
//! `hermitty_mobile_surface::SurfaceRenderer`; mobile spec 11.2, 13).
//!
//! The constructors receive no core context, so they only record the
//! native target and its size; the renderer (which needs the fonts
//! directory of `CoreConfig`) is created when a session draws on the
//! surface (`TerminalSession::attach_surface`), and the size, scale and
//! visibility given before are applied then.
//!
//! Creating the renderer calls `SurfaceRenderer::new`, an `unsafe fn`
//! (the target must outlive the renderer). This crate has no `unsafe`
//! opt-in (spec 4.1: the surface crate, `hermitty_mobile_surface::`, is
//! the only Phase 7 crate with one), so the creation waits for a safe
//! constructor in the surface crate that takes the shells' contract of
//! 11.2 (the
//! Android window reference taken at once, the iOS layer kept alive by the
//! shell): MTERM's integration diff proposes it. Until then
//! [`create_renderer`] answers `CoreError::Platform`; everything else here
//! is complete and the render glue (`FrameSource`) is tested without a
//! GPU surface.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hermitty_mobile_surface::{FontSetup, FrameSource, SurfaceRenderer};

use super::dial::lock;
use crate::api::CoreError;

/// The bundled terminal font family (13.2).
pub const FONT_FAMILY: &str = "Noto Sans Mono";
/// The default font size in points (13.2).
pub const DEFAULT_FONT_PT: f32 = 12.0;

/// The native object a surface draws into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// `NativeSurface.acquire`'s `ANativeWindow*`.
    Android(u64),
    /// An unretained `CAMetalLayer*`.
    Ios(u64),
}

/// What the shell said about the view so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewState {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Display scale.
    pub scale: f32,
    /// Drawing (false while in the background, 12.2).
    pub visible: bool,
    /// The font size in points.
    pub font_pt: f32,
}

/// A surface (`RenderSurface`'s inner value). `Send + Sync`.
#[derive(Debug)]
pub struct Surface {
    target: Target,
    view: Mutex<ViewState>,
    renderer: Mutex<Option<Arc<SurfaceRenderer>>>,
    released: AtomicBool,
}

fn checked(width_px: u32, height_px: u32, scale: f32) -> Result<(u32, u32, f32), CoreError> {
    if width_px == 0 || height_px == 0 || width_px > 16384 || height_px > 16384 {
        return Err(CoreError::Invalid {
            message: "the surface size is out of range".into(),
        });
    }
    if !scale.is_finite() || scale <= 0.0 || scale > 8.0 {
        return Err(CoreError::Invalid {
            message: "the display scale is out of range".into(),
        });
    }
    Ok((width_px, height_px, scale))
}

fn new(target: Target, width_px: u32, height_px: u32, scale: f32) -> Result<Surface, CoreError> {
    let handle = match target {
        Target::Android(h) | Target::Ios(h) => h,
    };
    if handle == 0 {
        return Err(CoreError::Invalid {
            message: "no native surface".into(),
        });
    }
    let (width, height, scale) = checked(width_px, height_px, scale)?;
    Ok(Surface {
        target,
        view: Mutex::new(ViewState {
            width,
            height,
            scale,
            visible: true,
            font_pt: DEFAULT_FONT_PT,
        }),
        renderer: Mutex::new(None),
        released: AtomicBool::new(false),
    })
}

/// See `RenderSurface::android`.
pub fn android(
    window: u64,
    width_px: u32,
    height_px: u32,
    scale: f32,
) -> Result<Surface, CoreError> {
    new(Target::Android(window), width_px, height_px, scale)
}

/// See `RenderSurface::ios`.
pub fn ios(layer: u64, width_px: u32, height_px: u32, scale: f32) -> Result<Surface, CoreError> {
    new(Target::Ios(layer), width_px, height_px, scale)
}

/// The renderer for `target` (see the module comment: waits for MSURF's
/// safe constructor; the integration diff replaces this body).
fn create_renderer(
    target: Target,
    view: ViewState,
    fonts: FontSetup,
) -> Result<SurfaceRenderer, CoreError> {
    let _ = (target, view, fonts);
    Err(CoreError::Platform {
        message: "the surface renderer needs the safe constructor of the surface crate".into(),
    })
}

impl Surface {
    /// The recorded view state.
    pub fn view(&self) -> ViewState {
        *lock(&self.view)
    }

    /// The target.
    #[cfg(test)]
    pub fn target(&self) -> Target {
        self.target
    }

    /// Draws `source` on this surface, creating the renderer on first use
    /// with the fonts in `fonts_dir` (13.2).
    pub(crate) fn attach(
        &self,
        source: Arc<dyn FrameSource>,
        fonts_dir: &str,
    ) -> Result<(), CoreError> {
        if self.released.load(Ordering::Acquire) {
            return Err(CoreError::Invalid {
                message: "the surface was released".into(),
            });
        }
        let mut r = lock(&self.renderer);
        if r.is_none() {
            let view = self.view();
            let fonts = FontSetup {
                dir: fonts_dir.into(),
                family: FONT_FAMILY.into(),
                size_pt: view.font_pt,
                system_fallback: true,
            };
            let made = create_renderer(self.target, view, fonts)?;
            made.set_visible(view.visible);
            *r = Some(Arc::new(made));
        }
        if let Some(r) = r.as_ref() {
            r.set_source(Some(source));
        }
        Ok(())
    }

    /// Stops drawing a session (the surface stays).
    pub(crate) fn clear_source(&self) {
        if let Some(r) = lock(&self.renderer).as_ref() {
            r.set_source(None);
        }
    }

    /// The terminal font size (MINPUT's pinch, through `Attached`).
    pub(crate) fn set_font_size(&self, pt: f32) {
        let pt = pt.clamp(6.0, 32.0);
        lock(&self.view).font_pt = pt;
        if let Some(r) = lock(&self.renderer).as_ref() {
            r.set_font_size(pt);
        }
    }

    fn renderer(&self) -> Option<Arc<SurfaceRenderer>> {
        lock(&self.renderer).clone()
    }
}

/// See `RenderSurface::resize`.
pub fn resize(s: &Surface, width_px: u32, height_px: u32, scale: f32) {
    let Ok((w, h, sc)) = checked(width_px, height_px, scale) else {
        return;
    };
    {
        let mut v = lock(&s.view);
        v.width = w;
        v.height = h;
        v.scale = sc;
    }
    if let Some(r) = s.renderer() {
        r.resize(w, h, sc);
    }
}

/// See `RenderSurface::vsync`.
pub fn vsync(s: &Surface, frame_time_nanos: u64) {
    if let Some(r) = s.renderer() {
        r.vsync(frame_time_nanos);
    }
}

/// See `RenderSurface::set_visible`.
pub fn set_visible(s: &Surface, visible: bool) {
    lock(&s.view).visible = visible;
    if let Some(r) = s.renderer() {
        r.set_visible(visible);
    }
}

/// See `RenderSurface::backend`: empty until a session drew on it.
pub fn backend(s: &Surface) -> String {
    s.renderer()
        .map(|r| r.backend().to_owned())
        .unwrap_or_default()
}

/// See `RenderSurface::release` (idempotent): the renderer and its GPU
/// surface go before the view does (13.2).
pub fn release(s: &Surface) {
    if s.released.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(r) = lock(&s.renderer).take() {
        r.set_visible(false);
        r.set_source(None);
    }
}
