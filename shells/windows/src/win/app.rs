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
//! Two things need another window's answer at once and so cannot wait
//! for the process's turn: a tab handed to another window
//! (`Host::move_tab_to_window`, whose `Result` the core needs before it
//! goes on) and a tab drag (each move asks the window under the pointer).
//! For those the link keeps the terminal windows by id
//! ([`AppLink::window`]), without keeping them alive; a window reaches
//! another one through it and borrows that one's state for the call (a
//! window busy in a modal loop, or the asking window itself, is refused,
//! never borrowed twice).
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
//!
//! Work that waits (a plugin's window call looked at again, the next
//! window of a layout or of a restore, the answer of a hand-over) is kept
//! in a list of closures run from a timer of this window ([`App::after`]);
//! worker threads (lists of sessions, the look for a project's layout
//! file) hand their results back through a [`Mailbox`], which posts
//! `WM_APP_MAIL`.
//!
//! The windows of an earlier run (`restore`) and a project's layout file
//! (`project`) are offered in bars over a terminal window (`offer`), which
//! the process keeps.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_config::model::InstanceMode;
use crabitty_core::instance::reach;
use crabitty_core::instance::{Instance, OpenTarget, WindowRequest};
use crabitty_core::layout::WindowId;
use crabitty_core::notify::{DesktopNotification, NotificationId};
use crabitty_core::plugins::windows::WindowCall;
use crabitty_core::render::Renderer;
use crabitty_core::settings::effect::Facts;
use crabitty_core::{DetachedTab, Host, TerminalWindow, Waker, trace};
use crabitty_ipc::{InstanceRequest, Listener, Replier, Response, Server, WindowsRequest};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{WM_APP, WM_TIMER};

use super::sys::{self, WeakWindow, Window, WindowClass, WindowProc};
use super::window::{self, Gpu, Shell, WM_APP_WAKE, WinWaker};
use super::{
    about, help, layouts, offer, place, plugin_panel, plugin_windows, project, restore, settings,
};
use crate::{appearance, geometry, toast};

/// A queued [`AppEvent`].
pub(crate) const WM_APP_EVENT: u32 = WM_APP + 2;
/// The IPC server queued a request.
pub(crate) const WM_APP_IPC: u32 = WM_APP + 3;
/// A toast was clicked.
pub(crate) const WM_APP_TOAST: u32 = WM_APP + 4;
/// A worker thread handed a result back (`Mailbox`).
pub(crate) const WM_APP_MAIL: u32 = WM_APP + 6;
/// Retry of events that found a window busy.
const RETRY_TIMER: usize = 1;
/// Work that waits ([`App::after`]).
const LATER_TIMER: usize = 2;
/// How often the answers to hand-over requests are looked at while any
/// waits.
const PROMOTE_LOOK: Duration = Duration::from_millis(100);

/// Work for the process, run later from its own turn of the loop.
pub(crate) type Later = Box<dyn FnOnce(&mut App)>;
type MailItem = Box<dyn FnOnce(&mut App) + Send>;

/// Hands work from another thread to the process: queued, then
/// `WM_APP_MAIL` is posted to the process window.
#[derive(Clone)]
pub(crate) struct Mailbox {
    queue: Arc<Mutex<VecDeque<MailItem>>>,
    target: isize,
}

impl Mailbox {
    /// Queues `f` for the UI thread.
    pub(crate) fn send(&self, f: impl FnOnce(&mut App) + Send + 'static) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_back(Box::new(f));
        }
        sys::post_message(self.target, WM_APP_MAIL);
    }
}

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
    /// The settings window became the active window again: its notes
    /// follow what is true now (the window in front, the session daemon).
    SettingsActivated,
    /// `Host::show_about`.
    ShowAbout,
    /// `Host::open_help`, at the part named.
    OpenHelp(Option<String>),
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
    /// Close all ended the sessions: every window closes as it says.
    CloseAllForEndAll,
    /// `Host::plugin_window_call`: (plugin, token, call).
    PluginCall(String, u64, WindowCall),
    /// A window moved or changed size; `true` once the move is over (not
    /// in the middle of a drag).
    Moved(WindowId, bool),
    /// A button of an offer bar was clicked: (bar, button).
    OfferButton(u64, usize),
    /// A window woke with the folders its shells reported since the last
    /// time, and `true` when a session window got its first layout.
    Woke(WindowId, Vec<PathBuf>, bool),
    /// The question before an untrusted project layout file opens was
    /// answered: (its token, "Trust and Open").
    TrustAnswered(u64, bool),
    /// `Host::restore_windows`.
    RestoreWindows,
    /// `Host::show_offer`, from the window (raw handle): the question's
    /// id, its lines and its buttons.
    ShowOffer(isize, crabitty_core::PromptId, Vec<String>, Vec<String>),
    /// `Host::hide_offer`, from the window (raw handle): the question
    /// whose bar goes.
    HideOffer(isize, crabitty_core::PromptId),
    /// A tab drag ends outside every window, at this screen point: the
    /// window its tab becomes (the `Detached` queued right after) opens
    /// there.
    DropPoint(i32, i32),
}

