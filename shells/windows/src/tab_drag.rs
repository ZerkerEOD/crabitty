//! A tab dragged out of its strip, as plain logic (the Win32 part is
//! `win::drag`): which window hears what, in which order, and where the
//! small picture that follows the pointer goes.
//!
//! The pointer is captured by the window the drag began in for as long as
//! the button is held, so every move and the release reach that window.
//! The shell finds the window of this process under each point and tells
//! the [`Tracker`]; the tracker answers with the calls to make: the drag is
//! over a window ([`Step::Over`]), it left one ([`Step::Left`]), and how it
//! ended. A window always hears that the drag left it before the drag
//! ends, and the end is given once.
//!
//! Coordinates: the process is Per-Monitor v2 aware, so screen points and
//! every window's client points are physical pixels, and the core takes
//! a window's pointer events in that window's physical client pixels. A
//! screen point converted into a window's client area is therefore in
//! that window's own units, whatever the scale of its monitor.

/// One call the shell makes for a drag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step<W> {
    /// The drag is over window `window` at (`x`, `y`) of its client area.
    Over {
        /// The window under the pointer.
        window: W,
        /// Client x.
        x: f64,
        /// Client y.
        y: f64,
    },
    /// The drag left window `W` (or is ending over it): its mark goes.
    Left(W),
    /// Released over window `window` at (`x`, `y`) of its client area.
    Onto {
        /// The window under the pointer.
        window: W,
        /// Client x.
        x: f64,
        /// Client y.
        y: f64,
    },
    /// Released outside every window of this process.
    Outside,
    /// Escape, or the pointer was taken away.
    Cancelled,
}

/// Where a drag is: the window that shows the mark, and whether it ended.
#[derive(Debug)]
pub(crate) struct Tracker<W> {
    over: Option<W>,
    ended: bool,
}

impl<W: Copy + PartialEq> Default for Tracker<W> {
    fn default() -> Self {
        Self {
            over: None,
            ended: false,
        }
    }
}

impl<W: Copy + PartialEq> Tracker<W> {
    /// The pointer moved; `under` is the window of this process under it
    /// with the point in that window's client area, or none.
    pub(crate) fn moved(&mut self, under: Option<(W, f64, f64)>) -> Vec<Step<W>> {
        if self.ended {
            return Vec::new();
        }
        let mut out = Vec::new();
        let now = under.map(|(w, _, _)| w);
        if let Some(old) = self.over
            && Some(old) != now
        {
            out.push(Step::Left(old));
        }
        if let Some((window, x, y)) = under {
            out.push(Step::Over { window, x, y });
        }
        self.over = now;
        out
    }

    /// The button was released over `under` (as in [`moved`](Self::moved)).
    pub(crate) fn released(&mut self, under: Option<(W, f64, f64)>) -> Vec<Step<W>> {
        self.end(Some(under))
    }

    /// Escape was pressed, or the window lost the pointer.
    pub(crate) fn cancelled(&mut self) -> Vec<Step<W>> {
        self.end(None)
    }

    /// The window that shows the mark now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn over(&self) -> Option<W> {
        self.over
    }

    /// Whether the end was given.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    fn end(&mut self, released: Option<Option<(W, f64, f64)>>) -> Vec<Step<W>> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut out = Vec::new();
        if let Some(old) = self.over.take() {
            out.push(Step::Left(old));
        }
        out.push(match released {
            Some(Some((window, x, y))) => Step::Onto { window, x, y },
            Some(None) => Step::Outside,
            None => Step::Cancelled,
        });
        out
    }
}

/// The longest title the picture shows, in characters.
pub(crate) const PICTURE_CHARS: usize = 40;

