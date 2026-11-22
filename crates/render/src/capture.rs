//! Row snapshots taken under the terminal lock (renderer spec section 5.1).
//!
//! A [`RowContent`] holds everything that decides a row's pixels: each
//! column's resolved [`Paint`], the clusters' text, the line attribute and
//! the cursor column when the cursor is on the row (shaping breaks there).
//! It is the row cache's key: hashed for lookup and compared in full on a
//! hit, so a hash collision (which terminal output could try to provoke)
//! never shows another row's content.

use std::hash::{Hash, Hasher};

use crabitty_text::FaceStyle;
use crabitty_vt_core::grid::{CellFlags, LineAttr, RowRef, Style};

use crabitty_vt_core::grid::Underline;

use crate::color::{Colors, Paint, readable, resolve_marked};
use crate::contrast::{ContrastMemo, keeps_its_colour};
use crate::view::HighlightColors;
use crate::{Highlight, HighlightKind, RenderOptions, Span};

/// One grapheme cluster of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Cluster {
    pub col: u16,
    /// Cells the cluster occupies (1 or 2).
    pub width: u8,
    /// Byte range in [`RowContent::text`].
    pub start: u32,
    pub len: u32,
    pub style: FaceStyle,
    /// A two-column cluster stored in one cell (a terminal one column
    /// wide): its glyph is clipped to the cell.
    pub squeezed: bool,
}

/// A captured row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RowContent {
    /// One per column.
    pub paints: Vec<Paint>,
    pub text: String,
    pub clusters: Vec<Cluster>,
    pub line_attr: LineAttr,
    pub cursor_col: Option<u16>,
}

impl RowContent {
    pub fn cluster_text(&self, c: &Cluster) -> &str {
        &self.text[c.start as usize..(c.start + c.len) as usize]
    }

