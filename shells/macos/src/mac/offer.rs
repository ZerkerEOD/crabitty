//! A bar that offers something at the top of a window's terminal: a few
//! lines of plain text and up to three buttons, as the GTK shell's offer
//! bar. It never takes the keyboard (its buttons refuse to be the first
//! responder), so typing goes on while it shows.
//!
//! The question about the windows of an earlier run (`restore`) and the
//! offer of a project's layout file (`project`) are built with it. What
//! they say and what their buttons do is theirs; this module shows the
//! bar and calls a button's action from a fresh turn of the main queue,
//! because the action usually takes the bar away.

use std::rc::Rc;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

use super::controls::{self, MIN_X_MARGIN, MIN_Y_MARGIN, Tone};
use super::{look, window};
use crate::settings_layout::metrics::{CONTROL_HEIGHT, LINE};

/// What a button does: called with the key of the window that showed the
/// bar, when it is still open.
pub(crate) type Act = Rc<dyn Fn(Option<u64>)>;

/// Buttons one bar holds.
const MAX_BUTTONS: usize = 3;
/// The bar's widest width, in points.
const MAX_WIDTH: f64 = 560.0;
/// Space around and between the bar's parts.
const PAD: f64 = 12.0;
/// `NSViewMaxXMargin`: with `NSViewMinXMargin`, the bar stays centred.
const MAX_X_MARGIN: usize = 4;

/// A bar on screen.
pub(crate) struct Bar {
    key: u64,
    view: Retained<AnyObject>,
    tags: Vec<isize>,
}

impl Bar {
    /// Shows `lines` (the first is the title) and `buttons` over the
    /// terminal of window `key`. `None` when the window is gone.
    pub(crate) fn show(key: u64, lines: &[String], buttons: Vec<(String, Act)>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let c = window::cell(key)?;
        let holder = look::container(&c);
        let outer = controls::bounds(&holder);
        let width = (outer.size.width - 2.0 * PAD).clamp(120.0, MAX_WIDTH);
        let text_w = width - 2.0 * PAD;
        // The labels first, to know their heights.
        let labels: Vec<(Retained<AnyObject>, f64)> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| {
                let tone = if i == 0 { Tone::Heading } else { Tone::Plain };
                let l = controls::wrapping_label(line, tone);
                controls::set_frame(&l, controls::rect(0.0, 0.0, text_w, LINE));
                let h = controls::fitting_height(&l, text_w).max(LINE);
                (l, h)
            })
            .collect();
        let text_h: f64 = labels.iter().map(|(_, h)| h + 4.0).sum();
        let height = PAD + text_h + 6.0 + CONTROL_HEIGHT + PAD;
        let view = controls::flipped_view(mtm, width, height);
        let back = controls::panel(controls::rect(0.0, 0.0, width, height));
        controls::set_autoresizing(&back, controls::WIDTH_SIZABLE | controls::HEIGHT_SIZABLE);
        controls::add(&view, &back);
        let mut y = PAD;
        for (l, h) in &labels {
            controls::set_frame(l, controls::rect(PAD, y, text_w, *h));
            controls::add(&view, l);
            y += h + 4.0;
        }
        y += 6.0;
        let mut x = width - PAD;
        let mut tags = Vec::new();
        for (title, act) in buttons.into_iter().take(MAX_BUTTONS) {
            let b = controls::button(mtm, &title);
            let w = (controls::fitting_width(&b) + 24.0).max(80.0);
            x -= w;
            controls::set_frame(&b, controls::rect(x, y, w, CONTROL_HEIGHT));
            x -= 8.0;
            controls::refuse_focus(&b);
            controls::add(&view, &b);
            tags.push(controls::on_action(mtm, &b, move |_| {
                let act = Rc::clone(&act);
                controls::defer(move || {
                    act(window::cell(key).map(|c| c.key));
                });
            }));
        }
        // Centred near the top of a container that is not flipped: its
        // distance to the top stays as the window changes size.
        let frame = controls::rect(
            ((outer.size.width - width) / 2.0).max(0.0),
            (outer.size.height - height - 8.0).max(0.0),
            width,
            height,
        );
        controls::set_frame(&view, frame);
        controls::set_autoresizing(&view, MIN_X_MARGIN | MAX_X_MARGIN | MIN_Y_MARGIN);
        controls::add(&holder, &view);
        Some(Self { key, view, tags })
    }

    /// Whether the bar is over window `key`.
    pub(crate) fn is_in(&self, key: u64) -> bool {
        self.key == key
    }

    /// Takes the bar away.
    pub(crate) fn dismiss(self) {
        controls::forget(&self.tags);
        controls::remove(&self.view);
    }

    /// What the bar shows (tests): its lines, and each button as its
    /// title in brackets.
    pub(crate) fn shown(&self) -> Vec<String> {
        controls::texts_in(&self.view)
    }

    /// The bar's button titled `title` (tests).
    pub(crate) fn button(&self, title: &str) -> Option<Retained<AnyObject>> {
        controls::button_titled(&self.view, title)
    }

    /// The bar's text (tests).
    pub(crate) fn text(&self) -> Vec<String> {
        controls::subviews(&self.view)
            .iter()
            .filter(|v| controls::is_text_field(v))
            .map(|v| controls::text(v))
            .collect()
    }
}
