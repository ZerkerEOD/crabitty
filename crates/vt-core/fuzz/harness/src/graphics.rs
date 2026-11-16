//! `graphics` target: the Kitty graphics command parser and image state
//! machine (inline-images spec section 11).
//!
//! Input: a configuration byte, then operations. Each operation is a
//! selector byte followed by its own bytes: a structured graphics command
//! (keys and values chosen from the input, payload as base64 of input bytes
//! or as raw input bytes, chunked or not), a raw APC `G` body, a terminal
//! sequence that interacts with images (scrolls, margins, clears, screen
//! switches, reset), a resize, decode completions (right size, wrong size,
//! failure), an out-of-band abort, or a save/restore round trip.
//!
//! Invariants after every operation: the image limits hold (count,
//! placements, memory within the cap plus one transmission in assembly);
//! every placement names a stored image and lies where the grid has rows;
//! every reply is a well-formed APC (or another reply the stream asked
//! for); and a save restores and re-saves to an equal state.

use std::sync::Arc;

use hermitty_vt_core::graphics::{DecodeError, OwnedPixels};
use hermitty_vt_core::snapshot::SaveOptions;
use hermitty_vt_core::{Config, Size, Terminal};

use crate::reader::Reader;

const KEYS: &[u8] = b"aqftsvSOiIpomNxywhXYcrCUzPQHVde";
const CHAR_VALUES: &[u8] = b"tTqpdfacsdzZaAiInNcCpPqQrRxXyY";
const SEQS: &[&[u8]] = &[
    b"\n",
    b"\r\n",
    b"\x1b[S",
    b"\x1b[3S",
    b"\x1b[T",
    b"\x1b[2;5r",
    b"\x1b[r",
    b"\x1b[2J",
    b"\x1b[3J",
    b"\x1b[J",
    b"\x1b[?1049h",
    b"\x1b[?1049l",
    b"\x1b[?47h",
    b"\x1b[?1047l",
    b"\x1bc",
    b"\x1b[!p",
    b"\x1b[?69h\x1b[2;6s",
    b"\x1b[?69l",
    b"\x1bM",
    b"\x1bD",
    b"\x1b[L",
    b"\x1b[M",
    b"\x1b[H",
    b"\x1b[5;3H",
    b"text text text",
    b"\x1b[?3h\x1b[?40h",
];

fn b64(data: &[u8]) -> Vec<u8> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    s
}

fn config(h: u8) -> Config {
    let mut c = Config {
        size: Size::new(4 + u16::from(h & 15), 3 + u16::from((h >> 4) & 7)),
        cell_pixels: if h & 0x80 != 0 { (0, 0) } else { (7, 13) },
        ..Config::default()
    };
    c.limits.scrollback_rows = 20;
    // Small limits make the overflow paths reachable.
    c.limits.images.max_images = 4;
    c.limits.images.max_placements = 6;
    c.limits.images.max_payload_bytes = 4096;
    c.limits.images.max_memory_bytes = 1 << 20;
    c.limits.images.max_dimension = 300;
    c.limits.images.max_pixels = 40_000;
    c
}

fn value(r: &mut Reader<'_>, key: u8) -> Vec<u8> {
    match key {
        b'a' | b't' | b'o' | b'd' | b'e' => {
            vec![CHAR_VALUES[r.below(CHAR_VALUES.len() as u32) as usize]]
        }
        b'f' => [&b"24"[..], b"32", b"100", b"8", b"7"][r.below(5) as usize].to_vec(),
        b'z' | b'H' | b'V' => format!("{}", r.u16() as i16).into_bytes(),
        b'm' | b'C' | b'U' | b'q' => format!("{}", r.below(3)).into_bytes(),
        _ => match r.below(4) {
            0 => format!("{}", r.u32()).into_bytes(),
            1 => b"x".to_vec(),
            _ => format!("{}", r.below(40)).into_bytes(),
        },
    }
}

