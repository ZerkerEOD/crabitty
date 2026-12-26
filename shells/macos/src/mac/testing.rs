//! What the end-to-end test of the app (`tests/app.rs`) drives. The app
//! never calls any of it: only a test binary that starts the app through
//! [`run`] does.
//!
//! The test's driver runs on a thread of its own once the first window has
//! presented its first frame; it reads the windows and acts on them through
//! the main queue ([`on_main`]), as AppKit requires. Keys are sent as
//! AppKit key events through the application (`sendEvent:`), so a
//! Command key goes through the menu bar's key equivalents as a person's
//! does. The app keeps running after its last window closed until the
//! driver calls [`finish`].

use std::cell::{Cell, RefCell};
use std::process::ExitCode;

use crabitty_core::LaunchOptions;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSPoint, NSString};

use super::{sys, window};

type Driver = Box<dyn FnOnce() + Send + 'static>;

thread_local! {
    static DRIVER: RefCell<Option<Driver>> = const { RefCell::new(None) };
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// Whether a test drives the app (the last window closing does not end
/// it then).
pub(crate) fn active() -> bool {
    ACTIVE.with(Cell::get)
}

/// Starts the driver after the first frame, once.
pub(crate) fn first_frame() {
    if let Some(d) = DRIVER.with(|x| x.borrow_mut().take()) {
        let _ = std::thread::Builder::new()
            .name("test-driver".into())
            .spawn(d);
    }
}

/// Runs the app as `run_with_instance` does, with `driver` on a thread of
/// its own after the first frame.
pub fn run(options: LaunchOptions, driver: Driver) -> ExitCode {
    ACTIVE.with(|a| a.set(true));
    DRIVER.with(|d| *d.borrow_mut() = Some(driver));
    super::run_with_instance(options, None)
}

/// [`run`], serving single-instance requests as the window app
/// executable does: the endpoint is bound before the app starts, in the
/// runtime folder of the test's environment (a private one), so the
/// command line run with that environment reaches this app (`layout save`,
/// `layout apply`, a second launch).
pub fn run_serving(options: LaunchOptions, driver: Driver) -> ExitCode {
    ACTIVE.with(|a| a.set(true));
    DRIVER.with(|d| *d.borrow_mut() = Some(driver));
    let listener = match crabitty_ipc::Listener::bind() {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("the test's single-instance endpoint cannot be bound: {e}");
            None
        }
    };
    super::run_with_instance(options, listener)
}

/// Runs `f` on the main thread and returns what it returned.
pub fn on_main<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    let mut out = None;
    DispatchQueue::main().exec_sync(|| out = Some(f()));
    match out {
        Some(r) => r,
        None => panic!("the main queue did not run the call"),
    }
}

/// What the test reads about one window.
#[derive(Clone, Debug, Default)]
pub struct WindowFacts {
    /// The shell's own key for the window.
    pub key: u64,
    /// The window shows a session.
    pub session: bool,
    /// A session only because new windows are kept running.
    pub auto: bool,
    /// The session's name.
    pub name: String,
    /// The session's first layout arrived and the window is connected.
    pub laid_out: bool,
    /// Tabs of the window's layout (a plugin's view tab is not one).
    pub tabs: usize,
    /// The titles of the plugins' view tabs the tab strip shows after the
    /// layout's tabs.
    pub view_tabs: Vec<String>,
    /// The strip shows one of the view tabs now (it is the selected tab).
    pub view_shown: bool,
    /// Panes in every tab together.
    pub panes: usize,
    /// The window's notice.
    pub banner: Option<String>,
    /// Why the window fell back to an ordinary one.
    pub fell_back: Option<String>,
    /// The focused pane's rows.
    pub rows: Vec<String>,
    /// The focused pane's process, for an ordinary window.
    pub pid: Option<u32>,
    /// The window's name.
    pub window_name: String,
    /// The window has the keyboard.
    pub key_window: bool,
    /// The window's number in the system's window list.
    pub number: isize,
    /// Frames the window drew with something visible changed, so far.
    pub frames: u64,
    /// The strip shows the mark that programs control the session.
    pub control_mark: bool,
    /// The focused pane's id.
    pub focused_pane: u64,
    /// Each pane the selected tab shows, with its rectangle (x, y,
    /// width, height in physical pixels of the surface), in tree order.
    pub pane_rects: Vec<(u64, [u32; 4])>,
    /// The focused pane's selected text, as copy would take it.
    pub selection: Option<String>,
    /// Physical pixels per point of the surface.
    pub scale: f64,
    /// `splits.focus_follows_mouse` as the window applies it.
    pub focus_follows_mouse: bool,
}

