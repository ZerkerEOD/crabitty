//! The settings window's layout (daily-driver spec 12): where every
//! control goes at a DPI. Which rows a page or a search shows, which
//! control each row gets and how typed text becomes a TOML value are the
//! core's (`crabitty_core::settings::view`, shared with the macOS shell).
//! Pure code; `win::settings` creates the common controls from it.
//!
//! Our choices (spec 23): two columns (title and hints left, control and
//! "Reset" right), help text wrapped below; string lists are typed as one
//! line with entries separated by commas; the two key-binding lists and
//! the status bar's ordered lists are drawn under their row's help, as
//! wide as the row ([`key_block`], [`ordered_block`]); the profile editor
//! and the environment map are shown read-only with "Open config file";
//! a `theme = { dark, light }` table is shown read-only the same way.

// The rows, their controls, the parsing of typed text and the wrapping
// of help text are shared with the macOS shell (`crabitty_core::settings::view`).
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use crabitty_core::settings::view::{
    Control, RowView, parse_input, row_view_keys, row_view_ordered, visible_rows, wrap,
};

/// A rectangle `x, y, width, height` in physical client pixels.
pub(crate) type Rect = [i32; 4];

/// Where one row's controls go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowRects {
    /// Title (one line).
    pub title: Rect,
    /// Hint (its lines, below the title, in the left column).
    pub hint: Rect,
    /// The control.
    pub control: Rect,
    /// The "Reset" button.
    pub reset: Rect,
    /// Help text (its lines), below.
    pub help: Rect,
    /// The note under the help: the value in use, why the setting has no
    /// effect now, why Reset is off (zero high when there is none).
    pub note: Rect,
    /// A key list or an ordered list under the note, as wide as the row
    /// (zero high for other rows).
    pub below: Rect,
}

/// How much text one row holds, for [`rows_of`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RowLines {
    /// Lines of the hint (at least one is laid out).
    pub hint: usize,
    /// Lines of help.
    pub help: usize,
    /// Lines of the note.
    pub note: usize,
    /// Pixels of the key list or ordered list under the row.
    pub below: i32,
}

/// The note shown under a row's help, in this order: the value in use
/// where it differs from the stored one (the control keeps the stored
/// value, which is what is written), why the setting has no effect now
/// or what limits it, and why Reset is off. Empty when there is nothing
/// to say.
///
/// Why Reset is off is left out for a default value (the hint line says
/// "Default" already, and every such row would carry the same sentence)
/// and for a value shown read-only whose note already says where it is
/// set (local.toml, the command line).
pub(crate) fn note_text(view: &RowView) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(v) = &view.in_force {
        out.push(format!("The value in use is {v}."));
    }
    if let Some(n) = &view.note {
        out.push(n.clone());
    }
    if let Some(r) = &view.reset_reason {
        let default = r == crabitty_core::settings::RESET_DEFAULT;
        let said = view.note.is_some() && matches!(view.control, Control::ReadOnly(_));
        if !default && !said {
            out.push(r.clone());
        }
    }
    out.join(" ")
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
#[cfg(test)]
pub(crate) fn rows(
    width: i32,
    line: i32,
    help_lines: &[usize],
    scale: f32,
) -> (Vec<RowRects>, i32) {
    rows_with(width, line, help_lines, &vec![0; help_lines.len()], scale)
}

/// [`rows`], where row `i` also has a part `below[i]` pixels high under
/// its help ([`below_width`] wide).
#[cfg(test)]
pub(crate) fn rows_with(
    width: i32,
    line: i32,
    help_lines: &[usize],
    below: &[i32],
    scale: f32,
) -> (Vec<RowRects>, i32) {
    let lines: Vec<RowLines> = help_lines
        .iter()
        .enumerate()
        .map(|(i, &n)| RowLines {
            hint: 1,
            help: n,
            note: 0,
            below: below.get(i).copied().unwrap_or(0),
        })
        .collect();
    rows_of(width, line, &lines, scale)
}

/// The width of the left column (title and hint) in a panel `width`
/// wide.
pub(crate) fn hint_width(width: i32, scale: f32) -> i32 {
    (width - 2 * s(metrics::MARGIN, scale)).max(0) * 45 / 100
}

