//! The theme chooser's sample as coloured stretches of text, and where the
//! chooser's controls go (points, origin at the top left). Pure code;
//! `mac::themes` makes the window. The list, the edits, the sample's lines
//! and colours and every sentence are the core's
//! (`crabitty_core::theme_choice`, shared with the GTK shell, whose chooser
//! this one follows: the list on the left, the sample and the buttons on
//! the right, then the window style, the background opacity and the
//! minimum contrast).

use crabitty_core::instance::ThemeRgb;
use crabitty_core::theme_choice::{Entry, SampleColors, sample_lines};

/// One stretch of coloured text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    /// The text.
    pub text: String,
    /// Its colour.
    pub fg: (u8, u8, u8),
    /// What is behind it, when not the sample's background.
    pub bg: Option<(u8, u8, u8)>,
    /// Bold.
    pub bold: bool,
}

/// A colour as three bytes.
pub(crate) fn rgb(c: ThemeRgb) -> (u8, u8, u8) {
    (c.0, c.1, c.2)
}

/// The sample's lines as runs (lines end with a run of `"\n"`), drawn
/// with `minimum` as the minimum contrast, as the terminal draws them.
pub(crate) fn sample_runs(colors: &SampleColors, minimum: f32) -> Vec<Run> {
    let mut out = Vec::new();
    let lines = sample_lines();
    let last = lines.len().saturating_sub(1);
    for (i, line) in lines.iter().enumerate() {
        for s in line {
            let (fg, bg) = colors.drawn(s.role, minimum);
            out.push(Run {
                text: s.text.to_owned(),
                fg: rgb(fg),
                bg: bg.map(rgb),
                bold: s.bold,
            });
        }
        if i < last {
            out.push(Run {
                text: "\n".to_owned(),
                fg: rgb(colors.foreground),
                bg: None,
                bold: false,
            });
        }
    }
    out
}

/// A rectangle `x, y, width, height` in points.
pub(crate) type Rect = [f64; 4];

/// Fixed sizes.
pub(crate) mod metrics {
    /// Outer margin.
    pub(crate) const MARGIN: f64 = 16.0;
    /// Width of the list.
    pub(crate) const LIST_WIDTH: f64 = 330.0;
    /// Height of a list row.
    pub(crate) const ROW: f64 = 26.0;
    /// Height of a group heading.
    pub(crate) const HEADING: f64 = 28.0;
    /// A swatch's side.
    pub(crate) const SWATCH: f64 = 14.0;
    /// Width of the caption ("Dark", "Light").
    pub(crate) const CAPTION: f64 = 40.0;
    /// Height of a control.
    pub(crate) const CONTROL: f64 = 26.0;
    /// Height of a line of text.
    pub(crate) const LINE: f64 = 18.0;
    /// Height of the sample's tab strip.
    pub(crate) const TABS: f64 = 26.0;
    /// Height of the sample's text box.
    pub(crate) const SAMPLE: f64 = 300.0;
    /// The sample's font size.
    pub(crate) const SAMPLE_FONT: f64 = 12.0;
    /// The window's first size.
    pub(crate) const WINDOW: (f64, f64) = (980.0, 720.0);
}

/// The chooser's fixed parts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frame {
    /// The search field.
    pub search: Rect,
    /// All, dark, light.
    pub filter: Rect,
    /// The list.
    pub list: Rect,
    /// The sample's tab strip.
    pub tabs: Rect,
    /// The sample's text.
    pub sample: Rect,
    /// The line about colours that are hard to read.
    pub note: Rect,
    /// The selected theme's title.
    pub name: Rect,
    /// Who made it.
    pub credit: Rect,
    /// Follow the system's mode.
    pub follow: Rect,
    /// "Use this theme", or the dark one.
    pub use_first: Rect,
    /// The light one.
    pub use_second: Rect,
    /// The pair in force.
    pub named: Rect,
    /// Window style: title and control.
    pub style: (Rect, Rect),
    /// Background opacity: title, slider and value.
    pub opacity: (Rect, Rect, Rect),
    /// Minimum contrast: title, slider and value.
    pub contrast: (Rect, Rect, Rect),
    /// What the last change did.
    pub status: Rect,
}

