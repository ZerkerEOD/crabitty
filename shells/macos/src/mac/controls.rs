//! AppKit controls for the windows that are not terminals (settings, the
//! theme chooser) and for the bar over a terminal: windows, labels,
//! buttons, check boxes, pop-up menus, text fields, sliders, a search
//! field, segmented controls, coloured boxes, scroll views, and the one
//! target every control of ours sends its action to.
//!
//! Like `sys.rs`, every block names the AppKit declaration it follows; the
//! argument types are the Rust types of the same size and meaning
//! (`NSInteger` `isize`, `NSUInteger` `usize`, `CGFloat` `f64`, `BOOL`
//! `bool`). Every function runs on the main thread.
//!
//! Actions: [`on_action`] gives a control a tag and makes [`FormTarget`]
//! its target; the target calls the handler registered for the tag with
//! the sender. A handler reads what it needs from the sender at once and
//! leaves everything that may make AppKit call back (rebuilding a
//! window, opening another) to [`defer`], which runs it from a fresh
//! turn of the main queue, outside every borrow.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use dispatch2::DispatchQueue;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use super::sys::ns_string;
use super::view::{NSResponder, NSView};

/// `NSViewWidthSizable`.
pub(crate) const WIDTH_SIZABLE: usize = 2;
/// `NSViewHeightSizable`.
pub(crate) const HEIGHT_SIZABLE: usize = 16;
/// `NSViewMinXMargin`: the view keeps its distance to the right edge.
pub(crate) const MIN_X_MARGIN: usize = 1;
/// `NSViewMinYMargin`: the margin at the smallest y grows: the view keeps
/// its distance to the top edge of a view that is not flipped, and to the
/// bottom edge of a flipped one.
pub(crate) const MIN_Y_MARGIN: usize = 8;

/// `NSWindowStyleMask`: titled, closable, miniaturizable, resizable.
const PANEL_STYLE: usize = 1 | 2 | 4 | 8;
/// `NSBackingStoreBuffered`.
const BACKING_BUFFERED: usize = 2;
/// `NSWindowBelow` (`NSWindowOrderingMode`).
const ORDER_BELOW: isize = -1;
/// `NSLineBreakByTruncatingTail`.
const TRUNCATE_TAIL: usize = 4;
/// `NSBoxCustom`.
const BOX_CUSTOM: usize = 4;
/// `NSNoTitle`.
const NO_TITLE: usize = 0;
/// `NSNoBorder`.
const NO_BORDER: usize = 0;
/// `NSButtonTypePushOnPushOff`.
const PUSH_ON_PUSH_OFF: usize = 1;
/// `NSSegmentSwitchTrackingSelectOne`.
const SELECT_ONE: usize = 0;
/// `NSFontWeightBold` (NSFontDescriptor.h).
const WEIGHT_BOLD: f64 = 0.4;
/// `NSFontWeightRegular`.
const WEIGHT_REGULAR: f64 = 0.0;

// The attribute names of NSAttributedString (AppKit, NSAttributedString.h).
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSForegroundColorAttributeName: &'static NSString;
    static NSBackgroundColorAttributeName: &'static NSString;
    static NSFontAttributeName: &'static NSString;
}

/// A rectangle from its origin and size, in points.
pub(crate) fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w.max(0.0), h.max(0.0)))
}

/// Any object of ours as a plain object.
pub(crate) fn any<T: objc2::Message>(object: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: every Objective-C object is an `AnyObject`; this only forgets
    // the more specific type.
    unsafe { Retained::cast_unchecked(object) }
}