/// Lays out rows in a panel `width` wide, with a text line `line` pixels
/// high: row `i` has the hint, help and note lines and the part below that
/// `lines[i]` gives. Returns each row's rectangles and the total height.
pub(crate) fn rows_of(
    width: i32,
    line: i32,
    lines: &[RowLines],
    scale: f32,
) -> (Vec<RowRects>, i32) {
    use metrics::*;
    let m = s(MARGIN, scale);
    let gap = s(ROW_GAP, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let reset_w = s(RESET_WIDTH, scale);
    let inner = (width - 2 * m).max(0);
    let left_w = hint_width(width, scale);
    let right_x = m + left_w + m;
    let control_w = (inner - left_w - m - reset_w - m).max(0);
    let mut y = m;
    let mut out = Vec::with_capacity(lines.len());
    for l in lines {
        let hint_h = line * l.hint.max(1) as i32;
        let head = (line + hint_h).max(ctl);
        let help_h = line * l.help as i32;
        let note_h = line * l.note as i32;
        let note_y = y + head + help_h;
        let below_h = l.below.max(0);
        let below_y = note_y + note_h + if below_h > 0 { s(6, scale) } else { 0 };
        out.push(RowRects {
            title: [m, y, left_w, line],
            hint: [m, y + line, left_w, hint_h],
            control: [right_x, y, control_w, ctl],
            reset: [right_x + control_w + m, y, reset_w, ctl],
            help: [m, y + head, inner, help_h],
            note: [m, note_y, inner, note_h],
            below: [m, below_y, inner, below_h],
        });
        y = below_y + below_h + gap;
    }
    (out, y)
}

/// The width of the part under a row's help in a panel `width` wide.
pub(crate) fn below_width(width: i32, scale: f32) -> i32 {
    (width - 2 * s(metrics::MARGIN, scale)).max(0)
}

/// Widths of a key list's buttons at 96 DPI.
pub(crate) mod keys_metrics {
    /// "Add a key" (and the recording hint in its place).
    pub(crate) const RECORD_WIDTH: i32 = 190;
    /// "Type it…".
    pub(crate) const TYPE_WIDTH: i32 = 80;
    /// "Reset", "Reset all".
    pub(crate) const RESET_WIDTH: i32 = 80;
    /// "Open config file".
    pub(crate) const OPEN_WIDTH: i32 = 130;
    /// Space between parts.
    pub(crate) const GAP: i32 = 6;
    /// Space between two actions.
    pub(crate) const ROW_GAP: i32 = 6;
    /// The indent of an action's keys.
    pub(crate) const INDENT: i32 = 16;
    /// The room around a key button's text.
    pub(crate) const KEY_PAD: i32 = 16;
}

/// Where one action of a key list goes, inside the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyRowRects {
    /// The action's title.
    pub title: Rect,
    /// "Add a key", "Type it…", "Reset".
    pub buttons: [Rect; 3],
    /// Each key's button (it removes the key), on the lines below; the
    /// "No key" text where there is none.
    pub keys: Vec<Rect>,
}

/// Where a key list's parts go, inside the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyBlock {
    /// The list's heading.
    pub heading: Rect,
    /// The filter field.
    pub filter: Rect,
    /// "Reset all".
    pub reset_all: Rect,
    /// "Open config file".
    pub open_file: Rect,
    /// The line that says what the recorder does.
    pub note: Rect,
    /// The actions.
    pub rows: Vec<KeyRowRects>,
}

