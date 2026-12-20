//! A tab dragged out of its strip, between the windows of this process: a
//! dragging session of AppKit (Apple, "NSDraggingSession", "NSDraggingSource",
//! "NSDraggingDestination").
//!
//! The core asks for the drag (`Host::begin_tab_drag`) while the window
//! handles a mouse event; the session begins outside that window's borrow,
//! from the view, for that event, with one item of a private pasteboard
//! type that holds only a token this process made for this drag
//! (`crate::drag`). Every terminal view takes that type besides files and
//! text. While the drag is over a view, the view tells its window where
//! (`tab_drag_over`), which answers whether a drop there would be taken
//! (a move, or nothing); leaving tells it to take its mark away
//! (`tab_drag_left`); a drop asks it where the tab would go
//! (`tab_drop_index`). When the session ends, the window the drag began in
//! is told once how (`tab_drag_ended`): onto the window that took the drop;
//! outside every window when it was released elsewhere; cancelled on
//! Escape or when a window of this process did not take it.
//!
//! A drag whose token is not the one of the drag this process runs now is
//! refused: another process of this program (AppKit names no source for
//! it), or anything else that carries the type.
//!
//! None of these functions holds a window's state across a call into
//! AppKit: each borrows one window at a time through `window`.

use std::cell::{Cell, RefCell};

use crabitty_core::TabDrag;
use crabitty_core::layout::WindowId;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::NSPoint;

use super::sys;
use super::window::{self, WinCell};
use crate::drag::{self, Ended, OP_COPY, OP_MOVE, OP_NONE};
use crate::geometry;

/// The drag this process runs.
#[derive(Debug)]
struct Drag {
    /// Its token, the only content of its pasteboard item.
    token: String,
    /// The window it began in.
    source: u64,
    /// The window it is over, which shows where a drop would go.
    over: Option<u64>,
    /// The window that took the drop, and the place among its tabs.
    dropped: Option<(WindowId, Option<usize>)>,
}

thread_local! {
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
    /// The mouse event a window handles now, and the window's key: a drag
    /// begins for it.
    static EVENT: RefCell<Option<(u64, Retained<AnyObject>)>> = const { RefCell::new(None) };
    static SERIAL: Cell<u64> = const { Cell::new(0) };
    static PROCESS: Cell<u64> = const { Cell::new(0) };
    /// Tests: a drag begins without AppKit's session.
    static SCRIPTED: Cell<bool> = const { Cell::new(false) };
    /// Tests: the drags begun, as (window key, the picture's title).
    static BEGUN: RefCell<Vec<(u64, String)>> = const { RefCell::new(Vec::new()) };
}

/// A number of this process, random for each run (part of the token).
fn process_number() -> u64 {
    PROCESS.with(|n| {
        if n.get() == 0 {
            use std::hash::{BuildHasher, Hasher};
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u32(std::process::id());
            n.set(h.finish() | 1);
        }
        n.get()
    })
}

/// Runs `f`, the handling of the mouse `event` of window `key`, with the
/// event kept for a drag that begins in it.
pub(crate) fn holding_event<R>(key: u64, event: &AnyObject, f: impl FnOnce() -> R) -> R {
    // SAFETY: `event` is a live NSEvent that AppKit passed to the view for
    // this call; retaining it keeps it alive while it is kept here.
    let kept = unsafe { Retained::retain(std::ptr::from_ref(event).cast_mut()) };
    let before = EVENT.with(|x| x.replace(kept.map(|e| (key, e))));
    let r = f();
    EVENT.with(|x| *x.borrow_mut() = before);
    r
}

/// Whether window `key` may begin a tab drag now: no drag runs, and the
/// window handles a mouse event (or a test drives the drags).
pub(crate) fn can_begin(key: u64) -> bool {
    if DRAG.with(|d| d.borrow().is_some()) {
        return false;
    }
    scripted() || EVENT.with(|e| e.borrow().as_ref().is_some_and(|(k, _)| *k == key))
}

/// Begins the drag of `drag` from window `c`, outside its state's borrow
/// (`scale`: its backing scale). Returns whether it runs; when not, the
/// caller tells the core it was cancelled.
pub(crate) fn begin(c: &WinCell, drag: &TabDrag, scale: f64) -> bool {
    if DRAG.with(|d| d.borrow().is_some()) {
        return false;
    }
    let serial = SERIAL.with(|s| {
        let v = s.get().wrapping_add(1);
        s.set(v);
        v
    });
    let token = drag::token(process_number(), serial, c.key);
    let title = drag::image_title(&drag.title);
    // Kept before AppKit begins: a view may ask about the drag at once.
    DRAG.with(|d| {
        *d.borrow_mut() = Some(Drag {
            token: token.clone(),
            source: c.key,
            over: None,
            dropped: None,
        });
    });
    if scripted() {
        BEGUN.with(|b| b.borrow_mut().push((c.key, title)));
        return true;
    }
    let event = EVENT.with(|e| {
        e.borrow()
            .as_ref()
            .filter(|(k, _)| *k == c.key)
            .map(|(_, e)| e.clone())
    });
    let at = (
        geometry::points(drag.x, scale),
        geometry::points(drag.y, scale),
    );
    let began = event.is_some_and(|e| {
        sys::begin_tab_drag(&c.view, &e, &drag::pasteboard_type(), &token, &title, at)
    });
    if !began {
        DRAG.with(|d| *d.borrow_mut() = None);
    }
    began
}

