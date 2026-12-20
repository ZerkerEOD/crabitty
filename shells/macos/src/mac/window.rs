//! A terminal window: its state, the [`Host`] the core talks to, drawing,
//! input, the pasteboard, the questions and closing.
//!
//! Re-entrancy rule: a window's state is a `RefCell` borrowed while the
//! core handles one thing. Anything that makes AppKit call back into the
//! window before it returns (a modal alert, closing, resizing, a menu) is
//! queued as a [`Deferred`] and runs after the borrow is released. Calls
//! that call nothing back (title, pointer, pasteboard, beep) run at once.
//! Wakes, timers and redraws reach the main thread through its dispatch
//! queue, so they never arrive inside a borrow.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::chrome::CaptionMode;
use crabitty_core::instance::WindowRequest;
use crabitty_core::layout::{TabId, WindowId};
use crabitty_core::render::BackendError;
use crabitty_core::{
    ClipboardKind, ClipboardToken, CloseAllPrompt, CloseChoice, ClosePrompt, CloseState,
    ConfirmRequest, DetachedTab, ExitAfter, ExitStatus, FilePurpose, Host, InputEvent, MenuItem,
    MouseInput, MouseInputKind, PointerShape, PromptId, QuitPlan, TabDrag, TabDragEnd,
    TerminalWindow, Waker, trace,
};
use crabitty_render_wgpu::{GpuContext, SurfaceTarget, WgpuBackend, WgpuTarget};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, sel};

use super::app::{self, AppEvent};
use super::sys;
use super::view::TerminalView;
use crate::mouse::{self, ScrollAccumulator};
use crate::waker::WakeFlag;
use crate::{dialog, geometry, keys, open};

/// The [`Waker`] handed to the core: one post to the main queue per batch
/// of wakes.
#[derive(Debug)]
pub(crate) struct MacWaker {
    key: u64,
    flag: Arc<WakeFlag>,
}

impl MacWaker {
    /// A waker for window `key` (0: the process).
    pub(crate) fn new(key: u64) -> Arc<Self> {
        Arc::new(Self {
            key,
            flag: Arc::new(WakeFlag::default()),
        })
    }
}

impl Waker for MacWaker {
    fn wake(&self) {
        if self.flag.arm() {
            let key = self.key;
            let flag = Arc::clone(&self.flag);
            DispatchQueue::main().exec_async(move || {
                flag.take();
                if key == 0 {
                    app::process_wake();
                } else {
                    wake(key);
                }
            });
        }
    }
}

/// Work that must run outside the state borrow.
#[derive(Debug)]
pub(crate) enum Deferred {
    /// Answer a pasteboard read (`false`: the primary selection, which
    /// macOS does not have: answered empty).
    ReadClipboard(ClipboardToken, bool),
    /// Ask whether a program may read the pasteboard.
    Prompt(PromptId),
    /// Size the content to physical pixels (unless full screen or zoomed).
    ResizeContent(u32, u32),
    /// Close the window.
    Close,
    /// A yes or no question.
    Confirm(PromptId, ConfirmRequest),
    /// The close question.
    AskClose(PromptId, ClosePrompt),
    /// The confirmation of Close all.
    AskCloseAll(PromptId, CloseAllPrompt),
    /// The one question of an application that quits.
    AskQuit(QuitPlan),
    /// A menu at a point of the view (physical pixels), with the reason
    /// of each greyed item that has one (`Host::show_menu_tipped`).
    Menu(Vec<MenuItem>, Vec<Option<String>>, f64, f64),
    /// Minimise.
    Minimize,
    /// Zoom or unzoom.
    ToggleMaximize,
    /// Enter or leave full screen.
    ToggleFullscreen,
    /// Open a checked link.
    OpenUri(String),
    /// Show a file in the Finder.
    Reveal(std::path::PathBuf),
    /// Open the configuration file in its handler.
    OpenFile(std::path::PathBuf),
    /// Bring the window to the front.
    Present,
    /// Begin the dragging session of a tab that left the strip
    /// (`Host::begin_tab_drag`, `mac::tab_drag`).
    TabDrag(TabDrag),
}

/// What the [`Host`] calls change, apart from the terminal so both can be
/// borrowed at once.
#[derive(Debug, Default)]
struct HostState {
    wake_at: Option<Instant>,
    pointer: Option<PointerShape>,
    ime_cell: Option<[u32; 4]>,
    focused: bool,
    title: String,
    /// The core asked to close (`Host::close`).
    close_requested: bool,
    /// The core asked for a frame.
    redraw: bool,
}

struct MacHost<'a> {
    key: u64,
    window: &'a AnyObject,
    view: &'a AnyObject,
    st: &'a mut HostState,
    deferred: &'a mut Vec<Deferred>,
}

