//! The process: every terminal window, the core's [`Instance`], the
//! single-instance server, toasts, the settings window and About
//! (daily-driver spec 3.1, 10, 11.4, 12, 17).
//!
//! The process state lives in a message-only window (Microsoft Learn,
//! "Message-Only Windows"), so wakes from the config watcher, the IPC
//! accept thread and toast activations reach the UI thread through
//! `PostMessageW` even while a modal loop runs (thread messages would be
//! lost there). Terminal windows talk to it through [`AppLink`]: they
//! queue an [`AppEvent`] and post `WM_APP_EVENT`, never call into it, so
//! no window's state is borrowed while the app runs, and the app borrows
//! one window at a time through `Window::with`.
//!
//! Single-instance requests (spec 10.3, 10.4; ADR 0126), in this order:
//! mark `ipc_request_received`; check the request with the core
//! (`Instance::check_open`: profile and working directory, the target
//! decided, nothing opened, nothing spawned); reply at once (`Failed`
//! with the core's message, else `Done`), so the reply never waits for a
//! pane spawn; then the target window's own `TerminalWindow::open_request`
//! opens the tab (a new window, from `Instance::startup_for`, when the
//! target is a window or cannot take part); bring the window to
//! the front (the client called `AllowSetForegroundWindow` for us); mark
//! `window_mapped` (a tab: when its window is raised; a new window: when
//! its first frame is presented).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crabitty_config::Config;
use crabitty_config::model::InstanceMode;
use crabitty_core::instance::reach;
use crabitty_core::instance::{Instance, OpenTarget, WindowRequest};
use crabitty_core::layout::WindowId;
use crabitty_core::notify::{DesktopNotification, NotificationId};
use crabitty_core::render::Renderer;
use crabitty_core::{DetachedTab, TerminalWindow, Waker, trace};
use crabitty_ipc::{InstanceRequest, Listener, Response, Server, WindowsRequest};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{WM_APP, WM_TIMER};

use super::sys::{self, Window, WindowClass, WindowProc};
use super::window::{self, Gpu, Shell, WM_APP_WAKE, WinWaker};
use super::{about, plugin_panel, settings};
use crate::{appearance, geometry, toast};

/// A queued [`AppEvent`].
pub(crate) const WM_APP_EVENT: u32 = WM_APP + 2;
/// The IPC server queued a request.
pub(crate) const WM_APP_IPC: u32 = WM_APP + 3;
/// A toast was clicked.
pub(crate) const WM_APP_TOAST: u32 = WM_APP + 4;
/// Retry of events that found a window busy.
const RETRY_TIMER: usize = 1;

/// What a window tells the process.
pub(crate) enum AppEvent {
    /// A window presented its first frame.
    FirstFrame(WindowId),
    /// A window was activated.
    Focused(WindowId),
    /// A window was destroyed.
    Closed(WindowId),
    /// `Host::request_window`.
    NewWindow(WindowRequest),
    /// `Host::move_tab_to_new_window`.
    Detached(DetachedTab),
    /// A notification the core approved, from the window (raw handle).
    Notify(DesktopNotification, isize),
    /// `Host::open_settings`.
    OpenSettings,
    /// `Host::show_about`.
    ShowAbout,
    /// `WM_SETTINGCHANGE` with `ImmersiveColorSet`.
    SettingChange,
    /// `Host::show_plugin_panel` (plugins spec 6.6).
    ShowPanel(crabitty_core::plugins::PanelModel),
    /// `Host::close_plugin_panel`: (plugin, panel).
    ClosePanel(String, String),
    /// `Host::quit`, from the window (raw handle).
    Quit(isize),
    /// The question of an application that quits was answered: every
    /// window closes with this choice.
    QuitAll(Option<crabitty_core::CloseChoice>),
}

/// The windows' handle on the process.
#[derive(Default)]
pub(crate) struct AppLink {
    hwnd: Cell<isize>,
    queue: RefCell<VecDeque<AppEvent>>,
}

impl AppLink {
    /// Queues `event` and wakes the process.
    pub(crate) fn send(&self, event: AppEvent) {
        self.queue.borrow_mut().push_back(event);
        sys::post_message(self.hwnd.get(), WM_APP_EVENT);
    }

