//! The management pages (pair a device, pair
//! with a host, devices, services, settings sync) on macOS: one window per
//! page, drawn from the page model's view (`crate::form::page_nodes`) with
//! AppKit controls (`mac::form`), the model's requests run by the GUI's
//! executor off the main thread. Followed from the GTK pages
//! (`crates/gui/src/pages.rs`): the same model, the same 100 ms pump and
//! one-second tick, the window drawn again only when the view's shape
//! changed, the page's question asked as an alert, an open invitation
//! cancelled when the window closes.
//!
//! The GUI executable owns the executor (it links the session client):
//! it installs an opener that calls [`open`] with the page and the
//! executor behind [`PageExecutor`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_core::ConfirmRequest;
use crabitty_core::pairing_ui::{Answer, Page, PageView, Request};
use objc2::MainThreadMarker;

use super::form::{self, Handler, Size};
use super::sys;
use crate::form::{Event, PageAction, page_action, page_nodes, reveal_value};

/// How often the window takes the executor's answers.
const PUMP: Duration = Duration::from_millis(100);
/// How often the model ticks.
const TICK: Duration = Duration::from_secs(1);

/// What runs a page's requests (the GUI's `manage::Executor`).
pub trait PageExecutor {
    /// Queues requests.
    fn send_all(&self, requests: Vec<Request>);
    /// The answers that arrived since the last call.
    fn answers(&self) -> Vec<Answer>;
}

struct PageWin {
    page: Box<dyn Page>,
    exec: Box<dyn PageExecutor>,
    shown: Option<PageView>,
    asking: bool,
    last_tick: Instant,
}

thread_local! {
    static PAGES: RefCell<HashMap<u64, PageWin>> = RefCell::new(HashMap::new());
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Opens a window for `page`, its requests run by `exec`. Call on the main
/// thread (the core's window calls the opener there).
pub fn open(mut page: Box<dyn Page>, exec: Box<dyn PageExecutor>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    exec.send_all(page.start(now_ms()));
    let view = page.view(now_ms());
    let handler: Handler = Rc::new(event);
    let key = form::open(
        mtm,
        &view.title,
        Size {
            width: 560.0,
            height: 720.0,
            fit: false,
        },
        page_nodes(&view),
        handler,
    );
    PAGES.with(|p| {
        p.borrow_mut().insert(
            key,
            PageWin {
                page,
                exec,
                shown: Some(view.without_values()),
                asking: false,
                last_tick: Instant::now(),
            },
        );
    });
    // A question the page asks at once.
    render(key);
    form::later(PUMP, move || pump(key));
}

/// Runs `f` on the page, sends its requests and draws the window again.
fn act(key: u64, f: impl FnOnce(&mut dyn Page, u64) -> Vec<Request>) {
    PAGES.with(|p| {
        if let Some(w) = p.borrow_mut().get_mut(&key) {
            let r = f(w.page.as_mut(), now_ms());
            w.exec.send_all(r);
        }
    });
    render(key);
}

fn event(key: u64, event: Event) {
    if event == Event::Closed {
        // An open invitation is cancelled; the executor's thread runs what
        // is queued after the window is gone.
        if let Some(mut w) = PAGES.with(|p| p.borrow_mut().remove(&key)) {
            let r = w.page.close();
            w.exec.send_all(r);
        }
        return;
    }
    match page_action(&event) {
        Some(PageAction::Activate(id)) => act(key, |p, now| p.activate(id, now)),
        Some(PageAction::Choose(id, n)) => act(key, |p, _| p.choose(id, n)),
        Some(PageAction::Edit(id, text)) => {
            PAGES.with(|p| {
                if let Some(w) = p.borrow_mut().get_mut(&key) {
                    w.page.edit(id, &text);
                }
            });
            render(key);
        }
        Some(PageAction::Copy(id)) => {
            let value = PAGES.with(|p| {
                p.borrow()
                    .get(&key)
                    .and_then(|w| reveal_value(&w.page.view(now_ms()), id))
            });
            if let Some(v) = value {
                sys::pasteboard_set(&v);
            }
        }
        None => {}
    }
}

fn pump(key: u64) {
    if !form::is_open(key) {
        return;
    }
    let done = PAGES.with(|p| {
        let mut p = p.borrow_mut();
        let w = p.get_mut(&key)?;
        let now = now_ms();
        for a in w.exec.answers() {
            let r = w.page.answer(a, now);
            w.exec.send_all(r);
        }
        if w.last_tick.elapsed() >= TICK {
            w.last_tick = Instant::now();
            let r = w.page.tick(now);
            w.exec.send_all(r);
        }
        Some(w.page.done())
    });
    match done {
        None => {}
        Some(true) => {
            // Closed by the page: no `Closed` event comes, so the page's
            // last requests are sent here.
            if let Some(mut w) = PAGES.with(|p| p.borrow_mut().remove(&key)) {
                let r = w.page.close();
                w.exec.send_all(r);
            }
            form::close(key);
        }
        Some(false) => {
            render(key);
            form::later(PUMP, move || pump(key));
        }
    }
}

/// Draws the window again when the view's shape changed, and asks the
/// page's pending question once.
fn render(key: u64) {
    let changed = PAGES.with(|p| {
        let mut p = p.borrow_mut();
        let w = p.get_mut(&key)?;
        let view = w.page.view(now_ms());
        let shape = view.without_values();
        let ask = view.confirm.clone().filter(|_| !w.asking);
        if ask.is_some() {
            w.asking = true;
        }
        let new = (w.shown.as_ref() != Some(&shape)).then(|| {
            w.shown = Some(shape);
            view
        });
        Some((new, ask))
    });
    let Some((new, ask)) = changed else { return };
    if let Some(view) = new {
        form::set_title(key, &view.title);
        form::set_nodes(key, page_nodes(&view));
    }
    if let Some(c) = ask {
        // From a fresh turn: the alert runs a modal loop.
        form::later(Duration::ZERO, move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let spec = crate::dialog::confirm_alert(&ConfirmRequest {
                title: c.text.clone(),
                detail: String::new(),
                accept: c.accept.clone(),
                destructive: c.destructive,
            });
            let yes = crate::dialog::confirmed(sys::run_alert(mtm, &spec).response);
            PAGES.with(|p| {
                if let Some(w) = p.borrow_mut().get_mut(&key) {
                    w.asking = false;
                }
            });
            act(key, |p, now| p.confirm(yes, now));
        });
    }
}

/// The open page windows: (form key, title), for the end-to-end test.
pub(crate) fn open_pages() -> Vec<(u64, String)> {
    let keys: Vec<u64> = PAGES.with(|p| p.borrow().keys().copied().collect());
    keys.into_iter()
        .filter_map(|k| {
            let title = PAGES.with(|p| p.borrow().get(&k).map(|w| w.page.view(now_ms()).title))?;
            Some((k, title))
        })
        .collect()
}
