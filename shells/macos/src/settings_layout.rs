//! Where the settings window's controls go, in points with the origin at
//! the top left (the window's views are flipped). Pure code; `mac::settings`
//! makes the controls. The rows, their controls and the parsing of typed
//! text are the core's (`crabitty_core::settings::view`, shared with the
//! Windows shell); the shape follows the Windows shell's window: a search
//! field on top, the pages in a column on the left, the rows of the page
//! on the right (title and where the value comes from on the left of a
//! row, the control and "Reset" on its right, the help text below, and
//! under it why the setting has no effect now when it has none), and a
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
    /// Where the value comes from and when a change applies (below the
    /// title; it wraps).
    pub hint: Rect,
    /// The control.
    pub control: Rect,
    /// "Reset" (or "Choose…").
    pub reset: Rect,
    /// The help text, below.
    pub help: Rect,
    /// Why the setting has no effect now, under the help (zero high
    /// without one).
    pub note: Rect,
    /// A key list or an ordered list, as wide as the row, below the note
    /// (zero high for other rows).
    pub below: Rect,
}

/// The heights one row's parts need, in points: the hint at
/// [`hint_width`], the help and the note at [`help_width`], a key list or
/// an ordered list at [`below_width`]. Zero for a part the row lacks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RowHeights {
    /// The hint line (at least one line is kept for it).
    pub hint: f64,
    /// The help text.
    pub help: f64,
    /// The note.
    pub note: f64,
    /// A key list or an ordered list.
    pub below: f64,
}

/// The width of a row's help text in a panel `width` wide.
pub(crate) fn help_width(width: f64) -> f64 {
    (width - 2.0 * metrics::MARGIN).max(40.0)
}

/// The width of a row's title and hint in a panel `width` wide.
pub(crate) fn hint_width(width: f64) -> f64 {
    ((width - 2.0 * metrics::MARGIN).max(0.0) * 0.45).floor()
}

/// Lays out rows in a panel `width` wide; `help[i]` is the height row
/// `i`'s help text needs at [`help_width`]. Returns each row's rectangles
/// and the height of them all.
#[cfg(test)]
pub(crate) fn rows(width: f64, help: &[f64]) -> (Vec<RowRects>, f64) {
    let heights: Vec<RowHeights> = help
        .iter()
        .map(|&h| RowHeights {
            help: h,
            ..RowHeights::default()
        })
        .collect();
    rows_with(width, &heights)
}

/// Lays out rows in a panel `width` wide, row `i` with the parts
/// `heights[i]` says. Returns each row's rectangles and the height of
/// them all.
pub(crate) fn rows_with(width: f64, heights: &[RowHeights]) -> (Vec<RowRects>, f64) {
    use metrics::*;
    let inner = (width - 2.0 * MARGIN).max(0.0);
    let left_w = hint_width(width);
    let right_x = MARGIN + left_w + MARGIN;
    let control_w = (inner - left_w - MARGIN - RESET_WIDTH - MARGIN).max(60.0);
    let mut y = MARGIN;
    let mut out = Vec::with_capacity(heights.len());
    for h in heights {
        let hint_h = h.hint.max(LINE);
        let head = (LINE + hint_h).max(CONTROL_HEIGHT);
        let help_y = y + head + 4.0;
        let help_h = h.help.max(0.0);
        let note_h = h.note.max(0.0);
        let note_y = help_y + help_h + if note_h > 0.0 { 4.0 } else { 0.0 };
        let below_h = h.below.max(0.0);
        let below_y = note_y + note_h + if below_h > 0.0 { 8.0 } else { 0.0 };
        out.push(RowRects {
            title: [MARGIN, y, left_w, LINE],
            hint: [MARGIN, y + LINE, left_w, hint_h],
            control: [right_x, y, control_w, CONTROL_HEIGHT],
            reset: [right_x + control_w + MARGIN, y, RESET_WIDTH, CONTROL_HEIGHT],
            help: [MARGIN, help_y, inner, help_h],
            note: [MARGIN, note_y, inner, note_h],
            below: [MARGIN, below_y, inner, below_h],
        });
        y = below_y + below_h + ROW_GAP;
    }
    (out, y)
}

/// The width of the part under a row's help in a panel `width` wide.
pub(crate) fn below_width(width: f64) -> f64 {
    (width - 2.0 * metrics::MARGIN).max(0.0)
}