/// Every window. Call on the main thread ([`on_main`]).
pub fn windows() -> Vec<WindowFacts> {
    window::cells()
        .iter()
        .filter_map(|c| {
            let key_window = sys::is_key(&c.window);
            let number = sys::window_number(&c.window);
            window::with_shell(c.key, |s| {
                let frames = s.frames_drawn();
                let t = s.terminal()?;
                let tabs = t.tabs();
                let panes = tabs.iter().map(|tab| t.tab_panes(*tab).len()).sum();
                let rows = {
                    let p = t.pane().lock();
                    let n = p.size().rows;
                    (0..n)
                        .map(|r| {
                            p.grid()
                                .active_row(r)
                                .map(|x| x.text().trim_end().to_owned())
                                .unwrap_or_default()
                        })
                        .collect()
                };
                let info = t.session_info();
                let strip = t.chrome_model();
                let view_tabs = strip
                    .tabs
                    .iter()
                    .filter(|c| c.view)
                    .map(|c| c.title.clone())
                    .collect();
                let view_shown = strip.tabs.get(strip.active).is_some_and(|c| c.view);
                Some(WindowFacts {
                    key: c.key,
                    session: t.is_session(),
                    auto: t.session_auto(),
                    name: info.as_ref().map(|i| i.name.clone()).unwrap_or_default(),
                    laid_out: t.is_session()
                        && info.as_ref().is_some_and(|i| {
                            matches!(
                                i.state,
                                crabitty_core::session::ConnectionState::Connected { .. }
                            )
                        })
                        && t.session_size().is_some(),
                    tabs: tabs.len(),
                    view_tabs,
                    view_shown,
                    panes,
                    banner: t.banner().map(str::to_owned),
                    fell_back: t.fell_back_why().map(str::to_owned),
                    rows,
                    pid: t.pane_by_id(t.focused_pane()).and_then(|p| p.process_id()),
                    window_name: t.window_name().to_owned(),
                    key_window,
                    number,
                    frames,
                    control_mark: t.shows_controls_mark(),
                    focused_pane: t.focused_pane().0,
                    pane_rects: t.layout().panes.iter().map(|(p, r)| (p.0, *r)).collect(),
                    selection: t.selection_text(),
                    scale: f64::from(t.geometry().surface.scale.0),
                    focus_follows_mouse: t.config().splits.focus_follows_mouse,
                })
            })
            .flatten()
        })
        .collect()
}

/// `NSEventTypeKeyDown` and `NSEventTypeKeyUp`.
const KEY_DOWN: usize = 10;
const KEY_UP: usize = 11;

/// A key event of type `ty` for window `number`.
fn key_event(
    ty: usize,
    code: u16,
    chars: &str,
    flags: u64,
    number: isize,
) -> Option<Retained<AnyObject>> {
    let s = NSString::from_str(chars);
    // SAFETY: NSEvent.h `+keyEventWithType:location:modifierFlags:
    // timestamp:windowNumber:context:characters:
    // charactersIgnoringModifiers:isARepeat:keyCode:` takes NSEventType
    // (NSUInteger), NSPoint, NSEventModifierFlags (NSUInteger),
    // NSTimeInterval, NSInteger, an NSGraphicsContext (nil), two
    // NSStrings, BOOL and unsigned short, and returns an autoreleased
    // event or nil.
    unsafe {
        msg_send![
            class!(NSEvent),
            keyEventWithType: ty,
            location: NSPoint::new(0.0, 0.0),
            modifierFlags: flags as usize,
            timestamp: 0.0f64,
            windowNumber: number,
            context: Option::<&AnyObject>::None,
            characters: &*s,
            charactersIgnoringModifiers: &*s,
            isARepeat: false,
            keyCode: code
        ]
    }
}

