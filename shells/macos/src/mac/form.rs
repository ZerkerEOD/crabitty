//! Windows of standard AppKit controls made from a `crate::form` tree: a
//! titled window whose content is a scrolling column (`NSStackView`) of
//! labels, buttons, check boxes, switches, text fields, pop-up buttons,
//! bordered groups and sections that open and close. The management pages,
//! plugin panels, the consent dialogs and the Plugins window are such
//! windows; each owns what its window means, this module only draws the
//! tree and reports what a person did ([`Event`]) by node id.
//!
//! A window is drawn again from a new tree only when the tree changed
//! ([`set_nodes`]); typing into a field changes no tree (AppKit holds the
//! text), so the field keeps its text and the keyboard. A rebuild gives
//! the keyboard back to the field of the same id.
//!
//! Every event reaches its handler from a fresh turn of the main queue,
//! never from inside the control's own action: a handler may close the
//! window or draw it again, which takes the control that sent the action
//! away.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use dispatch2::DispatchQueue;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel};
use objc2_foundation::{NSEdgeInsets, NSPoint, NSRect, NSSize, NSString};

use super::sys::ns_string;
use super::view::{NSResponder, NSView};
use crate::form::{Event, FieldValue, Node, Style, Tone};

// `NSRectFill` is AppKit's one C function used here (the QR symbol).
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    fn NSRectFill(rect: NSRect);
}

/// CoreGraphics' opaque colour, only ever handled by pointer (a layer's
/// border colour).
#[repr(C)]
pub(crate) struct CGColor {
    _private: [u8; 0],
}

// SAFETY: `CGColorRef` is `struct CGColor *`; its Objective-C type
// encoding is `^{CGColor=}`.
unsafe impl RefEncode for CGColor {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
}

/// `NSWindowStyleMask`: titled, closable, miniaturizable, resizable.
const STYLE: usize = 1 | 2 | 4 | 8;
/// `NSBackingStoreBuffered`.
const BUFFERED: usize = 2;
/// `NSUserInterfaceLayoutOrientation`.
const HORIZONTAL: isize = 0;
const VERTICAL: isize = 1;
/// `NSLayoutAttribute`.
const LEADING: isize = 5;
const CENTER_Y: isize = 10;
/// `NSButtonType`: push on push off, on off.
const PUSH_ON_PUSH_OFF: usize = 1;
const ON_OFF: usize = 6;
/// `NSBezelStyle`: disclosure triangle, recessed.
const DISCLOSURE: usize = 5;
const RECESSED: usize = 13;
/// `NSBoxType` separator.
const BOX_SEPARATOR: usize = 2;
/// `NSTextAlignmentLeft`.
const ALIGN_LEFT: isize = 0;
/// The margin around the column, points.
const MARGIN: f64 = 16.0;
/// The padding inside a bordered group.
const CARD_PAD: f64 = 12.0;

/// What a form window does with what a person does in it.
pub(crate) type Handler = Rc<dyn Fn(u64, Event)>;

/// What kind of control an id names (how its value is read).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Button,
    Field,
    TextView,
    Check,
    Popup,
    Disclosure,
}

struct Control {
    id: String,
    kind: Kind,
    view: Retained<AnyObject>,
}

struct Form {
    window: Retained<AnyObject>,
    _delegate: Retained<FormDelegate>,
    column: Retained<AnyObject>,
    width: f64,
    nodes: Vec<Node>,
    controls: Vec<Control>,
    handler: Handler,
    /// Closed by the program: no `Closed` event.
    closing: bool,
}

thread_local! {
    static FORMS: RefCell<HashMap<u64, Form>> = RefCell::new(HashMap::new());
    /// The control behind an AppKit object (its address): (form, id).
    static SENDERS: RefCell<HashMap<usize, (u64, String)>> = RefCell::new(HashMap::new());
    static TARGET: RefCell<Option<Retained<FormTarget>>> = const { RefCell::new(None) };
    static NEXT: Cell<u64> = const { Cell::new(1) };
    /// Work for later on the main thread, by number (`later`).
    static LATER: RefCell<HashMap<u64, Box<dyn FnOnce()>>> = RefCell::new(HashMap::new());
    static LATER_NEXT: Cell<u64> = const { Cell::new(1) };
}

fn target(mtm: MainThreadMarker) -> Retained<FormTarget> {
    TARGET.with(|t| {
        t.borrow_mut()
            .get_or_insert_with(|| FormTarget::new(mtm))
            .clone()
    })
}

fn addr(o: &AnyObject) -> usize {
    std::ptr::from_ref(o) as usize
}

/// Sends `event` of the control at `sender` to its form's handler, from a
/// fresh turn of the main queue.
fn emit(sender: &AnyObject, make: impl FnOnce(&str) -> Event) {
    let Some((key, id)) = SENDERS.with(|s| s.borrow().get(&addr(sender)).cloned()) else {
        return;
    };
    let event = make(&id);
    DispatchQueue::main().exec_async(move || deliver(key, event));
}

