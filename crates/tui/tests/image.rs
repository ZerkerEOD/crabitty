//! Images in the outer terminal (spec 9.7; 26.3 TUIR): Kitty graphics
//! commands (upload once, place cropped, delete when gone) checked as golden
//! output and through an outer vt-core engine, the placeholder without
//! Kitty graphics, and the upload cap.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_tui::PaneId;
use crabitty_tui::caps::{ColorDepth, OuterCaps};
use crabitty_tui::fuzz::check_output;
use crabitty_tui::image::{visible_part, visible_part_at};
use crabitty_tui::{Compositor, PaneView, StatusLine, TuiScene};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::graphics::{ImageFormat, OwnedPixels};
use support::{golden, outer, pane, rect};

/// A pane showing a `w`×`h` red image over `cols`×`rows` cells at the
/// cursor, decoded as an embedder would.
fn image_pane(w: u32, h: u32, cols: u16, rows: u16, decode: bool) -> Terminal {
    let mut t = pane(20, 8, b"\r\n  ");
    let n = (w * h * 4) as usize;
    let mut raw = Vec::with_capacity(n);
    for _ in 0..w * h {
        raw.extend_from_slice(&[255, 0, 0, 255]);
    }
    let mut b64 = Vec::new();
    // base64 through the crate's own clipboard writer is not public; a
    // tiny local encoder.
    b64_encode(&raw, &mut b64);
    // Chunked as the protocol requires for payloads over 4096 bytes.
    let chunks: Vec<&[u8]> = b64.chunks(4096).collect();
    let mut bytes = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let head = if i == 0 {
            format!("\x1b_Ga=T,f=32,s={w},v={h},c={cols},r={rows},i=5,q=2,m={more};")
        } else {
            format!("\x1b_Gm={more};")
        };
        bytes.extend_from_slice(head.as_bytes());
        bytes.extend_from_slice(c);
        bytes.extend_from_slice(b"\x1b\\");
    }
    t.advance(&bytes);
    if decode {
        let mut jobs = Vec::new();
        t.take_image_decodes(&mut jobs);
        for j in jobs {
            assert_eq!(j.format, ImageFormat::Rgba);
            let px = OwnedPixels {
                width: j.width,
                height: j.height,
                data: j.data.to_vec(),
            };
            t.finish_image_decode(j.key, Ok(Arc::new(px)));
        }
    }
    assert!(t.has_image_placements());
    t
}

fn b64_encode(data: &[u8], out: &mut Vec<u8>) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for ch in data.chunks(3) {
        let b = [ch[0], *ch.get(1).unwrap_or(&0), *ch.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63]);
        out.push(T[(n >> 12) as usize & 63]);
        out.push(if ch.len() > 1 {
            T[(n >> 6) as usize & 63]
        } else {
            b'='
        });
        out.push(if ch.len() > 2 {
            T[n as usize & 63]
        } else {
            b'='
        });
    }
}