impl Host for MacHost<'_> {
    fn request_redraw(&mut self) {
        self.st.redraw = true;
    }

    /// The strip changed (a tab, the sharing pill, the mark that programs
    /// control the session): the next frame shows it, as GTK queues a
    /// render.
    fn chrome_changed(&mut self) {
        self.st.redraw = true;
    }

    fn schedule_wake(&mut self, at: Instant) {
        if self.st.wake_at.is_some_and(|w| w <= at) {
            return;
        }
        self.st.wake_at = Some(at);
        after(at, self.key, timer);
    }

    fn set_title(&mut self, title: &str) {
        let t = geometry::window_title(title);
        if t != self.st.title {
            sys::set_title(self.window, &t);
            self.st.title = t;
        }
    }

    fn bell(&mut self) {
        if self.st.focused {
            sys::beep();
        } else {
            sys::request_attention();
        }
    }

    fn set_clipboard(&mut self, kind: ClipboardKind, text: String) {
        // macOS has no primary selection.
        if kind == ClipboardKind::Clipboard {
            sys::pasteboard_set(&text);
        }
    }

    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken) {
        self.deferred.push(Deferred::ReadClipboard(
            token,
            kind == ClipboardKind::Clipboard,
        ));
    }

    fn ask_clipboard_read(&mut self, id: PromptId) {
        self.deferred.push(Deferred::Prompt(id));
    }

    fn set_pointer(&mut self, shape: PointerShape) {
        if self.st.pointer != Some(shape) {
            self.st.pointer = Some(shape);
            sys::set_cursor(mouse::cursor(shape));
        }
    }

    fn set_ime_cursor_area(&mut self, rect: [u32; 4]) {
        self.st.ime_cell = Some(rect);
    }

    fn request_surface_size(&mut self, width: u32, height: u32) {
        self.deferred.push(Deferred::ResizeContent(width, height));
    }

    fn set_decorations(&mut self, visible: bool) {
        // The window keeps the system's title bar on macOS.
        let _ = visible;
    }

    fn close(&mut self, status: Option<ExitStatus>) {
        let _ = status;
        self.st.close_requested = true;
    }

    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        self.deferred.push(Deferred::Confirm(id, request.clone()));
        true
    }

    fn ask_close(&mut self, id: PromptId, prompt: &ClosePrompt) -> bool {
        self.deferred.push(Deferred::AskClose(id, prompt.clone()));
        true
    }

    /// An alert runs a modal loop that nothing reaches: the core waits a
    /// moment for a question's list before it asks.
    fn updates_open_dialogs(&self) -> bool {
        false
    }

    fn ask_close_all(&mut self, id: PromptId, prompt: &CloseAllPrompt) -> bool {
        self.deferred
            .push(Deferred::AskCloseAll(id, prompt.clone()));
        true
    }

    fn close_all_windows(&mut self) -> bool {
        app::send(AppEvent::CloseAllForEndAll);
        true
    }

    fn quit(&mut self) -> bool {
        app::send(AppEvent::Quit(self.key));
        true
    }

    fn open_uri(&mut self, uri: &str) {
        if open::uri_allowed(uri) {
            self.deferred.push(Deferred::OpenUri(uri.to_owned()));
        }
    }

    fn reveal_path(&mut self, path: &std::path::Path) {
        if open::reveal_allowed(path) {
            self.deferred.push(Deferred::Reveal(path.to_path_buf()));
        }
    }

    fn open_file(&mut self, path: &std::path::Path) -> bool {
        if !open::open_file_allowed(path) {
            return false;
        }
        self.deferred.push(Deferred::OpenFile(path.to_path_buf()));
        true
    }

    fn minimize(&mut self) {
        self.deferred.push(Deferred::Minimize);
    }

    fn toggle_maximize(&mut self) {
        self.deferred.push(Deferred::ToggleMaximize);
    }

    fn toggle_fullscreen(&mut self) {
        self.deferred.push(Deferred::ToggleFullscreen);
    }

    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        self.show_menu_tipped(items, &[], x, y);
    }

    /// The same menu; a greyed item's reason is its `NSMenuItem.toolTip`.
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        if !items.is_empty() {
            self.deferred
                .push(Deferred::Menu(items.to_vec(), tips.to_vec(), x, y));
        }
    }

    /// The bar over the terminal (`mac::offer`), from a fresh turn of the
    /// main queue; a button answers through `offer_answered` and takes the
    /// bar away.
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        if buttons.is_empty() {
            return false;
        }
        let (key, lines, buttons) = (self.key, lines.to_vec(), buttons.to_vec());
        super::controls::defer(move || show_offer_bar(key, id, &lines, buttons));
        true
    }

    /// Takes the bar of question `id` away, from a fresh turn of the main
    /// queue (after the turn that shows it); no answer is given for it.
    fn hide_offer(&mut self, id: PromptId) {
        let key = self.key;
        super::controls::defer(move || {
            if let Some((_, bar)) = take_offer(key, Some(id)) {
                bar.dismiss();
            }
        });
    }

    /// Lets another process of this application take the focus: on macOS
    /// 14 and newer this one yields its activation to our own bundle
    /// identifier, right after the person's key press or click. There is
    /// no token to pass on: the other process activates itself
    /// (`present_window`).
    fn grant_activation(&mut self) -> Option<String> {
        sys::yield_activation();
        None
    }

    fn show_about(&mut self) {
        app::send(AppEvent::ShowAbout);
    }

    fn open_settings(&mut self) {
        super::controls::defer(super::settings::open);
    }

    fn open_theme_chooser(&mut self) -> bool {
        super::controls::defer(super::themes::open);
        true
    }

    /// The system's open panel (`plugin_dialogs::theme_file`).
    fn pick_file(&mut self, token: ClipboardToken, purpose: FilePurpose) {
        match purpose {
            FilePurpose::ImportTheme => super::plugin_dialogs::theme_file(self.key, token),
        }
    }

    /// Notification Centre (`mac::notify`).
    fn show_notification(&mut self, n: &crabitty_core::notify::DesktopNotification) {
        super::notify::show(n);
    }

    /// A window of the process built from the model (`mac::plugin_panel`),
    /// from a fresh turn of the main queue.
    fn show_plugin_panel(&mut self, panel: &crabitty_core::plugins::PanelModel) -> bool {
        let model = panel.clone();
        super::form::later(Duration::ZERO, move || super::plugin_panel::show(&model));
        true
    }

    fn close_plugin_panel(&mut self, plugin: &str, panel: &str) {
        super::plugin_panel::close(plugin, panel);
    }

    /// Plugins' views open as tabs of the window, drawn by the core.
    fn view_tabs(&self) -> bool {
        true
    }

    fn choose_plugin_file(&mut self, plugin: &str, prompt: u64, save: bool, title: &str) -> bool {
        self.choose_plugin_file_named(plugin, prompt, save, title, None)
    }

    /// The system's open or save panel titled with the plugin's
    /// attribution (`plugin_dialogs::plugin_file`).
    fn choose_plugin_file_named(
        &mut self,
        plugin: &str,
        prompt: u64,
        save: bool,
        title: &str,
        suggested: Option<&str>,
    ) -> bool {
        super::plugin_dialogs::plugin_file(
            plugin.to_owned(),
            prompt,
            save,
            title.to_owned(),
            suggested.map(str::to_owned),
        );
        true
    }

    /// The application is activated and the window ordered front
    /// ([`sys::present`]); macOS has no token for it (the asking process
    /// yielded its activation instead, `grant_activation`).
    fn present_window(&mut self, activation_token: Option<&str>) {
        let _ = activation_token;
        self.deferred.push(Deferred::Present);
    }

    fn restore_windows(&mut self) {
        super::restore::requested();
    }

    fn set_tooltip(&mut self, text: Option<&str>) {
        sys::set_tooltip(self.view, text);
    }

    fn request_window(&mut self, request: WindowRequest) {
        app::send(AppEvent::NewWindow(request));
    }

    fn move_tab_to_new_window(&mut self, tab: DetachedTab) -> Result<(), DetachedTab> {
        app::send(AppEvent::Detached(Box::new(tab)));
        Ok(())
    }

    /// The tab goes to the other window at once, so that the core has its
    /// answer (`adopt_elsewhere`).
    fn move_tab_to_window(
        &mut self,
        window: WindowId,
        tab: DetachedTab,
    ) -> Result<(), DetachedTab> {
        adopt_elsewhere(self.key, window, tab)
    }

    /// A dragging session from the view, begun after the borrow for the
    /// mouse event being handled (`mac::tab_drag`). `false` when this
    /// window handles no mouse event now or a drag runs already.
    fn begin_tab_drag(&mut self, drag: &TabDrag) -> bool {
        if !super::tab_drag::can_begin(self.key) {
            return false;
        }
        self.deferred.push(Deferred::TabDrag(drag.clone()));
        true
    }

    /// A plugin's call about windows (`mac::plugin_windows`), from a fresh
    /// turn of the main queue.
    fn plugin_window_call(
        &mut self,
        plugin: &str,
        token: u64,
        call: crabitty_core::plugins::windows::WindowCall,
    ) -> bool {
        super::plugin_windows::call(plugin, token, call)
    }

    /// The process's one help window (`mac::help`), from a fresh turn of
    /// the main queue.
    fn open_help(&mut self, page: Option<&str>) -> bool {
        let page = page.map(str::to_owned);
        super::controls::defer(move || super::help::open(page.as_deref()));
        true
    }
}