/// The picture's text for a tab's title: control characters out, runs of
/// white space as one space, at most [`PICTURE_CHARS`] characters (cut
/// with an ellipsis); "Tab" for a title with nothing to show.
pub(crate) fn picture_text(title: &str) -> String {
    let mut words = String::new();
    for w in title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
    {
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(w);
    }
    if words.is_empty() {
        return "Tab".to_owned();
    }
    if words.chars().count() <= PICTURE_CHARS {
        return words;
    }
    let mut cut: String = words.chars().take(PICTURE_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('\u{2026}');
    cut
}

/// Logical pixels.
fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

/// Where the picture's top left corner goes for the pointer at screen
/// point (`x`, `y`) on a monitor of `scale`: below and to the right of
/// the pointer, clear of its tip, so the window under the tip is never
/// the picture.
pub(crate) fn picture_origin(x: i32, y: i32, scale: f32) -> (i32, i32) {
    (x + px(14.0, scale), y + px(18.0, scale))
}

/// The picture's size for text `text_w` by `text_h` pixels on a monitor
/// of `scale`: the text with room around it.
pub(crate) fn picture_size(text_w: i32, text_h: i32, scale: f32) -> (i32, i32) {
    (
        text_w.max(0) + 2 * px(12.0, scale),
        text_h.max(0) + 2 * px(6.0, scale),
    )
}

/// Where a window made of a tab dropped outside every window goes: its
/// top left corner a little above and to the left of the drop point, so
/// the new window's strip is under the pointer.
pub(crate) fn new_window_origin(x: i32, y: i32, scale: f32) -> (i32, i32) {
    (x - px(60.0, scale), y - px(16.0, scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    type T = Tracker<u8>;

    #[test]
    fn moving_between_windows_tells_the_one_left_before_the_one_entered() {
        // Broken, a window would keep its insertion mark after the pointer
        // went on to another window, or hear of the drag twice.
        let mut t = T::default();
        assert_eq!(
            t.moved(Some((1, 5.0, 6.0))),
            [Step::Over {
                window: 1,
                x: 5.0,
                y: 6.0
            }]
        );
        assert_eq!(
            t.moved(Some((1, 7.0, 6.0))),
            [Step::Over {
                window: 1,
                x: 7.0,
                y: 6.0
            }]
        );
        assert_eq!(
            t.moved(Some((2, 1.0, 2.0))),
            [
                Step::Left(1),
                Step::Over {
                    window: 2,
                    x: 1.0,
                    y: 2.0
                }
            ]
        );
        assert_eq!(t.moved(None), [Step::Left(2)]);
        assert_eq!(t.moved(None), []);
        assert_eq!(t.over(), None);
    }

    #[test]
    fn a_release_over_a_window_takes_its_mark_away_then_drops_onto_it() {
        // Broken, the window dropped on would keep the mark after the tab
        // arrived, or the drop would be reported as outside.
        let mut t = T::default();
        t.moved(Some((2, 1.0, 2.0)));
        assert_eq!(
            t.released(Some((2, 3.0, 4.0))),
            [
                Step::Left(2),
                Step::Onto {
                    window: 2,
                    x: 3.0,
                    y: 4.0
                }
            ]
        );
        assert!(t.ended());
        // Nothing after the end: no second drop.
        assert_eq!(t.released(Some((2, 3.0, 4.0))), []);
        assert_eq!(t.cancelled(), []);
        assert_eq!(t.moved(Some((1, 0.0, 0.0))), []);
    }

    #[test]
    fn a_release_on_a_window_never_entered_still_drops_onto_it() {
        // Broken, a quick release whose last move was not seen over the
        // window would make the tab a new window instead.
        let mut t = T::default();
        assert_eq!(
            t.released(Some((3, 1.0, 1.0))),
            [Step::Onto {
                window: 3,
                x: 1.0,
                y: 1.0
            }]
        );
    }

    #[test]
    fn a_release_outside_and_a_cancel_say_so_after_the_mark_goes() {
        // Broken, a tab released outside every window would not become a
        // window of its own, or Escape would leave the mark behind.
        let mut t = T::default();
        t.moved(Some((1, 1.0, 1.0)));
        assert_eq!(t.released(None), [Step::Left(1), Step::Outside]);
        let mut t = T::default();
        t.moved(Some((1, 1.0, 1.0)));
        assert_eq!(t.cancelled(), [Step::Left(1), Step::Cancelled]);
        let mut t = T::default();
        assert_eq!(t.cancelled(), [Step::Cancelled]);
    }

    #[test]
    fn the_picture_shows_a_clean_short_title() {
        // Broken, a title with line breaks or escape characters from a
        // program would reach the picture, or a long one would run off it.
        assert_eq!(
            picture_text("  vim \u{1b}[31m\n main.rs "),
            "vim [31m main.rs"
        );
        assert_eq!(picture_text(""), "Tab");
        assert_eq!(picture_text("\u{7}\t "), "Tab");
        let long = "a".repeat(100);
        let cut = picture_text(&long);
        assert_eq!(cut.chars().count(), PICTURE_CHARS);
        assert!(cut.ends_with('\u{2026}'));
        let words = format!("{} b", "a".repeat(PICTURE_CHARS - 2));
        assert_eq!(words.chars().count(), PICTURE_CHARS);
        assert_eq!(picture_text(&words), words);
    }

    #[test]
    fn the_picture_stays_clear_of_the_pointer_at_every_scale() {
        // Broken, the picture would sit under the pointer's tip and the
        // window found under the pointer would be the picture itself.
        for scale in [1.0_f32, 1.5, 2.0] {
            let (x, y) = picture_origin(100, 200, scale);
            assert!(x > 100 && y > 200, "{scale}: {x},{y}");
            let (w, h) = picture_size(80, 16, scale);
            assert!(w > 80 && h > 16);
        }
        assert_eq!(picture_origin(0, 0, 2.0), (28, 36));
        assert_eq!(picture_size(-5, -5, 1.0), (24, 12));
    }

    #[test]
    fn a_window_made_outside_puts_its_strip_under_the_pointer() {
        // Broken, the new window would open far from where the tab was
        // dropped (or with the pointer outside it).
        let (x, y) = new_window_origin(500, 400, 1.0);
        assert!(x < 500 && y < 400);
        assert!(500 - x < 200 && 400 - y < 40);
        assert_eq!(new_window_origin(500, 400, 2.0), (380, 368));
    }
}
