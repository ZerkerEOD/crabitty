//! GL backend versus the soft backend, offscreen on surfaceless EGL
//! (renderer spec section 13.2). Every test skips, with a message on
//! stderr, where no EGL display or context can be created (Windows, CI
//! runners without Mesa).

use std::sync::Mutex;
use std::time::Instant;

use hermitty_render::*;

use crate::gl::offscreen::{Api, Fbo, Offscreen, Source, sources};
use crate::{GlBackend, GlTarget};

#[path = "../../render/src/soft/scenes.rs"]
mod scenes;

use scenes::{OwnedFrame, Scene};

/// EGL displays are process-wide; one GL test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const APIS: [Api; 2] = [Api::Gles3, Api::Gl33Core];

/// A current context, a backend and a framebuffer, or `None` after
/// printing why the test is skipped.
fn setup(api: Api, w: u32, h: u32) -> Option<(Offscreen, GlBackend, Fbo)> {
    setup_on(api, &Source::Surfaceless, w, h)
}

fn setup_on(api: Api, source: &Source, w: u32, h: u32) -> Option<(Offscreen, GlBackend, Fbo)> {
    let (ctx, gl) = match Offscreen::new(api, source) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("SKIPPED ({api:?}, {source:?}): no offscreen GL context: {e}");
            return None;
        }
    };
    let fbo = Fbo::new(&gl, w as i32, h as i32).expect("framebuffer");
    let backend = GlBackend::new(gl).expect("GL backend on a GLES 3.0 / GL 3.3 context");
    Some((ctx, backend, fbo))
}

fn target(fbo: &Fbo, w: u32, h: u32) -> GlTarget {
    GlTarget {
        framebuffer: Some(fbo.fb),
        viewport: [0, 0, w as i32, h as i32],
    }
}

fn draw_scene(
    api: Api,
    source: &Source,
    scene: &Scene,
) -> Option<(Vec<Image>, Vec<FrameStats>, String)> {
    let (w, h) = (scenes::W, scenes::H);
    let (ctx, mut backend, fbo) = setup_on(api, source, w, h)?;
    let renderer = backend.renderer();
    let mut images = Vec::new();
    let mut stats = Vec::new();
    for f in &scene.frames {
        let s = f
            .with(|frame| backend.draw(frame, target(&fbo, w, h)))
            .unwrap_or_else(|e| panic!("{api:?} {}: {e}", scene.name));
        stats.push(s);
        images.push(fbo.read(backend.context(), w, h));
    }
    fbo.delete(backend.context());
    drop(backend);
    drop(ctx);
    Some((images, stats, renderer))
}

#[test]
fn gl_matches_soft_backend_within_tolerance() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut report = Vec::new();
    let mut failed = false;
    for (api, source) in sources()
        .into_iter()
        .flat_map(|s| APIS.map(|a| (a, s.clone())))
    {
        for scene in scenes::all() {
            let Some((images, stats, renderer)) = draw_scene(api, &source, &scene) else {
                break;
            };
            let soft = scenes::run_soft(&scene);
            let mut sb = SoftBackend::new();
            let mut scratch = Image::default();
            for (i, (gpu, cpu)) in images.iter().zip(&soft).enumerate() {
                let name = scenes::frame_name(&scene, i);
                let d = scenes::diff(cpu, gpu);
                let soft_stats = scene.frames[i].with(|f| sb.draw(f, &mut scratch)).unwrap();
                assert_eq!(stats[i], soft_stats, "{api:?} {name}: frame stats");
                report.push(format!(
                    "{api:?} {name} on {renderer} via {source:?}: {d:?}"
                ));
                if !d.within_tolerance() {
                    failed = true;
                    let a = scenes::dump(&format!("gl-{api:?}-{name}"), gpu);
                    let b = scenes::dump(&format!("soft-{name}"), cpu);
                    report.push(format!("  gl {} soft {}", a.display(), b.display()));
                }
            }
        }
    }
    eprintln!("{}", report.join("\n"));
    assert!(
        !failed,
        "GL output outside tolerance:\n{}",
        report.join("\n")
    );
}

#[test]
fn draws_into_the_given_viewport_of_the_given_framebuffer() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (w, h) = (scenes::W, scenes::H);
    let (fw, fh) = (w + 20, h + 10);
    let Some((_ctx, mut backend, fbo)) = setup(Api::Gles3, fw, fh) else {
        return;
    };
    // GtkGLArea's framebuffer is not framebuffer 0 and the viewport need
    // not start at the origin. GL's viewport origin is bottom-left.
    let (vx, vy) = (7, 3);
    let scene = scenes::glyphs();
    scene.frames[0]
        .with(|f| {
            backend.draw(
                f,
                GlTarget {
                    framebuffer: Some(fbo.fb),
                    viewport: [vx, vy, w as i32, h as i32],
                },
            )
        })
        .unwrap();
    let full = fbo.read(backend.context(), fw, fh);
    let soft = scenes::run_soft(&scene).remove(0);
    // Crop: top-left of the viewport is at row fh - (vy + h).
    let top = (fh - (vy as u32 + h)) as usize;
    let mut crop = Image::new(w, h);
    for y in 0..h as usize {
        let src = ((top + y) * fw as usize + vx as usize) * 4;
        crop.pixels[y * w as usize * 4..(y + 1) * w as usize * 4]
            .copy_from_slice(&full.pixels[src..src + w as usize * 4]);
    }
    let d = scenes::diff(&soft, &crop);
    assert!(d.within_tolerance(), "{d:?}");
    // The binding the draw left is what `current_target` reports.
    let t = backend.current_target();
    assert_eq!(t.framebuffer, Some(fbo.fb));
    assert_eq!(t.viewport, [vx, vy, w as i32, h as i32]);
    // Nothing outside the viewport was touched (the FBO starts zeroed).
    assert!(full.pixels[..4 * fw as usize * top].iter().all(|b| *b == 0));
    assert_eq!(&full.pixels[(top * fw as usize) * 4..][..4], &[0, 0, 0, 0]);
    fbo.delete(backend.context());
}

