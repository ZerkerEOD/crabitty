//! The process: every terminal window, the core's [`Instance`], the
//! single-instance server, the menu bar's commands, About, and quitting
//! (daily-driver spec 3.1, 10, 17).
//!
//! Windows talk to the process through [`send`]: an [`AppEvent`] queued and
//! handled from the main queue, never inside a window's borrow, so no
//! window's state is borrowed while the process runs and the process
//! borrows one window at a time through `window::with_shell`.
//!
//! Every window comes into being through [`App::new_window`] (or, for the
//! first, `mac::run_with_instance` through the same [`open_window`]):
//! whether it is a session of the session daemon is decided
//! by the core (`instance::launch_session`, which asks
//! `instance::window_birth`), with the origin the request carries: the
//! launch, New Window, a new tab of an ordinary window that becomes a
//! window, a tab moved out of a session window. A tab moved out of an
//! ordinary window keeps running in this process (`from_detached_tab`).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_config::model::InstanceMode;
use crabitty_core::instance::reach;
use crabitty_core::instance::{Instance, OpenTarget, WindowRequest};
use crabitty_core::layout::WindowId;
use crabitty_core::render::Renderer;
use crabitty_core::{
    CloseChoice, DetachedTab, ExitAfter, Pane, Startup, TerminalWindow, Waker, trace,
};
use crabitty_ipc::{InstanceRequest, Listener, Response, Server, WindowsRequest};
use crabitty_render_wgpu::GpuContext;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

use super::view::{TerminalView, WindowDelegate};
use super::window::{self, MacWaker, Shell, WinCell};
use super::{menu, sys};
use crate::geometry;

/// What a window tells the process. A few at a time, in a queue that is
/// emptied at once.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum AppEvent {
    /// A window presented its first frame.
    FirstFrame(WindowId),
    /// A window gained the keyboard.
    Focused(WindowId),
    /// A window closed.
    Closed(WindowId),
    /// `Host::request_window`.
    NewWindow(WindowRequest),
    /// `Host::move_tab_to_new_window`.
    Detached(Box<DetachedTab>),
    /// `Host::show_about`.
    ShowAbout,
    /// `Host::quit`, from window `key`.
    Quit(u64),
    /// The quit question was answered: `Some(choice)` closes every window
    /// with it, `None` keeps them.
    QuitAnswered(Option<Option<CloseChoice>>),
    /// Close all ended the sessions: every window closes as it says.
    CloseAllForEndAll,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<AppEvent>> = const { RefCell::new(VecDeque::new()) };
    static QUEUED: Cell<bool> = const { Cell::new(false) };
    static DELEGATE: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
    static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
}

/// A key for a new window (0 is the process).
pub(crate) fn next_key() -> u64 {
    NEXT_KEY.with(|k| {
        let v = k.get();
        k.set(v + 1);
        v
    })
}

/// The application delegate (the menus' target).
pub(crate) fn delegate() -> Option<Retained<AnyObject>> {
    DELEGATE.with(|d| d.borrow().clone())
}

/// Keeps the application delegate for the process.
pub(crate) fn set_delegate(d: Retained<AnyObject>) {
    DELEGATE.with(|x| *x.borrow_mut() = Some(d));
}

/// Installs the process state.
pub(crate) fn install(app: App) {
    APP.with(|a| *a.borrow_mut() = Some(app));
}

/// Takes the process state (at the end).
pub(crate) fn uninstall() -> Option<App> {
    APP.with(|a| a.borrow_mut().take())
}

/// Whether the process state is installed (it may be busy).
pub(crate) fn installed() -> bool {
    APP.with(|a| a.try_borrow().map_or(true, |a| a.is_some()))
}

/// Runs `f` with the process state.
pub(crate) fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

/// Queues `event` for the process.
pub(crate) fn send(event: AppEvent) {
    QUEUE.with(|q| q.borrow_mut().push_back(event));
    if !QUEUED.with(|q| q.replace(true)) {
        DispatchQueue::main().exec_async(events);
    }
}

