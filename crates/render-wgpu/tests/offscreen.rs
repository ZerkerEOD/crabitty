//! wgpu backend versus the soft backend, offscreen (renderer spec section
//! 13.2): every adapter of the enabled backends (Vulkan on Linux; DX12 on
//! Windows, where WARP is the fallback adapter). Every test skips, with a
//! message on stderr, where no adapter exists.

#![allow(missing_docs)]

use std::time::Instant;

use hermitty_render::*;
use hermitty_render_wgpu::{
    GpuContext, GpuOptions, WgpuBackend, WgpuTarget, enumerate_adapters, new_instance,
};

#[path = "../../render/src/soft/scenes.rs"]
mod scenes;

use scenes::OwnedFrame;

/// A backend on every adapter, labelled.
fn backends() -> Vec<(String, WgpuBackend)> {
    let instance = new_instance();
    let mut out = Vec::new();
    for adapter in enumerate_adapters(&instance) {
        let info = adapter.get_info();
        let label = format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type);
        match GpuContext::with_adapter(instance.clone(), adapter) {
            Ok(ctx) => out.push((label, WgpuBackend::offscreen(ctx))),
            Err(e) => eprintln!("SKIPPED adapter {label}: {e}"),
        }
    }
    if out.is_empty() {
        eprintln!(
            "SKIPPED: no wgpu adapter for {:?}",
            hermitty_render_wgpu::enabled_backends()
        );
    }
    out
}

fn default_backend() -> Option<WgpuBackend> {
    match GpuContext::create(GpuOptions::default()) {
        Ok(ctx) => Some(WgpuBackend::offscreen(ctx)),
        Err(e) => {
            eprintln!("SKIPPED: no default wgpu device: {e}");
            None
        }
    }
}

#[test]
fn wgpu_matches_soft_backend_within_tolerance() {
    let mut report = Vec::new();
    let mut failed = false;
    for (label, mut backend) in backends() {
        for scene in scenes::all() {
            let soft = scenes::run_soft(&scene);
            let mut sb = SoftBackend::new();
            let mut scratch = Image::default();
            backend.reset();
            for (i, f) in scene.frames.iter().enumerate() {
                let name = scenes::frame_name(&scene, i);
                let mut img = Image::default();
                let stats = f
                    .with(|frame| backend.draw(frame, WgpuTarget::Readback(&mut img)))
                    .unwrap_or_else(|e| panic!("{label} {name}: {e}"));
                let soft_stats = f.with(|frame| sb.draw(frame, &mut scratch)).unwrap();
                assert_eq!(stats, soft_stats, "{label} {name}: frame stats");
                let d = scenes::diff(&soft[i], &img);
                report.push(format!("{name} on {label}: {d:?}"));
                if !d.within_tolerance() {
                    failed = true;
                    let a = scenes::dump(&format!("wgpu-{name}"), &img);
                    let b = scenes::dump(&format!("soft-{name}"), &soft[i]);
                    report.push(format!("  wgpu {} soft {}", a.display(), b.display()));
                }
            }
        }
    }
    eprintln!("{}", report.join("\n"));
    assert!(
        !failed,
        "wgpu output outside tolerance:\n{}",
        report.join("\n")
    );
}

#[test]
fn default_and_fallback_devices() {
    // The product path: low-power adapter (ADR 0102).
    if let Some(b) = default_backend() {
        let info = b.context().adapter.get_info();
        eprintln!("default adapter: {} ({:?})", info.name, info.device_type);
        assert!(b.caps().max_texture_size >= 2048);
        assert!(!b.caps().transparent, "offscreen backends have no surface");
    }
    // The CI image-test path: WARP on Windows; lavapipe on Linux if
    // installed.
    match GpuContext::create(GpuOptions {
        low_power: false,
        force_fallback_adapter: true,
    }) {
        Ok(ctx) => {
            let info = ctx.adapter.get_info();
            eprintln!("fallback adapter: {} ({:?})", info.name, info.device_type);
            let mut b = WgpuBackend::offscreen(ctx);
            let scene = scenes::glyphs();
            let mut img = Image::default();
            scene.frames[0]
                .with(|f| b.draw(f, WgpuTarget::Readback(&mut img)))
                .unwrap();
            let d = scenes::diff(&scenes::run_soft(&scene)[0], &img);
            assert!(d.within_tolerance(), "{d:?}");
        }
        Err(e) => eprintln!("SKIPPED: no fallback (software) adapter: {e}"),
    }
}

