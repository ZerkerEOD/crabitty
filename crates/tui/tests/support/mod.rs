//! Shared helpers for the crate's integration tests: pane engines, an outer
//! vt-core engine that receives the compositor's output, and golden files.
#![allow(dead_code)]

use std::path::PathBuf;

use crabitty_tui::encode::{CellWidth, Frame, OuterColor, OuterStyle, attr};
use crabitty_tui::{CellRect, OuterCaps};
use crabitty_vt_core::grid::CellFlags;
use crabitty_vt_core::{Color, Config, Event, Size, Terminal, Underline};

/// A pane engine of `cols` × `rows` fed `bytes`.
pub fn pane(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    t.advance(bytes);
    t
}

/// The outer terminal stand-in: our own engine, as an owner (so a query
/// that reached it would produce a reply).
pub fn outer(cols: u16, rows: u16) -> Terminal {
    pane(cols, rows, b"")
}

pub fn rect(x: u16, y: u16, cols: u16, rows: u16) -> CellRect {
    CellRect { x, y, cols, rows }
}

fn color(c: OuterColor) -> Color {
    match c {
        OuterColor::Default => Color::Default,
        OuterColor::Index(i) => Color::Palette(i),
        OuterColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Checks that the outer engine shows exactly the compositor's frame: the
/// text, width and rendition of every cell, and hyperlinks.
pub fn assert_outer_matches(outer: &Terminal, frame: &Frame, caps: &OuterCaps) {
    let (cols, rows) = frame.size();
    assert_eq!(outer.size(), Size::new(cols, rows), "outer size");
    let grid = outer.grid();
    for y in 0..rows {
        let row = grid.active_row(y).expect("row");
        for x in 0..cols {
            let want = frame.cell(x, y).expect("cell");
            let got = row.cell(x).expect("outer cell");
            let flags = got.flags();
            let ctx = format!("cell ({x},{y}) want {want:?}");
            match want.width {
                CellWidth::Spacer => {
                    assert!(flags.contains(CellFlags::SPACER), "{ctx}: not a spacer");
                    continue;
                }
                CellWidth::Wide => assert!(flags.contains(CellFlags::WIDE), "{ctx}: not wide"),
                CellWidth::Narrow => assert!(!flags.contains(CellFlags::WIDE), "{ctx}: wide"),
            }
            let text = if got.cell().is_empty() {
                " ".to_owned()
            } else {
                got.text()
            };
            assert_eq!(text, want.text(), "{ctx}: text");
            let s = got.style();
            let w: &OuterStyle = &want.style;
            // An erased cell keeps only the background (the outer engine
            // erases with the pen's background, which is the default here).
            if got.cell().is_empty() && want.ch == ' ' {
                assert_eq!(s.bg, color(w.bg), "{ctx}: erased bg");
                continue;
            }
            assert_eq!(s.fg, color(w.fg), "{ctx}: fg");
            assert_eq!(s.bg, color(w.bg), "{ctx}: bg");
            let a = s.attributes;
            let bits = [
                (a.bold, attr::BOLD),
                (a.faint, attr::FAINT),
                (a.italic, attr::ITALIC),
                (a.blink, attr::BLINK),
                (a.inverse, attr::INVERSE),
                (a.invisible, attr::INVISIBLE),
                (a.strikethrough, attr::STRIKE),
                (a.overline, attr::OVERLINE),
            ]
            .iter()
            .fold(0u8, |acc, (on, b)| if *on { acc | b } else { acc });
            assert_eq!(bits, w.attrs, "{ctx}: attributes");
            assert_eq!(s.underline, w.underline, "{ctx}: underline");
            if caps.styled_underline && w.underline != Underline::None {
                assert_eq!(
                    s.underline_color,
                    color(w.ul_color),
                    "{ctx}: underline colour"
                );
            }
            let link = got
                .hyperlink()
                .and_then(|id| outer.hyperlink_by_id(id))
                .map(|h| h.uri().to_owned());
            assert_eq!(link.as_deref(), frame.link(want), "{ctx}: link");
        }
    }
}

/// Asserts the outer engine received no query, title, clipboard or
/// notification: only drawing reached it.
pub fn assert_outer_untouched(outer: &mut Terminal) {
    assert!(!outer.has_replies(), "a query reached the outer terminal");
    assert_eq!(outer.title(), "", "the title changed");
    for e in outer.drain_events() {
        match e {
            Event::TitleChanged
            | Event::IconTitleChanged
            | Event::ClipboardWrite { .. }
            | Event::ClipboardReadRequest { .. }
            | Event::Notification { .. }
            | Event::Bell
            | Event::WorkingDirectoryChanged => panic!("outer event {e:?}"),
            _ => {}
        }
    }
}

/// Makes control bytes visible for golden files.
pub fn escape(b: &[u8]) -> String {
    let mut s = String::new();
    for c in String::from_utf8_lossy(b).chars() {
        match c {
            '\x1b' => s.push_str("\\e"),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            c if c.is_control() => s.push_str(&format!("\\x{:02x}", c as u32)),
            c => s.push(c),
        }
    }
    // One line per sequence start keeps diffs readable.
    s.replace("\\e[", "\n\\e[").trim_start().to_owned() + "\n"
}

/// Compares `bytes` with `tests/golden/<name>.txt` (escaped); with
/// `BLESS=1` writes the file instead.
pub fn golden(name: &str, bytes: &[u8]) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.txt"));
    let got = escape(bytes);
    if std::env::var_os("BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with BLESS=1 to create)", path.display()));
    assert_eq!(got, want, "golden {name} differs");
}

/// A small deterministic generator (xorshift64*), for property tests.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}
