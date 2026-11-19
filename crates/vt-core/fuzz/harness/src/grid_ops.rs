//! `grid_ops` target: structured sequences of grid operations with invariant
//! checks after every step (spec 7, `grid_ops`).
//!
//! The grid mutation contract (`grid/ops.rs`) is crate-internal, so each
//! operation is issued as the control sequence that drives it (ECMA-48, DEC
//! STD 070 and xterm ctlseqs forms) and the grid is checked through the
//! public read API. The op mix favours what is hardest for the grid: wide
//! characters next to insert/delete/erase, graphemes, links, protected
//! cells, rectangles, margins and scroll regions, and screen switches.

use crabitty_vt_core::{Config, Size, Terminal};

use crate::check::{self, Origin};
use crate::reader::Reader;

/// Number of distinct operations.
pub const OPS: u8 = 40;

/// Emoji and cluster samples (UTS #51, UAX #29): VS16 widening, ZWJ, skin
/// tone modifier, regional-indicator pair, keycap.
pub const CLUSTERS: [&str; 8] = [
    "\u{2764}\u{fe0f}",
    "\u{1f469}\u{200d}\u{1f4bb}",
    "\u{1f44d}\u{1f3fd}",
    "\u{1f1ec}\u{1f1e7}",
    "1\u{fe0f}\u{20e3}",
    "e\u{301}\u{302}",
    "\u{0915}\u{094d}\u{0937}",
    "\u{1100}\u{1161}\u{11a8}",
];

fn csi(out: &mut Vec<u8>, body: &str) {
    out.extend_from_slice(b"\x1b[");
    out.extend_from_slice(body.as_bytes());
}

