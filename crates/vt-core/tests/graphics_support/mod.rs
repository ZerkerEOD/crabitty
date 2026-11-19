//! Helpers for the `graphics_*` integration tests (inline-images spec).
#![allow(dead_code)]

use std::sync::Arc;

use crabitty_vt_core::graphics::{DecodeJob, OwnedPixels, PlacementView};
use crabitty_vt_core::{Config, Size, Terminal};

/// A terminal with a known cell size of 10 x 20 pixels.
pub fn term(cols: u16, rows: u16) -> Terminal {
    term_with(cols, rows, |_| {})
}

/// [`term`] with the configuration adjusted by `f`.
pub fn term_with(cols: u16, rows: u16, f: impl FnOnce(&mut Config)) -> Terminal {
    let mut c = Config {
        size: Size::new(cols, rows),
        cell_pixels: (10, 20),
        ..Config::default()
    };
    c.limits.scrollback_rows = 100;
    f(&mut c);
    Terminal::new(c)
}

/// Standard base64 with padding (RFC 4648 section 4).
pub fn b64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// `ESC _ G <control> ; <payload> ESC \`.
pub fn cmd(control: &str, payload: &str) -> String {
    if payload.is_empty() {
        format!("\x1b_G{control}\x1b\\")
    } else {
        format!("\x1b_G{control};{payload}\x1b\\")
    }
}

/// Feeds and returns the replies.
pub fn feed(t: &mut Terminal, s: &str) -> String {
    t.advance(s.as_bytes());
    replies(t)
}

/// Pending replies as a string.
pub fn replies(t: &mut Terminal) -> String {
    let mut out = Vec::new();
    t.take_replies(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// An `w` x `h` RGBA image, every pixel `px`.
pub fn rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat((w * h) as usize)
}

/// Transmits an RGBA image with extra control keys; returns the replies.
pub fn send_rgba(t: &mut Terminal, keys: &str, w: u32, h: u32) -> String {
    let data = b64(&rgba(w, h, [1, 2, 3, 255]));
    feed(t, &cmd(&format!("f=32,s={w},v={h},{keys}"), &data))
}

/// [`send_rgba`] in 4096-byte chunks (the documented chunk size).
pub fn send_rgba_chunked(t: &mut Terminal, keys: &str, w: u32, h: u32) -> String {
    let data = b64(&rgba(w, h, [1, 2, 3, 255]));
    let chunks: Vec<&str> = data
        .as_bytes()
        .chunks(4096)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    let mut out = String::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let control = if i == 0 {
            format!("f=32,s={w},v={h},{keys},m={more}")
        } else {
            format!("m={more}")
        };
        out += &feed(t, &cmd(&control, c));
    }
    out
}

/// The header of a PNG of the given size followed by junk: enough for the
/// engine, which reads only IHDR.
pub fn png_header(w: u32, h: u32) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&[8, 6, 0, 0, 0, 1, 2, 3, 4]);
    v
}

/// Decodes every pending job with solid pixels of the right size.
pub fn decode_all(t: &mut Terminal) -> Vec<DecodeJob> {
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    for j in &jobs {
        let px = OwnedPixels {
            width: j.width,
            height: j.height,
            data: vec![255; (j.width * j.height * 4) as usize],
        };
        t.finish_image_decode(j.key, Ok(Arc::new(px)));
    }
    jobs
}

/// The active screen's placements.
pub fn placements(t: &Terminal) -> Vec<PlacementView> {
    t.image_placements().collect()
}

/// Cursor (row, col).
pub fn cursor(t: &Terminal) -> (u16, u16) {
    let c = t.cursor();
    (c.row, c.col)
}
