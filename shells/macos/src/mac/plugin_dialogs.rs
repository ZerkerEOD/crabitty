//! Plugin dialogs and the file
//! panels on macOS: the install and first-use consent from the shared
//! plugin UI models, the file a plugin asks for, the colour scheme to
//! import (`Host::pick_file`) and the plugin package to install.
//!
//! - **Consent**: a window of ours (it needs one check box per capability
//!   confirmed one by one), followed from the GTK dialog
//!   (`plugin_dialogs.rs`): Cancel is the default button (Return cancels);
//!   the accept button stays off for [`ARM_DELAY`] after the window
//!   appears and while the install is blocked; individual capabilities
//!   start unticked. Nothing a plugin does reaches these windows.
//! - **Files**: the system's `NSOpenPanel` and `NSSavePanel`, shown from a
//!   fresh turn of the main queue as a sheet of the window that asked (the
//!   terminal window for a colour scheme, the window with the keyboard for
//!   a plugin, the Plugins window for a package), with a completion
//!   handler: no modal loop, so the rest of the app stays usable. A
//!   plugin's panel is titled with the plugin's attribution, a save panel
//!   starts with the name the plugin suggested (checked by the host).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use block2::RcBlock;
use crabitty_core::ClipboardToken;
use crabitty_core::plugins::UiEvent;
use crabitty_plugin_api::Capability;
use crabitty_plugin_package::grants::GrantHow;
use crabitty_plugin_ui::consent::ARM_DELAY;
use crabitty_plugin_ui::{FirstUse, InstallConsent};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, class, msg_send};
use objc2_foundation::NSString;

use super::form::{self, Size};
use super::sys::ns_string;
use super::{plugins, window};
use crate::form::{
    ACCEPT, CANCEL, Event, FieldValue, consent_nodes, consent_ticks, file_dialog_title,
    first_use_nodes,
};

/// The answer of an install consent: what to grant, or `None`.
pub(crate) type InstallAnswer = Box<dyn FnOnce(Option<Vec<(Capability, GrantHow)>>)>;
/// The answer of a first-use question.
pub(crate) type YesNo = Box<dyn FnOnce(bool)>;

enum Pending {
    Install(Box<InstallConsent>, InstallAnswer),
    FirstUse(YesNo),
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
}

const SIZE: Size = Size {
    width: 520.0,
    height: 640.0,
    fit: true,
};

/// Turns the accept button on after the delay, unless the window closed
/// meanwhile.
fn arm(key: u64) {
    form::later(ARM_DELAY, move || {
        if form::is_open(key) {
            form::set_enabled(key, ACCEPT, true);
        }
    });
}

/// Shows the install (or update) consent; `answer` gets the grants on
/// accept, `None` on cancel or close. Returns the window's key.
pub(crate) fn install_consent(consent: &InstallConsent, answer: InstallAnswer) -> Option<u64> {
    let mtm = MainThreadMarker::new()?;
    let handler: form::Handler = Rc::new(event);
    let key = form::open(mtm, &consent.title, SIZE, consent_nodes(consent), handler);
    OPEN.with(|o| {
        o.borrow_mut()
            .insert(key, Pending::Install(Box::new(consent.clone()), answer))
    });
    if consent.blocked.is_none() {
        arm(key);
    }
    Some(key)
}

/// Shows the first-use question; `answer(true)` allows for this session.
/// No request of the plugin host asks for it yet (the host asks through
/// the window's yes or no question); kept for parity with the other
/// shells and reached by the end-to-end test.
pub(crate) fn first_use(question: &FirstUse, answer: YesNo) -> Option<u64> {
    let mtm = MainThreadMarker::new()?;
    let handler: form::Handler = Rc::new(event);
    let key = form::open(
        mtm,
        &question.heading,
        SIZE,
        first_use_nodes(question),
        handler,
    );
    OPEN.with(|o| o.borrow_mut().insert(key, Pending::FirstUse(answer)));
    arm(key);
    Some(key)
}