    /// Whether column `col` holds no visible cluster (glyph overflow rule).
    pub fn is_blank(&self, col: u16) -> bool {
        self.clusters
            .binary_search_by(|c| {
                if u32::from(c.col) + u32::from(c.width) <= u32::from(col) {
                    std::cmp::Ordering::Less
                } else if c.col > col {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .map_or(true, |i| {
                let c = &self.clusters[i];
                self.cluster_text(c) == " "
            })
    }

    /// The row-cache hash. Each cell is packed into one word first: one
    /// hasher step per cell instead of one per field keeps this cheap on a
    /// full-screen scroll. Lossy packing is fine because hits are verified
    /// by equality.
    pub fn hash64(&self) -> u64 {
        let mut h = FastHasher::default();
        h.write_usize(self.paints.len());
        for p in &self.paints {
            let rgb = |c: crabitty_vt_core::grid::Rgb| {
                u64::from(c.r) | u64::from(c.g) << 8 | u64::from(c.b) << 16
            };
            let w =
                rgb(p.fg) | rgb(p.bg) << 24 | (p.underline as u64) << 48 | u64::from(p.bits) << 56;
            h.write_u64(w ^ rgb(p.deco).rotate_left(37));
        }
        h.write(self.text.as_bytes());
        for c in &self.clusters {
            h.write_u64(
                u64::from(c.col)
                    | u64::from(c.width) << 16
                    | u64::from(c.len) << 24
                    | (c.style as u64) << 56
                    | u64::from(c.squeezed) << 60,
            );
        }
        self.line_attr.hash(&mut h);
        self.cursor_col.hash(&mut h);
        h.finish()
    }

    /// Captures `row` with resolved colours. `selected` holds this row's
    /// selection spans, `marks` its highlights (search matches, hovered
    /// links) drawn with `hl`. `memo` is shared by the rows of one
    /// capture.
    #[allow(clippy::too_many_arguments)]
    pub fn capture(
        &mut self,
        row: RowRef<'_>,
        colors: &Colors,
        opts: &RenderOptions,
        selected: &[Span],
        marks: &[Highlight],
        hl: &HighlightColors,
        cursor_col: Option<u16>,
        ambiguous_wide: bool,
        memo: &mut ContrastMemo,
    ) {
        self.paints.clear();
        self.text.clear();
        self.clusters.clear();
        self.line_attr = row.row().line_attr();
        self.cursor_col = cursor_col;
        let mut last_style = None;
        let mut last_mark = Mark::default();
        let mut last_paint = Paint::default();
        // Whether the minimum contrast changed a text colour in this row.
        let mut corrected = false;
        for cell in row.cells() {
            let col = self.paints.len() as u16;
            let mark = Mark::at(col, selected, marks);
            let sid = cell.cell().style_id();
            // Runs of one style are common; resolve once per run.
            let paint = if last_style == Some(sid) && last_mark == mark {
                last_paint
            } else {
                let style = cell.style();
                let mut p = mark.paint(style, colors, opts, hl);
                // Off (1, the renderer's default) costs this comparison.
                if opts.minimum_contrast > 1.0 {
                    corrected |= readable(&mut p, style, opts, memo);
                }
                last_style = Some(sid);
                last_mark = mark;
                last_paint = p;
                p
            };
            self.paints.push(paint);
            let flags = cell.flags();
            if flags.contains(CellFlags::SPACER) || cell.cell().is_empty() {
                continue;
            }
            let start = self.text.len() as u32;
            cell.write_text(&mut self.text);
            let len = self.text.len() as u32 - start;
            let wide = flags.contains(CellFlags::WIDE);
            let squeezed = !wide && {
                let first = cell.cell().ch().unwrap_or(' ');
                !first.is_ascii()
                    && crabitty_vt_core::unicode::cluster_width(
                        &self.text[start as usize..],
                        ambiguous_wide,
                    ) >= 2
            };
            let a = cell.style().attributes;
            let style = match (a.bold, a.italic) {
                (false, false) => FaceStyle::Regular,
                (true, false) => FaceStyle::Bold,
                (false, true) => FaceStyle::Italic,
                (true, true) => FaceStyle::BoldItalic,
            };
            self.clusters.push(Cluster {
                col,
                width: if wide { 2 } else { 1 },
                start,
                len,
                style,
                squeezed,
            });
        }
        if corrected {
            self.keep_shape_colours(row, colors, opts, selected, marks, hl);
        }
    }

    /// Gives the cells whose character keeps its colour
    /// ([`keeps_its_colour`]) the paint the program asked for. Only a row
    /// in which the minimum contrast changed a text colour comes here, so
    /// every other row pays nothing for these characters. A run of such
    /// cells is resolved once.
    fn keep_shape_colours(
        &mut self,
        row: RowRef<'_>,
        colors: &Colors,
        opts: &RenderOptions,
        selected: &[Span],
        marks: &[Highlight],
        hl: &HighlightColors,
    ) {
        let mut last_style = None;
        let mut last_mark = Mark::default();
        let mut last_paint = Paint::default();
        for (col, (cell, paint)) in row.cells().zip(&mut self.paints).enumerate() {
            if !cell.cell().ch().is_some_and(keeps_its_colour) {
                continue;
            }
            let mark = Mark::at(col as u16, selected, marks);
            let sid = cell.cell().style_id();
            if last_style != Some(sid) || last_mark != mark {
                last_style = Some(sid);
                last_mark = mark;
                last_paint = mark.paint(cell.style(), colors, opts, hl);
            }
            *paint = last_paint;
        }
    }
}

/// What marks one cell: selection, search highlight (0 none, 1 match,
/// 2 current match) and a hovered link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mark {
    selected: bool,
    search: u8,
    link: bool,
}

impl Mark {
    /// The paint of a cell of `style` with this mark, as the program
    /// asked for it: the selection's colours, else a search highlight's,
    /// and a hovered link's underline where the cell has none.
    fn paint(
        self,
        style: &Style,
        colors: &Colors,
        opts: &RenderOptions,
        hl: &HighlightColors,
    ) -> Paint {
        let colours = if self.selected {
            Some((opts.selection_bg, opts.selection_fg))
        } else {
            match self.search {
                2 => Some((hl.search_current_bg, hl.search_current_fg)),
                1 => Some((hl.search_match_bg, hl.search_match_fg)),
                _ => None,
            }
        };
        let mut p = resolve_marked(style, colors, colours, opts);
        if self.link && p.underline == Underline::None {
            p.underline = Underline::Single;
        }
        p
    }

    fn at(col: u16, selected: &[Span], marks: &[Highlight]) -> Self {
        let inside = |s: &Span| s.start <= col && col < s.end;
        let mut m = Self {
            selected: selected.iter().any(inside),
            ..Self::default()
        };
        for h in marks.iter().filter(|h| inside(&h.span)) {
            match h.kind {
                HighlightKind::SearchMatch => m.search = m.search.max(1),
                HighlightKind::SearchCurrent => m.search = 2,
                HighlightKind::LinkHover => m.link = true,
            }
        }
        m
    }
}

/// A small multiplicative hasher (row keys are verified by equality, so
/// collision resistance is not needed, only speed and spread).
#[derive(Default)]
pub(crate) struct FastHasher(u64);

const K: u64 = 0x9E37_79B9_7F4A_7C15;

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        // Final avalanche (splitmix64).
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.write_u64(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut b = [0; 8];
            b[..rest.len()].copy_from_slice(rest);
            self.write_u64(u64::from_le_bytes(b) ^ (rest.len() as u64) << 59);
        }
    }