/// The window's state.
pub(crate) struct Shell {
    key: u64,
    window: Retained<AnyObject>,
    view: Retained<TerminalView>,
    terminal: Option<TerminalWindow>,
    backend: Option<WgpuBackend>,
    host: HostState,
    /// Kept with the window that its panes wake.
    _waker: Arc<MacWaker>,
    scale: f64,
    scroll: ScrollAccumulator,
    /// Buttons held, for drags.
    buttons: u8,
    id: Option<WindowId>,
    exit_after: Option<ExitAfter>,
    first_frame: bool,
    first_content: bool,
    /// Frames drawn with something visible changed (read by the
    /// end-to-end test's hooks).
    frames: u64,
    drew_after_close_request: bool,
    closing: bool,
    reported_error: bool,
    /// Work for after the borrow (see [`Deferred`]).
    deferred_out: Vec<Deferred>,
}

/// A window and what AppKit needs to keep alive with it.
pub(crate) struct WinCell {
    pub key: u64,
    pub window: Retained<AnyObject>,
    pub view: Retained<TerminalView>,
    pub _delegate: Retained<super::view::WindowDelegate>,
    pub shell: RefCell<Shell>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<Rc<WinCell>>> = const { RefCell::new(Vec::new()) };
    /// The context menu shown last: its window and the actions of its items.
    static CONTEXT: RefCell<(u64, Vec<ActionRef>)> = const { RefCell::new((0, Vec::new())) };
}

/// Registers a window.
pub(crate) fn register(cell: Rc<WinCell>) {
    WINDOWS.with(|w| w.borrow_mut().push(cell));
}

/// The window `key`.
pub(crate) fn cell(key: u64) -> Option<Rc<WinCell>> {
    WINDOWS.with(|w| w.borrow().iter().find(|c| c.key == key).cloned())
}

/// Every window, in the order they opened.
pub(crate) fn cells() -> Vec<Rc<WinCell>> {
    WINDOWS.with(|w| w.borrow().clone())
}

/// The window that has the keyboard, else the last one opened.
pub(crate) fn key_cell() -> Option<Rc<WinCell>> {
    let all = cells();
    all.iter()
        .find(|c| sys::is_key(&c.window))
        .cloned()
        .or_else(|| all.last().cloned())
}

/// Runs `f` with window `key`'s state, then its deferred work. `None` when
/// the window is gone or busy (an alert of its own is open).
pub(crate) fn with_shell<R>(key: u64, f: impl FnOnce(&mut Shell) -> R) -> Option<R> {
    let c = cell(key)?;
    let (r, deferred, redraw) = {
        let mut s = c.shell.try_borrow_mut().ok()?;
        let r = f(&mut s);
        let d = std::mem::take(&mut s.deferred_out);
        let redraw = std::mem::take(&mut s.host.redraw);
        s.check_close();
        let d2 = std::mem::take(&mut s.deferred_out);
        (r, d.into_iter().chain(d2).collect::<Vec<_>>(), redraw)
    };
    for op in deferred {
        run_deferred(&c, op);
    }
    if redraw {
        schedule_draw(key);
    }
    Some(r)
}

impl Shell {
    pub(crate) fn new(
        key: u64,
        window: Retained<AnyObject>,
        view: Retained<TerminalView>,
        waker: Arc<MacWaker>,
        exit_after: Option<ExitAfter>,
    ) -> Self {
        let scale = geometry::scale(sys::backing_scale(&window));
        Self {
            key,
            window,
            view,
            terminal: None,
            backend: None,
            host: HostState {
                focused: true,
                ..HostState::default()
            },
            _waker: waker,
            scale,
            scroll: ScrollAccumulator::default(),
            buttons: 0,
            id: None,
            exit_after,
            first_frame: false,
            first_content: false,
            frames: 0,
            drew_after_close_request: false,
            closing: false,
            reported_error: false,
            deferred_out: Vec::new(),
        }
    }
}

