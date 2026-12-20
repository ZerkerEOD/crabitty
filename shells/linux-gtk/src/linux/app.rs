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

use crabitty_config::Config;
use crabitty_config::model::InstanceMode;
use crabitty_core::instance::reach::{self, WindowFacts};
use crabitty_core::instance::{Instance, OpenTarget, WindowRequest};
use crabitty_core::notify::{DesktopNotification, NotificationId};
use crabitty_core::render::{Renderer, SurfaceSize};
use crabitty_core::{
    CloseAnswer, CloseChoice, DetachedTab, LaunchOptions, QuitPlan, Scale, TerminalWindow, apply,
    quit_plan, trace,
};
use crabitty_ipc::{IncomingWindows, InstanceRequest, Response, WindowsRequest};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

use super::bridge;
use super::notify::Notifier;
use super::timing::Stages;
use super::waker::{self, GlibWaker};
use super::window::{ExitWhen, Hooks, Shell};
use super::{about, close_dialog, plugin_panel, portal, settings_ui, theme_chooser};

/// The grants file in the state directory, or (without one) grants held
/// in memory.
fn default_admin() -> Box<dyn crabitty_plugin_ui::PluginAdmin> {
    match crabitty_plugin_ui::GrantsFile::platform() {
        Some(f) => Box::new(f),
        None => Box::new(crabitty_plugin_ui::MemoryAdmin::default()),
    }
}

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

/// The process.
pub(crate) struct App {
    pub(crate) main_loop: glib::MainLoop,
    pub(crate) instance: RefCell<Instance>,
    shells: RefCell<Vec<Rc<Shell>>>,
    pub(crate) waker: Arc<GlibWaker>,
    injected: Vec<OsString>,
    /// The first launch's options (config file, `-o`), for new windows.
    pub(crate) base: LaunchOptions,
    listener: RefCell<Option<crabitty_ipc::Listener>>,
    server: RefCell<Option<crabitty_ipc::Server>>,
    /// Requests to hand a window over whose outcome is not known yet.
    promotes: RefCell<reach::Pending<crabitty_ipc::Replier>>,
    notifier: RefCell<Option<Notifier>>,
    pub(crate) settings: RefCell<Option<settings_ui::Settings>>,
    pub(crate) about: RefCell<Option<gtk4::Window>>,
    /// The open question of an application that quits.
    quit_dialog: RefCell<Option<gtk4::Window>>,
    /// The theme chooser, while it is open.
    pub(crate) theme_chooser: RefCell<Option<theme_chooser::Chooser>>,
    /// Open plugin panels (`docs/specs/plugins.md` 6.6).
    pub(crate) panels: RefCell<plugin_panel::Panels>,
    /// Grants and logs for the plugins page (spec 7.2, 9.5).
    pub(crate) plugin_admin: RefCell<Box<dyn crabitty_plugin_ui::PluginAdmin>>,
    started: Cell<bool>,
    /// The per-process services were started (`start_services`).
    services: Cell<bool>,
    /// Notifications approved before the first frame (sent after it).
    early_notifications: RefCell<Vec<DesktopNotification>>,
    pub(crate) hooks: RefCell<AppHooks>,
    /// The windows of an earlier run and this process's own record.
    pub(crate) restore: super::restore::State,
    /// The layout files this process was asked to open.
    pub(crate) layouts: super::layouts::State,
    /// The layout files of projects offered in a bar.
    pub(crate) project: super::project::State,
    /// Windows opened for plugins whose answer is not given yet.
    pub(crate) plugin_windows: super::plugin_windows::State,
    /// A tab dragged between windows (`tab_drag`).
    pub(crate) tab_drag: super::tab_drag::State,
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
        listener: Option<crabitty_ipc::Listener>,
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
            promotes: RefCell::new(reach::Pending::default()),
            notifier: RefCell::new(None),
            settings: RefCell::new(None),
            about: RefCell::new(None),
            quit_dialog: RefCell::new(None),
            theme_chooser: RefCell::new(None),
            panels: RefCell::new(plugin_panel::Panels::default()),
            plugin_admin: RefCell::new(default_admin()),
            started: Cell::new(false),
            services: Cell::new(false),
            early_notifications: RefCell::new(Vec::new()),
            hooks: RefCell::new(AppHooks::default()),
            restore: super::restore::State::default(),
            layouts: super::layouts::State::default(),
            project: super::project::State::default(),
            plugin_windows: super::plugin_windows::State::default(),
            tab_drag: super::tab_drag::State::default(),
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
    pub(crate) fn shell_of(&self, id: crabitty_core::layout::WindowId) -> Option<Rc<Shell>> {
        self.shells
            .borrow()
            .iter()
            .find(|s| s.window_id() == Some(id))
            .cloned()
    }