    fn write_u8(&mut self, i: u8) {
        self.write_u64(u64::from(i));
    }

    fn write_u16(&mut self, i: u16) {
        self.write_u64(u64::from(i));
    }

    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(K);
    }

    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::{Config, Size, Terminal};

    fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
        let mut t = Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        });
        t.advance(bytes);
        t
    }

    fn cap(t: &Terminal, row: u16, sel: &[Span], cursor: Option<u16>) -> RowContent {
        let mut r = RowContent::default();
        r.capture(
            t.grid().active_row(row).unwrap(),
            &Colors::from_terminal(t),
            &RenderOptions::default(),
            sel,
            &[],
            &HighlightColors::default(),
            cursor,
            false,
            &mut ContrastMemo::default(),
        );
        r
    }

    #[test]
    fn clusters_widths_and_text() {
        let t = term(10, 2, "a中e\u{301}\x1b[1;3mb".as_bytes());
        let r = cap(&t, 0, &[], None);
        assert_eq!(r.paints.len(), 10);
        let got: Vec<_> = r
            .clusters
            .iter()
            .map(|c| (c.col, c.width, r.cluster_text(c), c.style, c.squeezed))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, 1, "a", FaceStyle::Regular, false),
                (1, 2, "中", FaceStyle::Regular, false),
                (3, 1, "e\u{301}", FaceStyle::Regular, false),
                (4, 1, "b", FaceStyle::BoldItalic, false),
            ]
        );
        assert!(r.is_blank(5) && !r.is_blank(2) && !r.is_blank(0));
    }

    /// Colours 17 and 16 of the 256-colour table on the black default
    /// background, with line-drawing, block and powerline characters
    /// between the letters.
    const DARK: &str = "\x1b[38;5;17ma\u{2502}b\u{2588}\x1b[38;5;16mc\u{1FB00}d\u{E0B0}";

    fn cap_at(t: &Terminal, minimum: f32, sel: &[Span], marks: &[Highlight]) -> RowContent {
        let mut r = RowContent::default();
        r.capture(
            t.grid().active_row(0).unwrap(),
            &Colors::from_terminal(t),
            &RenderOptions {
                minimum_contrast: minimum,
                ..RenderOptions::default()
            },
            sel,
            marks,
            &HighlightColors::default(),
            None,
            false,
            &mut ContrastMemo::default(),
        );
        r
    }

    #[test]
    fn shapes_keep_their_colour_in_a_run_of_corrected_text() {
        use crabitty_vt_core::grid::Rgb;
        let t = term(12, 1, DARK.as_bytes());
        let asked = cap_at(&t, 1.0, &[], &[]);
        let drawn = cap_at(&t, 3.0, &[], &[]);
        let blue = Rgb::new(0, 0, 0x5f);
        let black = Rgb::new(0, 0, 0);
        let col_of = |ch: &str| {
            let c = drawn
                .clusters
                .iter()
                .find(|c| drawn.cluster_text(c) == ch)
                .unwrap_or_else(|| panic!("{ch}"));
            usize::from(c.col)
        };
        // Off: every cell as the program asked.
        for ch in ["a", "\u{2502}", "b", "\u{2588}"] {
            assert_eq!(asked.paints[col_of(ch)].fg, blue, "{ch}");
        }
        // On: the letters are lightened, the shapes between them are not.
        for (ch, was) in [("a", blue), ("b", blue), ("c", black), ("d", black)] {
            let p = drawn.paints[col_of(ch)];
            assert_ne!(p.fg, was, "{ch}");
            assert!(crate::contrast_ratio(p.fg, p.bg) >= 3.0, "{ch}");
            assert_eq!(p.deco, p.fg, "{ch}");
        }
        for (ch, was) in [
            ("\u{2502}", blue),
            ("\u{2588}", blue),
            ("\u{1FB00}", black),
            ("\u{E0B0}", black),
        ] {
            let p = drawn.paints[col_of(ch)];
            assert_eq!((p.fg, p.deco), (was, was), "{ch}");
            assert_eq!(p, asked.paints[col_of(ch)], "{ch}");
        }
        // Blank cells after the text are untouched.
        assert_eq!(drawn.paints[11], asked.paints[11]);
        assert_ne!(drawn, asked);
        assert_ne!(drawn.hash64(), asked.hash64());
    }

    #[test]
    fn marked_text_is_corrected_against_the_mark() {
        let t = term(12, 1, DARK.as_bytes());
        let all = Span {
            row: 0,
            start: 0,
            end: 12,
        };
        let hl = HighlightColors::default();
        let opts = RenderOptions::default();
        // Selected: the selection's background, the text kept or
        // corrected against it; a shape keeps the colour asked.
        let sel = cap_at(&t, 3.0, &[all], &[]);
        let off = cap_at(&t, 1.0, &[all], &[]);
        assert_eq!(sel.paints[0].bg, opts.selection_bg);
        assert_ne!(sel.paints[0].fg, off.paints[0].fg);
        assert!(crate::contrast_ratio(sel.paints[0].fg, sel.paints[0].bg) >= 3.0);
        assert_eq!(sel.paints[1], off.paints[1]);
        // A search match brings its own text colour, which reads on its
        // background: nothing changes. A hovered link adds its underline
        // to corrected text and to a shape alike.
        let mark = |kind| Highlight { span: all, kind };
        let found = cap_at(&t, 3.0, &[], &[mark(HighlightKind::SearchMatch)]);
        assert_eq!(found.paints[0].bg, hl.search_match_bg);
        assert_eq!(Some(found.paints[0].fg), hl.search_match_fg);
        let link = cap_at(&t, 3.0, &[], &[mark(HighlightKind::LinkHover)]);
        let plain = cap_at(&t, 3.0, &[], &[]);
        for col in [0, 1] {
            assert_eq!(link.paints[col].underline, Underline::Single);
            assert_eq!(link.paints[col].fg, plain.paints[col].fg);
        }
    }

    #[test]
    fn wide_char_in_one_column_is_squeezed() {
        let t = term(1, 2, "中".as_bytes());
        let r = cap(&t, 0, &[], None);
        assert_eq!(r.clusters.len(), 1);
        assert!(r.clusters[0].squeezed && r.clusters[0].width == 1);
    }

    #[test]
    fn hash_and_equality_cover_content_selection_and_cursor() {
        let t = term(10, 2, b"hello");
        let a = cap(&t, 0, &[], None);
        let b = cap(&t, 0, &[], None);
        assert_eq!(a, b);
        assert_eq!(a.hash64(), b.hash64());
        let sel = cap(
            &t,
            0,
            &[Span {
                row: 0,
                start: 1,
                end: 3,
            }],
            None,
        );
        assert_ne!(a, sel);
        assert_ne!(a.hash64(), sel.hash64());
        let cur = cap(&t, 0, &[], Some(2));
        assert_ne!(a.hash64(), cur.hash64());
        let t2 = term(10, 2, b"hellp");
        assert_ne!(a.hash64(), cap(&t2, 0, &[], None).hash64());
        let t3 = term(10, 2, b"\x1b#6hello");
        let d = cap(&t3, 0, &[], None);
        assert_eq!(d.line_attr, LineAttr::DoubleWidth);
        assert_ne!(a.hash64(), d.hash64());
    }
}