fn deliver(key: u64, event: Event) {
    let handler = FORMS.with(|f| f.borrow().get(&key).map(|f| Rc::clone(&f.handler)));
    if let Some(h) = handler {
        h(key, event);
    }
}

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`. The methods are
    // control actions (`-(void)action:(id)sender`) and the
    // `NSControlTextEditingDelegate` and `NSTextDelegate` notifications
    // (`-(void)controlTextDidChange:(NSNotification *)`,
    // `-(void)textDidChange:(NSNotification *)`), with those signatures.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    pub(crate) struct FormTarget;

    impl FormTarget {
        #[unsafe(method(pressed:))]
        fn pressed(&self, sender: &AnyObject) {
            emit(sender, |id| Event::Pressed(id.to_owned()));
        }

        #[unsafe(method(toggled:))]
        fn toggled(&self, sender: &AnyObject) {
            // SAFETY: NSButton.h and NSSwitch.h `state` is
            // NSControlStateValue (NSInteger; 1 = on).
            let state: isize = unsafe { msg_send![sender, state] };
            emit(sender, |id| Event::Toggled(id.to_owned(), state == 1));
        }

        #[unsafe(method(chose:))]
        fn chose(&self, sender: &AnyObject) {
            // SAFETY: NSPopUpButton.h `indexOfSelectedItem` is NSInteger.
            let i: isize = unsafe { msg_send![sender, indexOfSelectedItem] };
            emit(sender, |id| {
                Event::Chose(id.to_owned(), usize::try_from(i).unwrap_or(0))
            });
        }

        #[unsafe(method(committed:))]
        fn committed(&self, sender: &AnyObject) {
            let text = string_value(sender);
            emit(sender, |id| Event::Committed(id.to_owned(), text));
        }

        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, notification: &AnyObject) {
            // SAFETY: NSNotification.h `object` is the text field (an
            // `id`, nil only for notifications posted without one).
            let field: Option<Retained<AnyObject>> = unsafe { msg_send![notification, object] };
            if let Some(f) = field {
                let text = string_value(&f);
                emit(&f, |id| Event::Edited(id.to_owned(), text));
            }
        }

        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, notification: &AnyObject) {
            // SAFETY: as above; the object is the NSTextView; NSText.h
            // `string` is an NSString.
            let text = unsafe {
                let view: Option<Retained<AnyObject>> = msg_send![notification, object];
                view.map(|v| {
                    let s: Retained<NSString> = msg_send![&*v, string];
                    (v, s.to_string())
                })
            };
            if let Some((v, text)) = text {
                emit(&v, |id| Event::Edited(id.to_owned(), text));
            }
        }
    }

    unsafe impl NSObjectProtocol for FormTarget {}
);

impl FormTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject `-init`.
        unsafe { msg_send![super(this), init] }
    }
}

/// A form window's delegate's instance variables.
#[derive(Debug)]
pub(crate) struct FormDelegateIvars {
    key: u64,
}

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`. `windowWillClose:` is
    // NSWindowDelegate's (NSWindow.h) with its signature.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = FormDelegateIvars]
    pub(crate) struct FormDelegate;

    impl FormDelegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &AnyObject) {
            will_close(self.ivars().key);
        }
    }

    unsafe impl NSObjectProtocol for FormDelegate {}
);

impl FormDelegate {
    fn new(mtm: MainThreadMarker, key: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FormDelegateIvars { key });
        // SAFETY: NSObject `-init`.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSView may be subclassed; no `Drop`; `isFlipped` keeps
    // NSView.h's signature. The scrolling column's document view: flipped,
    // so a short column stays at the top.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    pub(crate) struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

/// A QR view's instance variables.
#[derive(Debug, Default)]
pub(crate) struct QrIvars {
    side: Cell<f64>,
    rects: RefCell<Vec<[u32; 4]>>,
}

define_class!(
    // SAFETY: NSView may be subclassed; no `Drop`; `isFlipped`,
    // `drawRect:` and `intrinsicContentSize` keep NSView.h's signatures.
    // `drawRect:` runs on the main thread with a current graphics context.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = QrIvars]
    pub(crate) struct QrView;

    impl QrView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic(&self) -> NSSize {
            let s = self.ivars().side.get();
            NSSize::new(s, s)
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let side = self.ivars().side.get();
            // SAFETY: NSColor.h `+whiteColor`/`+blackColor` return colours,
            // `-set` makes one current; NSGraphics.h `NSRectFill` fills a
            // rectangle of the current context (drawRect: has one).
            unsafe {
                let white: Retained<AnyObject> = msg_send![class!(NSColor), whiteColor];
                let _: () = msg_send![&*white, set];
                NSRectFill(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side)));
                let black: Retained<AnyObject> = msg_send![class!(NSColor), blackColor];
                let _: () = msg_send![&*black, set];
                for [x, y, w, h] in self.ivars().rects.borrow().iter() {
                    NSRectFill(NSRect::new(
                        NSPoint::new(f64::from(*x), f64::from(*y)),
                        NSSize::new(f64::from(*w), f64::from(*h)),
                    ));
                }
            }
        }
    }
);

// ----------------------------------------------------------- small makers

fn string_value(control: &AnyObject) -> String {
    // SAFETY: NSControl.h `stringValue` is an NSString.
    let s: Retained<NSString> = unsafe { msg_send![control, stringValue] };
    s.to_string()
}

/// Turns autoresizing constraints off for `view` (it is placed by
/// constraints).
fn manual(view: &AnyObject) {
    // SAFETY: NSView.h (NSLayoutConstraint.h category)
    // `translatesAutoresizingMaskIntoConstraints` is a BOOL property.
    unsafe {
        let _: () = msg_send![view, setTranslatesAutoresizingMaskIntoConstraints: false];
    }
}

