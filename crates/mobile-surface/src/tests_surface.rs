//! Host tests of the render thread (mobile spec 20.1): pacing, geometry,
//! fonts and surface loss through the real [`SurfaceRenderer`] and its
//! thread, with the software backend standing in for the GPU.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use crabitty_render::{
    Backend, BackendCaps, BackendError, Frame, FrameStats, GridGeometry, Image, PreparedFrame,
    Renderer, SoftBackend,
};
use crabitty_text::{FontSystem, Scale, test_fonts};

use crate::fonts::Fonts;
use crate::worker::Device;
use crate::{FontSetup, FrameSource, SurfaceRenderer};

/// A gate the device waits on inside `present` (to hold a frame in
/// flight).
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, bool)>, // (closed, entered)
    cv: Condvar,
}

impl Gate {
    fn close(&self) {
        self.state.lock().unwrap().0 = true;
    }
    fn open(&self) {
        self.state.lock().unwrap().0 = false;
        self.cv.notify_all();
    }
    fn pass(&self) {
        let mut s = self.state.lock().unwrap();
        s.1 = true;
        self.cv.notify_all();
        while s.0 {
            s = self.cv.wait(s).unwrap();
        }
        s.1 = false;
    }
    fn wait_entered(&self) {
        let mut s = self.state.lock().unwrap();
        while !s.1 {
            s = self.cv.wait(s).unwrap();
        }
    }
}

/// What the soft device saw.
#[derive(Default)]
struct Log {
    presents: AtomicU64,
    resets: AtomicU64,
    dropped: AtomicBool,
    resizes: Mutex<Vec<(u32, u32)>>,
    last_image: Mutex<(u32, u32)>,
    failures: Mutex<VecDeque<BackendError>>,
    gate: Gate,
}

struct SoftDevice {
    backend: SoftBackend,
    image: Image,
    log: Arc<Log>,
}

impl Drop for SoftDevice {
    fn drop(&mut self) {
        self.log.dropped.store(true, Ordering::SeqCst);
    }
}

impl Device for SoftDevice {
    fn caps(&self) -> BackendCaps {
        self.backend.caps()
    }

    fn present(&mut self, frame: &Frame<'_>) -> Result<FrameStats, BackendError> {
        self.log.gate.pass();
        if let Some(e) = self.log.failures.lock().unwrap().pop_front() {
            return Err(e);
        }
        let stats = self.backend.draw(frame, &mut self.image)?;
        *self.log.last_image.lock().unwrap() = (self.image.width, self.image.height);
        self.log.presents.fetch_add(1, Ordering::SeqCst);
        Ok(stats)
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.log.resizes.lock().unwrap().push((width, height));
    }

    fn reset(&mut self) {
        self.backend.reset();
        self.log.resets.fetch_add(1, Ordering::SeqCst);
    }
}

/// A source that prepares an empty frame (the grid's background) and
/// records what the surface told it.
#[derive(Default)]
struct FakeSource {
    dirty: AtomicBool,
    nothing: AtomicBool,
    draws: AtomicU64,
    geometries: Mutex<Vec<GridGeometry>>,
}

impl FakeSource {
    fn touch(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }
    fn draws(&self) -> u64 {
        self.draws.load(Ordering::SeqCst)
    }
    fn geometries(&self) -> Vec<GridGeometry> {
        self.geometries.lock().unwrap().clone()
    }
}

impl FrameSource for FakeSource {
    fn dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    fn draw<'r>(
        &self,
        renderer: &'r mut Renderer,
        caps: BackendCaps,
        _now: Instant,
    ) -> Option<PreparedFrame<'r>> {
        self.dirty.store(false, Ordering::SeqCst);
        self.draws.fetch_add(1, Ordering::SeqCst);
        if self.nothing.load(Ordering::SeqCst) {
            return None;
        }
        Some(renderer.prepare_frame(caps))
    }

    fn set_geometry(&self, geometry: GridGeometry) {
        self.geometries.lock().unwrap().push(geometry);
    }
}

fn setup(size_pt: f32) -> FontSetup {
    FontSetup {
        dir: test_fonts::dir(),
        family: "TestMono".into(),
        size_pt,
        system_fallback: false,
    }
}

struct Rig {
    surface: SurfaceRenderer,
    log: Arc<Log>,
    source: Arc<FakeSource>,
}

