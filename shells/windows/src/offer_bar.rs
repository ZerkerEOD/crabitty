//! The bar that offers something at the top of a terminal window (the
//! question about the windows of an earlier run, a project's layout file):
//! where its lines and buttons go and which button a click hits. Pure
//! code, tested on every system; `win::offer` measures the text, paints
//! the bar and moves it with its window.
//!
//! The bar is a few lines of plain text (the first is the title) and up to
//! [`MAX_BUTTONS`] buttons in a row at its bottom, the first button on the
//! right. It is centred near the top of the window's client area, below
//! the drawn caption, at most [`MAX_WIDTH`] logical pixels wide. Lines
//! longer than the bar are wrapped at spaces.

/// Buttons one bar holds; more are left out.
pub(crate) const MAX_BUTTONS: usize = 3;
/// Lines one bar shows after wrapping; more are left out.
pub(crate) const MAX_LINES: usize = 8;
/// The bar's widest width, in logical pixels.
pub(crate) const MAX_WIDTH: i32 = 560;
/// The bar's narrowest width, in logical pixels.
pub(crate) const MIN_WIDTH: i32 = 160;
/// Space around and between the parts, in logical pixels.
pub(crate) const PAD: i32 = 12;
/// Space between buttons, in logical pixels.
pub(crate) const GAP: i32 = 8;
/// A button's height, in logical pixels.
pub(crate) const BUTTON_HEIGHT: i32 = 28;
/// A button's narrowest width, in logical pixels.
pub(crate) const MIN_BUTTON: i32 = 80;
/// The distance from the top of the client area: the drawn caption is 36
/// logical pixels, and the bar stays clear of it.
pub(crate) const TOP: i32 = 44;