/// Lays out a key list `width` wide, with a text line `line` pixels high;
/// `keys[i]` holds the widths of action `i`'s key buttons (one entry for
/// the "No key" text of an action without one). Returns the parts and the
/// list's height.
pub(crate) fn key_block(width: i32, line: i32, keys: &[Vec<i32>], scale: f32) -> (KeyBlock, i32) {
    use keys_metrics::*;
    let w = width.max(0);
    let ctl = s(metrics::CONTROL_HEIGHT, scale);
    let step = ctl + s(4, scale);
    let gap = s(GAP, scale);
    let (record_w, type_w, reset_w, open_w) = (
        s(RECORD_WIDTH, scale),
        s(TYPE_WIDTH, scale),
        s(RESET_WIDTH, scale),
        s(OPEN_WIDTH, scale),
    );
    let mut y = 0;
    let heading = [0, y, w, line];
    y += line + gap;
    let right = (w - reset_w - gap - open_w).max(0);
    let filter = [0, y, (right - gap).max(s(60, scale)), ctl];
    let reset_all = [right, y, reset_w, ctl];
    let open_file = [right + reset_w + gap, y, open_w, ctl];
    y += step;
    let note = [0, y, w, line];
    y += line + gap;
    let buttons_w = record_w + type_w + reset_w + 2 * gap;
    let title_w = (w - buttons_w - gap).max(s(80, scale));
    let indent = s(INDENT, scale);
    let mut rows = Vec::with_capacity(keys.len());
    for widths in keys {
        let mut x = (w - buttons_w).max(0);
        let mut buttons = [[0; 4]; 3];
        for (b, bw) in buttons.iter_mut().zip([record_w, type_w, reset_w]) {
            *b = [x, y, bw, ctl];
            x += bw + gap;
        }
        let title = [0, y, title_w, ctl];
        y += step;
        let mut kx = indent;
        let mut placed = Vec::with_capacity(widths.len());
        for &kw in widths {
            let kw = kw.clamp(s(40, scale), (w - indent).max(s(40, scale)));
            if kx + kw > w && kx > indent {
                kx = indent;
                y += step;
            }
            placed.push([kx, y, kw, ctl]);
            kx += kw + gap;
        }
        if !placed.is_empty() {
            y += step;
        }
        rows.push(KeyRowRects {
            title,
            buttons,
            keys: placed,
        });
        y += s(ROW_GAP, scale);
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderedBlock {
    /// Each item: its text, "Up", "Down", "Remove".
    pub items: Vec<[Rect; 4]>,
    /// The choice of what to add, the field for the part after the colon
    /// and "Add" (none when nothing can be added).
    pub add: Option<[Rect; 3]>,
}

/// Lays out an ordered list of `items` items `width` wide. Returns the
/// parts and the list's height.
pub(crate) fn ordered_block(
    width: i32,
    items: usize,
    can_add: bool,
    scale: f32,
) -> (OrderedBlock, i32) {
    let w = width.max(0);
    let ctl = s(metrics::CONTROL_HEIGHT, scale);
    let step = ctl + s(4, scale);
    let gap = s(keys_metrics::GAP, scale);
    let button = s(70, scale);
    let text_w = (w - 3 * (button + gap)).max(s(60, scale));
    let mut y = 0;
    let mut out = Vec::with_capacity(items);
    for _ in 0..items {
        let x = text_w + gap;
        out.push([
            [0, y, text_w, ctl],
            [x, y, button, ctl],
            [x + button + gap, y, button, ctl],
            [x + 2 * (button + gap), y, button, ctl],
        ]);
        y += step;
    }
    let add = can_add.then(|| {
        let choice_w = s(150, scale);
        let field_w = (w - choice_w - button - 2 * gap).max(s(60, scale));
        let r = [
            [0, y, choice_w, ctl],
            [choice_w + gap, y, field_w, ctl],
            [choice_w + gap + field_w + gap, y, button, ctl],
        ];
        y += step;
        r
    });
    (OrderedBlock { items: out, add }, y)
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

    // Broken, this shows a key list or an ordered list drawn over the next
    // row, a key button past the list's edge, or an action's buttons over
    // its title.
    #[test]
    fn lists_below_a_row_take_their_room() {
        let (r, total) = rows_with(600, 16, &[1, 0], &[300, 0], 1.0);
        assert!(r[0].below[1] >= r[0].help[1] + r[0].help[3]);
        assert_eq!(r[0].below[3], 300);
        assert!(r[1].title[1] >= r[0].below[1] + r[0].below[3]);
        assert_eq!(r[1].below[3], 0);
        assert!(total >= r[1].help[1] + r[1].help[3]);
        let w = below_width(600, 1.0);
        // Four keys of 200 pixels do not fit one line of this list.
        let (b, h) = key_block(w, 16, &[vec![200, 200, 200, 200], vec![]], 1.0);
        assert_eq!(b.rows.len(), 2);
        assert!(b.filter[0] + b.filter[2] <= b.reset_all[0]);
        assert!(b.open_file[0] + b.open_file[2] <= w);
        for row in &b.rows {
            assert!(row.title[0] + row.title[2] <= row.buttons[0][0]);
            assert!(row.buttons[2][0] + row.buttons[2][2] <= w);
            for k in &row.keys {
                assert!(k[0] + k[2] <= w, "{k:?}");
                assert!(k[1] > row.title[1]);
            }
        }
        let lines: std::collections::BTreeSet<i32> = b.rows[0].keys.iter().map(|k| k[1]).collect();
        assert!(lines.len() > 1, "four wide keys wrap");
        assert!(b.rows[1].title[1] > b.rows[0].keys[3][1]);
        assert!(h >= b.rows[1].title[1] + b.rows[1].title[3]);
        let (o, oh) = ordered_block(w, 3, true, 1.0);
        let add = o.add.expect("add");
        assert!(add[1][1] > o.items[2][0][1]);
        assert!(add[2][0] + add[2][2] <= w);
        assert!(oh >= add[1][1] + add[1][3]);
        assert!(ordered_block(w, 0, false, 1.0).0.add.is_none());
    }

    // Broken, this shows a long hint cut to one line or drawn over the
    // help, a note drawn over the help or the next row, or a list under a
    // row drawn over its note.
    #[test]
    fn hints_and_notes_take_their_lines() {
        let lines = [
            RowLines {
                hint: 3,
                help: 2,
                note: 2,
                below: 40,
            },
            RowLines {
                hint: 0,
                help: 0,
                note: 0,
                below: 0,
            },
        ];
        let (r, total) = rows_of(600, 16, &lines, 1.0);
        assert_eq!(r[0].hint[3], 48, "three lines of hint");
        assert!(r[0].help[1] >= r[0].hint[1] + r[0].hint[3]);
        assert_eq!(r[0].note[1], r[0].help[1] + r[0].help[3]);
        assert_eq!(r[0].note[3], 32);
        assert!(r[0].below[1] >= r[0].note[1] + r[0].note[3]);
        assert!(r[1].title[1] >= r[0].below[1] + r[0].below[3]);
        // A row without a hint still keeps its one line, and no note.
        assert_eq!(r[1].hint[3], 16);
        assert_eq!(r[1].note[3], 0);
        assert!(total >= r[1].help[1] + r[1].help[3]);
        assert_eq!(hint_width(600, 1.0), r[0].title[2]);
        // The same rows through the older entry point, without notes.
        let (old, _) = rows_with(600, 16, &[2, 0], &[40, 0], 1.0);
        assert_eq!(old[0].note[3], 0);
        assert_eq!(old[0].help, [12, 12 + 32, 576, 32]);
    }

    fn view(control: Control) -> RowView {
        RowView {
            path: "window.padding",
            title: "Padding".into(),
            hint: "Default".into(),
            help: String::new(),
            control,
            can_reset: false,
            note: None,
            in_force: None,
            reset_reason: None,
        }
    }

    // Broken, this shows the value in use, a note or why Reset is off
    // missing under a row, the same sentence twice for a value set in
    // local.toml or on the command line, or every default row saying it
    // is the default.
    #[test]
    fn the_note_says_the_value_in_use_why_and_why_not_reset() {
        use crabitty_core::settings::effect::{FROM_LOCAL_FILE, OPACITY_UNDER_GLASS};
        use crabitty_core::settings::{RESET_DEFAULT, RESET_FROM_LOCAL_FILE, RESET_FROM_SYSTEM};
        assert_eq!(note_text(&view(Control::Edit("4".into()))), "");
        let glass = RowView {
            in_force: Some("0.72".into()),
            note: Some(OPACITY_UNDER_GLASS.into()),
            reset_reason: Some(RESET_DEFAULT.into()),
            ..view(Control::Edit("1.0".into()))
        };
        assert_eq!(
            note_text(&glass),
            format!("The value in use is 0.72. {OPACITY_UNDER_GLASS}")
        );
        let system = RowView {
            reset_reason: Some(RESET_FROM_SYSTEM.into()),
            ..view(Control::Edit("3".into()))
        };
        assert_eq!(note_text(&system), RESET_FROM_SYSTEM);
        let local = RowView {
            note: Some(FROM_LOCAL_FILE.into()),
            reset_reason: Some(RESET_FROM_LOCAL_FILE.into()),
            ..view(Control::ReadOnly("4".into()))
        };
        assert_eq!(note_text(&local), FROM_LOCAL_FILE);
    }
}
