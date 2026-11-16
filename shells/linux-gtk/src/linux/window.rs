//! The `GtkWindow` with its `GtkGLArea`, the controllers that feed the
//! [`TerminalWindow`], and the [`Host`] implementation (renderer spec
//! sections 9, 10.1).
//!
//! Re-entrancy: every GTK callback borrows [`State`] once through
//! [`Shell::with_state`]. [`Host`] methods are called while that borrow is
//! held, so they only touch GTK objects and small cells outside `State`;
//! anything that would call back into the terminal synchronously (closing
//! the window, answering a prompt or a size request) is deferred to an
//! idle callback. A wake that finds the state borrowed is retried from a
//! fresh main-loop turn, never dropped: the pane does not wake the UI
//! thread again until `on_wake` has run.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use hermitty_core::render::{BackendError, SurfaceSize};
use hermitty_core::{
    ClipboardKind, ClipboardToken, ExitStatus, Host, ImeEvent, InputEvent, MouseInput,
    MouseInputKind, PointerShape, PromptId, Scale, ScrollInput, TerminalWindow,
};
use hermitty_render_gl::GlBackend;

use super::input::{self, RawKey};
use super::keys::{KeyTracker, ScrollAccumulator, ScrollUnit};
use super::sys::{self, GlPlatform};
use super::timing::{PresentSource, Stages};
use super::{ime, waker};

/// How long the window waits for the compositor to apply a size the
/// program asked for (DECCOLM) before it tells the core the size stayed.
const SIZE_REQUEST_TIMEOUT: Duration = Duration::from_millis(500);

/// With `--exit-after`, how long a child exit may wait for the milestone
/// before the window closes anyway.
const EXIT_AFTER_GRACE: Duration = Duration::from_secs(5);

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
    /// The terminal's grid in this frame.
    pub grid: (u16, u16),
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
    /// The `--exit-after` milestone was reached.
    pub reached: bool,
    /// The window closed because the program ended (`Host::close`).
    pub closed_by_exit: Option<Option<ExitStatus>>,
}

/// Mutable state, borrowed once per callback.
pub(crate) struct State {
    pub(crate) term: TerminalWindow,
    backend: Option<GlBackend>,
    /// A GL context existed before (a later `realize` is a new context).
    realized_once: bool,
    surface: Option<SurfaceSize>,
    resize: Option<(i32, i32)>,
    keys: KeyTracker,
    scroll: ScrollAccumulator,
    hscroll: ScrollAccumulator,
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
    redraw_timer: RefCell<Option<(Instant, glib::SourceId)>>,
    prompt_open: Cell<bool>,
    /// A DECCOLM size request is waiting for the new surface.
    size_request: Cell<Option<Instant>>,
    /// The area size the window was built for (corrected once if window
    /// chrome took part of it).
    wanted: Cell<Option<(i32, i32)>>,
    /// The program ended before the `--exit-after` milestone.
    close_pending: Cell<bool>,
    /// The window icon was set (after the first content; start-up rule 3).
    icon_set: Cell<bool>,
    exit_when: ExitWhen,
    hooks: Hooks,
    pub(crate) outcome: RefCell<Outcome>,
}

/// Whether the compositor lets the window choose its size.
fn can_resize(window: &gtk4::Window) -> bool {
    if window.is_maximized() || window.is_fullscreen() {
        return false;
    }
    let tiled = gdk::ToplevelState::TILED
        | gdk::ToplevelState::TOP_TILED
        | gdk::ToplevelState::BOTTOM_TILED
        | gdk::ToplevelState::LEFT_TILED
        | gdk::ToplevelState::RIGHT_TILED;
    !window
        .surface()
        .and_downcast::<gdk::Toplevel>()
        .is_some_and(|t| t.state().intersects(tiled))
}

