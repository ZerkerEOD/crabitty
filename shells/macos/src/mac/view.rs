//! The classes the shell defines in the Objective-C runtime: the terminal's
//! view (an `NSView` that is the text system's client), each window's
//! delegate, and the application's delegate, which is also the target of
//! the menu bar.
//!
//! AppKit calls these methods on the main thread. None of them holds a
//! window's state across a call back into AppKit: the view keeps the
//! text system's state (a key being interpreted, the marked text) in its
//! own instance variables and hands the core's input to `window::input`,
//! which borrows the window's state only for that.
//!
//! Text input (Apple, "NSTextInputClient"): a key press with no Command
//! goes to `interpretKeyEvents:`, and the text system answers with
//! `insertText:replacementRange:` (typed text), `setMarkedText:...` (a
//! composition: a dead key, an input method's pre-edit), or
//! `doCommandBySelector:` (a key that types nothing, such as Return, the
//! arrows or Control+C). A plain key that typed text becomes one key event
//! with that text; text that ends a composition is the input method's
//! commit; a key the text system only named a command for is sent as the
//! key itself, which the core encodes.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, Sel};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, extern_class, extern_protocol,
    msg_send,
};
use objc2_foundation::{NSArray, NSAttributedString, NSPoint, NSRange, NSRect, NSSize};

use super::{app, sys, tab_drag, window};
use crate::keys::{self, RawKey};
use crabitty_core::{ImeEvent, InputEvent};

extern_class!(
    /// AppKit's `NSResponder` (NSResponder.h), declared for subclassing.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NSResponder"]
    pub(crate) struct NSResponder;
);

extern_class!(
    /// AppKit's `NSView` (NSView.h), declared for subclassing.
    #[unsafe(super(NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NSView"]
    pub(crate) struct NSView;
);

extern_protocol!(
    /// AppKit's `NSTextInputClient` protocol (NSTextInputClient.h): its
    /// methods are defined by [`TerminalView`].
    ///
    /// # Safety
    ///
    /// The name is AppKit's protocol, which inherits from `NSObject`.
    #[name = "NSTextInputClient"]
    // The `# Safety` section above does not reach the trait the macro
    // makes.
    #[allow(clippy::missing_safety_doc)]
    pub(crate) unsafe trait NSTextInputClient: NSObjectProtocol {}
);

extern_protocol!(
    /// AppKit's `NSDraggingSource` protocol (NSDragging.h): the view is the
    /// source of a tab's dragging session; its methods are defined by
    /// [`TerminalView`].
    ///
    /// # Safety
    ///
    /// The name is AppKit's protocol, which inherits from `NSObject`.
    #[name = "NSDraggingSource"]
    // As for `NSTextInputClient`.
    #[allow(clippy::missing_safety_doc)]
    pub(crate) unsafe trait NSDraggingSource: NSObjectProtocol {}
);

/// A key being interpreted by the text system.
#[derive(Debug, Default)]
struct KeyTxn {
    /// Text the text system typed for the key.
    inserted: Option<String>,
    /// The text system named a command for it.
    command: bool,
    /// A composition was going on before the key, or began with it.
    composing: bool,
}

/// The view's instance variables.
#[derive(Debug)]
pub(crate) struct ViewIvars {
    key: u64,
    txn: RefCell<Option<KeyTxn>>,
    marked: RefCell<String>,
    tracking: RefCell<Option<Retained<AnyObject>>>,
}

/// `NSNotFound`.
const NOT_FOUND: usize = isize::MAX as usize;

