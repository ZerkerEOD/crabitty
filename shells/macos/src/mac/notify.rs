//! Desktop notifications in Notification Centre through the system's `UNUserNotificationCenter` (UserNotifications
//! framework, macOS 10.14).
//!
//! - The centre exists only for a process inside an application bundle
//!   (it ends the process with an exception otherwise), so a process
//!   without a bundle identifier (`cargo run`, the tests) does what the
//!   other shells do without a notification service: the Dock icon
//!   bounces once, nothing else, and standard error says why once.
//! - The first notification asks the system for permission (alerts and
//!   sounds); the system asks the person once. What the system answered is
//!   written to standard error once; delivery failures too.
//! - A notification shows while the app is in front as well (the core's
//!   policy sent it because its pane cannot be seen).
//! - A click on one focuses its pane and brings its window to the front
//!   (`TerminalWindow::notification_clicked`).
//!
//! What an unsigned app is allowed is the system's decision: see the
//! macOS user page.

use std::cell::RefCell;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use block2::{Block, RcBlock};
use crabitty_core::notify::{DesktopNotification, NotificationId};
use dispatch2::DispatchQueue;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{AnyThread, class, define_class, msg_send};
use objc2_foundation::NSString;

use super::sys::{self, ns_string};
use super::window;
use crate::notify::{content, parse_request_id, request_id, status_text};

// Linking the framework makes its classes known to the runtime.
#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

/// `UNAuthorizationOptionSound | UNAuthorizationOptionAlert`.
const ASK_FOR: usize = 2 | 4;
/// `UNNotificationPresentationOptionSound | List | Banner` (List and
/// Banner: macOS 11).
const PRESENT: usize = 2 | 8 | 16;

/// Lines that say what the system answered, written to standard error.
static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn say(line: String) {
    eprintln!("{}: notifications: {line}", crabitty_brand::BINARY_NAME);
    if let Ok(mut s) = SAID.lock()
        && s.len() < 64
    {
        s.push(line);
    }
}

/// What the system answered so far (the end-to-end test).
pub(crate) fn said() -> Vec<String> {
    SAID.lock().map(|s| s.clone()).unwrap_or_default()
}

define_class!(
    // SAFETY: NSObject may be subclassed; no `Drop`, no instance
    // variables. The methods are UNUserNotificationCenterDelegate's
    // (UNUserNotificationCenter.h) with its signatures; the system may
    // call them on a thread other than the main thread, so the class may
    // be used on any thread and touches only thread-safe state.
    #[unsafe(super(NSObject))]
    pub(crate) struct NotifyDelegate;

    impl NotifyDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &AnyObject,
            _notification: &AnyObject,
            handler: &Block<dyn Fn(usize)>,
        ) {
            handler.call((PRESENT,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(&self, _center: &AnyObject, response: &AnyObject, handler: &Block<dyn Fn()>) {
            // SAFETY: UNNotificationResponse.h `notification` is a
            // UNNotification, whose `request` is a UNNotificationRequest,
            // whose `identifier` is an NSString.
            let id: Retained<NSString> = unsafe {
                let n: Retained<AnyObject> = msg_send![response, notification];
                let r: Retained<AnyObject> = msg_send![&*n, request];
                msg_send![&*r, identifier]
            };
            if let Some(id) = parse_request_id(&id.to_string()) {
                DispatchQueue::main().exec_async(move || clicked(id));
            }
            handler.call(());
        }
    }

    unsafe impl NSObjectProtocol for NotifyDelegate {}
);

impl NotifyDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: NSObject `-init`.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The centre and its delegate (the centre keeps it weakly), once
    /// asked for.
    static CENTER: RefCell<Option<(Retained<AnyObject>, Retained<NotifyDelegate>)>> =
        const { RefCell::new(None) };
    static WITHOUT_BUNDLE_SAID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This process's bundle identifier, when it runs inside a bundle.
pub(crate) fn bundle_id() -> Option<String> {
    // SAFETY: NSBundle.h `+mainBundle` returns the bundle; `bundleIdentifier`
    // is an NSString or nil (nil for an executable outside a bundle).
    unsafe {
        let b: Retained<AnyObject> = msg_send![class!(NSBundle), mainBundle];
        let id: Option<Retained<NSString>> = msg_send![&*b, bundleIdentifier];
        id.map(|s| s.to_string())
    }
}

fn center() -> Retained<AnyObject> {
    CENTER.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((center, _)) = c.as_ref() {
            return center.clone();
        }
        let delegate = NotifyDelegate::new();
        let answer = RcBlock::new(|granted: Bool, error: *mut AnyObject| {
            say(if granted.as_bool() {
                "the system allows them".to_owned()
            } else {
                format!("the system refused them{}", error_text(error))
            });
        });
        // SAFETY: UNUserNotificationCenter.h `+currentNotificationCenter`
        // returns the centre (inside a bundle, which the caller checked);
        // `delegate` is a weak delegate `id` (kept in `CENTER`);
        // `-requestAuthorizationWithOptions:completionHandler:` takes
        // UNAuthorizationOptions (NSUInteger) and a block `(BOOL, NSError
        // *)` that the system copies and calls once on a queue of its own.
        let center: Retained<AnyObject> = unsafe {
            let center: Retained<AnyObject> =
                msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
            let _: () = msg_send![&*center, setDelegate: &*delegate];
            let _: () = msg_send![
                &*center,
                requestAuthorizationWithOptions: ASK_FOR,
                completionHandler: &*answer
            ];
            center
        };
        *c = Some((center.clone(), delegate));
        center
    })
}

