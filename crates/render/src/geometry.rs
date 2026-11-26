//! Surface, grid and cell geometry: physical pixels in, columns and rows
//! out, and the reverse for hit testing and IME placement.

use crabitty_text::{CellMetrics, Scale};
use crabitty_vt_core::Size;
use crabitty_vt_core::config::{MAX_COLS, MAX_ROWS};

/// The drawable surface as the shell reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceSize {
    /// Width in physical pixels (GtkGLArea framebuffer width, swapchain
    /// width).
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Physical pixels per logical pixel; may be fractional.
    pub scale: Scale,
}

/// Where the grid sits on the surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridGeometry {
    /// Columns and rows that fit (at least 1 by 1). Of a pane shown in
    /// part, the columns and rows shown.
    pub grid: Size,
    /// Cell width in physical pixels.
    pub cell_width: u16,
    /// Cell height in physical pixels.
    pub cell_height: u16,
    /// Top-left of the first cell shown in physical pixels (the padding).
    pub origin: (u32, u32),
    /// The cell at `origin`, column and row: `(0, 0)` unless the pane is
    /// shown in part from a later cell (a window smaller than the session
    /// it shows). [`cell_at`](Self::cell_at) adds it and
    /// [`cell_rect`](Self::cell_rect) subtracts it, so both speak in the
    /// pane's own cells.
    pub first: (u16, u16),
    /// The surface.
    pub surface: SurfaceSize,
}

/// Result of mapping a surface point to the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellHit {
    /// Column, clamped to the cells shown.
    pub col: u16,
    /// Viewport row, clamped to the cells shown.
    pub row: u16,
    /// Whether the point is in the right half of the cell (selection
    /// boundary rule).
    pub right_half: bool,
    /// Pixel position relative to the top-left of the pane's cell (0, 0),
    /// for mode 1016.
    pub pixel: (u32, u32),
}

impl GridGeometry {
    /// Lays out a grid of `metrics` cells on `surface` with `padding`
    /// logical pixels on every side. Always at least 1 column and 1 row.
    pub fn compute(surface: SurfaceSize, metrics: &CellMetrics, padding: u16) -> Self {
        let scale = surface.scale.sanitized().0;
        let pad = (f32::from(padding) * scale).round() as u32;
        let cw = metrics.cell_width.max(1);
        let ch = metrics.cell_height.max(1);
        let usable_w = surface.width.saturating_sub(2 * pad);
        let usable_h = surface.height.saturating_sub(2 * pad);
        let cols = (usable_w / u32::from(cw)).clamp(1, u32::from(MAX_COLS));
        let rows = (usable_h / u32::from(ch)).clamp(1, u32::from(MAX_ROWS));
        Self {
            grid: Size::new(cols as u16, rows as u16),
            cell_width: cw,
            cell_height: ch,
            origin: (pad, pad),
            first: (0, 0),
            surface,
        }
    }

    /// The surface size, in physical pixels, that holds exactly `grid`
    /// (initial window size from `window.columns` and `window.rows`).
    pub fn surface_for(
        grid: Size,
        metrics: &CellMetrics,
        padding: u16,
        scale: Scale,
    ) -> (u32, u32) {
        let pad = (f32::from(padding) * scale.sanitized().0).round() as u32;
        (
            u32::from(grid.cols) * u32::from(metrics.cell_width.max(1)) + 2 * pad,
            u32::from(grid.rows) * u32::from(metrics.cell_height.max(1)) + 2 * pad,
        )
    }