// ------------------------------------------------------------ the classes

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`. `act:` is an action
    // method (`-(void)act:(id)sender`).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FormControlTarget"]
    pub(crate) struct FormTarget;

    impl FormTarget {
        #[unsafe(method(act:))]
        fn act(&self, sender: &AnyObject) {
            dispatch(sender);
        }
    }

    unsafe impl NSObjectProtocol for FormTarget {}
);

define_class!(
    // SAFETY: NSView may be subclassed; no `Drop`; `isFlipped` keeps
    // NSView.h's signature.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FormDocumentView"]
    pub(crate) struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }

    unsafe impl NSObjectProtocol for FlippedView {}
);

/// A view whose origin is its top left corner, `w` by `h` points.
pub(crate) fn flipped_view(mtm: MainThreadMarker, w: f64, h: f64) -> Retained<AnyObject> {
    let this = FlippedView::alloc(mtm).set_ivars(());
    // SAFETY: NSView.h `-initWithFrame:` takes NSRect and returns the view
    // (`init` family).
    let v: Retained<FlippedView> =
        unsafe { msg_send![super(this), initWithFrame: rect(0.0, 0.0, w, h)] };
    any(v)
}

/// A plain view, `w` by `h` points (not flipped).
pub(crate) fn plain_view(w: f64, h: f64) -> Retained<AnyObject> {
    // SAFETY: as in `flipped_view`, for NSView itself.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSView), alloc];
        msg_send![alloc, initWithFrame: rect(0.0, 0.0, w, h)]
    }
}

// ----------------------------------------------------------------- actions

type Handler = Rc<dyn Fn(&AnyObject)>;

thread_local! {
    static TARGET: RefCell<Option<Retained<FormTarget>>> = const { RefCell::new(None) };
    static HANDLERS: RefCell<BTreeMap<isize, Handler>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT_TAG: Cell<isize> = const { Cell::new(1) };
    static LATER: RefCell<VecDeque<Box<dyn FnOnce()>>> = const { RefCell::new(VecDeque::new()) };
    static LATER_QUEUED: Cell<bool> = const { Cell::new(false) };
}

fn target(mtm: MainThreadMarker) -> Retained<FormTarget> {
    TARGET.with(|t| {
        t.borrow_mut()
            .get_or_insert_with(|| {
                let this = FormTarget::alloc(mtm).set_ivars(());
                // SAFETY: NSObject `-init`.
                unsafe { msg_send![super(this), init] }
            })
            .clone()
    })
}

fn dispatch(sender: &AnyObject) {
    // SAFETY: NSControl.h `tag` is NSInteger; only controls of ours (all
    // NSControls) have this target.
    let tag: isize = unsafe { msg_send![sender, tag] };
    let handler = HANDLERS.with(|h| h.borrow().get(&tag).cloned());
    if let Some(h) = handler {
        h(sender);
    }
}

/// Makes `handler` run when `control` (an `NSControl`) sends its action.
/// Returns the tag, for [`forget`].
pub(crate) fn on_action(
    mtm: MainThreadMarker,
    control: &AnyObject,
    handler: impl Fn(&AnyObject) + 'static,
) -> isize {
    let tag = NEXT_TAG.with(|n| {
        let t = n.get();
        n.set(t.wrapping_add(1).max(1));
        t
    });
    HANDLERS.with(|h| h.borrow_mut().insert(tag, Rc::new(handler)));
    let t = target(mtm);
    // SAFETY: NSControl.h: `tag` NSInteger, `target` a weak `id` (the
    // target lives for the process in `TARGET`), `action` a SEL.
    unsafe {
        let _: () = msg_send![control, setTag: tag];
        let _: () = msg_send![control, setTarget: &*t];
        let _: () = msg_send![control, setAction: sel!(act:)];
    }
    tag
}

/// The handlers of `tags` are no longer needed (their controls are gone).
pub(crate) fn forget(tags: &[isize]) {
    HANDLERS.with(|h| {
        let mut h = h.borrow_mut();
        for t in tags {
            h.remove(t);
        }
    });
}

/// Runs `f` from a fresh turn of the main queue.
pub(crate) fn defer(f: impl FnOnce() + 'static) {
    LATER.with(|l| l.borrow_mut().push_back(Box::new(f)));
    if !LATER_QUEUED.with(|q| q.replace(true)) {
        DispatchQueue::main().exec_async(run_later);
    }
}

fn run_later() {
    LATER_QUEUED.with(|q| q.set(false));
    while let Some(f) = LATER.with(|l| l.borrow_mut().pop_front()) {
        f();
    }
}

// ------------------------------------------------------------------ views

/// Adds `child` to `parent`, on top.
pub(crate) fn add(parent: &AnyObject, child: &AnyObject) {
    // SAFETY: NSView.h `-addSubview:` takes an NSView.
    unsafe {
        let _: () = msg_send![parent, addSubview: child];
    }
}

/// Adds `child` to `parent` below `sibling`.
pub(crate) fn add_below(parent: &AnyObject, child: &AnyObject, sibling: &AnyObject) {
    // SAFETY: NSView.h `-addSubview:positioned:relativeTo:` takes an
    // NSView, NSWindowOrderingMode (NSInteger) and an NSView.
    unsafe {
        let _: () =
            msg_send![parent, addSubview: child, positioned: ORDER_BELOW, relativeTo: sibling];
    }
}

/// Takes `view` out of its superview.
pub(crate) fn remove(view: &AnyObject) {
    // SAFETY: NSView.h `-removeFromSuperview` takes nothing.
    unsafe {
        let _: () = msg_send![view, removeFromSuperview];
    }
}

/// Takes every subview out of `view`.
pub(crate) fn clear(view: &AnyObject) {
    // SAFETY: NSView.h `subviews` is a copied NSArray of NSViews; NSArray
    // `count` NSUInteger and `objectAtIndex:` the object. The array is a
    // copy, so removing views does not change it while it is read.
    unsafe {
        let subs: Retained<AnyObject> = msg_send![view, subviews];
        let n: usize = msg_send![&*subs, count];
        for i in 0..n {
            let v: Retained<AnyObject> = msg_send![&*subs, objectAtIndex: i];
            remove(&v);
        }
    }
}

/// Sets the view's frame.
pub(crate) fn set_frame(view: &AnyObject, frame: NSRect) {
    // SAFETY: NSView.h `frame` is an NSRect property.
    unsafe {
        let _: () = msg_send![view, setFrame: frame];
    }
}

/// The view's frame.
pub(crate) fn frame(view: &AnyObject) -> NSRect {
    // SAFETY: as above.
    unsafe { msg_send![view, frame] }
}

/// The view's bounds.
pub(crate) fn bounds(view: &AnyObject) -> NSRect {
    // SAFETY: NSView.h `bounds` is an NSRect property.
    unsafe { msg_send![view, bounds] }
}

/// How the view follows its superview's size (`NSAutoresizingMaskOptions`).
pub(crate) fn set_autoresizing(view: &AnyObject, mask: usize) {
    // SAFETY: NSView.h `autoresizingMask` is NSAutoresizingMaskOptions
    // (NSUInteger).
    unsafe {
        let _: () = msg_send![view, setAutoresizingMask: mask];
    }
}

/// Hides or shows the view.
pub(crate) fn set_hidden(view: &AnyObject, hidden: bool) {
    // SAFETY: NSView.h `hidden` is a BOOL property.
    unsafe {
        let _: () = msg_send![view, setHidden: hidden];
    }
}

/// The view's tooltip.
pub(crate) fn set_tooltip(view: &AnyObject, text: &str) {
    // SAFETY: NSView.h `toolTip` is a copied, nullable NSString property.
    unsafe {
        let _: () = msg_send![view, setToolTip: &*ns_string(text)];
    }
}

/// The view's tooltip (empty without one; tests).
pub(crate) fn tooltip(view: &AnyObject) -> String {
    // SAFETY: NSView.h `toolTip` is a nullable NSString property.
    let t: Option<Retained<NSString>> = unsafe { msg_send![view, toolTip] };
    t.map(|t| t.to_string()).unwrap_or_default()
}

/// Whether a control takes clicks and typing (tests).
pub(crate) fn is_enabled(control: &AnyObject) -> bool {
    // SAFETY: NSControl.h `enabled` (getter `isEnabled`) is BOOL.
    unsafe { msg_send![control, isEnabled] }
}

/// Whether a control takes clicks and typing (greyed when not).
pub(crate) fn set_enabled(control: &AnyObject, enabled: bool) {
    // SAFETY: NSControl.h `enabled` is a BOOL property.
    unsafe {
        let _: () = msg_send![control, setEnabled: enabled];
    }
}

/// The text a text field shows while it is empty.
pub(crate) fn set_placeholder(field: &AnyObject, text: &str) {
    // SAFETY: NSTextField.h `placeholderString` is a copied, nullable
    // NSString property.
    unsafe {
        let _: () = msg_send![field, setPlaceholderString: &*ns_string(text)];
    }
}

// ---------------------------------------------------------------- windows

/// A new titled, closable, resizable window with `w` by `h` points of
/// content, centred, not shown. Closing it hides it; the caller keeps it.
pub(crate) fn window(_mtm: MainThreadMarker, title: &str, w: f64, h: f64) -> Retained<AnyObject> {
    // SAFETY: NSWindow.h, as in `sys::new_window`: `-initWithContentRect:
    // styleMask:backing:defer:` returns the window (`init` family);
    // `releasedWhenClosed` BOOL, `title` NSString, `-center`,
    // `contentMinSize` NSSize. Not released when closed, so `Retained`
    // stays its only owner.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
        let win: Retained<AnyObject> = msg_send![
            alloc,
            initWithContentRect: rect(0.0, 0.0, w, h),
            styleMask: PANEL_STYLE,
            backing: BACKING_BUFFERED,
            defer: true
        ];
        let _: () = msg_send![&*win, setReleasedWhenClosed: false];
        let _: () = msg_send![&*win, setTitle: &*ns_string(title)];
        let _: () = msg_send![&*win, setContentMinSize: NSSize::new(w * 0.6, h * 0.6)];
        let _: () = msg_send![&*win, center];
        win
    }
}