/// Sends a key press and release with `code` (a virtual key code),
/// `chars` (what it types) and `flags` (modifier flags) to the
/// application, as the keyboard would. Call on the main thread.
pub fn press(code: u16, chars: &str, flags: u64) {
    let app = sys::app();
    let number = window::key_cell().map_or(0, |c| sys::window_number(&c.window));
    for ty in [KEY_DOWN, KEY_UP] {
        if let Some(e) = key_event(ty, code, chars, flags, number) {
            // SAFETY: NSApplication.h `-sendEvent:` takes an event.
            unsafe {
                let _: () = msg_send![&*app, sendEvent: &*e];
            }
        }
    }
}

/// [`press`] for `window` (any window of the app): the window is made the
/// key window first, then the press and the release go through the
/// application's `sendEvent:`, which tries the key equivalents of the
/// window's buttons before the window's first responder. Call on the
/// main thread.
pub(crate) fn press_in(window: &AnyObject, code: u16, chars: &str, flags: u64) {
    let app = sys::app();
    sys::window_action(window, sel!(makeKeyAndOrderFront:));
    let number = sys::window_number(window);
    for ty in [KEY_DOWN, KEY_UP] {
        if let Some(e) = key_event(ty, code, chars, flags, number) {
            // SAFETY: NSApplication.h `-sendEvent:` takes an event.
            unsafe {
                let _: () = msg_send![&*app, sendEvent: &*e];
            }
        }
    }
}

/// Posts a key press and release for `window` to the application's event
/// queue (`postEvent:atStart:`), so that they arrive as the keyboard's
/// do, through the event monitors, after the main queue's block that
/// posts them returned. Call on the main thread.
pub(crate) fn post_in(window: &AnyObject, code: u16, chars: &str, flags: u64) {
    let app = sys::app();
    sys::window_action(window, sel!(makeKeyAndOrderFront:));
    let number = sys::window_number(window);
    for ty in [KEY_DOWN, KEY_UP] {
        if let Some(e) = key_event(ty, code, chars, flags, number) {
            // SAFETY: NSApplication.h `-postEvent:atStart:` takes an event
            // and BOOL.
            unsafe {
                let _: () = msg_send![&*app, postEvent: &*e, atStart: false];
            }
        }
    }
}

/// Runs `f` on the main thread later and returns at once: for a step that
/// opens an alert or a menu, which holds the main thread until it closes.
pub fn later(f: impl FnOnce() + Send + 'static) {
    DispatchQueue::main().exec_async(f);
}

/// `NSEventTypeLeftMouseDown`, `NSEventTypeLeftMouseUp`.
const LEFT_DOWN: usize = 1;
const LEFT_UP: usize = 2;
/// `NSEventModifierFlagControl`.
const CONTROL: usize = 1 << 18;

/// Clicks at (`x`, `y`) physical pixels of window `key`'s surface: a
/// press and a release of the left button made as AppKit makes them,
/// handed to the window's view as AppKit hands it a click (`mouseDown:`,
/// `mouseUp:`). With `control` the Control key is held: the Mac's own
/// right click, which opens the menu. (An event made here for the right
/// button carries button number 0, the left one's: a run showed it, so
/// the right button itself is not made here.) A menu the click opens runs
/// its own loop before this returns. Returns the `buttonNumber` the press
/// carried. Call on the main thread.
pub fn click(key: u64, x: f64, y: f64, control: bool) -> Option<isize> {
    let c = window::cell(key)?;
    let scale = crate::geometry::scale(sys::backing_scale(&c.window));
    let local = NSPoint::new(
        crate::geometry::points(x, scale),
        crate::geometry::points(y, scale),
    );
    let number = sys::window_number(&c.window);
    let flags = if control { CONTROL } else { 0 };
    // SAFETY: NSView.h `-convertPoint:toView:` takes NSPoint and a view (nil:
    // the window) and returns NSPoint. NSEvent.h `+mouseEventWithType:
    // location:modifierFlags:timestamp:windowNumber:context:eventNumber:
    // clickCount:pressure:` takes NSEventType (NSUInteger), NSPoint (in the
    // window), NSEventModifierFlags (NSUInteger), NSTimeInterval,
    // NSInteger, an NSGraphicsContext (nil), NSInteger, NSInteger and
    // float, and returns an autoreleased event or nil; `buttonNumber` is
    // NSInteger. NSResponder.h `-mouseDown:` and `-mouseUp:` take the
    // event (the view defines both).
    unsafe {
        let at: NSPoint =
            msg_send![&*c.view, convertPoint: local, toView: Option::<&AnyObject>::None];
        let make = |ty: usize, pressure: f32| -> Option<Retained<AnyObject>> {
            msg_send![
                class!(NSEvent),
                mouseEventWithType: ty,
                location: at,
                modifierFlags: flags,
                timestamp: 0.0f64,
                windowNumber: number,
                context: Option::<&AnyObject>::None,
                eventNumber: 0isize,
                clickCount: 1isize,
                pressure: pressure
            ]
        };
        let press = make(LEFT_DOWN, 1.0)?;
        let release = make(LEFT_UP, 0.0)?;
        let button: isize = msg_send![&*press, buttonNumber];
        let _: () = msg_send![&*c.view, mouseDown: &*press];
        let _: () = msg_send![&*c.view, mouseUp: &*release];
        Some(button)
    }
}

