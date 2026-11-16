//! The process: every window, the per-process services and the
//! single-instance server (daily-driver spec 3.1, 10, 11).
//!
//! One [`App`] lives on the UI thread. It owns the core's
//! [`Instance`] (window registry, config watcher and reload fan-out,
//! notification limiter), one [`Shell`] per native window, the IPC
//! server, the notification sink and the lazily built settings and About
//! windows. All panes of all windows share one [`GlibWaker`]; its handler
//! runs [`App::on_wake`], which gives every window its `on_wake`, hands
//! config reloads to every window, and answers queued IPC requests.
//!
//! After the first window's first frame is presented (never before, spec
//! 19.1): the config watcher starts, the IPC listener starts accepting
//! (`ipc_listening`), and the settings portal is asked for the colour
//! scheme. The last window closing ends the main loop.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{gdk, glib};
use hermitty_config::model::{InstanceMode, InstanceOpen};
use hermitty_core::instance::{Instance, WindowRequest};
use hermitty_core::notify::{DesktopNotification, NotificationId};
use hermitty_core::render::{Renderer, SurfaceSize};
use hermitty_core::{DetachedTab, LaunchOptions, Scale, Startup, TerminalWindow, apply, trace};
use hermitty_ipc::{InstanceRequest, Response};

use super::bridge;
use super::notify::Notifier;
use super::timing::Stages;
use super::waker::{self, GlibWaker};
use super::window::{ExitWhen, Hooks, Shell};
use super::{about, portal, settings_ui};

/// A smoke hook for a mapped window (GLib monotonic µs).
pub(crate) type MappedHook = Box<dyn Fn(&Rc<Shell>, i64)>;
/// A smoke hook for a notification sent to the sink.
pub(crate) type NotificationHook = Box<dyn Fn(&DesktopNotification)>;

/// Callbacks for the smoke tests (process level).
#[derive(Default)]
pub(crate) struct AppHooks {
    /// A window other than the first was mapped (`window_mapped`), with
    /// the GLib monotonic time in microseconds.
    pub on_window_mapped: Option<MappedHook>,
    /// A desktop notification went to the sink.
    pub on_notification: Option<NotificationHook>,
    /// The system appearance was reported to the core.
    pub on_prefers_dark: Option<Box<dyn Fn(Option<bool>)>>,
}

/// Where an open request goes (`Instance::open_request` in the core
/// once it exists).
#[derive(Debug)]
pub(crate) enum OpenTarget {
    /// A tab of this window.
    Tab(Rc<Shell>, WindowRequest),
    /// A new window.
    Window(WindowRequest),
}

/// The process.
pub(crate) struct App {
    pub(crate) main_loop: glib::MainLoop,
    pub(crate) instance: RefCell<Instance>,
    shells: RefCell<Vec<Rc<Shell>>>,
    pub(crate) waker: Arc<GlibWaker>,
    injected: Vec<OsString>,
    /// The first launch's options (config file, `-o`), for new windows.
    base: LaunchOptions,
    listener: RefCell<Option<hermitty_ipc::Listener>>,
    server: RefCell<Option<hermitty_ipc::Server>>,
    notifier: RefCell<Option<Notifier>>,
    pub(crate) settings: RefCell<Option<settings_ui::Settings>>,
    pub(crate) about: RefCell<Option<gtk4::Window>>,
    started: Cell<bool>,
    /// Notifications approved before the first frame (sent after it).
    early_notifications: RefCell<Vec<DesktopNotification>>,
    pub(crate) hooks: RefCell<AppHooks>,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("windows", &self.shells.borrow().len())
            .finish_non_exhaustive()
    }
}

impl App {
    pub(crate) fn new(
        main_loop: glib::MainLoop,
        waker: Arc<GlibWaker>,
        injected: Vec<OsString>,
        base: LaunchOptions,
        listener: Option<hermitty_ipc::Listener>,
    ) -> Rc<Self> {
        let app = Rc::new(Self {
            main_loop,
            instance: RefCell::new(Instance::new()),
            shells: RefCell::new(Vec::new()),
            waker,
            injected,
            base,
            listener: RefCell::new(listener),
            server: RefCell::new(None),
            notifier: RefCell::new(None),
            settings: RefCell::new(None),
            about: RefCell::new(None),
            started: Cell::new(false),
            early_notifications: RefCell::new(Vec::new()),
            hooks: RefCell::new(AppHooks::default()),
        });
        let weak = Rc::downgrade(&app);
        waker::set_handler(Some(Box::new(move || {
            if let Some(a) = weak.upgrade() {
                a.on_wake();
            }
        })));
        app
    }