/// `a.<anchor> == b.<anchor> + constant`, active.
fn pin(a: &AnyObject, b: &AnyObject, anchor: AnchorKind, constant: f64) {
    let (sa, sb) = match anchor {
        AnchorKind::Leading => (sel!(leadingAnchor), sel!(leadingAnchor)),
        AnchorKind::Trailing => (sel!(trailingAnchor), sel!(trailingAnchor)),
        AnchorKind::Top => (sel!(topAnchor), sel!(topAnchor)),
        AnchorKind::Bottom => (sel!(bottomAnchor), sel!(bottomAnchor)),
        AnchorKind::Width => (sel!(widthAnchor), sel!(widthAnchor)),
    };
    // SAFETY: NSView.h's anchor properties (`leadingAnchor` and the rest)
    // return NSLayoutAnchor objects; `performSelector:` (NSObject.h) sends
    // those getters, which take nothing. NSLayoutAnchor.h
    // `-constraintEqualToAnchor:constant:` takes an anchor of the same
    // axis and CGFloat and returns an NSLayoutConstraint, whose `active`
    // is a BOOL property.
    unsafe {
        let x: Retained<AnyObject> = msg_send![a, performSelector: sa];
        let y: Retained<AnyObject> = msg_send![b, performSelector: sb];
        let c: Retained<AnyObject> =
            msg_send![&*x, constraintEqualToAnchor: &*y, constant: constant];
        let _: () = msg_send![&*c, setActive: true];
    }
}

#[derive(Clone, Copy)]
enum AnchorKind {
    Leading,
    Trailing,
    Top,
    Bottom,
    Width,
}

/// `view.<width or height> == points`, active.
fn fixed(view: &AnyObject, width: Option<f64>, height: Option<f64>) {
    // SAFETY: NSView.h `widthAnchor`/`heightAnchor` are NSLayoutDimension;
    // NSLayoutAnchor.h `-constraintEqualToConstant:` takes CGFloat and
    // returns an NSLayoutConstraint (`active` BOOL).
    unsafe {
        if let Some(w) = width {
            let a: Retained<AnyObject> = msg_send![view, widthAnchor];
            let c: Retained<AnyObject> = msg_send![&*a, constraintEqualToConstant: w];
            let _: () = msg_send![&*c, setActive: true];
        }
        if let Some(h) = height {
            let a: Retained<AnyObject> = msg_send![view, heightAnchor];
            let c: Retained<AnyObject> = msg_send![&*a, constraintEqualToConstant: h];
            let _: () = msg_send![&*c, setActive: true];
        }
    }
}

fn stack(orientation: isize, spacing: f64, inset: f64) -> Retained<AnyObject> {
    // SAFETY: NSStackView.h: `-init`; `orientation`
    // (NSUserInterfaceLayoutOrientation, NSInteger), `alignment`
    // (NSLayoutAttribute, NSInteger), `spacing` (CGFloat) and `edgeInsets`
    // (NSEdgeInsets) properties.
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSStackView), alloc];
        let s: Retained<AnyObject> = msg_send![alloc, init];
        let _: () = msg_send![&*s, setOrientation: orientation];
        let _: () = msg_send![
            &*s,
            setAlignment: if orientation == VERTICAL { LEADING } else { CENTER_Y }
        ];
        let _: () = msg_send![&*s, setSpacing: spacing];
        let _: () = msg_send![
            &*s,
            setEdgeInsets: NSEdgeInsets {
                top: inset,
                left: inset,
                bottom: inset,
                right: inset,
            }
        ];
        manual(&s);
        s
    }
}

fn add_arranged(stack: &AnyObject, view: &AnyObject) {
    // SAFETY: NSStackView.h `-addArrangedSubview:` takes an NSView.
    unsafe {
        let _: () = msg_send![stack, addArrangedSubview: view];
    }
}

fn font(style: Style) -> Retained<AnyObject> {
    // SAFETY: NSFont.h: `+systemFontOfSize:`, `+boldSystemFontOfSize:` take
    // CGFloat; `+monospacedSystemFontOfSize:weight:` (macOS 10.15) takes
    // CGFloat and NSFontWeight (CGFloat; 0 is regular); each returns a font.
    unsafe {
        match style {
            Style::Title => msg_send![class!(NSFont), boldSystemFontOfSize: 17.0f64],
            Style::Heading => msg_send![class!(NSFont), boldSystemFontOfSize: 13.0f64],
            Style::Small => msg_send![class!(NSFont), systemFontOfSize: 11.0f64],
            Style::Mono => {
                msg_send![class!(NSFont), monospacedSystemFontOfSize: 12.0f64, weight: 0.0f64]
            }
            Style::Plain | Style::Dim | Style::Error | Style::Warning => {
                msg_send![class!(NSFont), systemFontOfSize: 13.0f64]
            }
        }
    }
}

fn color(style: Style) -> Option<Retained<AnyObject>> {
    // SAFETY: NSColor.h: the semantic colours are class properties that
    // return colours.
    unsafe {
        match style {
            Style::Dim | Style::Small => Some(msg_send![class!(NSColor), secondaryLabelColor]),
            Style::Error => Some(msg_send![class!(NSColor), systemRedColor]),
            Style::Warning => Some(msg_send![class!(NSColor), systemOrangeColor]),
            _ => None,
        }
    }
}

fn label(text: &str, style: Style, selectable: bool, width: f64) -> Retained<AnyObject> {
    // SAFETY: NSTextField.h `+wrappingLabelWithString:` (macOS 10.12)
    // takes an NSString and returns a label; `font`, `textColor`
    // properties; `selectable` BOOL; `preferredMaxLayoutWidth` CGFloat.
    unsafe {
        let l: Retained<AnyObject> =
            msg_send![class!(NSTextField), wrappingLabelWithString: &*ns_string(text)];
        let _: () = msg_send![&*l, setFont: &*font(style)];
        if let Some(c) = color(style) {
            let _: () = msg_send![&*l, setTextColor: &*c];
        }
        let _: () = msg_send![&*l, setSelectable: selectable];
        let _: () = msg_send![&*l, setPreferredMaxLayoutWidth: width.max(40.0)];
        l
    }
}