/// The window's content view.
pub(crate) fn content_view(window: &AnyObject) -> Retained<AnyObject> {
    // SAFETY: NSWindow.h `contentView` is an NSView property (never nil for
    // a window made here or by `sys::new_window`).
    unsafe { msg_send![window, contentView] }
}

/// Replaces the window's content view.
pub(crate) fn set_content_view(window: &AnyObject, view: &AnyObject) {
    // SAFETY: NSWindow.h `contentView` is a strong NSView property.
    unsafe {
        let _: () = msg_send![window, setContentView: view];
    }
}

/// Gives `view` the keyboard in `window`; `None` ends any editing.
pub(crate) fn focus(window: &AnyObject, view: Option<&AnyObject>) {
    // SAFETY: NSWindow.h `-makeFirstResponder:` takes an NSResponder or nil
    // and returns BOOL.
    unsafe {
        let _: bool = msg_send![window, makeFirstResponder: view];
    }
}

/// Whether the window is on screen.
pub(crate) fn is_visible(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `visible` (getter `isVisible`) is BOOL.
    unsafe { msg_send![window, isVisible] }
}

/// The window's frame in screen coordinates (points, origin at the bottom
/// left of the main screen).
pub(crate) fn window_frame(window: &AnyObject) -> NSRect {
    // SAFETY: NSWindow.h `frame` is an NSRect property.
    unsafe { msg_send![window, frame] }
}

/// Moves the window's bottom left corner to `origin` (screen points).
pub(crate) fn set_window_origin(window: &AnyObject, origin: NSPoint) {
    // SAFETY: NSWindow.h `-setFrameOrigin:` takes NSPoint.
    unsafe {
        let _: () = msg_send![window, setFrameOrigin: origin];
    }
}

/// Makes the window see-through (`false`) or opaque again: whether it
/// draws its own background, and the system's background colour or none.
pub(crate) fn set_window_opaque(window: &AnyObject, opaque: bool) {
    // SAFETY: NSWindow.h `opaque` BOOL property, `backgroundColor` an
    // NSColor property, `-invalidateShadow`; NSColor.h `+clearColor` and
    // `+windowBackgroundColor` return colours.
    unsafe {
        let colour: Retained<AnyObject> = if opaque {
            msg_send![class!(NSColor), windowBackgroundColor]
        } else {
            msg_send![class!(NSColor), clearColor]
        };
        let _: () = msg_send![window, setOpaque: opaque];
        let _: () = msg_send![window, setBackgroundColor: &*colour];
        let _: () = msg_send![window, invalidateShadow];
    }
}

/// Whether the window is opaque.
pub(crate) fn window_opaque(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `opaque` (getter `isOpaque`) is BOOL.
    unsafe { msg_send![window, isOpaque] }
}

/// An `NSVisualEffectView` that blurs what is behind the window, filling
/// `frame` and following its superview's size.
pub(crate) fn backdrop_view(frame: NSRect) -> Retained<AnyObject> {
    // SAFETY: NSVisualEffectView.h (macOS 10.10): `-initWithFrame:`;
    // `blendingMode`, `material` and `state` are NSInteger enums
    // (NSVisualEffectBlendingModeBehindWindow 0,
    // NSVisualEffectMaterialUnderWindowBackground 21,
    // NSVisualEffectStateActive 1).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSVisualEffectView), alloc];
        let v: Retained<AnyObject> = msg_send![alloc, initWithFrame: frame];
        let _: () = msg_send![&*v, setBlendingMode: crate::appearance::BLENDING_BEHIND_WINDOW];
        let _: () = msg_send![&*v, setMaterial: crate::appearance::MATERIAL];
        let _: () = msg_send![&*v, setState: crate::appearance::STATE_ACTIVE];
        set_autoresizing(&v, WIDTH_SIZABLE | HEIGHT_SIZABLE);
        v
    }
}

/// Whether `view` is an `NSVisualEffectView`.
pub(crate) fn is_backdrop(view: &AnyObject) -> bool {
    // SAFETY: NSObject `-isKindOfClass:` takes a class and returns BOOL.
    unsafe { msg_send![view, isKindOfClass: class!(NSVisualEffectView)] }
}

/// The subviews of `view`.
pub(crate) fn subviews(view: &AnyObject) -> Vec<Retained<AnyObject>> {
    // SAFETY: as in `clear`.
    unsafe {
        let subs: Retained<AnyObject> = msg_send![view, subviews];
        let n: usize = msg_send![&*subs, count];
        (0..n)
            .map(|i| msg_send![&*subs, objectAtIndex: i])
            .collect()
    }
}

