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

use crabitty_config::ReloadEvent;
use crabitty_core::chrome::{CaptionMode, Edge};
use crabitty_core::input::Modifiers;
use crabitty_core::instance::WindowRequest;
use crabitty_core::layout::WindowId;
use crabitty_core::render::{BackendError, SurfaceSize};
use crabitty_core::{
    ClipboardKind, ClipboardToken, ConfirmRequest, DetachedTab, ExitStatus, FilePurpose, Host,
    ImeEvent, InputEvent, MenuItem, MouseInput, MouseInputKind, PointerShape, PromptId, Scale,
    ScrollInput, TerminalWindow, apply,
};
use crabitty_render_gl::GlBackend;
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

use super::app::App;
use super::chrome::{self, WindowState};
use super::input::{self, RawKey};
use super::keys::{KeyTracker, ScrollAccumulator, ScrollUnit};
use super::sys::{self, GlPlatform};
use super::timing::{Ending, MAPPED_GUARD, PRESENT_TIMER, PresentSource, PresentWatch, Stages};
use super::{appearance, close_dialog, ime, menu};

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
    /// Record host requests in [`Shell::events`] and do not hand URIs and
    /// files to other programs (the test only checks the request).
    pub record: bool,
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
    /// The window's child: the terminal area, with the bars that offer
    /// something laid over it (`offer_bar`).
    pub(crate) overlay: gtk4::Overlay,
    im: gtk4::IMMulticontext,
    key_ctl: gtk4::EventControllerKey,
    app: Weak<App>,
    state: RefCell<State>,
    /// The core's id for this window (after `Instance::attach`).
    id: Cell<Option<WindowId>>,
    /// GTK would decorate client-side here: we gave it an empty titlebar
    /// and draw the caption when decorations are on (spec 4.6).
    csd: bool,
    caption: Cell<CaptionMode>,
    /// The pointer press being dispatched (for `begin_move`,
    /// `begin_resize` and the window menu).
    last_press: RefCell<Option<gdk::Event>>,
    /// Where that press was in the area, logical pixels (the start of a
    /// tab drag, `tab_drag`).
    press_at: Cell<(f64, f64)>,
    /// Where the last pointer motion was in the area, logical pixels, as
    /// GTK reported it (smoke tests send the same place again).
    moved_at: Cell<(f64, f64)>,
    /// The area's click gesture (a tab drag takes its press over).
    click: RefCell<Option<gtk4::GestureClick>>,
    /// The close was decided by the core (`Host::close`): no question.
    closing: Cell<bool>,
    /// The open native menu.
    pub(crate) popover: RefCell<Option<gtk4::PopoverMenu>>,
    /// The rows of greyed menu items with a reason (`show_menu_tipped`):
    /// children of `popover`, taken out when the next menu opens.
    menu_tips: RefCell<Vec<gtk4::Widget>>,
    /// The bar of a question the core asked through `Host::show_offer`,
    /// with the question's id.
    offer: RefCell<Option<(PromptId, super::offer_bar::OfferBar)>>,
    /// Translucency and blur as applied (`window.style`, `window.opacity`,
    /// `window.blur`).
    applied: Cell<Option<appearance::Applied>>,
    /// Host requests, for the smoke tests ([`Hooks::record`]).
    pub(crate) events: RefCell<Vec<String>>,
    /// Input that arrived while the core was busy (see [`Shell::input`]).
    deferred: RefCell<Vec<InputEvent>>,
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
    /// The first frame was reported (presented, or given up on by a timer).
    frame_presented: Cell<bool>,
    /// While a first title of placement's is shown: the window's own
    /// title, shown again when placement lets go of the window.
    held_title: RefCell<Option<String>>,
    exit_when: ExitWhen,
    pub(crate) hooks: Hooks,
    pub(crate) outcome: RefCell<Outcome>,
}