/// A scrolling, read-only or editable text view of `height` points.
fn text_view(
    text: &str,
    editable: bool,
    height: f64,
) -> (Retained<AnyObject>, Retained<AnyObject>) {
    // SAFETY: NSTextView.h `+scrollableTextView` (macOS 10.14) returns an
    // NSScrollView whose `documentView` is the NSTextView; NSText.h
    // `string`, `editable`, `selectable`, `font` properties; NSTextView
    // `richText` BOOL.
    unsafe {
        let scroll: Retained<AnyObject> = msg_send![class!(NSTextView), scrollableTextView];
        let tv: Retained<AnyObject> = msg_send![&*scroll, documentView];
        let _: () = msg_send![&*tv, setRichText: false];
        let _: () = msg_send![&*tv, setString: &*ns_string(text)];
        let _: () = msg_send![&*tv, setEditable: editable];
        let _: () = msg_send![&*tv, setSelectable: true];
        let _: () = msg_send![&*tv, setFont: &*font(Style::Mono)];
        manual(&scroll);
        fixed(&scroll, None, Some(height));
        (scroll, tv)
    }
}

// ------------------------------------------------------------- building

struct Builder<'a> {
    key: u64,
    mtm: MainThreadMarker,
    controls: &'a mut Vec<Control>,
}