/// A button's title.
pub(crate) fn title(button: &AnyObject) -> String {
    // SAFETY: NSButton.h `title` is an NSString property.
    let t: Retained<NSString> = unsafe { msg_send![button, title] };
    t.to_string()
}

/// Makes `control` send its action to its target, as it does when a
/// person uses it (tests: the filter fields).
pub(crate) fn send_action(control: &AnyObject) {
    // SAFETY: NSControl.h: `action` is a SEL (NULL for none), `target` a
    // weak `id`, and `-sendAction:to:` takes both and returns BOOL.
    unsafe {
        let action: Option<objc2::runtime::Sel> = msg_send![control, action];
        let target: Option<Retained<AnyObject>> = msg_send![control, target];
        if let Some(action) = action {
            let _: bool = msg_send![control, sendAction: action, to: target.as_deref()];
        }
    }
}

/// Clicks a button as a person does (`performClick:`: it shows pressed
/// and sends its action).
pub(crate) fn click(button: &AnyObject) {
    // SAFETY: NSControl.h `-performClick:` takes a sender (nil).
    unsafe {
        let _: () = msg_send![button, performClick: Option::<&AnyObject>::None];
    }
}

/// Whether `view` is a button (a check box and a pop-up menu are ones).
fn is_button(view: &AnyObject) -> bool {
    // SAFETY: NSObject `-isKindOfClass:` takes a class and returns BOOL.
    unsafe { msg_send![view, isKindOfClass: class!(NSButton)] }
}

/// The first button under `view` titled `wanted`, depth first (tests).
pub(crate) fn button_titled(view: &AnyObject, wanted: &str) -> Option<Retained<AnyObject>> {
    for v in subviews(view) {
        if is_button(&v) {
            if title(&v) == wanted {
                return Some(v);
            }
        } else if let Some(b) = button_titled(&v, wanted) {
            return Some(b);
        }
    }
    None
}

/// What the controls under `view` show, depth first in the order they
/// were added (tests): a button as its title in brackets, a label or a
/// text field as its text; empty ones are left out.
pub(crate) fn texts_in(view: &AnyObject) -> Vec<String> {
    let mut out = Vec::new();
    for v in subviews(view) {
        if is_button(&v) {
            out.push(format!("[{}]", title(&v)));
        } else if is_text_field(&v) {
            let t = text(&v);
            if !t.is_empty() {
                out.push(t);
            }
        } else {
            out.extend(texts_in(&v));
        }
    }
    out
}

/// The `nth` button (from 0) under `view` titled `title`, depth first
/// in the order they were added (tests).
pub(crate) fn button_in(
    view: &AnyObject,
    title_is: &str,
    nth: usize,
) -> Option<Retained<AnyObject>> {
    fn walk(view: &AnyObject, want: &str, left: &mut usize) -> Option<Retained<AnyObject>> {
        for v in subviews(view) {
            if is_button(&v) {
                if title(&v) == want {
                    if *left == 0 {
                        return Some(v);
                    }
                    *left -= 1;
                }
            } else if let Some(b) = walk(&v, want, left) {
                return Some(b);
            }
        }
        None
    }
    let mut left = nth;
    walk(view, title_is, &mut left)
}

// ---------------------------------------------------------------- screens

/// One screen: its number, its name and its visible frame (points,
/// without the menu bar and the Dock).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Screen {
    /// `NSScreenNumber` (the display's id).
    pub number: u32,
    /// `localizedName` (macOS 10.15).
    pub name: String,
    /// `visibleFrame`.
    pub visible: NSRect,
}