/// Widths of a key list's parts, in points.
pub(crate) mod keys_metrics {
    /// "Add a key" (and the recording hint in its place).
    pub(crate) const RECORD_WIDTH: f64 = 200.0;
    /// "Type it…".
    pub(crate) const TYPE_WIDTH: f64 = 90.0;
    /// "Reset" and "Reset all".
    pub(crate) const RESET_WIDTH: f64 = 90.0;
    /// "Open File".
    pub(crate) const OPEN_WIDTH: f64 = 100.0;
    /// Space between the parts.
    pub(crate) const GAP: f64 = 8.0;
    /// Space between two actions.
    pub(crate) const ROW_GAP: f64 = 8.0;
}

/// Where one action of a key list goes, inside the list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeyRowRects {
    /// The action's title.
    pub title: Rect,
    /// "Add a key", "Type it…", "Reset".
    pub buttons: [Rect; 3],
    /// Each key's button (it removes the key), on the lines below.
    pub keys: Vec<Rect>,
}

/// Where a key list's parts go, inside the list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeyBlock {
    /// The list's heading.
    pub heading: Rect,
    /// The filter field.
    pub filter: Rect,
    /// "Reset all".
    pub reset_all: Rect,
    /// "Open File".
    pub open_file: Rect,
    /// The line that says what the recorder does.
    pub note: Rect,
    /// The actions.
    pub rows: Vec<KeyRowRects>,
}

/// Lays out a key list `width` wide; `keys[i]` holds the widths of action
/// `i`'s key buttons. Returns the parts and the list's height.
pub(crate) fn key_block(width: f64, keys: &[Vec<f64>]) -> (KeyBlock, f64) {
    use keys_metrics::*;
    use metrics::{CONTROL_HEIGHT, LINE};
    let w = width.max(0.0);
    let line = CONTROL_HEIGHT + 4.0;
    let mut y = 0.0;
    let heading = [0.0, y, w, LINE];
    y += LINE + 6.0;
    let right = w - RESET_WIDTH - GAP - OPEN_WIDTH;
    let filter = [0.0, y, (right - GAP).max(60.0), CONTROL_HEIGHT];
    let reset_all = [right, y, RESET_WIDTH, CONTROL_HEIGHT];
    let open_file = [right + RESET_WIDTH + GAP, y, OPEN_WIDTH, CONTROL_HEIGHT];
    y += line;
    let note = [0.0, y, w, LINE];
    y += LINE + 6.0;
    let buttons_w = RECORD_WIDTH + TYPE_WIDTH + RESET_WIDTH + 2.0 * GAP;
    let title_w = (w - buttons_w - GAP).max(80.0);
    let mut rows = Vec::with_capacity(keys.len());
    for widths in keys {
        let mut x = w - buttons_w;
        let mut buttons = [[0.0; 4]; 3];
        for (b, bw) in buttons
            .iter_mut()
            .zip([RECORD_WIDTH, TYPE_WIDTH, RESET_WIDTH])
        {
            *b = [x, y, bw, CONTROL_HEIGHT];
            x += bw + GAP;
        }
        let title = [0.0, y, title_w, CONTROL_HEIGHT];
        y += line;
        // The keys flow on lines of their own, indented a little.
        let indent = 16.0;
        let mut kx = indent;
        let mut placed = Vec::with_capacity(widths.len());
        let mut used = false;
        for &kw in widths {
            let kw = kw.min(w - indent).max(40.0);
            if kx + kw > w && kx > indent {
                kx = indent;
                y += line;
            }
            placed.push([kx, y, kw, CONTROL_HEIGHT]);
            kx += kw + GAP;
            used = true;
        }
        if used {
            y += line;
        }
        rows.push(KeyRowRects {
            title,
            buttons,
            keys: placed,
        });
        y += ROW_GAP;
    }
    (
        KeyBlock {
            heading,
            filter,
            reset_all,
            open_file,
            note,
            rows,
        },
        y,
    )
}

/// Where an ordered list's parts go, inside the list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OrderedBlock {
    /// Each item: its text, "Up", "Down", "Remove".
    pub items: Vec<[Rect; 4]>,
    /// The choice of what to add, the field for the part after the colon
    /// and "Add" (none when nothing can be added).
    pub add: Option<[Rect; 3]>,
}