fn scene(t: &Terminal, placeholders: bool, scroll: usize) -> TuiScene<'_> {
    TuiScene {
        size: (22, 9),
        session_area: rect(1, 1, 20, 8),
        panes: vec![PaneView {
            pane: PaneId(1),
            rect: rect(1, 1, 20, 8),
            origin: (0, 0),
            terminal: t,
            scroll,
            focused: true,
            selection: None,
            placeholders,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    }
}

fn kitty() -> OuterCaps {
    OuterCaps {
        color: ColorDepth::TrueColor,
        kitty_graphics: true,
        ..OuterCaps::default()
    }
}

#[test]
fn kitty_upload_place_and_delete() {
    let t = image_pane(4, 4, 4, 2, true);
    let caps = kitty();
    let mut comp = Compositor::default();
    let t0 = Instant::now();
    let mut out = Vec::new();
    comp.frame_at(&scene(&t, false, 0), &caps, t0, &mut out);
    check_output(&out, true, false).unwrap();
    golden("image_first_frame", &out);
    // The outer engine (which speaks Kitty graphics) took the upload and
    // the placement, and answered nothing (q=2).
    let mut o = outer(22, 9);
    o.advance(&out);
    assert!(!o.has_replies());
    assert_eq!(o.images().count(), 1);
    let pl: Vec<_> = o.image_placements().collect();
    assert_eq!(pl.len(), 1);
    // The pane's image anchor is at pane (2, 1): outer (3, 2).
    assert_eq!((pl[0].col, pl[0].row, pl[0].cols, pl[0].rows), (3, 2, 4, 2));
    // Nothing changes: nothing is written, nothing is uploaded again.
    let mut again = Vec::new();
    comp.frame_at(&scene(&t, false, 0), &caps, t0, &mut again);
    assert!(again.is_empty(), "{:?}", String::from_utf8_lossy(&again));
    // Scrolled so the image's first row is off the bottom... (scroll moves
    // the view up: the image moves down one row and is cropped).
    let mut t2 = t;
    t2.advance(b"\x1b[8;1H\r\n\r\n\r\n\r\n\r\n\r\n");
    let mut out = Vec::new();
    comp.frame_at(&scene(&t2, false, 0), &caps, t0, &mut out);
    // Scrolled out of view entirely: placement and image deleted.
    assert!(
        String::from_utf8_lossy(&out).contains("a=d,d=I"),
        "{:?}",
        String::from_utf8_lossy(&out)
    );
    o.advance(&out);
    assert_eq!(o.images().count(), 0);
    // Scrolling back in copy mode shows it again: uploaded again, placed.
    let mut out = Vec::new();
    comp.frame_at(
        &scene(&t2, false, 6),
        &caps,
        t0 + Duration::from_secs(1),
        &mut out,
    );
    check_output(&out, true, false).unwrap();
    o.advance(&out);
    assert_eq!(o.images().count(), 1);
    assert_eq!(o.image_placements().count(), 1);
}

#[test]
fn crop_to_the_pane() {
    let t = image_pane(8, 8, 4, 4, true);
    let p = t.image_placements().next().unwrap();
    // Pane 3 columns wide: the right column is cut and the source too.
    let v = visible_part(&p, rect(0, 0, 3, 8), 0).unwrap();
    assert_eq!((v.col, v.row, v.cols, v.rows), (2, 1, 1, 4));
    assert_eq!(v.src, [0, 0, 2, 8]);
    // Two rows visible at the bottom of a 3-row pane.
    let v = visible_part(&p, rect(0, 0, 20, 3), 0).unwrap();
    assert_eq!((v.row, v.rows), (1, 2));
    assert_eq!(v.src, [0, 0, 8, 4]);
    // Scrolled so the image's top two rows are above the pane: the anchor
    // row is 1 - 3 = -2 after the view moves... use a negative anchor by
    // shifting the view down is not possible; scroll moves the image down.
    let v = visible_part(&p, rect(0, 0, 20, 4), 1).unwrap();
    assert_eq!((v.row, v.rows), (2, 2));
    assert_eq!(v.src, [0, 0, 8, 4]);
    assert!(visible_part(&p, rect(0, 0, 20, 4), 10).is_none());
}

#[test]
fn crop_a_pane_clipped_on_the_left_and_top() {
    let t = image_pane(8, 8, 4, 4, true);
    let p = t.image_placements().next().unwrap();
    let whole = rect(0, 0, 20, 8);
    let v0 = visible_part(&p, whole, 0).unwrap();
    assert_eq!(visible_part_at(&p, whole, 0, (0, 0)), Some(v0));
    // The view starts one column and one row into the image: both are
    // cut from the left and top, in cells and in source pixels.
    let at = (v0.col + 1, v0.row + 1);
    let v = visible_part_at(&p, whole, 0, at).unwrap();
    assert_eq!((v.col, v.row), (0, 0));
    assert_eq!((v.cols, v.rows), (v0.cols - 1, v0.rows - 1));
    assert!(v.src[0] > v0.src[0] && v.src[1] > v0.src[1]);
    assert!(v.src[2] < v0.src[2] && v.src[3] < v0.src[3]);
    let right = |v: &crabitty_tui::image::Visible| v.src[0] + v.src[2];
    let bottom = |v: &crabitty_tui::image::Visible| v.src[1] + v.src[3];
    assert!(right(&v0).abs_diff(right(&v)) <= 1);
    assert!(bottom(&v0).abs_diff(bottom(&v)) <= 1);
    // A view past the image shows none of it.
    let past = (v0.col + v0.cols, 0);
    assert!(visible_part_at(&p, whole, 0, past).is_none());
}

#[test]
fn placeholder_without_kitty_graphics_or_before_decoding() {
    for (caps, decoded, placeholders) in [
        (OuterCaps::default(), true, false),
        (kitty(), false, false),
        (kitty(), true, true),
    ] {
        let t = image_pane(4, 4, 6, 3, decoded);
        let mut comp = Compositor::default();
        let mut out = Vec::new();
        comp.frame(&scene(&t, placeholders, 0), &caps, &mut out);
        check_output(&out, caps.kitty_graphics, false).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("\x1b_G"));
        let f = comp.last_frame().unwrap();
        // Footprint at outer (3..9, 2..5): shade with the label centred on
        // the middle row when it fits ("[image 4×4]" is 11 > 6: shade only).
        assert_eq!(f.cell(3, 2).unwrap().ch, '░');
        assert_eq!(f.cell(8, 4).unwrap().ch, '░');
        assert_ne!(f.cell(9, 2).unwrap().ch, '░');
        let mut o = outer(22, 9);
        o.advance(&out);
        support::assert_outer_matches(&o, f, &caps);
    }
    let t = image_pane(16, 8, 14, 3, false);
    let mut comp = Compositor::default();
    comp.frame(&scene(&t, true, 0), &OuterCaps::default(), &mut Vec::new());
    let row = comp.last_frame().unwrap().row_text(3);
    assert!(row.contains("░[image 16×8]░"), "{row:?}");
}