impl Rig {
    fn new(width: u32, height: u32, scale: f32) -> Self {
        let (system, fonts) = Fonts::load(&setup(12.0), scale).expect("test font");
        let log = Arc::new(Log::default());
        let device = SoftDevice {
            backend: SoftBackend::new(),
            image: Image::new(1, 1),
            log: Arc::clone(&log),
        };
        let surface = SurfaceRenderer::start(device, "soft", system, fonts, (width, height, scale))
            .expect("render thread");
        let source = Arc::new(FakeSource::default());
        Self {
            surface,
            log,
            source,
        }
    }

    fn attach(&self) {
        let s: Arc<dyn FrameSource> = self.source.clone();
        self.surface.set_source(Some(s));
        self.settle();
    }

    fn settle(&self) {
        self.surface.shared.settle();
    }

    fn tick(&self, t: u64) {
        self.surface.vsync(t);
        self.settle();
    }

    fn presents(&self) -> u64 {
        self.log.presents.load(Ordering::SeqCst)
    }
}

/// The layout the renderer must report for TestMono at `pt` and `scale`.
fn expected(width: u32, height: u32, scale: f32, pt: f32) -> GridGeometry {
    let (system, _) = Fonts::load(&setup(pt), scale).expect("test font");
    let fs: FontSystem = system;
    GridGeometry::compute(
        crabitty_render::SurfaceSize {
            width,
            height,
            scale: Scale(scale),
        },
        &fs.metrics(),
        crabitty_render::RenderOptions::default().padding,
    )
}

#[test]
fn frames_come_only_from_vsync_ticks_and_dirty_sources() {
    let rig = Rig::new(400, 300, 1.0);
    rig.tick(1);
    assert_eq!(rig.presents(), 0, "no source, no frame");
    rig.attach();
    assert_eq!(rig.presents(), 0, "a source alone draws nothing");
    rig.tick(2);
    assert_eq!(rig.presents(), 1, "the first frame is forced");
    rig.tick(3);
    assert_eq!(rig.presents(), 1, "clean source");
    assert_eq!(rig.source.draws(), 1, "a clean source is not asked to draw");
    rig.source.touch();
    rig.tick(4);
    assert_eq!(rig.presents(), 2);
    rig.source.touch();
    rig.tick(4);
    rig.tick(3);
    assert_eq!(rig.presents(), 2, "repeated and stale ticks");
    rig.tick(5);
    assert_eq!(rig.presents(), 3);
    assert_eq!(*rig.log.last_image.lock().unwrap(), (400, 300));
}

#[test]
fn hidden_surfaces_do_not_draw_and_draw_again_when_shown() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.tick(1);
    rig.surface.set_visible(false);
    rig.source.touch();
    rig.tick(2);
    rig.tick(3);
    assert_eq!(rig.presents(), 1);
    rig.surface.set_visible(true);
    rig.settle();
    assert_eq!(rig.presents(), 1, "showing waits for a tick");
    rig.tick(4);
    assert_eq!(rig.presents(), 2);
}

#[test]
fn at_most_one_frame_is_in_flight_and_ticks_coalesce() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.log.gate.close();
    rig.surface.vsync(1);
    rig.log.gate.wait_entered();
    // The thread is inside `present`: these ticks wait in the inbox and
    // replace each other.
    for t in 2..=10 {
        rig.source.touch();
        rig.surface.vsync(t);
    }
    rig.log.gate.open();
    rig.settle();
    assert_eq!(rig.presents(), 2, "the held frame and one more");
    assert_eq!(rig.source.draws(), 2);
    rig.tick(10);
    assert_eq!(rig.presents(), 2, "the latest tick was the one handled");
}

#[test]
fn geometry_follows_size_and_scale() {
    let rig = Rig::new(400, 300, 1.0);
    rig.attach();
    let g = rig.source.geometries();
    assert_eq!(
        g,
        vec![expected(400, 300, 1.0, 12.0)],
        "a new source learns the layout"
    );
    assert_eq!(g[0].grid.cols, 39, "(400 - 2 * 2) / 10");
    assert_eq!(g[0].grid.rows, 18, "(300 - 2 * 2) / 16");

    rig.surface.resize(800, 600, 2.0);
    rig.settle();
    let g = rig.source.geometries();
    assert_eq!(g.len(), 2);
    assert_eq!(g[1], expected(800, 600, 2.0, 12.0));
    assert!(
        g[1].cell_width > g[0].cell_width,
        "scale 2 has larger cells"
    );
    assert_eq!(*rig.log.resizes.lock().unwrap(), vec![(800, 600)]);

    // Same size and scale: nothing new.
    rig.surface.resize(800, 600, 2.0);
    rig.settle();
    assert_eq!(rig.source.geometries().len(), 2);

    // Scale only: the device keeps its size, the layout changes.
    rig.surface.resize(800, 600, 1.0);
    rig.settle();
    assert_eq!(rig.source.geometries()[2], expected(800, 600, 1.0, 12.0));
    assert_eq!(rig.log.resizes.lock().unwrap().len(), 1);

    rig.tick(1);
    assert_eq!(*rig.log.last_image.lock().unwrap(), (800, 600));
}