/// The fixed parts for a content area of `w` by `h` points.
pub(crate) fn frame(w: f64, h: f64) -> Frame {
    use metrics::*;
    let list_top = MARGIN + CONTROL + 8.0 + CONTROL + 8.0;
    let right_x = MARGIN + LIST_WIDTH + MARGIN;
    let right_w = (w - right_x - MARGIN).max(0.0);
    let mut y = MARGIN;
    let tabs = [right_x, y, right_w, TABS];
    y += TABS;
    let sample = [right_x, y, right_w, SAMPLE];
    y += SAMPLE + 8.0;
    let note = [right_x, y, right_w, 2.0 * LINE];
    y += 2.0 * LINE + 4.0;
    let name = [right_x, y, right_w, LINE + 4.0];
    y += LINE + 6.0;
    let credit = [right_x, y, right_w, LINE];
    y += LINE + 12.0;
    let follow = [right_x, y, right_w, CONTROL];
    y += CONTROL + 6.0;
    let half = ((right_w - 8.0) / 2.0).max(0.0);
    let use_first = [right_x, y, half, CONTROL];
    let use_second = [right_x + half + 8.0, y, half, CONTROL];
    y += CONTROL + 4.0;
    let named = [right_x, y, right_w, LINE];
    y += LINE + 14.0;
    let title_w = 170.0;
    let ctl_x = right_x + title_w + 8.0;
    let value_w = 48.0;
    let ctl_w = (right_w - title_w - 8.0 - value_w - 8.0).max(60.0);
    let style = (
        [right_x, y + 4.0, title_w, LINE],
        [ctl_x, y, ctl_w, CONTROL],
    );
    y += CONTROL + 8.0;
    let opacity = (
        [right_x, y + 4.0, title_w, LINE],
        [ctl_x, y, ctl_w, CONTROL],
        [ctl_x + ctl_w + 8.0, y + 4.0, value_w, LINE],
    );
    y += CONTROL + 8.0;
    let contrast = (
        [right_x, y + 4.0, title_w, LINE],
        [ctl_x, y, ctl_w, CONTROL],
        [ctl_x + ctl_w + 8.0, y + 4.0, value_w, LINE],
    );
    Frame {
        search: [MARGIN, MARGIN, LIST_WIDTH, CONTROL],
        filter: [MARGIN, MARGIN + CONTROL + 8.0, LIST_WIDTH, CONTROL],
        list: [
            MARGIN,
            list_top,
            LIST_WIDTH,
            (h - list_top - MARGIN).max(0.0),
        ],
        tabs,
        sample,
        note,
        name,
        credit,
        follow,
        use_first,
        use_second,
        named,
        style,
        opacity,
        contrast,
        status: [right_x, (h - MARGIN - LINE).max(0.0), right_w, LINE],
    }
}

/// One line of the list as laid out. A list holds a hundred lines at
/// most, made again only when the filter or the search changes: the size
/// of a line does not matter.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum ListRow {
    /// A group heading.
    Heading {
        /// Its text.
        text: String,
        /// Where it goes.
        at: Rect,
    },
    /// A theme.
    Theme {
        /// Its name.
        name: String,
        /// The button with the title.
        button: Rect,
        /// "Dark" or "Light".
        caption: Rect,
        /// The six swatches.
        swatches: [Rect; 6],
    },
}