define_class!(
    // SAFETY: NSView may be subclassed; this class implements no `Drop`,
    // and its overrides keep the signatures NSView.h and NSResponder.h
    // declare (checked by objc2 in debug builds).
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewIvars]
    pub(crate) struct TerminalView;

    impl TerminalView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&AnyObject>) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            window::input(self.ivars().key, InputEvent::Focus(true));
            true
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            window::input(self.ivars().key, InputEvent::Focus(false));
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &AnyObject) {
            self.key_down_impl(event);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &AnyObject) {
            if !self.ivars().marked.borrow().is_empty() {
                return;
            }
            let raw = sys::raw_key(event);
            if let Some(k) = keys::key_input(&raw, true, "") {
                window::input(self.ivars().key, InputEvent::Key(k));
            }
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &AnyObject) {
            let (code, flags) = sys::flags_event(event);
            if let Some(k) = keys::modifier_input(code, flags) {
                window::input(self.ivars().key, InputEvent::Key(k));
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Down);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Up);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Moved);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Down);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Up);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Moved);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Down);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Up);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Moved);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Moved);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, event: &AnyObject) {
            window::mouse(self.ivars().key, self, event, window::MouseKind::Left);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &AnyObject) {
            window::scroll(self.ivars().key, self, event);
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView.h `-setFrameSize:` takes NSSize; the superclass
            // does the resizing.
            unsafe {
                let _: () = msg_send![super(self), setFrameSize: size];
            }
            window::resized(self.ivars().key);
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn did_change_backing(&self) {
            window::resized(self.ivars().key);
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &AnyObject) -> usize {
            // Files and text: NSDragOperationCopy, the drop types a copy of
            // what was dragged. A tab of this process: whether the window
            // would take it here (`tab_drag`).
            tab_drag::dragging_at(self.ivars().key, self, sender)
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, sender: &AnyObject) -> usize {
            tab_drag::dragging_at(self.ivars().key, self, sender)
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, sender: Option<&AnyObject>) {
            tab_drag::dragging_exited(self.ivars().key, sender);
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &AnyObject) -> bool {
            // A tab of this process: whether its window took it.
            tab_drag::perform(self.ivars().key, self, sender)
                .unwrap_or_else(|| Self::drop_files_or_text(self.ivars().key, sender))
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            self.track_mouse_exits();
            // SAFETY: NSView.h `-updateTrackingAreas` takes nothing; the
            // documentation asks overrides to call the superclass.
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
        }
    }

    unsafe impl NSObjectProtocol for TerminalView {}

    // The source of a tab's dragging session (`tab_drag::begin`).
    unsafe impl NSDraggingSource for TerminalView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(&self, _session: &AnyObject, context: isize) -> usize {
            tab_drag::source_operations(context)
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn session_ended(&self, _session: &AnyObject, point: NSPoint, operation: usize) {
            tab_drag::session_ended(point, operation);
        }
    }

    unsafe impl NSTextInputClient for TerminalView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            let text = sys::text_of(string);
            let iv = self.ivars();
            let was_marked = !iv.marked.borrow().is_empty();
            iv.marked.borrow_mut().clear();
            {
                let mut txn = iv.txn.borrow_mut();
                if let Some(t) = txn.as_mut()
                    && !t.composing
                    && !was_marked
                {
                    // A plain key that typed text: sent as that key.
                    t.inserted.get_or_insert_with(String::new).push_str(&text);
                    return;
                }
                if let Some(t) = txn.as_mut() {
                    t.composing = true;
                }
            }
            if was_marked {
                window::input(
                    iv.key,
                    InputEvent::Ime(ImeEvent::Preedit {
                        text: String::new(),
                        caret: None,
                        highlight: None,
                    }),
                );
            }
            if !text.is_empty() {
                window::input(iv.key, InputEvent::Ime(ImeEvent::Commit(text)));
            }
        }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command_by_selector(&self, _selector: Sel) {
            if let Some(t) = self.ivars().txn.borrow_mut().as_mut() {
                t.command = true;
            }
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, string: &AnyObject, selected: NSRange, _replacement: NSRange) {
            let text = sys::text_of(string);
            let iv = self.ivars();
            if let Some(t) = iv.txn.borrow_mut().as_mut() {
                t.composing = true;
            }
            *iv.marked.borrow_mut() = text.clone();
            // The caret is a position in UTF-16 units of the marked text.
            let caret = utf16_to_byte(&text, selected.location.saturating_add(selected.length));
            window::input(
                iv.key,
                InputEvent::Ime(ImeEvent::Preedit {
                    text,
                    caret: Some(caret),
                    highlight: None,
                }),
            );
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            let iv = self.ivars();
            let was = !iv.marked.borrow().is_empty();
            iv.marked.borrow_mut().clear();
            if was {
                window::input(
                    iv.key,
                    InputEvent::Ime(ImeEvent::Preedit {
                        text: String::new(),
                        caret: None,
                        highlight: None,
                    }),
                );
            }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange {
                location: NOT_FOUND,
                length: 0,
            }
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let n = self.ivars().marked.borrow().encode_utf16().count();
            if n == 0 {
                NSRange {
                    location: NOT_FOUND,
                    length: 0,
                }
            } else {
                NSRange {
                    location: 0,
                    length: n,
                }
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            !self.ivars().marked.borrow().is_empty()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(
            &self,
            _range: NSRange,
            _actual: *mut NSRange,
        ) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> Retained<NSArray<AnyObject>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect(&self, _range: NSRange, _actual: *mut NSRange) -> NSRect {
            window::ime_screen_rect(self.ivars().key)
                .unwrap_or(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _point: NSPoint) -> usize {
            NOT_FOUND
        }
    }
);

/// The byte offset in `text` of the `units`th UTF-16 unit (clamped).
fn utf16_to_byte(text: &str, units: usize) -> usize {
    let mut seen = 0;
    for (i, c) in text.char_indices() {
        if seen >= units {
            return i;
        }
        seen += c.len_utf16();
    }
    text.len()
}

impl TerminalView {
    /// A view for window `key`.
    pub(crate) fn new(mtm: MainThreadMarker, key: u64, width: f64, height: f64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            key,
            txn: RefCell::new(None),
            marked: RefCell::new(String::new()),
            tracking: RefCell::new(None),
        });
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
        // SAFETY: NSView.h `-initWithFrame:` takes NSRect and returns the
        // view (`init` family); `wantsLayer` is a BOOL property.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        // SAFETY: as above.
        unsafe {
            let _: () = msg_send![&*view, setWantsLayer: true];
        }
        view.track_mouse_exits();
        sys::accept_drops(&view);
        view
    }

    /// Files or text dropped on window `key`'s view: their text typed.
    /// Whether anything was dropped.
    fn drop_files_or_text(key: u64, sender: &AnyObject) -> bool {
        let (paths, text) = sys::dragged(sender);
        let typed = crate::drop::paths_text(&paths).or(text);
        match typed {
            Some(t) if !t.is_empty() => {
                window::drop_text(key, &t);
                true
            }
            _ => false,
        }
    }

    /// Whether a composition is going on.
    pub(crate) fn composing(&self) -> bool {
        !self.ivars().marked.borrow().is_empty()
    }

    fn key_down_impl(&self, event: &AnyObject) {
        let iv = self.ivars();
        let raw: RawKey = sys::raw_key(event);
        let composing = self.composing();
        // An Option key that is Meta: the key without Option, with Alt,
        // and never through the text system.
        if !composing && super::meta::is_meta(iv.key, raw.flags) {
            if let Some(k) = keys::meta_key_input(&raw, false) {
                window::input(iv.key, InputEvent::Key(k));
            }
            return;
        }
        if !keys::goes_to_text_system(&raw, composing) {
            if let Some(k) = keys::key_input(&raw, false, "") {
                window::input(iv.key, InputEvent::Key(k));
            }
            return;
        }
        *iv.txn.borrow_mut() = Some(KeyTxn {
            composing,
            ..KeyTxn::default()
        });
        // SAFETY: NSArray.h `+arrayWithObject:` takes an object and returns
        // an array holding it; NSResponder.h `-interpretKeyEvents:` takes an
        // NSArray of key events. It calls back into the methods above on
        // this thread before it returns; none of them holds a borrow of
        // `txn` across that.
        unsafe {
            let events: Retained<AnyObject> =
                msg_send![objc2::class!(NSArray), arrayWithObject: event];
            let _: () = msg_send![self, interpretKeyEvents: &*events];
        }
        let txn = iv.txn.borrow_mut().take().unwrap_or_default();
        if txn.composing || self.composing() {
            // The input method had the key (pre-edit, commit, or a key
            // it took without a word).
            return;
        }
        // Typed text, a command, or nothing at all (a key the text system
        // has no use for): the key itself, with what it typed.
        let text = txn.inserted.unwrap_or_default();
        if let Some(k) = keys::key_input(&raw, false, &text) {
            window::input(iv.key, InputEvent::Key(k));
        }
    }

    /// One tracking area over the whole view that reports the mouse
    /// leaving it while the application is active.
    fn track_mouse_exits(&self) {
        let iv = self.ivars();
        // NSTrackingArea.h options: MouseEnteredAndExited (0x01),
        // ActiveInActiveApp (0x40), InVisibleRect (0x200).
        let options: usize = 0x01 | 0x40 | 0x200;
        // SAFETY: NSView.h `-removeTrackingArea:` and `-addTrackingArea:`
        // take an NSTrackingArea; NSTrackingArea.h
        // `-initWithRect:options:owner:userInfo:` takes NSRect (ignored with
        // InVisibleRect), NSTrackingAreaOptions (NSUInteger), the owner (this
        // view, not retained by the area) and a dictionary (nil).
        unsafe {
            if let Some(old) = iv.tracking.borrow_mut().take() {
                let _: () = msg_send![self, removeTrackingArea: &*old];
            }
            let alloc: objc2::rc::Allocated<AnyObject> =
                msg_send![objc2::class!(NSTrackingArea), alloc];
            let area: Retained<AnyObject> = msg_send![
                alloc,
                initWithRect: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                options: options,
                owner: self,
                userInfo: Option::<&AnyObject>::None
            ];
            let _: () = msg_send![self, addTrackingArea: &*area];
            *iv.tracking.borrow_mut() = Some(area);
        }
    }
}

