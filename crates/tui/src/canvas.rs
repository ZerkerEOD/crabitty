//! A frame that another full-screen program fills with its own cells and
//! flushes to the terminal through this crate's minimal-update writer.
//!
//! The in-terminal client draws session mirrors through the compositor;
//! this module is the same writer for a program that has no mirrors (the
//! Repositories screen). The rules of [`crate::encode`] hold here too: no
//! text reaches the terminal but through sanitised cells, so nothing a
//! caller draws can become a control function.

use crate::compose::{draw_text, fill};
use crate::encode::{Frame, OuterCell, OuterStyle, sanitize_char, write_frame};
use crate::{CellRect, CursorSpot, OuterCaps};

/// The next frame, the frame the terminal shows, and the cursor.
#[derive(Debug)]
pub struct Canvas {
    next: Frame,
    /// What the terminal shows; `None`: not known, the next flush clears
    /// and draws everything.
    shown: Option<Frame>,
    cursor: Option<CursorSpot>,
    shown_cursor: Option<CursorSpot>,
}

impl Canvas {
    /// A blank canvas; its first flush clears the terminal.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            next: Frame::new(cols, rows),
            shown: None,
            cursor: None,
            shown_cursor: None,
        }
    }

    /// Size (columns, rows).
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.next.size()
    }

    /// Takes a new size: the next frame starts blank and the next flush
    /// clears the terminal. Nothing when the size is the same.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        if self.size() != (cols, rows) {
            self.next = Frame::new(cols, rows);
            self.shown = None;
            self.cursor = None;
        }
    }

    /// Blanks the next frame and hides its cursor.
    pub fn clear(&mut self) {
        let (cols, rows) = self.size();
        self.next = Frame::new(cols, rows);
        self.cursor = None;
    }

    /// Fills a rectangle with blanks in `style` (the part inside the
    /// frame).
    pub fn fill(&mut self, rect: CellRect, style: OuterStyle) {
        let (cols, rows) = self.size();
        let x = rect.x.min(cols);
        let y = rect.y.min(rows);
        let inside = CellRect {
            x,
            y,
            cols: rect.cols.min(cols - x),
            rows: rect.rows.min(rows - y),
        };
        fill(&mut self.next, inside, ' ', style);
    }

    /// Draws `text` from `col` up to (not including) `max_col`; returns the
    /// column after the last cell drawn. A character that does not fit
    /// whole is not drawn, and neither is anything after it.
    pub fn text(&mut self, col: u16, row: u16, max_col: u16, text: &str, style: OuterStyle) -> u16 {
        let (cols, rows) = self.size();
        if row >= rows {
            return col;
        }
        draw_text(&mut self.next, row, col, max_col.min(cols), text, style)
    }

    /// Sets one cell, its text cleaned of control characters. A cell
    /// outside the frame is ignored; half a wide character is drawn as a
    /// blank.
    pub fn set(&mut self, col: u16, row: u16, cell: OuterCell) {
        if let Some(c) = self.next.cell_mut(col, row) {
            *c = OuterCell {
                ch: sanitize_char(cell.ch),
                tail: cell.tail.and_then(|t| {
                    let kept: String = t.chars().filter(|c| !c.is_control()).collect();
                    (!kept.is_empty()).then(|| kept.into_boxed_str())
                }),
                // Links belong to a frame's own list; a cell from elsewhere
                // has none here.
                link: 0,
                ..cell
            };
        }
    }

    /// A cell of the next frame.
    #[must_use]
    pub fn cell(&self, col: u16, row: u16) -> Option<&OuterCell> {
        self.next.cell(col, row)
    }

    /// Changes the rendition of the cells of a rectangle and keeps their
    /// text (a selected row).
    pub fn restyle(&mut self, rect: CellRect, change: impl Fn(OuterStyle) -> OuterStyle) {
        for y in rect.y..rect.y.saturating_add(rect.rows) {
            for x in rect.x..rect.x.saturating_add(rect.cols) {
                let Some(c) = self.next.cell_mut(x, y) else {
                    break;
                };
                c.style = change(c.style);
            }
        }
    }

    /// Where the next frame's cursor is; `None` hides it.
    pub fn set_cursor(&mut self, at: Option<(u16, u16)>) {
        self.cursor = at.map(|(col, row)| CursorSpot {
            col,
            row,
            visible: true,
        });
    }

    /// What the terminal shows is no longer known (another program drew on
    /// it): the next flush clears it and draws everything.
    pub fn invalidate(&mut self) {
        self.shown = None;
    }

    /// Appends the bytes that take the terminal from the frame shown to the
    /// next one; nothing when they are the same. The next frame keeps its
    /// content.
    pub fn flush(&mut self, caps: &OuterCaps, out: &mut Vec<u8>) {
        self.next.fix_wide();
        write_frame(
            self.shown.as_ref(),
            self.shown_cursor,
            &self.next,
            self.cursor,
            caps,
            &[],
            out,
        );
        self.shown = Some(self.next.clone());
        self.shown_cursor = self.cursor;
    }

    /// The frame the last flush drew.
    #[must_use]
    pub fn shown(&self) -> Option<&Frame> {
        self.shown.as_ref()
    }
}
