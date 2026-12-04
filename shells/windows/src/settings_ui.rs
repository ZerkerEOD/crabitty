//! The settings window's layout (daily-driver spec 12): where every
//! control goes at a DPI. Which rows a page or a search shows, which
//! control each row gets and how typed text becomes a TOML value are the
//! core's (`crabitty_core::settings::view`, shared with the macOS shell).
//! Pure code; `win::settings` creates the common controls from it.
//!
//! Our choices (spec 23): two columns (title and hints left, control and
//! "Reset" right), help text wrapped below; string lists are typed as one
//! line with entries separated by commas; the key-binding and profile
//! editors and the environment map are shown read-only with "Open config
//! file" in this window (the palette and the file edit them; recorded as
//! open in the report); a `theme = { dark, light }` table is shown
//! read-only the same way.

// The rows, their controls, the parsing of typed text and the wrapping
// of help text are shared with the macOS shell (`crabitty_core::settings::view`).
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use crabitty_core::settings::view::{
    Control, parse_input, row_view, visible_rows, wrap,
};

/// A rectangle `x, y, width, height` in physical client pixels.
pub(crate) type Rect = [i32; 4];

/// Where one row's controls go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowRects {
    /// Title (one line).
    pub title: Rect,
    /// Hint (one line, below the title).
    pub hint: Rect,
    /// The control.
    pub control: Rect,
    /// The "Reset" button.
    pub reset: Rect,
    /// Help text (its lines), below.
    pub help: Rect,
}

/// Fixed metrics at 96 DPI (our choice; Microsoft's layout guidance uses
/// 23 px buttons and 7 px margins at 96 DPI).
pub(crate) mod metrics {
    /// Outer margin.
    pub(crate) const MARGIN: i32 = 12;
    /// Space between rows.
    pub(crate) const ROW_GAP: i32 = 14;
    /// Height of edits, drop-downs and buttons.
    pub(crate) const CONTROL_HEIGHT: i32 = 24;
    /// Width of the page list.
    pub(crate) const PAGES_WIDTH: i32 = 160;
    /// Height of the search field row.
    pub(crate) const SEARCH_HEIGHT: i32 = 26;
    /// "Reset" button width.
    pub(crate) const RESET_WIDTH: i32 = 64;
    /// Height of the button row at the bottom ("Open config file").
    pub(crate) const FOOTER_HEIGHT: i32 = 40;
}

fn s(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

/// The window's fixed parts: search field, page list, row panel, footer
/// button, for a client area of `w` × `h` at `scale`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// The search edit.
    pub search: Rect,
    /// The page list box.
    pub pages: Rect,
    /// The scrolling panel holding the rows.
    pub panel: Rect,
    /// "Open config file".
    pub open_file: Rect,
    /// The status line (errors of the last edit).
    pub status: Rect,
}

/// Lays out the window's fixed parts.
pub(crate) fn frame(w: i32, h: i32, scale: f32) -> Frame {
    use metrics::*;
    let m = s(MARGIN, scale);
    let pages_w = s(PAGES_WIDTH, scale);
    let search_h = s(SEARCH_HEIGHT, scale);
    let footer = s(FOOTER_HEIGHT, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let body_top = m + search_h + m;
    let body_h = (h - body_top - footer).max(0);
    let open_w = s(140, scale);
    Frame {
        search: [m, m, (w - 2 * m).max(0), search_h],
        pages: [m, body_top, pages_w, body_h],
        panel: [
            m + pages_w + m,
            body_top,
            (w - pages_w - 3 * m).max(0),
            body_h,
        ],
        open_file: [
            (w - m - open_w).max(0),
            h - footer + (footer - ctl) / 2,
            open_w,
            ctl,
        ],
        status: [
            m,
            h - footer + (footer - ctl) / 2,
            (w - 3 * m - open_w).max(0),
            ctl,
        ],
    }
}

/// Lays out rows in a panel `width` wide, from `y` (already scrolled),
/// with a text line `line` pixels high and `help_lines[i]` lines of help
/// for row `i`. Returns each row's rectangles and the total height.
pub(crate) fn rows(
    width: i32,
    line: i32,
    help_lines: &[usize],
    scale: f32,
) -> (Vec<RowRects>, i32) {
    use metrics::*;
    let m = s(MARGIN, scale);
    let gap = s(ROW_GAP, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let reset_w = s(RESET_WIDTH, scale);
    let inner = (width - 2 * m).max(0);
    let left_w = inner * 45 / 100;
    let right_x = m + left_w + m;
    let control_w = (inner - left_w - m - reset_w - m).max(0);
    let mut y = m;
    let mut out = Vec::with_capacity(help_lines.len());
    for &n in help_lines {
        let head = (2 * line).max(ctl);
        let help_h = line * n as i32;
        out.push(RowRects {
            title: [m, y, left_w, line],
            hint: [m, y + line, left_w, line],
            control: [right_x, y, control_w, ctl],
            reset: [right_x + control_w + m, y, reset_w, ctl],
            help: [m, y + head, inner, help_h],
        });
        y += head + help_h + gap;
    }
    (out, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_scales_and_stacks() {
        let f1 = frame(800, 600, 1.0);
        let f2 = frame(1600, 1200, 2.0);
        assert_eq!(f2.search.map(|v| v / 2), f1.search);
        assert!(f1.panel[0] > f1.pages[0] + f1.pages[2]);
        let (r, total) = rows(600, 16, &[0, 2, 1], 1.0);
        assert_eq!(r.len(), 3);
        assert!(r[1].title[1] > r[0].title[1]);
        assert!(r[2].title[1] >= r[1].help[1] + r[1].help[3]);
        assert!(total >= r[2].help[1] + r[2].help[3]);
        for x in &r {
            assert!(x.reset[0] + x.reset[2] <= 600, "{x:?}");
            assert!(x.control[0] >= x.title[0] + x.title[2]);
        }
    }
}