/// `": <the error's description>"`, or nothing for no error.
fn error_text(error: *mut AnyObject) -> String {
    if error.is_null() {
        return String::new();
    }
    // SAFETY: a non-null NSError the system passed to a completion
    // handler, alive for the handler's call; NSError.h
    // `localizedDescription` is an NSString.
    let d: Retained<NSString> = unsafe { msg_send![&*error, localizedDescription] };
    format!(": {d}")
}

fn string_array(items: &[String]) -> Retained<AnyObject> {
    let strings: Vec<Retained<NSString>> = items.iter().map(|s| ns_string(s)).collect();
    let ptrs: Vec<*const AnyObject> = strings
        .iter()
        .map(|s| Retained::as_ptr(s).cast::<AnyObject>())
        .collect();
    // SAFETY: NSArray.h `+arrayWithObjects:count:` takes a C array of
    // `count` objects (alive in `strings` for the call; the array retains
    // them).
    unsafe {
        msg_send![
            class!(NSArray),
            arrayWithObjects: ptrs.as_ptr(),
            count: ptrs.len()
        ]
    }
}

/// Shows `n` (the core's policy approved it). Call on the main thread.
pub(crate) fn show(n: &DesktopNotification) {
    if bundle_id().is_none() {
        if !WITHOUT_BUNDLE_SAID.with(|s| s.replace(true)) {
            say(
                "not shown: Notification Centre needs the app bundle; the Dock icon bounces instead"
                    .to_owned(),
            );
        }
        sys::request_attention();
        return;
    }
    let c = content(n);
    let center = center();
    let done = RcBlock::new(|error: *mut AnyObject| {
        if !error.is_null() {
            say(format!("not delivered{}", error_text(error)));
        }
    });
    // SAFETY: UNUserNotificationCenter.h
    // `-removeDeliveredNotificationsWithIdentifiers:` takes an NSArray of
    // NSString; UNNotificationContent.h `UNMutableNotificationContent`
    // `-init`, `title` and `body` NSString properties, `sound` a
    // UNNotificationSound (`+defaultSound`); UNNotificationRequest.h
    // `+requestWithIdentifier:content:trigger:` takes an NSString, the
    // content and a trigger (nil: now) and returns the request;
    // `-addNotificationRequest:withCompletionHandler:` takes it and a block
    // `(NSError *)` the system copies.
    unsafe {
        if let Some(old) = &c.replaces {
            let _: () = msg_send![
                &*center,
                removeDeliveredNotificationsWithIdentifiers: &*string_array(std::slice::from_ref(old))
            ];
        }
        let alloc: Allocated<AnyObject> = msg_send![class!(UNMutableNotificationContent), alloc];
        let body: Retained<AnyObject> = msg_send![alloc, init];
        let _: () = msg_send![&*body, setTitle: &*ns_string(&c.title)];
        let _: () = msg_send![&*body, setBody: &*ns_string(&c.body)];
        if c.sound {
            let s: Retained<AnyObject> = msg_send![class!(UNNotificationSound), defaultSound];
            let _: () = msg_send![&*body, setSound: &*s];
        }
        let request: Retained<AnyObject> = msg_send![
            class!(UNNotificationRequest),
            requestWithIdentifier: &*ns_string(&request_id(n.id)),
            content: &*body,
            trigger: Option::<&AnyObject>::None
        ];
        let _: () = msg_send![
            &*center,
            addNotificationRequest: &*request,
            withCompletionHandler: &*done
        ];
    }
}