impl Builder<'_> {
    fn register(&mut self, id: &str, kind: Kind, view: &Retained<AnyObject>) {
        SENDERS.with(|s| s.borrow_mut().insert(addr(view), (self.key, id.to_owned())));
        self.controls.push(Control {
            id: id.to_owned(),
            kind,
            view: view.clone(),
        });
    }

    fn target_action(&self, control: &AnyObject, action: objc2::runtime::Sel) {
        let t = target(self.mtm);
        // SAFETY: NSControl.h `target` is a weak `id` (the target lives for
        // the process in `TARGET`), `action` a SEL.
        unsafe {
            let _: () = msg_send![control, setTarget: &*t];
            let _: () = msg_send![control, setAction: action];
        }
    }

    fn delegate(&self, control: &AnyObject) {
        let t = target(self.mtm);
        // SAFETY: NSTextField.h and NSTextView.h `delegate` is a weak
        // delegate `id`; the target answers the text notifications.
        unsafe {
            let _: () = msg_send![control, setDelegate: &*t];
        }
    }

    fn caption(&mut self, into: &AnyObject, text: &Option<String>, width: f64) {
        if let Some(t) = text {
            let l = label(t, Style::Plain, false, width);
            add_arranged(into, &l);
        }
    }

    /// Adds `node` to the vertical stack `into` of `width` points.
    fn add(&mut self, into: &AnyObject, node: &Node, width: f64) {
        let (view, stretch) = self.make(into, node, width);
        if let Some(v) = view {
            add_arranged(into, &v);
            if stretch {
                // The column has no edge insets: the whole width.
                pin(&v, into, AnchorKind::Width, 0.0);
            }
        }
    }

    /// The view for `node` (`None` when the node added its own views to
    /// `into`), and whether it takes the column's whole width.
    fn make(
        &mut self,
        into: &AnyObject,
        node: &Node,
        width: f64,
    ) -> (Option<Retained<AnyObject>>, bool) {
        match node {
            Node::Label {
                text,
                style,
                selectable,
            } => (Some(label(text, *style, *selectable, width)), true),
            Node::Button {
                id,
                title,
                enabled,
                tone,
                default,
            } => {
                let t = target(self.mtm);
                // SAFETY: NSButton.h `+buttonWithTitle:target:action:`
                // (macOS 10.12) takes an NSString, a target and a SEL;
                // `keyEquivalent` an NSString; NSControl `enabled` BOOL;
                // `hasDestructiveAction` (macOS 11) BOOL; `bezelColor`
                // (macOS 10.12.2) an NSColor.
                let b: Retained<AnyObject> = unsafe {
                    let b: Retained<AnyObject> = msg_send![
                        class!(NSButton),
                        buttonWithTitle: &*ns_string(title),
                        target: &*t,
                        action: sel!(pressed:)
                    ];
                    let _: () = msg_send![&*b, setEnabled: *enabled];
                    if *default {
                        let _: () = msg_send![&*b, setKeyEquivalent: &*ns_string("\r")];
                    }
                    match tone {
                        Tone::Destructive => {
                            let _: () = msg_send![&*b, setHasDestructiveAction: true];
                        }
                        Tone::Suggested => {
                            let c: Retained<AnyObject> =
                                msg_send![class!(NSColor), controlAccentColor];
                            let _: () = msg_send![&*b, setBezelColor: &*c];
                        }
                        Tone::Normal => {}
                    }
                    b
                };
                self.register(id, Kind::Button, &b);
                (Some(b), false)
            }
            Node::Check { id, title, on } => {
                let t = target(self.mtm);
                // SAFETY: NSButton.h `+checkboxWithTitle:target:action:`
                // (macOS 10.12); `state` NSControlStateValue (NSInteger).
                let b: Retained<AnyObject> = unsafe {
                    let b: Retained<AnyObject> = msg_send![
                        class!(NSButton),
                        checkboxWithTitle: &*ns_string(title),
                        target: &*t,
                        action: sel!(toggled:)
                    ];
                    let _: () = msg_send![&*b, setState: isize::from(*on)];
                    b
                };
                self.register(id, Kind::Check, &b);
                (Some(b), false)
            }
            Node::Switch { id, on } => {
                // SAFETY: NSSwitch.h (macOS 10.15): `-init`; `state`
                // NSControlStateValue (NSInteger).
                let s: Retained<AnyObject> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSSwitch), alloc];
                    let s: Retained<AnyObject> = msg_send![alloc, init];
                    let _: () = msg_send![&*s, setState: isize::from(*on)];
                    s
                };
                self.target_action(&s, sel!(toggled:));
                self.register(id, Kind::Check, &s);
                (Some(s), false)
            }
            Node::Field {
                id,
                label: cap,
                text,
                secret,
                multiline,
            } => {
                self.caption(into, cap, width);
                if *multiline {
                    let (scroll, tv) = text_view(text, true, 72.0);
                    self.delegate(&tv);
                    self.register(id, Kind::TextView, &tv);
                    return (Some(scroll), true);
                }
                let cls = if *secret {
                    class!(NSSecureTextField)
                } else {
                    class!(NSTextField)
                };
                // SAFETY: NSTextField.h `+textFieldWithString:` takes an
                // NSString and returns a field of the receiving class (an
                // NSSecureTextField shows dots).
                let f: Retained<AnyObject> =
                    unsafe { msg_send![cls, textFieldWithString: &*ns_string(text)] };
                self.target_action(&f, sel!(committed:));
                self.delegate(&f);
                self.register(id, Kind::Field, &f);
                (Some(f), true)
            }
            Node::Search { id, text } => {
                // SAFETY: NSSearchField.h `-init`; NSControl `stringValue`.
                let f: Retained<AnyObject> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSSearchField), alloc];
                    let f: Retained<AnyObject> = msg_send![alloc, init];
                    let _: () = msg_send![&*f, setStringValue: &*ns_string(text)];
                    f
                };
                self.delegate(&f);
                self.register(id, Kind::Field, &f);
                (Some(f), true)
            }
            Node::Choice {
                id,
                label: cap,
                options,
                selected,
            } => {
                let row = stack(HORIZONTAL, 8.0, 0.0);
                if let Some(c) = cap {
                    add_arranged(&row, &label(c, Style::Plain, false, width / 2.0));
                }
                // SAFETY: NSPopUpButton.h `-initWithFrame:pullsDown:`;
                // `menu` an NSMenu, NSMenu.h
                // `-addItemWithTitle:action:keyEquivalent:` (items with the
                // same title are kept, unlike `addItemWithTitle:`);
                // `-selectItemAtIndex:` takes NSInteger.
                let p: Retained<AnyObject> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSPopUpButton), alloc];
                    let p: Retained<AnyObject> = msg_send![
                        alloc,
                        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, 26.0)),
                        pullsDown: false
                    ];
                    let menu: Retained<AnyObject> = msg_send![&*p, menu];
                    for o in options {
                        let _: Retained<AnyObject> = msg_send![
                            &*menu,
                            addItemWithTitle: &*ns_string(o),
                            action: Option::<objc2::runtime::Sel>::None,
                            keyEquivalent: &*ns_string("")
                        ];
                    }
                    let _: () = msg_send![
                        &*p,
                        selectItemAtIndex: isize::try_from(*selected).unwrap_or(0)
                    ];
                    p
                };
                self.target_action(&p, sel!(chose:));
                self.register(id, Kind::Popup, &p);
                add_arranged(&row, &p);
                (Some(row), true)
            }
            Node::TextBlock(text) => {
                let (scroll, _) = text_view(text, false, 240.0);
                (Some(scroll), true)
            }
            Node::ListRow { id, text, selected } => {
                let t = target(self.mtm);
                // SAFETY: as for `Node::Button`; NSButton.h
                // `-setButtonType:` takes NSButtonType (NSUInteger),
                // `bezelStyle` NSBezelStyle (NSUInteger), NSControl
                // `alignment` NSTextAlignment (NSInteger), `state`.
                let b: Retained<AnyObject> = unsafe {
                    let b: Retained<AnyObject> = msg_send![
                        class!(NSButton),
                        buttonWithTitle: &*ns_string(text),
                        target: &*t,
                        action: sel!(pressed:)
                    ];
                    let _: () = msg_send![&*b, setButtonType: PUSH_ON_PUSH_OFF];
                    let _: () = msg_send![&*b, setBezelStyle: RECESSED];
                    let _: () = msg_send![&*b, setAlignment: ALIGN_LEFT];
                    let _: () = msg_send![&*b, setState: isize::from(*selected)];
                    b
                };
                self.register(id, Kind::Button, &b);
                (Some(b), true)
            }
            Node::Qr { side, rects } => {
                let side = f64::from(*side);
                let v = QrView::alloc(self.mtm).set_ivars(QrIvars {
                    side: Cell::new(side),
                    rects: RefCell::new(rects.clone()),
                });
                // SAFETY: NSView.h `-initWithFrame:` (`init` family).
                let v: Retained<QrView> = unsafe {
                    msg_send![
                        super(v),
                        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side))
                    ]
                };
                let v: Retained<AnyObject> = Retained::into_super(Retained::into_super(
                    Retained::into_super(Retained::into_super(v)),
                ));
                manual(&v);
                fixed(&v, Some(side), Some(side));
                (Some(v), false)
            }
            Node::Row(children) => {
                let row = stack(HORIZONTAL, 8.0, 0.0);
                let each = width / (children.len().max(1) as f64);
                for c in children {
                    if let (Some(v), _) = self.make(&row, c, each) {
                        add_arranged(&row, &v);
                    }
                }
                (Some(row), true)
            }
            Node::Card(children) => {
                let card = stack(VERTICAL, 6.0, CARD_PAD);
                // SAFETY: NSView.h `wantsLayer` BOOL, `layer` a CALayer;
                // CALayer.h `borderWidth`, `cornerRadius` CGFloat,
                // `borderColor` a CGColorRef; NSColor.h `separatorColor`
                // (macOS 10.14) and `CGColor` (macOS 10.8, a CGColorRef the
                // colour owns; the layer retains it).
                unsafe {
                    let _: () = msg_send![&*card, setWantsLayer: true];
                    let layer: Option<Retained<AnyObject>> = msg_send![&*card, layer];
                    if let Some(l) = layer {
                        let _: () = msg_send![&*l, setBorderWidth: 1.0f64];
                        let _: () = msg_send![&*l, setCornerRadius: 8.0f64];
                        let c: Retained<AnyObject> = msg_send![class!(NSColor), separatorColor];
                        let cg: *const CGColor = msg_send![&*c, CGColor];
                        let _: () = msg_send![&*l, setBorderColor: cg];
                    }
                }
                let inner = width - 2.0 * CARD_PAD - 2.0;
                for c in children {
                    let (v, stretch) = self.make(&card, c, inner);
                    if let Some(v) = v {
                        add_arranged(&card, &v);
                        if stretch {
                            pin(&v, &card, AnchorKind::Width, -2.0 * CARD_PAD);
                        }
                    }
                }
                (Some(card), true)
            }
            Node::Section {
                id,
                title,
                open,
                children,
            } => {
                let col = stack(VERTICAL, 6.0, 0.0);
                let head = stack(HORIZONTAL, 4.0, 0.0);
                // SAFETY: NSButton.h: `-init`, `-setButtonType:`,
                // `bezelStyle`, `title` (NSString), `state`.
                let d: Retained<AnyObject> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSButton), alloc];
                    let d: Retained<AnyObject> = msg_send![alloc, init];
                    let _: () = msg_send![&*d, setButtonType: ON_OFF];
                    let _: () = msg_send![&*d, setBezelStyle: DISCLOSURE];
                    let _: () = msg_send![&*d, setTitle: &*ns_string("")];
                    let _: () = msg_send![&*d, setState: isize::from(*open)];
                    d
                };
                self.target_action(&d, sel!(toggled:));
                self.register(id, Kind::Disclosure, &d);
                add_arranged(&head, &d);
                add_arranged(&head, &label(title, Style::Heading, false, width - 24.0));
                add_arranged(&col, &head);
                if *open {
                    for c in children {
                        let (v, stretch) = self.make(&col, c, width - 16.0);
                        if let Some(v) = v {
                            add_arranged(&col, &v);
                            if stretch {
                                pin(&v, &col, AnchorKind::Width, -16.0);
                            }
                        }
                    }
                }
                (Some(col), true)
            }
            Node::Separator => {
                // SAFETY: NSBox.h `-init`, `boxType` (NSBoxType, NSUInteger).
                let b: Retained<AnyObject> = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSBox), alloc];
                    let b: Retained<AnyObject> = msg_send![alloc, init];
                    let _: () = msg_send![&*b, setBoxType: BOX_SEPARATOR];
                    b
                };
                manual(&b);
                (Some(b), true)
            }
        }
    }
}