fn command(r: &mut Reader<'_>) -> Vec<u8> {
    let mut out = b"\x1b_G".to_vec();
    let n = r.below(8);
    for i in 0..n {
        if i > 0 {
            out.push(b',');
        }
        let key = KEYS[r.below(KEYS.len() as u32) as usize];
        out.push(key);
        out.push(b'=');
        out.extend(value(r, key));
    }
    if r.bool() {
        out.push(b';');
        let len = usize::from(r.u8());
        let raw = r.take(len);
        if r.bool() {
            out.extend(b64(raw));
        } else {
            out.extend_from_slice(raw);
        }
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// A plausible image transmission: format, sizes and data that mostly
/// agree, sometimes chunked.
fn transmission(r: &mut Reader<'_>, t: &mut Terminal) {
    let w = 1 + r.below(12);
    let h = 1 + r.below(12);
    let fmt = [24u32, 32][r.below(2) as usize];
    let bpp = fmt / 8;
    let action = [b'T', b't', b'q', b'T'][r.below(4) as usize] as char;
    let id = r.below(5);
    let mut data = vec![r.u8(); (w * h * bpp) as usize];
    if r.below(4) == 0 {
        data.truncate(r.below(data.len() as u32 + 1) as usize);
    }
    let enc = b64(&data);
    let chunk = 1 + usize::from(r.u8()) * 4;
    let pieces: Vec<&[u8]> = enc.chunks(chunk).collect();
    let extra = format!(
        ",z={},c={},r={},X={},Y={},C={}",
        r.u8() as i8,
        r.below(4),
        r.below(4),
        r.below(9),
        r.below(15),
        r.below(2)
    );
    for (i, p) in pieces.iter().enumerate() {
        let more = u8::from(i + 1 < pieces.len());
        let mut s = if i == 0 {
            format!("\x1b_Ga={action},i={id},f={fmt},s={w},v={h}{extra},m={more};").into_bytes()
        } else {
            format!("\x1b_Gm={more};").into_bytes()
        };
        s.extend_from_slice(p);
        s.extend_from_slice(b"\x1b\\");
        t.advance(&s);
        check(t);
    }
    if pieces.is_empty() {
        t.advance(format!("\x1b_Ga={action},i={id},f={fmt},s={w},v={h}\x1b\\").as_bytes());
    }
}

fn finish_decodes(r: &mut Reader<'_>, t: &mut Terminal) {
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    for j in jobs {
        match r.below(4) {
            0 => t.finish_image_decode(j.key, Err(DecodeError::Corrupt)),
            1 => t.finish_image_decode(
                j.key,
                Ok(Arc::new(OwnedPixels {
                    width: j.width + 1,
                    height: j.height,
                    data: vec![0; ((j.width + 1) * j.height * 4) as usize],
                })),
            ),
            _ => t.finish_image_decode(
                j.key,
                Ok(Arc::new(OwnedPixels {
                    width: j.width,
                    height: j.height,
                    data: vec![9; (j.width * j.height * 4) as usize],
                })),
            ),
        }
    }
}

fn check(t: &mut Terminal) {
    let l = t.config().limits.images;
    let size = t.size();
    assert!(t.images().count() <= l.max_images as usize, "image count");
    let mem = t.image_memory_bytes();
    assert!(
        mem <= l.max_memory_bytes + l.max_payload_bytes as u64,
        "image memory {mem}"
    );
    let keys: Vec<_> = t.images().map(|i| i.key).collect();
    let hist = t.grid().history_len() as i64;
    let mut n = 0;
    for p in t.image_placements() {
        n += 1;
        assert!(keys.contains(&p.image), "placement of a missing image");
        assert!(p.cols >= 1 && p.rows >= 1);
        assert!(u32::from(p.clip_top) + u32::from(p.clip_bottom) < u32::from(p.rows));
        assert!(p.col < size.cols, "placement column off the page");
        assert!(p.row < i64::from(size.rows), "placement below the page");
        let (_, end) = p.visible_rows();
        assert!(end > -hist, "placement beyond the scrollback");
        assert!(p.cell.0 > 0 && p.cell.1 > 0);
        assert!(p.src[2] > 0 && p.src[3] > 0);
    }
    assert!(n <= l.max_placements as usize);
    let mut out = Vec::new();
    t.take_replies(&mut out);
    let mut rest = &out[..];
    while let Some(i) = rest.windows(3).position(|w| w == b"\x1b_G") {
        let body = &rest[i + 3..];
        let end = body
            .windows(2)
            .position(|w| w == b"\x1b\\")
            .expect("graphics reply terminated");
        assert!(
            body[..end].iter().all(|b| (0x20..0x7f).contains(b)),
            "printable reply"
        );
        rest = &body[end + 2..];
    }
}

fn round_trip(t: &Terminal) -> Terminal {
    let cfg = t.config().clone();
    let s = t.save_state(&SaveOptions::default());
    let r = Terminal::restore_state(&s, cfg).expect("an honest state restores");
    assert_eq!(r.save_state(&SaveOptions::default()), s, "re-save differs");
    assert_eq!(r.digest(), t.digest());
    r
}

/// The target body.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let cfg = config(r.u8());
    let mut t = Terminal::new(cfg);
    let mut ops = 0;
    while !r.is_empty() && ops < 64 {
        ops += 1;
        match r.below(10) {
            0 | 1 => {
                let c = command(&mut r);
                t.advance(&c);
            }
            2 => transmission(&mut r, &mut t),
            3 => {
                let len = usize::from(r.u8() % 64);
                let mut s = b"\x1b_G".to_vec();
                s.extend_from_slice(r.take(len));
                s.extend_from_slice(b"\x1b\\");
                t.advance(&s);
            }
            4 | 5 => {
                let s = SEQS[r.below(SEQS.len() as u32) as usize];
                t.advance(s);
            }
            6 => {
                let cols = 1 + r.below(30) as u16;
                let rows = 1 + r.below(12) as u16;
                t.resize(Size::new(cols, rows));
            }
            7 => finish_decodes(&mut r, &mut t),
            8 => {
                let _ = t.abort_image_upload();
            }
            _ => t = round_trip(&t),
        }
        check(&mut t);
    }
    let _ = round_trip(&t);
}