    /// Maps a point in physical pixels to a cell: the cell shown under the
    /// point, or the nearest cell shown when the point is outside them.
    pub fn cell_at(&self, x: f64, y: f64) -> CellHit {
        let gx = (x - f64::from(self.origin.0)).max(0.0);
        let gy = (y - f64::from(self.origin.1)).max(0.0);
        let cw = f64::from(self.cell_width);
        let ch = f64::from(self.cell_height);
        let col = ((gx / cw) as u32).min(u32::from(self.grid.cols) - 1) as u16;
        let row = ((gy / ch) as u32).min(u32::from(self.grid.rows) - 1) as u16;
        let within = gx - f64::from(col) * cw;
        let (fc, fr) = self.first;
        CellHit {
            col: fc.saturating_add(col),
            row: fr.saturating_add(row),
            right_half: within >= cw / 2.0,
            pixel: (
                (gx as u32).saturating_add(u32::from(fc) * u32::from(self.cell_width)),
                (gy as u32).saturating_add(u32::from(fr) * u32::from(self.cell_height)),
            ),
        }
    }

    /// The rectangle of a cell, `x, y, width, height` in physical pixels
    /// (IME candidate window placement). A cell before the first one shown
    /// gives that one's rectangle.
    pub fn cell_rect(&self, col: u16, row: u16) -> [u32; 4] {
        let col = col.saturating_sub(self.first.0);
        let row = row.saturating_sub(self.first.1);
        [
            self.origin.0 + u32::from(col) * u32::from(self.cell_width),
            self.origin.1 + u32::from(row) * u32::from(self.cell_height),
            u32::from(self.cell_width),
            u32::from(self.cell_height),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> CellMetrics {
        CellMetrics {
            cell_width: 10,
            cell_height: 20,
            ..CellMetrics::default()
        }
    }

    #[test]
    fn layout_round_trip() {
        let m = metrics();
        let (w, h) = GridGeometry::surface_for(Size::new(80, 24), &m, 2, Scale(1.25));
        let g = GridGeometry::compute(
            SurfaceSize {
                width: w,
                height: h,
                scale: Scale(1.25),
            },
            &m,
            2,
        );
        assert_eq!(g.grid, Size::new(80, 24));
        let hit = g.cell_at(f64::from(g.origin.0) + 15.0, f64::from(g.origin.1) + 45.0);
        assert_eq!((hit.col, hit.row, hit.right_half), (1, 2, true));
    }

    /// A pane shown from its cell (5, 3): points map to the pane's own
    /// cells and back, pixels are measured from the pane's first cell, and
    /// a point outside the cells shown clamps to the nearest one shown.
    #[test]
    fn a_later_first_cell_shifts_cells_and_pixels() {
        let m = metrics();
        let g = GridGeometry {
            grid: Size::new(4, 2),
            origin: (30, 40),
            first: (5, 3),
            ..GridGeometry::compute(
                SurfaceSize {
                    width: 200,
                    height: 200,
                    scale: Scale(1.0),
                },
                &m,
                0,
            )
        };
        for (col, row) in [(5, 3), (6, 4), (8, 4)] {
            let [x, y, w, h] = g.cell_rect(col, row);
            assert_eq!((w, h), (10, 20));
            for (dx, dy, right) in [(0, 0, false), (4, 19, false), (5, 0, true), (9, 19, true)] {
                let hit = g.cell_at(f64::from(x + dx), f64::from(y + dy));
                assert_eq!((hit.col, hit.row, hit.right_half), (col, row, right));
                assert_eq!(
                    hit.pixel,
                    (u32::from(col) * 10 + dx, u32::from(row) * 20 + dy)
                );
            }
        }
        assert_eq!(g.cell_rect(5, 3), [30, 40, 10, 20]);
        // Outside the cells shown: the nearest one shown, never a cell
        // before the first or after the last.
        let hit = g.cell_at(0.0, 0.0);
        assert_eq!((hit.col, hit.row, hit.pixel), (5, 3, (50, 60)));
        let hit = g.cell_at(199.0, 199.0);
        assert_eq!((hit.col, hit.row), (8, 4));
        assert_eq!(g.cell_rect(0, 0), [30, 40, 10, 20]);
    }

    #[test]
    fn tiny_surface_is_one_cell() {
        let g = GridGeometry::compute(
            SurfaceSize {
                width: 0,
                height: 0,
                scale: Scale(f32::NAN),
            },
            &metrics(),
            2,
        );
        assert_eq!(g.grid, Size::new(1, 1));
    }
}