// ---------------------------------------------------------------- windows

/// Where a new form window goes and how big it is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Size {
    /// Content width, points.
    pub width: f64,
    /// Content height, points; with `fit` the most it grows to.
    pub height: f64,
    /// Fit the height to the content (up to `height`).
    pub fit: bool,
}

/// Opens a form window titled `title` showing `nodes`; `handler` gets what
/// a person does in it. Returns its key.
pub(crate) fn open(
    mtm: MainThreadMarker,
    title: &str,
    size: Size,
    nodes: Vec<Node>,
    handler: Handler,
) -> u64 {
    let key = NEXT.with(|n| {
        let k = n.get();
        n.set(k + 1);
        k
    });
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.width, size.height));
    let delegate = FormDelegate::new(mtm, key);
    let doc = FlippedView::alloc(mtm).set_ivars(());
    // SAFETY: NSWindow.h `-initWithContentRect:styleMask:backing:defer:`
    // (`init` family), `releasedWhenClosed` BOOL (kept by `FORMS`), `title`
    // NSString, `delegate` weak (kept in `Form`), `contentView` NSView,
    // `-center`. NSScrollView.h `-initWithFrame:`, `hasVerticalScroller`,
    // `autohidesScrollers`, `drawsBackground` BOOL, `documentView` NSView,
    // `contentView` its NSClipView. NSView `-initWithFrame:`,
    // `-addSubview:`.
    let (window, column) = unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
        let w: Retained<AnyObject> = msg_send![
            alloc,
            initWithContentRect: rect,
            styleMask: STYLE,
            backing: BUFFERED,
            defer: false
        ];
        let _: () = msg_send![&*w, setReleasedWhenClosed: false];
        let _: () = msg_send![&*w, setTitle: &*ns_string(title)];
        let _: () = msg_send![&*w, setDelegate: &*delegate];
        let alloc: Allocated<AnyObject> = msg_send![class!(NSScrollView), alloc];
        let scroll: Retained<AnyObject> = msg_send![alloc, initWithFrame: rect];
        let _: () = msg_send![&*scroll, setHasVerticalScroller: true];
        let _: () = msg_send![&*scroll, setAutohidesScrollers: true];
        let _: () = msg_send![&*scroll, setDrawsBackground: false];
        let doc: Retained<FlippedView> = msg_send![super(doc), initWithFrame: rect];
        let doc: Retained<AnyObject> = Retained::into_super(Retained::into_super(
            Retained::into_super(Retained::into_super(doc)),
        ));
        manual(&doc);
        let _: () = msg_send![&*scroll, setDocumentView: &*doc];
        let clip: Retained<AnyObject> = msg_send![&*scroll, contentView];
        pin(&doc, &clip, AnchorKind::Leading, 0.0);
        pin(&doc, &clip, AnchorKind::Top, 0.0);
        pin(&doc, &clip, AnchorKind::Width, 0.0);
        let column = stack(VERTICAL, 10.0, 0.0);
        let _: () = msg_send![&*doc, addSubview: &*column];
        pin(&column, &doc, AnchorKind::Leading, MARGIN);
        pin(&column, &doc, AnchorKind::Trailing, -MARGIN);
        pin(&column, &doc, AnchorKind::Top, MARGIN);
        pin(&column, &doc, AnchorKind::Bottom, -MARGIN);
        let _: () = msg_send![&*w, setContentView: &*scroll];
        let _: () = msg_send![&*w, center];
        (w, column)
    };
    FORMS.with(|f| {
        f.borrow_mut().insert(
            key,
            Form {
                window: window.clone(),
                _delegate: delegate,
                column,
                width: size.width - 2.0 * MARGIN,
                nodes: Vec::new(),
                controls: Vec::new(),
                handler,
                closing: false,
            },
        );
    });
    build(key, mtm, nodes);
    if size.fit {
        fit(key, size.height);
    }
    super::sys::present(&window);
    key
}