/// Appends the bytes for one operation read from `r`.
#[allow(clippy::too_many_lines)]
pub fn op(r: &mut Reader<'_>, out: &mut Vec<u8>) -> Option<Size> {
    let code = r.u8() % OPS;
    let a = r.u8();
    let b = r.u8();
    let (n, m) = (u16::from(a), u16::from(b));
    match code {
        0 => {
            let len = usize::from(a % 48);
            out.extend(r.take(len).iter().map(|&x| 0x20 + x % 0x5F));
        }
        1 => {
            for i in 0..=(a % 8) {
                let c = char::from_u32(0x4E00 + u32::from(b) + u32::from(i)).unwrap_or('?');
                out.extend_from_slice(c.to_string().as_bytes());
            }
        }
        2 => out.extend_from_slice(CLUSTERS[usize::from(a % 8)].as_bytes()),
        // A combining mark or ZWJ alone, possibly joining the previous cell.
        3 => out.extend_from_slice(
            ["\u{301}", "\u{200d}", "\u{fe0f}", "\u{20e3}"][usize::from(a % 4)].as_bytes(),
        ),
        4 => csi(out, &format!("{n};{m}H")),
        5 => csi(
            out,
            &format!(
                "{}{}",
                n % 300,
                ["A", "B", "C", "D", "E", "F", "G", "d"][usize::from(b % 8)]
            ),
        ),
        6 => csi(out, &format!("{n}@")),
        7 => csi(out, &format!("{n}P")),
        8 => csi(out, &format!("{n}X")),
        9 => csi(out, &format!("{}K", a % 3)),
        10 => csi(out, &format!("{}J", a % 4)),
        11 => csi(out, &format!("{n}L")),
        12 => csi(out, &format!("{n}M")),
        13 => csi(out, &format!("{n}S")),
        14 => csi(out, &format!("{n}T")),
        15 => csi(out, &format!("{n};{m}r")),
        16 => csi(out, &format!("{n};{m}s")),
        17 => csi(out, if a & 1 == 0 { "?69h" } else { "?69l" }),
        18 => out.extend_from_slice(
            [
                &b"\n"[..],
                b"\r",
                b"\x08",
                b"\t",
                b"\x1bD",
                b"\x1bM",
                b"\x1bE",
                b"\x0b",
            ][usize::from(a % 8)],
        ),
        19 => out.extend_from_slice(b"\x1b#8"),
        20 => csi(out, &format!("{n}b")),
        21 => csi(
            out,
            &match a % 6 {
                0 => format!("48;5;{b}m"),
                1 => format!("38;2;{a};{b};7m"),
                2 => format!("{}m", [1, 3, 4, 7, 9, 53][usize::from(b % 6)]),
                3 => format!("4:{}m", b % 6),
                4 => format!("58:2::{a}:{b}:1m"),
                _ => "0m".to_string(),
            },
        ),
        22 => {
            if a & 1 == 0 {
                out.extend_from_slice(
                    format!("\x1b]8;id={b};https://example.test/{a}\x1b\\").as_bytes(),
                );
            } else {
                out.extend_from_slice(b"\x1b]8;;\x1b\\");
            }
        }
        23 => csi(
            out,
            &format!(
                "?{}{}",
                [1049, 47, 1047, 1048][usize::from(a % 4)],
                if b & 1 == 0 { "h" } else { "l" }
            ),
        ),
        24 => csi(out, if a & 1 == 0 { "?7h" } else { "?7l" }),
        25 => csi(out, if a & 1 == 0 { "4h" } else { "4l" }),
        26 => csi(out, if a & 1 == 0 { "?6h" } else { "?6l" }),
        27 => {
            out.extend_from_slice(format!("\x1b#{}", [3, 4, 5, 6][usize::from(a % 4)]).as_bytes())
        }
        28 => {
            csi(out, &format!("{}\"q", a % 3));
            csi(
                out,
                &format!("?{}{}", b % 3, if a & 4 == 0 { "J" } else { "K" }),
            );
        }
        29 => {
            let (t, l, bo, ri) = (r.u8() % 30, r.u8() % 90, r.u8() % 30, r.u8() % 90);
            let s = match a % 6 {
                0 => format!("{};{t};{l};{bo};{ri}$x", 0x20 + u16::from(b % 0x5F)),
                1 => format!("{t};{l};{bo};{ri}$z"),
                2 => format!("{t};{l};{bo};{ri};1;{};{};1$v", b % 30, r.u8() % 90),
                3 => format!(
                    "{t};{l};{bo};{ri};{}$r",
                    [0, 1, 4, 5, 7][usize::from(b % 5)]
                ),
                4 => format!(
                    "{t};{l};{bo};{ri};{}$t",
                    [0, 1, 4, 5, 7][usize::from(b % 5)]
                ),
                _ => format!("{t};{l};{bo};{ri}${{"),
            };
            csi(out, &s);
        }
        30 => csi(out, &format!("{n}'{}", if b & 1 == 0 { "}" } else { "~" })),
        31 => csi(out, &format!("{n} {}", if b & 1 == 0 { "@" } else { "A" })),
        32 => out.extend_from_slice(if a & 1 == 0 { b"\x1b7" } else { b"\x1b8" }),
        33 => return Some(Size::new(1 + n % 48, 1 + m % 20)),
        34 => {
            if a & 1 == 0 {
                out.extend_from_slice(b"\x1bH");
            } else {
                csi(out, &format!("{}g", b % 4));
            }
        }
        35 => {
            csi(out, "?40h");
            csi(out, if a & 1 == 0 { "?3h" } else { "?3l" });
        }
        36 => out.extend_from_slice(b"\x1bc"),
        37 => out.extend_from_slice(
            format!(
                "\x1b]133;{}\x07",
                ["A", "B", "C", "D;1", "D"][usize::from(a % 5)]
            )
            .as_bytes(),
        ),
        38 => {
            let len = usize::from(a % 16);
            out.extend_from_slice(r.take(len));
        }
        _ => csi(out, &format!("{}*x", a % 3)),
    }
    None
}

/// Target body: header (columns, rows), then operations until the input
/// ends. Invariants are checked after every operation.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let size = Size::new(1 + u16::from(r.u8() % 48), 1 + u16::from(r.u8() % 20));
    let mut config = Config {
        size,
        ..Config::default()
    };
    config.limits.scrollback_rows = 32;
    config.reports.rectangle_checksum = true;
    let mut t = Terminal::new(config);
    let mut buf = Vec::new();
    let mut steps = 0;
    while !r.is_empty() && steps < 512 {
        buf.clear();
        if let Some(s) = op(&mut r, &mut buf) {
            t.resize(s);
        }
        t.advance(&buf);
        let _ = check::drain(&mut t);
        check::terminal(&t, Origin::Stream);
        steps += 1;
    }
}