/// Lays out an ordered list of `items` items `width` wide. Returns the
/// parts and the list's height.
pub(crate) fn ordered_block(width: f64, items: usize, can_add: bool) -> (OrderedBlock, f64) {
    use keys_metrics::GAP;
    use metrics::CONTROL_HEIGHT;
    let w = width.max(0.0);
    let line = CONTROL_HEIGHT + 4.0;
    let button = 80.0;
    let text_w = (w - 3.0 * (button + GAP)).max(60.0);
    let mut y = 0.0;
    let mut out = Vec::with_capacity(items);
    for _ in 0..items {
        let x = text_w + GAP;
        out.push([
            [0.0, y, text_w, CONTROL_HEIGHT],
            [x, y, button, CONTROL_HEIGHT],
            [x + button + GAP, y, button, CONTROL_HEIGHT],
            [x + 2.0 * (button + GAP), y, button, CONTROL_HEIGHT],
        ]);
        y += line;
    }
    let add = can_add.then(|| {
        let choice_w = 160.0;
        let field_w = (w - choice_w - button - 2.0 * GAP).max(60.0);
        let r = [
            [0.0, y, choice_w, CONTROL_HEIGHT],
            [choice_w + GAP, y, field_w, CONTROL_HEIGHT],
            [choice_w + GAP + field_w + GAP, y, button, CONTROL_HEIGHT],
        ];
        y += line;
        r
    });
    (OrderedBlock { items: out, add }, y)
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

    // Broken, this shows a key list or an ordered list drawn over the next
    // row, a key button past the list's right edge, or the buttons of an
    // action over its title.
    #[test]
    fn lists_below_a_row_take_their_room() {
        let (r, total) = rows_with(
            600.0,
            &[
                RowHeights {
                    help: 18.0,
                    below: 300.0,
                    ..RowHeights::default()
                },
                RowHeights {
                    help: 0.0,
                    ..RowHeights::default()
                },
            ],
        );
        assert!(r[0].below[1] >= r[0].help[1] + r[0].help[3]);
        assert_eq!(r[0].below[3], 300.0);
        assert!(r[1].title[1] >= r[0].below[1] + r[0].below[3]);
        assert_eq!(r[1].below[3], 0.0);
        assert!(total >= r[1].help[1] + r[1].help[3]);
        let w = below_width(600.0);
        let (b, h) = key_block(w, &[vec![200.0, 200.0, 200.0, 200.0], vec![]]);
        assert_eq!(b.rows.len(), 2);
        assert!(b.filter[0] + b.filter[2] <= b.reset_all[0]);
        assert!(b.open_file[0] + b.open_file[2] <= w + 0.5);
        for row in &b.rows {
            assert!(row.title[0] + row.title[2] <= row.buttons[0][0]);
            assert!(row.buttons[2][0] + row.buttons[2][2] <= w + 0.5);
            for k in &row.keys {
                assert!(k[0] + k[2] <= w + 0.5, "{k:?}");
                assert!(k[1] > row.title[1]);
            }
        }
        // Four keys of 200 points do not fit one line of this list.
        let lines: std::collections::BTreeSet<u64> =
            b.rows[0].keys.iter().map(|k| k[1] as u64).collect();
        assert!(lines.len() > 1);
        assert!(b.rows[1].title[1] > b.rows[0].keys[3][1]);
        assert!(h >= b.rows[1].title[1] + b.rows[1].title[3]);
        let (o, oh) = ordered_block(w, 3, true);
        assert_eq!(o.items.len(), 3);
        let add = o.add.expect("add");
        assert!(add[0][1] > o.items[2][0][1]);
        assert!(add[2][0] + add[2][2] <= w + 0.5);
        assert!(oh >= add[0][1] + add[0][3]);
        assert!(ordered_block(w, 0, false).0.add.is_none());
    }

    // Broken, this shows a row's note drawn over its help or over the
    // list under it, the next row drawn over the note, or a hint that
    // wraps onto the help text.
    #[test]
    fn a_note_sits_under_the_help_and_a_long_hint_pushes_the_help_down() {
        let (r, total) = rows_with(
            600.0,
            &[
                RowHeights {
                    hint: 54.0,
                    help: 18.0,
                    note: 36.0,
                    below: 100.0,
                },
                RowHeights::default(),
            ],
        );
        let a = &r[0];
        assert_eq!(a.hint[3], 54.0);
        assert!(a.help[1] >= a.hint[1] + a.hint[3]);
        assert!(a.note[1] >= a.help[1] + a.help[3]);
        assert_eq!(a.note[3], 36.0);
        assert!(a.below[1] >= a.note[1] + a.note[3]);
        assert!(r[1].title[1] >= a.below[1] + a.below[3]);
        assert!(total >= r[1].help[1] + r[1].help[3]);
        // A row without a note or a long hint keeps the old shape: one
        // hint line, the note zero high where the help ends.
        let b = &r[1];
        assert_eq!(b.hint[3], metrics::LINE);
        assert_eq!(b.note[3], 0.0);
        assert_eq!(b.note[1], b.help[1] + b.help[3]);
        assert_eq!(hint_width(600.0), b.title[2]);
    }

    #[test]
    fn page_buttons_follow_each_other() {
        let a = page_button(0, 190.0);
        let b = page_button(1, 190.0);
        assert!(b[1] >= a[1] + a[3]);
        assert_eq!(pages_height(2), b[1] + b[3] + 2.0);
    }
}
