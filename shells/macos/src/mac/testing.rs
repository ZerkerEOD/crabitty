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
                })
            })
            .flatten()
        })
        .collect()
}

/// `NSEventTypeKeyDown` and `NSEventTypeKeyUp`.
const KEY_DOWN: usize = 10;
const KEY_UP: usize = 11;

/// Sends a key press and release with `code` (a virtual key code),
/// `chars` (what it types) and `flags` (modifier flags) to the
/// application, as the keyboard would. Call on the main thread.
pub fn press(code: u16, chars: &str, flags: u64) {
    let app = sys::app();
    let number = window::key_cell().map_or(0, |c| sys::window_number(&c.window));
    let s = NSString::from_str(chars);
    for ty in [KEY_DOWN, KEY_UP] {
        // SAFETY: NSEvent.h `+keyEventWithType:location:modifierFlags:
        // timestamp:windowNumber:context:characters:
        // charactersIgnoringModifiers:isARepeat:keyCode:` takes NSEventType
        // (NSUInteger), NSPoint, NSEventModifierFlags (NSUInteger),
        // NSTimeInterval, NSInteger, an NSGraphicsContext (nil), two
        // NSStrings, BOOL and unsigned short, and returns an autoreleased
        // event; NSApplication.h `-sendEvent:` takes it.
        unsafe {
            let e: Option<Retained<AnyObject>> = msg_send![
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
            ];
            if let Some(e) = e {
                let _: () = msg_send![&*app, sendEvent: &*e];
            }
        }
    }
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
    for c in text.chars() {
        if let Some(code) = code_of(c) {
            press(code, &c.to_string(), 0);
        }
    }
    press(0x24, "\r", 0);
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