// The deferred list lives in the shell so that `with_shell` can collect it
// after any call; kept out of the struct literal above for readability.
impl Shell {
    fn host_parts(&mut self) -> (Option<&mut TerminalWindow>, MacHost<'_>) {
        let host = MacHost {
            key: self.key,
            window: &self.window,
            view: &self.view,
            st: &mut self.host,
            deferred: &mut self.deferred_out,
        };
        (self.terminal.as_mut(), host)
    }

    /// Runs `f` with the terminal and a host.
    pub(crate) fn with_terminal<R>(
        &mut self,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host) -> R,
    ) -> Option<R> {
        let (t, mut host) = self.host_parts();
        let t = t?;
        Some(f(t, &mut host))
    }

    /// The terminal, once attached.
    pub(crate) fn terminal(&self) -> Option<&TerminalWindow> {
        self.terminal.as_ref()
    }

    /// The terminal, once attached.
    pub(crate) fn terminal_mut(&mut self) -> Option<&mut TerminalWindow> {
        self.terminal.as_mut()
    }

    /// The device, for another window.
    pub(crate) fn shared_gpu(&self) -> Option<GpuContext> {
        self.backend.as_ref().map(|b| {
            let c = b.context();
            GpuContext {
                instance: c.instance.clone(),
                adapter: c.adapter.clone(),
                device: c.device.clone(),
                queue: c.queue.clone(),
            }
        })
    }

    /// Wakes the window soon (once for many calls): what plugins see of it
    /// is published again after its place or state changed.
    pub(crate) fn nudge(&self) {
        self._waker.wake();
    }

    /// Makes the surface see-through or opaque (glass, `window.opacity`);
    /// whether it is see-through now.
    pub(crate) fn set_translucent(&mut self, on: bool) -> bool {
        self.backend.as_mut().is_some_and(|b| b.set_translucent(on))
    }

    /// What closing this window involves.
    pub(crate) fn close_state(&self) -> Option<CloseState> {
        self.terminal.as_ref().map(TerminalWindow::close_state)
    }

    /// Installs the terminal and the backend.
    pub(crate) fn attach(&mut self, terminal: TerminalWindow, backend: WgpuBackend) {
        self.id = Some(terminal.id());
        self.terminal = Some(terminal);
        self.backend = Some(backend);
        self.with_terminal(|t, h| t.set_caption_mode(h, CaptionMode::System));
        self.host.redraw = true;
    }

    /// Binds the window to a session (remote-sessions spec 10.1).
    pub(crate) fn open_session(&mut self, request: &WindowRequest) {
        self.with_terminal(|t, h| t.open_session_window(h, request));
    }

    /// A checked single-instance request opens a tab here.
    pub(crate) fn open_request(
        &mut self,
        request: &WindowRequest,
    ) -> Option<Result<TabId, String>> {
        self.with_terminal(|t, h| t.open_request(h, request).map_err(|e| e.to_string()))
    }

    /// The application quits: this window asks its one question.
    pub(crate) fn ask_quit(&mut self, plan: QuitPlan) {
        self.deferred_out.push(Deferred::AskQuit(plan));
    }

    /// This window's part of an application that quits.
    pub(crate) fn quit_close(&mut self, choice: Option<CloseChoice>) {
        self.with_terminal(|t, h| t.quit_close(h, choice));
        self.host.redraw = true;
    }

    /// This window's part of Close all, after the sessions were ended.
    pub(crate) fn close_for_end_all(&mut self) {
        self.with_terminal(|t, h| t.close_for_end_all(h));
        self.host.redraw = true;
    }

    /// A configuration reload reaches this window.
    pub(crate) fn reload(&mut self, event: crabitty_config::ReloadEvent) {
        self.with_terminal(|t, h| t.config_reloaded(h, event));
    }

    /// Closes once the core asked for it (`Host::close`); with
    /// `--exit-after` one more frame first.
    fn check_close(&mut self) {
        if !self.host.close_requested || self.closing {
            return;
        }
        let waiting = match self.exit_after {
            Some(ExitAfter::FirstFrame) => !self.first_frame,
            Some(ExitAfter::FirstContent) => !self.first_content,
            None => false,
        };
        if waiting && !self.drew_after_close_request && self.backend.is_some() {
            self.host.redraw = true;
            return;
        }
        self.close();
    }

    fn close(&mut self) {
        if !self.closing {
            self.closing = true;
            self.deferred_out.push(Deferred::Close);
        }
    }

    /// The person closes the window (the red button, Close Window): the
    /// core may ask first.
    fn user_close(&mut self) {
        let now = self
            .with_terminal(|t, h| t.close_requested(h))
            .unwrap_or(true);
        if now {
            self.close();
        }
    }

    fn input(&mut self, event: InputEvent) {
        if let InputEvent::Focus(f) = event {
            self.host.focused = f;
            if !f {
                self.scroll.reset();
                self.buttons = 0;
            }
        }
        self.with_terminal(|t, h| t.handle_input(h, event));
    }

    fn wake(&mut self) {
        let now = Instant::now();
        self.with_terminal(|t, h| t.on_wake(h, now));
    }

    /// Reads the view's size and scale again and tells the backend and the
    /// core.
    fn refresh_surface(&mut self) {
        self.scale = geometry::scale(sys::backing_scale(&self.window));
        let (w, h) = sys::view_size(&self.view);
        let surface = geometry::surface(w, h, self.scale);
        if let Some(b) = self.backend.as_mut() {
            b.resize(surface.width, surface.height);
        }
        self.with_terminal(|t, h| t.surface_changed(h, surface));
    }

    /// Frames drawn so far with something visible changed.
    pub(crate) fn frames_drawn(&self) -> u64 {
        self.frames
    }

    fn draw(&mut self) -> Option<Duration> {
        let (Some(t), Some(backend)) = (self.terminal.as_mut(), self.backend.as_mut()) else {
            return None;
        };
        if self.host.close_requested {
            self.drew_after_close_request = true;
        }
        let mut retry = None;
        match t.render(backend, WgpuTarget::Surface, Instant::now()) {
            Ok(report) => {
                if report.drew {
                    self.frames = self.frames.wrapping_add(1);
                }
                if let Some(at) = report.wake_at {
                    after(at, self.key, schedule_draw);
                }
                if !self.first_frame {
                    self.first_frame = true;
                    trace::mark("first_frame_presented");
                    if let Some(id) = self.id {
                        app::send(AppEvent::FirstFrame(id));
                    }
                    self.with_terminal(|t, h| t.first_frame_presented(h));
                    if self.exit_after == Some(ExitAfter::FirstFrame) {
                        trace::finish();
                        self.close();
                    }
                }
                if report.first_content {
                    self.first_content = true;
                    trace::mark("first_content_presented");
                    trace::finish();
                    if self.exit_after == Some(ExitAfter::FirstContent) {
                        self.close();
                    }
                }
            }
            Err(BackendError::Outdated) => {
                // Occluded, or resized under us: drawn again when the
                // window can be seen (`windowDidChangeOcclusionState:`), or
                // shortly when it can.
                if sys::is_visible(&self.window) {
                    self.refresh_surface();
                    retry = Some(Duration::from_millis(16));
                }
            }
            Err(BackendError::Lost) => {
                if let Some(t) = self.terminal.as_mut() {
                    t.gpu_reset();
                }
                if !self.reported_error {
                    self.reported_error = true;
                    eprintln!("{}: the GPU device was lost", crabitty_brand::BINARY_NAME);
                }
            }
            Err(e) => {
                if !self.reported_error {
                    self.reported_error = true;
                    let text = crate::notice::sentence("the window cannot draw", &e.to_string());
                    eprintln!("{}: {text}", crabitty_brand::BINARY_NAME);
                    self.with_terminal(|t, h| t.show_warning(h, text));
                }
            }
        }
        retry
    }

    fn ime_rect(&self) -> Option<objc2_foundation::NSRect> {
        let rect = self.host.ime_cell?;
        Some(sys::view_rect_to_screen(
            &self.view,
            &self.window,
            geometry::ime_rect(rect, self.scale),
        ))
    }
}