/// `v` logical pixels at `scale`.
pub(crate) fn px(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

/// The bar's width for a client area `client_width` pixels wide.
pub(crate) fn width_for(client_width: i32, scale: f32) -> i32 {
    (client_width - 2 * px(PAD, scale)).clamp(px(MIN_WIDTH, scale), px(MAX_WIDTH, scale))
}

/// `text` wrapped at spaces into lines of at most `max_chars` characters
/// (a longer word is cut). At least one line.
pub(crate) fn wrap(text: &str, max_chars: usize) -> Vec<String> {
    let max = max_chars.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        while word.len() > max {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            lines.push(word.drain(..max).collect());
        }
        let word: String = word.into_iter().collect();
        if word.is_empty() {
            continue;
        }
        let need = line.chars().count() + usize::from(!line.is_empty()) + word.chars().count();
        if !line.is_empty() && need > max {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Every line of `paragraphs` wrapped for a bar `text_width` pixels wide
/// at `char_width` pixels a character, with the index of the paragraph
/// each line came from (0 is the title); at most [`MAX_LINES`].
pub(crate) fn wrapped(
    paragraphs: &[String],
    text_width: i32,
    char_width: i32,
) -> Vec<(usize, String)> {
    let chars = usize::try_from(text_width / char_width.max(1)).unwrap_or(1);
    paragraphs
        .iter()
        .enumerate()
        .flat_map(|(i, p)| wrap(p, chars).into_iter().map(move |l| (i, l)))
        .take(MAX_LINES)
        .collect()
}

/// Where everything of a bar goes, in pixels relative to its top left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Layout {
    /// The bar's width and height.
    pub size: (i32, i32),
    /// Each line's rectangle (`x, y, w, h`).
    pub lines: Vec<[i32; 4]>,
    /// Each button's rectangle, in the order given (the first on the
    /// right).
    pub buttons: Vec<[i32; 4]>,
}

/// Lays out a bar `width` pixels wide whose lines are `line_heights`
/// pixels high and whose buttons' labels are `label_widths` pixels wide.
pub(crate) fn layout(width: i32, line_heights: &[i32], label_widths: &[i32], scale: f32) -> Layout {
    let pad = px(PAD, scale);
    let mut y = pad;
    let mut lines = Vec::new();
    for h in line_heights.iter().take(MAX_LINES) {
        lines.push([pad, y, width - 2 * pad, *h]);
        y += h + px(2, scale);
    }
    y += px(6, scale);
    let bh = px(BUTTON_HEIGHT, scale);
    let mut x = width - pad;
    let mut buttons = Vec::new();
    for w in label_widths.iter().take(MAX_BUTTONS) {
        let bw = (w + px(24, scale)).max(px(MIN_BUTTON, scale));
        x -= bw;
        buttons.push([x, y, bw, bh]);
        x -= px(GAP, scale);
    }
    Layout {
        size: (width, y + bh + pad),
        lines,
        buttons,
    }
}

/// The button at `(x, y)`, if any.
pub(crate) fn hit(layout: &Layout, x: i32, y: i32) -> Option<usize> {
    layout
        .buttons
        .iter()
        .position(|b| x >= b[0] && x < b[0] + b[2] && y >= b[1] && y < b[1] + b[3])
}

/// The bar's top left corner in the client area of a window `client_width`
/// pixels wide.
pub(crate) fn origin(client_width: i32, bar_width: i32, scale: f32) -> (i32, i32) {
    (((client_width - bar_width) / 2).max(0), px(TOP, scale))
}

/// The lines of the question about the windows of an earlier run: its
/// title, the body, and the note that the last restore failed when it did.
pub(crate) fn restore_lines(title: String, failed_before: bool) -> Vec<String> {
    let mut lines = vec![title, crabitty_core::window_restore::OFFER_BODY.to_owned()];
    if failed_before {
        lines.push(crabitty_core::window_restore::OFFER_FAILED.to_owned());
    }
    lines
}

/// The lines of the offer of a project's layout file named `shown`.
pub(crate) fn project_lines(shown: &str) -> Vec<String> {
    vec![
        crabitty_core::project_layout::offer_title(shown),
        crabitty_core::project_layout::OFFER_BODY.to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // Broken: lines longer than the bar, a lost word, or an empty result
    // would fail.
    #[test]
    fn text_wraps_at_spaces_and_cuts_only_words_longer_than_a_line() {
        assert_eq!(wrap("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap("  a   b ", 10), vec!["a b"]);
        assert_eq!(wrap("", 10), vec![""]);
        assert_eq!(wrap("x abcdefgh", 4), vec!["x", "abcd", "efgh"]);
        for line in wrap("Restore the windows from the last time you used it?", 12) {
            assert!(line.chars().count() <= 12, "{line}");
        }
        let w = wrapped(&["Title here".to_owned(), "Body text".to_owned()], 50, 10);
        assert_eq!(
            w,
            vec![
                (0, "Title".to_owned()),
                (0, "here".to_owned()),
                (1, "Body".to_owned()),
                (1, "text".to_owned())
            ]
        );
        let many: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        assert_eq!(wrapped(&many, 1000, 8).len(), MAX_LINES);
    }

    // Broken: buttons that overlap, leave the bar, come in the wrong
    // order, or more than three, would fail.
    #[test]
    fn buttons_sit_in_a_row_from_the_right_inside_the_bar() {
        let l = layout(400, &[20, 16, 16], &[60, 40, 100, 30], 1.0);
        assert_eq!(l.lines.len(), 3);
        assert_eq!(l.lines[0], [12, 12, 376, 20]);
        assert_eq!(l.lines[1][1], 34);
        assert_eq!(l.buttons.len(), MAX_BUTTONS);
        // The first button is on the right, at least the narrowest width.
        assert_eq!(l.buttons[0], [400 - 12 - 84, 76, 84, 28]);
        assert_eq!(l.buttons[1], [400 - 12 - 84 - 8 - 80, 76, 80, 28]);
        assert_eq!(l.buttons[2][2], 124);
        for pair in l.buttons.windows(2) {
            assert!(pair[1][0] + pair[1][2] <= pair[0][0]);
        }
        assert_eq!(l.size, (400, 76 + 28 + 12));
        // At twice the scale everything doubles.
        let big = layout(800, &[40], &[120], 2.0);
        assert_eq!(big.buttons[0][3], 56);
        assert_eq!(big.lines[0][0], 24);
    }

    // Broken: a click between buttons that hit one, or a click on a
    // button that missed, would fail.
    #[test]
    fn a_click_hits_the_button_under_it_only() {
        let l = layout(400, &[20], &[60, 40], 1.0);
        let b = l.buttons[1];
        assert_eq!(hit(&l, b[0], b[1]), Some(1));
        assert_eq!(hit(&l, b[0] + b[2] - 1, b[1] + b[3] - 1), Some(1));
        assert_eq!(hit(&l, b[0] + b[2], b[1]), None);
        assert_eq!(hit(&l, 5, 5), None);
        let a = l.buttons[0];
        assert_eq!(hit(&l, a[0] + 1, a[1] + 1), Some(0));
    }

    // Broken: a bar wider than its window, or not centred below the
    // caption, would fail.
    #[test]
    fn the_bar_is_centred_below_the_caption_and_fits_the_window() {
        assert_eq!(width_for(2000, 1.0), MAX_WIDTH);
        assert_eq!(width_for(300, 1.0), 276);
        assert_eq!(width_for(100, 1.0), MIN_WIDTH);
        assert_eq!(width_for(2000, 1.5), 840);
        assert_eq!(origin(1000, 560, 1.0), (220, 44));
        assert_eq!(origin(100, 160, 2.0), (0, 88));
    }

    // Broken: the restore question or the project offer showing other
    // text than the core's sentences would fail.
    #[test]
    fn the_bars_say_the_cores_sentences() {
        let lines = restore_lines("Title".to_owned(), false);
        assert_eq!(
            lines,
            vec![
                "Title".to_owned(),
                crabitty_core::window_restore::OFFER_BODY.to_owned()
            ]
        );
        let failed = restore_lines("Title".to_owned(), true);
        assert_eq!(failed.len(), 3);
        assert_eq!(failed[2], crabitty_core::window_restore::OFFER_FAILED);
        let project = project_lines("~/work/app/layout.toml");
        assert_eq!(project.len(), 2);
        assert_eq!(
            project[0],
            crabitty_core::project_layout::offer_title("~/work/app/layout.toml")
        );
        assert_eq!(project[1], crabitty_core::project_layout::OFFER_BODY);
    }
}