fn events() {
    QUEUED.with(|q| q.set(false));
    loop {
        let Some(e) = QUEUE.with(|q| q.borrow_mut().pop_front()) else {
            return;
        };
        if with_app(|a| a.event(e)).is_none() {
            return;
        }
    }
}

/// The process's waker fired (configuration reloads).
pub(crate) fn process_wake() {
    with_app(App::reloads);
}

/// A menu bar item was chosen.
pub(crate) fn menu_item(tag: isize) {
    let Some(id) = menu::action_of(tag) else {
        return;
    };
    let Ok(action) = ActionRef::parse(id) else {
        return;
    };
    // The settings window or the theme chooser is in front: editing and
    // closing are theirs.
    if super::controls::panel_action(id) {
        return;
    }
    match window::key_cell() {
        Some(c) => window::perform(c.key, &action),
        // No window: only quitting and a new window make sense.
        None if id == "quit" => sys::stop(&sys::app()),
        None if id == "new_window" => send(AppEvent::NewWindow(WindowRequest::default())),
        None => {}
    }
}

/// `applicationShouldTerminate:` (the Dock's Quit, logging out): true to
/// end now (no window is open); otherwise the windows are asked as for
/// Quit and the process ends with the last of them.
pub(crate) fn terminate_requested() -> bool {
    match window::key_cell() {
        None => true,
        Some(c) => {
            send(AppEvent::Quit(c.key));
            false
        }
    }
}

/// The process state.
pub(crate) struct App {
    instance: Instance,
    /// Each window's id and key.
    ids: Vec<(WindowId, u64)>,
    waker: Arc<MacWaker>,
    listener: Option<Listener>,
    server: Option<Server>,
    started: bool,
    /// Windows opened for another launch, until their first frame.
    mapping: Vec<WindowId>,
    exit_after: Option<ExitAfter>,
    /// Requests from other launches for a window to become a session,
    /// answered once the outcome is known or the wait is over.
    promotes: reach::Pending<crabitty_ipc::Replier>,
    /// A look at the waiting requests is scheduled.
    promote_poll: bool,
}

/// How often the waiting hand-over requests are looked at.
const PROMOTE_POLL: Duration = Duration::from_millis(100);

/// The scheduled look at the waiting hand-over requests. When the process
/// state is busy this instant, it looks again a moment later.
fn promote_tick() {
    let done = with_app(|a| {
        a.promote_poll = false;
        a.answer_promotes();
    });
    if done.is_none() && installed() {
        schedule_promote_tick();
    }
}

fn schedule_promote_tick() {
    match DispatchTime::try_from(PROMOTE_POLL) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, promote_tick);
        }
        Err(()) => DispatchQueue::main().exec_async(promote_tick),
    }
}

impl App {
    pub(crate) fn new(listener: Option<Listener>, exit_after: Option<ExitAfter>) -> Self {
        Self {
            instance: Instance::new(),
            ids: Vec::new(),
            waker: MacWaker::new(0),
            listener,
            server: None,
            started: false,
            mapping: Vec::new(),
            exit_after,
            promotes: reach::Pending::default(),
            promote_poll: false,
        }
    }

    /// Registers a terminal before its first frame.
    pub(crate) fn attach(&mut self, terminal: &mut TerminalWindow, key: u64) -> WindowId {
        let id = self.instance.attach(terminal);
        self.ids.push((id, key));
        id
    }

    fn key_of(&self, id: WindowId) -> Option<u64> {
        self.ids.iter().find(|(w, _)| *w == id).map(|(_, k)| *k)
    }

    /// The terminal window in front for the settings window: the one with
    /// the keyboard, else the one that had it last (the settings window
    /// itself has the keyboard while it is used), else the last opened.
    pub(crate) fn front_terminal(&self) -> Option<u64> {
        let cells = window::cells();
        cells
            .iter()
            .find(|c| sys::is_key(&c.window))
            .map(|c| c.key)
            .or_else(|| self.instance.most_recent().and_then(|id| self.key_of(id)))
            .or_else(|| cells.last().map(|c| c.key))
    }