    fn take(&self) -> Option<AppEvent> {
        self.queue.borrow_mut().pop_front()
    }
}

/// The process state.
pub(crate) struct App {
    link: Rc<AppLink>,
    hwnd: HWND,
    class: Rc<WindowClass<Shell>>,
    windows: Vec<(WindowId, Window<Shell>)>,
    instance: Instance,
    /// Wakes this message-only window (config service).
    waker: Arc<WinWaker>,
    listener: Option<Listener>,
    server: Option<Server>,
    started: bool,
    build: Option<u32>,
    toasts: Option<Option<sys::toast::Toasts>>,
    tags: toast::Tags,
    clicks: Arc<Mutex<VecDeque<NotificationId>>>,
    settings_class: Option<WindowClass<settings::Settings>>,
    settings: Option<Window<settings::Settings>>,
    about_class: Option<WindowClass<about::About>>,
    about: Option<Window<about::About>>,
    panel_class: Option<WindowClass<plugin_panel::PanelWin>>,
    /// Open plugin panels by (plugin, panel).
    panels: Vec<((String, String), Window<plugin_panel::PanelWin>)>,
    /// Grants and logs for the Plugins page (spec 7.2, 9.5), shared with
    /// the settings window.
    plugin_admin: settings::Admin,
    /// Events that found their window busy, retried on a timer.
    retry: Vec<AppEvent>,
    /// Windows opened for another launch, until their first frame
    /// (`window_mapped`).
    mapping: Vec<WindowId>,
}

impl App {
    pub(crate) fn new(
        link: Rc<AppLink>,
        class: Rc<WindowClass<Shell>>,
        listener: Option<Listener>,
        build: Option<u32>,
    ) -> Self {
        Self {
            link,
            hwnd: HWND::default(),
            class,
            windows: Vec::new(),
            instance: Instance::new(),
            waker: Arc::new(WinWaker::default()),
            listener,
            server: None,
            started: false,
            build,
            toasts: None,
            tags: toast::Tags::default(),
            clicks: Arc::new(Mutex::new(VecDeque::new())),
            settings_class: None,
            settings: None,
            about_class: None,
            about: None,
            panel_class: None,
            panels: Vec::new(),
            plugin_admin: Rc::new(RefCell::new(
                match crabitty_plugin_ui::GrantsFile::platform() {
                    Some(f) => Box::new(f) as Box<dyn crabitty_plugin_ui::PluginAdmin>,
                    None => Box::new(crabitty_plugin_ui::MemoryAdmin::default()),
                },
            )),
            retry: Vec::new(),
            mapping: Vec::new(),
        }
    }

    /// Records this message-only window's handle (after creation).
    pub(crate) fn set_hwnd(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        self.link.hwnd.set(sys::hwnd_raw(hwnd));
        self.waker.set_target(hwnd);
    }

    /// Registers a terminal before its first frame (`Instance::attach`).
    pub(crate) fn attach(&mut self, terminal: &mut TerminalWindow) -> WindowId {
        self.instance.attach(terminal)
    }

    /// Takes a created window into the registry.
    pub(crate) fn adopt(&mut self, id: WindowId, win: Window<Shell>) {
        self.windows.push((id, win));
    }

    fn window(&self, id: WindowId) -> Option<Window<Shell>> {
        self.windows
            .iter()
            .find(|(w, _)| *w == id)
            .map(|(_, w)| w.clone())
    }

    /// The most recently focused window (`Instance::most_recent`, kept by
    /// `Instance::note_focus` on every activation).
    fn most_recent(&self) -> Option<Window<Shell>> {
        self.instance
            .most_recent()
            .and_then(|id| self.window(id))
            .or_else(|| self.windows.last().map(|(_, w)| w.clone()))
    }

    /// The configuration of the most recent window.
    fn recent_config(&self) -> Option<Config> {
        let w = self.most_recent()?;
        w.with(|s, _| s.terminal().map(|t| t.config().clone()))
            .flatten()
    }

    // ------------------------------------------------------------ events

    fn events(&mut self) {
        let retry = std::mem::take(&mut self.retry);
        for e in retry {
            self.event(e);
        }
        while let Some(e) = self.link.take() {
            self.event(e);
        }
        if !self.retry.is_empty() {
            sys::set_timer(self.hwnd, RETRY_TIMER, 20);
        }
    }