/// Fits the window's height to its content, at most `max` points.
fn fit(key: u64, max: f64) {
    let Some((window, column, width)) = FORMS.with(|f| {
        f.borrow()
            .get(&key)
            .map(|f| (f.window.clone(), f.column.clone(), f.width))
    }) else {
        return;
    };
    // SAFETY: NSView.h (NSConstraintBasedLayoutInstallingConstraints)
    // `fittingSize` is an NSSize; NSWindow.h `-setContentSize:`, `-center`.
    unsafe {
        let s: NSSize = msg_send![&*column, fittingSize];
        let h = (s.height + 2.0 * MARGIN).min(max).max(120.0);
        let _: () = msg_send![&*window, setContentSize: NSSize::new(width + 2.0 * MARGIN, h)];
        let _: () = msg_send![&*window, center];
    }
}

fn forget_senders(key: u64) {
    SENDERS.with(|s| s.borrow_mut().retain(|_, (k, _)| *k != key));
}

/// The id of the control that has the keyboard in form `key`, if any.
fn focused(key: u64) -> Option<String> {
    FORMS.with(|f| {
        let f = f.borrow();
        let form = f.get(&key)?;
        // SAFETY: NSWindow.h `firstResponder` is an NSResponder or nil;
        // while a field is edited it is the window's field editor (an
        // NSTextView) whose NSText.h `delegate` is the field.
        unsafe {
            let r: Option<Retained<AnyObject>> = msg_send![&*form.window, firstResponder];
            let r = r?;
            let is_text: bool = msg_send![&*r, isKindOfClass: class!(NSTextView)];
            let field: Retained<AnyObject> = if is_text {
                let d: Option<Retained<AnyObject>> = msg_send![&*r, delegate];
                d.unwrap_or(r)
            } else {
                r
            };
            form.controls
                .iter()
                .find(|c| addr(&c.view) == addr(&field))
                .map(|c| c.id.clone())
        }
    })
}

fn build(key: u64, mtm: MainThreadMarker, nodes: Vec<Node>) {
    let keep = focused(key);
    forget_senders(key);
    let Some((column, width)) =
        FORMS.with(|f| f.borrow().get(&key).map(|f| (f.column.clone(), f.width)))
    else {
        return;
    };
    // SAFETY: NSStackView.h `arrangedSubviews` is an NSArray of views;
    // `-removeArrangedSubview:`; NSView `-removeFromSuperview`; NSArray
    // `count`, `objectAtIndex:`.
    unsafe {
        let views: Retained<AnyObject> = msg_send![&*column, arrangedSubviews];
        let n: usize = msg_send![&*views, count];
        for i in 0..n {
            let v: Retained<AnyObject> = msg_send![&*views, objectAtIndex: i];
            let _: () = msg_send![&*column, removeArrangedSubview: &*v];
            let _: () = msg_send![&*v, removeFromSuperview];
        }
    }
    let mut controls = Vec::new();
    {
        let mut b = Builder {
            key,
            mtm,
            controls: &mut controls,
        };
        for n in &nodes {
            b.add(&column, n, width);
        }
    }
    let window = FORMS.with(|f| {
        let mut f = f.borrow_mut();
        let form = f.get_mut(&key)?;
        form.nodes = nodes;
        form.controls = controls;
        Some(form.window.clone())
    });
    if let (Some(id), Some(w)) = (keep, window)
        && let Some(c) = control(key, &id)
    {
        // SAFETY: NSWindow.h `-makeFirstResponder:` takes a responder and
        // returns BOOL; NSControl.h `currentEditor` is the field editor (an
        // NSText) or nil; NSText.h `-setSelectedRange:` takes NSRange (in
        // UTF-16 units, as `length` of NSString counts). Selecting nothing
        // at the end keeps typing going where it was.
        unsafe {
            let _: bool = msg_send![&*w, makeFirstResponder: &*c];
            let control: bool = msg_send![&*c, respondsToSelector: sel!(currentEditor)];
            let editor: Option<Retained<AnyObject>> = if control {
                msg_send![&*c, currentEditor]
            } else {
                None
            };
            if let Some(e) = editor {
                let s: Retained<NSString> = msg_send![&*c, stringValue];
                let n = s.length();
                let _: () = msg_send![&*e, setSelectedRange: objc2_foundation::NSRange::new(n, 0)];
            }
        }
    }
}

fn control(key: u64, id: &str) -> Option<Retained<AnyObject>> {
    FORMS.with(|f| {
        f.borrow()
            .get(&key)?
            .controls
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.view.clone())
    })
}

/// Shows `nodes` in form `key`, drawn again only when they changed.
pub(crate) fn set_nodes(key: u64, nodes: Vec<Node>) {
    let same = FORMS.with(|f| f.borrow().get(&key).map(|f| f.nodes == nodes));
    if same != Some(false) {
        return;
    }
    if let Some(mtm) = MainThreadMarker::new() {
        build(key, mtm, nodes);
    }
}

