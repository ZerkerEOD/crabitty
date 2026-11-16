//! The `GtkWindow` with its `GtkGLArea`, the controllers that feed the
//! content, and the [`Host`] implementation (renderer spec sections 9, 10.1).
//!
//! Re-entrancy: every GTK callback borrows [`State`] once through
//! [`Shell::with_state`]. [`Host`] methods are called while that borrow is
//! held, so they only touch GTK objects and small cells outside `State`;
//! anything that would call back into the content synchronously (closing
//! the window, answering a prompt) is deferred to an idle callback.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use hermitty_core::render::{Backend, BackendError, SurfaceSize};
use hermitty_core::{
    ClipboardKind, ClipboardToken, Host, ImeEvent, InputEvent, MouseInput, MouseInputKind,
    PointerShape, PromptId, ScrollInput,
};
use hermitty_render_gl::GlBackend;
use hermitty_text::Scale;

use super::content::Content;
use super::input::{self, RawKey};
use super::keys::{KeyTracker, ScrollAccumulator, ScrollUnit};
use super::sys::{self, GlPlatform};
use super::timing::{PresentSource, Stages};
use super::{ime, waker};

/// What one `render` saw; for diagnostics and the smoke tests.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameInfo {
    /// Viewport GTK left bound when it emitted `render` (`glGetIntegerv`).
    pub viewport: [i32; 4],
    /// Whether a non-default framebuffer was bound.
    pub own_framebuffer: bool,
    /// The area's size in logical pixels.
    pub logical: (i32, i32),
    /// `gtk_widget_get_scale_factor` (integer).
    pub scale_factor: i32,
    /// `gdk_surface_get_scale` (fractional, GTK 4.12+).
    pub surface_scale: f64,
    /// The last `resize` signal's size.
    pub resize: Option<(i32, i32)>,
}

/// Called after every frame.
pub(crate) type FrameHook = Box<dyn Fn(&Rc<Shell>, &FrameInfo)>;
/// Called once, when the first frame's presentation time is known.
pub(crate) type PresentedHook = Box<dyn Fn(&Rc<Shell>)>;

/// Callbacks for the smoke tests.
#[derive(Default)]
pub(crate) struct Hooks {
    /// After every frame.
    pub on_frame: Option<FrameHook>,
    /// Once, when the first frame's presentation time is known.
    pub on_presented: Option<PresentedHook>,
}

/// How the run ended.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// Startup timings.
    pub stages: Stages,
    /// A fatal problem (no GL context, backend failure).
    pub failure: Option<String>,
    /// `GL_RENDERER (GL_VERSION)` and GTK's context type.
    pub gl: Option<String>,
}

/// Mutable state, borrowed once per callback.
pub(crate) struct State {
    content: Box<dyn Content>,
    backend: Option<GlBackend>,
    surface: Option<SurfaceSize>,
    resize: Option<(i32, i32)>,
    keys: KeyTracker,
    scroll: ScrollAccumulator,
    pointer: (f64, f64),
    preedit: bool,
    frames: u64,
    first_frame_counter: Option<i64>,
    first_content: bool,
    render_error_shown: bool,
}

/// Exit policy of this run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExitWhen {
    /// When the window closes.
    #[default]
    Closed,
    /// After the first frame is presented.
    FirstFrame,
    /// After the first frame with program output is presented.
    FirstContent,
}

/// Which first presentation is being watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presented {
    Frame,
    Content,
}

/// One window.
pub(crate) struct Shell {
    pub(crate) window: gtk4::Window,
    pub(crate) area: gtk4::GLArea,
    im: gtk4::IMMulticontext,
    key_ctl: gtk4::EventControllerKey,
    main_loop: glib::MainLoop,
    state: RefCell<State>,
    /// Effective scale: framebuffer width / logical width.
    scale: Cell<f64>,
    wake_timer: RefCell<Option<(Instant, glib::SourceId)>>,
    prompt_open: Cell<bool>,
    exit_when: ExitWhen,
    hooks: Hooks,
    pub(crate) outcome: RefCell<Outcome>,
}

