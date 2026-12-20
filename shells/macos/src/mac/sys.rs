//! Every AppKit, Foundation and CoreGraphics call the shell makes that is
//! not part of a class it defines (`view.rs`) goes through this module.
//!
//! The calls are Objective-C messages sent with objc2's `msg_send!`, which
//! is `unsafe` because the compiler cannot check a message against the
//! receiver's declaration. Each block below states the declaration it
//! follows (the AppKit or Foundation header the method is in), and the
//! argument and return types are the Rust types of the same size and
//! meaning (`NSInteger` is `isize`, `NSUInteger` is `usize`, `BOOL` is
//! `bool` through objc2's conversion, `CGFloat` is `f64` on Apple silicon,
//! `id` is `AnyObject`). Every function here runs on the main thread: the
//! callers hold a `MainThreadMarker` or are called by AppKit there.

use std::cell::Cell;
use std::ffi::c_void;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_foundation::{NSAttributedString, NSPoint, NSRect, NSSize, NSString};

use crate::dialog::AlertSpec;

// Linking AppKit makes its classes known to the runtime; `NSBeep` is its
// one C function used here, and the two run loop modes its only constants.
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    fn NSBeep();
    /// The run loop mode of a modal window's loop (`runModal`).
    static NSModalPanelRunLoopMode: &'static NSString;
    /// The run loop mode of a menu's or a control's tracking loop.
    static NSEventTrackingRunLoopMode: &'static NSString;
    /// The text attributes of the picture a tab drag shows
    /// (NSAttributedString.h, AppKit's additions).
    static NSFontAttributeName: &'static NSString;
    static NSForegroundColorAttributeName: &'static NSString;
}

/// `NSWindowStyleMask`: titled, closable, miniaturizable, resizable.
pub(crate) const WINDOW_STYLE: usize = 1 | 2 | 4 | 8;
/// `NSBackingStoreBuffered`.
const BACKING_BUFFERED: usize = 2;
/// `NSApplicationActivationPolicyRegular`.
const POLICY_REGULAR: isize = 0;
/// `NSWindowTabbingModeDisallowed`: the terminal has its own tabs.
const TABBING_DISALLOWED: isize = 2;
/// `NSWindowCollectionBehaviorFullScreenPrimary`.
const FULL_SCREEN_PRIMARY: usize = 1 << 7;
/// `NSEventTypeApplicationDefined`.
const EVENT_APPLICATION_DEFINED: usize = 15;
/// `NSWindowOcclusionStateVisible`.
const OCCLUSION_VISIBLE: usize = 1 << 1;
/// `NSWindowStyleMaskFullScreen`.
const STYLE_FULL_SCREEN: usize = 1 << 14;
/// `NSCriticalRequest` for `requestUserAttention:`.
const ATTENTION_INFORMATIONAL: usize = 10;

/// An `NSString` for `s`.
pub(crate) fn ns_string(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// The text of an `NSString` or an `NSAttributedString` (what the text
/// system hands to `insertText:` and `setMarkedText:`); empty for anything
/// else.
pub(crate) fn text_of(object: &AnyObject) -> String {
    if let Some(s) = object.downcast_ref::<NSString>() {
        return s.to_string();
    }
    if let Some(a) = object.downcast_ref::<NSAttributedString>() {
        return a.string().to_string();
    }
    String::new()
}

/// The application object, with a regular activation policy (a Dock icon
/// and a menu bar, also when started from a terminal without a bundle).
pub(crate) fn application(_mtm: MainThreadMarker) -> Retained<AnyObject> {
    // SAFETY: NSApplication.h: `+sharedApplication` returns the application
    // (created on first use, on the main thread, which `_mtm` proves);
    // `-setActivationPolicy:` takes NSApplicationActivationPolicy
    // (NSInteger) and returns BOOL.
    unsafe {
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        let _: bool = msg_send![&*app, setActivationPolicy: POLICY_REGULAR];
        app
    }
}

/// The application object (after [`application`]).
pub(crate) fn app() -> Retained<AnyObject> {
    // SAFETY: as in `application`; the application exists already.
    unsafe { msg_send![class!(NSApplication), sharedApplication] }
}

/// Sets the application's delegate and main menu, finishes launching and
/// brings it to the front.
pub(crate) fn launch(app: &AnyObject, delegate: &AnyObject, menu: &AnyObject) {
    // SAFETY: NSApplication.h: `delegate` is a weak `id<NSApplicationDelegate>`
    // (the caller keeps the object alive for the process), `mainMenu` an
    // NSMenu, `finishLaunching` takes nothing; `activateIgnoringOtherApps:`
    // takes BOOL (deprecated in macOS 14, still present; `activate` is 14+
    // and the app supports 13).
    unsafe {
        let _: () = msg_send![app, setDelegate: delegate];
        let _: () = msg_send![app, setMainMenu: menu];
        let _: () = msg_send![app, finishLaunching];
        let _: () = msg_send![app, activateIgnoringOtherApps: true];
    }
}

/// Replaces the application's main menu (the menu bar).
pub(crate) fn set_main_menu(app: &AnyObject, menu: &AnyObject) {
    // SAFETY: NSApplication.h `mainMenu` is an NSMenu property.
    unsafe {
        let _: () = msg_send![app, setMainMenu: menu];
    }
}

/// Runs the application's event loop until [`stop`].
pub(crate) fn run(app: &AnyObject) {
    // SAFETY: NSApplication.h: `-run` takes nothing and returns when
    // `stop:` was called and an event arrived after it.
    unsafe {
        let _: () = msg_send![app, run];
    }
}

/// Ends [`run`]: `stop:` and an event so that the loop notices.
pub(crate) fn stop(app: &AnyObject) {
    // SAFETY: NSApplication.h `-stop:` takes the sender (nil is allowed).
    unsafe {
        let _: () = msg_send![app, stop: Option::<&AnyObject>::None];
    }
    post_wake(app);
}

/// Posts an event of no meaning at the front of the application's queue:
/// a loop that was told to stop from outside an event (`stop:`,
/// `stopModalWithCode:` from a timer) looks at that only once an event
/// arrives. AppKit dispatches it to nobody.
fn post_wake(app: &AnyObject) {
    // SAFETY: NSEvent.h `+otherEventWithType:location:modifierFlags:
    // timestamp:windowNumber:context:subtype:data1:data2:` takes
    // NSEventType (NSUInteger), NSPoint, NSEventModifierFlags
    // (NSUInteger), NSTimeInterval (double), NSInteger, an
    // NSGraphicsContext (nil), short, NSInteger, NSInteger and returns an
    // autoreleased event; NSApplication.h `-postEvent:atStart:` takes the
    // event and BOOL.
    unsafe {
        let event: Option<Retained<AnyObject>> = msg_send![
            class!(NSEvent),
            otherEventWithType: EVENT_APPLICATION_DEFINED,
            location: NSPoint::new(0.0, 0.0),
            modifierFlags: 0usize,
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: Option::<&AnyObject>::None,
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize
        ];
        if let Some(e) = event {
            let _: () = msg_send![app, postEvent: &*e, atStart: true];
        }
    }
}

/// Whether the system's appearance is dark (daily-driver spec 9.5).
pub(crate) fn prefers_dark() -> bool {
    // SAFETY: NSApplication.h `effectiveAppearance` (macOS 10.14) is an
    // NSAppearance; NSAppearance.h `name` is an NSString.
    unsafe {
        let ap: Option<Retained<AnyObject>> = msg_send![&*app(), effectiveAppearance];
        ap.is_some_and(|a| {
            let n: Retained<NSString> = msg_send![&*a, name];
            n.to_string().contains("Dark")
        })
    }
}

/// The backing scale of the main screen (1 when there is none).
pub(crate) fn main_screen_scale() -> f64 {
    // SAFETY: NSScreen.h `+mainScreen` returns an NSScreen or nil;
    // `-backingScaleFactor` returns CGFloat.
    unsafe {
        let screen: Option<Retained<AnyObject>> = msg_send![class!(NSScreen), mainScreen];
        match screen {
            Some(s) => msg_send![&*s, backingScaleFactor],
            None => 1.0,
        }
    }
}

/// A new terminal window of `width` by `height` points with `view` as its
/// content and `delegate` as its delegate, centred, not yet shown.
pub(crate) fn new_window(
    _mtm: MainThreadMarker,
    width: f64,
    height: f64,
    view: &AnyObject,
    delegate: &AnyObject,
) -> Retained<AnyObject> {
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
    // SAFETY: NSWindow.h: `-initWithContentRect:styleMask:backing:defer:`
    // takes NSRect, NSWindowStyleMask (NSUInteger), NSBackingStoreType
    // (NSUInteger) and BOOL and returns the window (owned, `init` family);
    // the setters take BOOL, NSInteger, NSUInteger, a view and a weak
    // delegate (the caller keeps `delegate` alive as long as the window);
    // `-center` and `-makeFirstResponder:` as declared. The window is not
    // released when closed, so `Retained` stays its only owner.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
        let w: Retained<AnyObject> = msg_send![
            alloc,
            initWithContentRect: rect,
            styleMask: WINDOW_STYLE,
            backing: BACKING_BUFFERED,
            defer: false
        ];
        let _: () = msg_send![&*w, setReleasedWhenClosed: false];
        let _: () = msg_send![&*w, setTabbingMode: TABBING_DISALLOWED];
        let _: () = msg_send![&*w, setCollectionBehavior: FULL_SCREEN_PRIMARY];
        let _: () = msg_send![&*w, setAcceptsMouseMovedEvents: true];
        let _: () = msg_send![&*w, setContentView: view];
        let _: () = msg_send![&*w, setDelegate: delegate];
        let _: bool = msg_send![&*w, makeFirstResponder: view];
        let _: () = msg_send![&*w, center];
        w
    }
}