    fn event(&mut self, e: AppEvent) {
        match e {
            AppEvent::FirstFrame(id) => {
                if let Some(i) = self.mapping.iter().position(|w| *w == id) {
                    self.mapping.swap_remove(i);
                    mark_mapped(id);
                }
                self.first_frame(id);
            }
            AppEvent::Focused(id) => self.instance.note_focus(id),
            AppEvent::Closed(id) => self.closed(id),
            AppEvent::NewWindow(req) => {
                let _ = self.new_window(Some(req), None);
            }
            AppEvent::Detached(tab) => {
                let _ = self.new_window(None, Some(tab));
            }
            AppEvent::Notify(n, hwnd) => self.notify(&n, hwnd),
            AppEvent::OpenSettings => self.open_settings(),
            AppEvent::ShowAbout => self.show_about(),
            AppEvent::SettingChange => self.appearance(),
            AppEvent::ShowPanel(model) => self.show_panel(&model),
            AppEvent::ClosePanel(plugin, panel) => self.close_panel(&plugin, &panel),
            AppEvent::Quit(from) => self.quit(from),
            AppEvent::QuitAll(choice) => self.quit_all(choice),
        }
    }

    // --------------------------------------------------------------- quit

    /// `quit`: every window closes, with one question at most for all of
    /// them. What is asked and what each window then does is the core's
    /// (`quit_plan`, `TerminalWindow::quit_close`); the window the action
    /// ran in shows the question.
    fn quit(&mut self, from: isize) {
        let states: Vec<_> = self
            .windows
            .iter()
            .filter_map(|(_, w)| w.with(|s, _| s.close_state()).flatten())
            .collect();
        match crabitty_core::quit_plan(&states) {
            crabitty_core::QuitPlan::Close => self.quit_all(None),
            plan => {
                let asker = self
                    .windows
                    .iter()
                    .find(|(_, w)| sys::hwnd_raw(w.hwnd) == from)
                    .map(|(_, w)| w.clone())
                    .or_else(|| self.most_recent());
                if let Some(w) = asker {
                    let hwnd = w.hwnd;
                    w.with(|s, _| s.ask_quit(hwnd, plan));
                }
            }
        }
    }

    /// Gives every window its part of the quit.
    fn quit_all(&mut self, choice: Option<crabitty_core::CloseChoice>) {
        let windows: Vec<_> = self.windows.iter().map(|(_, w)| w.clone()).collect();
        for w in windows {
            let hwnd = w.hwnd;
            w.with(|s, d| s.quit_close(hwnd, d, choice));
        }
    }

    // ------------------------------------------------------------ plugins

    /// Where plugin UI events go: the process's bridge.
    fn plugin_sink(&self) -> plugin_panel::Sink {
        let process = self.instance.process_state().clone();
        Rc::new(move |plugin: &str, event| {
            process.with_plugin_bridge(|b| b.ui_event(plugin, event));
        })
    }

    /// The plugin's attribution.
    fn who(&self, plugin: &str) -> crabitty_core::plugin_ui::Attribution {
        let summary = self
            .instance
            .process_state()
            .with_plugin_bridge(|b| b.contributions())
            .and_then(|c| c.plugins.iter().find(|s| s.id == plugin).cloned());
        crabitty_core::plugin_ui::attribution_parts(summary.as_ref(), plugin)
    }

    /// Opens or replaces a plugin panel.
    fn show_panel(&mut self, model: &crabitty_core::plugins::PanelModel) {
        self.panels.retain(|(_, w)| sys::is_window(w.hwnd));
        let who = self.who(&model.plugin);
        let key = (model.plugin.clone(), model.panel.clone());
        if let Some((_, w)) = self.panels.iter().find(|(k, _)| *k == key) {
            let hwnd = w.hwnd;
            w.with(|p, _| p.replace(hwnd, model, &who));
            sys::shell::foreground(hwnd);
            return;
        }
        if self.panel_class.is_none() {
            sys::ui::init_controls();
            self.panel_class = plugin_panel::register().ok();
        }
        let sink = self.plugin_sink();
        let Some(class) = &self.panel_class else {
            return;
        };
        if let Some(w) = plugin_panel::open(class, model, &who, sink) {
            self.panels.push((key, w));
        }
    }

