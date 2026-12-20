//! A tab dragged out of its strip, between the windows of this process,
//! with GTK's drag and drop (the only way a window may follow a drag
//! between windows on Wayland).
//!
//! The core asks for the drag once the pointer leaves the strip with the
//! button held ([`begin`], from `Host::begin_tab_drag`). The drag starts
//! with `gdk_drag_begin` on the window's surface, with the device of the
//! press that is still held: the drawing area is ours to draw and has no
//! widget per tab, and the core, not a drag gesture of GTK's, decides when
//! a drag begins. The content is a [`glib::BoxedAnyObject`] around a
//! [`Token`] (a serial and the window the drag began in): a value that
//! only lives in this process and that no other program can read or
//! offer, so a drag between two processes of the terminal is never
//! offered. Every window's area takes that type ([`accept_drops`]); a
//! drop whose token is not the drag this process has under way is refused.
//!
//! How a drag ends, as GDK reports it:
//!
//! - **A drop on one of our windows**: that window's `GtkDropTarget`
//!   emits `drop` ([`dropped`]): the window that began the drag hears
//!   `Onto` that window. The source's `GdkDrag` then emits
//!   `drop-performed` and `dnd-finished`; nothing more is reported. The
//!   same on X11 and Wayland.
//! - **Released where nothing takes it** (the desktop, another program, a
//!   window of ours that answered "nothing"): the source's `GdkDrag`
//!   emits `cancel`. On X11 GDK's drag holds the pointer grab and sees the
//!   release itself: the reason is `NO_TARGET`. On Wayland the compositor
//!   ends the drag and tells the source only that it was cancelled (the
//!   protocol's `cancelled` event has no reason), and GDK's documentation
//!   does not say which reason it reports then; this module reads
//!   `NO_TARGET` and `ERROR` the same way: `Outside`, unless the drag was
//!   last over one of our windows, which means a window that refused it:
//!   then `Cancelled` (a window that refused a tab never becomes the
//!   reason a new window opens).
//! - **Escape**: on X11 GDK's drag holds the keyboard grab and cancels
//!   with `USER_CANCELLED`: `Cancelled`. On Wayland the compositor has the
//!   keyboard during a drag where it offers cancelling by Escape, and the
//!   source hears only `cancel` as above: over one of our windows that is
//!   `Cancelled`; outside every window it cannot be told from a release
//!   there and is `Outside`. Where the compositor leaves the keyboard with
//!   our window instead, our window sees Escape ([`escape`]): the drag is
//!   then marked cancelled, a later drop is refused, and its end is
//!   `Cancelled` whatever GDK says.
//!
//! Nothing here holds one window's state while it calls into another: a
//! drop handled by the target reaches the source from the idle queue.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use crabitty_core::layout::WindowId;
use crabitty_core::{TabDrag, TabDragEnd};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::window::Shell;

/// Where the picture under the pointer is held, from its top left corner
/// (logical pixels): the pointer stands near the start of the title.
const HOTSPOT: (i32, i32) = (12, 10);

/// What a drag of a tab carries: nothing but numbers this process made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    /// This process's count of tab drags.
    serial: u64,
    /// The window the drag began in.
    source: WindowId,
}

/// The drag under way.
struct Active {
    token: Token,
    /// GTK's drag; `None` for a smoke test's stand-in ([`State::fake`]).
    drag: Option<gdk::Drag>,
    /// Its end was given to the window it began in.
    ended: bool,
    /// The window of ours it is over now, and whether that window said it
    /// would take it.
    over: Option<(WindowId, bool)>,
    /// Escape was pressed in one of our windows during the drag.
    escaped: bool,
}

/// The process's tab drag (`App::tab_drag`).
#[derive(Default)]
pub(crate) struct State {
    active: RefCell<Option<Active>>,
    serial: Cell<u64>,
    /// Smoke tests: a drag begins without GTK's drag (a hidden display has
    /// no pointer to drag with); the handlers GTK would call then work on
    /// it as on a real one, through [`State::token_value`] and
    /// [`fake_cancel`].
    pub(crate) fake: Cell<bool>,
}

impl State {
    /// The window the drag under way began in, while its end is not given.
    fn source(&self) -> Option<WindowId> {
        self.active
            .borrow()
            .as_ref()
            .filter(|a| !a.ended)
            .map(|a| a.token.source)
    }