/// A click on notification `id`: its pane gets the focus and its window
/// comes to the front.
fn clicked(id: NotificationId) {
    for c in window::cells() {
        let ours = window::with_shell(c.key, |s| {
            s.with_terminal(|t, h| t.notification_clicked(h, id))
        })
        .flatten();
        if ours == Some(true) {
            sys::present(&c.window);
            return;
        }
    }
}

// ------------------------------------------------------------------ probe

/// What the system answers an app in this bundle about notifications,
/// printed line by line (the macOS workflow runs it inside a bundle of its
/// own): the bundle identifier, the permission before asking, the answer
/// to asking, and the answer to one notification. Each wait ends after
/// `wait`. The app never calls it.
pub(crate) fn probe(wait: Duration) -> ExitCode {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        println!("probe: not on the main thread");
        return ExitCode::FAILURE;
    };
    let app = sys::application(mtm);
    // SAFETY: NSApplication.h `-finishLaunching`.
    unsafe {
        let _: () = msg_send![&*app, finishLaunching];
    }
    let Some(id) = bundle_id() else {
        println!("probe: bundle identifier: none (not inside a bundle); nothing asked");
        return ExitCode::FAILURE;
    };
    println!("probe: bundle identifier: {id}");
    // The questions run on a thread of their own; the main thread runs
    // the application's loop meanwhile (the system may want to show its
    // question).
    let worker = std::thread::spawn(move || {
        let (tx, rx) = mpsc::channel::<String>();
        // SAFETY: `+currentNotificationCenter` (inside a bundle, checked
        // above; the centre may be used from any thread);
        // `-getNotificationSettingsWithCompletionHandler:` takes a block
        // `(UNNotificationSettings *)`; UNNotificationSettings.h
        // `authorizationStatus` is UNAuthorizationStatus (NSInteger).
        let center: Retained<AnyObject> =
            unsafe { msg_send![class!(UNUserNotificationCenter), currentNotificationCenter] };
        let t = tx.clone();
        let settings = RcBlock::new(move |s: *mut AnyObject| {
            let status: isize = if s.is_null() {
                -1
            } else {
                // SAFETY: as above; `s` is alive for the call.
                unsafe { msg_send![&*s, authorizationStatus] }
            };
            let _ = t.send(format!("permission before asking: {}", status_text(status)));
        });
        // SAFETY: as above.
        unsafe {
            let _: () =
                msg_send![&*center, getNotificationSettingsWithCompletionHandler: &*settings];
        }
        let line = rx
            .recv_timeout(wait)
            .unwrap_or_else(|_| "permission before asking: no answer in time".into());
        println!("probe: {line}");
        let t = tx.clone();
        let ask = RcBlock::new(move |granted: Bool, error: *mut AnyObject| {
            let _ = t.send(format!(
                "asked: {}{}",
                if granted.as_bool() {
                    "allowed"
                } else {
                    "refused"
                },
                error_text(error)
            ));
        });
        // SAFETY: as in `center`.
        unsafe {
            let _: () = msg_send![
                &*center,
                requestAuthorizationWithOptions: ASK_FOR,
                completionHandler: &*ask
            ];
        }
        let line = rx.recv_timeout(wait).unwrap_or_else(|_| {
            "asked: no answer in time (the system may be showing its question)".into()
        });
        println!("probe: {line}");
        let t = tx.clone();
        let done = RcBlock::new(move |error: *mut AnyObject| {
            let _ = t.send(if error.is_null() {
                "one notification: accepted".to_owned()
            } else {
                format!("one notification: refused{}", error_text(error))
            });
        });
        // SAFETY: as in `show`.
        unsafe {
            let alloc: Allocated<AnyObject> =
                msg_send![class!(UNMutableNotificationContent), alloc];
            let body: Retained<AnyObject> = msg_send![alloc, init];
            let _: () = msg_send![&*body, setTitle: &*ns_string("Probe")];
            let _: () = msg_send![&*body, setBody: &*ns_string("A notification from the workflow's probe.")];
            let request: Retained<AnyObject> = msg_send![
                class!(UNNotificationRequest),
                requestWithIdentifier: &*ns_string(&request_id(NotificationId(1))),
                content: &*body,
                trigger: Option::<&AnyObject>::None
            ];
            let _: () = msg_send![
                &*center,
                addNotificationRequest: &*request,
                withCompletionHandler: &*done
            ];
        }
        let line = rx
            .recv_timeout(wait)
            .unwrap_or_else(|_| "one notification: no answer in time".into());
        println!("probe: {line}");
        DispatchQueue::main().exec_async(|| sys::stop(&sys::app()));
    });
    sys::run(&app);
    let _ = worker.join();
    ExitCode::SUCCESS
}