    /// Closes a panel the plugin closed (no `PanelClosed` goes back:
    /// `DestroyWindow` sends no `WM_CLOSE`).
    fn close_panel(&mut self, plugin: &str, panel: &str) {
        let key = (plugin.to_owned(), panel.to_owned());
        if let Some(i) = self.panels.iter().position(|(k, _)| *k == key) {
            let (_, w) = self.panels.swap_remove(i);
            if sys::is_window(w.hwnd) {
                sys::destroy(w.hwnd);
            }
        }
    }

    /// After the first frame of the first window (spec 19.1: nothing of
    /// this before it): the process's config watcher and cache verifier,
    /// the system appearance, and the single-instance server.
    fn first_frame(&mut self, id: WindowId) {
        if self.started {
            return;
        }
        let Some(win) = self.window(id) else { return };
        let Some(Some((info, config, faces))) = win.with(|s, _| {
            let t = s.terminal_mut()?;
            Some((t.take_startup_info()?, t.config().clone(), t.cached_faces()))
        }) else {
            return;
        };
        self.started = true;
        let mode = config.instance.mode;
        if let Err(e) = self.instance.start_config_service(
            info,
            config,
            faces,
            Arc::clone(&self.waker) as Arc<dyn Waker>,
        ) {
            eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
        }
        self.appearance();
        // Which prompt this process can show (TaskDialogIndirect needs the
        // manifest's ComCtl32 6), in the trace for CI and the checklist.
        trace::set_info("prompt", format!("{:?}", sys::dialogs::prompt_kind()));
        self.serve(mode);
    }

    /// Spec 10: serve the bound pipe, unless the loaded configuration says
    /// `instance.mode = "multiple"` (then the endpoint is released).
    fn serve(&mut self, mode: InstanceMode) {
        let Some(listener) = self.listener.take() else {
            return;
        };
        if mode == InstanceMode::Multiple {
            drop(listener);
            return;
        }
        let target = sys::hwnd_raw(self.hwnd);
        // `OpenSession` (IPC version 2, remote-sessions 8.3) and the
        // requests about the plain windows (version 3) are queued for
        // `ipc`.
        let options = crabitty_ipc::ServeOptions {
            sessions: true,
            windows: true,
            ..crabitty_ipc::ServeOptions::default()
        };
        match listener.serve_with(env!("CARGO_PKG_VERSION"), options, move || {
            sys::post_message(target, WM_APP_IPC);
        }) {
            Ok(server) => {
                trace::mark("ipc_listening");
                self.server = Some(server);
            }
            Err(e) => eprintln!(
                "{}: single-instance server: {e}",
                crabitty_brand::BINARY_NAME
            ),
        }
    }

    /// Spec 9.5: `AppsUseLightTheme`, after the first frame and on change.
    fn appearance(&mut self) {
        let dark = appearance::prefers_dark(sys::shell::apps_use_light_theme());
        self.instance.set_prefers_dark(dark);
    }

    fn closed(&mut self, id: WindowId) {
        self.windows.retain(|(w, _)| *w != id);
        self.mapping.retain(|w| *w != id);
        let last = self.instance.remove_window(id);
        if last || self.windows.is_empty() {
            if let Some(s) = self.server.take() {
                s.shutdown();
            }
            self.listener = None;
            self.instance.shutdown();
            if let Some(w) = self.settings.take() {
                sys::destroy(w.hwnd);
            }
            if let Some(w) = self.about.take() {
                sys::destroy(w.hwnd);
            }
            sys::post_quit(0);
        }
    }

    /// Reloads of the process's configuration reach every window.
    fn reloads(&mut self) {
        let events = self.instance.take_reloads();
        if events.is_empty() {
            return;
        }
        for (_, w) in &self.windows {
            let hwnd = w.hwnd;
            for ev in &events {
                let ev = ev.clone();
                w.with(|s, d| s.reload(hwnd, d, ev));
            }
        }
        self.refresh_settings();
    }

    // ------------------------------------------------------------ windows