/// `NSEventTypeLeftMouseDragged`.
const LEFT_DRAGGED: usize = 6;

/// One left-button event of `ty` at (`x`, `y`) physical pixels of window
/// `key`'s surface, made as AppKit makes it and handed to the view as AppKit
/// hands it one (`mouseDown:`, `mouseDragged:` or `mouseUp:`). Whether it
/// was handed over.
fn left_mouse(key: u64, ty: usize, x: f64, y: f64) -> bool {
    let Some(c) = window::cell(key) else {
        return false;
    };
    let scale = crate::geometry::scale(sys::backing_scale(&c.window));
    let local = NSPoint::new(
        crate::geometry::points(x, scale),
        crate::geometry::points(y, scale),
    );
    let number = sys::window_number(&c.window);
    // SAFETY: as in `click`; NSResponder.h `-mouseDragged:` takes the event
    // too (the view defines it).
    unsafe {
        let at: NSPoint =
            msg_send![&*c.view, convertPoint: local, toView: Option::<&AnyObject>::None];
        let pressure: f32 = if ty == LEFT_UP { 0.0 } else { 1.0 };
        let e: Option<Retained<AnyObject>> = msg_send![
            class!(NSEvent),
            mouseEventWithType: ty,
            location: at,
            modifierFlags: 0usize,
            timestamp: 0.0f64,
            windowNumber: number,
            context: Option::<&AnyObject>::None,
            eventNumber: 0isize,
            clickCount: 1isize,
            pressure: pressure
        ];
        let Some(e) = e else {
            return false;
        };
        match ty {
            LEFT_DOWN => {
                let _: () = msg_send![&*c.view, mouseDown: &*e];
            }
            LEFT_UP => {
                let _: () = msg_send![&*c.view, mouseUp: &*e];
            }
            _ => {
                let _: () = msg_send![&*c.view, mouseDragged: &*e];
            }
        }
        true
    }
}

/// Presses the left button at (`x`, `y`) physical pixels of window `key`
/// and holds it (no release): the start of a drag. Call on the main
/// thread.
pub fn press_at(key: u64, x: f64, y: f64) -> bool {
    left_mouse(key, LEFT_DOWN, x, y)
}

/// Moves the held left button to (`x`, `y`) physical pixels of window
/// `key` (`mouseDragged:`). Call on the main thread.
pub fn drag_to(key: u64, x: f64, y: f64) -> bool {
    left_mouse(key, LEFT_DRAGGED, x, y)
}

/// Releases the left button at (`x`, `y`) physical pixels of window `key`.
/// Call on the main thread.
pub fn release_at(key: u64, x: f64, y: f64) -> bool {
    left_mouse(key, LEFT_UP, x, y)
}

/// `NSEventTypeMouseMoved`.
const MOUSE_MOVED: usize = 5;