// ------------------------------------------------------------ free calls

/// Input for window `key`.
pub(crate) fn input(key: u64, event: InputEvent) {
    with_shell(key, |s| s.input(event));
}

/// What a mouse event was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseKind {
    Down,
    Up,
    Moved,
    Left,
}

/// A mouse event over window `key`'s view.
pub(crate) fn mouse(key: u64, view: &TerminalView, event: &AnyObject, kind: MouseKind) {
    let (x, y) = sys::event_location(view, event);
    let flags = sys::event_flags(event);
    let (number, count) = match kind {
        MouseKind::Down | MouseKind::Up => sys::mouse_facts(event),
        _ => (0, 0),
    };
    // A tab drag that leaves the strip in this event begins for it.
    super::tab_drag::holding_event(key, event, || {
        mouse_at(key, kind, (x, y), flags, (number, count))
    });
}

/// [`mouse`] for the event's facts: its kind, place (points of the view),
/// modifier flags, button number and click count.
fn mouse_at(
    key: u64,
    kind: MouseKind,
    (x, y): (f64, f64),
    flags: u64,
    (number, count): (isize, isize),
) {
    with_shell(key, |s| {
        let (px, py) = geometry::to_pixels(x, y, s.scale);
        let mods = keys::modifiers(flags);
        let kind = match kind {
            MouseKind::Down => {
                let Some(b) = mouse::button(number) else {
                    return;
                };
                s.buttons = s.buttons.saturating_add(1);
                MouseInputKind::Press(b)
            }
            MouseKind::Up => {
                let Some(b) = mouse::button(number) else {
                    return;
                };
                s.buttons = s.buttons.saturating_sub(1);
                MouseInputKind::Release(b)
            }
            MouseKind::Moved => MouseInputKind::Motion,
            MouseKind::Left => MouseInputKind::Leave,
        };
        let clicks = if matches!(kind, MouseInputKind::Press(_)) {
            mouse::clicks(count)
        } else {
            1
        };
        s.input(InputEvent::Mouse(MouseInput {
            kind,
            x: px,
            y: py,
            mods,
            clicks,
        }));
    });
}

/// A scroll event over window `key`'s view.
pub(crate) fn scroll(key: u64, view: &TerminalView, event: &AnyObject) {
    let (x, y) = sys::event_location(view, event);
    let flags = sys::event_flags(event);
    let raw = sys::scroll_facts(event);
    let ended = sys::scroll_ended(event);
    with_shell(key, |s| {
        let Some(t) = s.terminal.as_ref() else {
            return;
        };
        let g = t.geometry();
        let cell = (
            geometry::points(f64::from(g.cell_width), s.scale),
            geometry::points(f64::from(g.cell_height), s.scale),
        );
        let lines = t.config().mouse.scroll_lines;
        let at = geometry::to_pixels(x, y, s.scale);
        let input = s.scroll.feed(raw, cell, lines, at, keys::modifiers(flags));
        if ended {
            s.scroll.reset();
        }
        if let Some(i) = input {
            s.input(InputEvent::Scroll(i));
        }
    });
}

/// Window `key`'s view changed size or sharpness: drawn again at once (a
/// live resize shows each step).
pub(crate) fn resized(key: u64) {
    let retry = with_shell(key, |s| {
        s.refresh_surface();
        s.draw()
    })
    .flatten();
    if let Some(d) = retry {
        after(Instant::now() + d, key, schedule_draw);
    }
}

/// Window `key` can be seen again, or wants a frame.
pub(crate) fn redraw(key: u64) {
    schedule_draw(key);
}

/// The person asks to close window `key`.
pub(crate) fn user_close(key: u64) {
    with_shell(key, Shell::user_close);
}

/// Window `key` gained the keyboard.
pub(crate) fn became_key(key: u64) {
    if let Some(id) = with_shell(key, |s| s.id).flatten() {
        app::send(AppEvent::Focused(id));
    }
    // An open settings window speaks of the terminal window in front.
    super::settings::front_changed();
}

