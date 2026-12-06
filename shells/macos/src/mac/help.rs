//! The help window (the Help menu's item, the action `open_help`): a
//! filter field above, the parts on the left (the key
//! sheet, then the short pages), the part on the right, and a Close
//! button that Escape presses. Laid out like the settings window
//! (`crate::settings_layout`), drawn from the core's `help::HelpModel`.
//!
//! One window per process, built the first time it is opened, never at
//! start-up; closing it hides it, and `open_help` brings it forward at
//! the part asked for (`help::HelpWindow`). The model is read again each
//! time the window is filled, so a key changed in Settings shows changed.
//! Typing in the filter field shows the key sheet narrowed.

use std::cell::RefCell;

use crabitty_core::help::{self, Block, HelpModel, HelpWindow, KeySection, Opened};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, msg_send};

use super::controls::{self, HEIGHT_SIZABLE, MIN_X_MARGIN, MIN_Y_MARGIN, Tone, WIDTH_SIZABLE};
use super::{app, sys};
use crate::settings_layout::{self as layout, Rect, metrics};

/// The Close button.
const CLOSE: &str = "Close";
/// The gap between the blocks of a part, points.
const GAP: f64 = 8.0;
/// The indent of a list item, points.
const INDENT: f64 = 14.0;

struct Help {
    window: Retained<AnyObject>,
    filter: Retained<AnyObject>,
    parts_doc: Retained<AnyObject>,
    part_buttons: Vec<Retained<AnyObject>>,
    part_tags: Vec<isize>,
    scroll: Retained<AnyObject>,
    doc: Retained<AnyObject>,
    close: Retained<AnyObject>,
    model: HelpModel,
    state: HelpWindow,
    /// The lines of the key sheet drawn last: what, and the keys.
    drawn: Vec<(String, String)>,
}