    /// The most recently focused window.
    pub(crate) fn most_recent(&self) -> Option<Rc<Shell>> {
        let id = self.instance.borrow().most_recent()?;
        self.shell_of(id)
    }

    /// A window got keyboard focus. An open settings window takes the
    /// notes of the window now in front.
    pub(crate) fn focused(&self, shell: &Shell) {
        if let Some(id) = shell.window_id() {
            self.instance.borrow_mut().note_focus(id);
        }
        if let Some(st) = self.settings.borrow().as_ref() {
            st.facts_later();
        }
    }

    /// A window closed. The last one ends the process.
    pub(crate) fn window_closed(&self, shell: &Rc<Shell>) {
        self.shells.borrow_mut().retain(|s| !Rc::ptr_eq(s, shell));
        super::restore::window_closed(self, shell);
        super::project::window_closed(self, shell);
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
        // The Plugins page follows the plugins' state while it shows; the
        // rows' notes follow the window in front and its session daemon.
        if let Some(st) = self.settings.borrow().as_ref() {
            st.plugins_maybe_changed();
            st.facts_maybe_changed();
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
            if let Some(c) = self.theme_chooser.borrow().as_ref() {
                c.refresh_later();
            }
            if let Some(crabitty_config::ReloadEvent::Applied { config, .. }) = reloads
                .iter()
                .rfind(|e| matches!(e, crabitty_config::ReloadEvent::Applied { .. }))
            {
                super::window_style::changed(&config.colors, apply::window_look(&config.window));
                super::restore::config_reloaded(self, config);
                super::project::config_reloaded(self, config);
            }
        }
        super::restore::on_wake(self);
        super::layouts::on_wake(self);
        for s in self.shells() {
            let reported = s.with_term(|t, _| t.take_reported_folders());
            for (_, folder) in reported.unwrap_or_default() {
                super::project::folder_changed(self, &s, folder);
            }
        }
        super::project::on_wake(self);
        self.serve_requests();
    }

    // --------------------------------------------------- after first frame

    /// The first frame of a window was presented. The first time:
    /// starts the per-process services (spec 19.1: nothing of this before
    /// the first frame).
    pub(crate) fn first_frame_presented(self: &Rc<Self>, shell: &Rc<Shell>) {
        if self.started.replace(true) {
            super::project::first_frame(self, shell);
            return;
        }
        super::restore::after_first_frame(self);
        // After the restore's turn: a restore question it shows wins.
        super::project::first_frame(self, shell);
        self.start_services(shell);
    }

