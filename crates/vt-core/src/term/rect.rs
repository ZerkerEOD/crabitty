//! VT400 rectangular area operations. Owned by WP-term-b.
//!
//! Sources: VT510 programmer reference (DECCARA, DECRARA, DECCRA, DECFRA,
//! DECERA, DECSERA, DECSACE, DECIC, DECDC) and xterm ctlseqs for the
//! parameter forms.
//!
//! Coordinates are 1-based and inclusive. Empty or 0 parameters take the
//! defaults (top-left of the page, bottom-right of the page). Under DECOM
//! they are relative to the top-left margin and confined to the margins
//! (VT510: "the coordinates ... are affected by the setting of origin
//! mode"). A coordinate beyond the page is treated as the page's last line
//! or column (VT510 DECCRA/DECFRA: "If the value of Pt, Pl, Pb, or Pr
//! exceeds the width or height of the active page, the value is treated as
//! the width or height of that page"). A rectangle with Pt > Pb or Pl > Pr
//! is ignored. Only one page exists, so page parameters are ignored.

use super::TermState;
use crate::grid::{CellFlags, Style, StyleId, Underline};
use crate::parser::{Csi, Params};

/// A rectangle in screen coordinates, 0-based inclusive, `top <= bottom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    top: u16,
    left: u16,
    bottom: u16,
    right: u16,
}

/// The attribute changes DECCARA and DECRARA can make (VT510: SGR 0, 1, 4,
/// 5, 7 and, for DECCARA, the resets 22, 24, 25, 27).
fn change_attrs(style: &mut Style, ps: &[u16]) {
    for &p in ps {
        let a = &mut style.attributes;
        match p {
            0 => {
                a.bold = false;
                a.blink = false;
                a.inverse = false;
                style.underline = Underline::None;
            }
            1 => a.bold = true,
            4 => style.underline = Underline::Single,
            5 => a.blink = true,
            7 => a.inverse = true,
            22 => a.bold = false,
            24 => style.underline = Underline::None,
            25 => a.blink = false,
            27 => a.inverse = false,
            _ => {}
        }
    }
}

/// DECRARA: each of 1, 4, 5, 7 toggles; 0 toggles all four.
fn reverse_attrs(style: &mut Style, ps: &[u16]) {
    for &p in ps {
        let a = &mut style.attributes;
        let (bold, under, blink, inverse) = match p {
            0 => (true, true, true, true),
            1 => (true, false, false, false),
            4 => (false, true, false, false),
            5 => (false, false, true, false),
            7 => (false, false, false, true),
            _ => continue,
        };
        a.bold ^= bold;
        a.blink ^= blink;
        a.inverse ^= inverse;
        if under {
            style.underline = if style.underline == Underline::None {
                Underline::Single
            } else {
                Underline::None
            };
        }
    }
}

/// The top-level parameter values from index `from` on (an empty value
/// reads as 0); `[0]` when there are none.
fn tail_values(p: &Params, from: usize) -> Vec<u16> {
    let v: Vec<u16> = p
        .groups()
        .filter(|(i, _)| *i >= from)
        .map(|(i, _)| p.get(i).unwrap_or(0))
        .collect();
    if v.is_empty() { vec![0] } else { v }
}

impl TermState {
    /// The addressable area for rectangle coordinates: the margins under
    /// DECOM, the page otherwise (top, left, bottom, right).
    fn rect_bounds(&self) -> (u16, u16, u16, u16) {
        if self.origin() {
            let r = self.region();
            (r.top, r.left, r.bottom, r.right)
        } else {
            (0, 0, self.rows() - 1, self.cols() - 1)
        }
    }

    /// Converts a 1-based line and column to screen coordinates (DECOM
    /// relative and confined; clamped to the page).
    fn rect_point(&self, line: u16, col: u16) -> (u16, u16) {
        let (oy, ox, maxy, maxx) = self.rect_bounds();
        (
            oy.saturating_add(line.max(1) - 1).min(maxy),
            ox.saturating_add(col.max(1) - 1).min(maxx),
        )
    }

    /// Reads `Pt ; Pl ; Pb ; Pr` starting at parameter `at`.
    fn rect_params(&self, p: &Params, at: usize) -> Option<Rect> {
        let (oy, ox, maxy, maxx) = self.rect_bounds();
        let (top, left) = self.rect_point(p.nonzero_or(at, 1), p.nonzero_or(at + 1, 1));
        let (bottom, right) = self.rect_point(
            p.nonzero_or(at + 2, maxy - oy + 1),
            p.nonzero_or(at + 3, maxx - ox + 1),
        );
        (top <= bottom && left <= right).then_some(Rect {
            top,
            left,
            bottom,
            right,
        })
    }