impl std::fmt::Debug for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shell")
            .field("id", &self.id.get())
            .finish_non_exhaustive()
    }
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
        app: &Rc<App>,
        term: TerminalWindow,
        size: (i32, i32),
        exit_when: ExitWhen,
        hooks: Hooks,
        stages: Stages,
    ) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .title(crabitty_brand::PRODUCT_NAME)
            .default_width(size.0)
            .default_height(size.1)
            .decorated(term.decorations())
            .build();
        // Spec 4.6: where GTK would draw a client-side header bar, an
        // empty titlebar of ours replaces it (no header bar, no icon-theme
        // lookup for its buttons); the core draws the caption. Set even
        // with decorations off, so turning them on later never brings
        // GTK's header bar back.
        let display = WidgetExt::display(&window);
        let csd = chrome::display_caption_mode(&display, true) == CaptionMode::Drawn;
        if csd {
            // Hidden: GTK gives a hidden titlebar no room and draws nothing
            // for it. A shown one, though empty, gets the minimum height a
            // theme gives every `.titlebar` (GTK's own theme and Breeze:
            // 46 pixels), which showed as a blank strip over the tab strip
            // that neither moved the window nor did anything else.
            let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
            bar.set_visible(false);
            window.set_titlebar(Some(&bar));
        }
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
        // The area fills the overlay; a bar is laid over it without
        // taking part in the window's size.
        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&area));
        window.set_child(Some(&overlay));

        let im = gtk4::IMMulticontext::new();
        let key_ctl = gtk4::EventControllerKey::new();
        // Capture: keys reach us before GtkWindow's focus-navigation
        // bindings (Tab, arrows) would consume them.
        key_ctl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        key_ctl.set_im_context(Some(&im));
        im.set_client_widget(Some(&area));
        window.add_controller(key_ctl.clone());

        let id = term.id();
        let shell = Rc::new(Self {
            window,
            area,
            overlay,
            im,
            key_ctl,
            app: Rc::downgrade(app),
            id: Cell::new(Some(id)),
            csd,
            caption: Cell::new(CaptionMode::System),
            last_press: RefCell::new(None),
            press_at: Cell::new((0.0, 0.0)),
            moved_at: Cell::new((0.0, 0.0)),
            click: RefCell::new(None),
            closing: Cell::new(false),
            popover: RefCell::new(None),
            menu_tips: RefCell::new(Vec::new()),
            offer: RefCell::new(None),
            applied: Cell::new(None),
            events: RefCell::new(Vec::new()),
            deferred: RefCell::new(Vec::new()),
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
            frame_presented: Cell::new(false),
            held_title: RefCell::new(None),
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
        super::tab_drag::accept_drops(&shell);
        shell.connect_window();
        shell.update_caption();
        shell.apply_appearance();
        shell
    }

    /// The process this window belongs to.
    pub(crate) fn app(&self) -> Option<Rc<App>> {
        self.app.upgrade()
    }

    /// The core's id for this window.
    pub(crate) fn window_id(&self) -> Option<WindowId> {
        self.id.get()
    }

    /// Records a host request for the smoke tests.
    pub(crate) fn record(&self, what: impl FnOnce() -> String) {
        if self.hooks.record {
            self.events.borrow_mut().push(what());
        }
    }

    /// Whether this window draws its caption now.
    pub(crate) fn caption_mode(&self) -> CaptionMode {
        self.caption.get()
    }

    /// The height GTK gives to anything of its own above the terminal's
    /// area (a titlebar of the toolkit): the window widget's height less
    /// the area's. Nothing is, wherever the caption is ours or the
    /// system's, so this is 0 (smoke tests).
    pub(crate) fn toolkit_strip(&self) -> i32 {
        self.window.height() - self.area.height()
    }

    /// Tells the core whether it draws the caption: where GTK would use
    /// client-side decorations and decorations are on (spec 4.6).
    fn update_caption(self: &Rc<Self>) {
        let mode = if self.csd && self.window.is_decorated() {
            CaptionMode::Drawn
        } else {
            CaptionMode::System
        };
        self.caption.set(mode);
        if self
            .with_state(|st, host| st.term.set_caption_mode(host, mode))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.update_caption());
        }
    }

    /// `window.style`, `window.opacity` and `window.blur` as the window
    /// shows them: a translucent surface only for a glass window or when
    /// opacity < 1, so the opaque default adds nothing to start-up. The core draws glass only once the window is see-through
    /// here, and goes back to solid on a live change.
    pub(crate) fn apply_appearance(self: &Rc<Self>) {
        let Ok(st) = self.state.try_borrow() else {
            return;
        };
        let look = apply::window_look(&st.term.config().window);
        let drawn_as_glass = st.term.glass();
        drop(st);
        if drawn_as_glass != look.glass
            && self
                .with_state(|st, host| st.term.set_glass(host, look.glass))
                .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.apply_appearance());
            return;
        }
        let want =
            appearance::Applied::wanted(&WidgetExt::display(&self.window), look.opacity, look.blur);
        let before = self.applied.replace(Some(want));
        if before == Some(want) || (before.is_none() && want == appearance::Applied::OPAQUE) {
            return;
        }
        appearance::apply(&self.window, &self.area, want);
    }

    /// A config reload for this window.
    pub(crate) fn config_reloaded(self: &Rc<Self>, ev: ReloadEvent) {
        let ev2 = ev.clone();
        match self.with_state(move |st, host| st.term.config_reloaded(host, ev2)) {
            Some(()) => self.apply_appearance(),
            None => {
                let s = self.clone();
                glib::idle_add_local_once(move || s.config_reloaded(ev));
            }
        }
    }

    /// Shows the window, with the launching program's activation token
    /// when there is one (Wayland `xdg_activation_v1`, X11 startup id),
    /// so the compositor lets it take focus.
    ///
    /// A window that goes to a workspace the desktop can set before it
    /// shows is presented a moment later, once that is set up
    /// ([`placement::before_present`](super::placement::before_present)).
    pub(crate) fn present_with(self: &Rc<Self>, token: Option<&str>) {
        if let Some(t) = token {
            self.window.set_startup_id(t);
        }
        if super::placement::before_present(self) {
            return;
        }
        self.window.present();
    }

    /// Shows `first` as the window's title until [`Shell::release_title`];
    /// titles the terminal sets meanwhile are kept aside, and the last one
    /// is shown then.
    pub(crate) fn hold_title(&self, first: &str) {
        let mut held = self.held_title.borrow_mut();
        if held.is_none() {
            let now = self
                .window
                .title()
                .map(|t| t.to_string())
                .unwrap_or_default();
            *held = Some(now);
        }
        self.window.set_title(Some(first));
    }

    /// The window's own title replaces the one [`Shell::hold_title`] put up.
    pub(crate) fn release_title(&self) {
        let held = self.held_title.borrow_mut().take();
        if let Some(title) = held {
            self.window.set_title(Some(&title));
        }
    }

    /// Marks `window_mapped` (and tells the smoke hook) when this window
    /// is mapped.
    pub(crate) fn mark_mapped_on_map(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.connect_map(move |_| {
            crabitty_core::trace::mark("window_mapped");
            let now = glib::monotonic_time();
            if let Some(s) = weak.upgrade()
                && let Some(app) = s.app()
                && let Some(f) = app.hooks.borrow().on_window_mapped.as_ref()
            {
                f(&s, now);
            }
        });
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

    /// Hands an input event to the core. GTK may emit an event while the
    /// core is in a host call (a popover or dialog appearing makes the
    /// pointer leave the area, or the window lose focus, synchronously);
    /// such an event is delivered from a fresh main-loop turn, in order.
    pub(crate) fn input(self: &Rc<Self>, event: InputEvent) {
        let queued = !self.deferred.borrow().is_empty();
        match self.state.try_borrow_mut() {
            Ok(mut st) if !queued => {
                let mut host = HostRef { shell: self };
                st.term.handle_input(&mut host, event);
            }
            _ => {
                self.deferred.borrow_mut().push(event);
                if !queued {
                    let s = self.clone();
                    glib::idle_add_local_once(move || s.flush_deferred());
                }
            }
        }
    }

    fn flush_deferred(self: &Rc<Self>) {
        let events = std::mem::take(&mut *self.deferred.borrow_mut());
        let mut rest = events.into_iter();
        while let Some(e) = rest.next() {
            let Ok(mut st) = self.state.try_borrow_mut() else {
                // Still busy: keep the order and try again later.
                let mut d = self.deferred.borrow_mut();
                let tail = std::mem::take(&mut *d);
                d.push(e);
                d.extend(rest);
                d.extend(tail);
                let s = self.clone();
                glib::idle_add_local_once(move || s.flush_deferred());
                return;
            };
            let mut host = HostRef { shell: self };
            st.term.handle_input(&mut host, e);
        }
    }

    /// `on_wake`, always: if the state is borrowed (a wake raced a GTK
    /// callback), again from a fresh main-loop turn.
    pub(crate) fn wake_now(self: &Rc<Self>) {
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
        eprintln!("{}: {msg}", crabitty_brand::BINARY_NAME);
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
                    crabitty_core::trace::set_info("gpu_renderer", format!("{renderer} [{api}]"));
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
                    crabitty_core::trace::mark_once("window_realized");
                    // A software rasteriser: the window stops asking for
                    // blur, which GTK would draw itself in every frame.
                    if appearance::note_gl_renderer(&renderer) {
                        s.apply_appearance();
                    }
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
                use crabitty_core::render::Backend as _;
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
    /// first tick after the give-up is used and labelled `swap`.
    ///
    /// A desktop that does not draw the window (a rule put it on a
    /// workspace nobody looks at) sends no frame callback, so the clock may
    /// never tick: a timer armed with the watch ends it then, labelled
    /// `timer`. Whichever comes first ends the watch, once.
    fn watch_presentation(self: &Rc<Self>, counter: i64, what: Presented) {
        let watch = Rc::new(PresentWatch::default());
        let started = Instant::now();
        let weak = Rc::downgrade(self);
        let ticked = watch.clone();
        self.area.add_tick_callback(move |_, clock| {
            let Some(s) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ticked.ended() {
                return glib::ControlFlow::Break;
            }
            let timings = clock.timings(counter);
            let complete = timings.as_ref().is_some_and(|t| t.is_complete());
            let Some(ending) = ticked.tick(started.elapsed(), complete) else {
                return glib::ControlFlow::Continue;
            };
            // GDK frame times are g_get_monotonic_time (CLOCK_MONOTONIC,
            // microseconds), the trace clock of ADR 0117.
            let now_us = glib::monotonic_time();
            let (at_us, source) = match timings.map(|t| t.presentation_time()) {
                Some(p) if ending == Ending::Complete && p > 0 && p <= now_us => {
                    (p, PresentSource::Feedback)
                }
                _ => (now_us, PresentSource::Swap),
            };
            s.presented(what, at_us, source);
            glib::ControlFlow::Break
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(PRESENT_TIMER, move || {
            if watch.timer().is_some()
                && let Some(s) = weak.upgrade()
            {
                s.presented(what, glib::monotonic_time(), PresentSource::Timer);
            }
        });
    }

    /// The window was mapped: when it has not reported its first frame
    /// [`MAPPED_GUARD`] later, it reports it all the same, so that a window
    /// the desktop never asks to draw still starts the process's services.
    fn guard_first_frame(self: &Rc<Self>) {
        if self.frame_presented.get() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(MAPPED_GUARD, move || {
            if let Some(s) = weak.upgrade()
                && !s.frame_presented.get()
                && s.window.is_mapped()
            {
                s.presented(
                    Presented::Frame,
                    glib::monotonic_time(),
                    PresentSource::Timer,
                );
            }
        });
    }

    /// A first presentation was seen (or given up on, for `Timer`) at
    /// `at_us` on GLib's monotonic clock. The first frame is reported once
    /// per window, whichever way it came.
    fn presented(self: &Rc<Self>, what: Presented, at_us: i64, source: PresentSource) {
        if what == Presented::Frame && self.frame_presented.replace(true) {
            return;
        }
        let s = self;
        let now = Instant::now();
        let now_us = glib::monotonic_time();
        let back = Duration::from_micros(u64::try_from(now_us - at_us).unwrap_or(0));
        let at = now.checked_sub(back).unwrap_or(now);
        let at_ns = u64::try_from(at_us).unwrap_or(0).saturating_mul(1000);
        let wayland = WidgetExt::display(&s.window)
            .type_()
            .name()
            .contains("Wayland");
        let source_name = source.trace_name(wayland);
        match what {
            Presented::Frame => {
                s.outcome.borrow_mut().stages.first_frame_presented = Some((at, source));
                crabitty_core::trace::mark_at("first_frame_presented", at_ns, source_name);
                if let Some(app) = s.app() {
                    app.first_frame_presented(s);
                }
                // The plugin host may start now (plugins spec 4.1); the
                // core asks the factory the GUI binary installed, and
                // only with `plugins.enabled`. A busy terminal leaves
                // it to the next wake.
                s.with_term(|t, h| t.first_frame_presented(h));
                if let Some(f) = s.hooks.on_presented.as_ref() {
                    f(s);
                }
                if s.exit_when == ExitWhen::FirstFrame {
                    s.milestone_reached();
                }
                // Without output for a second, set the icon anyway.
                let weak = Rc::downgrade(s);
                glib::timeout_add_local_once(Duration::from_secs(1), move || {
                    if let Some(s) = weak.upgrade() {
                        s.set_icon_once();
                    }
                });
            }
            Presented::Content => {
                s.outcome.borrow_mut().stages.first_content_presented = Some((at, source));
                crabitty_core::trace::mark_at("first_content_presented", at_ns, source_name);
                // The startup trace ends here (spec 12, ADR 0117).
                crabitty_core::trace::finish();
                if s.exit_when == ExitWhen::FirstContent {
                    s.milestone_reached();
                }
                let weak = Rc::downgrade(s);
                glib::idle_add_local_once(move || {
                    if let Some(s) = weak.upgrade() {
                        s.set_icon_once();
                    }
                });
            }
        }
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
            .connect_key_pressed(move |ctl, keyval, _code, _state| {
                let Some(s) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                // Escape while a tab is dragged cancels the drag
                // (`tab_drag`), where the keyboard is still ours then.
                if keyval == gdk::Key::Escape && super::tab_drag::escape(&s) {
                    return glib::Propagation::Stop;
                }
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
            *s.last_press.borrow_mut() = g.current_event();
            s.press_at.set((x, y));
            s.mouse(g, n, x, y, true);
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |g, n, x, y| {
            if let Some(s) = weak.upgrade() {
                s.mouse(g, n, x, y, false);
            }
        });
        self.area.add_controller(click.clone());
        *self.click.borrow_mut() = Some(click);

        let motion = gtk4::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |c, x, y| {
            let Some(s) = weak.upgrade() else { return };
            s.pointer_moved(x, y, input::pointer_mods(c.current_event_state()));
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

    /// The pointer moved to (`x`, `y`), logical pixels of the area, as
    /// GTK's motion controller reports it: remembered (the wheel's place)
    /// and handed to the core in physical pixels. The smoke tests call it
    /// too, where the display has no pointer (headless cage).
    pub(crate) fn pointer_moved(self: &Rc<Self>, x: f64, y: f64, mods: Modifiers) {
        let k = self.scale.get();
        self.moved_at.set((x, y));
        if let Ok(mut st) = self.state.try_borrow_mut() {
            st.pointer = (x * k, y * k);
        }
        self.input(InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Motion,
            x: x * k,
            y: y * k,
            mods,
            clicks: 0,
        }));
    }

    /// The last pointer motion again, at the very same place (smoke tests:
    /// a motion event that is not a move, as a toolkit may send one).
    pub(crate) fn pointer_again(self: &Rc<Self>) {
        let (x, y) = self.moved_at.get();
        self.pointer_moved(x, y, Modifiers::NONE);
    }

    /// The scale from the area's logical pixels to the core's physical
    /// ones (smoke tests).
    pub(crate) fn pointer_scale(&self) -> f64 {
        self.scale.get()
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
                if let Some(app) = s.app() {
                    app.focused(&s);
                }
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
            let Some(s) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            // The user closed the window (title bar, Alt+F4, window
            // menu): the core may ask first (spec 3.5). A close the core
            // decided itself (`Host::close`) is not asked about again.
            if !s.closing.get() {
                let may = s.with_state(|st, host| st.term.close_requested(host));
                if may == Some(false) {
                    return glib::Propagation::Stop;
                }
            }
            s.with_state(|st, _| st.term.shutdown());
            for timer in [&s.wake_timer, &s.redraw_timer] {
                if let Some((_, id)) = timer.borrow_mut().take() {
                    id.remove();
                }
            }
            if let Some(p) = s.popover.borrow_mut().take() {
                p.unparent();
            }
            if let Some((_, bar)) = s.offer.borrow_mut().take() {
                bar.dismiss();
            }
            if let Some(app) = s.app() {
                app.window_closed(&s);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.window.connect_maximized_notify(move |_| {
            if let Some(s) = weak.upgrade() {
                s.window_state_changed();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_fullscreened_notify(move |_| {
            if let Some(s) = weak.upgrade() {
                s.window_state_changed();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_map(move |_| {
            if let Some(s) = weak.upgrade() {
                s.area.grab_focus();
                s.guard_first_frame();
            }
        });
        super::placement::watch(self);
    }

    /// Maximised or full screen changed: the core redraws the caption.
    fn window_state_changed(self: &Rc<Self>) {
        let state = self
            .toplevel()
            .map(|t| WindowState::of(t.state()))
            .unwrap_or(WindowState {
                maximized: self.window.is_maximized(),
                fullscreen: self.window.is_fullscreen(),
            });
        let done = self.with_state(|st, host| {
            st.term.set_maximized(host, state.maximized);
            st.term.set_fullscreen(host, state.fullscreen);
        });
        if done.is_none() {
            let s = self.clone();
            glib::idle_add_local_once(move || s.window_state_changed());
        }
    }

    /// The toplevel surface, once realized.
    fn toplevel(&self) -> Option<gdk::Toplevel> {
        self.window.surface().and_downcast::<gdk::Toplevel>()
    }

    /// The press being dispatched: device, button, surface position and
    /// time, for compositor-driven moves and resizes.
    fn press(&self) -> Option<(gdk::Device, i32, f64, f64, u32)> {
        let ev = self.last_press.borrow().clone()?;
        let device = ev.device()?;
        let button = ev
            .downcast_ref::<gdk::ButtonEvent>()
            .map_or(1, |b| b.button() as i32);
        let (x, y) = ev.position()?;
        Some((device, button, x, y, ev.time()))
    }

    /// The device of the press under way and where it was in the area,
    /// logical pixels: where a tab drag starts (`tab_drag::begin`).
    pub(crate) fn drag_start(&self) -> Option<(gdk::Device, (f64, f64))> {
        let ev = self.last_press.borrow().clone()?;
        Some((ev.device()?, self.press_at.get()))
    }

    /// The click gesture lets go of the press under way (a drag took it).
    pub(crate) fn reset_click(&self) {
        if let Some(c) = self.click.borrow().as_ref() {
            c.reset();
        }
    }

    /// Surface pixels per logical pixel now.
    pub(crate) fn scale_now(&self) -> f64 {
        self.scale.get()
    }

    /// A menu entry was chosen.
    pub(crate) fn menu_chosen(self: &Rc<Self>, action: crabitty_config::ActionRef) {
        self.record(|| format!("menu_selected {}", action.id()));
        let a2 = action.clone();
        if self
            .with_state(move |st, host| st.term.menu_selected(host, &a2))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.menu_chosen(action));
        }
    }

    /// A confirmation was answered.
    fn prompt_answered(self: &Rc<Self>, id: PromptId, yes: bool) {
        self.record(|| format!("answer_prompt {yes}"));
        if self
            .with_state(|st, host| st.term.answer_prompt(host, id, yes))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.prompt_answered(id, yes));
        }
    }

    /// The confirmation of Close all was answered.
    fn close_all_answered(self: &Rc<Self>, id: PromptId, yes: bool) {
        self.record(|| format!("answer_close_all {yes}"));
        if self
            .with_state(|st, host| st.term.answer_close_all(host, id, yes))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.close_all_answered(id, yes));
        }
    }

    /// The question before closing was answered.
    fn close_answered(self: &Rc<Self>, id: PromptId, answer: crabitty_core::CloseAnswer) {
        self.record(|| {
            format!(
                "answer_close {:?} remember={}",
                answer.choice, answer.remember
            )
        });
        if self
            .with_state(|st, host| st.term.answer_close(host, id, answer.clone()))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.close_answered(id, answer));
        }
    }

    /// A file was chosen (or the dialog was dismissed).
    fn file_chosen(self: &Rc<Self>, token: ClipboardToken, path: Option<std::path::PathBuf>) {
        let p2 = path.clone();
        if self
            .with_state(move |st, host| st.term.file_picked(host, token, p2))
            .is_none()
        {
            let s = self.clone();
            glib::idle_add_local_once(move || s.file_chosen(token, path));
        }
    }

    /// Surface pixels (the core's coordinates) to the area's logical
    /// pixels.
    fn logical(&self, x: f64, y: f64) -> (i32, i32) {
        let k = self.scale.get().max(f64::MIN_POSITIVE);
        ((x / k).round() as i32, (y / k).round() as i32)
    }

    /// The window's popover menu: made on the first menu (never before
    /// the first frame) and kept for the window's lifetime; each menu
    /// replaces its model and actions.
    ///
    /// Note: on X11 without a window manager (Xvfb), GTK 4.24 logs
    /// `gdk_frame_timings_submitted() called on submitted frame` the first
    /// time any popover is shown; a ten-line GTK program with a
    /// `GtkPopoverMenu` and no code of ours does the same, so the smoke
    /// tests accept exactly that line on X11.
    fn ensure_popover(self: &Rc<Self>) -> gtk4::PopoverMenu {
        if let Some(p) = self.popover.borrow().clone() {
            return p;
        }
        let p = gtk4::PopoverMenu::from_model(None::<&gio::MenuModel>);
        p.set_parent(&self.area);
        p.add_css_class(super::window_style::MENU_CLASS);
        p.set_has_arrow(false);
        p.set_position(gtk4::PositionType::Bottom);
        p.set_halign(gtk4::Align::Start);
        let weak = Rc::downgrade(self);
        p.connect_closed(move |_| {
            if let Some(s) = weak.upgrade() {
                s.area.grab_focus();
            }
        });
        *self.popover.borrow_mut() = Some(p.clone());
        p
    }

    /// Shows a popover menu at a surface point (spec 4.4: `GtkPopoverMenu`).
    fn popup_menu(self: &Rc<Self>, items: &[MenuItem], x: f64, y: f64) {
        self.popup_menu_tipped(items, &[], x, y);
    }

    /// [`popup_menu`](Self::popup_menu) where a greyed item with a reason
    /// in `tips` is a row of its own that shows the reason as its tooltip
    /// (a menu item of GTK's has no tooltip).
    fn popup_menu_tipped(
        self: &Rc<Self>,
        items: &[MenuItem],
        tips: &[Option<String>],
        x: f64,
        y: f64,
    ) {
        let weak = Rc::downgrade(self);
        let (model, group, rows) = menu::build_tipped(items, tips, move |action| {
            if let Some(s) = weak.upgrade() {
                // From a fresh turn: the popover is closing.
                glib::idle_add_local_once(move || s.menu_chosen(action));
            }
        });
        let pop = self.ensure_popover();
        // The menu is drawn with our windows' style sheet, installed by
        // the first menu or window that opens.
        if let Some(app) = self.app() {
            super::window_style::ensure_for(&app);
        }
        pop.popdown();
        for old in self.menu_tips.borrow_mut().drain(..) {
            let _ = pop.remove_child(&old);
        }
        // The model names the rows' places: it is set before they are
        // added.
        pop.set_menu_model(Some(&model));
        for row in rows {
            let w = menu::tipped_row(&row);
            if pop.add_child(&w, &row.id) {
                self.menu_tips.borrow_mut().push(w);
            }
        }
        pop.insert_action_group(menu::GROUP, Some(&group));
        let (lx, ly) = self.logical(x, y);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(lx, ly, 1, 1)));
        pop.popup();
    }

    /// Takes down a window that was built and never shown (closing does
    /// nothing to a window the toolkit never realized): its panes end and
    /// the process forgets it.
    pub(crate) fn discard(self: &Rc<Self>) {
        self.closing.set(true);
        self.with_state(|st, _| st.term.shutdown());
        for timer in [&self.wake_timer, &self.redraw_timer] {
            if let Some((_, id)) = timer.borrow_mut().take() {
                id.remove();
            }
        }
        if let Some(p) = self.popover.borrow_mut().take() {
            p.unparent();
        }
        if let Some((_, bar)) = self.offer.borrow_mut().take() {
            bar.dismiss();
        }
        if let Some(app) = self.app() {
            app.window_closed(self);
        }
        self.window.destroy();
    }

    /// Shows the bar of the core's question `id` (`Host::show_offer`). A
    /// bar of an earlier question goes, answered with no button.
    fn show_offer(self: &Rc<Self>, id: PromptId, lines: &[String], buttons: &[String]) {
        let Some(app) = self.app() else {
            self.with_state(|st, host| st.term.offer_answered(host, id, None));
            return;
        };
        if let Some((old, bar)) = self.offer.borrow_mut().take() {
            bar.dismiss();
            if old != id {
                self.with_state(|st, host| st.term.offer_answered(host, old, None));
            }
        }
        let acts: Vec<(&str, super::offer_bar::Act)> = buttons
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let act: super::offer_bar::Act =
                    Rc::new(move |_app: &Rc<App>, shell: Option<Rc<Shell>>| {
                        let Some(shell) = shell else { return };
                        let ours = shell
                            .offer
                            .borrow()
                            .as_ref()
                            .is_some_and(|(shown, _)| *shown == id);
                        if !ours {
                            return;
                        }
                        if let Some((_, bar)) = shell.offer.borrow_mut().take() {
                            bar.dismiss();
                        }
                        shell.with_state(|st, host| st.term.offer_answered(host, id, Some(i)));
                    });
                (text.as_str(), act)
            })
            .collect();
        let bar = super::offer_bar::OfferBar::show(&app, self, lines, acts);
        *self.offer.borrow_mut() = Some((id, bar));
    }

    /// Closes the window from a fresh main-loop turn.
    /// Closes this window on the program's own account because nothing
    /// was done in it, from a fresh main-loop turn: no question, and a
    /// session that came with the window ends with it.
    pub(crate) fn close_unused_later(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(s) = weak.upgrade()
                && s.with_term(|t, host| t.close_unused(host)).is_none()
            {
                // The window was busy in a host call: once more, later.
                s.close_unused_later();
            }
        });
    }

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
            crabitty_brand::PRODUCT_NAME
        } else {
            title
        };
        // A first title of placement's is up: this one waits its turn.
        if let Some(held) = self.shell.held_title.borrow_mut().as_mut() {
            title.clone_into(held);
            return;
        }
        self.shell.window.set_title(Some(title));
    }

    fn set_tooltip(&mut self, text: Option<&str>) {
        // Program-set titles are plain text, never markup.
        self.shell.area.set_tooltip_text(text);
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
            || crabitty_brand::PRODUCT_NAME.to_owned(),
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
        // CSS cursor names are GTK's cursor names (`none` hides it).
        self.shell.area.set_cursor_from_name(Some(shape.css_name()));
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
        // The caption mode follows (the core is busy now).
        let s = self.shell.clone();
        glib::idle_add_local_once(move || s.update_caption());
    }

    /// The program ended and `shell.on_exit` says close. With
    /// `--exit-after`, the window stays until the milestone was presented
    /// (at most [`EXIT_AFTER_GRACE`]), so a program that prints and exits
    /// at once still gives a complete startup trace.
    fn close(&mut self, status: Option<ExitStatus>) {
        let shell = self.shell;
        shell.closing.set(true);
        shell.record(|| "close".into());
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

    // ------------------------------------------------------------ Phase 3

    fn show_notification(&mut self, n: &crabitty_core::notify::DesktopNotification) {
        self.shell.record(|| format!("notification {:?}", n.title));
        if let Some(app) = self.shell.app() {
            app.show_notification(n);
        }
    }

    /// `AlertDialog` (spec 4.4), non-blocking: the answer arrives later
    /// through `answer_prompt`. Message and detail are plain text in GTK.
    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        let shell = self.shell.clone();
        shell.record(|| format!("confirm {:?}", request.title));
        let dialog = gtk4::AlertDialog::builder()
            .modal(true)
            .message(request.title.as_str())
            .detail(request.detail.as_str())
            .buttons(["Cancel", request.accept.as_str()])
            .cancel_button(0)
            // A destructive answer is never the default (Enter cancels).
            .default_button(if request.destructive { 0 } else { 1 })
            .build();
        let weak = Rc::downgrade(&shell);
        dialog.choose(Some(&shell.window), None::<&gio::Cancellable>, move |res| {
            if let Some(s) = weak.upgrade() {
                s.prompt_answered(id, res == Ok(1));
            }
        });
        true
    }

    /// The question before the window closes (`close_dialog`). Shown from
    /// a fresh turn; the answer arrives later through `answer_close`.
    fn ask_close(&mut self, id: PromptId, prompt: &crabitty_core::ClosePrompt) -> bool {
        self.shell
            .record(|| format!("ask_close {:?}", prompt.title));
        let (weak, prompt) = (Rc::downgrade(self.shell), prompt.clone());
        glib::idle_add_local_once(move || {
            let Some(s) = weak.upgrade() else { return };
            let weak = Rc::downgrade(&s);
            close_dialog::show_for(
                &s.window,
                id,
                &prompt,
                Box::new(move |answer| {
                    if let Some(s) = weak.upgrade() {
                        s.close_answered(id, answer);
                    }
                }),
            );
        });
        true
    }

    /// The list of other sessions arrived: into the open question. From
    /// a fresh turn, after the one that shows the question.
    fn update_close(&mut self, id: PromptId, prompt: &crabitty_core::ClosePrompt) {
        let (weak, prompt) = (Rc::downgrade(self.shell), prompt.clone());
        glib::idle_add_local_once(move || {
            if let Some(s) = weak.upgrade() {
                close_dialog::update(&s.window, id, &prompt);
            }
        });
    }

    /// The confirmation of Close all (`close_dialog::show_all`).
    fn ask_close_all(&mut self, id: PromptId, prompt: &crabitty_core::CloseAllPrompt) -> bool {
        self.shell
            .record(|| format!("ask_close_all {:?}", prompt.title));
        let (weak, prompt) = (Rc::downgrade(self.shell), prompt.clone());
        glib::idle_add_local_once(move || {
            let Some(s) = weak.upgrade() else { return };
            let weak = Rc::downgrade(&s);
            close_dialog::show_all(
                &s.window,
                id,
                &prompt,
                Box::new(move |yes| {
                    if let Some(s) = weak.upgrade() {
                        s.close_all_answered(id, yes);
                    }
                }),
            );
        });
        true
    }

    fn update_close_all(&mut self, id: PromptId, prompt: &crabitty_core::CloseAllPrompt) {
        let (weak, prompt) = (Rc::downgrade(self.shell), prompt.clone());
        glib::idle_add_local_once(move || {
            if let Some(s) = weak.upgrade() {
                close_dialog::update_all(&s.window, id, &prompt);
            }
        });
    }

    /// After Close all: every window of the process closes as it says.
    fn close_all_windows(&mut self) -> bool {
        self.shell.record(|| "close_all_windows".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.close_all_for_end_all();
            }
        });
        true
    }

    /// `quit`: the process asks once for all its windows.
    fn quit(&mut self) -> bool {
        self.shell.record(|| "quit".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.quit_requested(&s);
            }
        });
        true
    }

    /// Spec 14.2: `UriLauncher` (portal-aware; never through a shell).
    fn open_uri(&mut self, uri: &str) {
        let shell = self.shell;
        shell.record(|| format!("open_uri {uri}"));
        if shell.hooks.record {
            return;
        }
        gtk4::UriLauncher::new(uri).launch(Some(&shell.window), None::<&gio::Cancellable>, |res| {
            if let Err(e) = res {
                eprintln!("{}: cannot open the link: {e}", crabitty_brand::BINARY_NAME);
            }
        });
    }

    /// Spec 14.2: a local `file:` target is shown in the file manager,
    /// never opened or run (`FileLauncher::open_containing_folder`, which
    /// uses the portal or the file manager's D-Bus interface).
    fn reveal_path(&mut self, path: &std::path::Path) {
        let shell = self.shell;
        shell.record(|| format!("reveal_path {}", path.display()));
        if shell.hooks.record {
            return;
        }
        let file = gio::File::for_path(path);
        gtk4::FileLauncher::new(Some(&file)).open_containing_folder(
            Some(&shell.window),
            None::<&gio::Cancellable>,
            |res| {
                if let Err(e) = res {
                    eprintln!("{}: cannot show the file: {e}", crabitty_brand::BINARY_NAME);
                }
            },
        );
    }

    /// `open_config_file`: the system's handler for the file.
    fn open_file(&mut self, path: &std::path::Path) -> bool {
        let shell = self.shell;
        shell.record(|| format!("open_file {}", path.display()));
        if shell.hooks.record {
            return true;
        }
        let file = gio::File::for_path(path);
        gtk4::FileLauncher::new(Some(&file)).launch(
            Some(&shell.window),
            None::<&gio::Cancellable>,
            |res| {
                if let Err(e) = res {
                    eprintln!("{}: cannot open the file: {e}", crabitty_brand::BINARY_NAME);
                }
            },
        );
        true
    }

    fn pick_file(&mut self, token: ClipboardToken, purpose: FilePurpose) {
        let shell = self.shell.clone();
        shell.record(|| format!("pick_file {purpose:?}"));
        let title = match purpose {
            FilePurpose::ImportTheme => "Import Colour Scheme",
        };
        let dialog = gtk4::FileDialog::builder().title(title).modal(true).build();
        let weak = Rc::downgrade(&shell);
        dialog.open(Some(&shell.window), None::<&gio::Cancellable>, move |res| {
            let path = res.ok().and_then(|f| f.path());
            if let Some(s) = weak.upgrade() {
                s.file_chosen(token, path);
            }
        });
    }

    fn chrome_changed(&mut self) {
        self.shell.area.queue_render();
    }

    /// Spec 4.4: `gdk_toplevel_begin_move` from the press on the strip.
    fn begin_move(&mut self) {
        let shell = self.shell;
        shell.record(|| "begin_move".into());
        if let (Some(t), Some((device, button, x, y, time))) = (shell.toplevel(), shell.press()) {
            t.begin_move(&device, button, x, y, time);
        }
    }

    fn begin_resize(&mut self, edge: Edge) {
        let shell = self.shell;
        shell.record(|| format!("begin_resize {edge:?}"));
        if let (Some(t), Some((device, button, x, y, time))) = (shell.toplevel(), shell.press()) {
            t.begin_resize(
                chrome::surface_edge(edge),
                Some(&device),
                button,
                x,
                y,
                time,
            );
        }
    }

    fn minimize(&mut self) {
        self.shell.record(|| "minimize".into());
        self.shell.window.minimize();
    }

    fn toggle_maximize(&mut self) {
        let w = &self.shell.window;
        self.shell
            .record(|| format!("toggle_maximize from={}", w.is_maximized()));
        if w.is_maximized() {
            w.unmaximize();
        } else {
            w.maximize();
        }
    }

    fn toggle_fullscreen(&mut self) {
        let w = &self.shell.window;
        self.shell
            .record(|| format!("toggle_fullscreen from={}", w.is_fullscreen()));
        if w.is_fullscreen() {
            w.unfullscreen();
        } else {
            w.fullscreen();
        }
    }

    fn show_window_menu(&mut self, x: f64, y: f64) {
        let shell = self.shell;
        shell.record(|| format!("show_window_menu {x:.0},{y:.0}"));
        let ev = shell.last_press.borrow().clone();
        if let (Some(t), Some(ev)) = (shell.toplevel(), ev) {
            t.show_window_menu(ev);
        }
    }

    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        self.shell.record(|| {
            let labels: Vec<&str> = items
                .iter()
                .filter_map(|i| match i {
                    MenuItem::Action { label, .. } => Some(label.as_str()),
                    MenuItem::Separator => None,
                })
                .collect();
            format!("show_menu {}", labels.join("|"))
        });
        let (s, items) = (self.shell.clone(), items.to_vec());
        glib::idle_add_local_once(move || s.popup_menu(&items, x, y));
    }

    /// The same, a greyed item with a reason drawn as a row of ours that
    /// shows the reason as its tooltip (`menu::tipped_row`).
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        // The labels as `show_menu` records them, then the reasons.
        self.shell.record(|| {
            let labels: Vec<&str> = items
                .iter()
                .filter_map(|i| match i {
                    MenuItem::Action { label, .. } => Some(label.as_str()),
                    MenuItem::Separator => None,
                })
                .collect();
            format!("show_menu {}", labels.join("|"))
        });
        self.shell.record(|| {
            let shown: Vec<&str> = tips.iter().flatten().map(String::as_str).collect();
            format!("show_menu_tipped {}", shown.join("|"))
        });
        let (s, items, tips) = (self.shell.clone(), items.to_vec(), tips.to_vec());
        glib::idle_add_local_once(move || s.popup_menu_tipped(&items, &tips, x, y));
    }

    fn open_settings(&mut self) {
        self.shell.record(|| "open_settings".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.open_settings(&s);
            }
        });
    }

    fn colors_shown(&mut self, colors: &crabitty_config::model::Colors, look: apply::WindowLook) {
        // Nothing unless one of our other windows has been opened.
        super::window_style::changed(colors, look);
    }

    fn open_theme_chooser(&mut self) -> bool {
        self.shell.record(|| "open_theme_chooser".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.open_theme_chooser();
            }
        });
        true
    }

    fn plugin_window_call(
        &mut self,
        plugin: &str,
        token: u64,
        call: crabitty_core::plugins::windows::WindowCall,
    ) -> bool {
        self.shell.record(|| "plugin_window_call".into());
        super::plugin_windows::call(self.shell, plugin, token, call)
    }

    fn restore_windows(&mut self) {
        self.shell.record(|| "restore_windows".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                super::restore::requested(&app);
            }
        });
    }

    fn show_about(&mut self) {
        self.shell.record(|| "show_about".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.show_about(&s);
            }
        });
    }

    /// From a fresh main-loop turn: the window may get focus at once,
    /// which the core hears of.
    fn present_window(&mut self, activation_token: Option<&str>) {
        self.shell.record(|| "present_window".into());
        let (s, token) = (self.shell.clone(), activation_token.map(str::to_owned));
        glib::idle_add_local_once(move || s.present_with(token.as_deref()));
    }

    /// A token from the display's launch context, asked for now, while
    /// the person's key press or click in this window is the latest one:
    /// on Wayland an `xdg_activation_v1` token for this surface and that
    /// input, on X11 a startup id ending in `_TIME` and the time of that
    /// input. The other window shows itself with it
    /// ([`present_with`](Shell::present_with)). `None` when the display
    /// gives none (a compositor without the activation protocol).
    fn grant_activation(&mut self) -> Option<String> {
        self.shell.record(|| "grant_activation".into());
        let display = WidgetExt::display(&self.shell.window);
        let context = display.app_launch_context();
        // GLib before 2.82 wants an application for the id; the program
        // itself is the one to name (nothing is started with it).
        let info = gio::AppInfo::create_from_commandline(
            crabitty_brand::BINARY_NAME,
            Some(crabitty_brand::PRODUCT_NAME),
            gio::AppInfoCreateFlags::NONE,
        )
        .ok();
        let id = context.startup_notify_id(info.as_ref(), &[])?;
        let id = id.to_string();
        // Only what a token may hold travels to another process.
        (!id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic()))
            .then_some(id)
    }

    /// The bar over the terminal (`offer_bar`), from a fresh main-loop
    /// turn; a button answers through `offer_answered` and takes the bar
    /// away.
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        if self.shell.app().is_none() || buttons.is_empty() {
            return false;
        }
        self.shell
            .record(|| format!("show_offer {}", buttons.join("|")));
        let (s, lines, buttons) = (self.shell.clone(), lines.to_vec(), buttons.to_vec());
        glib::idle_add_local_once(move || s.show_offer(id, &lines, &buttons));
        true
    }

    /// Takes the bar of question `id` away, from a fresh main-loop turn
    /// (after the turn that shows it); no answer is given for it.
    fn hide_offer(&mut self, id: PromptId) {
        self.shell.record(|| "hide_offer".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            let ours = s
                .offer
                .borrow()
                .as_ref()
                .is_some_and(|(shown, _)| *shown == id);
            if ours && let Some((_, bar)) = s.offer.borrow_mut().take() {
                bar.dismiss();
            }
        });
    }

    fn request_window(&mut self, request: WindowRequest) {
        self.shell.record(|| "request_window".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app()
                && let Err(e) = app.open_window(&request)
            {
                eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME);
            }
        });
    }

    /// The `new_window` action: as [`request_window`](Self::request_window),
    /// and a window with no command and no session the person asked for
    /// may be offered a project's layout file.
    fn request_new_window(&mut self, request: WindowRequest) {
        self.shell.record(|| "request_window".into());
        let s = self.shell.clone();
        glib::idle_add_local_once(move || {
            let Some(app) = s.app() else { return };
            match app.open_window(&request) {
                Ok(shell) if super::project::offered_for(&request) => {
                    super::project::mark(&app, &shell);
                }
                Ok(_) => {}
                Err(e) => eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME),
            }
        });
    }

    // ------------------------------------------------------------ Phase 4

    /// A plugin panel: a GTK window of the process built from the model
    /// (`plugin_panel`), from a fresh main-loop turn.
    fn show_plugin_panel(&mut self, panel: &crabitty_core::plugins::PanelModel) -> bool {
        self.shell
            .record(|| format!("show_plugin_panel {} {}", panel.plugin, panel.panel));
        let (s, model) = (self.shell.clone(), panel.clone());
        glib::idle_add_local_once(move || {
            if let Some(app) = s.app() {
                app.show_plugin_panel(&model);
            }
        });
        true
    }

    /// Plugins' views open as tabs of the window, drawn by the core.
    fn view_tabs(&self) -> bool {
        true
    }

    fn close_plugin_panel(&mut self, plugin: &str, panel: &str) {
        if let Some(app) = self.shell.app() {
            super::plugin_panel::close(&app, plugin, panel);
        }
    }

    /// `GtkFileDialog` titled with the plugin's attribution
    /// (`plugin_dialogs::choose_file`).
    fn choose_plugin_file(&mut self, plugin: &str, prompt: u64, save: bool, title: &str) -> bool {
        self.choose_plugin_file_named(plugin, prompt, save, title, None)
    }

    /// The same, the save dialog starting with the plugin's suggested
    /// file name.
    fn choose_plugin_file_named(
        &mut self,
        plugin: &str,
        prompt: u64,
        save: bool,
        title: &str,
        suggested: Option<&str>,
    ) -> bool {
        let Some(app) = self.shell.app() else {
            return false;
        };
        let suggested = suggested.map(str::to_owned);
        self.shell
            .record(|| format!("choose_plugin_file {plugin} save={save}"));
        let (window, plugin, title) = (
            self.shell.window.clone(),
            plugin.to_owned(),
            title.to_owned(),
        );
        glib::idle_add_local_once(move || {
            let who = super::plugin_panel::who(&app, &plugin).line();
            let sink = app.plugin_sink();
            super::plugin_dialogs::choose_file(
                &window,
                &plugin,
                &who,
                prompt,
                (save, suggested.as_deref()),
                &title,
                sink,
            );
        });
        true
    }

    /// GTK's drag and drop from the press under way (`tab_drag`).
    fn begin_tab_drag(&mut self, drag: &crabitty_core::TabDrag) -> bool {
        super::tab_drag::begin(self.shell, drag)
    }

    /// The tab goes to the window `window` of this process, now: that
    /// window's state is a cell of its own, free unless that window is in
    /// a callback of its own (then the tab comes back and the core puts it
    /// where it was and says why).
    fn move_tab_to_window(
        &mut self,
        window: WindowId,
        tab: DetachedTab,
    ) -> Result<(), DetachedTab> {
        self.shell.record(|| "move_tab_to_window".into());
        let Some(target) = self.shell.app().and_then(|a| a.shell_of(window)) else {
            return Err(tab);
        };
        if Rc::ptr_eq(&target, self.shell) {
            return Err(tab);
        }
        let Ok(mut st) = target.state.try_borrow_mut() else {
            return Err(tab);
        };
        let mut host = HostRef { shell: &target };
        st.term.adopt_tab(&mut host, tab)
    }

    fn move_tab_to_new_window(&mut self, tab: DetachedTab) -> Result<(), DetachedTab> {
        let Some(app) = self.shell.app() else {
            return Err(tab);
        };
        self.shell.record(|| "move_tab_to_new_window".into());
        glib::idle_add_local_once(move || {
            if let Err(e) = app.window_from_tab(tab) {
                eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME);
            }
        });
        Ok(())
    }

    /// The process's one help window (`help.rs`), from a fresh main-loop
    /// turn.
    fn open_help(&mut self, page: Option<&str>) -> bool {
        let Some(app) = self.shell.app() else {
            return false;
        };
        self.shell.record(|| format!("open_help {page:?}"));
        let page = page.map(str::to_owned);
        glib::idle_add_local_once(move || super::help::open(&app, page.as_deref()));
        true
    }
}
