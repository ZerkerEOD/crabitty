//! What a test of the app sets before an alert or a menu opens, what each
//! one showed, and the files the app asked the system to open
//! (`pages_testing`). The app never sets anything here:
//! with nothing set, an alert waits for a person and a menu for a choice,
//! as always, and nothing is recorded outside a test (`testing::active`).
//!
//! An alert runs `-[NSAlert runModal]` and a menu its own tracking loop,
//! both on the main thread; a block sent to the main queue does not run
//! while either is open when it was opened from the main queue. So the
//! answer is set first and the alert (or the menu) carries it out itself,
//! from a timer of its run loop's modes (`sys::repeat_in_modal_loops`):
//! the real alert opens, its looks are read back, the tick box and the
//! field are set, and its button is clicked (`performClick:`), which ends
//! `runModal` with that button's answer as a person's click does.
//!
//! Everything here is behind locks, so that a test's thread reads it while
//! the main thread is held by an alert.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// How long a scripted answer that waits for the test's picture waits at
/// most before it answers all the same.
pub const SHOT_WAIT: Duration = Duration::from_secs(8);

/// How long an alert or a menu may take to be on screen before its looks
/// are read all the same.
pub(crate) const SHOWN_WAIT: Duration = Duration::from_secs(4);

/// An answer set for the next alert.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scripted {
    /// The button to click, first (the default) is 0.
    pub press: usize,
    /// The tick box is set before the click.
    pub tick: bool,
    /// The field's text before the click (the field keeps its own text
    /// without one).
    pub field: Option<String>,
    /// The click waits until the test took its picture
    /// ([`shot_taken`]), at most [`SHOT_WAIT`].
    pub shot: bool,
}

/// What an alert showed and how it was answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlertShown {
    /// The heading (`messageText`, read back).
    pub message: String,
    /// The text under it (`informativeText`, read back).
    pub informative: String,
    /// The buttons' titles, first to last, read from the alert's buttons.
    pub buttons: Vec<String>,
    /// Each button's key equivalent ("\r" for Return, "\u{1b}" for
    /// Escape, empty for none), as AppKit gave them.
    pub keys: Vec<String>,
    /// Each button's `hasDestructiveAction`.
    pub destructive: Vec<bool>,
    /// The tick box's title, when it shows.
    pub tick: Option<String>,
    /// The field's starting text, when there is one.
    pub field: Option<String>,
    /// The field's placeholder (its label), when there is one.
    pub field_label: Option<String>,
    /// The alert window's number once it was on screen (0 before).
    pub number: isize,
    /// A scripted answer was set for it.
    pub scripted: bool,
    /// The answer (`NSModalResponse`) once it was closed.
    pub response: Option<isize>,
    /// The tick box was set when it closed.
    pub ticked: bool,
    /// The field's text when it closed.
    pub typed: Option<String>,
}

/// What a menu showed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuShown {
    /// The items' titles, read from the built menu ("-" for a separator).
    pub items: Vec<String>,
    /// Whether each item can be chosen.
    pub enabled: Vec<bool>,
    /// A scripted close was set for it.
    pub scripted: bool,
    /// The menu's tracking ended.
    pub closed: bool,
}

static ANSWERS: Mutex<VecDeque<Scripted>> = Mutex::new(VecDeque::new());
static ALERTS: Mutex<Vec<AlertShown>> = Mutex::new(Vec::new());
/// Menus to close, each with whether it waits for the picture.
static MENU_CLOSES: Mutex<VecDeque<bool>> = Mutex::new(VecDeque::new());
static MENUS: Mutex<Vec<MenuShown>> = Mutex::new(Vec::new());
static SHOT: AtomicBool = AtomicBool::new(false);
/// The files the app asked the system to open while a test drove it.
static OPENED: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// The lock, also after a thread panicked while holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sets the answer of an alert that opens later (after those set before).
pub fn script_alert(answer: Scripted) {
    lock(&ANSWERS).push_back(answer);
}

/// The answers set and not used yet.
pub fn alerts_waiting() -> usize {
    lock(&ANSWERS).len()
}

/// Every alert recorded so far, oldest first.
pub fn alerts_shown() -> Vec<AlertShown> {
    lock(&ALERTS).clone()
}

/// Sets a close of a menu that opens later; with `shot`, it waits for
/// [`shot_taken`] first, at most [`SHOT_WAIT`].
pub fn script_menu_close(shot: bool) {
    lock(&MENU_CLOSES).push_back(shot);
}

/// Every menu recorded so far, oldest first.
pub fn menus_shown() -> Vec<MenuShown> {
    lock(&MENUS).clone()
}

/// The test took its picture of the alert or menu open now.
pub fn shot_taken() {
    SHOT.store(true, Ordering::SeqCst);
}

/// Whether the test took its picture since the last scripted answer was
/// taken.
pub(crate) fn shot_released() -> bool {
    SHOT.load(Ordering::SeqCst)
}

/// An alert opens: records it and takes the next scripted answer.
pub(crate) fn alert_opened(shown: AlertShown) -> (usize, Option<Scripted>) {
    let answer = lock(&ANSWERS).pop_front();
    if answer.is_some() {
        SHOT.store(false, Ordering::SeqCst);
    }
    let mut a = lock(&ALERTS);
    a.push(AlertShown {
        scripted: answer.is_some(),
        ..shown
    });
    (a.len() - 1, answer)
}

/// Changes the record of alert `index`.
pub(crate) fn alert_update(index: usize, f: impl FnOnce(&mut AlertShown)) {
    if let Some(a) = lock(&ALERTS).get_mut(index) {
        f(a);
    }
}

/// A menu opens: records it and takes the next scripted close.
pub(crate) fn menu_opened(items: Vec<String>, enabled: Vec<bool>) -> (usize, Option<bool>) {
    let close = lock(&MENU_CLOSES).pop_front();
    if close.is_some() {
        SHOT.store(false, Ordering::SeqCst);
    }
    let mut m = lock(&MENUS);
    m.push(MenuShown {
        items,
        enabled,
        scripted: close.is_some(),
        closed: false,
    });
    (m.len() - 1, close)
}

/// The app asked to open `path` in its handler (`sys::open_file`, which
/// opens nothing while a test drives the app).
pub(crate) fn file_opened(path: &std::path::Path) {
    lock(&OPENED).push(path.to_path_buf());
}

/// Every file the app asked to open so far, oldest first.
pub fn files_opened() -> Vec<std::path::PathBuf> {
    lock(&OPENED).clone()
}

/// Menu `index` closed.
pub(crate) fn menu_closed(index: usize) {
    if let Some(m) = lock(&MENUS).get_mut(index) {
        m.closed = true;
    }
}