    /// Erases a rectangle (DECERA and DECSERA bodies).
    fn erase_rect(&mut self, r: Rect, selective: bool) {
        let st = self.erase_style_id();
        let g = self.grid_mut();
        for row in r.top..=r.bottom {
            g.erase(row, r.left..r.right.saturating_add(1), st, selective);
        }
        self.last_print = None;
    }

    /// DECERA (`CSI Pt ; Pl ; Pb ; Pr $ z`): erases the rectangle to blanks
    /// with the current background (as ED). Guarded cells survive under
    /// ISO protection, as they do for ED; DECSCA protection does not stop
    /// DECERA (VT510: only DECSERA honours it).
    pub(super) fn decera(&mut self, csi: &Csi<'_>) {
        if let Some(r) = self.rect_params(csi.params, 0) {
            let sel = self.iso_protected();
            self.erase_rect(r, sel);
        }
    }

    /// DECSERA (`CSI Pt ; Pl ; Pb ; Pr $ {`): as DECERA, keeping cells
    /// protected by DECSCA. Under the ISO model guarded cells are erased:
    /// only DEC protection binds the selective functions.
    pub(super) fn decsera(&mut self, csi: &Csi<'_>) {
        if let Some(r) = self.rect_params(csi.params, 0) {
            let sel = !self.iso_protected();
            self.erase_rect(r, sel);
        }
    }

    /// DECFRA (`CSI Pch ; Pt ; Pl ; Pb ; Pr $ x`): fills the rectangle with
    /// the character whose code is Pch (32..=126 or 160..=255; anything
    /// else is ignored) in the current rendition.
    pub(super) fn decfra(&mut self, csi: &Csi<'_>) {
        let code = csi.params.get(0).unwrap_or(0);
        if !matches!(code, 32..=126 | 160..=255) {
            return;
        }
        let Some(r) = self.rect_params(csi.params, 1) else {
            return;
        };
        let Some(ch) = char::from_u32(u32::from(code)) else {
            return;
        };
        let width = usize::from(r.right - r.left) + 1;
        if ch.is_ascii() {
            let line = vec![code as u8; width];
            for row in r.top..=r.bottom {
                let st = self.pen_style_id();
                let _ = self.grid_mut().write_ascii(row, r.left, r.right, &line, st);
            }
        } else {
            for row in r.top..=r.bottom {
                for col in r.left..=r.right {
                    let st = self.pen_style_id();
                    self.grid_mut()
                        .write_char(row, col, ch, 1, st, CellFlags::NONE);
                }
            }
        }
        self.last_print = None;
    }

    /// DECCRA (`CSI Pts;Pls;Pbs;Prs;Pps;Ptd;Pld;Ppd $ v`): copies the source
    /// rectangle so that its top-left lands at (Ptd, Pld), with rendition,
    /// flags, grapheme tails and links. The copy is clipped at the page (or
    /// margins under DECOM) and behaves as if made through a buffer, so
    /// overlapping rectangles copy correctly. Wide characters cut by the
    /// source or destination edges are blanked (spec 5, grid invariant).
    pub(super) fn deccra(&mut self, csi: &Csi<'_>) {
        let p = csi.params;
        let Some(src) = self.rect_params(p, 0) else {
            return;
        };
        let (_, _, maxy, maxx) = self.rect_bounds();
        let (dt, dl) = self.rect_point(p.nonzero_or(5, 1), p.nonzero_or(6, 1));
        let h = (src.bottom - src.top).min(maxy - dt) + 1;
        let w = (src.right - src.left).min(maxx - dl) + 1;
        let (s0, s1) = (usize::from(src.left), usize::from(src.left + w));
        let g = self.grid_mut();
        let buf: Vec<_> = (0..h)
            .map(|k| {
                g.arow(src.top + k)
                    .map(|row| row.extract(s0, s1))
                    .unwrap_or_default()
            })
            .collect();
        let (d0, d1) = (usize::from(dl), usize::from(dl + w));
        for (k, cells) in (0..h).zip(buf) {
            let row = dt + k;
            if let Some(r) = g.row_mut(row) {
                r.prepare_overwrite(d0, d1);
                r.put(d0, &cells);
                r.fix_pairs(d0, d1);
            }
            g.mark_damaged(row);
        }
        self.last_print = None;
    }