    /// The content of the drag under way, as a drop hands it to a window
    /// (smoke tests).
    pub(crate) fn token_value(&self) -> Option<glib::Value> {
        let token = self.active.borrow().as_ref()?.token;
        Some(glib::BoxedAnyObject::new(token).to_value())
    }
}

/// `Host::begin_tab_drag` for `shell`, the window the drag begins in (its
/// state is borrowed: only GTK is called here). `false` when GTK starts
/// no drag (no press under way, no surface): the core then goes on
/// reordering.
pub(crate) fn begin(shell: &Rc<Shell>, tab: &TabDrag) -> bool {
    let (Some(app), Some(source)) = (shell.app(), shell.window_id()) else {
        return false;
    };
    // An earlier drag whose end never came: it is over.
    abandon(&app);
    let serial = app.tab_drag.serial.get().wrapping_add(1);
    app.tab_drag.serial.set(serial);
    let token = Token { serial, source };
    if app.tab_drag.fake.get() {
        shell.record(|| format!("begin_tab_drag {}", tab.title));
        *app.tab_drag.active.borrow_mut() = Some(Active {
            token,
            drag: None,
            ended: false,
            over: None,
            escaped: false,
        });
        return true;
    }
    let (Some(surface), Some((device, press))) = (shell.window.surface(), shell.drag_start())
    else {
        return false;
    };
    let content = gdk::ContentProvider::for_value(&glib::BoxedAnyObject::new(token).to_value());
    // Where the drag began, from where the pointer is now.
    let k = shell.scale_now().max(f64::MIN_POSITIVE);
    let (dx, dy) = (press.0 - tab.x / k, press.1 - tab.y / k);
    let Some(drag) = gdk::Drag::begin(&surface, &device, &content, gdk::DragAction::MOVE, dx, dy)
    else {
        return false;
    };
    picture(&app, &drag, &tab.title);
    let weak: Weak<App> = Rc::downgrade(&app);
    drag.connect_cancel(move |_, reason| {
        if let Some(app) = weak.upgrade() {
            cancelled(&app, serial, reason);
        }
    });
    let weak: Weak<App> = Rc::downgrade(&app);
    drag.connect_dnd_finished(move |_| {
        if let Some(app) = weak.upgrade() {
            finished(&app, serial);
        }
    });
    *app.tab_drag.active.borrow_mut() = Some(Active {
        token,
        drag: Some(drag),
        ended: false,
        over: None,
        escaped: false,
    });
    // The press now belongs to the drag: the click gesture lets go of it.
    shell.reset_click();
    shell.record(|| format!("begin_tab_drag {}", tab.title));
    true
}

/// The picture that follows the pointer: the tab's title (the core cleaned
/// and cut it) on a small box in the theme's colours, as the bar that
/// offers something over a terminal is drawn. Without a title only the
/// pointer's own drag shape shows.
fn picture(app: &Rc<App>, drag: &gdk::Drag, title: &str) {
    if title.trim().is_empty() {
        return;
    }
    super::window_style::ensure_for(app);
    let pill = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    pill.add_css_class(super::window_style::OFFER_CLASS);
    // Plain text: a label of ours reads no markup.
    let label = gtk4::Label::new(Some(title));
    label.set_single_line_mode(true);
    label.set_max_width_chars(40);
    label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    pill.append(&label);
    gtk4::DragIcon::for_drag(drag).set_child(Some(&pill));
    drag.set_hotspot(HOTSPOT.0, HOTSPOT.1);
}

/// Escape in one of our windows: a drag under way is cancelled (its drop
/// is refused and its end is `Cancelled`). Returns whether there was one,
/// and then the key goes no further.
pub(crate) fn escape(shell: &Rc<Shell>) -> bool {
    let Some(app) = shell.app() else {
        return false;
    };
    let mut slot = app.tab_drag.active.borrow_mut();
    match slot.as_mut() {
        Some(a) if !a.ended => {
            a.escaped = true;
            true
        }
        _ => false,
    }
}

