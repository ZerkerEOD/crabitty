//! Where the settings window's controls go, in points with the origin at
//! the top left (the window's views are flipped). Pure code; `mac::settings`
//! makes the controls. The rows, their controls and the parsing of typed
//! text are the core's (`crabitty_core::settings::view`, shared with the
//! Windows shell); the shape follows the Windows shell's window: a search
//! field on top, the pages in a column on the left, the rows of the page
//! on the right (title and where the value comes from on the left of a
//! row, the control and "Reset" on its right, the help text below), and a
//! line at the bottom with what the last change did and "Open Config
//! File".

/// A rectangle `x, y, width, height` in points.
pub(crate) type Rect = [f64; 4];

/// Fixed sizes (our choice; Apple's layout guidance uses 20 points
/// between a window's edge and its content, and 22 to 28 point controls).
pub(crate) mod metrics {
    /// Outer margin.
    pub(crate) const MARGIN: f64 = 16.0;
    /// Space between rows.
    pub(crate) const ROW_GAP: f64 = 18.0;
    /// Height of a control.
    pub(crate) const CONTROL_HEIGHT: f64 = 26.0;
    /// Height of a line of text.
    pub(crate) const LINE: f64 = 18.0;
    /// Width of the column of pages.
    pub(crate) const PAGES_WIDTH: f64 = 190.0;
    /// Height of a page's button.
    pub(crate) const PAGE_HEIGHT: f64 = 26.0;
    /// Height of the search field.
    pub(crate) const SEARCH_HEIGHT: f64 = 24.0;
    /// Width of "Reset" (and of "Choose…").
    pub(crate) const RESET_WIDTH: f64 = 90.0;
    /// Height of the line at the bottom.
    pub(crate) const FOOTER_HEIGHT: f64 = 48.0;
    /// Width of "Open Config File".
    pub(crate) const OPEN_WIDTH: f64 = 150.0;
    /// The window's first size.
    pub(crate) const WINDOW: (f64, f64) = (900.0, 640.0);
}

/// The window's fixed parts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frame {
    /// The search field.
    pub search: Rect,
    /// The column of pages.
    pub pages: Rect,
    /// The scrolling panel with the rows.
    pub panel: Rect,
    /// "Open Config File".
    pub open_file: Rect,
    /// What the last change did.
    pub status: Rect,
}

/// The fixed parts for a content area of `w` by `h` points.
pub(crate) fn frame(w: f64, h: f64) -> Frame {
    use metrics::*;
    let body_top = MARGIN + SEARCH_HEIGHT + MARGIN;
    let body_h = (h - body_top - FOOTER_HEIGHT).max(0.0);
    let footer_y = h - FOOTER_HEIGHT + (FOOTER_HEIGHT - CONTROL_HEIGHT) / 2.0;
    Frame {
        search: [MARGIN, MARGIN, (w - 2.0 * MARGIN).max(0.0), SEARCH_HEIGHT],
        pages: [MARGIN, body_top, PAGES_WIDTH, body_h],
        panel: [
            MARGIN + PAGES_WIDTH + MARGIN,
            body_top,
            (w - PAGES_WIDTH - 3.0 * MARGIN).max(0.0),
            body_h,
        ],
        open_file: [
            (w - MARGIN - OPEN_WIDTH).max(0.0),
            footer_y,
            OPEN_WIDTH,
            CONTROL_HEIGHT,
        ],
        status: [
            MARGIN,
            footer_y + (CONTROL_HEIGHT - LINE) / 2.0,
            (w - 3.0 * MARGIN - OPEN_WIDTH).max(0.0),
            LINE,
        ],
    }
}

/// The button of page `i` in a column `width` wide.
pub(crate) fn page_button(i: usize, width: f64) -> Rect {
    use metrics::*;
    [0.0, i as f64 * (PAGE_HEIGHT + 2.0), width, PAGE_HEIGHT]
}

/// The height of a column of `n` page buttons.
pub(crate) fn pages_height(n: usize) -> f64 {
    use metrics::*;
    n as f64 * (PAGE_HEIGHT + 2.0)
}

/// Where one row's controls go.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RowRects {
    /// Title.
    pub title: Rect,
    /// Where the value comes from (below the title).
    pub hint: Rect,
    /// The control.
    pub control: Rect,
    /// "Reset" (or "Choose…").
    pub reset: Rect,
    /// The help text, below.
    pub help: Rect,
}

/// The width of a row's help text in a panel `width` wide.
pub(crate) fn help_width(width: f64) -> f64 {
    (width - 2.0 * metrics::MARGIN).max(40.0)
}

/// Lays out rows in a panel `width` wide; `help[i]` is the height row
/// `i`'s help text needs at [`help_width`]. Returns each row's rectangles
/// and the height of them all.
pub(crate) fn rows(width: f64, help: &[f64]) -> (Vec<RowRects>, f64) {
    use metrics::*;
    let inner = (width - 2.0 * MARGIN).max(0.0);
    let left_w = (inner * 0.45).floor();
    let right_x = MARGIN + left_w + MARGIN;
    let control_w = (inner - left_w - MARGIN - RESET_WIDTH - MARGIN).max(60.0);
    let mut y = MARGIN;
    let mut out = Vec::with_capacity(help.len());
    for &h in help {
        let head = (2.0 * LINE).max(CONTROL_HEIGHT);
        let help_h = h.max(0.0);
        out.push(RowRects {
            title: [MARGIN, y, left_w, LINE],
            hint: [MARGIN, y + LINE, left_w, LINE],
            control: [right_x, y, control_w, CONTROL_HEIGHT],
            reset: [right_x + control_w + MARGIN, y, RESET_WIDTH, CONTROL_HEIGHT],
            help: [MARGIN, y + head + 4.0, inner, help_h],
        });
        y += head + 4.0 + help_h + ROW_GAP;
    }
    (out, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_do_not_overlap() {
        let f = frame(900.0, 640.0);
        assert!(f.pages[0] + f.pages[2] < f.panel[0]);
        assert!(f.search[1] + f.search[3] <= f.pages[1]);
        assert!(f.panel[1] + f.panel[3] <= f.open_file[1]);
        assert!(f.status[0] + f.status[2] <= f.open_file[0]);
        assert!(f.open_file[0] + f.open_file[2] <= 900.0);
        // A tiny window gives no negative sizes.
        let f = frame(10.0, 10.0);
        for r in [f.search, f.pages, f.panel, f.open_file, f.status] {
            assert!(r[2] >= 0.0 && r[3] >= 0.0, "{r:?}");
        }
    }

    #[test]
    fn rows_stack_with_their_help_below() {
        let (r, total) = rows(600.0, &[0.0, 36.0, 18.0]);
        assert_eq!(r.len(), 3);
        assert!(r[1].title[1] > r[0].title[1]);
        assert!(r[2].title[1] >= r[1].help[1] + r[1].help[3]);
        assert!(total >= r[2].help[1] + r[2].help[3]);
        for x in &r {
            assert!(x.reset[0] + x.reset[2] <= 600.0, "{x:?}");
            assert!(x.control[0] >= x.title[0] + x.title[2]);
            assert!(x.help[1] >= x.control[1] + x.control[3]);
        }
        assert_eq!(help_width(600.0), 600.0 - 2.0 * metrics::MARGIN);
    }

    #[test]
    fn page_buttons_follow_each_other() {
        let a = page_button(0, 190.0);
        let b = page_button(1, 190.0);
        assert!(b[1] >= a[1] + a[3]);
        assert_eq!(pages_height(2), b[1] + b[3] + 2.0);
    }
}