thread_local! {
    static HELP: RefCell<Option<Help>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Help) -> R) -> Option<R> {
    HELP.with(|h| h.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The model of the configuration and plugins in force now.
fn model() -> HelpModel {
    app::with_app(|a| HelpModel::for_process(a.instance().process_state()))
        .unwrap_or_else(|| HelpModel::from_config(&crabitty_config::Config::default()))
}

/// Opens the window at `page` (a part name), or brings it forward there.
/// From a fresh turn of the main queue (`Host::open_help`).
pub(crate) fn open(page: Option<&str>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let model = model();
    let exists = HELP.with(|h| h.borrow().is_some());
    if !exists {
        build(mtm, model.clone());
    }
    let opened = with(|h| {
        // Closed by its close button since: it opens anew.
        if h.state.is_open() && !controls::is_visible(&h.window) {
            h.state.closed();
        }
        h.model = model;
        h.state.open(&h.model, page)
    });
    if opened == Some(Opened::New)
        && let Some(f) = with(|h| h.filter.clone())
    {
        controls::set_text(&f, "");
    }
    select_part();
    fill();
    if let Some(w) = with(|h| h.window.clone()) {
        controls::show(&w);
    }
}

fn build(mtm: MainThreadMarker, model: HelpModel) {
    let (w, h) = metrics::WINDOW;
    let title = format!("{} {}", crabitty_brand::PRODUCT_NAME, help::WINDOW_TITLE);
    let window = controls::window(mtm, &title, w, h);
    let root = controls::flipped_view(mtm, w, h);
    controls::set_content_view(&window, &root);
    let f = layout::frame(w, h);

    let filter = controls::search_field(help::FILTER_PLACEHOLDER);
    place(&filter, f.search, WIDTH_SIZABLE);
    controls::add(&root, &filter);
    controls::on_action(mtm, &filter, |sender| {
        let text = controls::text(sender);
        controls::defer(move || filtered(&text));
    });

    let parts_doc = controls::flipped_view(mtm, f.pages[2], f.pages[3]);
    let parts_scroll = controls::scroll_view(rect(f.pages), &parts_doc);
    controls::set_autoresizing(&parts_scroll, HEIGHT_SIZABLE);
    controls::add(&root, &parts_scroll);

    let doc = controls::flipped_view(mtm, f.panel[2], f.panel[3]);
    controls::set_autoresizing(&doc, WIDTH_SIZABLE);
    let scroll = controls::scroll_view(rect(f.panel), &doc);
    controls::set_autoresizing(&scroll, WIDTH_SIZABLE | HEIGHT_SIZABLE);
    controls::add(&root, &scroll);

    let close = controls::button(mtm, CLOSE);
    place(&close, f.open_file, MIN_X_MARGIN | MIN_Y_MARGIN);
    controls::add(&root, &close);
    // SAFETY: NSButton.h `keyEquivalent` is a copied NSString property;
    // the Escape character makes Escape press the button (AppKit's rule
    // for a window's cancel button).
    unsafe {
        let _: () = msg_send![&*close, setKeyEquivalent: &*sys::ns_string("\u{1b}")];
    }
    controls::on_action(mtm, &close, |_| controls::defer(close_window));

    HELP.with(|h| {
        *h.borrow_mut() = Some(Help {
            window,
            filter,
            parts_doc,
            part_buttons: Vec::new(),
            part_tags: Vec::new(),
            scroll,
            doc,
            close,
            model,
            state: HelpWindow::default(),
            drawn: Vec::new(),
        });
    });
    part_buttons(mtm);
}

/// Hides the window; it keeps the part it showed for the next time.
fn close_window() {
    if let Some(w) = with(|h| {
        h.state.closed();
        h.window.clone()
    }) {
        sys::close(&w);
    }
}

/// Sets a view's frame and how it follows the window's size.
fn place(view: &AnyObject, r: Rect, mask: usize) {
    controls::set_frame(view, rect(r));
    controls::set_autoresizing(view, mask);
}

fn rect(r: Rect) -> objc2_foundation::NSRect {
    controls::rect(r[0], r[1], r[2], r[3])
}

/// Makes the part buttons on the left.
fn part_buttons(mtm: MainThreadMarker) {
    let Some((doc, titles, old)) = with(|h| {
        let old = std::mem::take(&mut h.part_tags);
        h.part_buttons.clear();
        let titles: Vec<String> = h.model.parts().iter().map(|p| p.title.to_owned()).collect();
        (h.parts_doc.clone(), titles, old)
    }) else {
        return;
    };
    controls::forget(&old);
    controls::clear(&doc);
    let width = controls::frame(&doc).size.width;
    let mut buttons = Vec::with_capacity(titles.len());
    let mut tags = Vec::with_capacity(titles.len());
    for (i, t) in titles.iter().enumerate() {
        let b = controls::toggle_button(mtm, t);
        place(&b, layout::page_button(i, width), WIDTH_SIZABLE);
        controls::add(&doc, &b);
        tags.push(controls::on_action(mtm, &b, move |_| {
            controls::defer(move || choose(i));
        }));
        buttons.push(b);
    }
    controls::set_frame(
        &doc,
        controls::rect(0.0, 0.0, width, layout::pages_height(titles.len())),
    );
    with(|h| {
        h.part_buttons = buttons;
        h.part_tags = tags;
    });
}

/// Marks the button of the part shown.
fn select_part() {
    with(|h| {
        let part = h.state.part();
        for (i, b) in h.part_buttons.iter().enumerate() {
            controls::set_on(b, i == part);
        }
    });
}

fn choose(i: usize) {
    with(|h| h.state.choose(i));
    select_part();
    fill();
}

/// The filter changed: the key sheet, narrowed.
fn filtered(text: &str) {
    with(|h| {
        h.state.set_filter(text);
        if !text.trim().is_empty() {
            h.state.choose(0);
        }
    });
    select_part();
    fill();
}

/// One thing to draw in the panel, top to bottom.
enum Piece {
    /// A heading.
    Heading(String),
    /// Wrapped text, `indent` points in, in `tone`.
    Text(String, f64, Tone),
    /// A line of the key sheet: what, and the keys.
    Keys(String, String),
}

fn key_pieces(sections: &[KeySection]) -> Vec<Piece> {
    let mut out = vec![Piece::Text(help::KEYS_INTRO.to_owned(), 0.0, Tone::Hint)];
    if sections.is_empty() {
        out.push(Piece::Text(help::NO_MATCH.to_owned(), 0.0, Tone::Plain));
        return out;
    }
    for s in sections {
        out.push(Piece::Heading(s.title.clone()));
        if let Some(n) = &s.note {
            out.push(Piece::Text(n.clone(), 0.0, Tone::Hint));
        }
        for l in &s.lines {
            out.push(Piece::Keys(l.title.clone(), l.keys_text()));
        }
    }
    out
}

fn page_pieces(blocks: &[Block]) -> Vec<Piece> {
    blocks
        .iter()
        .map(|b| match b {
            Block::Heading(_) => Piece::Heading(b.plain()),
            Block::Paragraph(_) => Piece::Text(b.plain(), 0.0, Tone::Plain),
            Block::Item(_) => Piece::Text(format!("\u{2022} {}", b.plain()), INDENT, Tone::Plain),
        })
        .collect()
}

/// Draws the part shown, from the top, with the model read again.
fn fill() {
    let fresh = model();
    let Some((doc, scroll, pieces)) = with(|h| {
        h.model = fresh;
        let name = h.state.part_name(&h.model);
        let pieces = if name == help::KEYS {
            key_pieces(&h.model.filtered(h.state.filter()))
        } else {
            h.model
                .page(name)
                .map(|p| page_pieces(&p.blocks))
                .unwrap_or_default()
        };
        (h.doc.clone(), h.scroll.clone(), pieces)
    }) else {
        return;
    };
    let drawn: Vec<(String, String)> = pieces
        .iter()
        .filter_map(|p| match p {
            Piece::Keys(what, keys) => Some((what.clone(), keys.clone())),
            _ => None,
        })
        .collect();
    with(|h| h.drawn = drawn);
    controls::clear(&doc);
    let (width, height) = controls::scroll_content_size(&scroll);
    let inner = (width - 2.0 * metrics::MARGIN).max(80.0);
    let keys_x = (inner * 0.6).floor();
    let mut y = metrics::MARGIN;
    for p in pieces {
        match p {
            Piece::Heading(t) => {
                y += GAP;
                let l = controls::label(&t, Tone::Heading);
                controls::set_frame(&l, controls::rect(metrics::MARGIN, y, inner, metrics::LINE));
                controls::add(&doc, &l);
                y += metrics::LINE + GAP / 2.0;
            }
            Piece::Text(t, indent, tone) => {
                let l = controls::wrapping_label(&t, tone);
                let w = inner - indent;
                let h = controls::fitting_height(&l, w).max(metrics::LINE);
                controls::set_frame(&l, controls::rect(metrics::MARGIN + indent, y, w, h));
                controls::add(&doc, &l);
                y += h + GAP;
            }
            Piece::Keys(what, keys) => {
                let a = controls::wrapping_label(&what, Tone::Plain);
                let b = controls::wrapping_label(&keys, Tone::Heading);
                let wa = keys_x - GAP;
                let wb = inner - keys_x;
                let ha = controls::fitting_height(&a, wa).max(metrics::LINE);
                let hb = controls::fitting_height(&b, wb).max(metrics::LINE);
                controls::set_frame(&a, controls::rect(metrics::MARGIN, y, wa, ha));
                controls::set_frame(&b, controls::rect(metrics::MARGIN + keys_x, y, wb, hb));
                controls::add(&doc, &a);
                controls::add(&doc, &b);
                y += ha.max(hb) + 4.0;
            }
        }
    }
    controls::set_frame(
        &doc,
        controls::rect(0.0, 0.0, width, (y + metrics::MARGIN).max(height)),
    );
    controls::scroll_to_top(&scroll);
}

/// What the help window shows (tests): whether it is on screen, the
/// titles its part buttons show, the name of the part shown, the lines of
/// the key sheet drawn last (what, and the keys), the filter field's text
/// and the window's number. `None` before it was first opened.
pub(crate) fn facts() -> Option<super::testing_windows::HelpFacts> {
    with(|h| super::testing_windows::HelpFacts {
        open: controls::is_visible(&h.window),
        parts: h.part_buttons.iter().map(|b| controls::title(b)).collect(),
        part: h.state.part_name(&h.model).to_owned(),
        key_lines: h.drawn.clone(),
        filter: controls::text(&h.filter),
        number: sys::window_number(&h.window),
    })
}

/// The help window, once it was built (tests).
pub(crate) fn window() -> Option<Retained<AnyObject>> {
    with(|h| h.window.clone())
}

/// Types `text` into the filter field (tests): the field's text is set and
/// it sends its action, as it does while a person types.
pub(crate) fn type_filter(text: &str) {
    if let Some(f) = with(|h| h.filter.clone()) {
        controls::set_text(&f, text);
        controls::send_action(&f);
    }
}

/// Clicks the Close button (tests).
pub(crate) fn click_close() {
    if let Some(b) = with(|h| h.close.clone()) {
        controls::click(&b);
    }
}
