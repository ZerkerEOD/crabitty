//! Transmit-to-display latency and memory of one 1920×1080 RGBA inline
//! image (`docs/specs/inline-images.md` section 12), stage by stage, in
//! process:
//!
//! 1. parse: the Kitty graphics escape (base64, 4096-byte chunks as the
//!    protocol documentation recommends) fed to `Terminal::advance` in
//!    64 KiB pieces, as the pane's IO thread does;
//! 2. decode: `crabitty_image::decode` of the job (what a decoder thread
//!    does: RGBA to premultiplied RGBA);
//! 3. capture: `Renderer::capture_view` under the (here uncontended) lock;
//! 4. prepare: `Renderer::prepare_scene` (texture staging, quads);
//! 5. draw: the frame on the wgpu backend into an offscreen target with
//!    read-back (texture upload, draw, copy back), and on the soft backend.
//!
//! Memory: the engine's image accounting, the decoder budget, the
//! renderer's texture bytes, and this process's RSS before and after.
//!
//! ```text
//! image_latency [runs]     (default 5; release build for numbers)
//! ```

use std::time::Instant;

use crabitty_core::render::{
    Backend, Image, Renderer, Scene, SceneView, SoftBackend, SurfaceSize, ViewInput, ViewKey,
    Viewport,
};
use crabitty_image::{Budget, decode};
use crabitty_render_wgpu::{GpuContext, GpuOptions, WgpuBackend, WgpuTarget};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::{Config, Size, Terminal};

const W: u32 = 1920;
const H: u32 = 1080;

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn b64(data: &[u8]) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    s
}

fn escape() -> Vec<u8> {
    let mut px = Vec::with_capacity((W * H * 4) as usize);
    for y in 0..H {
        for x in 0..W {
            px.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 200]);
        }
    }
    let enc = b64(&px);
    let chunks: Vec<&[u8]> = enc.chunks(4096).collect();
    let mut out = Vec::with_capacity(enc.len() + chunks.len() * 16);
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            out.extend_from_slice(
                format!("\x1b_Ga=T,f=32,s={W},v={H},q=2,C=1,m={more};").as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let runs: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let esc = escape();
    println!(
        "image {W}x{H} RGBA: {} pixel bytes, escape {} bytes",
        W * H * 4,
        esc.len()
    );
    let gpu = GpuContext::create(GpuOptions::default()).ok();
    match &gpu {
        Some(g) => println!("wgpu adapter: {:?}", g.adapter.get_info().name),
        None => println!("wgpu: no adapter; GPU stage skipped"),
    }
    let mut wgpu_backend = gpu.map(WgpuBackend::offscreen);
    let surface = SurfaceSize {
        width: 2000,
        height: 1200,
        scale: Scale(1.0),
    };
    let fonts = FontSystem::new(
        &FontConfig {
            families: vec!["TestMono".into()],
            size_pt: 12.0,
            hinting: Hinting::None,
            ..FontConfig::default()
        },
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font");
    let m = fonts.metrics();
    let cell = (m.cell_width, m.cell_height);
    let cols = (surface.width / u32::from(cell.0)) as u16;
    let rows = (surface.height / u32::from(cell.1)) as u16;
    let (mut parse, mut dec, mut cap, mut prep, mut gdraw, mut sdraw) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    let rss0 = rss_kib();
    let mut mem_line = String::new();
    let budget = Budget::new(1 << 30);
    for run in 0..runs {
        let mut term = Terminal::new(Config {
            size: Size::new(cols, rows),
            cell_pixels: cell,
            ..Config::default()
        });
        let mut renderer = Renderer::new(
            FontSystem::new(
                &FontConfig {
                    families: vec!["TestMono".into()],
                    size_pt: 12.0,
                    hinting: Hinting::None,
                    ..FontConfig::default()
                },
                Scale(1.0),
                Some(&crabitty_text::test_fonts::mono_record()),
            )
            .expect("test font"),
            crabitty_core::render::RenderOptions::default(),
            surface,
        );
        let t = Instant::now();
        for piece in esc.chunks(64 * 1024) {
            term.advance(piece);
        }
        parse.push(ms(t));
        let mut jobs = Vec::new();
        term.take_image_decodes(&mut jobs);
        let t = Instant::now();
        let px = decode(&jobs[0], &budget).expect("decodes");
        dec.push(ms(t));
        let engine_pending = term.image_memory_bytes();
        term.finish_image_decode(jobs[0].key, Ok(px));
        drop(jobs);
        let engine_ready = term.image_memory_bytes();
        let vp = Viewport {
            rect: [0, 0, surface.width, surface.height],
            padding: 0,
        };
        let input = ViewInput {
            scroll_back: 0,
            selection: &[],
            preedit: None,
            banner: None,
            focused: true,
            cursor_blink_on: true,
            highlights: &[],
        };
        let t = Instant::now();
        renderer.capture_view(ViewKey(1), &mut term, &input, vp, Instant::now());
        cap.push(ms(t));
        let views = [SceneView {
            key: ViewKey(1),
            viewport: vp,
            dim: 0.0,
            window: None,
        }];
        let scene = Scene {
            views: &views,
            chrome: &[],
            overlay: &[],
            clear_outside_views: false,
        };
        let t = Instant::now();
        let prepared = renderer.prepare_scene(
            wgpu_backend.as_ref().map_or_else(
                || SoftBackend::new().caps(),
                crabitty_core::render::Backend::caps,
            ),
            &scene,
        );
        prep.push(ms(t));
        let frame = prepared.frame();
        if let Some(b) = wgpu_backend.as_mut() {
            b.reset();
            let mut img = Image::default();
            let t = Instant::now();
            b.draw(&frame, WgpuTarget::Readback(&mut img))
                .expect("wgpu draw");
            gdraw.push(ms(t));
        }
        let mut img = Image::default();
        let t = Instant::now();
        SoftBackend::new()
            .draw(&frame, &mut img)
            .expect("soft draw");
        sdraw.push(ms(t));
        drop(prepared);
        if run == 0 {
            mem_line = format!(
                "engine image bytes: {} while decoding, {} decoded; decoder budget in use: {}; renderer textures: {}",
                engine_pending,
                engine_ready,
                budget.used(),
                renderer.stats().image_texture_bytes
            );
        }
    }
    let rss1 = rss_kib();
    println!("{mem_line}");
    println!("process RSS: {rss0} KiB before the runs, {rss1} KiB after");
    println!("medians over {runs} runs (ms):");
    println!("  parse (IO thread)      {:8.2}", median(parse));
    println!("  decode (decoder thread){:8.2}", median(dec));
    println!("  capture (UI, locked)   {:8.3}", median(cap));
    println!("  prepare (UI)           {:8.2}", median(prep));
    if !gdraw.is_empty() {
        println!("  draw wgpu + readback   {:8.2}", median(gdraw));
    }
    println!("  draw soft (reference)  {:8.2}", median(sdraw));
}