    /// The window that has the keyboard, else the most recent.
    fn recent_key(&self) -> Option<u64> {
        window::key_cell()
            .map(|c| c.key)
            .or_else(|| self.instance.most_recent().and_then(|id| self.key_of(id)))
    }

    fn event(&mut self, e: AppEvent) {
        match e {
            AppEvent::FirstFrame(id) => {
                if let Some(i) = self.mapping.iter().position(|w| *w == id) {
                    self.mapping.swap_remove(i);
                    mark_mapped(id);
                }
                self.first_frame(id);
                if let Some(key) = self.key_of(id) {
                    // What plugins see of the window names its screen from
                    // the start.
                    super::place::report(key);
                    super::restore::window_shown(key);
                    super::layouts::window_shown(key);
                    super::project::first_frame(key);
                }
            }
            AppEvent::Focused(id) => self.instance.note_focus(id),
            AppEvent::Closed(id) => self.closed(id),
            AppEvent::NewWindow(req) => {
                let _ = self.new_window(Some(req), None);
            }
            AppEvent::Detached(tab) => {
                let _ = self.new_window(None, Some(*tab));
            }
            AppEvent::ShowAbout => sys::about_panel(env!("CARGO_PKG_VERSION")),
            AppEvent::Quit(key) => self.quit(key),
            AppEvent::QuitAnswered(Some(choice)) => self.quit_all(choice),
            AppEvent::QuitAnswered(None) => {}
            AppEvent::CloseAllForEndAll => {
                for c in window::cells() {
                    window::with_shell(c.key, Shell::close_for_end_all);
                }
            }
        }
    }

    /// Quit: every window closes, with one question at most for all of
    /// them (`quit_plan`), asked in the window the command came from.
    fn quit(&mut self, from: u64) {
        let states: Vec<_> = window::cells()
            .iter()
            .filter_map(|c| window::with_shell(c.key, |s| s.close_state()).flatten())
            .collect();
        match crabitty_core::quit_plan(&states) {
            crabitty_core::QuitPlan::Close => self.quit_all(None),
            plan => {
                let asker = window::cell(from)
                    .map(|c| c.key)
                    .or_else(|| self.recent_key());
                if let Some(k) = asker {
                    window::with_shell(k, |s| s.ask_quit(plan));
                }
            }
        }
    }

    fn quit_all(&mut self, choice: Option<CloseChoice>) {
        for c in window::cells() {
            window::with_shell(c.key, |s| s.quit_close(choice));
        }
    }

    /// After the first frame of the first window (spec 19.1: nothing of
    /// this before it): the configuration watcher, the appearance, and the
    /// single-instance server.
    fn first_frame(&mut self, id: WindowId) {
        if self.started {
            return;
        }
        let Some(key) = self.key_of(id) else { return };
        // The configuration of the files, not the window's: a first window
        // with a profile's look would otherwise give that look to the
        // process's configuration, and from there to Settings and every
        // new window.
        let Some(Some((info, config, faces))) = window::with_shell(key, |s| {
            let t = s.terminal_mut()?;
            Some((
                t.take_startup_info()?,
                t.file_config().clone(),
                t.cached_faces(),
            ))
        }) else {
            return;
        };
        self.started = true;
        super::testing::first_frame();
        super::restore::after_first_frame();
        let mode = config.instance.mode;
        if let Err(e) = self.instance.start_config_service(
            info,
            config,
            faces,
            Arc::clone(&self.waker) as Arc<dyn Waker>,
        ) {
            super::notice::report(crate::notice::sentence(
                "the configuration is not followed",
                &e.to_string(),
            ));
        }
        self.instance.set_prefers_dark(Some(sys::prefers_dark()));
        self.serve(mode);
    }