fn screen_facts(screen: &AnyObject) -> Screen {
    // SAFETY: NSScreen.h: `deviceDescription` is an NSDictionary whose
    // `NSScreenNumber` key holds an NSNumber (`unsignedIntValue` unsigned
    // int); `localizedName` (macOS 10.15) an NSString; `visibleFrame`
    // NSRect. NSDictionary `-objectForKey:` returns the object or nil.
    unsafe {
        let desc: Retained<AnyObject> = msg_send![screen, deviceDescription];
        let key = ns_string("NSScreenNumber");
        let n: Option<Retained<AnyObject>> = msg_send![&*desc, objectForKey: &*key];
        let number: u32 = match n {
            Some(n) => msg_send![&*n, unsignedIntValue],
            None => 0,
        };
        let has_name: bool = msg_send![screen, respondsToSelector: sel!(localizedName)];
        let name = if has_name {
            let s: Option<Retained<NSString>> = msg_send![screen, localizedName];
            s.map(|s| s.to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let visible: NSRect = msg_send![screen, visibleFrame];
        Screen {
            number,
            name,
            visible,
        }
    }
}

/// Every screen, the main one first.
pub(crate) fn screens() -> Vec<Screen> {
    // SAFETY: NSScreen.h `+screens` is an NSArray of NSScreens.
    unsafe {
        let all: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
        let n: usize = msg_send![&*all, count];
        (0..n)
            .map(|i| {
                let s: Retained<AnyObject> = msg_send![&*all, objectAtIndex: i];
                screen_facts(&s)
            })
            .collect()
    }
}

/// The screen most of `window` is on.
pub(crate) fn screen_of(window: &AnyObject) -> Option<Screen> {
    // SAFETY: NSWindow.h `screen` is an NSScreen or nil.
    let s: Option<Retained<AnyObject>> = unsafe { msg_send![window, screen] };
    s.map(|s| screen_facts(&s))
}

// ---------------------------------------------------------------- colours

/// An sRGB colour.
pub(crate) fn colour(r: u8, g: u8, b: u8) -> Retained<AnyObject> {
    let c = |v: u8| f64::from(v) / 255.0;
    // SAFETY: NSColor.h `+colorWithSRGBRed:green:blue:alpha:` takes four
    // CGFloats and returns a colour.
    unsafe {
        msg_send![
            class!(NSColor),
            colorWithSRGBRed: c(r),
            green: c(g),
            blue: c(b),
            alpha: 1.0f64
        ]
    }
}

/// The system's colour for secondary text.
fn secondary_colour() -> Retained<AnyObject> {
    // SAFETY: NSColor.h `+secondaryLabelColor` (macOS 10.10).
    unsafe { msg_send![class!(NSColor), secondaryLabelColor] }
}

/// The system's red, for errors.
fn error_colour() -> Retained<AnyObject> {
    // SAFETY: NSColor.h `+systemRedColor` (macOS 10.10).
    unsafe { msg_send![class!(NSColor), systemRedColor] }
}

/// A box filled with a colour, with a hairline grey border when `edge`.
pub(crate) fn swatch(frame: NSRect, rgb: (u8, u8, u8), edge: bool) -> Retained<AnyObject> {
    // SAFETY: NSBox.h: `-initWithFrame:`; `boxType` NSBoxType (NSUInteger,
    // NSBoxCustom 4), `titlePosition` NSTitlePosition (NSUInteger, NSNoTitle
    // 0), `fillColor` and `borderColor` NSColor, `borderWidth` and
    // `cornerRadius` CGFloat (used with NSBoxCustom).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSBox), alloc];
        let b: Retained<AnyObject> = msg_send![alloc, initWithFrame: frame];
        let _: () = msg_send![&*b, setBoxType: BOX_CUSTOM];
        let _: () = msg_send![&*b, setTitlePosition: NO_TITLE];
        let _: () = msg_send![&*b, setFillColor: &*colour(rgb.0, rgb.1, rgb.2)];
        let _: () = msg_send![&*b, setBorderWidth: if edge { 1.0f64 } else { 0.0f64 }];
        let _: () = msg_send![&*b, setBorderColor: &*colour(128, 128, 128)];
        let _: () = msg_send![&*b, setCornerRadius: 3.0f64];
        b
    }
}

/// A box in the system's window background colour with rounded corners
/// and a hairline border: the bar over a terminal.
pub(crate) fn panel(frame: NSRect) -> Retained<AnyObject> {
    // SAFETY: as in `swatch`; NSColor.h `+windowBackgroundColor` and
    // `+separatorColor` (macOS 10.14) return colours.
    unsafe {
        let b = swatch(frame, (0, 0, 0), true);
        let fill: Retained<AnyObject> = msg_send![class!(NSColor), windowBackgroundColor];
        let edge: Retained<AnyObject> = msg_send![class!(NSColor), separatorColor];
        let _: () = msg_send![&*b, setFillColor: &*fill];
        let _: () = msg_send![&*b, setBorderColor: &*edge];
        let _: () = msg_send![&*b, setCornerRadius: 8.0f64];
        b
    }
}

/// Whether `view` is a text field (a label).
pub(crate) fn is_text_field(view: &AnyObject) -> bool {
    // SAFETY: NSObject `-isKindOfClass:` takes a class and returns BOOL.
    unsafe { msg_send![view, isKindOfClass: class!(NSTextField)] }
}

/// Recolours a box made by [`swatch`].
pub(crate) fn set_swatch(b: &AnyObject, rgb: (u8, u8, u8)) {
    // SAFETY: NSBox.h `fillColor` is an NSColor property.
    unsafe {
        let _: () = msg_send![b, setFillColor: &*colour(rgb.0, rgb.1, rgb.2)];
    }
}

// ---------------------------------------------------------------- fonts

/// The system font at `size` points, bold or not.
fn system_font(size: f64, bold: bool) -> Retained<AnyObject> {
    // SAFETY: NSFont.h `+systemFontOfSize:` and `+boldSystemFontOfSize:`
    // take CGFloat and return a font.
    unsafe {
        if bold {
            msg_send![class!(NSFont), boldSystemFontOfSize: size]
        } else {
            msg_send![class!(NSFont), systemFontOfSize: size]
        }
    }
}

/// The system's fixed-width font at `size` points.
fn mono_font(size: f64, bold: bool) -> Retained<AnyObject> {
    let weight = if bold { WEIGHT_BOLD } else { WEIGHT_REGULAR };
    // SAFETY: NSFont.h `+monospacedSystemFontOfSize:weight:` (macOS 10.15)
    // takes CGFloat and NSFontWeight (CGFloat) and returns a font.
    unsafe { msg_send![class!(NSFont), monospacedSystemFontOfSize: size, weight: weight] }
}

/// The size of the small system font.
fn small_size() -> f64 {
    // SAFETY: NSFont.h `+smallSystemFontSize` is a CGFloat class property.
    unsafe { msg_send![class!(NSFont), smallSystemFontSize] }
}

// ---------------------------------------------------------------- labels

/// How a label looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    /// Regular text.
    Plain,
    /// Bold text.
    Heading,
    /// A larger bold heading.
    Title,
    /// Small secondary text.
    Hint,
    /// Text in the system's red.
    Error,
}

/// A label on one line (cut with an ellipsis when too long).
pub(crate) fn label(text: &str, tone: Tone) -> Retained<AnyObject> {
    // SAFETY: NSTextField.h `+labelWithString:` (macOS 10.12) takes an
    // NSString and returns a label; NSTextField `lineBreakMode` is
    // NSLineBreakMode (NSUInteger).
    let l: Retained<AnyObject> =
        unsafe { msg_send![class!(NSTextField), labelWithString: &*ns_string(text)] };
    // SAFETY: as above.
    unsafe {
        let _: () = msg_send![&*l, setLineBreakMode: TRUNCATE_TAIL];
    }
    set_tone(&l, tone);
    l
}

/// A label that wraps at its width.
pub(crate) fn wrapping_label(text: &str, tone: Tone) -> Retained<AnyObject> {
    // SAFETY: NSTextField.h `+wrappingLabelWithString:` (macOS 10.12) takes
    // an NSString and returns a label; `selectable` is a BOOL property.
    let l: Retained<AnyObject> =
        unsafe { msg_send![class!(NSTextField), wrappingLabelWithString: &*ns_string(text)] };
    // SAFETY: as above.
    unsafe {
        let _: () = msg_send![&*l, setSelectable: true];
    }
    set_tone(&l, tone);
    l
}