/// A window's delegate's instance variables.
#[derive(Debug)]
pub(crate) struct DelegateIvars {
    key: u64,
}

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`. The methods are those
    // of NSWindowDelegate (NSWindow.h) with its signatures.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DelegateIvars]
    pub(crate) struct WindowDelegate;

    impl WindowDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &AnyObject) -> bool {
            // The core decides; the window closes itself when it may.
            window::user_close(self.ivars().key);
            false
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &AnyObject) {
            window::will_close(self.ivars().key);
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &AnyObject) {
            window::became_key(self.ivars().key);
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion(&self, _notification: &AnyObject) {
            window::redraw(self.ivars().key);
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &AnyObject) {
            super::place::report(self.ivars().key);
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &AnyObject) {
            super::place::report(self.ivars().key);
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &AnyObject) {
            super::place::report(self.ivars().key);
        }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn window_did_enter_full_screen(&self, _notification: &AnyObject) {
            window::full_screen(self.ivars().key, true);
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _notification: &AnyObject) {
            window::full_screen(self.ivars().key, false);
        }
    }

    unsafe impl NSObjectProtocol for WindowDelegate {}
);

impl WindowDelegate {
    /// The delegate of window `key`.
    pub(crate) fn new(mtm: MainThreadMarker, key: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars { key });
        // SAFETY: NSObject `-init`.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`. The methods are those
    // of NSApplicationDelegate (NSApplication.h) with its signatures, the
    // menu items' action (`-(void)action:(id)sender`), and NSMenuItem.h's
    // `-(BOOL)validateMenuItem:(NSMenuItem *)menuItem`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    pub(crate) struct AppDelegate;

    impl AppDelegate {
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &AnyObject) -> usize {
            // NSTerminateCancel (0) while windows ask their questions; the
            // process ends when its last window has closed.
            usize::from(app::terminate_requested())
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn terminate_after_last_window(&self, _sender: &AnyObject) -> bool {
            false
        }

        #[unsafe(method(runMenuItem:))]
        fn run_menu_item(&self, sender: &AnyObject) {
            // SAFETY: NSMenuItem.h `tag` is NSInteger.
            let tag: isize = unsafe { msg_send![sender, tag] };
            app::menu_item(tag);
        }

        #[unsafe(method(runContextItem:))]
        fn run_context_item(&self, sender: &AnyObject) {
            // SAFETY: as above.
            let tag: isize = unsafe { msg_send![sender, tag] };
            window::context_item(tag);
        }

        /// A moving item of the menu bar is greyed, with its reason as its
        /// tooltip, when the window with the keyboard cannot run it
        /// (`menu::validate`); every other item stays as AppKit has it.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &AnyObject) -> bool {
            super::menu::validate(item)
        }

        #[unsafe(method(showPlugins:))]
        fn show_plugins(&self, _sender: Option<&AnyObject>) {
            super::plugins_page::open();
        }
    }

    unsafe impl NSObjectProtocol for AppDelegate {}
);

impl AppDelegate {
    /// The application's delegate.
    pub(crate) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject `-init`.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::utf16_to_byte;

    #[test]
    fn utf16_positions_become_byte_offsets() {
        assert_eq!(utf16_to_byte("abc", 2), 2);
        assert_eq!(utf16_to_byte("éa", 1), 2);
        assert_eq!(utf16_to_byte("😀a", 2), 4);
        assert_eq!(utf16_to_byte("ab", 9), 2);
    }
}
