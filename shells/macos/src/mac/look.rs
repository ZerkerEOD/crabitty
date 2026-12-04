//! Glass and see-through terminal windows (`crate::appearance` decides).
//!
//! A window starts opaque with the terminal's view as its content view.
//! When something has to sit beside that view (the blur behind it, the
//! bar over it), the content view becomes a plain container holding the
//! terminal's view, which follows the container's size; the container is
//! kept from then on. The blur is an `NSVisualEffectView` in the container
//! below the terminal's view.
//!
//! [`apply`] runs after a window is made and after every configuration
//! reload, from the process, never inside a window's borrow: moving the
//! view makes AppKit call the view's focus methods, which borrow it.

use std::cell::RefCell;
use std::collections::BTreeMap;

use crabitty_core::apply;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

use super::controls::{self, HEIGHT_SIZABLE, WIDTH_SIZABLE};
use super::window::{self, WinCell};
use crate::appearance::Applied;

thread_local! {
    /// What each window shows now (absent: opaque).
    static APPLIED: RefCell<BTreeMap<u64, Applied>> = const { RefCell::new(BTreeMap::new()) };
}

/// The container that holds window `c`'s terminal view, made now when the
/// terminal's view is still the content view.
pub(crate) fn container(c: &WinCell) -> Retained<AnyObject> {
    let content = controls::content_view(&c.window);
    let view: &AnyObject = &c.view;
    if !std::ptr::eq(&*content, view) {
        return content;
    }
    let frame = controls::frame(view);
    let holder = controls::plain_view(frame.size.width, frame.size.height);
    controls::set_content_view(&c.window, &holder);
    controls::set_frame(view, controls::bounds(&holder));
    controls::set_autoresizing(view, WIDTH_SIZABLE | HEIGHT_SIZABLE);
    controls::add(&holder, view);
    controls::focus(&c.window, Some(view));
    holder
}

/// The blur view of window `c`, when it has one.
fn backdrop(c: &WinCell) -> Option<Retained<AnyObject>> {
    let content = controls::content_view(&c.window);
    controls::subviews(&content)
        .into_iter()
        .find(|v| controls::is_backdrop(v))
}

/// Shows window `key` as its configuration asks: see-through or opaque,
/// blurred or not, and tells the core whether it draws glass.
pub(crate) fn apply(key: u64) {
    let Some(c) = window::cell(key) else { return };
    let Some(look) = window::with_shell(key, |s| {
        s.terminal().map(|t| apply::window_look(&t.config().window))
    })
    .flatten() else {
        return;
    };
    let want = Applied::wanted(look);
    let before = APPLIED.with(|a| a.borrow().get(&key).copied().unwrap_or(Applied::OPAQUE));
    let shown = if want.translucent == before.translucent {
        Applied {
            translucent: before.translucent,
            blur: before.translucent && want.blur,
        }
    } else {
        let surface =
            window::with_shell(key, |s| s.set_translucent(want.translucent)).unwrap_or(false);
        let shown = want.given(surface);
        controls::set_window_opaque(&c.window, !shown.translucent);
        shown
    };
    // The core draws glass only on a see-through window.
    let glass = look.glass && shown.translucent;
    window::with_shell(key, |s| {
        s.with_terminal(|t, h| {
            if t.glass() != glass {
                t.set_glass(h, glass);
            }
        });
    });
    match (shown.blur, backdrop(&c)) {
        (true, None) => {
            let holder = container(&c);
            let fx = controls::backdrop_view(controls::bounds(&holder));
            controls::add_below(&holder, &fx, &c.view);
        }
        (false, Some(fx)) => controls::remove(&fx),
        _ => {}
    }
    APPLIED.with(|a| {
        let mut a = a.borrow_mut();
        if shown == Applied::OPAQUE {
            a.remove(&key);
        } else {
            a.insert(key, shown);
        }
    });
    window::redraw(key);
}

/// What window `key` shows now (tests).
pub(crate) fn shown(key: u64) -> Applied {
    APPLIED.with(|a| a.borrow().get(&key).copied().unwrap_or(Applied::OPAQUE))
}
