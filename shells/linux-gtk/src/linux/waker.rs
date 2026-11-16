//! [`hermitty_core::Waker`] on the GLib main loop (renderer spec section
//! 10.1).
//!
//! A pending flag coalesces wakes: only the first `wake` after the UI thread
//! last ran the handler attaches a source. The source is an idle source of
//! priority `G_PRIORITY_DEFAULT` on the global default main context, added
//! with `g_idle_add_full` (`glib::idle_add_full` in glib 0.22). It is
//! thread-safe, never blocks, wakes the context's poll, and always runs the
//! callback later on the thread that iterates the default context, which
//! is the UI thread.
//!
//! Why not `glib::MainContext::default().invoke(...)`, as the spec first
//! proposed: `g_main_context_invoke` runs the callback *immediately on the
//! calling thread* when the context has no owner and the caller can acquire
//! it (GLib documentation for `g_main_context_invoke_full`; glib 0.22's
//! `MainContext::invoke` wraps it unchanged). Panes are spawned before the
//! main loop runs (spec 12), so an IO thread's first wake would run the UI
//! handler on the IO thread. `invoke_runs_on_the_caller_when_unowned` below
//! demonstrates it.
//!
//! Priority: `G_PRIORITY_DEFAULT` (0) runs before GDK's redraw (120), so a
//! frame drawn in the same main-loop turn shows the bytes that caused the
//! wake.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gtk4::glib;

thread_local! {
    /// The UI thread's wake handler (set by the window).
    static HANDLER: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    /// A wake ran while no handler was installed (output before the window
    /// exists: the pane starts before GTK). The pane does not wake again
    /// until `on_wake` runs, so such a wake must not be lost.
    static MISSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Installs the function the UI thread runs on wake. Call on the UI thread.
/// A wake that arrived while no handler was installed is delivered to the
/// new handler from a fresh main-loop turn.
pub(crate) fn set_handler(f: Option<Box<dyn Fn()>>) {
    let installed = f.is_some();
    HANDLER.with(|h| *h.borrow_mut() = f);
    if installed && MISSED.with(|m| m.replace(false)) {
        glib::idle_add_local_once(dispatch);
    }
}

fn dispatch() {
    // Take the handler out while it runs, so it may itself call `wake`
    // (which only schedules) or replace the handler.
    let f = HANDLER.with(|h| h.borrow_mut().take());
    if f.is_none() {
        MISSED.with(|m| m.set(true));
    }
    if let Some(f) = f {
        f();
        HANDLER.with(|h| {
            let mut slot = h.borrow_mut();
            if slot.is_none() {
                *slot = Some(f);
            }
        });
    }
}

/// The waker handed to panes.
#[derive(Debug, Default)]
pub(crate) struct GlibWaker {
    pending: Arc<AtomicBool>,
}

impl GlibWaker {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl hermitty_core::Waker for GlibWaker {
    fn wake(&self) {
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = Arc::clone(&self.pending);
        glib::idle_add_full(glib::Priority::DEFAULT, move || {
            // Clear first: a wake that arrives while the handler runs
            // schedules another turn instead of being lost.
            pending.store(false, Ordering::Release);
            dispatch();
            glib::ControlFlow::Break
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use hermitty_core::Waker;

    use super::*;

    /// The global default context is process-wide: one test at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn drain(ctx: &glib::MainContext) {
        while ctx.iteration(false) {}
    }

    #[test]
    fn wakes_from_many_threads_coalesce_and_run_on_the_iterating_thread() {
        let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = glib::MainContext::default();
        let _guard = ctx.acquire().expect("acquire the default context");
        drain(&ctx);

        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let ui = thread::current().id();
        let c = calls.clone();
        set_handler(Some(Box::new(move || {
            assert_eq!(thread::current().id(), ui, "handler ran off the UI thread");
            c.set(c.get() + 1);
        })));

        let waker = Arc::new(GlibWaker::new());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let w = Arc::clone(&waker);
                thread::spawn(move || {
                    for _ in 0..1000 {
                        w.wake();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("waker thread");
        }
        drain(&ctx);
        assert_eq!(
            calls.get(),
            1,
            "8000 wakes before the UI ran coalesce into one"
        );

        // After the handler ran, the next wake schedules again.
        waker.wake();
        drain(&ctx);
        assert_eq!(calls.get(), 2);
        set_handler(None);
    }

    #[test]
    fn a_wake_during_the_handler_is_not_lost() {
        let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = glib::MainContext::default();
        let _guard = ctx.acquire().expect("acquire the default context");
        drain(&ctx);
        let waker = Arc::new(GlibWaker::new());
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let (c, w) = (calls.clone(), Arc::clone(&waker));
        set_handler(Some(Box::new(move || {
            c.set(c.get() + 1);
            if c.get() == 1 {
                w.wake();
            }
        })));
        waker.wake();
        drain(&ctx);
        assert_eq!(calls.get(), 2);
        set_handler(None);
    }

    #[test]
    fn a_wake_before_the_handler_is_delivered_when_it_is_installed() {
        let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = glib::MainContext::default();
        let _guard = ctx.acquire().expect("acquire the default context");
        set_handler(None);
        drain(&ctx);
        let waker = Arc::new(GlibWaker::new());
        waker.wake();
        drain(&ctx);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let c = calls.clone();
        set_handler(Some(Box::new(move || c.set(c.get() + 1))));
        drain(&ctx);
        assert_eq!(calls.get(), 1, "the early wake reached the handler");
        drain(&ctx);
        assert_eq!(calls.get(), 1, "once");
        set_handler(None);
    }

    /// Evidence for the module comment: `MainContext::invoke` from a
    /// non-UI thread runs the closure on that thread when nobody owns the
    /// default context (before the main loop runs).
    #[test]
    fn invoke_runs_on_the_caller_when_unowned() {
        let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let ran_on = Arc::new(Mutex::new(None));
        let count = Arc::new(AtomicUsize::new(0));
        let (r, c) = (Arc::clone(&ran_on), Arc::clone(&count));
        let caller = thread::spawn(move || {
            let me = thread::current().id();
            glib::MainContext::default().invoke(move || {
                *r.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread::current().id());
                c.fetch_add(1, Ordering::SeqCst);
            });
            me
        })
        .join()
        .expect("caller thread");
        assert_eq!(count.load(Ordering::SeqCst), 1, "ran synchronously");
        assert_eq!(
            *ran_on.lock().unwrap_or_else(|e| e.into_inner()),
            Some(caller)
        );
    }
}