    /// Opens a window for `request` (profile, command, directory) or around
    /// a detached tab, sharing the GPU device of an existing window. The
    /// window takes the process's configuration; its first pane comes from
    /// `Startup::spawn_pane` with `WindowRequest::launch_options`, which
    /// applies the profile (`profile::pane_config`) and shell integration
    /// (`env::pane_command`) as for the first window. The window is
    /// attached to the instance before its first frame.
    fn new_window(
        &mut self,
        request: Option<WindowRequest>,
        detached: Option<DetachedTab>,
    ) -> Option<WindowId> {
        let request = request.unwrap_or_default();
        // The configuration in force with the profile applied and the
        // cached primary face; a moved tab keeps its window's
        // configuration (its panes keep their profiles).
        let mut startup = match self.instance.startup_for(&request) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{}: cannot open a window: {e}", crabitty_brand::BINARY_NAME);
                return None;
            }
        };
        if let Some(tab) = &detached {
            startup.config = tab.config().clone();
        }
        let waker = Arc::new(WinWaker::default());
        let mut launch = request.launch_options();
        launch.session.clone_from(&request.session);
        // A session window spawns nothing locally (remote-sessions 10).
        let session = match &detached {
            Some(_) => None,
            None => crabitty_core::instance::launch_session(&launch, &startup.config),
        };
        let pane = match &detached {
            Some(_) => None,
            None if session.is_some() => Some(TerminalWindow::session_placeholder(
                &startup.config,
                "",
                Arc::clone(&waker) as Arc<dyn Waker>,
            )),
            None => Some(
                match startup.spawn_pane(&launch, &[], Arc::clone(&waker) as Arc<dyn Waker>) {
                    Ok(p) => p,
                    Err(e) => {
                        startup.failed_pane(&launch, &e, Arc::clone(&waker) as Arc<dyn Waker>)
                    }
                },
            ),
        };
        let ctx = self
            .windows
            .iter()
            .find_map(|(_, w)| w.with(|s, _| s.shared_gpu()).flatten())?;
        let shell = Shell::new(Arc::clone(&waker), None, Rc::clone(&self.link), self.build);
        let win = self
            .class
            .create(
                crabitty_brand::PRODUCT_NAME,
                window::STYLE,
                window::EX_STYLE,
                shell,
            )
            .ok()?;
        let hwnd = win.hwnd;
        waker.set_target(hwnd);
        let dpi = sys::dpi_for_window(hwnd);
        let scale = geometry::scale_for_dpi(dpi);
        let Ok(fonts) = startup.load_fonts(scale) else {
            sys::destroy(hwnd);
            return None;
        };
        let (cw, ch) = super::client_for_grid(&startup, &fonts, scale);
        let (ww, wh) = sys::window_size_for_client_drawn(cw, ch, dpi);
        sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
        let (w, h) = sys::client_size(hwnd);
        let surface = geometry::surface(w, h, dpi);
        let mut terminal = match (detached, pane) {
            (Some(tab), _) => {
                let renderer = Renderer::new(
                    fonts,
                    crabitty_core::apply::render_options(&startup.config),
                    surface,
                );
                TerminalWindow::from_detached_tab(
                    startup.config,
                    tab,
                    renderer,
                    Arc::clone(&waker) as Arc<dyn Waker>,
                )
            }
            (None, Some(pane)) => TerminalWindow::create_with_fonts(startup, pane, fonts, surface),
            (None, None) => return None,
        };
        let id = self.instance.attach(&mut terminal);
        // The process's services were started by the first window.
        let _ = terminal.take_startup_info();
        let gpu = match Gpu::new(hwnd, ctx, w.max(1), h.max(1)) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
                self.instance.remove_window(id);
                terminal.shutdown();
                sys::destroy(hwnd);
                return None;
            }
        };
        win.with(|s, d| s.attach(hwnd, terminal, gpu, d));
        if let Some(r) = &session {
            win.with(|s, d| s.open_session(hwnd, d, r));
        }
        sys::show(hwnd);
        sys::shell::foreground(hwnd);
        self.windows.push((id, win));
        Some(id)
    }

    // --------------------------------------------------------------- IPC

    /// The configuration in force, for requests from other launches.
    fn config_in_force(&self) -> Option<Config> {
        self.instance
            .process_state()
            .config()
            .current()
            .or_else(|| self.recent_config())
    }

    /// Spec 10.3/10.4: every queued request, in order (the order within
    /// one is in the module documentation).
    fn ipc(&mut self) {
        // Session windows (`attach --window`): reply first (100 ms), the
        // connector attaches on its own thread.
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_session) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            let request = crabitty_core::instance::session_request(&inc.request);
            inc.reply(Response::Done);
            if let Some(id) = self.new_window(Some(request), None) {
                self.mapping.push(id);
            }
        }
        // The plain windows: the list; none is handed over on this
        // system, and the answer says so.
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_windows) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            let facts: Vec<reach::WindowFacts> = self
                .windows
                .iter()
                .filter_map(|(_, w)| {
                    w.with(|s, _| s.terminal().map(|t| t.reach_facts()))
                        .flatten()
                })
                .collect();
            let answer = match &inc.request {
                WindowsRequest::List => reach::listing(&facts),
                // The in-terminal client that asks is not built for this
                // system, and the parents of a process are not read here.
                WindowsRequest::Inside => Response::Inside(false),
                WindowsRequest::Promote(p) => Response::Failed(
                    match reach::pick(
                        &facts,
                        p.window.as_deref(),
                        p.nested,
                        inc.peer_pid,
                        &reach::parent_of,
                    ) {
                        Ok(_) => reach::ONLY_ON_LINUX.to_owned(),
                        Err(why) => why,
                    },
                ),
            };
            inc.reply(answer);
        }
        loop {
            let Some(inc) = self.server.as_ref().and_then(Server::try_next) else {
                return;
            };
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            match inc.request.clone() {
                InstanceRequest::Activate { .. } => {
                    inc.reply(Response::Done);
                    if let Some(w) = self.most_recent() {
                        sys::shell::foreground(w.hwnd);
                    }
                }
                InstanceRequest::Open(open) => {
                    let Some(config) = self.config_in_force() else {
                        inc.reply(Response::Failed("no window is open".into()));
                        continue;
                    };
                    // The core's checks: an unknown profile or an
                    // unusable directory fails here, and nothing is
                    // opened or spawned, so the reply never waits for a
                    // pane spawn (REPLY_TIMEOUT is 100 ms).
                    match self.instance.check_open(&open, &config) {
                        Err(m) => inc.reply(Response::Failed(m)),
                        Ok(target) => {
                            inc.reply(Response::Done);
                            self.open(target);
                        }
                    }
                }
            }
        }
    }

    /// Realises a checked request: a tab through the target window's own
    /// `TerminalWindow::open_request` (then raised), or a new window.
    fn open(&mut self, target: OpenTarget) {
        let req = match target {
            OpenTarget::Tab(id, req) => {
                let opened = self.window(id).and_then(|w| {
                    let hwnd = w.hwnd;
                    w.with(|s, d| s.open_request(hwnd, d, &req)).flatten()
                });
                match opened {
                    Some(Ok(_)) => {
                        if let Some(w) = self.window(id) {
                            sys::shell::foreground(w.hwnd);
                            mark_mapped(id);
                        }
                        return;
                    }
                    Some(Err(e)) => {
                        eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
                        return;
                    }
                    // The window could not take part (busy in a modal
                    // loop, gone, or not attached yet): a new window.
                    None => WindowRequest {
                        as_tab: false,
                        ..req
                    },
                }
            }
            OpenTarget::NewWindow(req) => req,
        };
        if let Some(id) = self.new_window(Some(req), None) {
            self.mapping.push(id);
        }
    }

    // ------------------------------------------------------- notifications

    /// Spec 11.4: register the AUMID per user on the first toast, show it,
    /// remember its tag; any failure flashes the taskbar button instead.
    fn notify(&mut self, n: &DesktopNotification, hwnd: isize) {
        let toasts = self.toasts.get_or_insert_with(|| {
            if !toast::aumid_is_valid(toast::aumid()) {
                return None;
            }
            let registered = sys::shell::hkcu_set_strings(
                &toast::registration_key(),
                &[("DisplayName", toast::display_name())],
            );
            trace::set_info("toast_aumid_registered", registered.to_string());
            sys::toast::Toasts::new(toast::aumid()).ok()
        });
        let shown = match toasts {
            Some(t) => {
                let tag = self.tags.tag_for(n);
                let clicks = Arc::clone(&self.clicks);
                let target = sys::hwnd_raw(self.hwnd);
                t.show(
                    &toast::toast_xml(n),
                    &tag,
                    toast::GROUP,
                    toast::delivery(n.urgency),
                    Arc::new(move |args: String| {
                        if let Some(id) = toast::parse_launch_arg(&args)
                            && let Ok(mut q) = clicks.lock()
                        {
                            q.push_back(id);
                            sys::post_message(target, WM_APP_TOAST);
                        }
                    }),
                )
                .is_ok()
            }
            None => false,
        };
        if !shown {
            sys::flash(sys::hwnd_from_raw(hwnd));
        }
    }

    fn toast_clicks(&mut self) {
        let ids: Vec<NotificationId> = match self.clicks.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        for id in ids {
            let Some((wid, _, _)) = self.instance.resolve_notification(id) else {
                continue;
            };
            let Some(w) = self.window(wid) else { continue };
            let hwnd = w.hwnd;
            if w.with(|s, d| s.notification_clicked(hwnd, d, id)) == Some(true) {
                sys::shell::foreground(hwnd);
            }
        }
    }

    // ------------------------------------------------ settings and About

    /// What the settings window shows: the core's model of the
    /// configuration in force (each value's source read from the files
    /// now), the user file it writes, and the theme names.
    fn settings_input(&self) -> settings::Input {
        settings::Input {
            model: self.instance.settings_model(),
            user_config: self.instance.user_config_path(),
            themes: self
                .instance
                .process_state()
                .themes()
                .map(|l| l.iter().map(|t| t.name.clone()).collect())
                .unwrap_or_default(),
            process: self.instance.process_state().clone(),
            admin: self.plugin_admin.clone(),
            disabled: self
                .config_in_force()
                .map(|c| c.plugins.disabled)
                .unwrap_or_default(),
        }
    }

    /// `Host::open_settings`: this shell has a settings window (spec 12).
    fn open_settings(&mut self) {
        if let Some(w) = &self.settings
            && sys::is_window(w.hwnd)
        {
            sys::shell::foreground(w.hwnd);
            return;
        }
        let input = self.settings_input();
        if self.settings_class.is_none() {
            sys::ui::init_controls();
            self.settings_class = settings::register().ok();
        }
        let Some(class) = &self.settings_class else {
            return;
        };
        self.settings = settings::open(class, input);
    }

    fn refresh_settings(&mut self) {
        let Some(w) = self.settings.clone() else {
            return;
        };
        if !sys::is_window(w.hwnd) {
            self.settings = None;
            return;
        }
        let input = self.settings_input();
        let hwnd = w.hwnd;
        w.with(|s, _| s.refresh(hwnd, input));
    }

    /// `Host::show_about`: the About dialog (spec 17).
    fn show_about(&mut self) {
        if let Some(w) = &self.about
            && sys::is_window(w.hwnd)
        {
            sys::shell::foreground(w.hwnd);
            return;
        }
        if self.about_class.is_none() {
            self.about_class = about::register().ok();
        }
        let Some(class) = &self.about_class else {
            return;
        };
        self.about = about::open(class);
    }
}

impl WindowProc for App {
    type Deferred = ();

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        let zero = Some(LRESULT(0));
        match msg {
            WM_APP_EVENT => {
                self.events();
                zero
            }
            WM_TIMER if wparam.0 == RETRY_TIMER => {
                sys::kill_timer(hwnd, RETRY_TIMER);
                self.events();
                zero
            }
            WM_APP_WAKE => {
                self.waker_ack();
                self.reloads();
                zero
            }
            WM_APP_IPC => {
                self.ipc();
                zero
            }
            WM_APP_TOAST => {
                self.toast_clicks();
                zero
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}

impl App {
    fn waker_ack(&self) {
        self.waker.acknowledge();
    }
}

/// `window_mapped` (spec 19.2, the warm path's server side), with the
/// window's id.
fn mark_mapped(id: WindowId) {
    trace::mark_with(
        "window_mapped",
        &[trace::Field::Int(
            "window",
            i64::try_from(id.0).unwrap_or(i64::MAX),
        )],
    );
}