/// Moves the pointer to (`x`, `y`) physical pixels of window `key`'s
/// surface with no button held: a mouse-moved event made as AppKit makes
/// it, handed to the view as AppKit hands the key window one
/// (`mouseMoved:`). Whether it was handed over. Call on the main thread.
pub fn mouse_moved(key: u64, x: f64, y: f64) -> bool {
    let Some(c) = window::cell(key) else {
        return false;
    };
    let scale = crate::geometry::scale(sys::backing_scale(&c.window));
    let local = NSPoint::new(
        crate::geometry::points(x, scale),
        crate::geometry::points(y, scale),
    );
    let number = sys::window_number(&c.window);
    // SAFETY: as in `click`, with `clickCount` 0 and `pressure` 0 for a
    // move; NSResponder.h `-mouseMoved:` takes the event (the view
    // defines it).
    unsafe {
        let at: NSPoint =
            msg_send![&*c.view, convertPoint: local, toView: Option::<&AnyObject>::None];
        let e: Option<Retained<AnyObject>> = msg_send![
            class!(NSEvent),
            mouseEventWithType: MOUSE_MOVED,
            location: at,
            modifierFlags: 0usize,
            timestamp: 0.0f64,
            windowNumber: number,
            context: Option::<&AnyObject>::None,
            eventNumber: 0isize,
            clickCount: 0isize,
            pressure: 0.0f32
        ];
        let Some(e) = e else {
            return false;
        };
        let _: () = msg_send![&*c.view, mouseMoved: &*e];
        true
    }
}

/// Makes window `key` the key window (the one that has the keyboard and
/// gets the mouse's moves). Call on the main thread.
pub fn make_key(key: u64) {
    if let Some(c) = window::cell(key) {
        sys::window_action(&c.window, sel!(makeKeyAndOrderFront:));
    }
}

/// Where `text` stands alone on a row of pane `pane` of window `key`: the
/// middle of the left edge of its first cell and of the right edge of its
/// last cell, physical pixels of the surface. Call on the main thread.
pub fn text_span(key: u64, pane: u64, text: &str) -> Option<((f64, f64), (f64, f64))> {
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let id = crabitty_core::layout::PaneId(pane);
        let row = {
            let p = t.pane_by_id(id)?.lock();
            (0..p.size().rows).find(|r| {
                p.grid()
                    .active_row(*r)
                    .is_some_and(|x| x.text().trim_end() == text)
            })?
        };
        let g = t.pane_geometry(id)?;
        let last = u16::try_from(text.chars().count().checked_sub(1)?).ok()?;
        let (a, b) = (g.cell_rect(0, row), g.cell_rect(last, row));
        Some((
            (
                f64::from(a[0]) + 1.0,
                f64::from(a[1]) + f64::from(a[3]) / 2.0,
            ),
            (
                f64::from(b[0] + b[2]) - 1.0,
                f64::from(b[1]) + f64::from(b[3]) / 2.0,
            ),
        ))
    })
    .flatten()
}

/// The rows of pane `pane` of window `key`, trailing spaces removed.
/// Call on the main thread.
pub fn pane_rows(key: u64, pane: u64) -> Vec<String> {
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let p = t.pane_by_id(crabitty_core::layout::PaneId(pane))?.lock();
        Some(
            (0..p.size().rows)
                .map(|r| {
                    p.grid()
                        .active_row(r)
                        .map(|x| x.text().trim_end().to_owned())
                        .unwrap_or_default()
                })
                .collect(),
        )
    })
    .flatten()
    .unwrap_or_default()
}

/// What window `key`'s surface holds (tests): its size in physical
/// pixels, the rows of its grid, and whether a point of its top or its
/// bottom 120 pixels is a segment of the status bar.
pub fn surface(key: u64) -> Option<(u32, u32, u16, bool, bool)> {
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let g = t.geometry();
        let (w, h) = (g.surface.width, g.surface.height);
        let bar_in = |from: u32, to: u32| {
            (from..to).step_by(3).any(|y| {
                (0..w).step_by(8).any(|x| {
                    matches!(
                        t.chrome_hit(f64::from(x), f64::from(y)),
                        crabitty_core::chrome::ChromeHit::Bar(_)
                    )
                })
            })
        };
        let top = bar_in(0, h.min(120));
        let bottom = bar_in(h.saturating_sub(120), h);
        Some((w, h, g.grid.rows, top, bottom))
    })
    .flatten()
}