/// Every window's area takes the drag of a tab of this process.
pub(crate) fn accept_drops(shell: &Rc<Shell>) {
    let target = gtk4::DropTarget::new(glib::BoxedAnyObject::static_type(), gdk::DragAction::MOVE);
    let weak = Rc::downgrade(shell);
    // The point `enter` carries is not the pointer's (on X11 it is the
    // window's origin; the place comes with the first motion).
    target.connect_enter(move |_, _, _| entered(&weak));
    let weak = Rc::downgrade(shell);
    target.connect_motion(move |_, x, y| over(&weak, x, y));
    let weak = Rc::downgrade(shell);
    target.connect_leave(move |_| {
        if let Some(s) = weak.upgrade() {
            left(&s);
        }
    });
    let weak = Rc::downgrade(shell);
    target.connect_drop(move |_, value, x, y| {
        weak.upgrade()
            .is_some_and(|s| dropped(&s, value, x, y).is_some())
    });
    // On the overlay: a bar laid over the terminal is part of the window
    // for a drop. The area fills the overlay, so the points are the
    // area's.
    shell.overlay.add_controller(target);
}

/// The drag came over `shell`, its place not known yet: nothing is marked
/// until the first motion says where it is, and the drag is answered as
/// one a window of this process may take (a window that cannot says so at
/// that motion, and a drop on it is told why).
pub(crate) fn entered(shell: &Weak<Shell>) -> gdk::DragAction {
    let none = gdk::DragAction::empty();
    let Some(s) = shell.upgrade() else {
        return none;
    };
    let (Some(app), Some(id)) = (s.app(), s.window_id()) else {
        return none;
    };
    if app.tab_drag.source().is_none() {
        return none;
    }
    let mut slot = app.tab_drag.active.borrow_mut();
    let Some(a) = slot.as_mut() else {
        return none;
    };
    a.over = Some((id, true));
    if a.escaped {
        none
    } else {
        gdk::DragAction::MOVE
    }
}

/// The drag is over `shell` at (`x`, `y`), logical pixels: the window
/// marks where it would go and answers whether it takes it.
pub(crate) fn over(shell: &Weak<Shell>, x: f64, y: f64) -> gdk::DragAction {
    let none = gdk::DragAction::empty();
    let Some(s) = shell.upgrade() else {
        return none;
    };
    let (Some(app), Some(id)) = (s.app(), s.window_id()) else {
        return none;
    };
    // A drag this process did not start (nothing of ours under way).
    if app.tab_drag.source().is_none() {
        return none;
    }
    let k = s.scale_now();
    let asked = s.with_term(|t, host| t.tab_drag_over(host, x * k, y * k));
    let mut slot = app.tab_drag.active.borrow_mut();
    let Some(a) = slot.as_mut() else {
        return none;
    };
    // The window is busy in a callback of its own: its last answer.
    let taken = asked.unwrap_or_else(|| a.over.is_some_and(|(w, t)| w == id && t));
    a.over = Some((id, taken));
    if taken && !a.escaped {
        gdk::DragAction::MOVE
    } else {
        none
    }
}

/// The drag left `shell`: its mark goes.
pub(crate) fn left(shell: &Rc<Shell>) {
    if let (Some(app), Some(id)) = (shell.app(), shell.window_id())
        && let Some(a) = app.tab_drag.active.borrow_mut().as_mut()
        && a.over.is_some_and(|(w, _)| w == id)
    {
        a.over = None;
    }
    take_mark(shell);
    // The toolkit draws the window again once the drag has left it; a
    // frame of the area after that one shows it without the mark.
    let s = shell.clone();
    glib::idle_add_local_once(move || s.area.queue_render());
}

/// `tab_drag_left` on `shell`, now or from the idle queue when it is busy.
fn take_mark(shell: &Rc<Shell>) {
    if shell.with_term(|t, host| t.tab_drag_left(host)).is_none() {
        let s = shell.clone();
        glib::idle_add_local_once(move || take_mark(&s));
    }
}

/// A drop on `shell` at (`x`, `y`), logical pixels, of `value`. `Some`
/// when it was this process's drag under way and the window it began in
/// is still open: that window hears `Onto` this one from the idle queue.
/// `None` refuses the drop.
pub(crate) fn dropped(shell: &Rc<Shell>, value: &glib::Value, x: f64, y: f64) -> Option<()> {
    let app = shell.app()?;
    let target = shell.window_id()?;
    let token = *value
        .get::<glib::BoxedAnyObject>()
        .ok()?
        .try_borrow::<Token>()
        .ok()?;
    {
        let slot = app.tab_drag.active.borrow();
        let a = slot.as_ref()?;
        if a.token != token || a.ended || a.escaped {
            return None;
        }
    }
    app.shell_of(token.source)?;
    if let Some(a) = app.tab_drag.active.borrow_mut().as_mut() {
        a.ended = true;
        a.over = None;
    }
    let k = shell.scale_now();
    let index = shell.with_term(|t, host| {
        let index = t.tab_drop_index(x * k, y * k);
        t.tab_drag_left(host);
        index
    });
    let index = match index {
        Some(index) => index,
        None => {
            // Busy: the mark goes from the idle queue, and the tab goes
            // after the last one.
            take_mark(shell);
            None
        }
    };
    shell.record(|| format!("tab_dropped {index:?}"));
    deliver(
        &app,
        token.source,
        TabDragEnd::Onto {
            window: target,
            index,
        },
    );
    Some(())
}