/// The windows' handle on the process.
#[derive(Default)]
pub(crate) struct AppLink {
    hwnd: Cell<isize>,
    queue: RefCell<VecDeque<AppEvent>>,
    /// The terminal windows by id, as the process holds them, without
    /// keeping their state alive: a window that needs another window's
    /// answer at once (a tab handed over, a tab drag) reaches it here
    /// while the process itself is not running. Kept by the process as it
    /// takes windows in and lets them go.
    windows: RefCell<Vec<(WindowId, WeakWindow<Shell>)>>,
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

    /// Window `id` is one of the process's terminal windows from now on.
    fn register(&self, id: WindowId, win: &Window<Shell>) {
        let mut list = self.windows.borrow_mut();
        list.retain(|(w, _)| *w != id);
        list.push((id, win.downgrade()));
    }

    /// Window `id` is gone.
    fn forget(&self, id: WindowId) {
        self.windows.borrow_mut().retain(|(w, _)| *w != id);
    }

    /// The terminal window with id `id`, while it is open.
    pub(crate) fn window(&self, id: WindowId) -> Option<Window<Shell>> {
        let weak = self
            .windows
            .borrow()
            .iter()
            .find(|(w, _)| *w == id)
            .map(|(_, w)| w.clone())?;
        weak.upgrade().filter(|w| sys::is_window(w.hwnd))
    }

    /// The terminal window whose handle is `hwnd`, with its id.
    pub(crate) fn window_by_handle(&self, hwnd: HWND) -> Option<(WindowId, Window<Shell>)> {
        let (id, weak) = self
            .windows
            .borrow()
            .iter()
            .find(|(_, w)| w.hwnd == hwnd)
            .map(|(id, w)| (*id, w.clone()))?;
        Some((id, weak.upgrade()?))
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
    /// Work that waits, by when it is due.
    later: Vec<(Instant, Later)>,
    /// Work from worker threads.
    mail: Arc<Mutex<VecDeque<MailItem>>>,
    /// The grid and tabs the next window opens with (`place::Size`).
    next_size: Option<place::Size>,
    /// Hand-over requests waiting for their outcome.
    promotes: reach::Pending<Replier>,
    /// The look at `promotes` is scheduled.
    promote_look: bool,
    /// Offer bars on screen (`offer`).
    offers: Vec<offer::Bar>,
    /// Their window class, registered at the first bar.
    bar_class: Option<WindowClass<offer::BarWin>>,
    /// The id of the last bar.
    bar_id: u64,
    /// Where a tab drag ended outside every window, for the window the
    /// tab becomes; dropped after the turn that brought it.
    drop_point: Option<(i32, i32)>,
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
            later: Vec::new(),
            mail: Arc::new(Mutex::new(VecDeque::new())),
            next_size: None,
            promotes: reach::Pending::default(),
            promote_look: false,
            offers: Vec::new(),
            bar_class: None,
            bar_id: 0,
            drop_point: None,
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
        self.link.register(id, &win);
        self.windows.push((id, win));
    }

    /// The window with id `id`.
    pub(crate) fn window(&self, id: WindowId) -> Option<Window<Shell>> {
        self.windows
            .iter()
            .find(|(w, _)| *w == id)
            .map(|(_, w)| w.clone())
    }

    /// The open windows, oldest first.
    pub(crate) fn window_ids(&self) -> Vec<WindowId> {
        self.windows.iter().map(|(id, _)| *id).collect()
    }

    /// The handle of window `id`.
    pub(crate) fn hwnd_of(&self, id: WindowId) -> Option<HWND> {
        self.windows
            .iter()
            .find(|(w, _)| *w == id)
            .map(|(_, w)| w.hwnd)
    }