#[test]
fn a_zero_size_stops_drawing_and_keeps_the_layout() {
    let rig = Rig::new(400, 300, 1.0);
    rig.attach();
    rig.tick(1);
    rig.surface.resize(0, 300, 1.0);
    rig.source.touch();
    rig.tick(2);
    assert_eq!(rig.presents(), 1);
    assert_eq!(
        rig.source.geometries().len(),
        1,
        "no layout for a zero size"
    );
    assert!(rig.log.resizes.lock().unwrap().is_empty());
    rig.surface.resize(400, 300, 1.0);
    rig.tick(3);
    assert_eq!(rig.presents(), 2, "drawing resumes at the old size");
}

#[test]
fn a_font_size_change_relayouts_and_redraws() {
    let rig = Rig::new(400, 300, 1.0);
    rig.attach();
    rig.tick(1);
    rig.surface.set_font_size(24.0);
    rig.tick(2);
    assert_eq!(rig.presents(), 2, "forced redraw");
    let g = rig.source.geometries();
    assert_eq!(g.last(), Some(&expected(400, 300, 1.0, 24.0)));
    // Out-of-range sizes are clamped; the same clamped size changes
    // nothing.
    rig.surface.set_font_size(100.0);
    rig.settle();
    let n = rig.source.geometries().len();
    assert_eq!(
        rig.source.geometries().last(),
        Some(&expected(400, 300, 1.0, 32.0))
    );
    rig.surface.set_font_size(40.0);
    rig.settle();
    assert_eq!(rig.source.geometries().len(), n);
}

#[test]
fn out_of_date_and_lost_surfaces_draw_again() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.log
        .failures
        .lock()
        .unwrap()
        .extend([BackendError::Outdated, BackendError::Lost]);
    rig.tick(1);
    assert_eq!(rig.presents(), 0, "out of date");
    rig.tick(2);
    assert_eq!(rig.presents(), 0, "lost");
    assert_eq!(rig.log.resets.load(Ordering::SeqCst), 1);
    rig.tick(3);
    assert_eq!(rig.presents(), 1, "drawn again without a change");
    assert_eq!(rig.source.draws(), 3);
    rig.tick(4);
    assert_eq!(rig.presents(), 1);
}

#[test]
fn a_device_error_drops_the_frame_without_spinning() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.log
        .failures
        .lock()
        .unwrap()
        .push_back(BackendError::Device("boom".into()));
    rig.tick(1);
    rig.tick(2);
    assert_eq!(rig.source.draws(), 1, "no retry on a device error");
    rig.source.touch();
    rig.tick(3);
    assert_eq!(rig.presents(), 1);
}

#[test]
fn a_source_with_nothing_to_draw_and_a_cleared_source() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.source.nothing.store(true, Ordering::SeqCst);
    rig.tick(1);
    assert_eq!((rig.presents(), rig.source.draws()), (0, 1));
    rig.tick(2);
    assert_eq!(rig.source.draws(), 1, "nothing is not retried");
    rig.surface.set_source(None);
    rig.source.touch();
    rig.tick(3);
    assert_eq!(rig.source.draws(), 1, "a cleared source is not called");
}

#[test]
fn dropping_the_surface_stops_the_thread_and_frees_the_device() {
    let rig = Rig::new(200, 100, 1.0);
    rig.attach();
    rig.tick(1);
    let log = Arc::clone(&rig.log);
    let Rig {
        surface, source, ..
    } = rig;
    assert_eq!(surface.backend(), "soft");
    drop(surface);
    assert!(
        log.dropped.load(Ordering::SeqCst),
        "the device is gone when drop returns"
    );
    // The source is no longer held by the thread.
    assert_eq!(Arc::strong_count(&source), 1);
}