#[test]
fn reset_recreates_resources_and_atlas_pages() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (w, h) = (scenes::W, scenes::H);
    let Some((_ctx, mut backend, fbo)) = setup(Api::Gles3, w, h) else {
        return;
    };
    let scene = scenes::color_glyphs();
    let soft = scenes::run_soft(&scene).remove(0);
    for _ in 0..2 {
        scene.frames[0]
            .with(|f| backend.draw(f, target(&fbo, w, h)))
            .unwrap();
        let img = fbo.read(backend.context(), w, h);
        assert!(scenes::diff(&soft, &img).within_tolerance());
        // Context loss / unrealize: every GPU object is dropped. The
        // renderer then resends the whole atlas (`Renderer::invalidate_gpu`).
        backend.reset();
    }
    // After a reset a frame that only references old pages is an error.
    let mut f = scene.frames[0].clone();
    f.new_pages.clear();
    f.uploads.clear();
    assert!(matches!(
        f.with(|f| backend.draw(f, target(&fbo, w, h))),
        Err(BackendError::Device(_))
    ));
    fbo.delete(backend.context());
}

#[test]
fn malformed_frames_are_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_ctx, mut backend, fbo)) = setup(Api::Gles3, 4, 4) else {
        return;
    };
    let page = AtlasPageDesc {
        page: 0,
        format: AtlasFormat::Mask8,
        width: 4,
        height: 4,
    };
    let bad = [
        OwnedFrame {
            size: [4, 4],
            new_pages: vec![AtlasPageDesc { page: 1, ..page }],
            ..OwnedFrame::default()
        },
        OwnedFrame {
            size: [4, 4],
            new_pages: vec![page],
            uploads: vec![(0, [2, 2, 4, 4], vec![0; 16])],
            ..OwnedFrame::default()
        },
        OwnedFrame {
            size: [4, 4],
            new_pages: vec![page],
            uploads: vec![(0, [0, 0, 2, 2], vec![0; 3])],
            ..OwnedFrame::default()
        },
    ];
    for f in &bad {
        let r = f.with(|f| backend.draw(f, target(&fbo, 4, 4)));
        assert!(matches!(r, Err(BackendError::Device(_))), "{r:?}");
        backend.reset();
    }
    fbo.delete(backend.context());
}

#[test]
fn caps_report_the_device_limit() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_ctx, backend, fbo)) = setup(Api::Gles3, 1, 1) else {
        return;
    };
    let caps = backend.caps();
    assert!(caps.max_texture_size >= 2048, "{caps:?}");
    assert!(caps.transparent);
    fbo.delete(backend.context());
}

/// GPU time of a full 200 by 60 frame (ADR 0117 context). Run with
/// `cargo test --release -- --ignored --nocapture measure` in crates/render-gl.
#[test]
#[ignore = "measurement; run explicitly"]
fn measure_full_frame() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (api, source) in sources()
        .into_iter()
        .flat_map(|s| APIS.map(|a| (a, s.clone())))
    {
        let frame = scenes::full_grid(200, 60);
        let [w, h] = frame.size;
        let Some((_ctx, mut backend, fbo)) = setup_on(api, &source, w, h) else {
            continue;
        };
        let renderer = backend.renderer();
        let steady = OwnedFrame {
            new_pages: vec![],
            uploads: vec![],
            ..frame.clone()
        };
        let t = Instant::now();
        frame.with(|f| backend.draw(f, target(&fbo, w, h))).unwrap();
        backend.finish();
        let first = t.elapsed();
        // Warm up, then time `n` frames, each finished before the next.
        for _ in 0..10 {
            steady
                .with(|f| backend.draw(f, target(&fbo, w, h)))
                .unwrap();
        }
        backend.finish();
        let n = 200;
        let mut samples = Vec::with_capacity(n);
        for _ in 0..n {
            let t = Instant::now();
            steady
                .with(|f| backend.draw(f, target(&fbo, w, h)))
                .unwrap();
            backend.finish();
            samples.push(t.elapsed().as_secs_f64() * 1e3);
        }
        samples.sort_by(f64::total_cmp);
        let instances: usize = steady
            .passes
            .iter()
            .map(|p| p.below.len() + p.glyphs.len() + p.above.len())
            .sum();
        eprintln!(
            "GL {api:?} on {renderer} via {source:?}: {w}x{h} px, {instances} instances; first frame (with atlas upload) {:.3} ms; steady draw+glFinish median {:.3} ms, p95 {:.3} ms, min {:.3} ms (n={n})",
            first.as_secs_f64() * 1e3,
            samples[n / 2],
            samples[n * 95 / 100],
            samples[0]
        );
        // The image is still right at this size.
        let img = fbo.read(backend.context(), w, h);
        let mut soft = Image::default();
        let mut sb = SoftBackend::new();
        frame.with(|f| sb.draw(f, &mut soft)).unwrap();
        eprintln!("  versus soft: {:?}", scenes::diff(&soft, &img));
        fbo.delete(backend.context());
    }
}
