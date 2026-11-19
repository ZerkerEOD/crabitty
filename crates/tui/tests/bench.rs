//! Spec 9.8 / 26.3 TUIR bench: one full 200×60 frame with every cell
//! changed composes in under 2 ms. Timing means nothing in debug builds,
//! so the test is ignored by default; run it in release:
//!
//! ```text
//! (from crates/tui) cargo test --release --test bench -- --ignored --nocapture
//! ```

mod support;

use std::time::Instant;

use crabitty_tui::PaneId;
use crabitty_tui::caps::{ColorDepth, OuterCaps};
use crabitty_tui::{Compositor, PaneView, StatusLine, TuiScene};
use support::{pane, rect};

fn content(seed: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in 0..60u32 {
        if row > 0 {
            bytes.extend_from_slice(b"\r\n");
        }
        for col in 0..200u32 {
            if col % 8 == 0 {
                bytes.extend_from_slice(
                    format!(
                        "\x1b[38;2;{};{};{}m",
                        (row * 3 + seed) % 256,
                        col % 256,
                        (seed * 40) % 256
                    )
                    .as_bytes(),
                );
            }
            bytes.push(b'a' + ((row + col + seed) % 26) as u8);
        }
    }
    bytes
}

#[test]
#[ignore = "timing; run in release"]
fn full_frame_under_2ms() {
    let frames: Vec<_> = (0..2).map(|s| pane(200, 60, &content(s))).collect();
    for color in [
        ColorDepth::Ansi16,
        ColorDepth::Indexed256,
        ColorDepth::TrueColor,
    ] {
        let caps = OuterCaps {
            color,
            sync_output: true,
            ..OuterCaps::default()
        };
        let mut comp = Compositor::default();
        let mut out = Vec::with_capacity(1 << 20);
        let mut best = f64::MAX;
        let mut bytes = 0;
        for i in 0..200 {
            let scene = TuiScene {
                size: (200, 60),
                session_area: rect(0, 0, 200, 60),
                panes: vec![PaneView {
                    pane: PaneId(1),
                    rect: rect(0, 0, 200, 60),
                    origin: (0, 0),
                    terminal: &frames[i % 2],
                    scroll: 0,
                    focused: true,
                    selection: None,
                    placeholders: true,
                }],
                status: StatusLine::default(),
                tray: None,
                letterbox: vec![],
                cursor: None,
            };
            out.clear();
            let start = Instant::now();
            comp.frame(&scene, &caps, &mut out);
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            if i > 0 {
                best = best.min(ms);
                bytes = bytes.max(out.len());
                assert!(out.len() < 100_000, "{color:?}: {} bytes", out.len());
            }
        }
        println!("{color:?}: best full-change frame {best:.3} ms, at most {bytes} bytes");
        assert!(best < 2.0, "{color:?}: {best:.3} ms");
    }
}