/// Sets a label's font and colour for `tone`.
pub(crate) fn set_tone(l: &AnyObject, tone: Tone) {
    let base = 13.0;
    let (font, colour) = match tone {
        Tone::Plain => (system_font(base, false), None),
        Tone::Heading => (system_font(base, true), None),
        Tone::Title => (system_font(base + 4.0, true), None),
        Tone::Hint => (system_font(small_size(), false), Some(secondary_colour())),
        Tone::Error => (system_font(base, false), Some(error_colour())),
    };
    // SAFETY: NSControl.h `font` is an NSFont property; NSTextField.h
    // `textColor` an NSColor property.
    unsafe {
        let _: () = msg_send![l, setFont: &*font];
        if let Some(c) = colour {
            let _: () = msg_send![l, setTextColor: &*c];
        }
    }
}

/// A label's text colour.
pub(crate) fn set_text_colour(l: &AnyObject, rgb: (u8, u8, u8)) {
    // SAFETY: NSTextField.h `textColor` is an NSColor property.
    unsafe {
        let _: () = msg_send![l, setTextColor: &*colour(rgb.0, rgb.1, rgb.2)];
    }
}

/// The height a control's text needs at `width` points.
pub(crate) fn fitting_height(control: &AnyObject, width: f64) -> f64 {
    // SAFETY: NSControl.h `cell` is an NSCell; NSCell.h
    // `-cellSizeForBounds:` takes NSRect and returns NSSize.
    unsafe {
        let cell: Retained<AnyObject> = msg_send![control, cell];
        let size: NSSize =
            msg_send![&*cell, cellSizeForBounds: rect(0.0, 0.0, width.max(1.0), 100_000.0)];
        size.height.ceil()
    }
}

/// A control's text.
pub(crate) fn text(control: &AnyObject) -> String {
    // SAFETY: NSControl.h `stringValue` is an NSString property.
    let s: Retained<NSString> = unsafe { msg_send![control, stringValue] };
    s.to_string()
}

/// Sets a control's text.
pub(crate) fn set_text(control: &AnyObject, text: &str) {
    // SAFETY: as above.
    unsafe {
        let _: () = msg_send![control, setStringValue: &*ns_string(text)];
    }
}

/// Shows `runs` in a label as one attributed text in the fixed-width
/// font at `size` points.
pub(crate) fn set_runs(l: &AnyObject, runs: &[crate::theme_view::Run], size: f64) {
    let mut whole = String::new();
    let mut spans = Vec::with_capacity(runs.len());
    let mut at = 0usize;
    for r in runs {
        let n = r.text.encode_utf16().count();
        spans.push((at, n, r));
        at += n;
        whole.push_str(&r.text);
    }
    let regular = mono_font(size, false);
    let bold = mono_font(size, true);
    // SAFETY: NSAttributedString.h: `NSMutableAttributedString
    // -initWithString:` takes an NSString (`init` family);
    // `-addAttribute:value:range:` takes an attribute name (the AppKit
    // constants above), an object and an NSRange in UTF-16 units of the
    // string, which `spans` counts; NSTextField.h `attributedStringValue`
    // is an NSAttributedString property.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSMutableAttributedString), alloc];
        let a: Retained<AnyObject> = msg_send![alloc, initWithString: &*ns_string(&whole)];
        for (start, len, r) in spans {
            if len == 0 {
                continue;
            }
            let range = objc2_foundation::NSRange::new(start, len);
            let font = if r.bold { &bold } else { &regular };
            let _: () =
                msg_send![&*a, addAttribute: NSFontAttributeName, value: &**font, range: range];
            let fg = colour(r.fg.0, r.fg.1, r.fg.2);
            let _: () = msg_send![&*a, addAttribute: NSForegroundColorAttributeName, value: &*fg, range: range];
            if let Some(bg) = r.bg {
                let bg = colour(bg.0, bg.1, bg.2);
                let _: () = msg_send![&*a, addAttribute: NSBackgroundColorAttributeName, value: &*bg, range: range];
            }
        }
        let _: () = msg_send![l, setAttributedStringValue: &*a];
    }
}

// ---------------------------------------------------------------- controls

/// A push button.
pub(crate) fn button(mtm: MainThreadMarker, title: &str) -> Retained<AnyObject> {
    let t = target(mtm);
    // SAFETY: NSButton.h `+buttonWithTitle:target:action:` (macOS 10.12)
    // takes an NSString, a target and a SEL (the action is set again by
    // `on_action`).
    unsafe {
        msg_send![
            class!(NSButton),
            buttonWithTitle: &*ns_string(title),
            target: &*t,
            action: sel!(act:)
        ]
    }
}

/// A button that stays pressed while selected (a page of a list).
pub(crate) fn toggle_button(mtm: MainThreadMarker, title: &str) -> Retained<AnyObject> {
    let b = button(mtm, title);
    // SAFETY: NSButton.h `-setButtonType:` takes NSButtonType (NSUInteger);
    // `alignment` is NSTextAlignment (NSInteger, left 0).
    unsafe {
        let _: () = msg_send![&*b, setButtonType: PUSH_ON_PUSH_OFF];
        let _: () = msg_send![&*b, setAlignment: 0isize];
    }
    b
}

/// The width a control's content needs.
pub(crate) fn fitting_width(control: &AnyObject) -> f64 {
    // SAFETY: NSView.h `fittingSize` (macOS 10.7) is NSSize.
    let size: NSSize = unsafe { msg_send![control, fittingSize] };
    size.width.ceil()
}

/// Keeps a button from taking the keyboard when it is clicked.
pub(crate) fn refuse_focus(b: &AnyObject) {
    // SAFETY: NSControl.h `refusesFirstResponder` is a BOOL property.
    unsafe {
        let _: () = msg_send![b, setRefusesFirstResponder: true];
    }
}

/// Makes `b` the window's default button (Return presses it).
pub(crate) fn make_default(b: &AnyObject) {
    // SAFETY: NSButton.h `keyEquivalent` is an NSString property.
    unsafe {
        let _: () = msg_send![b, setKeyEquivalent: &*ns_string("\r")];
    }
}