    /// The cells DECCARA and DECRARA act on: the rectangle under DECSACE 2,
    /// otherwise the character stream from (Pt, Pl) to (Pb, Pr) (VT510
    /// DECSACE). Yields (row, first column, last column).
    fn attr_area(&self, p: &Params) -> Vec<(u16, u16, u16)> {
        let (oy, ox, maxy, maxx) = self.rect_bounds();
        let (top, left) = self.rect_point(p.nonzero_or(0, 1), p.nonzero_or(1, 1));
        let (bottom, right) = self.rect_point(
            p.nonzero_or(2, maxy - oy + 1),
            p.nonzero_or(3, maxx - ox + 1),
        );
        if top > bottom {
            return Vec::new();
        }
        if self.attr_change_rect || top == bottom {
            if left > right {
                return Vec::new();
            }
            return (top..=bottom).map(|row| (row, left, right)).collect();
        }
        (top..=bottom)
            .map(|row| {
                let a = if row == top { left } else { ox };
                let b = if row == bottom { right } else { maxx };
                (row, a, b)
            })
            .collect()
    }

    /// Rewrites the style of every cell in `area` through `f`.
    fn restyle(&mut self, area: &[(u16, u16, u16)], f: &dyn Fn(&mut Style)) {
        // Old id to new id. Safe across style collection: an old id stays
        // live while an unvisited cell still uses it, and every cell is
        // visited once; a new id is live once written.
        let mut cache: Vec<(StyleId, StyleId)> = Vec::new();
        for &(row, a, b) in area {
            for col in a..=b {
                let Some(cell) = self.grid().cell_at(row, col) else {
                    continue;
                };
                let old = cell.style_id();
                let new = if let Some(&(_, n)) = cache.iter().find(|(o, _)| *o == old) {
                    n
                } else {
                    let mut st = *self.grid().styles().get(old);
                    f(&mut st);
                    let n = if st == Style::DEFAULT {
                        StyleId::DEFAULT
                    } else {
                        self.grid_mut().intern_style(&st)
                    };
                    if cache.len() >= 16 {
                        cache.remove(0);
                    }
                    cache.push((old, n));
                    n
                };
                if new != old
                    && let Some(r) = self.grid_mut().row_mut(row)
                    && let Some(c) = r.cells_mut().get_mut(usize::from(col))
                {
                    *c = c.with_style(new);
                }
            }
            self.grid_mut().mark_damaged(row);
        }
    }

    /// DECCARA (`CSI Pt ; Pl ; Pb ; Pr ; Ps... $ r`): sets or clears bold,
    /// underline, blink and inverse in the area (colours are unchanged).
    pub(super) fn deccara(&mut self, csi: &Csi<'_>) {
        let ps = tail_values(csi.params, 4);
        let area = self.attr_area(csi.params);
        self.restyle(&area, &|s| change_attrs(s, &ps));
    }

    /// DECRARA (`CSI Pt ; Pl ; Pb ; Pr ; Ps... $ t`): toggles them.
    pub(super) fn decrara(&mut self, csi: &Csi<'_>) {
        let ps = tail_values(csi.params, 4);
        let area = self.attr_area(csi.params);
        self.restyle(&area, &|s| reverse_attrs(s, &ps));
    }

    /// DECSACE (`CSI Ps * x`): 0 or 1 stream, 2 rectangle; others ignored.
    pub(super) fn decsace(&mut self, csi: &Csi<'_>) {
        match csi.params.get(0).unwrap_or(0) {
            0 | 1 => self.attr_change_rect = false,
            2 => self.attr_change_rect = true,
            _ => {}
        }
    }

    /// DECIC (`CSI Pn ' }`): inserts Pn blank columns at the cursor column
    /// in every line of the scrolling region; columns pushed past the right
    /// margin are lost. No effect with the cursor outside the margins.
    pub(super) fn decic(&mut self, csi: &Csi<'_>) {
        self.columns(csi, true);
    }

    /// DECDC (`CSI Pn ' ~`): deletes Pn columns at the cursor column in
    /// every line of the scrolling region; blank columns enter at the right
    /// margin.
    pub(super) fn decdc(&mut self, csi: &Csi<'_>) {
        self.columns(csi, false);
    }

    fn columns(&mut self, csi: &Csi<'_>, insert: bool) {
        let r = self.region();
        if !(self.in_vmargins(&r) && self.in_hmargins(&r)) {
            return;
        }
        let n = csi.params.nonzero_or(0, 1);
        let col = self.cursor.col;
        let st = self.erase_style_id();
        let g = self.grid_mut();
        for row in r.top..=r.bottom {
            if insert {
                g.insert_blanks(row, col, r.right, n, st);
            } else {
                g.delete_cells(row, col, r.right, n, st);
            }
        }
        self.last_print = None;
    }
}