/// Shows `window` in front and gives it the keyboard.
pub(crate) fn show(window: &AnyObject) {
    // SAFETY: NSWindow.h `-makeKeyAndOrderFront:` takes the sender (nil).
    unsafe {
        let _: () = msg_send![window, makeKeyAndOrderFront: Option::<&AnyObject>::None];
    }
}

/// Brings the application and `window` to the front: the application is
/// activated first (macOS 14 and newer: `-activate`, which the system
/// grants when the active application yielded to us or the person acted
/// here; older systems: `-activateIgnoringOtherApps:`), then a minimised
/// window comes back and the window is ordered front and made key.
/// Returns whether the application is active right after: the system may
/// refuse or grant activation a moment later.
pub(crate) fn present(window: &AnyObject) -> bool {
    let a = app();
    // SAFETY: NSApplication.h: `-activate` (macOS 14) takes nothing;
    // `-activateIgnoringOtherApps:` takes a BOOL; `respondsToSelector:`
    // guards the newer one. NSWindow.h `-isMiniaturized` returns BOOL and
    // `-deminiaturize:` takes a nullable sender.
    unsafe {
        let new: bool = msg_send![&*a, respondsToSelector: sel!(activate)];
        if new {
            let _: () = msg_send![&*a, activate];
        } else {
            let _: () = msg_send![&*a, activateIgnoringOtherApps: true];
        }
        let small: bool = msg_send![window, isMiniaturized];
        if small {
            let _: () = msg_send![window, deminiaturize: Option::<&AnyObject>::None];
        }
    }
    show(window);
    is_active()
}

/// Whether this application is the active one.
pub(crate) fn is_active() -> bool {
    // SAFETY: NSApplication.h `active` is a read-only BOOL property.
    unsafe { msg_send![&*app(), isActive] }
}

/// Lets another process of this application take the focus from this one
/// (macOS 14 and newer: `-yieldActivationToApplicationWithBundleIdentifier:`
/// with our own bundle identifier); nothing on older systems. Called right
/// after the person's key press or click in this process, before the other
/// process is asked to come forward.
pub(crate) fn yield_activation() {
    let a = app();
    let id = ns_string(crabitty_brand::APP_ID);
    // SAFETY: NSApplication.h (macOS 14)
    // `-yieldActivationToApplicationWithBundleIdentifier:` takes an
    // NSString; `respondsToSelector:` guards older systems.
    unsafe {
        let ok: bool = msg_send![
            &*a,
            respondsToSelector: sel!(yieldActivationToApplicationWithBundleIdentifier:)
        ];
        if ok {
            let _: () = msg_send![&*a, yieldActivationToApplicationWithBundleIdentifier: &*id];
        }
    }
}

/// Closes `window` without asking (`close`, not `performClose:`).
pub(crate) fn close(window: &AnyObject) {
    // SAFETY: NSWindow.h `-close` takes nothing; the window is not
    // released when closed (`new_window`).
    unsafe {
        let _: () = msg_send![window, close];
    }
}

/// The window's title.
pub(crate) fn set_title(window: &AnyObject, title: &str) {
    // SAFETY: NSWindow.h `title` is a copied NSString property.
    unsafe {
        let _: () = msg_send![window, setTitle: &*ns_string(title)];
    }
}

/// The window's backing scale factor.
pub(crate) fn backing_scale(window: &AnyObject) -> f64 {
    // SAFETY: NSWindow.h `-backingScaleFactor` returns CGFloat.
    unsafe { msg_send![window, backingScaleFactor] }
}