/// A check box with `title`.
pub(crate) fn checkbox(mtm: MainThreadMarker, title: &str, on: bool) -> Retained<AnyObject> {
    let t = target(mtm);
    // SAFETY: NSButton.h `+checkboxWithTitle:target:action:` (macOS 10.12).
    let b: Retained<AnyObject> = unsafe {
        msg_send![
            class!(NSButton),
            checkboxWithTitle: &*ns_string(title),
            target: &*t,
            action: sel!(act:)
        ]
    };
    set_on(&b, on);
    b
}

/// Sets a button's state (check boxes and toggle buttons).
pub(crate) fn set_on(b: &AnyObject, on: bool) {
    // SAFETY: NSButton.h `state` is NSControlStateValue (NSInteger: on 1,
    // off 0).
    unsafe {
        let _: () = msg_send![b, setState: isize::from(on)];
    }
}

/// Whether a button is on.
pub(crate) fn is_on(b: &AnyObject) -> bool {
    // SAFETY: as above.
    let s: isize = unsafe { msg_send![b, state] };
    s == 1
}

/// A pop-up menu with `labels`, `selected` chosen.
pub(crate) fn popup(labels: &[String], selected: Option<usize>) -> Retained<AnyObject> {
    // SAFETY: NSPopUpButton.h `-initWithFrame:pullsDown:` takes NSRect and
    // BOOL (`init` family); `menu` is its NSMenu, whose
    // `-addItemWithTitle:action:keyEquivalent:` takes an NSString, a SEL
    // (NULL) and an NSString and returns the item (it keeps titles that
    // repeat, unlike `-addItemWithTitle:` of the button);
    // `-selectItemAtIndex:` takes NSInteger (-1: none).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSPopUpButton), alloc];
        let p: Retained<AnyObject> =
            msg_send![alloc, initWithFrame: rect(0.0, 0.0, 200.0, 26.0), pullsDown: false];
        let menu: Retained<AnyObject> = msg_send![&*p, menu];
        let empty = ns_string("");
        for l in labels {
            let _: Retained<AnyObject> = msg_send![
                &*menu,
                addItemWithTitle: &*ns_string(l),
                action: Option::<objc2::runtime::Sel>::None,
                keyEquivalent: &*empty
            ];
        }
        let index = selected.and_then(|s| isize::try_from(s).ok()).unwrap_or(-1);
        let _: () = msg_send![&*p, selectItemAtIndex: index];
        p
    }
}

/// Chooses item `i` of a pop-up menu (no action is sent).
pub(crate) fn select_popup(p: &AnyObject, i: usize) {
    // SAFETY: NSPopUpButton.h `-selectItemAtIndex:` takes NSInteger.
    unsafe {
        let _: () = msg_send![p, selectItemAtIndex: isize::try_from(i).unwrap_or(-1)];
    }
}

/// The title of the item chosen in a pop-up menu (empty without one;
/// tests).
pub(crate) fn popup_title(p: &AnyObject) -> String {
    // SAFETY: NSPopUpButton.h `titleOfSelectedItem` is a nullable NSString
    // property.
    let t: Option<Retained<NSString>> = unsafe { msg_send![p, titleOfSelectedItem] };
    t.map(|t| t.to_string()).unwrap_or_default()
}

/// The index of the item titled `title` in a pop-up menu (tests).
pub(crate) fn popup_index_of(p: &AnyObject, title: &str) -> Option<usize> {
    // SAFETY: NSPopUpButton.h `-indexOfItemWithTitle:` takes an NSString
    // and returns NSInteger (-1: none).
    let i: isize = unsafe { msg_send![p, indexOfItemWithTitle: &*ns_string(title)] };
    usize::try_from(i).ok()
}

/// The index chosen in a pop-up menu.
pub(crate) fn popup_index(p: &AnyObject) -> Option<usize> {
    // SAFETY: NSPopUpButton.h `indexOfSelectedItem` is NSInteger (-1: none).
    let i: isize = unsafe { msg_send![p, indexOfSelectedItem] };
    usize::try_from(i).ok()
}

/// An editable one-line text field.
pub(crate) fn text_field(text: &str) -> Retained<AnyObject> {
    // SAFETY: NSTextField.h `+textFieldWithString:` (macOS 10.12) takes an
    // NSString and returns an editable field; NSControl `cell` is its
    // NSTextFieldCell, whose `sendsActionOnEndEditing` BOOL property makes
    // leaving the field send the action, as Return does.
    unsafe {
        let f: Retained<AnyObject> =
            msg_send![class!(NSTextField), textFieldWithString: &*ns_string(text)];
        let cell: Retained<AnyObject> = msg_send![&*f, cell];
        let _: () = msg_send![&*cell, setSendsActionOnEndEditing: true];
        f
    }
}

/// A search field that sends its action as the person types.
pub(crate) fn search_field(placeholder: &str) -> Retained<AnyObject> {
    // SAFETY: NSSearchField.h: `-initWithFrame:` (`init` family);
    // `sendsSearchStringImmediately` (macOS 10.10) is a BOOL property;
    // NSTextField `placeholderString` an NSString property.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSSearchField), alloc];
        let f: Retained<AnyObject> = msg_send![alloc, initWithFrame: rect(0.0, 0.0, 200.0, 24.0)];
        let _: () = msg_send![&*f, setSendsSearchStringImmediately: true];
        let _: () = msg_send![&*f, setPlaceholderString: &*ns_string(placeholder)];
        f
    }
}

/// A horizontal slider from `min` to `max` at `value`, sending its action
/// while it moves (`continuous`) or when it is let go.
pub(crate) fn slider(
    mtm: MainThreadMarker,
    value: f64,
    min: f64,
    max: f64,
    continuous: bool,
) -> Retained<AnyObject> {
    let t = target(mtm);
    // SAFETY: NSSlider.h `+sliderWithValue:minValue:maxValue:target:action:`
    // (macOS 10.12) takes three doubles, a target and a SEL; NSControl
    // `continuous` is a BOOL property.
    unsafe {
        let s: Retained<AnyObject> = msg_send![
            class!(NSSlider),
            sliderWithValue: value,
            minValue: min,
            maxValue: max,
            target: &*t,
            action: sel!(act:)
        ];
        let _: () = msg_send![&*s, setContinuous: continuous];
        s
    }
}

