//! Errors a person must see (`crate::notice`): standard error, and the
//! window's warning notice while a terminal window is open, else an alert.
//! The start-up failure before any window is an alert of its own.

use std::cell::RefCell;
use std::time::Duration;

use objc2::MainThreadMarker;

use super::{form, sys, testing, window};

/// Says `text` (one sentence, `crate::notice::sentence`) on standard error
/// and, from a fresh turn of the main queue, in the window that has the
/// keyboard (or an alert when no terminal window is open).
pub(crate) fn report(text: String) {
    eprintln!("{}: {text}", crabitty_brand::BINARY_NAME);
    LAST.with(|l| *l.borrow_mut() = Some(text.clone()));
    form::later(Duration::ZERO, move || show(text));
}

thread_local! {
    static LAST: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The last error reported (the start-up alert names it when the first
/// window could not open).
pub(crate) fn last() -> Option<String> {
    LAST.with(|l| l.borrow().clone())
}

fn show(text: String) {
    if let Some(c) = window::key_cell() {
        let t = text.clone();
        let shown = window::with_shell(c.key, |s| {
            s.with_terminal(|term, h| term.show_warning(h, t))
        })
        .flatten();
        if shown.is_some() {
            return;
        }
    }
    // A test that drives the app never waits on an alert.
    if testing::active() {
        return;
    }
    if let Some(mtm) = MainThreadMarker::new() {
        let _ = sys::run_alert(mtm, &crate::notice::error_alert(&text));
    }
}

/// The alert of a start that failed: the application exists, no window
/// does. Not with `--exit-after` (automation waits on no click).
pub(crate) fn startup_failure(what: &str, why: &str) {
    if testing::active() {
        return;
    }
    if let Some(mtm) = MainThreadMarker::new() {
        let _ = sys::run_alert(mtm, &crate::notice::startup_alert(what, why));
    }
}