    /// Runs `f` with window `id`'s terminal and host, then the window's
    /// deferred work. `None` when the window is gone, busy or not attached.
    pub(crate) fn with_terminal<R>(
        &self,
        id: WindowId,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host) -> R,
    ) -> Option<R> {
        let w = self.window(id)?;
        let hwnd = w.hwnd;
        w.with(|s, d| s.with_terminal(hwnd, d, f)).flatten()
    }

    /// The core's process state and windows.
    pub(crate) fn instance(&self) -> &Instance {
        &self.instance
    }

    /// The same, to change a setting (`Instance::apply_setting`).
    pub(crate) fn instance_mut(&mut self) -> &mut Instance {
        &mut self.instance
    }

    /// The windows' handle on this process (an offer bar's clicks).
    pub(crate) fn link(&self) -> Rc<AppLink> {
        Rc::clone(&self.link)
    }

    /// The most recently focused window that is open, else the newest.
    pub(crate) fn recent_id(&self) -> Option<WindowId> {
        self.instance
            .most_recent()
            .filter(|id| self.windows.iter().any(|(w, _)| w == id))
            .or_else(|| self.windows.last().map(|(id, _)| *id))
    }

    /// A new offer bar's id.
    pub(crate) fn next_bar_id(&mut self) -> u64 {
        self.bar_id += 1;
        self.bar_id
    }

    /// The offer bar's window class, registered at its first use.
    pub(crate) fn bar_class(&mut self) -> Option<&WindowClass<offer::BarWin>> {
        if self.bar_class.is_none() {
            self.bar_class = offer::register().ok();
        }
        self.bar_class.as_ref()
    }

    /// The offer bars on screen.
    pub(crate) fn offers(&self) -> &[offer::Bar] {
        &self.offers
    }

    /// The same, to add or take away a bar.
    pub(crate) fn offers_mut(&mut self) -> &mut Vec<offer::Bar> {
        &mut self.offers
    }

    /// The configuration in force.
    pub(crate) fn config_now(&self) -> Option<Config> {
        self.config_in_force()
    }

    /// The next window opened is sized for `grid` (else the configured
    /// size) and `tabs` tabs.
    pub(crate) fn size_next(&mut self, grid: Option<(u16, u16)>, tabs: usize) {
        self.next_size = Some((grid, tabs));
    }

    /// Drops a size [`size_next`](Self::size_next) asked for that no
    /// window took.
    pub(crate) fn forget_next(&mut self) {
        self.next_size = None;
    }

    // ------------------------------------------------------------ later

    /// Runs `f` after `d`, from this window's timer.
    pub(crate) fn after(&mut self, d: Duration, f: impl FnOnce(&mut App) + 'static) {
        let at = Instant::now() + d;
        let earliest = self.later.iter().map(|(t, _)| *t).min();
        self.later.push((at, Box::new(f)));
        if earliest.is_none_or(|e| at < e) {
            self.arm_later(at);
        }
    }

    /// Runs `f` on a later turn of the loop.
    pub(crate) fn soon(&mut self, f: impl FnOnce(&mut App) + 'static) {
        self.after(Duration::ZERO, f);
    }

    fn arm_later(&self, at: Instant) {
        let ms = at.saturating_duration_since(Instant::now()).as_millis();
        let ms = u32::try_from(ms).unwrap_or(u32::MAX).max(1);
        sys::set_timer(self.hwnd, LATER_TIMER, ms);
    }

    /// Runs the work that is due, then waits for the next.
    fn run_later(&mut self) {
        let now = Instant::now();
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.later)
            .into_iter()
            .partition(|(t, _)| *t <= now);
        self.later = wait;
        for (_, f) in due {
            f(self);
        }
        match self.later.iter().map(|(t, _)| *t).min() {
            Some(next) => self.arm_later(next),
            None => sys::kill_timer(self.hwnd, LATER_TIMER),
        }
    }

    /// How a worker thread hands work back.
    pub(crate) fn mailbox(&self) -> Mailbox {
        Mailbox {
            queue: Arc::clone(&self.mail),
            target: sys::hwnd_raw(self.hwnd),
        }
    }

    fn take_mail(&mut self) {
        let items: Vec<MailItem> = match self.mail.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        for f in items {
            f(self);
        }
    }

    /// The most recently focused window (`Instance::most_recent`, kept by
    /// `Instance::note_focus` on every activation).
    fn most_recent(&self) -> Option<Window<Shell>> {
        self.instance
            .most_recent()
            .and_then(|id| self.window(id))
            .or_else(|| self.windows.last().map(|(_, w)| w.clone()))
    }

    /// The configuration of the most recent window, as its files give it
    /// (`file_config`: without the look of the profile its first pane
    /// runs, which is no setting of the person's).
    fn recent_config(&self) -> Option<Config> {
        let w = self.most_recent()?;
        w.with(|s, _| s.terminal().map(|t| t.file_config().clone()))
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
        // A drop point is for the `Detached` queued with it, in the same
        // turn; a tab that stayed (a window's only tab) leaves none behind.
        self.drop_point = None;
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
                // What plugins see of the window names its monitor from
                // the start, and the record of the window its place.
                place::report(self, id);
                restore::window_shown(self, id);
                layouts::window_shown(self, id);
                project::first_frame(self, id);
            }
            AppEvent::Focused(id) => self.instance.note_focus(id),
            AppEvent::Closed(id) => self.closed(id),
            AppEvent::NewWindow(req) => {
                let _ = self.new_window(Some(req), None);
            }
            AppEvent::PluginCall(plugin, token, call) => {
                plugin_windows::serve(self, plugin, token, call);
            }
            AppEvent::Moved(id, done) => {
                // A bar over the window follows it, also during a drag.
                offer::moved(self, id);
                if done {
                    place::report(self, id);
                }
            }
            AppEvent::OfferButton(bar, button) => offer::clicked(self, bar, button),
            AppEvent::Woke(id, folders, laid_out) => {
                project::window_woke(self, id, folders, laid_out);
            }
            AppEvent::TrustAnswered(token, yes) => project::trust_answered(self, token, yes),
            AppEvent::RestoreWindows => restore::requested(self),
            AppEvent::ShowOffer(from, id, lines, buttons) => {
                window::question_offer(self, from, id, &lines, buttons);
            }
            AppEvent::HideOffer(from, id) => window::question_hide(self, from, id),
            AppEvent::DropPoint(x, y) => self.drop_point = Some((x, y)),
            AppEvent::Detached(tab) => {
                let _ = self.new_window(None, Some(tab));
            }
            AppEvent::Notify(n, hwnd) => self.notify(&n, hwnd),
            AppEvent::OpenSettings => self.open_settings(),
            AppEvent::SettingsActivated => self.settings_facts_changed(),
            AppEvent::ShowAbout => self.show_about(),
            AppEvent::OpenHelp(page) => help::open(self.instance.process_state(), page.as_deref()),
            AppEvent::SettingChange => self.appearance(),
            AppEvent::ShowPanel(model) => self.show_panel(&model),
            AppEvent::ClosePanel(plugin, panel) => self.close_panel(&plugin, &panel),
            AppEvent::Quit(from) => self.quit(from),
            AppEvent::QuitAll(choice) => self.quit_all(choice),
            AppEvent::CloseAllForEndAll => {
                let windows: Vec<_> = self.windows.iter().map(|(_, w)| w.clone()).collect();
                for w in windows {
                    let hwnd = w.hwnd;
                    w.with(|s, d| s.close_for_end_all(hwnd, d));
                }
            }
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
            // The files' configuration: the config service starts from it
            // and every later window takes it (a profile's look is the
            // first window's own).
            Some((
                t.take_startup_info()?,
                t.file_config().clone(),
                t.cached_faces(),
            ))
        }) else {
            return;
        };
        self.started = true;
        // The windows of an earlier run: this start's part, from a later
        // turn of the loop.
        restore::after_first_frame(self);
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
        // Layout files (version 4): `layout apply` and `layout save`
        // reach this process (`layouts`).
        let options = crabitty_ipc::ServeOptions {
            sessions: true,
            windows: true,
            layouts: true,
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
        restore::window_closed(self, id);
        project::window_closed(self, id);
        offer::window_closed(self, id);
        self.windows.retain(|(w, _)| *w != id);
        self.link.forget(id);
        self.mapping.retain(|w| *w != id);
        let last = self.instance.remove_window(id);
        if last || self.windows.is_empty() {
            if let Some(s) = self.server.take() {
                s.shutdown();
            }
            self.listener = None;
            self.later.clear();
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
        // The record of the windows, the restore question and the project
        // offer follow the settings that were applied last.
        if let Some(crabitty_config::ReloadEvent::Applied { config, .. }) = events
            .iter()
            .rfind(|e| matches!(e, crabitty_config::ReloadEvent::Applied { .. }))
        {
            let config = config.clone();
            restore::config_reloaded(self, &config);
            project::config_reloaded(self, &config);
        }
        self.refresh_settings();
    }

    // ------------------------------------------------------------ windows

    /// Opens a window for `request` (profile, command, directory) or around
    /// a detached tab, sharing the GPU device of an existing window.
    pub(crate) fn new_window(
        &mut self,
        request: Option<WindowRequest>,
        detached: Option<DetachedTab>,
    ) -> Option<WindowId> {
        let request = request.unwrap_or_default();
        // A project's layout file may be offered in a window the person
        // opened (not in a moved tab's window).
        let offered = detached.is_none() && project::offered_for(&request);
        let id = self.create(request, detached, false)?;
        if offered {
            project::mark(id);
        }
        Some(id)
    }

    /// A window a plugin asked for (`plugin_windows`), as
    /// [`new_window`](Self::new_window) opens one.
    pub(crate) fn new_plugin_window(&mut self, request: WindowRequest) -> Option<WindowId> {
        self.create(request, None, false)
    }

    /// A window that starts nothing by itself, filled by `fill` (a
    /// layout's window); closed again when `fill` says it could not.
    pub(crate) fn open_filled(
        &mut self,
        request: WindowRequest,
        fill: impl FnOnce(&mut TerminalWindow, &mut dyn Host) -> bool,
    ) -> Option<WindowId> {
        let id = self.create(request, None, true)?;
        let filled = self.with_terminal(id, fill).unwrap_or(false);
        if !filled {
            self.with_terminal(id, |_, h| h.close(None));
            return None;
        }
        Some(id)
    }

    /// A window attached to the session `request` names; with `record`,
    /// a restored window that falls back to that record's plain window
    /// when the attach fails (`TerminalWindow::open_restored_session`).
    pub(crate) fn open_for_session(
        &mut self,
        request: WindowRequest,
        record: Option<crabitty_core::window_registry::WindowRecord>,
    ) -> Option<WindowId> {
        let req = request.clone();
        self.open_filled(request, move |t, h| {
            match &record {
                Some(r) => t.open_restored_session(h, &req, r),
                None => t.open_session_window(h, &req),
            }
            true
        })
    }

    /// Opens a window. The window takes the process's configuration; its
    /// first pane comes from `Startup::spawn_pane` with
    /// `WindowRequest::launch_options`, which applies the profile
    /// (`profile::pane_config`) and shell integration (`env::pane_command`)
    /// as for the first window; with `placeholder` it starts nothing and
    /// is filled by the caller. It is sized for the grid
    /// [`size_next`](Self::size_next) asked for, else the configured one,
    /// and attached to the instance before its first frame.
    fn create(
        &mut self,
        request: WindowRequest,
        detached: Option<DetachedTab>,
        placeholder: bool,
    ) -> Option<WindowId> {
        let next = self.next_size.take();
        let moved = detached.is_some();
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
            None if placeholder => None,
            None => crabitty_core::instance::launch_session(&launch, &startup.config),
        };
        let pane = match &detached {
            Some(_) => None,
            None if placeholder || session.is_some() => Some(TerminalWindow::session_placeholder(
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
        let (cw, ch) = place::client_size(&startup, &fonts, scale, next);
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
        // A tab dropped outside every window opens where it was dropped.
        if moved && let Some((x, y)) = self.drop_point.take() {
            let scale = geometry::scale_for_dpi(dpi).0;
            let (ox, oy) = crate::tab_drag::new_window_origin(x, y, scale);
            sys::place::move_to(hwnd, ox, oy);
        }
        sys::show(hwnd);
        sys::shell::foreground(hwnd);
        self.link.register(id, &win);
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
            // The name may be an open plain window's and no session's:
            // that window finds out and becomes the session, in place.
            let named = reach::window_named_by(&self.window_facts(), &request);
            let taken = named.and_then(|id| {
                let request = request.clone();
                self.with_terminal(id, |t, h| t.open_session_or_hand_over(h, request))
            });
            if taken.is_none()
                && let Some(id) = self.new_window(Some(request), None)
            {
                self.mapping.push(id);
            }
        }
        // Layout files (`layout apply`, `layout save`): the apply opens
        // windows one at a time and answers when it is done.
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_layout) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            layouts::serve(self, inc);
        }
        // The plain windows: the list, whether the asking process runs in
        // one, and handing one over to the session service.
        while let Some(inc) = self.server.as_ref().and_then(Server::try_next_windows) {
            trace::mark_instant("ipc_request_received", inc.received, &[]);
            let facts = self.window_facts();
            let ask = match inc.request.clone() {
                WindowsRequest::List => {
                    inc.reply(reach::listing(&facts));
                    continue;
                }
                // Read from the pipe's client process and its parents:
                // the request carries nothing.
                WindowsRequest::Inside => {
                    let peer = inc.peer_pid;
                    inc.reply(reach::inside(&facts, peer, &reach::parent_of));
                    continue;
                }
                WindowsRequest::Promote(p) => p,
            };
            // Which window the requester runs in is read from the pipe's
            // client process and its parents, never from the message.
            let started = reach::pick(
                &facts,
                ask.window.as_deref(),
                ask.nested,
                inc.peer_pid,
                &reach::parent_of,
            )
            .and_then(|id| {
                self.with_terminal(id, |t, h| {
                    t.promote_for_request(h, ask.keep_open, ask.name.as_deref())
                })
                .unwrap_or_else(|| Err("the window is busy; try again".to_owned()))
            });
            match started {
                Err(why) => inc.reply(Response::Failed(why)),
                Ok(outcome) => {
                    self.promotes.push(outcome, inc.replier(), Instant::now());
                    self.look_at_promotes();
                }
            }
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
                    // pane spawn (REPLY_TIMEOUT is a second).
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

    /// What each window tells a request about the plain windows.
    fn window_facts(&self) -> Vec<reach::WindowFacts> {
        self.windows
            .iter()
            .filter_map(|(_, w)| {
                w.with(|s, _| s.terminal().map(|t| t.reach_facts()))
                    .flatten()
            })
            .collect()
    }

    /// Answers the hand-over requests whose outcome is known by now, or has
    /// been unknown for too long, and looks again while any waits.
    fn look_at_promotes(&mut self) {
        if self.promote_look {
            return;
        }
        self.promote_look = true;
        self.after(PROMOTE_LOOK, |app| {
            app.promote_look = false;
            let ready = app.promotes.ready(Instant::now());
            for (replier, outcome) in ready {
                replier.reply(match outcome {
                    Ok(name) => Response::Promoted(name),
                    Err(why) => Response::Failed(why),
                });
            }
            if !app.promotes.is_empty() {
                app.look_at_promotes();
            }
        });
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

    /// What the settings rows' notes are built from: what this shell
    /// knows ([`shell_facts`]) and what the terminal window in front (the
    /// one most recently focused, where Settings was opened from) knows of
    /// itself, its session daemon and its notification rules. A window
    /// that is busy (in a modal loop) adds nothing: no fact, no note.
    fn settings_facts(&self) -> Facts {
        let mut facts = shell_facts(self.build);
        if let Some(w) = self.most_recent() {
            let _ = w.with(|s, _| s.terminal().map(|t| t.fill_settings_facts(&mut facts)));
        }
        facts
    }

    /// What the settings window shows: the core's rows for this system
    /// with the notes of [`settings_facts`](Self::settings_facts), for the
    /// configuration in force (each value's source read from the files
    /// now), the user file it writes, and the theme names.
    fn settings_input(&self) -> settings::Input {
        settings::Input {
            model: self.instance.settings_model_with(&self.settings_facts()),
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
        // Coming back to the window builds its notes again from what is
        // true then (another terminal window in front, a daemon updated).
        if let Some(w) = &self.settings {
            let link = Rc::clone(&self.link);
            let _ = w.with(|s, _| {
                s.set_on_activate(Box::new(move || link.send(AppEvent::SettingsActivated)));
            });
        }
    }

    /// The settings window became active: its rows are built again when
    /// the facts changed what they say, and left as they are otherwise.
    fn settings_facts_changed(&mut self) {
        let Some(w) = self.settings.clone() else {
            return;
        };
        if !sys::is_window(w.hwnd) {
            self.settings = None;
            return;
        }
        let input = self.settings_input();
        let hwnd = w.hwnd;
        let _ = w.with(|s, _| s.refresh_if_changed(hwnd, input));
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
            WM_TIMER if wparam.0 == LATER_TIMER => {
                self.run_later();
                zero
            }
            WM_APP_MAIL => {
                self.take_mail();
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

/// What only this shell knows for the settings rows' notes: the system,
/// the Windows build (a backdrop material needs 22621) and what blur the
/// build gives ([`appearance::blur_support`]).
pub(crate) fn shell_facts(build: Option<u32>) -> Facts {
    let mut facts = Facts::unknown(crabitty_config::System::current());
    facts.windows_build = build;
    facts.blur = appearance::blur_support(build);
    facts
}