    /// The windows, least recently created first.
    pub(crate) fn shells(&self) -> Vec<Rc<Shell>> {
        self.shells.borrow().clone()
    }

    /// Builds a window around `term` (attached to the instance) and
    /// registers it. Not yet shown.
    pub(crate) fn add_window(
        self: &Rc<Self>,
        mut term: TerminalWindow,
        size: (i32, i32),
        exit_when: ExitWhen,
        hooks: Hooks,
        stages: Stages,
    ) -> Rc<Shell> {
        self.instance.borrow_mut().attach(&mut term);
        let shell = Shell::new(self, term, size, exit_when, hooks, stages);
        self.shells.borrow_mut().push(shell.clone());
        shell
    }

    /// The window with core id `id`.
    pub(crate) fn shell_of(&self, id: hermitty_core::layout::WindowId) -> Option<Rc<Shell>> {
        self.shells
            .borrow()
            .iter()
            .find(|s| s.window_id() == Some(id))
            .cloned()
    }

    /// The most recently focused window.
    pub(crate) fn most_recent(&self) -> Option<Rc<Shell>> {
        // INTEGRATION: Instance::most_recent (exists at 8a0829d).
        let id = self.instance.borrow().most_recent()?;
        self.shell_of(id)
    }

    /// A window got keyboard focus.
    pub(crate) fn focused(&self, shell: &Shell) {
        if let Some(id) = shell.window_id() {
            // INTEGRATION: Instance::note_focus (the promised name;
            // `Instance::focused` at 8a0829d).
            self.instance.borrow_mut().focused(id);
        }
    }

    /// A window closed. The last one ends the process.
    pub(crate) fn window_closed(&self, shell: &Rc<Shell>) {
        self.shells.borrow_mut().retain(|s| !Rc::ptr_eq(s, shell));
        if let Some(id) = shell.window_id() {
            self.instance.borrow_mut().remove_window(id);
        }
        if self.shells.borrow().is_empty() {
            self.main_loop.quit();
        }
    }

    // ------------------------------------------------------------- wakes

    /// Every pane wake: windows, reloads, IPC.
    pub(crate) fn on_wake(self: &Rc<Self>) {
        for s in self.shells() {
            s.wake_now();
        }
        let reloads = self.instance.borrow().take_reloads();
        if !reloads.is_empty() {
            for s in self.shells() {
                for ev in &reloads {
                    s.config_reloaded(ev.clone());
                }
            }
            if let Some(st) = self.settings.borrow().as_ref() {
                st.refresh_later();
            }
        }
        self.serve_requests();
    }

    // --------------------------------------------------- after first frame

    /// The first frame of a window was presented. The first time:
    /// starts the per-process services (spec 19.1: nothing of this before
    /// the first frame).
    pub(crate) fn first_frame_presented(self: &Rc<Self>, shell: &Rc<Shell>) {
        if self.started.replace(true) {
            return;
        }
        let Some((info, config, faces)) =
            shell.with_term(|t, _| (t.take_startup_info(), t.config().clone(), t.cached_faces()))
        else {
            return;
        };
        let multiple = config.instance.mode == InstanceMode::Multiple;
        if let Some(info) = info {
            let waker: Arc<dyn hermitty_core::Waker> = self.waker.clone();
            if let Err(e) = self
                .instance
                .borrow_mut()
                .start_config_service(info, config, faces, waker)
            {
                eprintln!("{}: {e}", hermitty_brand::BINARY_NAME);
            }
        }
        self.start_server(multiple);
        let early = std::mem::take(&mut *self.early_notifications.borrow_mut());
        for n in &early {
            self.show_notification(n);
        }
        let weak = Rc::downgrade(self);
        portal::follow(Rc::new(move |dark| {
            if let Some(a) = weak.upgrade() {
                a.instance.borrow().set_prefers_dark(dark);
                if let Some(f) = a.hooks.borrow().on_prefers_dark.as_ref() {
                    f(dark);
                }
            }
        }));
    }

    /// Starts accepting single-instance requests, or (with
    /// `instance.mode = "multiple"` in the loaded config) gives the
    /// endpoint up.
    fn start_server(self: &Rc<Self>, multiple: bool) {
        let Some(listener) = self.listener.borrow_mut().take() else {
            return;
        };
        if multiple {
            drop(listener);
            return;
        }
        let waker = self.waker.clone();
        match listener.serve(env!("CARGO_PKG_VERSION"), move || {
            hermitty_core::Waker::wake(&*waker)
        }) {
            Ok(server) => {
                trace::mark("ipc_listening");
                *self.server.borrow_mut() = Some(server);
            }
            Err(e) => eprintln!("{}: single instance: {e}", hermitty_brand::BINARY_NAME),
        }
    }