    /// Serves the bound endpoint, unless `instance.mode = "multiple"`.
    fn serve(&mut self, mode: InstanceMode) {
        let Some(listener) = self.listener.take() else {
            return;
        };
        if mode == InstanceMode::Multiple {
            drop(listener);
            return;
        }
        let options = crabitty_ipc::ServeOptions {
            sessions: true,
            windows: true,
            layouts: true,
            ..crabitty_ipc::ServeOptions::default()
        };
        match listener.serve_with(env!("CARGO_PKG_VERSION"), options, move || {
            DispatchQueue::main().exec_async(|| {
                with_app(App::ipc);
            });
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

    fn closed(&mut self, id: WindowId) {
        if let Some(key) = self.key_of(id) {
            super::restore::window_closed(key);
            super::project::window_closed(key);
            window::offer_closed(key);
        }
        self.ids.retain(|(w, _)| *w != id);
        self.mapping.retain(|w| *w != id);
        let last = self.instance.remove_window(id);
        if last || self.ids.is_empty() {
            if let Some(s) = self.server.take() {
                s.shutdown();
            }
            self.listener = None;
            self.instance.shutdown();
            // A test that drives the app ends it itself, after it has looked
            // at what the last window left behind.
            if !super::testing::active() {
                sys::stop(&sys::app());
            }
        }
    }

    /// Reloads of the process's configuration reach every window.
    fn reloads(&mut self) {
        let events = self.instance.take_reloads();
        if events.is_empty() {
            return;
        }
        for c in window::cells() {
            for ev in &events {
                let ev = ev.clone();
                window::with_shell(c.key, |s| s.reload(ev));
            }
            super::look::apply(c.key);
        }
        if let Some(crabitty_config::ReloadEvent::Applied { config, .. }) = events
            .iter()
            .rfind(|e| matches!(e, crabitty_config::ReloadEvent::Applied { .. }))
        {
            // Outside the process's borrow: both write through it.
            let config = config.clone();
            super::controls::defer(move || {
                super::restore::config_reloaded(&config);
                super::project::config_reloaded(&config);
                // The menu bar's shortcuts follow `[keybinds]` at once.
                super::menu::rebuild(&config.keybinds);
            });
        }
        super::settings::config_reloaded();
        super::themes::config_reloaded();
    }

    /// Opens a window for `request` or around a detached tab, on the device
    /// of an open window.
    pub(crate) fn new_window(
        &mut self,
        request: Option<WindowRequest>,
        detached: Option<DetachedTab>,
    ) -> Option<WindowId> {
        self.open_new(request.unwrap_or_default(), detached, true)
    }

    /// [`new_window`](Self::new_window); `offer`: a project's layout file
    /// may be offered in it.
    fn open_new(
        &mut self,
        request: WindowRequest,
        detached: Option<DetachedTab>,
        offer: bool,
    ) -> Option<WindowId> {
        let mtm = MainThreadMarker::new()?;
        let mut startup = match self.instance.startup_for(&request) {
            Ok(s) => s,
            Err(e) => {
                super::notice::report(crate::notice::sentence(
                    "cannot open a window",
                    &e.to_string(),
                ));
                return None;
            }
        };
        if let Some(tab) = &detached {
            startup.config = tab.config().clone();
        }
        let ctx = window::cells()
            .iter()
            .find_map(|c| window::with_shell(c.key, |s| s.shared_gpu()).flatten())?;
        let key = next_key();
        let waker = MacWaker::new(key);
        let detached_none = detached.is_none();
        let mut launch = request.launch_options();
        launch.session.clone_from(&request.session);
        let content = match detached {
            Some(tab) => Content::Detached(Box::new(tab)),
            None => {
                let session = crabitty_core::instance::launch_session(&launch, &startup.config);
                let pane = first_pane(&startup, &launch, session.is_some(), &waker);
                Content::Pane(pane, session)
            }
        };
        let exit_after = self.exit_after;
        let offered = offer && detached_none && super::project::offered_for(&request);
        let id = open_window(mtm, self, key, startup, content, ctx, waker, exit_after)?;
        if offered {
            super::project::mark(key);
        }
        Some(id)
    }

    /// A window a plugin asked for (`mac::plugin_windows`): as
    /// [`new_window`](Self::new_window), but never offered a project's
    /// layout file. Returns its key.
    pub(crate) fn new_plugin_window(&mut self, request: WindowRequest) -> Option<u64> {
        let id = self.open_new(request, None, false)?;
        self.key_of(id)
    }

    /// The core's process state and windows.
    pub(crate) fn instance(&self) -> &Instance {
        &self.instance
    }

    /// The same, to change a setting.
    pub(crate) fn instance_mut(&mut self) -> &mut Instance {
        &mut self.instance
    }

    /// The configuration in force.
    pub(crate) fn config_now(&self) -> Option<crabitty_config::Config> {
        self.config_in_force()
    }

    /// A window that starts nothing by itself, filled by `fill` (a record
    /// of an earlier run); closed again when `fill` says it could not.
    /// Returns its key.
    pub(crate) fn open_filled(
        &mut self,
        request: WindowRequest,
        fill: impl FnOnce(&mut TerminalWindow, &mut dyn crabitty_core::Host) -> bool,
    ) -> Option<u64> {
        let mtm = MainThreadMarker::new()?;
        let startup = self.instance.startup_for(&request).ok()?;
        let ctx = window::cells()
            .iter()
            .find_map(|c| window::with_shell(c.key, |s| s.shared_gpu()).flatten())?;
        let key = next_key();
        let waker = MacWaker::new(key);
        let w = Arc::clone(&waker) as Arc<dyn Waker>;
        let pane = TerminalWindow::session_placeholder(&startup.config, "", w);
        let exit_after = self.exit_after;
        open_window(
            mtm,
            self,
            key,
            startup,
            Content::Pane(pane, None),
            ctx,
            waker,
            exit_after,
        )?;
        let filled = window::with_shell(key, |s| s.with_terminal(fill))
            .flatten()
            .unwrap_or(false);
        if !filled {
            window::with_shell(key, |s| s.with_terminal(|_, h| h.close(None)));
            return None;
        }
        Some(key)
    }

    /// A window attached to the session `request` names; with `record`,
    /// a restored window's own session, which falls back to its record.
    /// Returns its key.
    pub(crate) fn open_for_session(
        &mut self,
        request: WindowRequest,
        record: Option<crabitty_core::window_registry::WindowRecord>,
    ) -> Option<u64> {
        let req = request.clone();
        self.open_filled(request, move |t, h| {
            match &record {
                Some(r) => t.open_restored_session(h, &req, r),
                None => t.open_session_window(h, &req),
            }
            true
        })
    }

    // --------------------------------------------------------------- IPC

    fn config_in_force(&self) -> Option<crabitty_config::Config> {
        self.instance
            .process_state()
            .config()
            .current()
            .or_else(|| {
                // What the files say, without the window's profile look.
                let k = self.recent_key()?;
                window::with_shell(k, |s| s.terminal().map(|t| t.file_config().clone())).flatten()
            })
    }

    /// Every queued request of another launch, in order.
    fn ipc(&mut self) {
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_session) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            let request = crabitty_core::instance::session_request(&inc.request);
            inc.reply(Response::Done);
            if let Some(id) = self.new_window(Some(request), None) {
                self.mapping.push(id);
            }
        }
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_layout) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            // Outside the process's borrow: the apply opens windows.
            super::controls::defer(move || super::layouts::serve(inc));
        }
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_windows) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            self.serve_windows(inc);
        }
        self.answer_promotes();
        loop {
            let Some(inc) = self.server.as_ref().and_then(Server::try_next) else {
                return;
            };
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            match inc.request.clone() {
                InstanceRequest::Activate { .. } => {
                    inc.reply(Response::Done);
                    if let Some(c) = self.recent_key().and_then(window::cell) {
                        sys::present(&c.window);
                    }
                }
                InstanceRequest::Open(open) => {
                    let Some(config) = self.config_in_force() else {
                        inc.reply(Response::Failed("no window is open".into()));
                        continue;
                    };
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

    /// A request about the plain windows, as the GTK shell serves it: the
    /// list and whether the asker runs in one at once; a hand-over is
    /// started and answered when its outcome is known
    /// ([`App::answer_promotes`]), never by waiting here. Which window the
    /// asker runs in is read from the socket's peer and its parents, never
    /// from the message.
    fn serve_windows(&mut self, inc: crabitty_ipc::IncomingWindows) {
        let shown: Vec<(u64, reach::WindowFacts)> = window::cells()
            .iter()
            .filter_map(|c| {
                window::with_shell(c.key, |s| s.terminal().map(|t| (c.key, t.reach_facts())))
                    .flatten()
            })
            .collect();
        let facts: Vec<reach::WindowFacts> = shown.iter().map(|(_, f)| f.clone()).collect();
        let ask = match inc.request.clone() {
            WindowsRequest::List => {
                inc.reply(reach::listing(&facts));
                return;
            }
            WindowsRequest::Inside => {
                let peer = inc.peer_pid;
                inc.reply(reach::inside(&facts, peer, &reach::parent_of));
                return;
            }
            WindowsRequest::Promote(p) => p,
        };
        let started = reach::pick(
            &facts,
            ask.window.as_deref(),
            ask.nested,
            inc.peer_pid,
            &reach::parent_of,
        )
        .and_then(|id| {
            shown
                .iter()
                .find(|(_, f)| f.id == id)
                .and_then(|(key, _)| {
                    window::with_shell(*key, |s| {
                        s.with_terminal(|t, host| {
                            t.promote_for_request(host, ask.keep_open, ask.name.as_deref())
                        })
                    })
                    .flatten()
                })
                .unwrap_or_else(|| Err("the window is busy; try again".to_owned()))
        });
        match started {
            Err(why) => inc.reply(Response::Failed(why)),
            Ok(outcome) => {
                self.promotes.push(outcome, inc.replier(), Instant::now());
                self.answer_promotes();
            }
        }
    }

    /// Answers the hand-over requests whose outcome is known by now, or
    /// has been unknown for too long, and looks again shortly while any
    /// still waits.
    fn answer_promotes(&mut self) {
        if self.promotes.is_empty() {
            return;
        }
        for (replier, outcome) in self.promotes.ready(Instant::now()) {
            replier.reply(match outcome {
                Ok(name) => Response::Promoted(name),
                Err(why) => Response::Failed(why),
            });
        }
        if !self.promotes.is_empty() && !self.promote_poll {
            self.promote_poll = true;
            schedule_promote_tick();
        }
    }

    fn open(&mut self, target: OpenTarget) {
        let req = match target {
            OpenTarget::Tab(id, req) => {
                let opened = self
                    .key_of(id)
                    .and_then(|k| window::with_shell(k, |s| s.open_request(&req)).flatten());
                match opened {
                    Some(Ok(_)) => {
                        if let Some(c) = self.key_of(id).and_then(window::cell) {
                            sys::present(&c.window);
                            mark_mapped(id);
                        }
                        return;
                    }
                    Some(Err(e)) => {
                        super::notice::report(crate::notice::sentence("cannot open the tab", &e));
                        return;
                    }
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

    /// Shuts the process's services down (the last window closed, or the
    /// loop ended).
    pub(crate) fn shutdown(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
        self.instance.shutdown();
    }
}

/// What a new window shows. Made once per window and moved at once, so
/// its size does not matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Content {
    /// A pane (a session's placeholder when `Some` request).
    Pane(Pane, Option<WindowRequest>),
    /// A tab moved out of an ordinary window.
    Detached(Box<DetachedTab>),
}

/// The first pane of a window: a placeholder for a session window (which
/// spawns nothing here), else the program, else a pane that says why it
/// could not start.
pub(crate) fn first_pane(
    startup: &Startup,
    launch: &crabitty_core::LaunchOptions,
    session: bool,
    waker: &Arc<MacWaker>,
) -> Pane {
    let w = Arc::clone(waker) as Arc<dyn Waker>;
    if session {
        return TerminalWindow::session_placeholder(&startup.config, "", w);
    }
    match startup.spawn_pane(launch, &[], Arc::clone(&w)) {
        Ok(p) => p,
        Err(e) => startup.failed_pane(launch, &e, w),
    }
}

/// Makes, registers and shows window `key`. The first pane was spawned
/// before (the core's start-up order: the program starts before any
/// window exists).
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_window(
    mtm: MainThreadMarker,
    app: &mut App,
    key: u64,
    startup: Startup,
    content: Content,
    ctx: GpuContext,
    waker: Arc<MacWaker>,
    exit_after: Option<ExitAfter>,
) -> Option<WindowId> {
    let scale = geometry::scale(sys::main_screen_scale());
    let fonts = match startup.load_fonts(crabitty_core::Scale(scale as f32)) {
        Ok(f) => f,
        Err(e) => {
            super::notice::report(crate::notice::sentence(
                "cannot load the font",
                &e.to_string(),
            ));
            return None;
        }
    };
    // A restored window, or one of a layout file, opens at its own grid.
    let (pw, ph) = super::place::window_size(&startup, &fonts, scale);
    let (w, h) = (
        geometry::points(f64::from(pw), scale),
        geometry::points(f64::from(ph), scale),
    );
    let view = TerminalView::new(mtm, key, w, h);
    let delegate = WindowDelegate::new(mtm, key);
    let ns_window = sys::new_window(mtm, w, h, &view, &delegate);
    trace::mark("window_realized");
    // The real size (the screen may have limited it) and sharpness.
    let backing = geometry::scale(sys::backing_scale(&ns_window));
    let (vw, vh) = sys::view_size(&view);
    let surface = geometry::surface(vw, vh, backing);
    let (mut terminal, session) = match content {
        Content::Pane(pane, session) => (
            TerminalWindow::create_with_fonts(startup, pane, fonts, surface),
            session,
        ),
        Content::Detached(tab) => {
            let renderer = Renderer::new(
                fonts,
                crabitty_core::apply::render_options(&startup.config),
                surface,
            );
            (
                TerminalWindow::from_detached_tab(
                    startup.config,
                    *tab,
                    renderer,
                    Arc::clone(&waker) as Arc<dyn Waker>,
                ),
                None,
            )
        }
    };
    let id = app.attach(&mut terminal, key);
    // The process's services were started by the first window.
    if app.started {
        let _ = terminal.take_startup_info();
    }
    let backend = match window::backend_for(&view, ctx, surface.width, surface.height) {
        Ok(b) => b,
        Err(e) => {
            super::notice::report(crate::notice::sentence(
                "cannot make the window's surface",
                &e,
            ));
            app.instance.remove_window(id);
            app.ids.retain(|(w, _)| *w != id);
            terminal.shutdown();
            sys::close(&ns_window);
            return None;
        }
    };
    let mut shell = Shell::new(key, ns_window.clone(), view.clone(), waker, exit_after);
    shell.attach(terminal, backend);
    let min = (geometry::points(200.0, 1.0), geometry::points(100.0, 1.0));
    sys::set_content_min_size(&ns_window, min.0, min.1);
    window::register(std::rc::Rc::new(WinCell {
        key,
        window: ns_window.clone(),
        view,
        _delegate: delegate,
        shell: RefCell::new(shell),
    }));
    if let Some(request) = &session {
        window::with_shell(key, |s| s.open_session(request));
    }
    super::look::apply(key);
    sys::show(&ns_window);
    // Wakes that came before the window was registered.
    window::wake(key);
    window::schedule_draw(key);
    Some(id)
}

/// `window_mapped` with the window's id.
fn mark_mapped(id: WindowId) {
    trace::mark_with(
        "window_mapped",
        &[trace::Field::Int(
            "window",
            i64::try_from(id.0).unwrap_or(i64::MAX),
        )],
    );
}