impl Shell {
    /// Builds the window (not yet shown) around `content`.
    pub(crate) fn new(
        content: Box<dyn Content>,
        main_loop: glib::MainLoop,
        initial_size: (i32, i32),
        exit_when: ExitWhen,
        hooks: Hooks,
        stages: Stages,
    ) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .title(hermitty_brand::PRODUCT_NAME)
            .default_width(initial_size.0)
            .default_height(initial_size.1)
            .build();
        let area = gtk4::GLArea::new();
        // GLES first, desktop GL accepted (spec 5.4); GTK picks.
        area.set_allowed_apis(gdk::GLAPI::GLES | gdk::GLAPI::GL);
        area.set_auto_render(false);
        area.set_has_depth_buffer(false);
        area.set_has_stencil_buffer(false);
        area.set_focusable(true);
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_cursor_from_name(Some("text"));
        window.set_child(Some(&area));

        let im = gtk4::IMMulticontext::new();
        let key_ctl = gtk4::EventControllerKey::new();
        // Capture: keys reach us before GtkWindow's focus-navigation
        // bindings (Tab, arrows) would consume them.
        key_ctl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        key_ctl.set_im_context(Some(&im));
        im.set_client_widget(Some(&area));
        window.add_controller(key_ctl.clone());

        let shell = Rc::new(Self {
            window,
            area,
            im,
            key_ctl,
            main_loop,
            state: RefCell::new(State {
                content,
                backend: None,
                surface: None,
                resize: None,
                keys: KeyTracker::default(),
                scroll: ScrollAccumulator::default(),
                pointer: (0.0, 0.0),
                preedit: false,
                frames: 0,
                first_frame_counter: None,
                first_content: false,
                render_error_shown: false,
            }),
            scale: Cell::new(1.0),
            wake_timer: RefCell::new(None),
            prompt_open: Cell::new(false),
            exit_when,
            hooks,
            outcome: RefCell::new(Outcome {
                stages,
                ..Outcome::default()
            }),
        });
        shell.connect_area();
        shell.connect_keys();
        shell.connect_ime();
        shell.connect_pointer();
        shell.connect_window();
        let weak = Rc::downgrade(&shell);
        waker::set_handler(Some(Box::new(move || {
            if let Some(s) = weak.upgrade() {
                s.wake_now();
            }
        })));
        shell
    }

    /// Runs `f` with the state borrowed and a host. `None` if the state is
    /// already borrowed (a GTK signal emitted from inside another handler;
    /// the event is dropped rather than risking a double borrow).
    fn with_state<R>(
        self: &Rc<Self>,
        f: impl FnOnce(&mut State, &mut HostRef<'_>) -> R,
    ) -> Option<R> {
        let Ok(mut st) = self.state.try_borrow_mut() else {
            debug_assert!(false, "re-entrant GTK callback");
            return None;
        };
        let mut host = HostRef { shell: self };
        Some(f(&mut st, &mut host))
    }

    fn input(self: &Rc<Self>, event: InputEvent) {
        self.with_state(|st, host| st.content.handle_input(host, event));
    }

    fn wake_now(self: &Rc<Self>) {
        self.with_state(|st, host| st.content.on_wake(host, Instant::now()));
    }

    fn fail(&self, msg: String) {
        eprintln!("{}: {msg}", hermitty_brand::BINARY_NAME);
        let mut o = self.outcome.borrow_mut();
        o.failure.get_or_insert(msg);
    }

    // ---- GL area -------------------------------------------------------

    fn connect_area(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.area.connect_realize(move |area| {
            let Some(s) = weak.upgrade() else { return };
            s.outcome.borrow_mut().stages.gl_context = Some(Instant::now());
            area.make_current();
            if let Some(e) = area.error() {
                s.fail(format!("no GL context: {e}"));
                s.close_later();
                return;
            }
            let Some(ctx) = area.context() else {
                s.fail("GtkGLArea has no context after realize".into());
                s.close_later();
                return;
            };
            let ty = ctx.type_().name().to_owned();
            let platform = if ty.contains("GLX") {
                GlPlatform::Glx
            } else {
                GlPlatform::Egl
            };
            let backend = sys::glow_context(platform)
                .map_err(BackendError::Device)
                .and_then(GlBackend::new);
            match backend {
                Ok(b) => {
                    s.outcome.borrow_mut().gl = Some(format!(
                        "{} [{ty}, {}]",
                        b.renderer(),
                        if ctx.api() == gdk::GLAPI::GLES {
                            "GLES"
                        } else {
                            "GL"
                        }
                    ));
                    if let Ok(mut st) = s.state.try_borrow_mut() {
                        st.backend = Some(b);
                    }
                    s.outcome.borrow_mut().stages.window_realized = Some(Instant::now());
                    hermitty_core::trace::mark("window_realized");
                    area.queue_render();
                }
                Err(e) => {
                    s.fail(format!("GL backend: {e}"));
                    s.close_later();
                }
            }
            if let Some(surface) = area.native().and_then(|n| n.surface()) {
                let a = area.clone();
                surface.connect_scale_notify(move |_| a.queue_render());
            }
        });

        let weak = Rc::downgrade(self);
        self.area.connect_unrealize(move |area| {
            let Some(s) = weak.upgrade() else { return };
            area.make_current();
            if let Ok(mut st) = s.state.try_borrow_mut()
                && let Some(mut b) = st.backend.take()
            {
                b.reset();
            }
        });

        let weak = Rc::downgrade(self);
        self.area.connect_resize(move |_, w, h| {
            let Some(s) = weak.upgrade() else { return };
            if let Ok(mut st) = s.state.try_borrow_mut() {
                st.resize = Some((w, h));
            }
        });

        let weak = Rc::downgrade(self);
        self.area.connect_render(move |area, _ctx| {
            if let Some(s) = weak.upgrade() {
                s.render(area);
            }
            glib::Propagation::Stop
        });

        let a = self.area.clone();
        self.area
            .connect_scale_factor_notify(move |_| a.queue_render());
    }

    fn render(self: &Rc<Self>, area: &gtk4::GLArea) {
        let info = self.with_state(|st, host| {
            let backend = st.backend.as_mut()?;
            let target = backend.current_target();
            let [_, _, vw, vh] = target.viewport;
            let logical = (area.width(), area.height());
            let surface_scale = area
                .native()
                .and_then(|n| n.surface())
                .map_or(1.0, |s| s.scale());
            if vw <= 0 || vh <= 0 || logical.0 <= 0 {
                return None;
            }
            // Spec 7.1: the framebuffer size GTK actually allocated is the
            // surface size; its ratio to the logical width is the scale.
            let eff = f64::from(vw) / f64::from(logical.0);
            host.shell.scale.set(eff);
            let surface = SurfaceSize {
                width: vw as u32,
                height: vh as u32,
                scale: Scale(eff as f32),
            };
            if st.surface != Some(surface) {
                st.surface = Some(surface);
                st.scroll.reset();
                st.content.surface_changed(host, surface);
            }
            let now = Instant::now();
            let counter = area.frame_clock().map_or(0, |c| c.frame_counter());
            match st.content.render(backend, target, now) {
                Ok(report) => {
                    if report.first_content && !st.first_content {
                        st.first_content = true;
                        host.shell.watch_presentation(counter, Presented::Content);
                    }
                }
                Err(BackendError::Lost) => {
                    // GTK recreates the context on unrealize/realize; drop
                    // our objects and draw again.
                    backend.reset();
                    area.queue_render();
                }
                Err(e) => {
                    if !st.render_error_shown {
                        st.render_error_shown = true;
                        host.shell.fail(format!("render: {e}"));
                    }
                }
            }
            st.frames += 1;
            if st.first_frame_counter.is_none() {
                st.first_frame_counter = Some(counter);
                host.shell.outcome.borrow_mut().stages.first_frame_submitted = Some(now);
                hermitty_core::trace::mark("first_frame_submitted");
                host.shell.watch_presentation(counter, Presented::Frame);
            }
            Some(FrameInfo {
                viewport: target.viewport,
                own_framebuffer: target.framebuffer.is_some(),
                logical,
                scale_factor: area.scale_factor(),
                surface_scale,
                resize: st.resize,
            })
        });
        if let (Some(Some(info)), Some(f)) = (info, self.hooks.on_frame.as_ref()) {
            f(self, &info);
        }
    }

    /// Polls `GdkFrameTimings` of the first frame each tick until GDK marks
    /// them complete, then records `first_frame_presented` (spec 10.1, 12).
    /// Without presentation feedback (X11 without the Present extension's
    /// timings, or a compositor without `wp_presentation`) the time of the
    /// first tick after completion is used and labelled `swap`.
    fn watch_presentation(self: &Rc<Self>, counter: i64, what: Presented) {
        let weak = Rc::downgrade(self);
        let started = Instant::now();
        self.area.add_tick_callback(move |_, clock| {
            let Some(s) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let timings = clock.timings(counter);
            let complete = timings.as_ref().is_some_and(|t| t.is_complete());
            let give_up = started.elapsed() > Duration::from_millis(500);
            if !complete && !give_up {
                return glib::ControlFlow::Continue;
            }
            // GDK frame times are g_get_monotonic_time (CLOCK_MONOTONIC,
            // microseconds), the trace clock of ADR 0117.
            let now = Instant::now();
            let now_us = glib::monotonic_time();
            let (at_us, source) = match timings.map(|t| t.presentation_time()) {
                Some(p) if complete && p > 0 && p <= now_us => (p, PresentSource::Feedback),
                _ => (now_us, PresentSource::Swap),
            };
            let back = Duration::from_micros(u64::try_from(now_us - at_us).unwrap_or(0));
            let at = now.checked_sub(back).unwrap_or(now);
            let at_ns = u64::try_from(at_us).unwrap_or(0).saturating_mul(1000);
            let wayland = WidgetExt::display(&s.window)
                .type_()
                .name()
                .contains("Wayland");
            let source_name = match (source, wayland) {
                (PresentSource::Feedback, true) => "wp_presentation",
                (PresentSource::Feedback, false) => "x11_frame_timings",
                (PresentSource::Swap, _) => "swap",
            };
            match what {
                Presented::Frame => {
                    s.outcome.borrow_mut().stages.first_frame_presented = Some((at, source));
                    hermitty_core::trace::mark_at("first_frame_presented", at_ns, source_name);
                    if let Some(f) = s.hooks.on_presented.as_ref() {
                        f(&s);
                    }
                    if s.exit_when == ExitWhen::FirstFrame {
                        s.close_later();
                    }
                }
                Presented::Content => {
                    hermitty_core::trace::mark_at("first_content_presented", at_ns, source_name);
                    if s.exit_when == ExitWhen::FirstContent {
                        s.close_later();
                    }
                }
            }
            glib::ControlFlow::Break
        });
    }

    // ---- keys and IME --------------------------------------------------

    fn connect_keys(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.key_ctl
            .connect_key_pressed(move |ctl, _keyval, _code, _state| {
                let Some(s) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let Some(raw) = current_key(ctl) else {
                    return glib::Propagation::Proceed;
                };
                s.key(raw, false, None)
            });
        let weak = Rc::downgrade(self);
        self.key_ctl
            .connect_key_released(move |ctl, _keyval, _code, _state| {
                let Some(s) = weak.upgrade() else { return };
                if let Some(raw) = current_key(ctl) {
                    s.key(raw, true, None);
                }
            });
    }

    fn key(
        self: &Rc<Self>,
        raw: RawKey,
        release: bool,
        committed: Option<&str>,
    ) -> glib::Propagation {
        let display = WidgetExt::display(&self.window);
        let handled = self.with_state(|st, host| {
            let Some(k) = input::translate_key(&display, &mut st.keys, raw, release, committed)
            else {
                return false;
            };
            // Hiding the pointer while typing is the core's decision
            // (`Host::set_pointer(Hidden)` per `mouse.hide_while_typing`).
            st.content.handle_input(host, InputEvent::Key(k));
            true
        });
        if handled == Some(true) {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    }

    fn connect_ime(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.im.connect_commit(move |_, text| {
            let Some(s) = weak.upgrade() else { return };
            let preedit = s.state.try_borrow().map(|st| st.preedit).unwrap_or(false);
            // The simple context's commit of an ordinary key, dispatched
            // while that key press is the controller's current event.
            let key = (!preedit)
                .then(|| current_key(&s.key_ctl))
                .flatten()
                .filter(|_| {
                    s.key_ctl
                        .current_event()
                        .is_some_and(|e| e.event_type() == gdk::EventType::KeyPress)
                });
            match key {
                Some(raw) => {
                    s.key(raw, false, Some(text));
                }
                None => s.input(InputEvent::Ime(ImeEvent::Commit(text.to_owned()))),
            }
        });
        let weak = Rc::downgrade(self);
        self.im.connect_preedit_start(move |_| {
            if let Some(s) = weak.upgrade()
                && let Ok(mut st) = s.state.try_borrow_mut()
            {
                st.preedit = true;
            }
        });
        let weak = Rc::downgrade(self);
        self.im.connect_preedit_changed(move |im| {
            if let Some(s) = weak.upgrade() {
                s.input(InputEvent::Ime(ime::preedit_event(im)));
            }
        });
        let weak = Rc::downgrade(self);
        self.im.connect_preedit_end(move |_| {
            let Some(s) = weak.upgrade() else { return };
            if let Ok(mut st) = s.state.try_borrow_mut() {
                st.preedit = false;
            }
            s.input(InputEvent::Ime(ImeEvent::Preedit {
                text: String::new(),
                caret: None,
                highlight: None,
            }));
        });
        // A terminal has no editable surrounding text (spec 9.3).
        self.im.connect_retrieve_surrounding(|_| false);
        self.im.connect_delete_surrounding(|_, _, _| false);
    }

    // ---- pointer and scroll --------------------------------------------

    fn connect_pointer(self: &Rc<Self>) {
        let click = gtk4::GestureClick::new();
        click.set_button(0);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |g, n, x, y| {
            let Some(s) = weak.upgrade() else { return };
            s.area.grab_focus();
            s.mouse(g, n, x, y, true);
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |g, n, x, y| {
            if let Some(s) = weak.upgrade() {
                s.mouse(g, n, x, y, false);
            }
        });
        self.area.add_controller(click);

        let motion = gtk4::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |c, x, y| {
            let Some(s) = weak.upgrade() else { return };
            let k = s.scale.get();
            if let Ok(mut st) = s.state.try_borrow_mut() {
                st.pointer = (x * k, y * k);
            }
            s.input(InputEvent::Mouse(MouseInput {
                kind: MouseInputKind::Motion,
                x: x * k,
                y: y * k,
                mods: input::pointer_mods(c.current_event_state()),
                clicks: 0,
            }));
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |c| {
            let Some(s) = weak.upgrade() else { return };
            let (x, y) = s
                .state
                .try_borrow()
                .map(|st| st.pointer)
                .unwrap_or_default();
            s.input(InputEvent::Mouse(MouseInput {
                kind: MouseInputKind::Leave,
                x,
                y,
                mods: input::pointer_mods(c.current_event_state()),
                clicks: 0,
            }));
        });
        self.area.add_controller(motion);

        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |c, _dx, dy| {
            let Some(s) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let unit = match c.unit() {
                gdk::ScrollUnit::Surface => ScrollUnit::Pixels,
                _ => ScrollUnit::Wheel,
            };
            let mods = input::pointer_mods(c.current_event_state());
            let k = s.scale.get();
            s.with_state(|st, host| {
                let cell_h = st.content.geometry().map_or(17, |g| g.cell_height);
                let lines = st
                    .scroll
                    .feed(unit, dy, st.content.scroll_lines(), k, cell_h);
                if let Some(lines) = lines {
                    let (x, y) = st.pointer;
                    st.content.handle_input(
                        host,
                        InputEvent::Scroll(ScrollInput {
                            lines,
                            x,
                            y,
                            mods,
                            precise: unit == ScrollUnit::Pixels,
                        }),
                    );
                }
            });
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(self);
        scroll.connect_scroll_end(move |_| {
            if let Some(s) = weak.upgrade()
                && let Ok(mut st) = s.state.try_borrow_mut()
            {
                st.scroll.reset();
            }
        });
        self.area.add_controller(scroll);
    }

    fn mouse(self: &Rc<Self>, g: &gtk4::GestureClick, n: i32, x: f64, y: f64, press: bool) {
        let Some(button) = input::mouse_button(g.current_button()) else {
            return;
        };
        let k = self.scale.get();
        self.input(InputEvent::Mouse(MouseInput {
            kind: if press {
                MouseInputKind::Press(button)
            } else {
                MouseInputKind::Release(button)
            },
            x: x * k,
            y: y * k,
            mods: input::pointer_mods(g.current_event_state()),
            clicks: n.clamp(1, 3) as u8,
        }));
    }

    // ---- window --------------------------------------------------------

    fn connect_window(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |w| {
            let Some(s) = weak.upgrade() else { return };
            let active = w.is_active();
            if active {
                s.im.focus_in();
            } else {
                s.im.focus_out();
                if let Ok(mut st) = s.state.try_borrow_mut() {
                    st.keys.clear();
                }
            }
            s.input(InputEvent::Focus(active));
        });
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(s) = weak.upgrade() {
                s.with_state(|st, _| st.content.shutdown());
                if let Some((_, id)) = s.wake_timer.borrow_mut().take() {
                    id.remove();
                }
                waker::set_handler(None);
                s.main_loop.quit();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.window.connect_map(move |_| {
            if let Some(s) = weak.upgrade() {
                s.area.grab_focus();
            }
        });
    }

    /// Runs `f` with this window's [`Host`] (smoke tests drive the host
    /// side the core would use).
    pub(crate) fn with_host<R>(self: &Rc<Self>, f: impl FnOnce(&mut dyn Host) -> R) -> R {
        f(&mut HostRef { shell: self })
    }

    /// Closes the window from a fresh main-loop turn.
    pub(crate) fn close_later(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(s) = weak.upgrade() {
                s.window.close();
            }
        });
    }

    fn clipboard(&self, kind: ClipboardKind) -> gdk::Clipboard {
        let display = WidgetExt::display(&self.window);
        match kind {
            ClipboardKind::Clipboard => display.clipboard(),
            ClipboardKind::Primary => display.primary_clipboard(),
        }
    }
}