    /// Stops the server, the watcher and the notification sink.
    pub(crate) fn shutdown(&self) {
        if let Some(s) = self.server.borrow_mut().take() {
            s.shutdown();
        }
        self.listener.borrow_mut().take();
        if let Some(n) = self.notifier.borrow_mut().take() {
            n.shutdown();
        }
        self.instance.borrow_mut().shutdown();
        if let Some(s) = self.settings.borrow_mut().take() {
            s.destroy();
        }
        if let Some(w) = self.about.borrow_mut().take() {
            w.destroy();
        }
        waker::set_handler(None);
    }

    // --------------------------------------------------------------- IPC

    fn serve_requests(self: &Rc<Self>) {
        let mut incoming = Vec::new();
        if let Some(server) = self.server.borrow().as_ref() {
            while let Some(inc) = server.try_next() {
                incoming.push(inc);
            }
        }
        for inc in incoming {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            match inc.request.clone() {
                InstanceRequest::Open(open) => match self.resolve_open(&open) {
                    Err(msg) => inc.reply(Response::Failed(msg)),
                    Ok(target) => {
                        // Reply first (100 ms budget), then open.
                        inc.reply(Response::Done);
                        self.open(target);
                    }
                },
                InstanceRequest::Activate { activation_token } => {
                    inc.reply(Response::Done);
                    if let Some(s) = self.most_recent() {
                        s.present_with(activation_token.as_deref());
                    }
                }
            }
        }
    }

    /// Validates an open request against the configuration in force and
    /// decides where it goes.
    pub(crate) fn resolve_open(
        &self,
        open: &hermitty_ipc::OpenWindow,
    ) -> Result<OpenTarget, String> {
        // INTEGRATION: Instance::open_request (validation, profile lookup
        // and the tab-or-window decision move into the core; until then
        // the same rules run here against the most recent window).
        let request = WindowRequest {
            profile: open.profile.clone(),
            command: open.command.clone(),
            working_directory: open.working_directory.clone(),
            as_tab: false,
            activation_token: open.activation_token.clone(),
        };
        let recent = self.most_recent();
        let checked = recent.as_ref().and_then(|s| {
            s.with_term(|t, _| {
                let config = t.config().clone();
                let sources = t.process_state().config().sources();
                let profile_ok = match &open.profile {
                    Some(p) => hermitty_config::profile::resolve_in(&config, p, sources.as_ref())
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    None => Ok(()),
                };
                (config.instance.open, profile_ok)
            })
        });
        let (open_mode, profile_ok) = checked.unwrap_or((InstanceOpen::Window, Ok(())));
        profile_ok?;
        let as_tab = open.as_tab.unwrap_or(open_mode == InstanceOpen::Tab);
        Ok(match recent {
            Some(s) if as_tab => OpenTarget::Tab(s, WindowRequest { as_tab, ..request }),
            _ => OpenTarget::Window(request),
        })
    }

    /// Opens what [`resolve_open`](Self::resolve_open) decided.
    pub(crate) fn open(self: &Rc<Self>, target: OpenTarget) {
        match target {
            OpenTarget::Tab(shell, request) => {
                let opened = shell.with_term(|t, host| t.open_request(host, &request));
                if let Some(Err(e)) = opened {
                    eprintln!("{}: {e}", hermitty_brand::BINARY_NAME);
                }
                shell.present_with(request.activation_token.as_deref());
                trace::mark("window_mapped");
                let now = glib::monotonic_time();
                if let Some(f) = self.hooks.borrow().on_window_mapped.as_ref() {
                    f(&shell, now);
                }
            }
            OpenTarget::Window(request) => {
                if let Err(e) = self.open_window(&request) {
                    eprintln!("{}: cannot open a window: {e}", hermitty_brand::BINARY_NAME);
                }
            }
        }
    }

    // ----------------------------------------------------------- windows