// ------------------------------------------------------ the destination

/// `draggingEntered:` and `draggingUpdated:` of window `key`'s view: the
/// operation AppKit is answered with (a copy for files and text).
pub(crate) fn dragging_at(key: u64, view: &AnyObject, info: &AnyObject) -> usize {
    match sys::tab_drag_payload(info) {
        None => OP_COPY,
        Some((ours, token)) => {
            let (x, y) = sys::dragging_location(view, info);
            over(key, ours, &token, x, y)
        }
    }
}

/// `draggingExited:` of window `key`'s view.
pub(crate) fn dragging_exited(key: u64, info: Option<&AnyObject>) {
    if let Some((ours, token)) = info.and_then(sys::tab_drag_payload) {
        exited(key, ours, &token);
    }
}

/// `performDragOperation:` of window `key`'s view for a tab drag:
/// `Some(taken)`; `None` for a drag of files or text.
pub(crate) fn perform(key: u64, view: &AnyObject, info: &AnyObject) -> Option<bool> {
    let (ours, token) = sys::tab_drag_payload(info)?;
    let (x, y) = sys::dragging_location(view, info);
    Some(dropped(key, ours, &token, x, y))
}

/// Whether a drag with `token` (`ours`: from this process) is the one this
/// process runs now.
fn accepted(ours: bool, token: &str) -> bool {
    ours && DRAG.with(|d| drag::token_matches(d.borrow().as_ref().map(|d| d.token.as_str()), token))
}

/// The drag is over window `key` at (`x`, `y`) points of its view.
pub(crate) fn over(key: u64, ours: bool, token: &str, x: f64, y: f64) -> usize {
    if !accepted(ours, token) {
        return OP_NONE;
    }
    let before = DRAG.with(|d| d.borrow_mut().as_mut().and_then(|d| d.over.replace(key)));
    // It came straight from another window without leaving it first.
    if let Some(b) = before
        && b != key
    {
        window::tab_drag_left(b);
    }
    if window::tab_drag_over(key, x, y) {
        OP_MOVE
    } else {
        OP_NONE
    }
}

/// The drag left window `key`.
pub(crate) fn exited(key: u64, ours: bool, token: &str) {
    if !accepted(ours, token) {
        return;
    }
    let was_over = DRAG.with(|d| {
        d.borrow_mut().as_mut().is_some_and(|d| {
            let here = d.over == Some(key);
            if here {
                d.over = None;
            }
            here
        })
    });
    if was_over {
        window::tab_drag_left(key);
    }
}

/// The drag was dropped on window `key` at (`x`, `y`) points: kept for the
/// end of the session. Whether the window took it.
pub(crate) fn dropped(key: u64, ours: bool, token: &str, x: f64, y: f64) -> bool {
    if !accepted(ours, token) {
        return false;
    }
    let before = DRAG.with(|d| d.borrow_mut().as_mut().and_then(|d| d.over.take()));
    if let Some(b) = before
        && b != key
    {
        window::tab_drag_left(b);
    }
    let Some(at) = window::tab_drop(key, x, y) else {
        return false;
    };
    DRAG.with(|d| {
        if let Some(d) = d.borrow_mut().as_mut() {
            d.dropped = Some(at);
        }
    });
    true
}

// ----------------------------------------------------------- the source

/// `draggingSession:sourceOperationMaskForDraggingContext:`.
pub(crate) fn source_operations(context: isize) -> usize {
    drag::source_operations(context)
}

/// `draggingSession:endedAtPoint:operation:` (`point` on the screen).
pub(crate) fn session_ended(point: NSPoint, operation: usize) {
    finish(Ended {
        dropped: None,
        operation,
        escape: sys::escape_now(),
        button_held: sys::left_button_held(),
        over_own_window: sys::own_window_at(point),
    });
}

/// The drag ended as `e` says (its drop is the one kept): the mark goes
/// from the window that shows it, and the window the drag began in is
/// told how, from a fresh turn of the main queue (not inside AppKit's end
/// of the session).
fn finish(mut e: Ended) {
    let Some(d) = DRAG.with(|x| x.borrow_mut().take()) else {
        return;
    };
    e.dropped = d.dropped;
    if let Some(k) = d.over {
        window::tab_drag_left(k);
    }
    let end = drag::ending(e);
    let source = d.source;
    super::controls::defer(move || window::tab_drag_ended(source, end));
}

// ---------------------------------------------------------------- tests

fn scripted() -> bool {
    super::testing::active() && SCRIPTED.with(Cell::get)
}

/// Tests: drags begin without AppKit's session (`on`): a test cannot post
/// the mouse events a session tracks. Everything after the begin is the
/// same.
pub(crate) fn script(on: bool) {
    SCRIPTED.with(|s| s.set(on));
}

/// Tests: the drags begun so far (window key, the picture's title).
pub(crate) fn begun() -> Vec<(u64, String)> {
    BEGUN.with(|b| b.borrow().clone())
}

/// Tests: the token of the drag that runs now.
pub(crate) fn token_now() -> Option<String> {
    DRAG.with(|d| d.borrow().as_ref().map(|d| d.token.clone()))
}

/// Tests: the session ends with `operation`, on Escape or not, outside
/// every window or over one of this process.
pub(crate) fn end_as(operation: usize, escape: bool, outside: bool) {
    finish(Ended {
        dropped: None,
        operation,
        escape,
        button_held: false,
        over_own_window: !outside,
    });
}