/// The source's `GdkDrag` was cancelled: what that means for the window
/// it began in (see the module's notes on X11 and Wayland).
fn cancelled(app: &Rc<App>, serial: u64, reason: gdk::DragCancelReason) {
    let Some(a) = take(app, serial) else {
        return;
    };
    let end = if a.escaped || reason == gdk::DragCancelReason::UserCancelled {
        TabDragEnd::Cancelled
    } else if a.over.is_some() {
        // Released over a window of ours that refused it.
        TabDragEnd::Cancelled
    } else {
        TabDragEnd::Outside
    };
    // A new window takes the tab: no animation of a failed drag then.
    if let Some(d) = &a.drag {
        d.drop_done(end == TabDragEnd::Outside);
    }
    if !a.ended {
        let over = a.over.map(|(w, _)| w);
        finish(app, a.token.source, over, end);
    }
}

/// The drop was taken and read: the drag is over.
fn finished(app: &Rc<App>, serial: u64) {
    let Some(a) = take(app, serial) else {
        return;
    };
    if let Some(d) = &a.drag {
        d.drop_done(true);
    }
    if !a.ended {
        // Taken by nothing of ours that told the window: it stays.
        let over = a.over.map(|(w, _)| w);
        finish(app, a.token.source, over, TabDragEnd::Cancelled);
    }
}

/// The drag of `serial`, taken out of the process's slot.
fn take(app: &App, serial: u64) -> Option<Active> {
    let mut slot = app.tab_drag.active.borrow_mut();
    if slot.as_ref().is_some_and(|a| a.token.serial == serial) {
        slot.take()
    } else {
        None
    }
}

/// An earlier drag still in the slot when a new one begins: its window
/// hears `Cancelled`.
fn abandon(app: &Rc<App>) {
    let old = app.tab_drag.active.borrow_mut().take();
    if let Some(a) = old {
        if let Some(d) = &a.drag {
            d.drop_done(false);
        }
        if !a.ended {
            let over = a.over.map(|(w, _)| w);
            finish(app, a.token.source, over, TabDragEnd::Cancelled);
        }
    }
}

/// The mark goes from the window the drag was last over, then the window
/// it began in hears `end`, from the idle queue.
fn finish(app: &Rc<App>, source: WindowId, over: Option<WindowId>, end: TabDragEnd) {
    if let Some(s) = over.and_then(|w| app.shell_of(w)) {
        let s2 = s.clone();
        glib::idle_add_local_once(move || take_mark(&s2));
    }
    deliver(app, source, end);
}

/// `tab_drag_ended(end)` on `window` from the idle queue (and again later
/// while that window is busy). Nothing when it closed meanwhile.
fn deliver(app: &Rc<App>, window: WindowId, end: TabDragEnd) {
    let app = app.clone();
    glib::idle_add_local_once(move || ended(&app, window, end));
}

fn ended(app: &Rc<App>, window: WindowId, end: TabDragEnd) {
    let Some(s) = app.shell_of(window) else {
        return;
    };
    s.record(|| format!("tab_drag_ended {end:?}"));
    if s.with_term(|t, host| t.tab_drag_ended(host, end)).is_none() {
        let app = app.clone();
        glib::idle_add_local_once(move || ended(&app, window, end));
    }
}

/// For the smoke tests: GDK cancels the drag under way with `reason`,
/// as it does when a drag is released where nothing takes it or Escape
/// is pressed.
pub(crate) fn fake_cancel(app: &Rc<App>, reason: gdk::DragCancelReason) {
    let serial = app
        .tab_drag
        .active
        .borrow()
        .as_ref()
        .map(|a| a.token.serial);
    if let Some(serial) = serial {
        cancelled(app, serial, reason);
    }
}