/// The window's number (for the system's window list).
pub(crate) fn window_number(window: &AnyObject) -> isize {
    // SAFETY: NSWindow.h `windowNumber` is NSInteger.
    unsafe { msg_send![window, windowNumber] }
}

/// Whether the window has the keyboard.
pub(crate) fn is_key(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `keyWindow` (getter `isKeyWindow`) is BOOL.
    unsafe { msg_send![window, isKeyWindow] }
}

/// Whether any part of the window can be seen.
pub(crate) fn is_visible(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `occlusionState` is NSWindowOcclusionState
    // (NSUInteger).
    let state: usize = unsafe { msg_send![window, occlusionState] };
    state & OCCLUSION_VISIBLE != 0
}

/// Whether the window fills the screen.
pub(crate) fn is_full_screen(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `styleMask` is NSWindowStyleMask (NSUInteger).
    let mask: usize = unsafe { msg_send![window, styleMask] };
    mask & STYLE_FULL_SCREEN != 0
}

/// Whether the window is zoomed (the green button's state).
pub(crate) fn is_zoomed(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `zoomed` (getter `isZoomed`) is BOOL.
    unsafe { msg_send![window, isZoomed] }
}

/// Sends `selector` with a nil sender to `window` (`toggleFullScreen:`,
/// `performMiniaturize:`, `performZoom:`).
pub(crate) fn window_action(window: &AnyObject, selector: Sel) {
    // SAFETY: the selectors the callers pass are NSWindow actions declared
    // in NSWindow.h (`toggleFullScreen:`, `performMiniaturize:`,
    // `performZoom:`, `performClose:`), each taking one `id` sender (nil
    // allowed) and returning void: the message is sent as such, with a
    // null object pointer and no result. (Sent through
    // `performSelector:withObject:`, whose result for a void method is
    // undefined, the result was retained as an object.)
    unsafe {
        let _: () = objc2::runtime::MessageReceiver::send_message(
            window,
            selector,
            (std::ptr::null_mut::<AnyObject>(),),
        );
    }
}

/// Sets the content area to `width` by `height` points.
pub(crate) fn set_content_size(window: &AnyObject, width: f64, height: f64) {
    // SAFETY: NSWindow.h `-setContentSize:` takes NSSize.
    unsafe {
        let _: () = msg_send![window, setContentSize: NSSize::new(width, height)];
    }
}

/// Sets the smallest content area.
pub(crate) fn set_content_min_size(window: &AnyObject, width: f64, height: f64) {
    // SAFETY: NSWindow.h `contentMinSize` is an NSSize property.
    unsafe {
        let _: () = msg_send![window, setContentMinSize: NSSize::new(width, height)];
    }
}

/// The view's size in points.
pub(crate) fn view_size(view: &AnyObject) -> (f64, f64) {
    // SAFETY: NSView.h `bounds` is an NSRect property.
    let r: NSRect = unsafe { msg_send![view, bounds] };
    (r.size.width, r.size.height)
}

/// A rectangle of the view (points, flipped) in screen coordinates.
pub(crate) fn view_rect_to_screen(
    view: &AnyObject,
    window: &AnyObject,
    rect: (f64, f64, f64, f64),
) -> NSRect {
    let r = NSRect::new(NSPoint::new(rect.0, rect.1), NSSize::new(rect.2, rect.3));
    // SAFETY: NSView.h `-convertRect:toView:` takes NSRect and a view (nil:
    // the window's base coordinates) and returns NSRect; NSWindow.h
    // `-convertRectToScreen:` takes and returns NSRect.
    unsafe {
        let in_window: NSRect = msg_send![view, convertRect: r, toView: Option::<&AnyObject>::None];
        msg_send![window, convertRectToScreen: in_window]
    }
}

/// The location of a mouse event in the view (points, flipped).
pub(crate) fn event_location(view: &AnyObject, event: &AnyObject) -> (f64, f64) {
    // SAFETY: NSEvent.h `locationInWindow` is NSPoint; NSView.h
    // `-convertPoint:fromView:` takes NSPoint and a view (nil: the window)
    // and returns NSPoint.
    unsafe {
        let p: NSPoint = msg_send![event, locationInWindow];
        let v: NSPoint = msg_send![view, convertPoint: p, fromView: Option::<&AnyObject>::None];
        (v.x, v.y)
    }
}

/// What a key event says (`keyCode`, `modifierFlags`, the characters with
/// no modifiers and with Shift, `isARepeat`).
pub(crate) fn raw_key(event: &AnyObject) -> crate::keys::RawKey {
    // SAFETY: NSEvent.h: `keyCode` is unsigned short, `modifierFlags`
    // NSEventModifierFlags (NSUInteger), `isARepeat` BOOL;
    // `-charactersByApplyingModifiers:` (macOS 10.15) takes
    // NSEventModifierFlags and returns an NSString or nil. All are valid for
    // key-down and key-up events, the only ones passed here.
    unsafe {
        let code: u16 = msg_send![event, keyCode];
        let flags: usize = msg_send![event, modifierFlags];
        let repeat: bool = msg_send![event, isARepeat];
        let plain: Option<Retained<NSString>> =
            msg_send![event, charactersByApplyingModifiers: 0usize];
        let shifted: Option<Retained<NSString>> = msg_send![
            event,
            charactersByApplyingModifiers: crate::keys::flag::SHIFT as usize
        ];
        crate::keys::RawKey {
            code,
            flags: flags as u64,
            plain: plain.map(|s| s.to_string()).unwrap_or_default(),
            shifted: shifted.map(|s| s.to_string()).unwrap_or_default(),
            repeat,
        }
    }
}

/// `keyCode` and `modifierFlags` of a `flagsChanged:` event.
pub(crate) fn flags_event(event: &AnyObject) -> (u16, u64) {
    // SAFETY: NSEvent.h, as in `raw_key`; both are valid for flagsChanged.
    unsafe {
        let code: u16 = msg_send![event, keyCode];
        let flags: usize = msg_send![event, modifierFlags];
        (code, flags as u64)
    }
}

/// `modifierFlags` of any event.
pub(crate) fn event_flags(event: &AnyObject) -> u64 {
    // SAFETY: NSEvent.h `modifierFlags` is NSEventModifierFlags.
    let f: usize = unsafe { msg_send![event, modifierFlags] };
    f as u64
}

/// `buttonNumber` and `clickCount` of a mouse event.
pub(crate) fn mouse_facts(event: &AnyObject) -> (isize, isize) {
    // SAFETY: NSEvent.h: both are NSInteger and valid for mouse-down,
    // mouse-up and dragged events, the only ones passed here.
    unsafe {
        let button: isize = msg_send![event, buttonNumber];
        let clicks: isize = msg_send![event, clickCount];
        (button, clicks)
    }
}