#[test]
fn reset_recreates_resources_and_needs_the_atlas_again() {
    let Some(mut b) = default_backend() else {
        return;
    };
    let scene = scenes::color_glyphs();
    let soft = scenes::run_soft(&scene).remove(0);
    for _ in 0..2 {
        let mut img = Image::default();
        scene.frames[0]
            .with(|f| b.draw(f, WgpuTarget::Readback(&mut img)))
            .unwrap();
        assert!(scenes::diff(&soft, &img).within_tolerance());
        b.reset();
    }
    let mut f = scene.frames[0].clone();
    f.new_pages.clear();
    f.uploads.clear();
    let mut img = Image::default();
    assert!(matches!(
        f.with(|f| b.draw(f, WgpuTarget::Readback(&mut img))),
        Err(BackendError::Device(_))
    ));
}

#[test]
fn malformed_frames_are_errors() {
    let Some(mut b) = default_backend() else {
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
        OwnedFrame {
            size: [0, 4],
            ..OwnedFrame::default()
        },
    ];
    for f in &bad {
        let mut img = Image::default();
        let r = f.with(|f| b.draw(f, WgpuTarget::Readback(&mut img)));
        assert!(matches!(r, Err(BackendError::Device(_))), "{r:?}");
        b.reset();
    }
    // Drawing without a surface into `Surface` is an error, not a panic.
    let ok = scenes::rects();
    let r = ok.frames[0].with(|f| b.draw(f, WgpuTarget::Surface));
    assert!(matches!(r, Err(BackendError::Device(_))), "{r:?}");
}

#[test]
fn readback_follows_the_frame_size() {
    let Some(mut b) = default_backend() else {
        return;
    };
    // Odd widths exercise the 256-byte row alignment of buffer copies.
    for (w, h) in [(1, 1), (65, 3), (300, 7)] {
        let f = OwnedFrame {
            size: [w, h],
            clear: [10, 20, 30, 255],
            passes: vec![scenes::OwnedPass {
                below: vec![scenes::rect(0.0, 0.0, 1.0, 1.0, [255, 0, 0, 255])],
                ..Default::default()
            }],
            ..OwnedFrame::default()
        };
        let mut img = Image::new(5, 5);
        f.with(|f| b.draw(f, WgpuTarget::Readback(&mut img)))
            .unwrap();
        assert_eq!((img.width, img.height), (w, h));
        assert_eq!(&img.pixels[..4], &[255, 0, 0, 255]);
        assert!(img.pixels[4..].chunks(4).all(|p| p == [10, 20, 30, 255]));
    }
}

/// GPU time of a full 200 by 60 frame (ADR 0117 context). Run with
/// `cargo test -p hermitty-render-wgpu --release -- --ignored --nocapture measure`.
#[test]
#[ignore = "measurement; run explicitly"]
fn measure_full_frame() {
    let frame = scenes::full_grid(200, 60);
    let [w, h] = frame.size;
    let steady = OwnedFrame {
        new_pages: vec![],
        uploads: vec![],
        ..frame.clone()
    };
    let mut soft = Image::default();
    frame
        .with(|f| SoftBackend::new().draw(f, &mut soft))
        .unwrap();
    let instances: usize = steady
        .passes
        .iter()
        .map(|p| p.below.len() + p.glyphs.len() + p.above.len())
        .sum();
    // `Readback` always copies the target back, so the cost of an empty
    // frame of the same size (clear, copy, map) is measured too and
    // subtracted for the draw estimate.
    let empty = OwnedFrame {
        size: [w, h],
        clear: frame.clear,
        ..OwnedFrame::default()
    };
    let time = |b: &mut WgpuBackend, f: &OwnedFrame, img: &mut Image| -> Vec<f64> {
        for _ in 0..10 {
            f.with(|f| b.draw(f, WgpuTarget::Readback(img))).unwrap();
        }
        let mut samples: Vec<f64> = (0..100)
            .map(|_| {
                let t = Instant::now();
                f.with(|f| b.draw(f, WgpuTarget::Readback(img))).unwrap();
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        samples.sort_by(f64::total_cmp);
        samples
    };
    for (label, mut b) in backends() {
        let mut img = Image::default();
        let t = Instant::now();
        frame
            .with(|f| b.draw(f, WgpuTarget::Readback(&mut img)))
            .unwrap();
        let first = t.elapsed();
        let full = time(&mut b, &steady, &mut img);
        let check = img.clone();
        let base = time(&mut b, &empty, &mut img);
        eprintln!(
            "wgpu on {label}: {w}x{h} px, {instances} instances; first frame (atlas upload, readback) {:.3} ms; steady draw+readback median {:.3} ms (p95 {:.3}); empty frame clear+readback median {:.3} ms; draw estimate {:.3} ms (n=100)",
            first.as_secs_f64() * 1e3,
            full[50],
            full[95],
            base[50],
            full[50] - base[50]
        );
        let img = check;
        eprintln!("  versus soft: {:?}", scenes::diff(&soft, &img));
    }
}