/// Window `key` entered or left full screen.
pub(crate) fn full_screen(key: u64, on: bool) {
    super::plugin_windows::full_screen_said(key, on);
    with_shell(key, |s| {
        s.with_terminal(|t, h| t.set_fullscreen(h, on));
        s.nudge();
    });
}

/// Where the input method puts its window, in screen coordinates.
pub(crate) fn ime_screen_rect(key: u64) -> Option<objc2_foundation::NSRect> {
    let c = cell(key)?;
    let s = c.shell.try_borrow().ok()?;
    s.ime_rect()
}

/// Window `key` is closing (`windowWillClose:`): its panes end or detach as
/// the core decided, its surface goes before its view.
pub(crate) fn will_close(key: u64) {
    let Some(c) = cell(key) else { return };
    let id = {
        let Ok(mut s) = c.shell.try_borrow_mut() else {
            return;
        };
        s.closing = true;
        if let Some(t) = s.terminal.as_mut() {
            t.shutdown();
        }
        s.backend = None;
        s.id
    };
    WINDOWS.with(|w| w.borrow_mut().retain(|x| x.key != key));
    if let Some(id) = id {
        app::send(AppEvent::Closed(id));
    }
}

/// Text dropped on window `key`.
pub(crate) fn drop_text(key: u64, text: &str) {
    with_shell(key, |s| {
        s.with_terminal(|t, h| t.drop_text(h, text));
    });
}

/// Hands `tab`, which window `from` gave up, to the window `to` of this
/// process (`Host::move_tab_to_window`): its `adopt_tab` answers, and that
/// answer is the result. Window `from` is borrowed while this runs (the
/// core asks from inside its handling), so the other window's state is
/// borrowed beside it for this one call: a different window, whose own
/// work for AppKit (alerts, its frame, coming to the front) waits for a
/// fresh turn of the main queue as every window's deferred work does, so
/// nothing calls back into either window meanwhile. `Err` gives the tab
/// back untouched: no such window, it is closing, has no terminal, or is
/// busy (borrowed already).
fn adopt_elsewhere(from: u64, to: WindowId, tab: DetachedTab) -> Result<(), DetachedTab> {
    let target = cells().into_iter().find(|c| {
        c.key != from
            && c.shell
                .try_borrow()
                .is_ok_and(|s| s.id == Some(to) && !s.closing)
    });
    let Some(c) = target else {
        return Err(tab);
    };
    let answer = {
        let Ok(mut s) = c.shell.try_borrow_mut() else {
            return Err(tab);
        };
        let (t, mut host) = s.host_parts();
        let Some(t) = t else {
            return Err(tab);
        };
        t.adopt_tab(&mut host, tab)
    };
    if answer.is_ok() {
        // Its frame, its deferred work and a wake for the panes it took,
        // once this turn is over.
        let key = c.key;
        super::controls::defer(move || {
            with_shell(key, |_| ());
            wake(key);
            schedule_draw(key);
        });
    }
    answer
}

/// A tab drag is over window `key` at (`x`, `y`) points of its view:
/// whether a drop there would be taken (the window shows where).
pub(crate) fn tab_drag_over(key: u64, x: f64, y: f64) -> bool {
    with_shell(key, |s| {
        let (px, py) = geometry::to_pixels(x, y, s.scale);
        s.with_terminal(|t, h| t.tab_drag_over(h, px, py))
    })
    .flatten()
    .unwrap_or(false)
}

/// The tab drag left window `key`: its mark goes.
pub(crate) fn tab_drag_left(key: u64) {
    with_shell(key, |s| {
        s.with_terminal(|t, h| t.tab_drag_left(h));
    });
}

/// The tab drag was dropped on window `key` at (`x`, `y`) points: the
/// window's id and where among its tabs, its mark taken away; `None` when
/// the window is gone or busy.
pub(crate) fn tab_drop(key: u64, x: f64, y: f64) -> Option<(WindowId, Option<usize>)> {
    with_shell(key, |s| {
        let (px, py) = geometry::to_pixels(x, y, s.scale);
        let at = s.terminal().map(|t| (t.id(), t.tab_drop_index(px, py)))?;
        s.with_terminal(|t, h| t.tab_drag_left(h));
        Some(at)
    })
    .flatten()
}

/// The tab drag that began in window `key` ended as `end`. AppKit kept the
/// release of the button for its session: the window holds no button any
/// more.
pub(crate) fn tab_drag_ended(key: u64, end: TabDragEnd) {
    with_shell(key, |s| {
        s.buttons = 0;
        s.with_terminal(|t, h| t.tab_drag_ended(h, end));
    });
}

/// What the menu bar knows of the window with the keyboard for its moving
/// items: the panes of its selected tab, its tabs, whether a plugin's page
/// is shown, and how many other terminal windows are open.
pub(crate) fn key_move_facts() -> Option<crate::menu::MoveFacts> {
    let c = key_cell()?;
    let other_windows = cells()
        .iter()
        .filter(|o| {
            o.key != c.key
                && o.shell
                    .try_borrow()
                    .map_or(true, |s| !s.closing && s.terminal.is_some())
        })
        .count();
    let s = c.shell.try_borrow().ok()?;
    let t = s.terminal()?;
    let strip = t.chrome_model();
    Some(crate::menu::MoveFacts {
        panes_in_tab: t.tab_panes(t.active_tab()).len(),
        tabs: t.tabs().len(),
        view_tab: strip.tabs.get(strip.active).is_some_and(|x| x.view),
        other_windows,
    })
}

/// A wake of window `key`.
pub(crate) fn wake(key: u64) {
    with_shell(key, Shell::wake);
    super::project::window_woke(key);
}

/// A timer of window `key`: a wake when it is due.
fn timer(key: u64) {
    with_shell(key, |s| {
        if s.host.wake_at.is_some_and(|at| at <= Instant::now()) {
            s.host.wake_at = None;
            s.wake();
        } else if let Some(at) = s.host.wake_at {
            after(at, s.key, timer);
        }
    });
}

