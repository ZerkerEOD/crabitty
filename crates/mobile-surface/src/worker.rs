//! The render thread of one surface (mobile spec 12.1): it sleeps until a
//! call from the shell or the core arrives in its inbox, applies size,
//! scale, font and source changes, tells the source its grid geometry, and
//! on a vsync tick draws one frame when the [`Pacer`] allows it.
//!
//! The inbox keeps only the latest value of each kind (a newer tick
//! replaces an older one that was not handled yet), so a slow frame never
//! queues more frames behind it: at most one frame is in flight.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

use crabitty_render::{
    BackendCaps, BackendError, Frame, FrameStats, GridGeometry, RenderOptions, Renderer,
    SurfaceSize,
};
use crabitty_text::{FontSystem, Scale};

use crate::FrameSource;
use crate::fonts::Fonts;
use crate::pacing::{Outcome, Pacer};

/// What the render thread draws with: the wgpu surface on a phone, the
/// software backend in host tests.
pub(crate) trait Device: Send + 'static {
    /// Device limits as the renderer sees them.
    fn caps(&self) -> BackendCaps;
    /// Draws `frame` and presents it.
    fn present(&mut self, frame: &Frame<'_>) -> Result<FrameStats, BackendError>;
    /// The surface's new size in physical pixels (never zero).
    fn resize(&mut self, width: u32, height: u32);
    /// Drops GPU resources after a loss.
    fn reset(&mut self);
}

/// Calls waiting for the render thread; `None` means "no change".
#[derive(Default)]
struct Inbox {
    tick: Option<u64>,
    size: Option<(u32, u32, f32)>,
    font_pt: Option<f32>,
    visible: Option<bool>,
    source: Option<Option<Arc<dyn FrameSource>>>,
    shutdown: bool,
    /// Calls posted so far.
    posted: u64,
    /// Calls the thread has finished with.
    handled: u64,
}

impl Inbox {
    fn pending(&self) -> bool {
        self.tick.is_some()
            || self.size.is_some()
            || self.font_pt.is_some()
            || self.visible.is_some()
            || self.source.is_some()
    }
}

/// The inbox shared by the surface's owner and its render thread.
pub(crate) struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    done: Condvar,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