/// The point of window `key`'s label (the strip's first status segment,
/// whose click opens the label's menu), else of the status bar's first
/// segment, in physical pixels, with where it was found ("strip" or
/// "bar"). Only the top and the bottom 200 pixels are searched, where the
/// strip and the bar are. Call on the main thread.
pub fn label_point(key: u64) -> Option<(f64, f64, &'static str)> {
    use crabitty_core::chrome::ChromeHit;
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let g = t.geometry();
        let (w, h) = (g.surface.width, g.surface.height);
        let band = h.min(200);
        let rows = (0..band).chain(h.saturating_sub(200).max(band)..h);
        let find = |want: ChromeHit| {
            rows.clone().step_by(2).find_map(|y| {
                (0..w)
                    .step_by(4)
                    .find(|x| t.chrome_hit(f64::from(*x), f64::from(y)) == want)
                    .map(|x| (f64::from(x) + 2.0, f64::from(y) + 1.0))
            })
        };
        find(ChromeHit::Status(0))
            .map(|(x, y)| (x, y, "strip"))
            .or_else(|| find(ChromeHit::Bar(0)).map(|(x, y)| (x, y, "bar")))
    })
    .flatten()
}

/// What the strip shows besides its tabs ([`strip_status`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripStatus {
    /// Each pill's text and the name of its icon ("none" without one), in
    /// the order the strip was given them.
    pub pills: Vec<(String, String)>,
    /// Each pill that found room: its whole text and the text drawn, which
    /// is cut where the strip is short.
    pub drawn: Vec<(String, String)>,
    /// Each pill that found room: its tooltip and its middle, physical
    /// pixels, from the left.
    pub places: Vec<(String, f64, f64)>,
    /// The plugins' items as the window shows them now, with or without
    /// room for them: plugin, text, tooltip and the action a press runs.
    pub items: Vec<(String, String, String, String)>,
    /// The middle of the button beside "new tab" that opens its menu.
    pub new_tab_menu: Option<(f64, f64)>,
}

/// The pills in window `key`'s strip (the session's label, its marks, the
/// plugins' items) and where a person would point at each. Call on the
/// main thread.
pub fn strip_status(key: u64) -> Option<StripStatus> {
    use crabitty_core::chrome::ChromeHit;
    window::with_shell(key, |s| {
        let t = s.terminal()?;
        let model = t.chrome_model();
        let layout = t.strip_layout();
        let mut out = StripStatus {
            drawn: layout
                .status
                .iter()
                .zip(&layout.status_labels)
                .filter_map(|((i, _), label)| {
                    Some((model.status.get(*i)?.text.clone(), label.clone()))
                })
                .collect(),
            pills: model
                .status
                .iter()
                .map(|p| {
                    let icon = p
                        .icon
                        .map_or_else(|| "none".to_owned(), |i| format!("{:?}", i.icon));
                    (p.text.clone(), icon)
                })
                .collect(),
            ..StripStatus::default()
        };
        // From the boxes of one layout: asking what is at every point of
        // the strip lays it out each time, which held the main thread for
        // over a second on a runner.
        let middle = |r: crabitty_core::layout::Rect| {
            (
                f64::from(r[0]) + f64::from(r[2]) / 2.0,
                f64::from(r[1]) + f64::from(r[3]) / 2.0,
            )
        };
        for (_, area) in &layout.status {
            let (x, y) = middle(*area);
            let hit = t.chrome_hit(x, y);
            if matches!(hit, ChromeHit::Status(_)) {
                let tip = t.chrome_tooltip(hit).unwrap_or_default();
                out.places.push((tip, x, y));
            }
        }
        out.places.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (x, y) = middle(layout.profile_menu);
        if t.chrome_hit(x, y) == ChromeHit::ProfileMenu {
            out.new_tab_menu = Some((x, y));
        }
        out.items = t
            .plugin_status()
            .into_iter()
            .map(|i| {
                let action = i.action.map(|a| a.as_str().to_owned());
                (
                    i.plugin,
                    i.text,
                    i.tooltip.unwrap_or_default(),
                    action.unwrap_or_default(),
                )
            })
            .collect();
        Some(out)
    })
    .flatten()
}