impl Shell {
    /// Builds the window (not yet shown) around `term`, with a default
    /// size of `size` logical pixels.
    pub(crate) fn new(
        term: TerminalWindow,
        main_loop: glib::MainLoop,
        size: (i32, i32),
        exit_when: ExitWhen,
        hooks: Hooks,
        stages: Stages,
    ) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .title(hermitty_brand::PRODUCT_NAME)
            .default_width(size.0)
            .default_height(size.1)
            .decorated(term.decorations())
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
                term,
                backend: None,
                realized_once: false,
                surface: None,
                resize: None,
                keys: KeyTracker::default(),
                scroll: ScrollAccumulator::default(),
                hscroll: ScrollAccumulator::default(),
                pointer: (0.0, 0.0),
                preedit: false,
                frames: 0,
                first_frame_counter: None,
                first_content: false,
                render_error_shown: false,
            }),
            scale: Cell::new(1.0),
            wake_timer: RefCell::new(None),
            redraw_timer: RefCell::new(None),
            prompt_open: Cell::new(false),
            size_request: Cell::new(None),
            wanted: Cell::new(Some(size)),
            close_pending: Cell::new(false),
            icon_set: Cell::new(false),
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
    /// already borrowed (a GTK signal emitted from inside another handler).
    fn with_state<R>(
        self: &Rc<Self>,
        f: impl FnOnce(&mut State, &mut HostRef<'_>) -> R,
    ) -> Option<R> {
        let Ok(mut st) = self.state.try_borrow_mut() else {
            return None;
        };
        let mut host = HostRef { shell: self };
        Some(f(&mut st, &mut host))
    }

    /// Runs `f` with the terminal and this window's host (smoke tests).
    pub(crate) fn with_term<R>(
        self: &Rc<Self>,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host) -> R,
    ) -> Option<R> {
        self.with_state(|st, host| f(&mut st.term, host))
    }

    fn input(self: &Rc<Self>, event: InputEvent) {
        if self
            .with_state(|st, host| st.term.handle_input(host, event))
            .is_none()
        {
            debug_assert!(false, "re-entrant GTK input callback");
        }
    }

    /// `on_wake`, always: if the state is borrowed (a wake raced a GTK
    /// callback), again from a fresh main-loop turn.
    fn wake_now(self: &Rc<Self>) {
        if self
            .with_state(|st, host| st.term.on_wake(host, Instant::now()))
            .is_none()
        {
            let weak = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                if let Some(s) = weak.upgrade() {
                    s.wake_now();
                }
            });
        }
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
                    let api = if ctx.api() == gdk::GLAPI::GLES {
                        "GLES"
                    } else {
                        "GL"
                    };
                    let renderer = b.renderer();
                    hermitty_core::trace::set_info("gpu_renderer", format!("{renderer} [{api}]"));
                    s.outcome.borrow_mut().gl = Some(format!("{renderer} [{ty}, {api}]"));
                    if let Ok(mut st) = s.state.try_borrow_mut() {
                        // One backend per GL context. A second realize is
                        // a new context (the old one was lost or the
                        // widget moved): every glyph is uploaded again.
                        if st.realized_once {
                            st.term.gpu_reset();
                        }
                        st.realized_once = true;
                        st.backend = Some(b);
                    }
                    s.outcome.borrow_mut().stages.window_realized = Some(Instant::now());
                    hermitty_core::trace::mark_once("window_realized");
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
                use hermitty_core::render::Backend as _;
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
                st.hscroll.reset();
                host.shell.size_request.set(None);
                st.term.surface_changed(host, surface);
            }
            host.shell.fit_once(logical);
            let now = Instant::now();
            let counter = area.frame_clock().map_or(0, |c| c.frame_counter());
            match st.term.render(backend, target, now) {
                Ok(report) => {
                    if let Some(at) = report.wake_at {
                        host.shell.schedule_redraw(at);
                    }
                    if report.first_content && !st.first_content {
                        st.first_content = true;
                        host.shell.watch_presentation(counter, Presented::Content);
                    }
                }
                Err(BackendError::Lost) => {
                    // The core reset the backend and invalidated the
                    // renderer's GPU state; draw again.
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
                host.shell.watch_presentation(counter, Presented::Frame);
            }
            let g = st.term.geometry();
            Some(FrameInfo {
                viewport: target.viewport,
                own_framebuffer: target.framebuffer.is_some(),
                logical,
                scale_factor: area.scale_factor(),
                surface_scale,
                resize: st.resize,
                grid: (g.grid.cols, g.grid.rows),
            })
        });
        match info {
            Some(Some(info)) => {
                if let Some(f) = self.hooks.on_frame.as_ref() {
                    f(self, &info);
                }
            }
            Some(None) => {}
            // Re-entrant render (should not happen): draw again.
            None => self.area.queue_render(),
        }
    }

    /// Once, after the first frame: if window chrome (a client-side title
    /// bar) took part of the size the window was built for, grow the window
    /// by that much so the grid is `window.columns` × `window.rows`.
    fn fit_once(self: &Rc<Self>, logical: (i32, i32)) {
        let Some(want) = self.wanted.take() else {
            return;
        };
        let (dx, dy) = (want.0 - logical.0, want.1 - logical.1);
        if (dx <= 0 && dy <= 0) || !can_resize(&self.window) {
            return;
        }
        let (cw, ch) = (self.window.width(), self.window.height());
        resize_after_paint(&self.window, cw + dx.max(0), ch + dy.max(0));
    }

    /// Draws again at `at` (synchronized-update timeout).
    fn schedule_redraw(self: &Rc<Self>, at: Instant) {
        let mut timer = self.redraw_timer.borrow_mut();
        if let Some((due, _)) = timer.as_ref()
            && *due <= at
        {
            return;
        }
        if let Some((_, id)) = timer.take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        let delay = at.saturating_duration_since(Instant::now());
        let id = glib::timeout_add_local_once(delay, move || {
            if let Some(s) = weak.upgrade() {
                s.redraw_timer.borrow_mut().take();
                s.area.queue_render();
            }
        });
        *timer = Some((at, id));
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
                        s.milestone_reached();
                    }
                    // Without output for a second, set the icon anyway.
                    let weak = Rc::downgrade(&s);
                    glib::timeout_add_local_once(Duration::from_secs(1), move || {
                        if let Some(s) = weak.upgrade() {
                            s.set_icon_once();
                        }
                    });
                }
                Presented::Content => {
                    s.outcome.borrow_mut().stages.first_content_presented = Some((at, source));
                    hermitty_core::trace::mark_at("first_content_presented", at_ns, source_name);
                    // The startup trace ends here (spec 12, ADR 0117).
                    hermitty_core::trace::finish();
                    if s.exit_when == ExitWhen::FirstContent {
                        s.milestone_reached();
                    }
                    let weak = Rc::downgrade(&s);
                    glib::idle_add_local_once(move || {
                        if let Some(s) = weak.upgrade() {
                            s.set_icon_once();
                        }
                    });
                }
            }
            glib::ControlFlow::Break
        });
    }

    /// Start-up rule 3: the icon after the first content (see `startup`).
    fn set_icon_once(&self) {
        if !self.icon_set.replace(true) {
            super::startup::set_icon(&self.window);
        }
    }

    fn milestone_reached(self: &Rc<Self>) {
        self.outcome.borrow_mut().reached = true;
        self.close_later();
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
            st.term.handle_input(host, InputEvent::Key(k));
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

        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |c, dx, dy| {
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
                let g = st.term.geometry();
                // `mouse.scroll_lines` per notch, on both axes.
                let per_notch = st.term.config().mouse.scroll_lines;
                let lines = st.scroll.feed(unit, dy, per_notch, k, g.cell_height);
                // GTK's dx is positive to the right; `columns` is positive
                // to the left, as `lines` is positive up.
                let columns = st.hscroll.feed(unit, dx, per_notch, k, g.cell_width);
                if lines.is_some() || columns.is_some() {
                    let (x, y) = st.pointer;
                    st.term.handle_input(
                        host,
                        InputEvent::Scroll(ScrollInput {
                            lines: lines.unwrap_or(0.0),
                            columns: columns.unwrap_or(0.0),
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
                st.hscroll.reset();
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
            // Single, double, triple; GTK counts further presses on.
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
                s.with_state(|st, _| st.term.shutdown());
                for timer in [&s.wake_timer, &s.redraw_timer] {
                    if let Some((_, id)) = timer.borrow_mut().take() {
                        id.remove();
                    }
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

    /// Closes the window from a fresh main-loop turn.
    pub(crate) fn close_later(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(s) = weak.upgrade() {
                s.window.close();
            }
        });
    }

    /// Tells the core the surface did not change after a size request
    /// (DECCOLM) the compositor did not or could not honour, so the
    /// window's grid wins again.
    fn answer_size_request(self: &Rc<Self>) {
        if self.size_request.take().is_none() {
            return;
        }
        let ok = self.with_state(|st, host| {
            if let Some(s) = st.surface {
                st.term.surface_changed(host, s);
            }
        });
        if ok.is_none() {
            let weak = Rc::downgrade(self);
            self.size_request.set(Some(Instant::now()));
            glib::idle_add_local_once(move || {
                if let Some(s) = weak.upgrade() {
                    s.answer_size_request();
                }
            });
        }
    }

    fn clipboard(&self, kind: ClipboardKind) -> gdk::Clipboard {
        let display = WidgetExt::display(&self.window);
        match kind {
            ClipboardKind::Clipboard => display.clipboard(),
            ClipboardKind::Primary => display.primary_clipboard(),
        }
    }
}

/// Resizes a mapped window after the frame clock's paint phase, never
/// while a frame is being prepared: GTK's X11 backend warns
/// (`gdk_frame_timings_throttling_hint: runtime check failed`) when the
/// size changes in the middle of a frame (seen under Xvfb).
fn resize_after_paint(window: &gtk4::Window, width: i32, height: i32) {
    let Some(clock) = window.frame_clock() else {
        window.set_default_size(width, height);
        return;
    };
    let win = window.clone();
    let id = Rc::new(Cell::new(None));
    let id2 = id.clone();
    let handler = clock.connect_after_paint(move |clock| {
        win.set_default_size(width, height);
        if let Some(h) = id2.take() {
            clock.disconnect(h);
        }
    });
    id.set(Some(handler));
    clock.request_phase(gdk::FrameClockPhase::AFTER_PAINT);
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
                    s.with_state(|st, _| st.term.clipboard_text(token, text));
                }
            });
    }

    fn ask_clipboard_read(&mut self, id: PromptId) {
        let weak = Rc::downgrade(self.shell);
        let answer = move |allow: bool| {
            if let Some(s) = weak.upgrade() {
                s.with_state(|st, _| st.term.answer_clipboard_prompt(id, allow));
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
        // Physical pixels from the core; GTK wants logical pixels relative
        // to the IM context's client widget (the area).
        let k = self.shell.scale.get().max(f64::MIN_POSITIVE);
        let [x, y, w, h] = rect.map(|v| (f64::from(v) / k).round() as i32);
        self.shell
            .im
            .set_cursor_location(&gdk::Rectangle::new(x, y, w.max(1), h.max(1)));
    }

    /// DECCOLM (renderer spec 8.5): resize the window so the area holds
    /// `width` × `height` physical pixels. When that cannot happen
    /// (maximised, fullscreen, tiled, or the size is already right), or the
    /// compositor ignores it for [`SIZE_REQUEST_TIMEOUT`], the core is told
    /// the surface stayed (`surface_changed` with the current surface).
    fn request_surface_size(&mut self, width: u32, height: u32) {
        let shell = self.shell;
        let w = &shell.window;
        let k = shell.scale.get().max(f64::MIN_POSITIVE);
        let a = &shell.area;
        let lw = (f64::from(width) / k).ceil() as i32;
        let lh = (f64::from(height) / k).ceil() as i32;
        shell.size_request.set(Some(Instant::now()));
        let weak = Rc::downgrade(shell);
        if !can_resize(w) || (lw, lh) == (a.width(), a.height()) {
            glib::idle_add_local_once(move || {
                if let Some(s) = weak.upgrade() {
                    s.answer_size_request();
                }
            });
            return;
        }
        // Window chrome (CSD header bar) around the area, in logical px.
        let chrome = (
            (w.width() - a.width()).max(0),
            (w.height() - a.height()).max(0),
        );
        resize_after_paint(w, lw + chrome.0, lh + chrome.1);
        glib::timeout_add_local_once(SIZE_REQUEST_TIMEOUT, move || {
            if let Some(s) = weak.upgrade() {
                s.answer_size_request();
            }
        });
    }

    fn set_decorations(&mut self, visible: bool) {
        self.shell.window.set_decorated(visible);
    }

    /// The program ended and `shell.on_exit` says close. With
    /// `--exit-after`, the window stays until the milestone was presented
    /// (at most [`EXIT_AFTER_GRACE`]), so a program that prints and exits
    /// at once still gives a complete startup trace.
    fn close(&mut self, status: Option<ExitStatus>) {
        let shell = self.shell;
        shell.outcome.borrow_mut().closed_by_exit = Some(status);
        if shell.exit_when != ExitWhen::Closed && !shell.outcome.borrow().reached {
            if !shell.close_pending.replace(true) {
                let weak = Rc::downgrade(shell);
                glib::timeout_add_local_once(EXIT_AFTER_GRACE, move || {
                    if let Some(s) = weak.upgrade() {
                        s.close_later();
                    }
                });
            }
            return;
        }
        shell.close_later();
    }
}