/// The key event the controller is dispatching, if it is one.
fn current_key(ctl: &gtk4::EventControllerKey) -> Option<RawKey> {
    let ev = ctl.current_event()?;
    let key = ev.downcast_ref::<gdk::KeyEvent>()?;
    Some(RawKey::from_event(key))
}

/// [`Host`] for one callback.
struct HostRef<'a> {
    shell: &'a Rc<Shell>,
}

impl Host for HostRef<'_> {
    fn request_redraw(&mut self) {
        self.shell.area.queue_render();
    }

    fn schedule_wake(&mut self, at: Instant) {
        let mut timer = self.shell.wake_timer.borrow_mut();
        if let Some((due, _)) = timer.as_ref()
            && *due <= at
        {
            return;
        }
        if let Some((_, id)) = timer.take() {
            id.remove();
        }
        let weak: Weak<Shell> = Rc::downgrade(self.shell);
        let delay = at.saturating_duration_since(Instant::now());
        let id = glib::timeout_add_local_once(delay, move || {
            if let Some(s) = weak.upgrade() {
                s.wake_timer.borrow_mut().take();
                s.wake_now();
            }
        });
        *timer = Some((at, id));
    }

    fn set_title(&mut self, title: &str) {
        let title = if title.trim().is_empty() {
            hermitty_brand::PRODUCT_NAME
        } else {
            title
        };
        self.shell.window.set_title(Some(title));
    }

    fn bell(&mut self) {
        if let Some(surface) = self.shell.window.surface() {
            surface.beep();
        }
    }

    fn set_clipboard(&mut self, kind: ClipboardKind, text: String) {
        self.shell.clipboard(kind).set_text(&text);
    }

    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken) {
        let weak = Rc::downgrade(self.shell);
        self.shell
            .clipboard(kind)
            .read_text_async(None::<&gio::Cancellable>, move |res| {
                let text = res.ok().flatten().map(|t| t.to_string());
                if let Some(s) = weak.upgrade() {
                    s.with_state(|st, _| st.content.clipboard_text(token, text));
                }
            });
    }

    fn ask_clipboard_read(&mut self, id: PromptId) {
        let weak = Rc::downgrade(self.shell);
        let answer = move |allow: bool| {
            if let Some(s) = weak.upgrade() {
                s.with_state(|st, _| st.content.answer_clipboard_prompt(id, allow));
            }
        };
        if self.shell.prompt_open.replace(true) {
            // One prompt at a time (spec 9.7); refuse from a fresh turn.
            glib::idle_add_local_once(move || answer(false));
            return;
        }
        let title = self.shell.window.title().map_or_else(
            || hermitty_brand::PRODUCT_NAME.to_owned(),
            |t| t.to_string(),
        );
        let dialog = gtk4::AlertDialog::builder()
            .modal(false)
            .message("A program wants to read the clipboard")
            .detail(format!(
                "The program running in \u{201c}{title}\u{201d} asked to read your clipboard (OSC 52). Allow it this time?"
            ))
            .buttons(["Deny", "Allow"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let weak = Rc::downgrade(self.shell);
        dialog.choose(
            Some(&self.shell.window),
            None::<&gio::Cancellable>,
            move |res| {
                if let Some(s) = weak.upgrade() {
                    s.prompt_open.set(false);
                }
                answer(res == Ok(1));
            },
        );
    }

    fn set_pointer(&mut self, shape: PointerShape) {
        let name = match shape {
            PointerShape::Text => "text",
            PointerShape::Default => "default",
            PointerShape::Link => "pointer",
            PointerShape::Hidden => "none",
        };
        self.shell.area.set_cursor_from_name(Some(name));
    }

    fn set_ime_cursor_area(&mut self, rect: [u32; 4]) {
        let k = self.shell.scale.get().max(f64::MIN_POSITIVE);
        let [x, y, w, h] = rect.map(|v| (f64::from(v) / k).round() as i32);
        self.shell
            .im
            .set_cursor_location(&gdk::Rectangle::new(x, y, w.max(1), h.max(1)));
    }

    fn request_surface_size(&mut self, width: u32, height: u32) {
        let w = &self.shell.window;
        if w.is_maximized() || w.is_fullscreen() {
            return;
        }
        let k = self.shell.scale.get().max(f64::MIN_POSITIVE);
        let a = &self.shell.area;
        // Window chrome (CSD header bar) around the area, in logical px.
        let chrome = (
            (w.width() - a.width()).max(0),
            (w.height() - a.height()).max(0),
        );
        let lw = (f64::from(width) / k).round() as i32 + chrome.0;
        let lh = (f64::from(height) / k).round() as i32 + chrome.1;
        w.set_default_size(lw, lh);
    }

    fn set_decorations(&mut self, visible: bool) {
        self.shell.window.set_decorated(visible);
    }

    fn close(&mut self, status: Option<hermitty_pty::ExitStatus>) {
        let _ = status;
        self.shell.close_later();
    }
}