thread_local! {
    static DRAWS: RefCell<BTreeSet<u64>> = const { RefCell::new(BTreeSet::new()) };
}

/// Queues a frame of window `key` on the main queue (once until drawn).
pub(crate) fn schedule_draw(key: u64) {
    let fresh = DRAWS.with(|d| d.borrow_mut().insert(key));
    if fresh {
        DispatchQueue::main().exec_async(move || {
            DRAWS.with(|d| d.borrow_mut().remove(&key));
            let retry = with_shell(key, Shell::draw).flatten();
            if let Some(d) = retry {
                after(Instant::now() + d, key, schedule_draw);
            }
        });
    }
}

/// Runs `f(key)` on the main queue at `at`.
fn after(at: Instant, key: u64, f: fn(u64)) {
    let d = at.saturating_duration_since(Instant::now());
    match DispatchTime::try_from(d) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, move || f(key));
        }
        Err(()) => DispatchQueue::main().exec_async(move || f(key)),
    }
}

/// A context menu item was chosen.
pub(crate) fn context_item(tag: isize) {
    let picked = CONTEXT.with(|c| {
        let c = c.borrow();
        usize::try_from(tag)
            .ok()
            .and_then(|i| c.1.get(i).cloned())
            .map(|a| (c.0, a))
    });
    if let Some((key, action)) = picked {
        perform(key, &action);
    }
}

/// Runs a core action in window `key`; what cannot be done shows as the
/// window's notice (as the GTK shell's menus do).
pub(crate) fn perform(key: u64, action: &ActionRef) {
    with_shell(key, |s| {
        s.with_terminal(|t, h| t.menu_selected(h, action));
    });
}

/// Deferred work, outside the borrow.
fn run_deferred(c: &Rc<WinCell>, op: Deferred) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let key = c.key;
    match op {
        Deferred::ReadClipboard(token, general) => {
            let text = if general { sys::pasteboard_get() } else { None };
            if let Ok(mut s) = c.shell.try_borrow_mut()
                && let Some(t) = s.terminal.as_mut()
            {
                t.clipboard_text(token, text);
            }
            schedule_draw(key);
        }
        Deferred::Prompt(id) => {
            let a = sys::run_alert(mtm, &dialog::clipboard_read_alert());
            let allow = dialog::confirmed(a.response);
            if let Ok(mut s) = c.shell.try_borrow_mut()
                && let Some(t) = s.terminal.as_mut()
            {
                t.answer_clipboard_prompt(id, allow);
            }
            schedule_draw(key);
        }
        Deferred::ResizeContent(w, h) => {
            if !sys::is_full_screen(&c.window) && !sys::is_zoomed(&c.window) {
                let scale = geometry::scale(sys::backing_scale(&c.window));
                sys::set_content_size(
                    &c.window,
                    geometry::points(f64::from(w), scale),
                    geometry::points(f64::from(h), scale),
                );
            }
        }
        Deferred::Close => sys::close(&c.window),
        Deferred::Confirm(id, req) => {
            let a = sys::run_alert(mtm, &dialog::confirm_alert(&req));
            let yes = dialog::confirmed(a.response);
            with_shell(key, |s| {
                s.with_terminal(|t, h| t.answer_prompt(h, id, yes));
            });
        }
        Deferred::AskClose(id, prompt) => {
            let answer = ask_close(mtm, &prompt);
            with_shell(key, |s| {
                s.with_terminal(|t, h| t.answer_close(h, id, answer));
            });
        }
        Deferred::AskCloseAll(id, prompt) => {
            let mut untick = false;
            let yes = loop {
                let a = sys::run_alert(mtm, &dialog::close_all_alert(&prompt, untick));
                match dialog::close_all_answer(&prompt, a.response, a.ticked) {
                    Ok(yes) => break yes,
                    Err(()) => untick = true,
                }
            };
            with_shell(key, |s| {
                s.with_terminal(|t, h| t.answer_close_all(h, id, yes));
            });
        }
        Deferred::AskQuit(plan) => {
            let choice = match plan {
                QuitPlan::Close => Some(None),
                QuitPlan::Ask(prompt) => {
                    let answer = ask_close(mtm, &prompt);
                    if answer.choice == CloseChoice::CloseAll {
                        // Its own confirmation, from this window; nothing
                        // closes before that.
                        with_shell(key, |s| {
                            s.with_terminal(|t, h| t.end_all_sessions(h));
                        });
                        app::send(AppEvent::QuitAnswered(None));
                        return;
                    }
                    let stored = answer.choice == CloseChoice::Cancel
                        || !answer.remember
                        || with_shell(key, |s| {
                            s.with_terminal(|t, h| t.remember_close(h, answer.choice))
                        })
                        .flatten()
                            == Some(true);
                    (answer.choice != CloseChoice::Cancel && stored).then_some(Some(answer.choice))
                }
                QuitPlan::Confirm(req) => {
                    let a = sys::run_alert(mtm, &dialog::confirm_alert(&req));
                    dialog::confirmed(a.response).then_some(None)
                }
            };
            app::send(AppEvent::QuitAnswered(choice));
        }
        Deferred::Menu(items, tips, x, y) => {
            let scale = geometry::scale(sys::backing_scale(&c.window));
            let actions: Vec<ActionRef> = items
                .iter()
                .filter_map(|i| match i {
                    MenuItem::Action { action, .. } => Some(action.clone()),
                    MenuItem::Separator => None,
                })
                .collect();
            CONTEXT.with(|cx| *cx.borrow_mut() = (key, actions));
            super::menu::pop_up(
                mtm,
                &items,
                &tips,
                &c.view,
                geometry::points(x, scale),
                geometry::points(y, scale),
            );
        }
        Deferred::Minimize => sys::window_action(&c.window, sel!(performMiniaturize:)),
        Deferred::ToggleMaximize => sys::window_action(&c.window, sel!(performZoom:)),
        Deferred::ToggleFullscreen => sys::window_action(&c.window, sel!(toggleFullScreen:)),
        Deferred::OpenUri(u) => {
            let _ = sys::open_url(&u);
        }
        Deferred::Reveal(p) => {
            let _ = sys::reveal(&p);
        }
        Deferred::OpenFile(p) => {
            let _ = sys::open_file(&p);
        }
        Deferred::TabDrag(drag) => {
            let scale = geometry::scale(sys::backing_scale(&c.window));
            if !super::tab_drag::begin(c, &drag, scale) {
                // Nothing began: the core hears it as cancelled.
                tab_drag_ended(key, TabDragEnd::Cancelled);
            }
        }
        Deferred::Present => {
            if !sys::present(&c.window) {
                // macOS 14 and newer may grant the activation a moment
                // later, or not at all: then the Dock icon bounces.
                super::form::later(PRESENT_GRACE, || {
                    if !sys::is_active() {
                        sys::request_attention();
                    }
                });
            }
        }
    }
}