    /// Opens a new window in this process (`new_window`, IPC).
    pub(crate) fn open_window(
        self: &Rc<Self>,
        request: &WindowRequest,
    ) -> Result<Rc<Shell>, String> {
        let options = LaunchOptions {
            config: self.base.config.clone(),
            overrides: self.base.overrides.clone(),
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            profile: request.profile.clone(),
            ..LaunchOptions::default()
        };
        let mut startup = Startup::load(&options);
        if let Some(p) = &request.profile {
            startup.config =
                hermitty_config::profile::resolve_in(&startup.config, p, Some(&startup.sources))
                    .map_err(|e| e.to_string())?;
        }
        let waker: Arc<dyn hermitty_core::Waker> = self.waker.clone();
        let prepared = bridge::prepare_from(startup, &options, &self.injected, waker);
        let display = gdk::Display::default().ok_or("no display")?;
        let (term, size) =
            bridge::build(prepared, &display).map_err(|e| e.to_string())?;
        let shell = self.add_window(
            term,
            size,
            ExitWhen::Closed,
            Hooks::default(),
            Stages::default(),
        );
        shell.mark_mapped_on_map();
        shell.present_with(request.activation_token.as_deref());
        Ok(shell)
    }

    /// `move_tab_to_new_window`: a window around a tab taken out of
    /// another one; its panes keep running.
    pub(crate) fn window_from_tab(self: &Rc<Self>, tab: DetachedTab) -> Result<Rc<Shell>, String> {
        let startup = Startup::load(&LaunchOptions {
            config: self.base.config.clone(),
            overrides: self.base.overrides.clone(),
            ..LaunchOptions::default()
        });
        let display = gdk::Display::default().ok_or("no display")?;
        let scale = Scale(bridge::initial_scale(&display) as f32);
        let fonts = startup.load_fonts(scale).map_err(|e| e.to_string())?;
        let decorated =
            startup.config.window.decorations == hermitty_config::model::Decorations::Auto;
        let caption = super::chrome::display_caption_mode(&display, decorated);
        let (w, h) = startup.surface_size_for(&fonts, scale, caption);
        let surface = SurfaceSize {
            width: w,
            height: h,
            scale,
        };
        let renderer = Renderer::new(fonts, apply::render_options(&startup.config), surface);
        let waker: Arc<dyn hermitty_core::Waker> = self.waker.clone();
        let term = TerminalWindow::from_detached_tab(startup.config.clone(), tab, renderer, waker);
        let size = bridge::logical_size((w, h), f64::from(scale.0));
        let shell = self.add_window(
            term,
            size,
            ExitWhen::Closed,
            Hooks::default(),
            Stages::default(),
        );
        shell.present_with(None);
        Ok(shell)
    }

    // ------------------------------------------------------ notifications

    /// Shows a notification the core's policy approved.
    pub(crate) fn show_notification(self: &Rc<Self>, n: &DesktopNotification) {
        if let Some(f) = self.hooks.borrow().on_notification.as_ref() {
            f(n);
        }
        // Never a D-Bus connection before the first frame (spec 11.4,
        // 19.1): a notification that early waits for it.
        if !self.started.get() {
            let mut early = self.early_notifications.borrow_mut();
            if early.len() < 8 {
                early.push(n.clone());
            }
            return;
        }
        let mut slot = self.notifier.borrow_mut();
        let notifier = slot.get_or_insert_with(|| {
            let weak: Weak<App> = Rc::downgrade(self);
            Notifier::new(Rc::new(move |id, token| {
                if let Some(a) = weak.upgrade() {
                    a.notification_clicked(id, token);
                }
            }))
        });
        notifier.show(n);
    }

    /// A notification was clicked: focus its pane and raise its window
    /// with the server's activation token.
    pub(crate) fn notification_clicked(self: &Rc<Self>, id: NotificationId, token: Option<String>) {
        let Some((window, _, _)) = self.instance.borrow().resolve_notification(id) else {
            return;
        };
        let Some(shell) = self.shell_of(window) else {
            return;
        };
        let ours = shell.with_term(|t, host| t.notification_clicked(host, id));
        if ours == Some(true) {
            shell.present_with(token.as_deref());
        }
    }

    // ------------------------------------------------- settings and about

    /// Opens (or raises) the settings window, built on first use.
    pub(crate) fn open_settings(self: &Rc<Self>, from: &Rc<Shell>) {
        let existing = self.settings.borrow().as_ref().map(|s| s.window.clone());
        if let Some(w) = existing {
            w.present();
            return;
        }
        let s = settings_ui::Settings::new(self, from);
        s.window.present();
        *self.settings.borrow_mut() = Some(s);
    }

    /// Opens (or raises) the About window, built on first use.
    pub(crate) fn show_about(self: &Rc<Self>, from: &Rc<Shell>) {
        let existing = self.about.borrow().clone();
        if let Some(w) = existing {
            w.present();
            return;
        }
        let w = about::build(from);
        let weak = Rc::downgrade(self);
        w.connect_close_request(move |_| {
            if let Some(a) = weak.upgrade() {
                a.about.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        w.present();
        *self.about.borrow_mut() = Some(w);
    }
}