/// A slider's value.
pub(crate) fn slider_value(s: &AnyObject) -> f64 {
    // SAFETY: NSControl.h `doubleValue` is a double property.
    unsafe { msg_send![s, doubleValue] }
}

/// Sets a slider's value and its highest value.
pub(crate) fn set_slider(s: &AnyObject, value: f64, max: f64) {
    // SAFETY: NSSlider.h `maxValue` is a double property; NSControl
    // `doubleValue` as above.
    unsafe {
        let _: () = msg_send![s, setMaxValue: max];
        let _: () = msg_send![s, setDoubleValue: value];
    }
}

/// A row of segments, one selected at a time.
pub(crate) fn segments(
    mtm: MainThreadMarker,
    labels: &[&str],
    selected: usize,
) -> Retained<AnyObject> {
    let t = target(mtm);
    let names: Vec<Retained<NSString>> = labels.iter().map(|l| ns_string(l)).collect();
    let array = objc2_foundation::NSArray::from_retained_slice(&names);
    // SAFETY: NSSegmentedControl.h
    // `+segmentedControlWithLabels:trackingMode:target:action:` (macOS
    // 10.12) takes an NSArray of NSStrings, NSSegmentSwitchTracking
    // (NSUInteger), a target and a SEL; `selectedSegment` is NSInteger.
    unsafe {
        let s: Retained<AnyObject> = msg_send![
            class!(NSSegmentedControl),
            segmentedControlWithLabels: &*array,
            trackingMode: SELECT_ONE,
            target: &*t,
            action: sel!(act:)
        ];
        let _: () = msg_send![&*s, setSelectedSegment: isize::try_from(selected).unwrap_or(0)];
        s
    }
}

/// The selected segment.
pub(crate) fn segment(s: &AnyObject) -> usize {
    // SAFETY: NSSegmentedControl.h `selectedSegment` is NSInteger (-1:
    // none).
    let i: isize = unsafe { msg_send![s, selectedSegment] };
    usize::try_from(i).unwrap_or(0)
}

/// A scroll view of `frame` that scrolls `document` up and down.
pub(crate) fn scroll_view(frame: NSRect, document: &AnyObject) -> Retained<AnyObject> {
    // SAFETY: NSScrollView.h: `-initWithFrame:` (`init` family);
    // `hasVerticalScroller`, `autohidesScrollers` and `drawsBackground`
    // BOOL properties; `borderType` NSBorderType (NSUInteger, NSNoBorder 0);
    // `documentView` an NSView property.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSScrollView), alloc];
        let s: Retained<AnyObject> = msg_send![alloc, initWithFrame: frame];
        let _: () = msg_send![&*s, setHasVerticalScroller: true];
        let _: () = msg_send![&*s, setAutohidesScrollers: true];
        let _: () = msg_send![&*s, setBorderType: NO_BORDER];
        let _: () = msg_send![&*s, setDrawsBackground: false];
        let _: () = msg_send![&*s, setDocumentView: document];
        s
    }
}

/// The width and height a scroll view shows of its document.
pub(crate) fn scroll_content_size(s: &AnyObject) -> (f64, f64) {
    // SAFETY: NSScrollView.h `contentSize` is NSSize.
    let size: NSSize = unsafe { msg_send![s, contentSize] };
    (size.width, size.height)
}

/// How far a scroll view whose document is flipped is scrolled down.
pub(crate) fn scroll_offset(s: &AnyObject) -> f64 {
    // SAFETY: NSScrollView.h `contentView` is its NSClipView; NSView
    // `bounds` NSRect.
    unsafe {
        let clip: Retained<AnyObject> = msg_send![s, contentView];
        bounds(&clip).origin.y
    }
}

/// Scrolls a scroll view whose document is flipped down to `y`.
pub(crate) fn scroll_to(s: &AnyObject, y: f64) {
    // SAFETY: as in `scroll_to_top`.
    unsafe {
        let clip: Retained<AnyObject> = msg_send![s, contentView];
        let _: () = msg_send![&*clip, scrollToPoint: NSPoint::new(0.0, y.max(0.0))];
        let _: () = msg_send![s, reflectScrolledClipView: &*clip];
    }
}

/// Scrolls a scroll view whose document is flipped back to its top.
pub(crate) fn scroll_to_top(s: &AnyObject) {
    // SAFETY: NSScrollView.h `contentView` is its NSClipView; NSClipView.h
    // `-scrollToPoint:` takes NSPoint; NSScrollView
    // `-reflectScrolledClipView:` takes the clip view.
    unsafe {
        let clip: Retained<AnyObject> = msg_send![s, contentView];
        let _: () = msg_send![&*clip, scrollToPoint: NSPoint::new(0.0, 0.0)];
        let _: () = msg_send![s, reflectScrolledClipView: &*clip];
    }
}

/// Brings `window` to the front with the keyboard.
pub(crate) fn show(window: &AnyObject) {
    super::sys::present(window);
}

/// When the key window is not a terminal window and `action` stands for a
/// standard action there (`crate::menu::panel_selector`), sends that action
/// along the key window's responder chain and returns `true`.
pub(crate) fn panel_action(action: &str) -> bool {
    let Some(name) = crate::menu::panel_selector(action) else {
        return false;
    };
    let Ok(name) = std::ffi::CString::new(name) else {
        return false;
    };
    let selector = objc2::runtime::Sel::register(&name);
    let app = super::sys::app();
    // SAFETY: NSApplication.h `keyWindow` is an NSWindow or nil.
    let key: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, keyWindow] };
    let Some(key) = key else { return false };
    let terminal = super::window::cells()
        .iter()
        .any(|c| std::ptr::eq::<AnyObject>(&*c.window, &*key));
    if terminal {
        return false;
    }
    // SAFETY: NSApplication.h `-sendAction:to:from:` takes a SEL, a target
    // (nil: the key window's responder chain) and a sender, and returns
    // BOOL. The selectors are the standard edit and close actions, each
    // taking one sender.
    unsafe {
        let _: bool = msg_send![
            &*app,
            sendAction: selector,
            to: Option::<&AnyObject>::None,
            from: Option::<&AnyObject>::None
        ];
    }
    true
}