    /// Starts the per-process services with the facts of the first
    /// window: the config service (the watcher), the single-instance
    /// server, the notifications held back, the desktop's colour scheme.
    /// A window that is in a host call right now cannot give its facts:
    /// then once more from a fresh main-loop turn, and again until it can
    /// (returning here for good would leave a process that never answers
    /// another launch and never follows the config file).
    fn start_services(self: &Rc<Self>, shell: &Rc<Shell>) {
        // A start that opens a layout keeps its first window hidden: the
        // facts are that window's. The process's configuration is what the
        // files say, not the look of the window's profile.
        let Some((info, config, faces)) = super::layouts::first_facts(self).or_else(|| {
            shell.with_term(|t, _| {
                (
                    t.take_startup_info(),
                    t.file_config().clone(),
                    t.cached_faces(),
                )
            })
        }) else {
            let (app, shell) = (Rc::downgrade(self), Rc::downgrade(shell));
            glib::idle_add_local_once(move || {
                // A window that closed meanwhile has no facts to give.
                if let (Some(app), Some(shell)) = (app.upgrade(), shell.upgrade()) {
                    app.start_services(&shell);
                }
            });
            return;
        };
        self.services.set(true);
        let multiple = config.instance.mode == InstanceMode::Multiple;
        if let Some(info) = info {
            let waker: Arc<dyn crabitty_core::Waker> = self.waker.clone();
            if let Err(e) = self
                .instance
                .borrow_mut()
                .start_config_service(info, config, faces, waker)
            {
                eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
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

    /// Whether the per-process services were started: a window gave its
    /// facts after its first frame (the smoke driver's check that a
    /// process which showed a window also answers and follows its files).
    pub(crate) fn services_started(&self) -> bool {
        self.services.get()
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
        // `OpenSession` (IPC version 2: `attach --window`, remote-sessions
        // 8.3), the requests about the plain windows (version 3) and the
        // ones about layout files (version 4) are queued for
        // `serve_requests`.
        let options = crabitty_ipc::ServeOptions {
            sessions: true,
            windows: true,
            layouts: true,
            ..crabitty_ipc::ServeOptions::default()
        };
        match listener.serve_with(env!("CARGO_PKG_VERSION"), options, move || {
            crabitty_core::Waker::wake(&*waker)
        }) {
            Ok(server) => {
                trace::mark("ipc_listening");
                *self.server.borrow_mut() = Some(server);
            }
            Err(e) => eprintln!("{}: single instance: {e}", crabitty_brand::BINARY_NAME),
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
        if let Some(c) = self.theme_chooser.borrow_mut().take() {
            c.destroy();
        }
        self.panels.borrow_mut().close_all();
        waker::set_handler(None);
    }

    // --------------------------------------------------------------- IPC

    fn serve_requests(self: &Rc<Self>) {
        let mut incoming = Vec::new();
        let mut sessions = Vec::new();
        let mut windows = Vec::new();
        let mut layouts = Vec::new();
        if let Some(server) = self.server.borrow().as_ref() {
            while let Some(inc) = server.try_next() {
                incoming.push(inc);
            }
            while let Some(inc) = server.try_next_session() {
                sessions.push(inc);
            }
            while let Some(inc) = server.try_next_windows() {
                windows.push(inc);
            }
            while let Some(inc) = server.try_next_layout() {
                layouts.push(inc);
            }
        }
        for inc in windows {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            self.serve_windows(inc);
        }
        self.answer_promotes();
        for inc in layouts {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            super::layouts::serve(self, inc);
        }
        for inc in sessions {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            let request = crabitty_core::instance::session_request(&inc.request);
            // Reply first (100 ms budget); the connector attaches on its
            // own thread and the window shows the outcome.
            inc.reply(Response::Done);
            // The name may be an open plain window's and no session's:
            // that window finds out and becomes the session, in place.
            let id = reach::window_named_by(&self.window_facts().1, &request);
            let taken = id.and_then(|id| self.shell_of(id)).and_then(|shell| {
                let request = request.clone();
                shell.with_term(|t, host| t.open_session_or_hand_over(host, request))
            });
            if taken.is_none()
                && let Err(e) = self.open_window(&request)
            {
                eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME);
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

    /// The windows that can be asked now, and what a request needs to
    /// know of each.
    fn window_facts(self: &Rc<Self>) -> (Vec<(Rc<Shell>, WindowFacts)>, Vec<WindowFacts>) {
        let shells: Vec<(Rc<Shell>, WindowFacts)> = self
            .shells()
            .into_iter()
            .filter_map(|s| {
                let facts = s.with_term(|t, _| t.reach_facts())?;
                Some((s, facts))
            })
            .collect();
        let facts = shells.iter().map(|(_, f)| f.clone()).collect();
        (shells, facts)
    }

    /// A request about the plain windows: the list at once; a hand-over
    /// is started and answered when its outcome is known
    /// (`answer_promotes`), never by waiting here.
    fn serve_windows(self: &Rc<Self>, inc: IncomingWindows) {
        let (shells, facts) = self.window_facts();
        let ask = match inc.request.clone() {
            WindowsRequest::List => {
                inc.reply(reach::listing(&facts));
                return;
            }
            // Read from the socket's peer and its parents: the request
            // carries nothing.
            WindowsRequest::Inside => {
                let peer = inc.peer_pid;
                inc.reply(reach::inside(&facts, peer, &reach::parent_of));
                return;
            }
            WindowsRequest::Promote(p) => p,
        };
        // Which window the requester runs in is read from the socket's
        // peer and its parents, never from the message.
        let started = reach::pick(
            &facts,
            ask.window.as_deref(),
            ask.nested,
            inc.peer_pid,
            &reach::parent_of,
        )
        .and_then(|id| {
            shells
                .iter()
                .find(|(_, f)| f.id == id)
                .and_then(|(s, _)| {
                    s.with_term(|t, host| {
                        t.promote_for_request(host, ask.keep_open, ask.name.as_deref())
                    })
                })
                .unwrap_or_else(|| Err("the window is busy; try again".to_owned()))
        });
        match started {
            Err(why) => inc.reply(Response::Failed(why)),
            Ok(outcome) => {
                let now = std::time::Instant::now();
                let due = self.promotes.borrow_mut().push(outcome, inc.replier(), now);
                // An outcome that stays unknown is answered as such.
                let weak = Rc::downgrade(self);
                let wait =
                    due.saturating_duration_since(now) + std::time::Duration::from_millis(20);
                glib::timeout_add_local_once(wait, move || {
                    if let Some(a) = weak.upgrade() {
                        a.answer_promotes();
                    }
                });
            }
        }
    }

    /// Answers the hand-over requests whose outcome is known by now, or
    /// has been unknown for too long.
    fn answer_promotes(&self) {
        if self.promotes.borrow().is_empty() {
            return;
        }
        let ready = self.promotes.borrow_mut().ready(std::time::Instant::now());
        for (replier, outcome) in ready {
            replier.reply(match outcome {
                Ok(name) => Response::Promoted(name),
                Err(why) => Response::Failed(why),
            });
        }
    }

    /// The configuration in force, for requests from other launches: the
    /// process's (reloads included), else what the files gave the most
    /// recent window (without its profile's look, which is that window's
    /// own).
    pub(crate) fn config_in_force(&self) -> Option<Config> {
        let current = self.instance.borrow().process_state().config().current();
        current.or_else(|| {
            self.most_recent()?
                .with_term(|t, _| t.file_config().clone())
        })
    }

    /// Checks an open request against the configuration in force and
    /// decides where it goes (`Instance::check_open`); nothing is opened
    /// or spawned.
    pub(crate) fn resolve_open(
        &self,
        open: &crabitty_ipc::OpenWindow,
    ) -> Result<OpenTarget, String> {
        let config = self
            .config_in_force()
            .ok_or_else(|| "no window is open".to_string())?;
        self.instance.borrow().check_open(open, &config)
    }

    /// Opens what [`resolve_open`](Self::resolve_open) decided: a tab
    /// through the target window's own `TerminalWindow::open_request`
    /// (a new window when that window is gone), or a new window.
    pub(crate) fn open(self: &Rc<Self>, target: OpenTarget) {
        let (shell, request) = match target {
            OpenTarget::Tab(id, request) => match self.shell_of(id) {
                Some(s) => (Some(s), request),
                None => (
                    None,
                    WindowRequest {
                        as_tab: false,
                        ..request
                    },
                ),
            },
            OpenTarget::NewWindow(request) => (None, request),
        };
        match shell {
            Some(shell) => {
                let opened = shell.with_term(|t, host| t.open_request(host, &request));
                if let Some(Err(e)) = opened {
                    eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
                }
                shell.present_with(request.activation_token.as_deref());
                trace::mark("window_mapped");
                let now = glib::monotonic_time();
                if let Some(f) = self.hooks.borrow().on_window_mapped.as_ref() {
                    f(&shell, now);
                }
            }
            None => match self.open_window(&request) {
                // A window another launch asked for, with no command and
                // no session the person asked for: a project's layout file
                // may be offered in it.
                Ok(shell) if super::project::offered_for(&request) => {
                    super::project::mark(self, &shell);
                }
                Ok(_) => {}
                Err(e) => eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME),
            },
        }
    }

    // ----------------------------------------------------------- windows

    /// Opens a new window in this process (`new_window`, IPC).
    pub(crate) fn open_window(
        self: &Rc<Self>,
        request: &WindowRequest,
    ) -> Result<Rc<Shell>, String> {
        let shell = self.build_window(request, None)?;
        shell.mark_mapped_on_map();
        shell.present_with(request.activation_token.as_deref());
        Ok(shell)
    }

    /// Builds the window [`open_window`](Self::open_window) shows, not
    /// yet shown. `grid`: columns and rows instead of the configured
    /// size (a window that comes back).
    pub(crate) fn build_window(
        self: &Rc<Self>,
        request: &WindowRequest,
        grid: Option<(u16, u16)>,
    ) -> Result<Rc<Shell>, String> {
        self.build_window_for(request, grid, None)
    }

    /// [`build_window`](Self::build_window); a session window of a restore
    /// that attaches to the window's own living session (`record`: what
    /// the window becomes when that attach fails).
    pub(crate) fn build_window_for(
        self: &Rc<Self>,
        request: &WindowRequest,
        grid: Option<(u16, u16)>,
        record: Option<&crabitty_core::window_registry::WindowRecord>,
    ) -> Result<Rc<Shell>, String> {
        let options = LaunchOptions {
            config: self.base.config.clone(),
            overrides: self.base.overrides.clone(),
            command: request.command.clone(),
            working_directory: request.working_directory.clone(),
            profile: request.profile.clone(),
            session: request.session.clone(),
            ..LaunchOptions::default()
        };
        // The configuration in force (reloads, `-o` and the session's
        // theme included) with the profile applied, and the cached
        // primary face.
        let startup = self.instance.borrow().startup_for(request)?;
        let waker: Arc<dyn crabitty_core::Waker> = self.waker.clone();
        let prepared = bridge::prepare_from(startup, &options, &self.injected, waker);
        let session = prepared.session.clone();
        let display = gdk::Display::default().ok_or("no display")?;
        let (term, size) =
            bridge::build_sized(prepared, &display, grid, 1).map_err(|e| e.to_string())?;
        let shell = self.add_window(
            term,
            size,
            ExitWhen::Closed,
            Hooks::default(),
            Stages::default(),
        );
        if let Some(request) = &session {
            // A session window (remote-sessions 10.1, 10.2).
            shell.with_term(|t, host| match record {
                Some(record) => t.open_restored_session(host, request, record),
                None => t.open_session_window(host, request),
            });
        }
        Ok(shell)
    }

    /// A window that starts no program by itself, not yet shown: its one
    /// pane is a placeholder until a record, a layout or a session fills
    /// it. Sized for `grid` (else the configured size) and `tabs` tabs.
    pub(crate) fn build_blank(
        self: &Rc<Self>,
        grid: Option<(u16, u16)>,
        tabs: usize,
    ) -> Result<Rc<Shell>, String> {
        let startup = self
            .instance
            .borrow()
            .startup_for(&WindowRequest::default())?;
        let display = gdk::Display::default().ok_or("no display")?;
        let waker: Arc<dyn crabitty_core::Waker> = self.waker.clone();
        let prepared = bridge::prepare_blank(startup, waker);
        let (term, size) =
            bridge::build_sized(prepared, &display, grid, tabs).map_err(|e| e.to_string())?;
        Ok(self.add_window(
            term,
            size,
            ExitWhen::Closed,
            Hooks::default(),
            Stages::default(),
        ))
    }

    /// `move_tab_to_new_window`: a window around a tab taken out of
    /// another one; its panes keep running.
    ///
    /// Only a tab of an ordinary window comes here: its programs run in
    /// this process, so the new window is ordinary too (`Birth::TabMove`
    /// without a session). A tab of a session window leaves through the
    /// service instead and comes back as a request for a window attached
    /// to a session of its own (`Host::request_window`).
    pub(crate) fn window_from_tab(self: &Rc<Self>, tab: DetachedTab) -> Result<Rc<Shell>, String> {
        // The window it left: its configuration (the panes keep their
        // profiles) and the process's cached primary face.
        let mut startup = self
            .instance
            .borrow()
            .startup_for(&WindowRequest::default())?;
        startup.config = tab.config().clone();
        let display = gdk::Display::default().ok_or("no display")?;
        let scale = Scale(bridge::initial_scale(&display) as f32);
        let fonts = startup.load_fonts(scale).map_err(|e| e.to_string())?;
        let decorated =
            startup.config.window.decorations == crabitty_config::model::Decorations::Auto;
        let caption = super::chrome::display_caption_mode(&display, decorated);
        let (w, h) = startup.surface_size_for(&fonts, scale, caption);
        let surface = SurfaceSize {
            width: w,
            height: h,
            scale,
        };
        let renderer = Renderer::new(fonts, apply::render_options(&startup.config), surface);
        let waker: Arc<dyn crabitty_core::Waker> = self.waker.clone();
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

    // --------------------------------------------------------------- quit

    /// `quit`: closes every window, with at most one question for all of
    /// them. What is asked and what each window then does is the core's
    /// (`quit_plan`, `TerminalWindow::quit_close`).
    pub(crate) fn quit_requested(self: &Rc<Self>, from: &Rc<Shell>) {
        let open = self.quit_dialog.borrow().clone();
        if let Some(w) = open.filter(|w| w.is_visible()) {
            w.present();
            return;
        }
        let states: Vec<_> = self
            .shells()
            .iter()
            .filter_map(|s| s.with_term(|t, _| t.close_state()))
            .collect();
        match quit_plan(&states) {
            QuitPlan::Close => self.quit_all(None),
            QuitPlan::Ask(prompt) => {
                from.record(|| format!("ask_quit {:?}", prompt.title));
                let (weak, asked) = (Rc::downgrade(self), Rc::downgrade(from));
                let w = close_dialog::show(
                    &from.window,
                    &prompt,
                    Box::new(move |answer| {
                        if let Some(a) = weak.upgrade() {
                            a.quit_dialog.borrow_mut().take();
                            a.quit_answered(asked.upgrade().as_ref(), answer);
                        }
                    }),
                );
                *self.quit_dialog.borrow_mut() = Some(w);
            }
            QuitPlan::Confirm(request) => {
                from.record(|| format!("confirm_quit {:?}", request.title));
                let dialog = gtk4::AlertDialog::builder()
                    .modal(true)
                    .message(request.title.as_str())
                    .detail(request.detail.as_str())
                    .buttons(["Cancel", request.accept.as_str()])
                    .cancel_button(0)
                    // A destructive answer is never the default.
                    .default_button(if request.destructive { 0 } else { 1 })
                    .build();
                let weak = Rc::downgrade(self);
                dialog.choose(Some(&from.window), None::<&gio::Cancellable>, move |res| {
                    if res == Ok(1)
                        && let Some(a) = weak.upgrade()
                    {
                        a.quit_all(None);
                    }
                });
            }
        }
    }

    /// The one question was answered. A ticked box stores the answer
    /// first; when that fails nothing closes (the window says why).
    fn quit_answered(self: &Rc<Self>, asked: Option<&Rc<Shell>>, answer: CloseAnswer) {
        if answer.choice == CloseChoice::Cancel {
            return;
        }
        if answer.choice == CloseChoice::CloseAll {
            // Its own confirmation first, from the window that asked (or,
            // when that one closed meanwhile, another).
            let shells = self.shells();
            let from = asked
                .filter(|s| shells.iter().any(|o| Rc::ptr_eq(o, s)))
                .or(shells.first());
            if let Some(s) = from {
                s.with_term(|t, host| t.end_all_sessions(host));
            }
            return;
        }
        if answer.remember {
            let shells = self.shells();
            // The window that asked, or (it closed meanwhile) another.
            let keeper = asked
                .filter(|s| shells.iter().any(|o| Rc::ptr_eq(o, s)))
                .or(shells.first());
            let stored =
                keeper.and_then(|s| s.with_term(|t, host| t.remember_close(host, answer.choice)));
            if stored != Some(true) {
                return;
            }
        }
        self.quit_all(Some(answer.choice));
    }

    /// After Close all ended the sessions: every window closes, ending
    /// the session it shows wherever that runs.
    pub(crate) fn close_all_for_end_all(self: &Rc<Self>) {
        for s in self.shells() {
            s.record(|| "close_for_end_all".into());
            s.with_term(|t, host| t.close_for_end_all(host));
        }
    }

    /// Gives every window its part of the quit.
    fn quit_all(self: &Rc<Self>, choice: Option<CloseChoice>) {
        for s in self.shells() {
            s.record(|| format!("quit_close {choice:?}"));
            s.with_term(|t, host| t.quit_close(host, choice));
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

    /// Opens (or raises) the theme chooser, built on first use.
    pub(crate) fn open_theme_chooser(self: &Rc<Self>) {
        let existing = self
            .theme_chooser
            .borrow()
            .as_ref()
            .map(|c| c.window.clone());
        if let Some(w) = existing {
            w.present();
            return;
        }
        let c = theme_chooser::Chooser::new(self);
        c.window.present();
        *self.theme_chooser.borrow_mut() = Some(c);
    }

    // ------------------------------------------------------------ plugins

    /// Where plugin UI events go: the process's bridge.
    pub(crate) fn plugin_sink(self: &Rc<Self>) -> plugin_panel::EventSink {
        let weak = Rc::downgrade(self);
        Rc::new(move |plugin: &str, event| {
            if let Some(a) = weak.upgrade() {
                let process = a.instance.borrow().process_state().clone();
                process.with_plugin_bridge(|b| b.ui_event(plugin, event));
            }
        })
    }

    /// Opens or replaces a plugin panel (`Host::show_plugin_panel`).
    pub(crate) fn show_plugin_panel(
        self: &Rc<Self>,
        model: &crabitty_core::plugins::PanelModel,
    ) -> Rc<plugin_panel::PanelWindow> {
        let who = plugin_panel::who(self, &model.plugin);
        let sink = self.plugin_sink();
        plugin_panel::show(self, model, &who, sink)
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