/// The window's title.
pub(crate) fn set_title(key: u64, title: &str) {
    if let Some(w) = window(key) {
        super::sys::set_title(&w, title);
    }
}

/// The window of form `key`.
pub(crate) fn window(key: u64) -> Option<Retained<AnyObject>> {
    FORMS.with(|f| f.borrow().get(&key).map(|f| f.window.clone()))
}

/// Whether form `key` is open.
pub(crate) fn is_open(key: u64) -> bool {
    FORMS.with(|f| f.borrow().contains_key(&key))
}

/// Brings form `key` to the front.
pub(crate) fn present(key: u64) {
    if let Some(w) = window(key) {
        super::sys::present(&w);
    }
}

/// Closes form `key` without a `Closed` event (the program closed it).
pub(crate) fn close(key: u64) {
    let w = FORMS.with(|f| {
        let mut f = f.borrow_mut();
        let form = f.get_mut(&key)?;
        form.closing = true;
        Some(form.window.clone())
    });
    if let Some(w) = w {
        super::sys::close(&w);
    }
}

/// `windowWillClose:` of form `key`.
fn will_close(key: u64) {
    forget_senders(key);
    let gone = FORMS.with(|f| f.borrow_mut().remove(&key));
    if let Some(form) = gone
        && !form.closing
    {
        let h = Rc::clone(&form.handler);
        later(std::time::Duration::ZERO, move || h(key, Event::Closed));
    }
}

/// The value a control of form `key` holds now.
pub(crate) fn value(key: u64, id: &str) -> Option<FieldValue> {
    let (kind, view) = FORMS.with(|f| {
        f.borrow()
            .get(&key)?
            .controls
            .iter()
            .find(|c| c.id == id)
            .map(|c| (c.kind, c.view.clone()))
    })?;
    // SAFETY: NSText.h `string` (an NSTextView); NSButton/NSSwitch
    // `state`; NSPopUpButton `indexOfSelectedItem` (NSInteger).
    unsafe {
        Some(match kind {
            Kind::Field => FieldValue::Text(string_value(&view)),
            Kind::TextView => {
                let s: Retained<NSString> = msg_send![&*view, string];
                FieldValue::Text(s.to_string())
            }
            Kind::Check | Kind::Disclosure => {
                let s: isize = msg_send![&*view, state];
                FieldValue::On(s == 1)
            }
            Kind::Popup => {
                let i: isize = msg_send![&*view, indexOfSelectedItem];
                FieldValue::Index(usize::try_from(i).unwrap_or(0))
            }
            Kind::Button => return None,
        })
    }
}

/// Turns control `id` of form `key` on or off (a consent's accept button
/// once armed).
pub(crate) fn set_enabled(key: u64, id: &str, on: bool) {
    if let Some(c) = control(key, id) {
        // SAFETY: NSControl.h `enabled` is BOOL.
        unsafe {
            let _: () = msg_send![&*c, setEnabled: on];
        }
    }
}

/// Whether control `id` of form `key` can be used.
pub(crate) fn enabled(key: u64, id: &str) -> Option<bool> {
    let c = control(key, id)?;
    // SAFETY: NSControl.h `enabled` (getter `isEnabled`) is BOOL.
    Some(unsafe { msg_send![&*c, isEnabled] })
}

/// Clicks control `id` of form `key` as a person does (`performClick:`;
/// what the end-to-end test drives).
pub(crate) fn click(key: u64, id: &str) -> bool {
    let Some(c) = control(key, id) else {
        return false;
    };
    // SAFETY: NSControl.h `-performClick:` takes the sender (nil); it sends
    // the control's action as a click does.
    unsafe {
        let _: () = msg_send![&*c, performClick: Option::<&AnyObject>::None];
    }
    true
}

/// What the end-to-end test reads about every form window: its key, title
/// and the ids of its controls.
pub(crate) fn facts() -> Vec<(u64, String, Vec<String>)> {
    let forms: Vec<(u64, Retained<AnyObject>, Vec<String>)> = FORMS.with(|f| {
        f.borrow()
            .iter()
            .map(|(k, f)| {
                (
                    *k,
                    f.window.clone(),
                    f.controls.iter().map(|c| c.id.clone()).collect(),
                )
            })
            .collect()
    });
    forms
        .into_iter()
        .map(|(k, w, ids)| {
            // SAFETY: NSWindow.h `title` is an NSString.
            let t: Retained<NSString> = unsafe { msg_send![&*w, title] };
            (k, t.to_string(), ids)
        })
        .collect()
}

/// The nodes form `key` shows.
pub(crate) fn nodes(key: u64) -> Vec<Node> {
    FORMS.with(|f| {
        f.borrow()
            .get(&key)
            .map(|f| f.nodes.clone())
            .unwrap_or_default()
    })
}

/// After `delay`, runs `f` on the main thread. The closure stays on the
/// main thread (in `LATER`); only its number travels through the main
/// dispatch queue, which needs `Send` work.
pub(crate) fn later(delay: std::time::Duration, f: impl FnOnce() + 'static) {
    let token = LATER_NEXT.with(|n| {
        let t = n.get();
        n.set(t + 1);
        t
    });
    LATER.with(|l| l.borrow_mut().insert(token, Box::new(f)));
    let run = move || {
        if let Some(f) = LATER.with(|l| l.borrow_mut().remove(&token)) {
            f();
        }
    };
    match dispatch2::DispatchTime::try_from(delay) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, run);
        }
        Err(()) => DispatchQueue::main().exec_async(run),
    }
}