fn event(key: u64, e: Event) {
    let accept = match &e {
        Event::Pressed(id) if id == CANCEL => false,
        // A press that arrives while the button is not armed is refused
        // here too.
        Event::Pressed(id) if id == ACCEPT => {
            if form::enabled(key, ACCEPT) != Some(true) {
                return;
            }
            true
        }
        Event::Closed => false,
        _ => return,
    };
    let Some(p) = OPEN.with(|o| o.borrow_mut().remove(&key)) else {
        return;
    };
    match p {
        Pending::Install(c, answer) => {
            let blocked = c.blocked.is_some();
            let grants = (accept && !blocked).then(|| {
                let ticks =
                    consent_ticks(&c, &|id| form::value(key, id) == Some(FieldValue::On(true)));
                c.granted(&ticks)
            });
            answer(grants);
        }
        Pending::FirstUse(answer) => answer(accept),
    }
    if e != Event::Closed {
        form::close(key);
    }
}

// ------------------------------------------------------------------ files

/// What a file panel is for.
pub(crate) struct Ask {
    /// The panel's message (an open panel shows no title on macOS 11 and
    /// later, so the text goes in both).
    pub title: String,
    /// A save panel (else an open panel).
    pub save: bool,
    /// The name a save panel starts with.
    pub name: Option<String>,
    /// The file name extensions an open panel allows (empty: any).
    pub types: Vec<String>,
}

/// `NSModalResponseOK`.
const MODAL_OK: isize = 1;

/// What is done with the chosen path (`None`: cancelled).
pub(crate) type Chosen = Box<dyn FnOnce(Option<PathBuf>)>;

thread_local! {
    /// The panel shown now, for the end-to-end test.
    static PANEL: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
}

/// Shows a file panel and hands the chosen path to `done` from a fresh turn
/// of the main queue once the panel ends. The panel is a sheet of `parent`
/// when that window is on screen, else a panel of its own; either way it
/// runs no loop of its own, so every other window, the menu bar and the
/// main queue go on while it shows. Call it outside any window's borrow
/// (showing a sheet tells the window's delegate).
pub(crate) fn choose(ask: &Ask, parent: Option<Retained<AnyObject>>, done: Chosen) {
    // SAFETY: NSOpenPanel.h `+openPanel`, NSSavePanel.h `+savePanel` return
    // a panel; NSSavePanel `title`, `message`, `nameFieldStringValue`
    // (NSString properties), `allowedFileTypes` (an NSArray of NSString,
    // deprecated in macOS 12 and still honoured); NSOpenPanel
    // `canChooseFiles`, `canChooseDirectories`, `allowsMultipleSelection`
    // BOOL; NSArray `+arrayWithObjects:count:` takes a C array of `count`
    // objects alive for the call.
    let panel: Retained<AnyObject> = unsafe {
        let panel: Retained<AnyObject> = if ask.save {
            msg_send![class!(NSSavePanel), savePanel]
        } else {
            let p: Retained<AnyObject> = msg_send![class!(NSOpenPanel), openPanel];
            let _: () = msg_send![&*p, setCanChooseFiles: true];
            let _: () = msg_send![&*p, setCanChooseDirectories: false];
            let _: () = msg_send![&*p, setAllowsMultipleSelection: false];
            p
        };
        let _: () = msg_send![&*panel, setTitle: &*ns_string(&ask.title)];
        let _: () = msg_send![&*panel, setMessage: &*ns_string(&ask.title)];
        if let Some(n) = ask.name.as_deref().filter(|_| ask.save) {
            let _: () = msg_send![&*panel, setNameFieldStringValue: &*ns_string(n)];
        }
        if !ask.types.is_empty() {
            let strings: Vec<Retained<NSString>> = ask.types.iter().map(|t| ns_string(t)).collect();
            let ptrs: Vec<*const AnyObject> = strings
                .iter()
                .map(|s| Retained::as_ptr(s).cast::<AnyObject>())
                .collect();
            let array: Retained<AnyObject> = msg_send![
                class!(NSArray),
                arrayWithObjects: ptrs.as_ptr(),
                count: ptrs.len()
            ];
            let _: () = msg_send![&*panel, setAllowedFileTypes: &*array];
        }
        panel
    };
    PANEL.with(|p| *p.borrow_mut() = Some(panel.clone()));
    // Taken at the first call: the block then holds the panel no longer, so
    // the two do not keep each other alive.
    let pending = Cell::new(Some((done, panel.clone())));
    let handler = RcBlock::new(move |response: isize| {
        let Some((done, ended)) = pending.take() else {
            return;
        };
        PANEL.with(|p| {
            let mut p = p.borrow_mut();
            if p.as_ref()
                .is_some_and(|x| Retained::as_ptr(x) == Retained::as_ptr(&ended))
            {
                *p = None;
            }
        });
        let path = if response == MODAL_OK {
            path_of(&ended)
        } else {
            None
        };
        form::later(Duration::ZERO, move || done(path));
    });
    // SAFETY: NSWindow.h `isVisible` is BOOL. NSSavePanel.h
    // `-beginSheetModalForWindow:completionHandler:` takes the window and
    // `-beginWithCompletionHandler:` takes only the block; both take a block
    // `void (^)(NSModalResponse)` (NSInteger), which the panel copies and
    // calls once on the main thread when it ends, and both return at once.
    unsafe {
        match parent.filter(|w| {
            let shown: bool = msg_send![&**w, isVisible];
            shown
        }) {
            Some(w) => {
                let _: () = msg_send![
                    &*panel,
                    beginSheetModalForWindow: &*w,
                    completionHandler: &*handler
                ];
            }
            None => {
                let _: () = msg_send![&*panel, beginWithCompletionHandler: &*handler];
            }
        }
    }
}