/// The deltas of a scroll event.
pub(crate) fn scroll_facts(event: &AnyObject) -> crate::mouse::RawScroll {
    // SAFETY: NSEvent.h: `scrollingDeltaX`/`Y` are CGFloat,
    // `hasPreciseScrollingDeltas` BOOL, valid for scroll-wheel events.
    unsafe {
        crate::mouse::RawScroll {
            dx: msg_send![event, scrollingDeltaX],
            dy: msg_send![event, scrollingDeltaY],
            precise: msg_send![event, hasPreciseScrollingDeltas],
        }
    }
}

/// Whether a scroll event ends its gesture or its momentum.
pub(crate) fn scroll_ended(event: &AnyObject) -> bool {
    // SAFETY: NSEvent.h: `phase` and `momentumPhase` are NSEventPhase
    // (NSUInteger); 8 is Ended, 16 Cancelled.
    let (phase, momentum): (usize, usize) =
        unsafe { (msg_send![event, phase], msg_send![event, momentumPhase]) };
    (phase | momentum) & (8 | 16) != 0
}

/// Writes `text` to the general pasteboard.
pub(crate) fn pasteboard_set(text: &str) {
    // SAFETY: NSPasteboard.h: `+generalPasteboard` returns the pasteboard,
    // `-clearContents` returns NSInteger, `-setString:forType:` takes two
    // NSStrings and returns BOOL. `NSPasteboardTypeString` is the UTI
    // "public.utf8-plain-text" (NSPasteboard.h).
    unsafe {
        let pb: Retained<AnyObject> = msg_send![class!(NSPasteboard), generalPasteboard];
        let _: isize = msg_send![&*pb, clearContents];
        let ty = ns_string("public.utf8-plain-text");
        let _: bool = msg_send![&*pb, setString: &*ns_string(text), forType: &*ty];
    }
}

/// The text on the general pasteboard, if any.
pub(crate) fn pasteboard_get() -> Option<String> {
    // SAFETY: NSPasteboard.h `-stringForType:` takes an NSString and returns
    // an NSString or nil.
    unsafe {
        let pb: Retained<AnyObject> = msg_send![class!(NSPasteboard), generalPasteboard];
        let ty = ns_string("public.utf8-plain-text");
        let s: Option<Retained<NSString>> = msg_send![&*pb, stringForType: &*ty];
        s.map(|s| s.to_string())
    }
}

/// Shows the pointer `name` (an `NSCursor` class method), or hides it until
/// the mouse moves.
pub(crate) fn set_cursor(name: Option<&str>) {
    match name.and_then(|n| {
        let sel = Sel::register(&std::ffi::CString::new(n).ok()?);
        Some(sel)
    }) {
        Some(sel) => {
            let cls: &AnyClass = class!(NSCursor);
            // SAFETY: the names come from `mouse::cursor`, each an NSCursor
            // class method of NSCursor.h taking nothing and returning an
            // NSCursor; `respondsToSelector:` guards a name that a system
            // lacks. `-set` takes nothing.
            unsafe {
                let ok: bool = msg_send![cls, respondsToSelector: sel];
                if !ok {
                    return;
                }
                let c: Option<Retained<AnyObject>> = msg_send![cls, performSelector: sel];
                if let Some(c) = c {
                    let _: () = msg_send![&*c, set];
                }
            }
        }
        // SAFETY: NSCursor.h `+setHiddenUntilMouseMoves:` takes BOOL.
        None => unsafe {
            let _: () = msg_send![class!(NSCursor), setHiddenUntilMouseMoves: true];
        },
    }
}

/// Opens `uri` with its handler (`NSWorkspace openURL:`). The caller checked
/// the scheme.
pub(crate) fn open_url(uri: &str) -> bool {
    // SAFETY: NSURL.h `+URLWithString:` takes an NSString and returns an
    // NSURL or nil; NSWorkspace.h `+sharedWorkspace` returns the workspace,
    // `-openURL:` takes an NSURL and returns BOOL.
    unsafe {
        let url: Option<Retained<AnyObject>> =
            msg_send![class!(NSURL), URLWithString: &*ns_string(uri)];
        let Some(url) = url else { return false };
        let ws: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*ws, openURL: &*url]
    }
}

/// Opens the local file `path` with its handler. While a test drives the
/// app the file is recorded instead (`scripted::files_opened`): a test
/// never opens an editor on the machine it runs on.
pub(crate) fn open_file(path: &std::path::Path) -> bool {
    if super::testing::active() {
        super::scripted::file_opened(path);
        return true;
    }
    // SAFETY: NSURL.h `+fileURLWithPath:` takes an NSString and returns an
    // NSURL; NSWorkspace.h `-openURL:` as above.
    unsafe {
        let p = ns_string(&path.to_string_lossy());
        let url: Retained<AnyObject> = msg_send![class!(NSURL), fileURLWithPath: &*p];
        let ws: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*ws, openURL: &*url]
    }
}

/// Shows `path` selected in a Finder window.
pub(crate) fn reveal(path: &std::path::Path) -> bool {
    // SAFETY: NSWorkspace.h `-selectFile:inFileViewerRootedAtPath:` takes
    // two NSStrings (an empty root: the Finder decides) and returns BOOL.
    unsafe {
        let ws: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let p = ns_string(&path.to_string_lossy());
        let root = ns_string("");
        msg_send![&*ws, selectFile: &*p, inFileViewerRootedAtPath: &*root]
    }
}

/// The system's alert sound.
pub(crate) fn beep() {
    // SAFETY: NSGraphics.h `void NSBeep(void)`.
    unsafe { NSBeep() }
}

/// Bounces the Dock icon once (an application in the background).
pub(crate) fn request_attention() {
    // SAFETY: NSApplication.h `-requestUserAttention:` takes
    // NSRequestUserAttentionType (NSUInteger) and returns NSInteger.
    unsafe {
        let _: isize = msg_send![&*app(), requestUserAttention: ATTENTION_INFORMATIONAL];
    }
}