#[test]
fn upload_cap_defers_images() {
    // An image larger than one second's budget is uploaded when the bucket
    // is full, then the next waits for the refill and shows a placeholder.
    let side = 1500u32; // 9 MB raw, 12 MB base64 each: two start, the third waits
    let a = image_pane(side, side, 4, 2, true);
    let b = image_pane(side, side, 4, 2, true);
    let c = image_pane(side, side, 4, 2, true);
    let caps = kitty();
    let t0 = Instant::now();
    let mut comp = Compositor::default();
    let mk = |x: u16| PaneView {
        pane: PaneId(u64::from(x / 7) + 1),
        rect: rect(x, 0, 6, 8),
        origin: (0, 0),
        terminal: [&a, &b, &c][usize::from(x / 7)],
        scroll: 0,
        focused: false,
        selection: None,
        placeholders: false,
    };
    let s = TuiScene {
        size: (22, 9),
        session_area: rect(0, 0, 20, 8),
        panes: vec![mk(0), mk(7), mk(14)],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    let mut out = Vec::new();
    comp.frame_at(&s, &caps, t0, &mut out);
    let uploads = |o: &[u8]| String::from_utf8_lossy(o).matches("a=t").count();
    let first = uploads(&out);
    assert!(
        (1..3).contains(&first),
        "{first} uploads in the first frame"
    );
    let f = comp.last_frame().unwrap();
    assert_eq!(
        f.cell(16, 1).unwrap().ch,
        '░',
        "the waiting image is a placeholder"
    );
    // A second later the budget allows more.
    let mut out2 = Vec::new();
    comp.frame_at(&s, &caps, t0 + Duration::from_secs(1), &mut out2);
    assert!(uploads(&out2) >= 1);
    // Detach removes every image.
    let mut bye = Vec::new();
    comp.release(&mut bye);
    assert!(String::from_utf8_lossy(&bye).matches("a=d,d=I").count() >= 2);
}