/// The list's lines for `entries` in a list `width` wide, and their height.
pub(crate) fn list_rows(entries: &[Entry], width: f64) -> (Vec<ListRow>, f64) {
    use metrics::*;
    let strip = 6.0 * SWATCH;
    let button_w = (width - strip - CAPTION - 16.0).max(40.0);
    let mut y = 0.0;
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        match e {
            Entry::Heading(text) => {
                out.push(ListRow::Heading {
                    text: text.clone(),
                    at: [4.0, y + 8.0, width - 8.0, LINE],
                });
                y += HEADING;
            }
            Entry::Theme(name) => {
                let caption_x = button_w + 4.0;
                let strip_x = caption_x + CAPTION + 4.0;
                let sy = y + (ROW - SWATCH) / 2.0;
                let mut swatches = [[0.0; 4]; 6];
                for (i, s) in swatches.iter_mut().enumerate() {
                    *s = [strip_x + i as f64 * SWATCH, sy, SWATCH, SWATCH];
                }
                out.push(ListRow::Theme {
                    name: name.clone(),
                    button: [0.0, y, button_w, ROW],
                    caption: [caption_x, y + 4.0, CAPTION, LINE],
                    swatches,
                });
                y += ROW + 2.0;
            }
        }
    }
    (out, y)
}

/// The text of the two buttons and the line below them: one button
/// ("Use this theme") when the theme does not follow the system's mode,
/// two otherwise.
pub(crate) fn use_buttons(follows: bool) -> (&'static str, Option<&'static str>) {
    use crabitty_core::theme_choice::{USE_DARK, USE_LIGHT, USE_THIS};
    if follows {
        (USE_DARK, Some(USE_LIGHT))
    } else {
        (USE_THIS, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::ColorValue;
    use crabitty_config::model::Colors;

    fn colors() -> Colors {
        let v = |n: u8| ColorValue::new(n, n, n);
        Colors {
            foreground: v(200),
            background: v(10),
            selection_background: v(60),
            palette: (0..16).map(|i| v(100 + i)).collect(),
            ..Colors::default()
        }
    }

    #[test]
    fn the_sample_keeps_its_lines_and_colours() {
        let c = SampleColors::from_colors(&colors());
        let runs = sample_runs(&c, 1.0);
        let text: String = runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(text.lines().count(), sample_lines().len());
        assert!(!text.ends_with('\n'));
        let you = runs.iter().find(|r| r.text == "you@harbor").unwrap();
        assert!(you.bold);
        assert_eq!(you.fg, rgb(c.palette[2]));
        let sel = runs.iter().find(|r| r.text == "selected text").unwrap();
        assert_eq!(sel.bg, Some(rgb(c.selection_bg)));
    }

    #[test]
    fn a_higher_minimum_contrast_changes_faint_text_only() {
        let c = SampleColors::from_colors(&colors());
        let plain = sample_runs(&c, 1.0);
        let strict = sample_runs(&c, 7.0);
        assert_eq!(plain.len(), strict.len());
        let close = |runs: &[Run]| {
            runs.iter()
                .find(|r| r.text == crabitty_core::theme_choice::SAMPLE_CLOSE)
                .unwrap()
                .fg
        };
        assert_ne!(close(&plain), close(&strict));
    }

    #[test]
    fn the_list_puts_headings_and_rows_in_order() {
        let entries = vec![
            Entry::Heading("Ours".into()),
            Entry::Theme("a".into()),
            Entry::Theme("b".into()),
            Entry::Heading("Theirs".into()),
            Entry::Theme("c".into()),
        ];
        let (rows, total) = list_rows(&entries, 330.0);
        assert_eq!(rows.len(), 5);
        let mut last = -1.0;
        for r in &rows {
            let y = match r {
                ListRow::Heading { at, .. } => at[1],
                ListRow::Theme {
                    button, swatches, ..
                } => {
                    assert!(swatches[5][0] + swatches[5][2] <= 330.0);
                    assert!(swatches[0][0] >= button[0] + button[2]);
                    button[1]
                }
            };
            assert!(y > last);
            last = y;
        }
        assert!(total > last);
    }

    #[test]
    fn the_frame_keeps_its_parts_apart() {
        let f = frame(980.0, 720.0);
        assert!(f.list[0] + f.list[2] < f.sample[0]);
        assert!(f.sample[1] + f.sample[3] <= f.note[1]);
        assert!(f.use_first[0] + f.use_first[2] <= f.use_second[0]);
        assert!(f.contrast.1[1] + f.contrast.1[3] <= f.status[1]);
        assert_eq!(use_buttons(false).1, None);
        assert!(use_buttons(true).1.is_some());
    }
}