/// The standard About panel with the product's name, version and credit.
pub(crate) fn about_panel(version: &str) {
    let keys = [
        ns_string("ApplicationName"),
        ns_string("ApplicationVersion"),
        ns_string("Version"),
    ];
    let values = [
        ns_string(crabitty_brand::PRODUCT_NAME),
        ns_string(version),
        ns_string(crabitty_brand::BUILD_ID),
    ];
    let k: Vec<*const AnyObject> = keys
        .iter()
        .map(|s| Retained::as_ptr(s).cast::<AnyObject>())
        .collect();
    let v: Vec<*const AnyObject> = values
        .iter()
        .map(|s| Retained::as_ptr(s).cast::<AnyObject>())
        .collect();
    // SAFETY: NSDictionary.h `+dictionaryWithObjects:forKeys:count:` takes
    // two C arrays of `count` objects (alive in `keys` and `values` for the
    // call; the dictionary retains them) and NSUInteger; NSApplication.h
    // `-orderFrontStandardAboutPanelWithOptions:` takes an NSDictionary
    // whose keys are the documented option names used here.
    unsafe {
        let dict: Retained<AnyObject> = msg_send![
            class!(NSDictionary),
            dictionaryWithObjects: v.as_ptr(),
            forKeys: k.as_ptr(),
            count: k.len()
        ];
        let _: () = msg_send![&*app(), orderFrontStandardAboutPanelWithOptions: &*dict];
        let _: () = msg_send![&*app(), activateIgnoringOtherApps: true];
    }
}

/// What a person answered to an alert.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AlertAnswer {
    /// The button's response (`NSAlertFirstButtonReturn` and on).
    pub response: isize,
    /// The tick box was set.
    pub ticked: bool,
    /// The text field's text.
    pub field: Option<String>,
}

/// Shows `spec` as a modal alert and returns the answer. Runs a modal
/// loop: never call it while a window's state is borrowed.
pub(crate) fn run_alert(_mtm: MainThreadMarker, spec: &AlertSpec) -> AlertAnswer {
    // SAFETY: NSAlert.h: `-init`; `messageText` and `informativeText` are
    // NSString properties; `-addButtonWithTitle:` takes an NSString and
    // returns the NSButton; NSButton.h `hasDestructiveAction` (macOS 11) is
    // BOOL; `showsSuppressionButton` BOOL and `suppressionButton` the
    // NSButton whose `title` is an NSString and `state` an NSInteger (1 =
    // on); `accessoryView` an NSView. NSTextField.h
    // `+textFieldWithString:` takes an NSString. NSView `setFrame:` takes
    // NSRect. `-runModal` returns NSModalResponse (NSInteger). NSControl
    // `stringValue` is an NSString and NSTextField.h `placeholderString` a
    // nullable NSString. NSAlert.h `window` is the alert's NSWindow, whose
    // `initialFirstResponder` (NSWindow.h) is an NSView.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSAlert), alloc];
        let alert: Retained<AnyObject> = msg_send![alloc, init];
        let _: () = msg_send![&*alert, setMessageText: &*ns_string(&spec.message)];
        let _: () = msg_send![&*alert, setInformativeText: &*ns_string(&spec.informative)];
        for (i, title) in spec.buttons.iter().enumerate() {
            let b: Retained<AnyObject> = msg_send![&*alert, addButtonWithTitle: &*ns_string(title)];
            if spec.destructive == Some(i) {
                let ok: bool = msg_send![&*b, respondsToSelector: sel!(setHasDestructiveAction:)];
                if ok {
                    let _: () = msg_send![&*b, setHasDestructiveAction: true];
                }
            }
        }
        if let Some(tick) = &spec.tick {
            let _: () = msg_send![&*alert, setShowsSuppressionButton: true];
            let b: Retained<AnyObject> = msg_send![&*alert, suppressionButton];
            let _: () = msg_send![&*b, setTitle: &*ns_string(tick)];
        }
        let mut field: Option<Retained<AnyObject>> = None;
        if let Some((label, text)) = &spec.field {
            let f: Retained<AnyObject> =
                msg_send![class!(NSTextField), textFieldWithString: &*ns_string(text)];
            let _: () = msg_send![
                &*f,
                setFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 24.0))
            ];
            let _: () = msg_send![&*f, setPlaceholderString: &*ns_string(label)];
            let _: () = msg_send![&*alert, setAccessoryView: &*f];
            // The name can be typed at once, without a click in the field
            // first.
            let window: Retained<AnyObject> = msg_send![&*alert, window];
            let _: () = msg_send![&*window, setInitialFirstResponder: &*f];
            field = Some(f);
        }
        // Under a test: the alert is recorded and a scripted answer, when
        // the test set one, is given from inside the modal loop. Nothing of
        // this happens in the app.
        let watch = super::testing::active().then(|| {
            let message: Retained<NSString> = msg_send![&*alert, messageText];
            let informative: Retained<NSString> = msg_send![&*alert, informativeText];
            let (index, answer) = super::scripted::alert_opened(super::scripted::AlertShown {
                message: message.to_string(),
                informative: informative.to_string(),
                tick: spec.tick.as_ref().map(|_| {
                    let b: Retained<AnyObject> = msg_send![&*alert, suppressionButton];
                    let t: Retained<NSString> = msg_send![&*b, title];
                    t.to_string()
                }),
                field: field.as_ref().map(|f| {
                    let t: Retained<NSString> = msg_send![&**f, stringValue];
                    t.to_string()
                }),
                field_label: field.as_ref().map(|f| {
                    let t: Option<Retained<NSString>> = msg_send![&**f, placeholderString];
                    t.map(|t| t.to_string()).unwrap_or_default()
                }),
                ..Default::default()
            });
            let (alert, field) = (alert.clone(), field.clone());
            let started = Instant::now();
            let seen = Cell::new(false);
            let timer = repeat_in_modal_loops(move || {
                alert_tick(
                    &alert,
                    field.as_deref(),
                    index,
                    answer.as_ref(),
                    started,
                    &seen,
                )
            });
            (index, timer)
        });
        let response: isize = msg_send![&*alert, runModal];
        if let Some((_, timer)) = &watch {
            stop_timer(timer);
        }
        let ticked = if spec.tick.is_some() {
            let b: Retained<AnyObject> = msg_send![&*alert, suppressionButton];
            let state: isize = msg_send![&*b, state];
            state == 1
        } else {
            false
        };
        let field = field.map(|f| {
            let s: Retained<NSString> = msg_send![&*f, stringValue];
            s.to_string()
        });
        if let Some((index, _)) = watch {
            let typed = field.clone();
            super::scripted::alert_update(index, |a| {
                a.response = Some(response);
                a.ticked = ticked;
                a.typed = typed;
            });
        }
        AlertAnswer {
            response,
            ticked,
            field,
        }
    }
}