/// A press on a pill of the strip ([`press_pill`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PillPress {
    /// The strip just before the press.
    pub strip: StripStatus,
    /// Where it was pressed, physical pixels; `None` without such a pill.
    pub at: Option<(f64, f64)>,
    /// What the window says is at that point just before the press.
    pub hit: String,
    /// The press and the release were handed to the view.
    pub pressed: bool,
}

/// Clicks ([`click`]) the pill of window `key`'s strip whose tooltip holds
/// `tip`, in its middle. It is looked for and pressed in one turn of the
/// main thread, so nothing can move it or take it away in between. Call on
/// the main thread.
pub fn press_pill(key: u64, tip: &str) -> PillPress {
    let strip = strip_status(key).unwrap_or_default();
    let at = strip
        .places
        .iter()
        .find(|(t, ..)| t.contains(tip))
        .map(|(_, x, y)| (*x, *y));
    let mut out = PillPress {
        strip,
        at,
        ..PillPress::default()
    };
    if let Some((x, y)) = at {
        out.hit = window::with_shell(key, |s| {
            s.terminal().map(|t| format!("{:?}", t.chrome_hit(x, y)))
        })
        .flatten()
        .unwrap_or_default();
        out.pressed = click(key, x, y, false).is_some();
    }
    out
}

/// The virtual key code of a lower-case letter, a digit or a space on an
/// ANSI keyboard.
fn code_of(c: char) -> Option<u16> {
    let letters = "asdfhgzxcv\u{0}bqweryt123465=97-80]ou[ip\u{0}lj'k;\\,/nm.";
    if c == ' ' {
        return Some(0x31);
    }
    letters
        .chars()
        .position(|l| l == c && c != '\u{0}')
        .and_then(|i| u16::try_from(i).ok())
}

/// Types `text` (lower-case letters, digits and spaces) and Return into the
/// window that has the keyboard. Call on the main thread.
pub fn type_line(text: &str) {
    type_text(text);
    press(0x24, "\r", 0);
}

/// Types `text` (lower-case letters, digits and spaces) into the window
/// that has the keyboard, without Return. Call on the main thread.
pub fn type_text(text: &str) {
    for c in text.chars() {
        if let Some(code) = code_of(c) {
            press(code, &c.to_string(), 0);
        }
    }
}

/// Sends a Command key (`c` is the character, `code` its key code, with
/// Shift when `shift`). Call on the main thread.
pub fn command_key(code: u16, c: &str, shift: bool) {
    let mut flags = crate::keys::flag::COMMAND;
    if shift {
        flags |= crate::keys::flag::SHIFT;
    }
    press(code, c, flags);
}

/// Closes window `key` as its close button does (`performClose:`). Call on
/// the main thread.
pub fn close_window(key: u64) {
    if let Some(c) = window::cell(key) {
        sys::window_action(&c.window, sel!(performClose:));
    }
}

/// Whether an alert is open (the application has a modal window). Call on
/// the main thread.
pub fn alert_open() -> bool {
    // SAFETY: NSApplication.h `modalWindow` is an NSWindow or nil.
    unsafe {
        let w: Option<Retained<AnyObject>> = msg_send![&*sys::app(), modalWindow];
        w.is_some()
    }
}

/// Ends the app's event loop. Call on the main thread.
pub fn finish() {
    sys::stop(&sys::app());
}

#[cfg(test)]
mod tests {
    use super::code_of;

    #[test]
    fn letters_and_digits_have_ansi_codes() {
        assert_eq!(code_of('a'), Some(0x00));
        assert_eq!(code_of('s'), Some(0x01));
        assert_eq!(code_of('q'), Some(0x0C));
        assert_eq!(code_of('1'), Some(0x12));
        assert_eq!(code_of('5'), Some(0x17));
        assert_eq!(code_of('0'), Some(0x1D));
        assert_eq!(code_of('n'), Some(0x2D));
        assert_eq!(code_of('m'), Some(0x2E));
        assert_eq!(code_of(' '), Some(0x31));
        assert_eq!(code_of('A'), None);
    }
}