impl Shared {
    fn new() -> Self {
        Self {
            inbox: Mutex::new(Inbox::default()),
            wake: Condvar::new(),
            done: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inbox> {
        // A panic on the render thread poisons the lock; the inbox stays
        // consistent (plain values), so keep going.
        self.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn post(&self, f: impl FnOnce(&mut Inbox)) {
        let mut inbox = self.lock();
        f(&mut inbox);
        inbox.posted += 1;
        drop(inbox);
        self.wake.notify_one();
    }

    pub(crate) fn tick(&self, frame_time_nanos: u64) {
        self.post(|i| i.tick = Some(frame_time_nanos));
    }

    pub(crate) fn resize(&self, width: u32, height: u32, scale: f32) {
        self.post(|i| i.size = Some((width, height, scale)));
    }

    pub(crate) fn font_size(&self, pt: f32) {
        self.post(|i| i.font_pt = Some(pt));
    }

    pub(crate) fn visible(&self, v: bool) {
        self.post(|i| i.visible = Some(v));
    }

    pub(crate) fn source(&self, s: Option<Arc<dyn FrameSource>>) {
        self.post(|i| i.source = Some(s));
    }

    pub(crate) fn shutdown(&self) {
        self.post(|i| i.shutdown = true);
    }

    /// Waits until the thread has handled every call posted so far, or
    /// has stopped (tests).
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        let mut inbox = self.lock();
        while inbox.handled < inbox.posted && !inbox.shutdown {
            inbox = self.done.wait(inbox).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// The surface's state on the render thread.
struct Worker<D: Device> {
    device: D,
    renderer: Renderer,
    fonts: Fonts,
    pacer: Pacer,
    source: Option<Arc<dyn FrameSource>>,
    surface: SurfaceSize,
    reported: Option<GridGeometry>,
}

fn drawable(width: u32, height: u32) -> bool {
    width > 0 && height > 0
}

impl<D: Device> Worker<D> {
    fn new(
        device: D,
        system: FontSystem,
        fonts: Fonts,
        width: u32,
        height: u32,
        scale: f32,
    ) -> Self {
        let surface = SurfaceSize {
            width: width.max(1),
            height: height.max(1),
            scale: Scale(scale).sanitized(),
        };
        let renderer = Renderer::new(system, RenderOptions::default(), surface);
        Self {
            device,
            renderer,
            fonts,
            pacer: Pacer::new(drawable(width, height)),
            source: None,
            surface,
            reported: None,
        }
    }

    fn set_size(&mut self, width: u32, height: u32, scale: f32) {
        self.pacer.set_drawable(drawable(width, height));
        if !drawable(width, height) {
            // Keep the last layout; nothing is drawn until a real size.
            return;
        }
        let surface = SurfaceSize {
            width,
            height,
            scale: Scale(scale).sanitized(),
        };
        if surface == self.surface {
            return;
        }
        if (surface.width, surface.height) != (self.surface.width, self.surface.height) {
            self.device.resize(width, height);
        }
        self.surface = surface;
        self.renderer.set_surface(surface);
        self.pacer.force();
    }

    fn set_font_size(&mut self, pt: f32) {
        if self.fonts.set_size(self.renderer.fonts_mut(), pt) {
            self.renderer.relayout(self.surface);
            self.pacer.force();
        }
    }

    /// Tells the source the grid geometry when it changed (or the source
    /// is new).
    fn report(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        let g = self.renderer.geometry();
        if self.reported != Some(g) {
            self.reported = Some(g);
            source.set_geometry(g);
        }
    }

    fn tick(&mut self, frame_time_nanos: u64) {
        let now = Instant::now();
        let presented = self.pacer.presented() > 0;
        if self.fonts.poll(self.renderer.fonts_mut(), presented, now) {
            self.renderer.invalidate_rows();
            self.pacer.force();
        }
        let Some(source) = self.source.clone() else {
            return;
        };
        if !self.pacer.on_tick(frame_time_nanos, || source.dirty()) {
            return;
        }
        let caps = self.device.caps();
        let result = match source.draw(&mut self.renderer, caps, now) {
            None => None,
            Some(prepared) => Some(self.device.present(&prepared.frame())),
        };
        let outcome = match result {
            None => Outcome::Nothing,
            Some(Ok(_)) => Outcome::Presented,
            Some(Err(BackendError::Outdated)) => Outcome::Retry,
            Some(Err(BackendError::Lost)) => {
                self.device.reset();
                self.renderer.invalidate_gpu();
                Outcome::Retry
            }
            Some(Err(_)) => Outcome::Failed,
        };
        self.pacer.finished(outcome);
    }

    fn handle(&mut self, calls: Inbox) {
        if let Some(source) = calls.source {
            self.pacer.set_source(source.is_some());
            self.source = source;
            self.reported = None;
        }
        if let Some(v) = calls.visible {
            self.pacer.set_visible(v);
        }
        if let Some((w, h, s)) = calls.size {
            self.set_size(w, h, s);
        }
        if let Some(pt) = calls.font_pt {
            self.set_font_size(pt);
        }
        if drawable(self.surface.width, self.surface.height) {
            self.report();
        }
        if let Some(t) = calls.tick {
            self.tick(t);
        }
    }
}

fn run<D: Device>(shared: &Shared, mut worker: Worker<D>) {
    loop {
        let (calls, seq) = {
            let mut inbox = shared.lock();
            while !inbox.pending() && !inbox.shutdown {
                inbox = shared.wake.wait(inbox).unwrap_or_else(|e| e.into_inner());
            }
            if inbox.shutdown {
                break;
            }
            let seq = inbox.posted;
            let calls = Inbox {
                tick: inbox.tick.take(),
                size: inbox.size.take(),
                font_pt: inbox.font_pt.take(),
                visible: inbox.visible.take(),
                source: inbox.source.take(),
                ..Inbox::default()
            };
            (calls, seq)
        };
        worker.handle(calls);
        let mut inbox = shared.lock();
        inbox.handled = seq;
        drop(inbox);
        shared.done.notify_all();
    }
    // The device (and with it the GPU surface) is dropped here, on the
    // render thread, before `join` returns to the owner.
    drop(worker);
    shared.done.notify_all();
}

/// Starts the render thread of a surface.
pub(crate) fn spawn<D: Device>(
    device: D,
    system: FontSystem,
    fonts: Fonts,
    width: u32,
    height: u32,
    scale: f32,
) -> std::io::Result<(Arc<Shared>, JoinHandle<()>)> {
    let shared = Arc::new(Shared::new());
    let worker = Worker::new(device, system, fonts, width, height, scale);
    let thread_shared = Arc::clone(&shared);
    let handle = std::thread::Builder::new()
        .name("render-surface".into())
        .spawn(move || run(&thread_shared, worker))?;
    Ok((shared, handle))
}