/// One turn of the timer a test's alert runs (see `mac::scripted`): the
/// first time the alert is on screen its buttons are read back; then a
/// scripted answer, when there is one, sets the tick box and the field and
/// clicks its button. Returns whether the timer goes on.
fn alert_tick(
    alert: &AnyObject,
    field: Option<&AnyObject>,
    index: usize,
    answer: Option<&super::scripted::Scripted>,
    started: Instant,
    seen: &Cell<bool>,
) -> bool {
    // SAFETY: NSAlert.h: `window` is the alert's NSWindow and `buttons` an
    // NSArray of the NSButtons added, in order; NSWindow.h `windowNumber`
    // is NSInteger (0 or less before it is on screen); NSArray `count`
    // NSUInteger and `-objectAtIndex:` an object; NSButton.h `title` and
    // `keyEquivalent` are NSStrings and `hasDestructiveAction` (macOS 11)
    // BOOL, guarded by `respondsToSelector:`; `state` NSInteger (1 = on);
    // NSControl `stringValue` NSString; NSButton `-performClick:` takes
    // a sender (nil) and sends the button's action as a click does, which
    // for an alert's button ends `runModal` with the button's tag
    // (`NSAlertFirstButtonReturn` and on). NSApplication.h
    // `-stopModalWithCode:` takes NSModalResponse.
    unsafe {
        let window: Retained<AnyObject> = msg_send![alert, window];
        let buttons: Retained<AnyObject> = msg_send![alert, buttons];
        let count: usize = msg_send![&*buttons, count];
        if !seen.get() {
            let number: isize = msg_send![&*window, windowNumber];
            if number <= 0 && started.elapsed() < super::scripted::SHOWN_WAIT {
                return true;
            }
            let mut titles = Vec::with_capacity(count);
            let mut keys = Vec::with_capacity(count);
            let mut destructive = Vec::with_capacity(count);
            for i in 0..count {
                let b: Retained<AnyObject> = msg_send![&*buttons, objectAtIndex: i];
                let t: Retained<NSString> = msg_send![&*b, title];
                let k: Retained<NSString> = msg_send![&*b, keyEquivalent];
                let can: bool = msg_send![&*b, respondsToSelector: sel!(hasDestructiveAction)];
                let mut d = false;
                if can {
                    d = msg_send![&*b, hasDestructiveAction];
                }
                titles.push(t.to_string());
                keys.push(k.to_string());
                destructive.push(d);
            }
            super::scripted::alert_update(index, |a| {
                a.number = number;
                a.buttons = titles;
                a.keys = keys;
                a.destructive = destructive;
            });
            seen.set(true);
        }
        let Some(answer) = answer else {
            return false;
        };
        if answer.shot
            && !super::scripted::shot_released()
            && started.elapsed() < super::scripted::SHOT_WAIT
        {
            return true;
        }
        if answer.tick {
            let shows: bool = msg_send![alert, showsSuppressionButton];
            if shows {
                let b: Retained<AnyObject> = msg_send![alert, suppressionButton];
                let _: () = msg_send![&*b, setState: 1isize];
            }
        }
        if let (Some(f), Some(text)) = (field, &answer.field) {
            let _: () = msg_send![f, setStringValue: &*ns_string(text)];
        }
        if answer.press < count {
            let b: Retained<AnyObject> = msg_send![&*buttons, objectAtIndex: answer.press];
            let _: () = msg_send![&*b, performClick: Option::<&AnyObject>::None];
        } else {
            // No such button: the alert ends as Cancel would, so that the
            // test goes on and says what it saw.
            let _: () = msg_send![&*app(), stopModalWithCode: 0isize];
        }
        // The click came from a timer, not an event: the modal loop sees
        // that it was told to stop once the next event arrives.
        post_wake(&app());
        false
    }
}

/// [`post_wake`] for the application (a menu closed from a timer).
pub(crate) fn wake_loops() {
    post_wake(&app());
}

/// Calls `tick` on the main thread about ten times a second until it
/// returns `false` or the timer is stopped ([`stop_timer`]): also while a
/// modal alert or a menu runs its own loop, whose run loop modes the timer
/// is in. Only a test's alerts and menus use it (`mac::scripted`).
pub(crate) fn repeat_in_modal_loops(tick: impl Fn() -> bool + 'static) -> Retained<AnyObject> {
    let block = RcBlock::new(move |timer: *mut AnyObject| {
        if tick() {
            return;
        }
        // SAFETY: NSTimer.h `-invalidate` takes nothing; `timer` is the
        // live timer that calls the block (nil is never passed).
        unsafe {
            if let Some(t) = timer.as_ref() {
                let _: () = msg_send![t, invalidate];
            }
        }
    });
    // SAFETY: NSTimer.h `+timerWithTimeInterval:repeats:block:` (macOS
    // 10.12) takes NSTimeInterval, BOOL and a block `void (^)(NSTimer *)`,
    // which it copies, and returns an autoreleased timer not yet scheduled;
    // NSRunLoop.h `+mainRunLoop` returns the main thread's run loop and
    // `-addTimer:forMode:` takes the timer and an NSRunLoopMode (NSString),
    // also for more than one mode. The three modes are NSString constants
    // of Foundation and AppKit.
    unsafe {
        let timer: Retained<AnyObject> = msg_send![
            class!(NSTimer),
            timerWithTimeInterval: 0.1f64,
            repeats: true,
            block: &*block
        ];
        let run_loop: Retained<AnyObject> = msg_send![class!(NSRunLoop), mainRunLoop];
        for mode in [
            objc2_foundation::NSRunLoopCommonModes,
            NSModalPanelRunLoopMode,
            NSEventTrackingRunLoopMode,
        ] {
            let _: () = msg_send![&*run_loop, addTimer: &*timer, forMode: mode];
        }
        timer
    }
}

/// Stops a timer of [`repeat_in_modal_loops`] (again is harmless).
pub(crate) fn stop_timer(timer: &AnyObject) {
    // SAFETY: NSTimer.h `-invalidate` takes nothing.
    unsafe {
        let _: () = msg_send![timer, invalidate];
    }
}

/// Takes the keyboard from the control of `window` that has it: the
/// window itself becomes the first responder (tests).
pub(crate) fn clear_first_responder(window: &AnyObject) {
    // SAFETY: NSWindow.h `-makeFirstResponder:` takes a nullable
    // NSResponder (nil: the window itself) and returns BOOL.
    unsafe {
        let _: bool = msg_send![window, makeFirstResponder: Option::<&AnyObject>::None];
    }
}

/// The view's tooltip (`toolTip`, an NSString property of NSView); `None`
/// takes it away.
pub(crate) fn set_tooltip(view: &AnyObject, text: Option<&str>) {
    let s = text.map(ns_string);
    // SAFETY: NSView.h `toolTip` is a copied, nullable NSString property.
    unsafe {
        let _: () = msg_send![view, setToolTip: s.as_deref()];
    }
}