/// The path a panel that ended with OK chose.
fn path_of(panel: &AnyObject) -> Option<PathBuf> {
    // SAFETY: NSSavePanel.h `URL` is an NSURL or nil; NSURL `path` an
    // NSString or nil.
    unsafe {
        let url: Option<Retained<AnyObject>> = msg_send![panel, URL];
        let path: Option<Retained<NSString>> = match url {
            Some(u) => msg_send![&*u, path],
            None => None,
        };
        path.map(|p| PathBuf::from(p.to_string()))
    }
}

/// Whether a file panel is open (the end-to-end test).
pub(crate) fn panel_open() -> bool {
    PANEL.with(|p| p.borrow().is_some())
}

/// Whether `window` shows a sheet (the end-to-end test).
pub(crate) fn has_sheet(window: &AnyObject) -> bool {
    // SAFETY: NSWindow.h `attachedSheet` is an NSWindow or nil.
    let sheet: Option<Retained<AnyObject>> = unsafe { msg_send![window, attachedSheet] };
    sheet.is_some()
}

/// Ends the open file panel as Cancel does (the end-to-end test).
pub(crate) fn cancel_panel() {
    let p = PANEL.with(|p| p.borrow().clone());
    if let Some(p) = p {
        // SAFETY: NSSavePanel.h `-cancel:` takes the sender (nil) and ends
        // the panel as its Cancel button does: its completion handler is
        // called with NSModalResponseCancel.
        unsafe {
            let _: () = msg_send![&*p, cancel: Option::<&AnyObject>::None];
        }
    }
}

/// `Host::choose_plugin_file_named`: the panel from a fresh turn, as a
/// sheet of the window that has the keyboard; the answer to the plugin's
/// host (`FileChosen` or `Cancelled`).
pub(crate) fn plugin_file(
    plugin: String,
    prompt: u64,
    save: bool,
    title: String,
    name: Option<String>,
) {
    form::later(Duration::ZERO, move || {
        let who = plugins::attribution(&plugin).line();
        let ask = Ask {
            title: file_dialog_title(&who, &title),
            save,
            name,
            types: Vec::new(),
        };
        let parent = window::key_cell().map(|c| c.window.clone());
        choose(
            &ask,
            parent,
            Box::new(move |path| {
                let event = match path {
                    Some(p) => UiEvent::FileChosen(prompt, p),
                    None => UiEvent::Cancelled(prompt),
                };
                plugins::send(&plugin, event);
            }),
        );
    });
}

/// `Host::pick_file` for a colour scheme: the panel from a fresh turn, as a
/// sheet of window `key`; the answer to that window
/// (`TerminalWindow::file_picked`).
pub(crate) fn theme_file(key: u64, token: ClipboardToken) {
    form::later(Duration::ZERO, move || {
        let ask = Ask {
            title: "Import Colour Scheme".to_owned(),
            save: false,
            name: None,
            types: Vec::new(),
        };
        let parent = window::cell(key).map(|c| c.window.clone());
        choose(
            &ask,
            parent,
            Box::new(move |path| {
                window::with_shell(key, |s| {
                    s.with_terminal(|t, h| t.file_picked(h, token, path));
                });
            }),
        );
    });
}