/// How long the system has to grant a window's activation before the
/// Dock icon asks for attention instead.
const PRESENT_GRACE: Duration = Duration::from_millis(400);

thread_local! {
    /// The bars shown through `Host::show_offer`: the window's key, the
    /// question's id, the bar.
    static OFFERS: RefCell<Vec<(u64, PromptId, super::offer::Bar)>> =
        const { RefCell::new(Vec::new()) };
}

/// Takes the bar of window `key` away, if it shows the question `id`
/// (any question for `None`).
fn take_offer(key: u64, id: Option<PromptId>) -> Option<(PromptId, super::offer::Bar)> {
    OFFERS.with(|o| {
        let mut o = o.borrow_mut();
        let i = o
            .iter()
            .position(|(k, q, _)| *k == key && id.is_none_or(|id| *q == id))?;
        let (_, q, bar) = o.remove(i);
        Some((q, bar))
    })
}

/// Shows the bar of question `id` over window `key`. A bar of an earlier
/// question goes, answered with no button.
fn show_offer_bar(key: u64, id: PromptId, lines: &[String], buttons: Vec<String>) {
    if let Some((old, bar)) = take_offer(key, None) {
        bar.dismiss();
        if old != id {
            with_shell(key, |s| {
                s.with_terminal(|t, h| t.offer_answered(h, old, None))
            });
        }
    }
    let acts: Vec<(String, super::offer::Act)> = buttons
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let act: super::offer::Act = Rc::new(move |shown: Option<u64>| {
                let Some(k) = shown else { return };
                let Some((_, bar)) = take_offer(k, Some(id)) else {
                    return;
                };
                bar.dismiss();
                with_shell(k, |s| {
                    s.with_terminal(|t, h| t.offer_answered(h, id, Some(i)))
                });
            });
            (text, act)
        })
        .collect();
    match super::offer::Bar::show(key, lines, acts) {
        Some(bar) => OFFERS.with(|o| o.borrow_mut().push((key, id, bar))),
        None => {
            with_shell(key, |s| {
                s.with_terminal(|t, h| t.offer_answered(h, id, None))
            });
        }
    }
}

/// What the bars shown through `Host::show_offer` show (tests): their
/// lines, and each button as its title in brackets.
pub(crate) fn offer_shown() -> Vec<String> {
    OFFERS.with(|o| {
        o.borrow()
            .iter()
            .flat_map(|(_, _, bar)| bar.shown())
            .collect()
    })
}

/// Clicks the button titled `title` of a bar shown through
/// `Host::show_offer`, as a person does (tests); whether there was one.
pub(crate) fn offer_click(title: &str) -> bool {
    // The bars are let go before the click: the button's action takes
    // its bar away.
    let button = OFFERS.with(|o| o.borrow().iter().find_map(|(_, _, bar)| bar.button(title)));
    match button {
        Some(b) => {
            super::controls::click(&b);
            true
        }
        None => false,
    }
}

/// Window `key` closed: its bar goes with it (the question goes
/// unanswered with the window).
pub(crate) fn offer_closed(key: u64) {
    if let Some((_, bar)) = take_offer(key, None) {
        bar.dismiss();
    }
}

/// The close question, asked again while a typed session name breaks the
/// rule.
fn ask_close(mtm: MainThreadMarker, prompt: &ClosePrompt) -> crabitty_core::CloseAnswer {
    let mut p = prompt.clone();
    let mut broken = false;
    loop {
        let a = sys::run_alert(mtm, &dialog::close_alert(&p, broken));
        match dialog::close_answer(&p, a.response, a.ticked, a.field) {
            Ok(answer) => return answer,
            Err(name) => {
                p.name = Some(name);
                broken = true;
            }
        }
    }
}

/// Makes the window's surface: wgpu puts a Metal layer on the view.
pub(crate) fn backend_for(
    view: &TerminalView,
    ctx: GpuContext,
    width: u32,
    height: u32,
) -> Result<WgpuBackend, String> {
    let ptr = std::ptr::NonNull::new(sys::as_raw(view)).ok_or("no view")?;
    let target = SurfaceTarget::Window {
        display: raw_window_handle::RawDisplayHandle::AppKit(
            raw_window_handle::AppKitDisplayHandle::new(),
        ),
        window: raw_window_handle::RawWindowHandle::AppKit(
            raw_window_handle::AppKitWindowHandle::new(ptr),
        ),
    };
    WgpuBackend::with_surface(ctx, target, width.max(1), height.max(1)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{HostState, MacHost};

    /// The core tells the host that the strip changed (the mark that
    /// programs control the session appears or goes) and asks for nothing
    /// else. Broken, the window would keep showing the mark it had until
    /// some other change drew a frame: this asks for that frame.
    #[test]
    fn a_change_of_the_strip_asks_for_a_frame() {
        let object = objc2::runtime::NSObject::new();
        let mut st = HostState::default();
        let mut deferred = Vec::new();
        {
            let mut host = MacHost {
                key: 1,
                window: &object,
                view: &object,
                st: &mut st,
                deferred: &mut deferred,
            };
            crabitty_core::Host::chrome_changed(&mut host);
        }
        assert!(st.redraw, "a change of the strip asked for no frame");
        assert!(deferred.is_empty());
    }
}