/// Lets `view` take dropped files and text, and the tab drags of this
/// process (`crate::drag`).
pub(crate) fn accept_drops(view: &AnyObject) {
    let types = [
        ns_string("public.file-url"),
        ns_string("public.utf8-plain-text"),
        ns_string(&crate::drag::pasteboard_type()),
    ];
    let ptrs: Vec<*const AnyObject> = types
        .iter()
        .map(|s| Retained::as_ptr(s).cast::<AnyObject>())
        .collect();
    // SAFETY: NSArray.h `+arrayWithObjects:count:` takes a C array of
    // `count` objects (alive in `types` for the call; the array retains
    // them); NSView.h `-registerForDraggedTypes:` takes an NSArray of
    // pasteboard type strings.
    unsafe {
        let array: Retained<AnyObject> = msg_send![
            class!(NSArray),
            arrayWithObjects: ptrs.as_ptr(),
            count: ptrs.len()
        ];
        let _: () = msg_send![view, registerForDraggedTypes: &*array];
    }
}

/// What a drag carries: the paths of its local files, else its text.
pub(crate) fn dragged(info: &AnyObject) -> (Vec<String>, Option<String>) {
    let mut paths = Vec::new();
    // SAFETY: NSDragging.h `draggingPasteboard` (of the `NSDraggingInfo`
    // AppKit passes to `performDragOperation:`) is an NSPasteboard;
    // NSPasteboard.h `-readObjectsForClasses:options:` takes an NSArray of
    // classes and a dictionary (nil) and returns an NSArray or nil;
    // NSArray `count` NSUInteger, `objectAtIndex:` an object; NSURL.h
    // `fileURL` (getter `isFileURL`) BOOL and `path` an NSString or nil;
    // `-stringForType:` as in `pasteboard_get`.
    unsafe {
        let pb: Retained<AnyObject> = msg_send![info, draggingPasteboard];
        let classes: Retained<AnyObject> =
            msg_send![class!(NSArray), arrayWithObject: class!(NSURL)];
        let urls: Option<Retained<AnyObject>> = msg_send![
            &*pb,
            readObjectsForClasses: &*classes,
            options: Option::<&AnyObject>::None
        ];
        if let Some(urls) = urls {
            let n: usize = msg_send![&*urls, count];
            for i in 0..n.min(1024) {
                let u: Retained<AnyObject> = msg_send![&*urls, objectAtIndex: i];
                let file: bool = msg_send![&*u, isFileURL];
                if !file {
                    continue;
                }
                let p: Option<Retained<NSString>> = msg_send![&*u, path];
                if let Some(p) = p {
                    paths.push(p.to_string());
                }
            }
        }
        let text = if paths.is_empty() {
            let ty = ns_string("public.utf8-plain-text");
            let s: Option<Retained<NSString>> = msg_send![&*pb, stringForType: &*ty];
            s.map(|s| s.to_string())
        } else {
            None
        };
        (paths, text)
    }
}

/// What a drag over a view carries of a tab drag: `None` when it has no
/// item of the private type (files, text); else whether it comes from this
/// process (AppKit names no source for another application's drag) and the
/// token (empty when it is too long to be ours).
pub(crate) fn tab_drag_payload(info: &AnyObject) -> Option<(bool, String)> {
    let ty = ns_string(&crate::drag::pasteboard_type());
    // SAFETY: NSDragging.h (NSDraggingInfo, which AppKit passes to the
    // destination's methods): `draggingSource` is a nullable object, nil
    // for a drag of another application; `draggingPasteboard` an
    // NSPasteboard. NSPasteboard.h `-stringForType:` takes an NSString and
    // returns an NSString or nil. NSString.h `length` is NSUInteger.
    unsafe {
        let pb: Retained<AnyObject> = msg_send![info, draggingPasteboard];
        let s: Option<Retained<NSString>> = msg_send![&*pb, stringForType: &*ty];
        let s = s?;
        let source: Option<Retained<AnyObject>> = msg_send![info, draggingSource];
        let len: usize = msg_send![&*s, length];
        let token = if len > crate::drag::TOKEN_MAX {
            String::new()
        } else {
            s.to_string()
        };
        Some((source.is_some(), token))
    }
}

/// Where a drag is over `view` (points, flipped).
pub(crate) fn dragging_location(view: &AnyObject, info: &AnyObject) -> (f64, f64) {
    // SAFETY: NSDragging.h `draggingLocation` is an NSPoint in the window's
    // base coordinates; NSView.h `-convertPoint:fromView:` as in
    // `event_location`.
    unsafe {
        let p: NSPoint = msg_send![info, draggingLocation];
        let v: NSPoint = msg_send![view, convertPoint: p, fromView: Option::<&AnyObject>::None];
        (v.x, v.y)
    }
}

/// Begins a dragging session from `view` for the mouse `event` under way
/// (the press or the drag that left the tab strip), with one item of the
/// private type `ty` that holds `token` only, and a picture of the tab
/// titled `title` centred at (`x`, `y`) points of the view. `view` is the
/// session's source (it conforms to `NSDraggingSource`, `view.rs`).
/// Returns whether AppKit began it.
pub(crate) fn begin_tab_drag(
    view: &AnyObject,
    event: &AnyObject,
    ty: &str,
    token: &str,
    title: &str,
    at: (f64, f64),
) -> bool {
    let picture = tab_picture(title);
    let (w, h) = picture
        .as_ref()
        .map_or((120.0, 24.0), |(_, s)| (s.width, s.height));
    let frame = NSRect::new(
        NSPoint::new(at.0 - w / 2.0, at.1 - h / 2.0),
        NSSize::new(w, h),
    );
    // SAFETY: NSPasteboardItem.h `-init` returns an item (`init` family),
    // `-setString:forType:` takes two NSStrings and returns BOOL.
    // NSDraggingItem.h `-initWithPasteboardWriter:` takes an object that
    // conforms to NSPasteboardWriting (an NSPasteboardItem does) and returns
    // the item (`init` family); `-setDraggingFrame:contents:` takes NSRect
    // (the view's coordinates) and a nullable object (an NSImage). NSArray.h
    // `+arrayWithObject:` takes an object. NSView.h
    // `-beginDraggingSessionWithItems:event:source:` takes an NSArray of
    // NSDraggingItem, the mouse event that began the drag and the source,
    // and returns the NSDraggingSession; NSDraggingSession.h
    // `animatesToStartingPositionsOnCancelOrFail` is a BOOL property.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSPasteboardItem), alloc];
        let item: Option<Retained<AnyObject>> = msg_send![alloc, init];
        let Some(item) = item else {
            return false;
        };
        let set: bool = msg_send![&*item, setString: &*ns_string(token), forType: &*ns_string(ty)];
        if !set {
            return false;
        }
        let alloc: Allocated<AnyObject> = msg_send![class!(NSDraggingItem), alloc];
        let dragging: Option<Retained<AnyObject>> =
            msg_send![alloc, initWithPasteboardWriter: &*item];
        let Some(dragging) = dragging else {
            return false;
        };
        let contents: Option<&AnyObject> = picture.as_ref().map(|(i, _)| &**i);
        let _: () = msg_send![&*dragging, setDraggingFrame: frame, contents: contents];
        let items: Retained<AnyObject> = msg_send![class!(NSArray), arrayWithObject: &*dragging];
        let session: Option<Retained<AnyObject>> = msg_send![
            view,
            beginDraggingSessionWithItems: &*items,
            event: event,
            source: view
        ];
        let Some(session) = session else {
            return false;
        };
        // A tab released outside every window becomes a window there; its
        // picture does not slide back first.
        let _: () = msg_send![&*session, setAnimatesToStartingPositionsOnCancelOrFail: false];
        true
    }
}

/// The picture a tab drag shows: `title` in white on a small rounded
/// rectangle of the system's accent colour, and its size in points.
fn tab_picture(title: &str) -> Option<(Retained<AnyObject>, NSSize)> {
    const PAD_X: f64 = 10.0;
    const PAD_Y: f64 = 4.0;
    const MAX_W: f64 = 320.0;
    let text = ns_string(title);
    // SAFETY: NSFont.h `+systemFontOfSize:` takes CGFloat and returns a
    // nullable font. NSColor.h `+whiteColor`, `+controlAccentColor` (macOS
    // 10.14) return colours, `-colorWithAlphaComponent:` takes CGFloat and
    // returns a colour, `-setFill` takes nothing. NSDictionary.h
    // `+dictionaryWithObjects:forKeys:count:` takes two C arrays of `count`
    // objects (alive for the call; the dictionary retains them); the keys
    // are AppKit's attribute name constants. NSStringDrawing.h (AppKit)
    // `-sizeWithAttributes:` takes a dictionary and returns NSSize,
    // `-drawAtPoint:withAttributes:` takes NSPoint and a dictionary.
    // NSImage.h `-initWithSize:` takes NSSize and returns the image (`init`
    // family); `-lockFocus` and `-unlockFocus` take nothing and make the
    // image the place drawn into between them (on this thread). NSBezierPath.h
    // `+bezierPathWithRoundedRect:xRadius:yRadius:` takes NSRect and two
    // CGFloat and returns a path, `-fill` takes nothing.
    unsafe {
        let font: Option<Retained<AnyObject>> =
            msg_send![class!(NSFont), systemFontOfSize: 12.0f64];
        let font = font?;
        let white: Retained<AnyObject> = msg_send![class!(NSColor), whiteColor];
        let font_key: &NSString = NSFontAttributeName;
        let color_key: &NSString = NSForegroundColorAttributeName;
        let keys: [*const AnyObject; 2] = [
            (font_key as *const NSString).cast::<AnyObject>(),
            (color_key as *const NSString).cast::<AnyObject>(),
        ];
        let values: [*const AnyObject; 2] = [Retained::as_ptr(&font), Retained::as_ptr(&white)];
        let attrs: Option<Retained<AnyObject>> = msg_send![
            class!(NSDictionary),
            dictionaryWithObjects: values.as_ptr(),
            forKeys: keys.as_ptr(),
            count: 2usize
        ];
        let attrs = attrs?;
        let size: NSSize = msg_send![&*text, sizeWithAttributes: &*attrs];
        let w = (size.width + 2.0 * PAD_X).clamp(24.0, MAX_W).ceil();
        let h = (size.height + 2.0 * PAD_Y).ceil();
        let alloc: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
        let image: Option<Retained<AnyObject>> = msg_send![alloc, initWithSize: NSSize::new(w, h)];
        let image = image?;
        let accent: Retained<AnyObject> = msg_send![class!(NSColor), controlAccentColor];
        let fill: Retained<AnyObject> = msg_send![&*accent, colorWithAlphaComponent: 0.92f64];
        let _: () = msg_send![&*image, lockFocus];
        let path: Retained<AnyObject> = msg_send![
            class!(NSBezierPath),
            bezierPathWithRoundedRect: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
            xRadius: 6.0f64,
            yRadius: 6.0f64
        ];
        let _: () = msg_send![&*fill, setFill];
        let _: () = msg_send![&*path, fill];
        let _: () = msg_send![
            &*text,
            drawAtPoint: NSPoint::new(PAD_X, PAD_Y),
            withAttributes: &*attrs
        ];
        let _: () = msg_send![&*image, unlockFocus];
        Some((image, NSSize::new(w, h)))
    }
}

/// Whether the event AppKit handles now is the Escape key pressed
/// (`kVK_Escape`, 0x35).
pub(crate) fn escape_now() -> bool {
    // SAFETY: NSApplication.h `currentEvent` is a nullable NSEvent; NSEvent.h
    // `type` is NSEventType (NSUInteger; 10 is a key press), `keyCode`
    // unsigned short, read only for a key press. `type` is a Rust keyword,
    // so its selector is registered by name.
    unsafe {
        let e: Option<Retained<AnyObject>> = msg_send![&*app(), currentEvent];
        let Some(e) = e else {
            return false;
        };
        let ty: usize =
            objc2::runtime::MessageReceiver::send_message(&*e, Sel::register(c"type"), ());
        if ty != 10 {
            return false;
        }
        let code: u16 = msg_send![&*e, keyCode];
        code == 0x35
    }
}

/// Whether the left mouse button is held now.
pub(crate) fn left_button_held() -> bool {
    // SAFETY: NSEvent.h `+pressedMouseButtons` (macOS 10.6) is NSUInteger,
    // bit 0 the left button.
    let b: usize = unsafe { msg_send![class!(NSEvent), pressedMouseButtons] };
    b & 1 != 0
}

/// Whether the frontmost window at `point` (screen coordinates) is one of
/// this application's.
pub(crate) fn own_window_at(point: NSPoint) -> bool {
    // SAFETY: NSWindow.h `+windowNumberAtPoint:belowWindowWithWindowNumber:`
    // takes NSPoint (screen) and NSInteger (0: every window) and returns
    // NSInteger; NSApplication.h `-windowWithWindowNumber:` takes NSInteger
    // and returns this application's window with that number, or nil.
    unsafe {
        let n: isize = msg_send![
            class!(NSWindow),
            windowNumberAtPoint: point,
            belowWindowWithWindowNumber: 0isize
        ];
        if n <= 0 {
            return false;
        }
        let w: Option<Retained<AnyObject>> = msg_send![&*app(), windowWithWindowNumber: n];
        w.is_some()
    }
}

/// A raw pointer to `object`, for the wgpu surface (it needs the view).
pub(crate) fn as_raw(object: &AnyObject) -> *mut c_void {
    (object as *const AnyObject).cast_mut().cast::<c_void>()
}
