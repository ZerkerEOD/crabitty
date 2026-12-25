//! The terminal window: message dispatch, the [`Host`] implementation,
//! rendering, title, bell, clipboard, IME placement and close.
//!
//! Re-entrancy rule (see `sys` module docs): while a message is handled the
//! window state is borrowed, so anything that sends messages back to the
//! window synchronously (`SetWindowPos`, `DestroyWindow`, `MessageBoxW`)
//! is queued as a [`Deferred`] and runs after the borrow is released.
//! Calls that only post or that the default procedure may handle while we
//! are borrowed (`InvalidateRect`, `SetTimer`, `SetWindowTextW`, IMM
//! placement, clipboard) run directly.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use crabitty_core::chrome::{CaptionMode, Edge, TabProgress};
use crabitty_core::input::{Modifiers, MouseButton};
use crabitty_core::instance::WindowRequest;
use crabitty_core::layout::{TabId, WindowId};
use crabitty_core::notify::DesktopNotification;
use crabitty_core::render::BackendError;
use crabitty_core::{
    ClipboardKind, ClipboardToken, CloseChoice, ClosePrompt, CloseState, ConfirmRequest,
    DetachedTab, ExitAfter, FilePurpose, Host, ImeEvent, InputEvent, MenuItem, MouseInput,
    MouseInputKind, PointerShape, PromptId, QuitPlan, ScrollInput, TabDrag, TabDragEnd,
    TerminalWindow, Waker, Win32Cursor, trace,
};
use crabitty_render_wgpu::{GpuContext, GpuOptions, SurfaceTarget, WgpuBackend, WgpuTarget};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HTCLIENT, SIZE_MINIMIZED, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR,
    WM_CLOSE, WM_DEADCHAR, WM_DESTROY, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_ERASEBKGND,
    WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
    WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MENUSELECT, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
    WM_NCLBUTTONUP, WM_NCMOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SETFOCUS, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSDEADCHAR,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WS_EX_APPWINDOW,
    WS_EX_NOREDIRECTIONBITMAP, WS_OVERLAPPEDWINDOW,
};

use super::app::{AppEvent, AppLink};
use super::drag;
use super::startup::{self, ExitStatus};
use super::sys::{self, Composition, Keyboard, WindowProc};
use crate::caption::{self, ButtonTracker, FrameState, ht};
use crate::keys::{
    self, AltNumpad, KeyMsg, KeyStates, KeyTranslator, Layout, SystemKey, Translated,
    Utf16Assembler, vk,
};
use crate::menu::PopupMenu;
use crate::mouse::{self, ClickCounter, WheelAccumulator};
use crate::tab_drag::Step;
use crate::waker::WakeSlot;
use crate::{appearance, clipboard, geometry, ime, shellexec, window_report};

/// The private wake message (`WM_APP` range is ours).
pub(crate) const WM_APP_WAKE: u32 = WM_APP + 1;
/// The process handed this window the question of an application that
/// quits (`Shell::ask_quit`); 2 to 4 are the process window's.
const WM_APP_QUIT: u32 = WM_APP + 5;
/// The process handed this window the question before an untrusted
/// project layout file opens (`Shell::ask_trust`).
const WM_APP_TRUST: u32 = WM_APP + 7;
/// `WM_MOUSELEAVE` and `WM_NCMOUSELEAVE` (Microsoft Learn), as numbers.
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_NCMOUSELEAVE: u32 = 0x02A2;
/// `WM_CAPTURECHANGED` (Microsoft Learn): sent to the window that loses
/// the mouse capture; `lParam` is the window that gains it.
const WM_CAPTURECHANGED: u32 = 0x0215;
/// Timer id for [`Host::schedule_wake`].
const WAKE_TIMER: usize = 1;
/// Timer id for [`RenderReport::wake_at`](crabitty_core::RenderReport)
/// (render again when a synchronized update times out).
const REDRAW_TIMER: usize = 2;
/// Device recreations attempted in a row before giving up.
const MAX_DEVICE_RESETS: u32 = 3;
/// The trace `source` of the presentation marks: DXGI frame statistics
/// are not reachable through wgpu 30's public API, so the time is taken
/// when `present` has returned (an upper bound on submission, not a scan-out
/// time).
const PRESENT_SOURCE: &str = "present_return";

/// Milliseconds from now until `at`, for `SetTimer` (rounded up so the
/// timer never fires early, at least 1).
fn timer_ms(at: Instant, now: Instant) -> u32 {
    let d = at.saturating_duration_since(now);
    let ms = d.as_micros().div_ceil(1000);
    u32::try_from(ms).unwrap_or(u32::MAX).max(1)
}

/// Window styles: an overlapped window whose caption the shell removes in
/// `WM_NCCALCSIZE` and the renderer draws (daily-driver spec 4.5; the
/// resize frame, system menu and min/max boxes stay, so snap, Alt+Space
/// and Win+arrows work); DirectComposition needs no redirection bitmap.
pub(crate) const STYLE: WINDOW_STYLE = WS_OVERLAPPEDWINDOW;
/// Extended styles.
pub(crate) const EX_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_NOREDIRECTIONBITMAP.0 | WS_EX_APPWINDOW.0);

/// The [`Waker`] handed to the core: coalesced `PostMessageW`.
#[derive(Debug, Default)]
pub(crate) struct WinWaker {
    slot: WakeSlot,
}

impl WinWaker {
    /// Sets the window that receives wakes (posts one that came earlier).
    pub(crate) fn set_target(&self, hwnd: HWND) {
        self.slot
            .set_target(sys::hwnd_raw(hwnd), |t| sys::post_message(t, WM_APP_WAKE));
    }
}

impl WinWaker {
    /// The wake message arrived (another may be posted now).
    pub(crate) fn acknowledge(&self) {
        self.slot.acknowledge();
    }
}

impl Waker for WinWaker {
    fn wake(&self) {
        self.slot.wake(|t| sys::post_message(t, WM_APP_WAKE));
    }
}

/// Work that must run outside the state borrow.
#[derive(Debug)]
pub(crate) enum Deferred {
    /// Answer a clipboard read.
    ReadClipboard(ClipboardKind, ClipboardToken),
    /// Ask whether the program may read the clipboard (OSC 52).
    Prompt(PromptId),
    /// Resize the client area (DECCOLM) unless maximised.
    ResizeClient(u32, u32),
    /// Apply `WM_DPICHANGED`'s suggested rectangle.
    ApplyRect(RECT),
    /// Close the window.
    Close,
    /// Ask a yes/no question (`Host::confirm`).
    Confirm(PromptId, ConfirmRequest),
    /// Ask what closing the window does with its programs
    /// (`Host::ask_close`).
    AskClose(PromptId, ClosePrompt),
    /// The confirmation of Close all (`Host::ask_close_all`).
    AskCloseAll(PromptId, crabitty_core::CloseAllPrompt),
    /// Ask the one question of an application that quits.
    AskQuit(QuitPlan),
    /// Ask whether an untrusted project layout file opens: token, title,
    /// detail, the affirmative button.
    AskTrust(u64, String, String, String),
    /// A popup menu at a client point (`Host::show_menu`).
    Menu(PopupMenu, f64, f64),
    /// The system window menu at a client point.
    WindowMenu(f64, f64),
    /// Minimise.
    Minimize,
    /// Maximise or restore.
    ToggleMaximize,
    /// Enter or leave full screen.
    ToggleFullscreen,
    /// Start a move or resize as if frame part `code` were pressed.
    NcDrag(u32),
    /// Recompute the non-client area (`SWP_FRAMECHANGED`).
    FrameChanged,
    /// `window.decorations` changed: the caption mode.
    CaptionMode(bool),
    /// Open an approved URI.
    OpenUri(String),
    /// Reveal a local file.
    Reveal(std::path::PathBuf),
    /// Open the config file in its handler.
    OpenFile(std::path::PathBuf),
    /// Ask for a file (theme import).
    PickFile(ClipboardToken),
    /// Ask for a file for a plugin (plugins spec 6.6): plugin, prompt
    /// id, save, title.
    PluginFile(String, u64, bool, String, Option<String>),
    /// Apply the taskbar progress.
    Progress,
    /// Restore the window if minimised and bring it to the front
    /// (`Host::present_window`).
    Present,
    /// Show the strip's tooltip, or hide it (`Host::set_tooltip`).
    Tooltip(Option<String>),
}

/// What the [`Host`] calls change, kept apart from the terminal so both can
/// be borrowed at once.
#[derive(Debug, Default)]
struct HostState {
    wake_at: Option<Instant>,
    pointer: PointerShape,
    ime_cell: Option<[u32; 4]>,
    focused: bool,
    title: String,
    /// The core asked to close (`shell.on_exit`); see `Shell::check_close`.
    close_requested: bool,
    /// Taskbar progress to show (`TBPF_*`, completed of 100).
    progress: (i32, Option<u64>),
    /// The tooltip text asked for last.
    tooltip: Option<String>,
    /// The core began a tab drag (`Host::begin_tab_drag`); the window
    /// starts following the pointer once the message is handled.
    drag_begun: Option<TabDrag>,
}

struct WinHost<'a> {
    hwnd: HWND,
    st: &'a mut HostState,
    deferred: &'a mut Vec<Deferred>,
    link: &'a AppLink,
}

impl Host for WinHost<'_> {
    fn request_redraw(&mut self) {
        sys::invalidate(self.hwnd);
    }

    fn schedule_wake(&mut self, at: Instant) {
        if self.st.wake_at.is_some_and(|w| w <= at) {
            return;
        }
        self.st.wake_at = Some(at);
        sys::set_timer(self.hwnd, WAKE_TIMER, timer_ms(at, Instant::now()));
    }

    fn set_title(&mut self, title: &str) {
        let t = geometry::window_title(title);
        if t != self.st.title {
            sys::set_title(self.hwnd, &t);
            self.st.title = t;
        }
    }

    fn bell(&mut self) {
        if !self.st.focused {
            sys::flash(self.hwnd);
        }
    }

    fn set_clipboard(&mut self, kind: ClipboardKind, text: String) {
        // Windows has no primary selection (spec 9.7).
        if kind == ClipboardKind::Clipboard {
            let _ = sys::clipboard_set(self.hwnd, &clipboard::to_clipboard(&text));
        }
    }

    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken) {
        self.deferred.push(Deferred::ReadClipboard(kind, token));
    }

    fn ask_clipboard_read(&mut self, id: PromptId) {
        self.deferred.push(Deferred::Prompt(id));
    }

    fn set_pointer(&mut self, shape: PointerShape) {
        if self.st.pointer != shape {
            self.st.pointer = shape;
            // Applied now if the pointer is over the client area; Windows
            // asks again with WM_SETCURSOR on the next move otherwise.
            sys::set_cursor(shape.win32_cursor());
        }
    }

    fn set_ime_cursor_area(&mut self, rect: [u32; 4]) {
        if self.st.ime_cell != Some(rect) {
            self.st.ime_cell = Some(rect);
            sys::ime_place(self.hwnd, geometry::ime_rect(rect));
        }
    }

    fn request_surface_size(&mut self, width: u32, height: u32) {
        self.deferred.push(Deferred::ResizeClient(width, height));
    }

    fn set_decorations(&mut self, visible: bool) {
        // Spec 4.5: `none` hides the drawn caption; the resize frame stays.
        self.deferred.push(Deferred::CaptionMode(visible));
    }

    fn close(&mut self, status: Option<ExitStatus>) {
        // The exit status is not reported anywhere in Phase 2; the window
        // closes once `Shell::check_close` allows it.
        let _ = status;
        self.st.close_requested = true;
    }

    fn show_notification(&mut self, n: &DesktopNotification) {
        // Toasts are per process (registration, tags, activation).
        self.link
            .send(AppEvent::Notify(n.clone(), sys::hwnd_raw(self.hwnd)));
    }

    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        self.deferred.push(Deferred::Confirm(id, request.clone()));
        true
    }

    fn ask_close(&mut self, id: PromptId, prompt: &ClosePrompt) -> bool {
        self.deferred.push(Deferred::AskClose(id, prompt.clone()));
        true
    }

    /// A task dialog cannot be given new labels while it is open: the core
    /// waits a moment for a question's list before it asks.
    fn updates_open_dialogs(&self) -> bool {
        false
    }

    fn ask_close_all(&mut self, id: PromptId, prompt: &crabitty_core::CloseAllPrompt) -> bool {
        self.deferred
            .push(Deferred::AskCloseAll(id, prompt.clone()));
        true
    }

    fn close_all_windows(&mut self) -> bool {
        self.link.send(AppEvent::CloseAllForEndAll);
        true
    }

    fn quit(&mut self) -> bool {
        // The process knows every window.
        self.link.send(AppEvent::Quit(sys::hwnd_raw(self.hwnd)));
        true
    }

    fn open_uri(&mut self, uri: &str) {
        if shellexec::uri_allowed(uri) {
            self.deferred.push(Deferred::OpenUri(uri.to_owned()));
        }
    }

    fn reveal_path(&mut self, path: &std::path::Path) {
        if shellexec::reveal_allowed(path) {
            self.deferred.push(Deferred::Reveal(path.to_path_buf()));
        }
    }

    fn open_file(&mut self, path: &std::path::Path) -> bool {
        if !shellexec::open_file_allowed(path) {
            return false;
        }
        self.deferred.push(Deferred::OpenFile(path.to_path_buf()));
        true
    }

    fn chrome_changed(&mut self) {
        // The non-client area does not depend on the strip's height (the
        // whole caption is removed in WM_NCCALCSIZE); recomputing it is
        // cheap and covers a caption-mode change.
        self.deferred.push(Deferred::FrameChanged);
        sys::invalidate(self.hwnd);
    }

    fn begin_move(&mut self) {
        self.deferred.push(Deferred::NcDrag(ht::CAPTION));
    }

    fn begin_resize(&mut self, edge: Edge) {
        let code = match edge {
            Edge::Top => ht::TOP,
            Edge::TopLeft => ht::TOPLEFT,
            Edge::TopRight => ht::TOPRIGHT,
        };
        self.deferred.push(Deferred::NcDrag(code));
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

    fn show_window_menu(&mut self, x: f64, y: f64) {
        self.deferred.push(Deferred::WindowMenu(x, y));
    }

    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        let menu = PopupMenu::build(items);
        if !menu.entries.is_empty() {
            self.deferred.push(Deferred::Menu(menu, x, y));
        }
    }

    /// The same menu; while a greyed item with a reason is highlighted, the
    /// reason shows as a tooltip beside the pointer (`WM_MENUSELECT`: a
    /// menu of the system has no tooltips and this window no status line).
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        let menu = PopupMenu::build_tipped(items, tips);
        if !menu.entries.is_empty() {
            self.deferred.push(Deferred::Menu(menu, x, y));
        }
    }

    /// The bar over the terminal (`win::offer`), shown by the process; a
    /// button answers through `offer_answered` and takes the bar away.
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        if buttons.is_empty() {
            return false;
        }
        self.link.send(AppEvent::ShowOffer(
            sys::hwnd_raw(self.hwnd),
            id,
            lines.to_vec(),
            buttons.to_vec(),
        ));
        true
    }

    /// Takes the bar of question `id` away, in the process's turn of the
    /// loop (after the one that shows it); no answer is given for it.
    fn hide_offer(&mut self, id: PromptId) {
        self.link
            .send(AppEvent::HideOffer(sys::hwnd_raw(self.hwnd), id));
    }

    /// Lets any process take the foreground with its next call
    /// (`AllowSetForegroundWindow(ASFW_ANY)`), right after the person's
    /// key press or click in this window. There is no token: the other
    /// process brings its window forward itself (`present_window`).
    fn grant_activation(&mut self) -> Option<String> {
        let _ = sys::shell::allow_any_foreground();
        None
    }

    fn set_progress(&mut self, progress: Option<TabProgress>) {
        self.st.progress = shellexec::taskbar_progress(progress);
        // COM calls to the taskbar may pump messages: deferred.
        self.deferred.push(Deferred::Progress);
    }

    fn open_settings(&mut self) {
        self.link.send(AppEvent::OpenSettings);
    }

    fn show_about(&mut self) {
        self.link.send(AppEvent::ShowAbout);
    }

    fn pick_file(&mut self, token: ClipboardToken, purpose: FilePurpose) {
        match purpose {
            FilePurpose::ImportTheme => self.deferred.push(Deferred::PickFile(token)),
        }
    }

    fn request_window(&mut self, request: WindowRequest) {
        self.link.send(AppEvent::NewWindow(request));
    }

    // ------------------------------------------------------------ Phase 4

    /// Panels are windows of the process (`win::plugin_panel`).
    fn show_plugin_panel(&mut self, panel: &crabitty_core::plugins::PanelModel) -> bool {
        self.link.send(AppEvent::ShowPanel(panel.clone()));
        true
    }

    fn close_plugin_panel(&mut self, plugin: &str, panel: &str) {
        self.link
            .send(AppEvent::ClosePanel(plugin.to_owned(), panel.to_owned()));
    }

    /// The common item dialog, titled with the plugin's attribution.
    fn choose_plugin_file(&mut self, plugin: &str, prompt: u64, save: bool, title: &str) -> bool {
        self.choose_plugin_file_named(plugin, prompt, save, title, None)
    }

    /// The same, the save dialog starting with the suggested file name.
    fn choose_plugin_file_named(
        &mut self,
        plugin: &str,
        prompt: u64,
        save: bool,
        title: &str,
        suggested: Option<&str>,
    ) -> bool {
        self.deferred.push(Deferred::PluginFile(
            plugin.to_owned(),
            prompt,
            save,
            title.to_owned(),
            suggested.map(str::to_owned),
        ));
        true
    }

    fn move_tab_to_new_window(&mut self, tab: DetachedTab) -> Result<(), DetachedTab> {
        self.link.send(AppEvent::Detached(tab));
        Ok(())
    }

    /// The other window takes the tab now, through the process's list of
    /// windows (`AppLink::window`): its state is borrowed for the call and
    /// its `TerminalWindow::adopt_tab` answers, so the core has the
    /// `Result` before it goes on. A window that is gone, busy in a modal
    /// loop (its state borrowed) or this window itself gives the tab back
    /// untouched.
    fn move_tab_to_window(
        &mut self,
        window: WindowId,
        tab: DetachedTab,
    ) -> Result<(), DetachedTab> {
        match self.link.window(window) {
            Some(target) if target.hwnd != self.hwnd => adopt_into(&target, tab),
            _ => Err(tab),
        }
    }

    /// No OLE: the press on the tab took the mouse capture already
    /// (`Shell::mouse_button`), so this window goes on getting the moves
    /// and the release wherever the pointer is, and follows the drag from
    /// the end of the message being handled (`win::drag`). Refused when
    /// the capture is not this window's (the button is not held here).
    fn begin_tab_drag(&mut self, drag: &TabDrag) -> bool {
        if !sys::has_capture(self.hwnd) {
            return false;
        }
        self.st.drag_begun = Some(drag.clone());
        sys::set_cursor(Some(Win32Cursor::SizeAll));
        true
    }

    /// Plugins' views open as tabs of the window, drawn by the core; keys
    /// (`WM_KEYDOWN` through the shell's translation) and committed
    /// input-method text (`WM_IME_COMPOSITION`) reach the core's
    /// `handle_input`, which gives them to a view tab that shows.
    fn view_tabs(&self) -> bool {
        true
    }

    /// A plugin's call about windows (`win::plugin_windows`), done by the
    /// process from its own turn of the loop.
    fn plugin_window_call(
        &mut self,
        plugin: &str,
        token: u64,
        call: crabitty_core::plugins::windows::WindowCall,
    ) -> bool {
        self.link
            .send(AppEvent::PluginCall(plugin.to_owned(), token, call));
        true
    }

    /// Restored if minimised, then brought to the front (the requesting
    /// launch or window called `AllowSetForegroundWindow`); when Windows
    /// refuses the foreground, the taskbar button flashes instead.
    fn present_window(&mut self, activation_token: Option<&str>) {
        let _ = activation_token;
        self.deferred.push(Deferred::Present);
    }

    /// The windows of an earlier run come back (`win::restore`), from the
    /// process's own turn of the loop.
    fn restore_windows(&mut self) {
        self.link.send(AppEvent::RestoreWindows);
    }

    /// A tracking tooltip below the pointer (`sys::place::Tooltip`).
    fn set_tooltip(&mut self, text: Option<&str>) {
        let text = text.map(str::to_owned);
        if self.st.tooltip != text {
            self.st.tooltip.clone_from(&text);
            self.deferred.push(Deferred::Tooltip(text));
        }
    }

    /// The process's one help window (`win::help`), from the process's
    /// own turn of the loop.
    fn open_help(&mut self, page: Option<&str>) -> bool {
        self.link.send(AppEvent::OpenHelp(page.map(str::to_owned)));
        true
    }
}

/// The keyboard layout through `ToUnicodeEx`.
struct WinLayout(Keyboard);

impl WinLayout {
    fn result(n: i32, units: &[u16]) -> Translated {
        let s = String::from_utf16_lossy(units);
        match n {
            0 => Translated::None,
            n if n < 0 => s.chars().next().map_or(Translated::None, Translated::Dead),
            _ => Translated::Text(s),
        }
    }
}

impl Layout for WinLayout {
    fn translate(&mut self, vkey: u16, scancode: u16) -> Translated {
        let (n, u) = self.0.to_unicode(vkey, scancode, true, false);
        Self::result(n, &u)
    }

    fn peek(&mut self, vkey: u16, scancode: u16, shift: bool) -> Translated {
        let (n, u) = self.0.to_unicode(vkey, scancode, false, shift);
        Self::result(n, &u)
    }

    fn map_char(&mut self, vkey: u16) -> Option<char> {
        // Bit 31 marks a dead key (MapVirtualKeyExW docs).
        char::from_u32(self.0.map_char(vkey) & 0x7FFF_FFFF).filter(|&c| c != '\0')
    }
}

/// One keystroke message (`WM_KEYDOWN`, `WM_SYSKEYDOWN` and their
/// releases) of another window of ours as the core's key events, through
/// `translator` and the keyboard layout in force: the settings window's
/// "Add a key".
pub(crate) fn translate_key_message(
    translator: &mut KeyTranslator,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Vec<crabitty_core::KeyInput> {
    let vkey = (wparam.0 & 0xFFFF) as u16;
    let flags = keys::decode_key_lparam(lparam.0);
    let mut layout = WinLayout(Keyboard::current());
    translator.translate(&mut layout, vkey, flags, key_states())
}

fn key_states() -> KeyStates {
    let d = |v| sys::key_state(v).0;
    KeyStates {
        lshift: d(vk::LSHIFT),
        rshift: d(vk::RSHIFT),
        lctrl: d(vk::LCONTROL),
        rctrl: d(vk::RCONTROL),
        lalt: d(vk::LMENU),
        ralt: d(vk::RMENU),
        lwin: d(vk::LWIN),
        rwin: d(vk::RWIN),
        caps_on: sys::key_state(vk::CAPITAL).1,
        num_on: sys::key_state(vk::NUMLOCK).1,
    }
}

/// GPU objects of the window. Field order is drop order: the backend (and
/// its surface) before the composition visual it presents to.
#[derive(Debug)]
pub(crate) struct Gpu {
    pub backend: WgpuBackend,
    _composition: Composition,
}

impl Gpu {
    /// A device for the window: the default (low-power) adapter, else the
    /// software adapter (WARP; remote sessions and machines without a
    /// usable GPU driver). Returns the context and whether WARP was used.
    pub(crate) fn context() -> Result<(GpuContext, bool), String> {
        match GpuContext::create(GpuOptions::default()) {
            Ok(c) => Ok((c, false)),
            Err(first) => GpuContext::create(GpuOptions {
                low_power: true,
                force_fallback_adapter: true,
            })
            .map(|c| (c, true))
            .map_err(|second| format!("{first}; software adapter: {second}")),
        }
    }

    /// The device of this window for another window of the process (one
    /// device, one swapchain and visual per window; wgpu's handles are
    /// reference-counted clones).
    pub(crate) fn shared_context(&self) -> GpuContext {
        let c = self.backend.context();
        GpuContext {
            instance: c.instance.clone(),
            adapter: c.adapter.clone(),
            device: c.device.clone(),
            queue: c.queue.clone(),
        }
    }

    /// Creates the composition tree and a backend presenting to it.
    ///
    /// wgpu-hal 30.0.2 (`dx12/mod.rs`, `Surface::configure`) creates the
    /// swapchain with `CreateSwapChainForComposition` and calls
    /// `SetContent` on our visual only when it creates a swapchain, i.e.
    /// in the first `configure` (inside `WgpuBackend::with_surface`);
    /// later configures (resize, `Outdated`) call `ResizeBuffers` on the
    /// same swapchain, which needs no new `SetContent` or `Commit`. For a
    /// caller-supplied visual wgpu does not commit, so the commit here,
    /// after the backend exists, is what makes the content visible. A new
    /// device (loss) creates a new `Gpu`, so a new swapchain, content and
    /// commit.
    pub(crate) fn new(
        hwnd: HWND,
        ctx: GpuContext,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let composition = Composition::new(hwnd).map_err(|e| format!("DirectComposition: {e}"))?;
        let visual = composition
            .visual_ptr()
            .ok_or_else(|| "DirectComposition: null visual".to_owned())?;
        let backend =
            WgpuBackend::with_surface(ctx, SurfaceTarget::CompositionVisual(visual), width, height)
                .map_err(|e| e.to_string())?;
        composition
            .commit()
            .map_err(|e| format!("DirectComposition commit: {e}"))?;
        Ok(Self {
            backend,
            _composition: composition,
        })
    }
}

/// The window state.
pub(crate) struct Shell {
    terminal: Option<TerminalWindow>,
    gpu: Option<Gpu>,
    host: HostState,
    waker: Arc<WinWaker>,
    keys: KeyTranslator,
    alt_numpad: AltNumpad,
    utf16: Utf16Assembler,
    clicks: ClickCounter,
    wheel: WheelAccumulator,
    hwheel: WheelAccumulator,
    buttons: u8,
    tracking_leave: bool,
    dpi: u32,
    exit_after: Option<ExitAfter>,
    first_frame: bool,
    first_content: bool,
    /// A frame was drawn after the core asked to close.
    drew_after_close_request: bool,
    closing: bool,
    /// The question of an application that quits, until `WM_APP_QUIT`.
    quit_plan: Option<QuitPlan>,
    /// The question before an untrusted project layout file opens, until
    /// `WM_APP_TRUST`: token, title, detail, the affirmative button.
    trust_ask: Option<(u64, String, String, String)>,
    /// The process was told that this session window got its first
    /// layout.
    laid_out_told: bool,
    in_size_move: bool,
    device_resets: u32,
    reported_error: bool,
    colors: Option<(u8, u8, u8, u8, u8, u8)>,
    // Phase 3.
    link: std::rc::Rc<AppLink>,
    id: Option<WindowId>,
    build: Option<u32>,
    tracker: ButtonTracker,
    nc_tracking: bool,
    frame: FrameState,
    fullscreen: Option<sys::nc::Windowed>,
    /// `(backdrop, blur)` last applied.
    backdrop: Option<(crabitty_config::model::Backdrop, bool)>,
    taskbar_msg: u32,
    taskbar_ready: bool,
    /// The strip's tooltip, made at its first use.
    tooltip: Option<sys::place::Tooltip>,
    /// The popup menu being tracked, for the reasons of its greyed items
    /// (`WM_MENUSELECT`).
    menu_open: Option<PopupMenu>,
    /// A tab drag that began in this window and left its strip.
    drag: Option<drag::Run>,
    /// Buttons whose release must not reach the core (`mouse_button` bits):
    /// pressed while a tab drag ran, or held when one was cancelled.
    swallow: u8,
    /// The window's test report last written (`window_report`).
    report_last: String,
}

impl Shell {
    pub(crate) fn new(
        waker: Arc<WinWaker>,
        exit_after: Option<ExitAfter>,
        link: std::rc::Rc<AppLink>,
        build: Option<u32>,
    ) -> Self {
        Self {
            link,
            id: None,
            build,
            tracker: ButtonTracker::default(),
            nc_tracking: false,
            frame: FrameState::Normal,
            fullscreen: None,
            backdrop: None,
            taskbar_msg: sys::shell::taskbar_button_created_msg(),
            taskbar_ready: false,
            tooltip: None,
            menu_open: None,
            drag: None,
            swallow: 0,
            report_last: String::new(),
            terminal: None,
            gpu: None,
            host: HostState {
                focused: true,
                ..HostState::default()
            },
            waker,
            keys: KeyTranslator::default(),
            alt_numpad: AltNumpad::default(),
            utf16: Utf16Assembler::default(),
            clicks: ClickCounter::default(),
            wheel: WheelAccumulator::default(),
            hwheel: WheelAccumulator::default(),
            buttons: 0,
            tracking_leave: false,
            dpi: geometry::BASE_DPI,
            exit_after,
            first_frame: false,
            first_content: false,
            drew_after_close_request: false,
            closing: false,
            quit_plan: None,
            trust_ask: None,
            laid_out_told: false,
            in_size_move: false,
            device_resets: 0,
            reported_error: false,
            colors: None,
        }
    }

    /// Closes the window once the core asked for it (`Host::close`). With
    /// `--exit-after`, the window first draws one more frame so that a
    /// program that printed and exited at once (`-e cmd /c echo ok`) still
    /// reaches the requested milestone; the milestone itself closes the
    /// window when it comes first.
    fn check_close(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        if !self.host.close_requested || self.closing {
            return;
        }
        let waiting = match self.exit_after {
            Some(ExitAfter::FirstFrame) => !self.first_frame,
            Some(ExitAfter::FirstContent) => !self.first_content,
            None => false,
        };
        if waiting && !self.drew_after_close_request && self.gpu.is_some() {
            sys::invalidate(hwnd);
            return;
        }
        self.close(deferred);
    }

    fn close(&mut self, deferred: &mut Vec<Deferred>) {
        if !self.closing {
            self.closing = true;
            deferred.push(Deferred::Close);
        }
    }

    /// Installs the terminal and the GPU objects once both exist; the
    /// caption is drawn unless `window.decorations = "none"` (spec 4.5).
    pub(crate) fn attach(
        &mut self,
        hwnd: HWND,
        terminal: TerminalWindow,
        gpu: Gpu,
        deferred: &mut Vec<Deferred>,
    ) {
        self.dpi = sys::dpi_for_window(hwnd);
        self.id = Some(terminal.id());
        let drawn = terminal.decorations();
        self.terminal = Some(terminal);
        self.gpu = Some(gpu);
        self.with_terminal(hwnd, deferred, |t, h| {
            t.set_caption_mode(
                h,
                if drawn {
                    CaptionMode::Drawn
                } else {
                    CaptionMode::System
                },
            );
        });
        self.apply_title_colors(hwnd);
        self.apply_backdrop(hwnd, deferred);
        // The window menu's About entry (spec 17); WM_SYSCOMMAND runs it.
        sys::nc::append_system_menu_item(
            hwnd,
            crate::menu::SYSTEM_MENU_ABOUT,
            &crate::menu::system_menu_about_text(),
        );
        deferred.push(Deferred::FrameChanged);
        sys::invalidate(hwnd);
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
        self.gpu.as_ref().map(Gpu::shared_context)
    }

    /// Runs `f` with the terminal and a host for this window.
    pub(crate) fn with_terminal<R>(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host) -> R,
    ) -> Option<R> {
        let t = self.terminal.as_mut()?;
        let mut host = WinHost {
            hwnd,
            st: &mut self.host,
            deferred,
            link: &self.link,
        };
        Some(f(t, &mut host))
    }

    /// What closing this window involves (`quit_plan`). `None` before the
    /// terminal is attached.
    pub(crate) fn close_state(&self) -> Option<CloseState> {
        self.terminal.as_ref().map(TerminalWindow::close_state)
    }

    /// The application quits and this window asks its one question. The
    /// dialog is modal, so it runs from a message of this window's own,
    /// outside the process's state.
    pub(crate) fn ask_quit(&mut self, hwnd: HWND, plan: QuitPlan) {
        self.quit_plan = Some(plan);
        sys::post_message(sys::hwnd_raw(hwnd), WM_APP_QUIT);
    }

    /// The question before an untrusted project layout file opens
    /// (`win::project`). The dialog is modal, so it runs from a message of
    /// this window's own, outside the process's state; the answer goes
    /// back as `AppEvent::TrustAnswered`.
    pub(crate) fn ask_trust(
        &mut self,
        hwnd: HWND,
        token: u64,
        title: &str,
        detail: &str,
        accept: &str,
    ) {
        self.trust_ask = Some((
            token,
            title.to_owned(),
            detail.to_owned(),
            accept.to_owned(),
        ));
        sys::post_message(sys::hwnd_raw(hwnd), WM_APP_TRUST);
    }

    /// Whether the window is in full screen.
    pub(crate) fn is_fullscreen(&self) -> bool {
        self.fullscreen.is_some()
    }

    /// This window's part of an application that quits.
    pub(crate) fn quit_close(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        choice: Option<CloseChoice>,
    ) {
        self.with_terminal(hwnd, deferred, |t, h| t.quit_close(h, choice));
        self.check_close(hwnd, deferred);
        sys::invalidate(hwnd);
    }

    /// This window's part of Close all, after the sessions were ended.
    pub(crate) fn close_for_end_all(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        self.with_terminal(hwnd, deferred, |t, h| t.close_for_end_all(h));
        self.check_close(hwnd, deferred);
        sys::invalidate(hwnd);
    }

    /// A configuration reload of the process reaches this window.
    pub(crate) fn reload(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        event: crabitty_config::ReloadEvent,
    ) {
        self.with_terminal(hwnd, deferred, |t, h| t.config_reloaded(h, event));
        self.apply_title_colors(hwnd);
        self.apply_backdrop(hwnd, deferred);
    }

    /// The system backdrop per `window.backdrop` (spec 16), on attach and
    /// after every reload. DWM draws the material behind every pixel our
    /// premultiplied composition surface leaves translucent: the default
    /// background below `window.opacity` 1, and the strip, which the core
    /// draws without its opaque bar while a material is in effect
    /// (`TerminalWindow::set_transparent_strip`). The effective state
    /// follows the build (no material before 22621) and DWM's answer; when
    /// Windows turns the material off itself (transparency effects off,
    /// battery saver) DWM fills the backdrop with a solid colour, so the
    /// strip stays readable without our bar (spec 16; unverified until the
    /// owner's Windows checklist).
    fn apply_backdrop(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let Some(t) = &self.terminal else { return };
        let w = &t.config().window;
        let key = (w.backdrop, w.blur);
        if self.backdrop == Some(key) {
            return;
        }
        self.backdrop = Some(key);
        let (backdrop, blur) = key;
        let choice = appearance::backdrop_choice(backdrop, blur, self.build);
        let applied = choice
            .system_type
            .is_some_and(|v| sys::nc::set_backdrop(hwnd, v));
        let material = choice.material && applied;
        sys::nc::extend_frame(hwnd, caption::frame_margins(material));
        self.with_terminal(hwnd, deferred, |t, h| t.set_transparent_strip(h, material));
        trace::set_info(
            "backdrop",
            format!(
                "{:?} (DWMSBT {:?}, applied {applied}, build {:?})",
                backdrop, choice.system_type, self.build
            ),
        );
    }

    /// A checked single-instance request (`Instance::check_open` chose
    /// this window): the tab opens here. `None` before the terminal is
    /// attached.
    pub(crate) fn open_request(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        request: &WindowRequest,
    ) -> Option<Result<TabId, String>> {
        self.with_terminal(hwnd, deferred, |t, h| {
            t.open_request(h, request).map_err(|e| e.to_string())
        })
    }

    /// Binds the window to a session (remote-sessions spec 10.1).
    pub(crate) fn open_session(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        request: &WindowRequest,
    ) {
        self.with_terminal(hwnd, deferred, |t, h| t.open_session_window(h, request));
    }

    /// A toast about this window was clicked (spec 11.4).
    pub(crate) fn notification_clicked(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        id: crabitty_core::notify::NotificationId,
    ) -> bool {
        self.with_terminal(hwnd, deferred, |t, h| t.notification_clicked(h, id))
            .unwrap_or(false)
    }

    /// The caption buttons' hover and press state to the core.
    fn caption_state(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let (hover, pressed) = (self.tracker.hover, self.tracker.pressed);
        self.with_terminal(hwnd, deferred, |t, h| {
            t.set_caption_buttons(h, hover, pressed);
            // The caption's buttons are non-client parts, which the core's
            // own pointer path never sees: their tooltips are set here.
            let tip =
                hover.and_then(|b| t.chrome_tooltip(crabitty_core::chrome::ChromeHit::Caption(b)));
            h.set_tooltip(tip.as_deref());
        });
    }

    /// `WM_MENUSELECT` while a popup menu of ours is tracked: the reason
    /// of a highlighted greyed item, as a tooltip beside the pointer; none
    /// for any other item, or when the menu closes.
    fn menu_select(&mut self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
        const CLOSED: u32 = 0xFFFF;
        let item = (wparam.0 & 0xFFFF) as u32;
        let flags = ((wparam.0 >> 16) & 0xFFFF) as u32;
        let closed = flags == CLOSED && lparam.0 == 0;
        let tip = if closed {
            None
        } else {
            self.menu_open
                .as_ref()
                .and_then(|m| m.tip_for(item))
                .map(str::to_owned)
        };
        if self.tooltip.is_none() && tip.is_some() {
            self.tooltip = sys::place::Tooltip::new(hwnd);
        }
        let scale = geometry::scale_for_dpi(self.dpi).0;
        let (x, y) = sys::place::cursor();
        // Beside the pointer, off the menu's text.
        let beside = (28.0 * scale).round() as i32;
        if let Some(t) = self.tooltip.as_mut() {
            t.set(tip.as_deref(), x + beside, y);
        }
    }

    /// `WM_NCHITTEST`.
    fn nc_hit_test(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> u32 {
        let default = sys::def_window_proc(hwnd, msg, wparam, lparam).0 as u32;
        if self.fullscreen.is_some() {
            return ht::CLIENT;
        }
        let (sx, sy) = mouse::point_from_lparam(lparam.0);
        let (x, y) = sys::screen_to_client(hwnd, sx, sy);
        let (w, _) = sys::client_size(hwnd);
        let band = caption::top_band(self.frame, geometry::scale_for_dpi(self.dpi).0);
        let terminal = self.terminal.as_ref();
        caption::nc_hit(default, x, y, w as i32, band, || {
            terminal.map_or(crabitty_core::chrome::ChromeHit::Client, |t| {
                t.chrome_hit(f64::from(x), f64::from(y))
            })
        })
    }

    /// Non-client mouse messages over the drawn caption buttons (spec 4.5).
    fn nc_mouse(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        deferred: &mut Vec<Deferred>,
    ) -> Option<LRESULT> {
        use windows::Win32::UI::WindowsAndMessaging::{
            WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSEMOVE,
        };
        let code = wparam.0 as u32;
        let r = match msg {
            WM_NCMOUSEMOVE => {
                if !self.nc_tracking {
                    self.nc_tracking = sys::track_leave_nc(hwnd);
                }
                self.tracker.nc_move(code)
            }
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => self.tracker.nc_down(code),
            WM_NCLBUTTONUP => self.tracker.nc_up(code),
            _ => self.tracker.leave(),
        };
        if r.changed {
            self.caption_state(hwnd, deferred);
        }
        match r.clicked {
            Some(crabitty_core::chrome::CaptionButton::Minimize) => {
                deferred.push(Deferred::Minimize)
            }
            Some(crabitty_core::chrome::CaptionButton::Maximize) => {
                deferred.push(Deferred::ToggleMaximize)
            }
            Some(crabitty_core::chrome::CaptionButton::Close) => self.user_close(hwnd, deferred),
            None => {}
        }
        // Over the buttons, nothing goes to DefWindowProc (it would draw
        // the legacy buttons); elsewhere (the caption) it moves, maximises
        // on double-click and opens the system menu.
        r.consumed.then_some(LRESULT(0))
    }

    /// The user closes the window (caption button, `WM_CLOSE`): the core
    /// may ask first (`tabs.confirm_close`).
    fn user_close(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let now = self
            .with_terminal(hwnd, deferred, |t, h| t.close_requested(h))
            .unwrap_or(true);
        if now {
            self.close(deferred);
        }
    }

    /// The window's frame state from `WM_SIZE`.
    fn size_state(&mut self, hwnd: HWND, kind: u32, deferred: &mut Vec<Deferred>) {
        const SIZE_RESTORED: u32 = 0;
        const SIZE_MAXIMIZED: u32 = 2;
        if self.fullscreen.is_some() {
            return;
        }
        let state = match kind {
            SIZE_MAXIMIZED => FrameState::Maximized,
            SIZE_RESTORED => FrameState::Normal,
            _ => return,
        };
        if state != self.frame {
            self.frame = state;
            let max = state == FrameState::Maximized;
            self.with_terminal(hwnd, deferred, |t, h| t.set_maximized(h, max));
        }
    }

    /// `WM_SETTINGCHANGE`: the light/dark choice (spec 9.5) is read again
    /// by the process.
    fn setting_change(&mut self, lparam: LPARAM) {
        if sys::lparam_str(lparam).is_some_and(|a| appearance::is_color_set_change(&a)) {
            self.link.send(AppEvent::SettingChange);
        }
    }

    /// Dark mode and caption colours follow the terminal's default colours
    /// (our choice; Mica and other materials are Phase 3).
    fn apply_title_colors(&mut self, hwnd: HWND) {
        let Some(t) = &self.terminal else { return };
        let c = &t.config().colors;
        let (bg, fg) = (c.background, c.foreground);
        let key = (bg.r, bg.g, bg.b, fg.r, fg.g, fg.b);
        if self.colors == Some(key) {
            return;
        }
        self.colors = Some(key);
        let _ = sys::dwm_title_colors(
            hwnd,
            geometry::is_dark(bg.r, bg.g, bg.b),
            geometry::colorref(bg.r, bg.g, bg.b),
            geometry::colorref(fg.r, fg.g, fg.b),
        );
    }

    fn input(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, event: InputEvent) {
        let Some(t) = self.terminal.as_mut() else {
            return;
        };
        let mut host = WinHost {
            hwnd,
            st: &mut self.host,
            link: &self.link,
            deferred,
        };
        t.handle_input(&mut host, event);
    }

    fn wake(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        if let Some(t) = self.terminal.as_mut() {
            let mut host = WinHost {
                hwnd,
                st: &mut self.host,
                link: &self.link,
                deferred,
            };
            t.on_wake(&mut host, Instant::now());
            // The folders its shells reported, and a session window's
            // first layout, for the look for a project's layout file
            // (`win::project`).
            let folders: Vec<std::path::PathBuf> = t
                .take_reported_folders()
                .into_iter()
                .map(|(_, folder)| folder)
                .collect();
            let first_layout = !self.laid_out_told && t.is_session() && t.session_size().is_some();
            if (!folders.is_empty() || first_layout)
                && let Some(id) = self.id
            {
                self.laid_out_told |= first_layout;
                self.link.send(AppEvent::Woke(id, folders, first_layout));
            }
        }
        self.apply_title_colors(hwnd);
    }

    /// The window moved or changed size: once the move is over, the
    /// process records which monitor the window is on.
    fn tell_moved(&self, done: bool) {
        if let Some(id) = self.id {
            self.link.send(AppEvent::Moved(id, done));
        }
    }

    /// Re-reads the client size and DPI and tells the backend and the core.
    pub(crate) fn refresh_surface(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let (w, h) = sys::client_size(hwnd);
        if w == 0 || h == 0 {
            return;
        }
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.backend.resize(w, h);
        }
        if let Some(t) = self.terminal.as_mut() {
            let mut host = WinHost {
                hwnd,
                st: &mut self.host,
                link: &self.link,
                deferred,
            };
            t.surface_changed(&mut host, geometry::surface(w, h, self.dpi));
        }
    }

    fn paint(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        sys::validate(hwnd);
        let (Some(t), Some(gpu)) = (self.terminal.as_mut(), self.gpu.as_mut()) else {
            return;
        };
        // One attempt after a close request is enough, drawn or not (a
        // failing surface must not keep the window open).
        if self.host.close_requested {
            self.drew_after_close_request = true;
        }
        match t.render(&mut gpu.backend, WgpuTarget::Surface, Instant::now()) {
            Ok(report) => {
                // `present` has returned: the presentation marks use this
                // time (see PRESENT_SOURCE); the core marked the
                // submission already.
                let presented = sys::qpc_ns();
                self.device_resets = 0;
                // What the frame showed, for a test that drives the
                // program from outside; nothing without its variable.
                crate::view_report::after_frame(t);
                window_report::after_frame(
                    t,
                    sys::hwnd_raw(hwnd),
                    self.host.focused,
                    &mut self.report_last,
                );
                if let Some(at) = report.wake_at {
                    sys::set_timer(hwnd, REDRAW_TIMER, timer_ms(at, Instant::now()));
                }
                if !self.first_frame {
                    self.first_frame = true;
                    trace::mark_at("first_frame_presented", presented, PRESENT_SOURCE);
                    // The process starts its after-first-frame work
                    // (config watcher, appearance, IPC) from here.
                    if let Some(id) = self.id {
                        self.link.send(AppEvent::FirstFrame(id));
                    }
                    // The plugin host may start now (plugins spec 4.1):
                    // the core asks the factory `run_with_instance`
                    // installed, behind `plugins.enabled`.
                    let mut host = WinHost {
                        hwnd,
                        st: &mut self.host,
                        link: &self.link,
                        deferred,
                    };
                    t.first_frame_presented(&mut host);
                    if self.exit_after == Some(ExitAfter::FirstFrame) {
                        trace::finish();
                        self.close(deferred);
                    }
                }
                if report.first_content {
                    self.first_content = true;
                    trace::mark_at("first_content_presented", presented, PRESENT_SOURCE);
                    trace::finish();
                    if self.exit_after == Some(ExitAfter::FirstContent) {
                        self.close(deferred);
                    }
                }
            }
            Err(BackendError::Outdated) => {
                // Occluded or resized under us (wgpu reconfigured at the
                // last size); draw again on the next turn.
                self.refresh_surface(hwnd, deferred);
                sys::invalidate(hwnd);
            }
            // `render` already reset the backend and invalidated the
            // renderer's GPU state.
            Err(BackendError::Lost) => self.recover_device(hwnd, deferred),
            Err(e) => {
                if !self.reported_error {
                    self.reported_error = true;
                    eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
                }
            }
        }
    }

    /// Device loss (driver update, TDR, adapter removed; Win+Ctrl+Shift+B
    /// resets the graphics driver): a lost device stays lost, so the
    /// backend (one per device, as the core expects) and the composition
    /// tree are dropped and a new device, swapchain and visual are created;
    /// then draw again. `render` has already invalidated the renderer's GPU
    /// state, so the next frame uploads the atlas again.
    fn recover_device(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        self.device_resets += 1;
        // Surface before visual (field order of `Gpu`); the composition
        // target must be gone before a new one is created for the window.
        drop(self.gpu.take());
        if self.device_resets > MAX_DEVICE_RESETS {
            self.fatal("the GPU device was lost repeatedly", deferred);
            return;
        }
        let (w, h) = sys::client_size(hwnd);
        let gpu = Gpu::context().and_then(|(ctx, _)| Gpu::new(hwnd, ctx, w.max(1), h.max(1)));
        match gpu {
            Ok(gpu) => {
                self.gpu = Some(gpu);
                if let Some(t) = self.terminal.as_mut() {
                    startup::backend_replaced(t);
                }
                sys::invalidate(hwnd);
            }
            Err(e) => self.fatal(&format!("cannot recreate the GPU device: {e}"), deferred),
        }
    }

    /// An error the window cannot recover from: reported on standard error
    /// (a release build has none unless redirected) and the window closes.
    fn fatal(&mut self, text: &str, deferred: &mut Vec<Deferred>) {
        eprintln!("{}: {text}", crabitty_brand::BINARY_NAME);
        self.close(deferred);
    }

    fn key(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<Deferred>,
    ) -> Option<LRESULT> {
        let vkey = (wparam.0 & 0xFFFF) as u16;
        let flags = keys::decode_key_lparam(lparam.0);
        let states = key_states();
        match self.alt_numpad.key(vkey, flags, states, self.keys.altgr()) {
            SystemKey::Terminal => {}
            // Alt+F4 keeps closing the window, as everywhere on Windows.
            SystemKey::Default => return None,
            SystemKey::WindowMenu => {
                sys::post_window_menu(hwnd);
                return Some(LRESULT(0));
            }
            SystemKey::NumpadEntry => {
                sys::translate(hwnd, msg, wparam, lparam);
                return Some(LRESULT(0));
            }
            SystemKey::NumpadCommit => sys::translate(hwnd, msg, wparam, lparam),
        }
        if vkey == vk::CONTROL && !flags.extended {
            let cur = KeyMsg {
                vk: vkey,
                flags,
                time: sys::message_time(),
            };
            let next = sys::peek_key_message(hwnd).map(|(_, w, l, time)| KeyMsg {
                vk: (w & 0xFFFF) as u16,
                flags: keys::decode_key_lparam(l),
                time,
            });
            if keys::is_altgr_fake_ctrl(cur, next) {
                self.keys.fake_ctrl(flags.released);
                return Some(LRESULT(0));
            }
        }
        let mut layout = WinLayout(Keyboard::current());
        let events = self.keys.translate(&mut layout, vkey, flags, states);
        for k in events {
            self.input(hwnd, deferred, InputEvent::Key(k));
        }
        Some(LRESULT(0))
    }

    fn mods_now(&self, wparam: WPARAM) -> Modifiers {
        let alt = sys::key_state(vk::MENU).0 && !self.keys.altgr();
        mouse::mods_from_wparam(wparam.0, alt)
    }

    fn mouse_button(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        button: MouseButton,
        pressed: bool,
        wparam: WPARAM,
        lparam: LPARAM,
    ) {
        let (x, y) = mouse::point_from_lparam(lparam.0);
        let bit = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
            MouseButton::Back => 8,
            _ => 16,
        };
        if pressed {
            // A new press is the person's own again.
            self.swallow &= !bit;
        }
        if self.drag.is_some() {
            if button == MouseButton::Left && !pressed {
                self.drop_drag(hwnd, deferred, x, y);
            } else if pressed {
                // Other buttons while a tab is dragged: neither the press
                // nor its release reaches the core.
                self.swallow |= bit;
            } else {
                self.swallow &= !bit;
            }
            return;
        }
        if !pressed && self.swallow & bit != 0 {
            self.swallow &= !bit;
            self.buttons &= !bit;
            if self.buttons == 0 {
                sys::release_capture();
            }
            return;
        }
        let clicks = if pressed {
            if self.buttons == 0 {
                sys::capture(hwnd);
            }
            self.buttons |= bit;
            let (ms, rect) = sys::double_click(self.dpi);
            self.clicks
                .press(button, sys::message_time(), x, y, ms, rect)
        } else {
            self.buttons &= !bit;
            if self.buttons == 0 {
                sys::release_capture();
            }
            1
        };
        let event = MouseInput {
            kind: if pressed {
                MouseInputKind::Press(button)
            } else {
                MouseInputKind::Release(button)
            },
            x: f64::from(x),
            y: f64::from(y),
            mods: self.mods_now(wparam),
            clicks,
        };
        self.input(hwnd, deferred, InputEvent::Mouse(event));
    }

    // ------------------------------------------------- moving tabs, drag

    /// Takes the tab in `slot` into this window
    /// (`TerminalWindow::adopt_tab`); a tab the core refuses, or one this
    /// window cannot take now (no terminal yet), stays in `slot`.
    pub(crate) fn adopt_tab(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        slot: &mut Option<DetachedTab>,
    ) -> bool {
        self.with_terminal(hwnd, deferred, |t, h| {
            let Some(tab) = slot.take() else {
                return false;
            };
            match t.adopt_tab(h, tab) {
                Ok(()) => true,
                Err(back) => {
                    *slot = Some(back);
                    false
                }
            }
        })
        .unwrap_or(false)
    }

    /// The core began a tab drag while the message was handled: from now
    /// on this window follows the pointer (`win::drag`), starting at the
    /// point the core named.
    fn start_drag(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, begun: TabDrag) {
        if self.drag.is_some() {
            return;
        }
        let (back, text) = self
            .terminal
            .as_ref()
            .map_or((0x0020_2020, 0x00F0_F0F0), |t| {
                let c = &t.config().colors;
                (
                    geometry::colorref(c.background.r, c.background.g, c.background.b),
                    geometry::colorref(c.foreground.r, c.foreground.g, c.foreground.b),
                )
            });
        self.drag = Some(drag::Run::new(&begun.title, back, text));
        self.drag_to(
            hwnd,
            deferred,
            begun.x.round() as i32,
            begun.y.round() as i32,
        );
    }

    /// The window of this process under screen point (`sx`, `sy`) and the
    /// point in its client area (`cx`, `cy` is the same point in this
    /// window's). Every window's client pixels are physical pixels of its
    /// own monitor's scale (Per-Monitor v2), which is what its core takes.
    fn window_under(
        &self,
        hwnd: HWND,
        (cx, cy): (i32, i32),
        (sx, sy): (i32, i32),
    ) -> Option<(WindowId, f64, f64)> {
        let top = sys::top_window_at(sx, sy)?;
        if top == hwnd {
            return Some((self.id?, f64::from(cx), f64::from(cy)));
        }
        let (id, w) = self.link.window_by_handle(top)?;
        let (x, y) = sys::screen_to_client(w.hwnd, sx, sy);
        Some((id, f64::from(x), f64::from(y)))
    }

    /// The dragged tab's pointer is at client point (`cx`, `cy`) of this
    /// window.
    fn drag_to(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, cx: i32, cy: i32) {
        let screen = sys::nc::client_to_screen(hwnd, cx, cy);
        let under = self.window_under(hwnd, (cx, cy), screen);
        let Some(run) = self.drag.as_mut() else {
            return;
        };
        let steps = run.tracker.moved(under);
        run.follow(screen.0, screen.1);
        self.drag_steps(hwnd, deferred, steps, screen);
        // A window under the pointer may have set its own pointer shape.
        if self.drag.is_some() {
            sys::set_cursor(Some(Win32Cursor::SizeAll));
        }
    }

    /// The button was released at client point (`cx`, `cy`): the drag ends
    /// onto the window there, or outside every window.
    fn drop_drag(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, cx: i32, cy: i32) {
        self.buttons &= !1;
        let screen = sys::nc::client_to_screen(hwnd, cx, cy);
        let under = self.window_under(hwnd, (cx, cy), screen);
        let steps = self
            .drag
            .as_mut()
            .map(|r| r.tracker.released(under))
            .unwrap_or_default();
        self.drag_steps(hwnd, deferred, steps, screen);
        self.drag = None;
        // Released while the drag is over (a borrowed state turns the
        // `WM_CAPTURECHANGED` this sends away, and nothing drags any more).
        if self.buttons == 0 {
            sys::release_capture();
        }
    }

    /// Escape, or the capture was taken away (`lost`): nothing moves. A
    /// button still held does not reach the core when it is released.
    fn cancel_drag(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, lost: bool) {
        let steps = self
            .drag
            .as_mut()
            .map(|r| r.tracker.cancelled())
            .unwrap_or_default();
        self.drag_steps(hwnd, deferred, steps, sys::place::cursor());
        self.drag = None;
        self.swallow |= self.buttons;
        self.buttons = 0;
        if !lost {
            sys::release_capture();
        }
    }

    /// Makes the calls of a drag's steps (`crate::tab_drag`), in order.
    /// `screen` is the pointer on the screen (where a tab dropped outside
    /// every window opens).
    fn drag_steps(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        steps: Vec<Step<WindowId>>,
        screen: (i32, i32),
    ) {
        for step in steps {
            match step {
                Step::Over { window, x, y } => self.on_window(hwnd, deferred, window, |t, h| {
                    let _ = t.tab_drag_over(h, x, y);
                }),
                Step::Left(window) => {
                    self.on_window(hwnd, deferred, window, |t, h| t.tab_drag_left(h));
                }
                Step::Onto { window, x, y } => {
                    let index = if Some(window) == self.id {
                        self.terminal.as_ref().and_then(|t| t.tab_drop_index(x, y))
                    } else {
                        self.link
                            .window(window)
                            .and_then(|w| {
                                w.with(|s, _| s.terminal().map(|t| t.tab_drop_index(x, y)))
                            })
                            .flatten()
                            .flatten()
                    };
                    self.end_drag(hwnd, deferred, TabDragEnd::Onto { window, index });
                }
                Step::Outside => {
                    // Queued before the core's `Detached`, so the window
                    // the tab becomes opens where it was dropped.
                    self.link.send(AppEvent::DropPoint(screen.0, screen.1));
                    self.end_drag(hwnd, deferred, TabDragEnd::Outside);
                }
                Step::Cancelled => self.end_drag(hwnd, deferred, TabDragEnd::Cancelled),
            }
        }
    }

    /// Runs `f` with the terminal of window `window`: this one's own, or
    /// another's through the process's list (nothing when that one is
    /// gone or busy).
    fn on_window(
        &mut self,
        hwnd: HWND,
        deferred: &mut Vec<Deferred>,
        window: WindowId,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host),
    ) {
        if Some(window) == self.id {
            self.with_terminal(hwnd, deferred, f);
            return;
        }
        if let Some(w) = self.link.window(window) {
            let other = w.hwnd;
            let _ = w.with(|s, d| s.with_terminal(other, d, f));
        }
    }

    /// The drag ended: the picture goes, the pointer is the core's again,
    /// and this window's core hears how it ended (it moves the tab). The
    /// pointer's hover is renewed by its next move.
    fn end_drag(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>, end: TabDragEnd) {
        self.drag = None;
        sys::set_cursor(self.host.pointer.win32_cursor());
        self.with_terminal(hwnd, deferred, |t, h| t.tab_drag_ended(h, end));
        let leave = MouseInput {
            kind: MouseInputKind::Leave,
            x: 0.0,
            y: 0.0,
            mods: Modifiers::NONE,
            clicks: 0,
        };
        self.input(hwnd, deferred, InputEvent::Mouse(leave));
        self.tracking_leave = false;
    }

    fn ime_composition(&mut self, hwnd: HWND, lparam: LPARAM, deferred: &mut Vec<Deferred>) {
        let flags = lparam.0 as u32;
        if flags & ime::GCS_RESULTSTR != 0
            && let Some(ev) = ime::commit(&sys::ime_string(hwnd, ime::GCS_RESULTSTR))
        {
            self.input(hwnd, deferred, InputEvent::Ime(ev));
        }
        if flags & ime::GCS_COMPSTR != 0 {
            let units = sys::ime_string(hwnd, ime::GCS_COMPSTR);
            let caret = if flags & ime::GCS_CURSORPOS != 0 {
                sys::ime_caret(hwnd)
            } else {
                None
            };
            let attrs = if flags & ime::GCS_COMPATTR != 0 {
                sys::ime_attrs(hwnd)
            } else {
                Vec::new()
            };
            let ev = ime::preedit(&units, caret, &attrs);
            self.input(hwnd, deferred, InputEvent::Ime(ev));
        }
    }

    fn end_preedit(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let ev = ImeEvent::Preedit {
            text: String::new(),
            caret: None,
            highlight: None,
        };
        self.input(hwnd, deferred, InputEvent::Ime(ev));
    }
}

impl WindowProc for Shell {
    type Deferred = Deferred;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<Deferred>,
    ) -> Option<LRESULT> {
        let r = self.handle(hwnd, msg, wparam, lparam, deferred);
        // A tab drag the core began while the message was handled (the
        // move that took the tab out of its strip).
        if let Some(begun) = self.host.drag_begun.take()
            && msg != WM_DESTROY
        {
            self.start_drag(hwnd, deferred, begun);
        }
        if msg != WM_DESTROY {
            self.check_close(hwnd, deferred);
        }
        r
    }

    fn run_deferred(state: &RefCell<Self>, hwnd: HWND, op: Deferred) {
        Self::run_op(state, hwnd, op);
    }
}

impl Shell {
    fn handle(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<Deferred>,
    ) -> Option<LRESULT> {
        let zero = Some(LRESULT(0));
        match msg {
            WM_APP_WAKE => {
                self.waker.slot.acknowledge();
                self.wake(hwnd, deferred);
                zero
            }
            WM_APP_QUIT => {
                if let Some(plan) = self.quit_plan.take() {
                    deferred.push(Deferred::AskQuit(plan));
                }
                zero
            }
            WM_APP_TRUST => {
                if let Some((token, title, detail, accept)) = self.trust_ask.take() {
                    deferred.push(Deferred::AskTrust(token, title, detail, accept));
                }
                zero
            }
            WM_MOVE => {
                self.tell_moved(!self.in_size_move);
                None
            }
            WM_TIMER if wparam.0 == WAKE_TIMER => {
                sys::kill_timer(hwnd, WAKE_TIMER);
                self.host.wake_at = None;
                self.wake(hwnd, deferred);
                zero
            }
            WM_TIMER if wparam.0 == REDRAW_TIMER => {
                sys::kill_timer(hwnd, REDRAW_TIMER);
                sys::invalidate(hwnd);
                zero
            }
            WM_PAINT => {
                self.paint(hwnd, deferred);
                zero
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_ENTERSIZEMOVE => {
                self.in_size_move = true;
                None
            }
            WM_EXITSIZEMOVE => {
                self.in_size_move = false;
                self.tell_moved(true);
                None
            }
            WM_NCCALCSIZE if wparam.0 != 0 => {
                let state = self.frame;
                let frame = sys::nc::frame_thickness(sys::dpi_for_window(hwnd));
                let top = move |t: i32| caption::client_top(t, state, frame);
                let full = self.fullscreen.is_some();
                Some(sys::nc::nccalcsize(
                    hwnd,
                    msg,
                    wparam,
                    lparam,
                    (!full).then_some(&top as &dyn Fn(i32) -> i32),
                ))
            }
            WM_NCHITTEST => Some(LRESULT(self.nc_hit_test(hwnd, msg, wparam, lparam) as isize)),
            WM_MENUSELECT => {
                self.menu_select(hwnd, wparam, lparam);
                None
            }
            WM_NCMOUSEMOVE | WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK | WM_NCLBUTTONUP => {
                self.nc_mouse(hwnd, msg, wparam, deferred)
            }
            WM_NCMOUSELEAVE => {
                self.nc_tracking = false;
                self.nc_mouse(hwnd, msg, wparam, deferred);
                None
            }
            WM_GETMINMAXINFO => {
                let (w, h) = caption::min_track_size(geometry::scale_for_dpi(self.dpi).0);
                sys::nc::set_min_track(lparam, w, h);
                zero
            }
            WM_CLOSE => {
                self.user_close(hwnd, deferred);
                zero
            }
            WM_SETTINGCHANGE => {
                self.setting_change(lparam);
                None
            }
            // Our window-menu entries; the system's own commands go on to
            // DefWindowProc.
            WM_SYSCOMMAND => {
                let action = crate::menu::system_command_action(wparam.0)?;
                self.with_terminal(hwnd, deferred, |t, h| {
                    if let Err(e) = t.perform(h, &action) {
                        eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
                    }
                });
                zero
            }
            WM_ACTIVATE => {
                // WA_INACTIVE is 0.
                if wparam.0 & 0xFFFF != 0
                    && let Some(id) = self.id
                {
                    self.link.send(AppEvent::Focused(id));
                }
                None
            }
            m if m == self.taskbar_msg && m != 0 => {
                self.taskbar_ready = true;
                deferred.push(Deferred::Progress);
                zero
            }
            WM_SIZE => {
                self.size_state(hwnd, wparam.0 as u32, deferred);
                if wparam.0 != SIZE_MINIMIZED as usize {
                    self.refresh_surface(hwnd, deferred);
                    // While the user drags the frame, DefWindowProc runs a
                    // modal loop that still dispatches WM_PAINT, WM_TIMER
                    // and posted wakes to us; drawing right here as well
                    // keeps the content in step with the frame instead of
                    // waiting for the queue to empty (spec 4.1 revisit
                    // note; on the owner's Windows checklist).
                    if self.in_size_move {
                        self.paint(hwnd, deferred);
                    }
                }
                self.tell_moved(!self.in_size_move);
                zero
            }
            WM_DPICHANGED => {
                self.dpi = geometry::dpi_from_wparam(wparam.0);
                deferred.push(Deferred::ApplyRect(sys::dpi_changed_rect(lparam)));
                zero
            }
            WM_KEYDOWN | WM_SYSKEYDOWN if self.drag.is_some() => {
                // Escape cancels the drag; other key presses are not
                // taken while it runs (their releases go on as usual).
                if (wparam.0 & 0xFFFF) as u16 == vk::ESCAPE {
                    self.cancel_drag(hwnd, deferred, false);
                }
                zero
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                self.key(hwnd, msg, wparam, lparam, deferred)
            }
            WM_CHAR => {
                // Only VK_PACKET input (SendInput Unicode, on-screen and
                // touch keyboards; the message loop translates it) and the
                // character of an Alt+Numpad sequence (translated in
                // `key`) reach here.
                let s: String = self
                    .utf16
                    .push((wparam.0 & 0xFFFF) as u16)
                    .into_iter()
                    .filter(|c| !c.is_control())
                    .collect();
                if !s.is_empty() {
                    self.input(hwnd, deferred, InputEvent::Ime(ImeEvent::Commit(s)));
                }
                zero
            }
            // WM_SYSCHAR comes from the digits of an Alt+Numpad sequence;
            // passing it on would beep (no menu mnemonic matches).
            WM_DEADCHAR | WM_SYSCHAR | WM_SYSDEADCHAR => zero,
            WM_IME_SETCONTEXT => {
                // We draw the pre-edit ourselves; keep the candidate list.
                let l = LPARAM(
                    lparam.0
                        & !(windows::Win32::UI::Input::Ime::ISC_SHOWUICOMPOSITIONWINDOW as isize),
                );
                Some(sys::def_window_proc(hwnd, msg, wparam, l))
            }
            WM_IME_STARTCOMPOSITION => {
                if let Some(cell) = self.host.ime_cell {
                    sys::ime_place(hwnd, geometry::ime_rect(cell));
                }
                zero
            }
            WM_IME_COMPOSITION => {
                // Not passed on: DefWindowProc would turn the result into
                // WM_IME_CHAR and WM_CHAR, sending it twice (spec 9.3).
                self.ime_composition(hwnd, lparam, deferred);
                zero
            }
            WM_IME_ENDCOMPOSITION => {
                self.end_preedit(hwnd, deferred);
                zero
            }
            // While a tab is dragged out of its strip the moves are the
            // drag's (`win::drag`), not the core's pointer input.
            WM_MOUSEMOVE if self.drag.is_some() => {
                let (x, y) = mouse::point_from_lparam(lparam.0);
                self.drag_to(hwnd, deferred, x, y);
                zero
            }
            WM_MOUSELEAVE if self.drag.is_some() => {
                self.tracking_leave = false;
                zero
            }
            // Another window took the mouse (a system dialog, Alt+Tab):
            // the drag is cancelled. The capture this window releases
            // itself is released while its state is borrowed, so that
            // message never reaches here.
            WM_CAPTURECHANGED => {
                if self.drag.is_some() && sys::hwnd_from_raw(lparam.0) != hwnd {
                    self.cancel_drag(hwnd, deferred, true);
                }
                None
            }
            WM_MOUSEMOVE => {
                if self.tracker.hover.is_some() || self.tracker.pressed.is_some() {
                    self.tracker.leave();
                    self.caption_state(hwnd, deferred);
                }
                if !self.tracking_leave {
                    self.tracking_leave = sys::track_leave(hwnd);
                }
                let (x, y) = mouse::point_from_lparam(lparam.0);
                let event = MouseInput {
                    kind: MouseInputKind::Motion,
                    x: f64::from(x),
                    y: f64::from(y),
                    mods: self.mods_now(wparam),
                    clicks: 0,
                };
                self.input(hwnd, deferred, InputEvent::Mouse(event));
                zero
            }
            WM_MOUSELEAVE => {
                self.tracking_leave = false;
                let event = MouseInput {
                    kind: MouseInputKind::Leave,
                    x: 0.0,
                    y: 0.0,
                    mods: Modifiers::NONE,
                    clicks: 0,
                };
                self.input(hwnd, deferred, InputEvent::Mouse(event));
                zero
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                self.mouse_button(
                    hwnd,
                    deferred,
                    MouseButton::Left,
                    msg == WM_LBUTTONDOWN,
                    wparam,
                    lparam,
                );
                zero
            }
            WM_MBUTTONDOWN | WM_MBUTTONUP => {
                self.mouse_button(
                    hwnd,
                    deferred,
                    MouseButton::Middle,
                    msg == WM_MBUTTONDOWN,
                    wparam,
                    lparam,
                );
                zero
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => {
                self.mouse_button(
                    hwnd,
                    deferred,
                    MouseButton::Right,
                    msg == WM_RBUTTONDOWN,
                    wparam,
                    lparam,
                );
                zero
            }
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                if let Some(b) = mouse::xbutton(wparam.0) {
                    self.mouse_button(hwnd, deferred, b, msg == WM_XBUTTONDOWN, wparam, lparam);
                }
                // XBUTTON messages return TRUE (Microsoft Learn).
                Some(LRESULT(1))
            }
            WM_MOUSEWHEEL => {
                let lines = self
                    .terminal
                    .as_ref()
                    .map_or(3, |t| t.config().mouse.scroll_lines);
                if let Some(steps) = self.wheel.push(mouse::wheel_delta(wparam.0), lines) {
                    let (sx, sy) = mouse::point_from_lparam(lparam.0);
                    let (x, y) = sys::screen_to_client(hwnd, sx, sy);
                    let event = ScrollInput {
                        lines: steps.lines as f64,
                        columns: 0.0,
                        x: f64::from(x),
                        y: f64::from(y),
                        mods: self.mods_now(wparam),
                        precise: steps.precise,
                    };
                    self.input(hwnd, deferred, InputEvent::Scroll(event));
                }
                zero
            }
            WM_MOUSEHWHEEL => {
                // Positive is to the right (Microsoft Learn,
                // "WM_MOUSEHWHEEL"); one notch is one column per
                // `scroll_lines` like the vertical wheel (our choice).
                let lines = self
                    .terminal
                    .as_ref()
                    .map_or(3, |t| t.config().mouse.scroll_lines);
                let Some(steps) = self.hwheel.push(mouse::wheel_delta(wparam.0), lines) else {
                    return zero;
                };
                let (sx, sy) = mouse::point_from_lparam(lparam.0);
                let (x, y) = sys::screen_to_client(hwnd, sx, sy);
                match startup::horizontal_scroll(
                    steps.lines as f64,
                    f64::from(x),
                    f64::from(y),
                    self.mods_now(wparam),
                    steps.precise,
                ) {
                    Some(event) => {
                        self.input(hwnd, deferred, InputEvent::Scroll(event));
                        zero
                    }
                    None => None,
                }
            }
            WM_SETCURSOR if (lparam.0 & 0xFFFF) as u32 == HTCLIENT => {
                sys::set_cursor(self.host.pointer.win32_cursor());
                Some(LRESULT(1))
            }
            WM_SETFOCUS => {
                self.host.focused = true;
                self.input(hwnd, deferred, InputEvent::Focus(true));
                zero
            }
            WM_KILLFOCUS => {
                self.host.focused = false;
                self.keys.reset();
                self.alt_numpad.reset();
                self.wheel.reset();
                self.hwheel.reset();
                self.input(hwnd, deferred, InputEvent::Focus(false));
                zero
            }
            WM_DESTROY => {
                if let Some(t) = self.terminal.as_mut() {
                    t.shutdown();
                }
                // The surface goes before the window (render-wgpu surface
                // contract), the composition visual after it.
                self.gpu = None;
                self.tooltip = None;
                // A drag of this window's tab ends with it (its picture
                // goes); the window's test report too.
                self.drag = None;
                window_report::closed(sys::hwnd_raw(hwnd));
                sys::kill_timer(hwnd, WAKE_TIMER);
                sys::kill_timer(hwnd, REDRAW_TIMER);
                // The process ends with its last window (the app decides).
                if let Some(id) = self.id {
                    self.link.send(AppEvent::Closed(id));
                }
                zero
            }
            _ => None,
        }
    }

    /// Borrows the state after a modal call and runs `f` with the terminal
    /// and a host (nothing happens if the state is borrowed, which the
    /// deferral rule prevents, or the terminal is gone).
    fn with_state(
        state: &RefCell<Self>,
        hwnd: HWND,
        more: &mut Vec<Deferred>,
        f: impl FnOnce(&mut TerminalWindow, &mut dyn Host),
    ) {
        if let Ok(mut s) = state.try_borrow_mut() {
            s.with_terminal(hwnd, more, f);
        }
        sys::invalidate(hwnd);
    }

    fn run_op(state: &RefCell<Self>, hwnd: HWND, op: Deferred) {
        let mut more = Vec::new();
        match op {
            Deferred::ReadClipboard(kind, token) => {
                let text = match kind {
                    ClipboardKind::Clipboard => {
                        sys::clipboard_get(hwnd).map(|u| clipboard::from_clipboard(&u))
                    }
                    ClipboardKind::Primary => None,
                };
                if let Ok(mut s) = state.try_borrow_mut()
                    && let Some(t) = s.terminal.as_mut()
                {
                    t.clipboard_text(token, text);
                }
            }
            Deferred::Prompt(id) => {
                let text = format!(
                    "A program in this terminal asks to read the clipboard (OSC 52).\n\nAllow {} to send the clipboard contents to it?",
                    crabitty_brand::PRODUCT_NAME
                );
                let allow = sys::dialogs::confirm(
                    hwnd,
                    crabitty_brand::PRODUCT_NAME,
                    "Allow reading the clipboard?",
                    &text,
                    "Allow",
                );
                if let Ok(mut s) = state.try_borrow_mut()
                    && let Some(t) = s.terminal.as_mut()
                {
                    t.answer_clipboard_prompt(id, allow);
                }
                sys::invalidate(hwnd);
            }
            Deferred::ResizeClient(w, h) => {
                if !sys::is_zoomed(hwnd) {
                    let dpi = sys::dpi_for_window(hwnd);
                    let (ww, wh) = sys::window_size_for_client_drawn(w, h, dpi);
                    sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
                }
                // The core waits for an answer to its size request: when
                // the window could not change (maximised, same size, or
                // clamped to the screen) no WM_SIZE may come, so the
                // current surface is reported either way.
                if let Ok(mut s) = state.try_borrow_mut() {
                    s.refresh_surface(hwnd, &mut more);
                }
            }
            Deferred::ApplyRect(r) => {
                sys::set_window_rect(
                    hwnd,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    true,
                );
                // WM_SIZE does not come if the size did not change; the
                // scale did, so tell the core either way.
                if let Ok(mut s) = state.try_borrow_mut() {
                    s.refresh_surface(hwnd, &mut more);
                }
            }
            Deferred::Close => sys::destroy(hwnd),
            Deferred::Confirm(id, req) => {
                let yes = sys::dialogs::confirm(
                    hwnd,
                    crabitty_brand::PRODUCT_NAME,
                    &req.title,
                    &req.detail,
                    &req.accept,
                );
                Self::with_state(state, hwnd, &mut more, |t, h| t.answer_prompt(h, id, yes));
            }
            Deferred::AskClose(id, prompt) => {
                let answer = sys::dialogs::ask_close(hwnd, crabitty_brand::PRODUCT_NAME, &prompt);
                Self::with_state(state, hwnd, &mut more, |t, h| {
                    t.answer_close(h, id, answer);
                });
            }
            Deferred::AskCloseAll(id, prompt) => {
                let yes = sys::dialogs::ask_close_all(hwnd, crabitty_brand::PRODUCT_NAME, &prompt);
                Self::with_state(state, hwnd, &mut more, |t, h| {
                    t.answer_close_all(h, id, yes);
                });
            }
            Deferred::AskQuit(plan) => {
                // `Some(choice)`: every window closes with it.
                let choice = match plan {
                    QuitPlan::Close => Some(None),
                    QuitPlan::Ask(prompt) => {
                        let answer =
                            sys::dialogs::ask_close(hwnd, crabitty_brand::PRODUCT_NAME, &prompt);
                        if answer.choice == CloseChoice::CloseAll {
                            // Its own confirmation, from this window;
                            // nothing closes before that.
                            Self::with_state(state, hwnd, &mut more, |t, h| {
                                t.end_all_sessions(h);
                            });
                            None
                        } else {
                            // A ticked box stores the answer first; when
                            // that fails nothing closes and this window
                            // says why.
                            let stored = answer.choice == CloseChoice::Cancel
                                || !answer.remember
                                || state.try_borrow_mut().ok().and_then(|mut s| {
                                    s.with_terminal(hwnd, &mut more, |t, h| {
                                        t.remember_close(h, answer.choice)
                                    })
                                }) == Some(true);
                            (answer.choice != CloseChoice::Cancel && stored)
                                .then_some(Some(answer.choice))
                        }
                    }
                    QuitPlan::Confirm(req) => sys::dialogs::confirm(
                        hwnd,
                        crabitty_brand::PRODUCT_NAME,
                        &req.title,
                        &req.detail,
                        &req.accept,
                    )
                    .then_some(None),
                };
                if let Some(choice) = choice
                    && let Ok(s) = state.try_borrow()
                {
                    s.link.send(AppEvent::QuitAll(choice));
                }
                sys::invalidate(hwnd);
            }
            Deferred::AskTrust(token, title, detail, accept) => {
                // Cancel is the default (`sys::dialogs::confirm`).
                let yes = sys::dialogs::confirm(
                    hwnd,
                    crabitty_brand::PRODUCT_NAME,
                    &title,
                    &detail,
                    &accept,
                );
                if let Ok(s) = state.try_borrow() {
                    s.link.send(AppEvent::TrustAnswered(token, yes));
                }
                sys::invalidate(hwnd);
            }
            Deferred::Menu(menu, x, y) => {
                let (sx, sy) = sys::nc::client_to_screen(hwnd, x as i32, y as i32);
                if let Ok(mut s) = state.try_borrow_mut() {
                    s.menu_open = Some(menu.clone());
                }
                let cmd = sys::dialogs::track_menu(hwnd, &menu, sx, sy);
                if let Ok(mut s) = state.try_borrow_mut() {
                    s.menu_open = None;
                    if let Some(t) = s.tooltip.as_mut() {
                        let (cx, cy) = sys::place::cursor();
                        t.set(None, cx, cy);
                    }
                }
                if let Some(action) = menu.action_for(cmd) {
                    Self::with_state(state, hwnd, &mut more, |t, h| t.menu_selected(h, action));
                }
            }
            Deferred::WindowMenu(x, y) => sys::nc::window_menu(hwnd, x as i32, y as i32),
            Deferred::Minimize => sys::nc::minimize(hwnd),
            Deferred::ToggleMaximize => sys::nc::toggle_maximize(hwnd),
            Deferred::ToggleFullscreen => {
                let saved = state.try_borrow_mut().ok().map(|mut s| s.fullscreen.take());
                let Some(saved) = saved else { return };
                let entered = match saved {
                    Some(w) => {
                        sys::nc::leave_fullscreen(hwnd, w);
                        None
                    }
                    None => sys::nc::enter_fullscreen(hwnd),
                };
                if let Ok(mut s) = state.try_borrow_mut() {
                    let on = entered.is_some();
                    s.fullscreen = entered;
                    // WM_SIZE sets the restored state when leaving.
                    s.frame = if on {
                        FrameState::Fullscreen
                    } else {
                        FrameState::Normal
                    };
                    s.with_terminal(hwnd, &mut more, |t, h| t.set_fullscreen(h, on));
                    s.refresh_surface(hwnd, &mut more);
                }
            }
            Deferred::NcDrag(code) => sys::nc_drag(hwnd, code),
            Deferred::FrameChanged => sys::nc::frame_changed(hwnd),
            Deferred::CaptionMode(drawn) => {
                Self::with_state(state, hwnd, &mut more, |t, h| {
                    t.set_caption_mode(
                        h,
                        if drawn {
                            CaptionMode::Drawn
                        } else {
                            CaptionMode::System
                        },
                    )
                });
                sys::nc::frame_changed(hwnd);
            }
            Deferred::OpenUri(uri) => {
                if !sys::shell::open_uri(hwnd, &uri) {
                    eprintln!("{}: cannot open the link", crabitty_brand::BINARY_NAME);
                }
            }
            Deferred::Reveal(p) => {
                let _ = sys::shell::reveal(&p);
            }
            Deferred::OpenFile(p) => {
                let _ = sys::shell::open_file(hwnd, &p);
            }
            Deferred::PickFile(token) => {
                let path = sys::dialogs::pick_file(hwnd, "Import colour scheme");
                Self::with_state(state, hwnd, &mut more, |t, h| t.file_picked(h, token, path));
            }
            Deferred::PluginFile(plugin, prompt, save, title, suggested) => {
                let who = state
                    .try_borrow()
                    .ok()
                    .and_then(|s| s.terminal.as_ref().map(|t| t.plugin_attribution(&plugin)))
                    .unwrap_or_else(|| plugin.clone());
                let title = crabitty_core::plugin_ui::sanitize_line(&title, 80);
                let full = if title.is_empty() {
                    who
                } else {
                    format!("{who}: {title}")
                };
                let name = suggested.filter(|_| save);
                let path = sys::dialogs::choose_path(hwnd, &full, save, name.as_deref());
                let event = match path {
                    Some(p) => crabitty_core::plugins::UiEvent::FileChosen(prompt, p),
                    None => crabitty_core::plugins::UiEvent::Cancelled(prompt),
                };
                Self::with_state(state, hwnd, &mut more, |t, _| {
                    t.plugin_ui_event(&plugin, event)
                });
            }
            Deferred::Present => {
                sys::shell::foreground_or_flash(hwnd);
            }
            Deferred::Tooltip(text) => {
                if let Ok(mut s) = state.try_borrow_mut() {
                    if s.tooltip.is_none() && text.is_some() {
                        s.tooltip = sys::place::Tooltip::new(hwnd);
                    }
                    let scale = geometry::scale_for_dpi(s.dpi).0;
                    let (x, y) = sys::place::cursor();
                    let below = (20.0 * scale).round() as i32;
                    if let Some(tip) = s.tooltip.as_mut() {
                        tip.set(text.as_deref(), x, y + below);
                    }
                }
            }
            Deferred::Progress => {
                let ready = state
                    .try_borrow()
                    .ok()
                    .filter(|s| s.taskbar_ready)
                    .map(|s| s.host.progress);
                if let Some((flag, value)) = ready {
                    let _ = sys::shell::taskbar_progress(hwnd, flag, value);
                }
            }
        }
        for op in more {
            Self::run_op(state, hwnd, op);
        }
    }
}

/// Hands `tab` to window `target` now (`Host::move_tab_to_window`): its
/// state is borrowed for the call and its core takes the tab or gives it
/// back. The tab travels in a slot, so a window that cannot be borrowed
/// (busy in a modal loop) or has no terminal yet gives it back whole and
/// no pane is dropped on the way.
pub(crate) fn adopt_into(target: &sys::Window<Shell>, tab: DetachedTab) -> Result<(), DetachedTab> {
    let hwnd = target.hwnd;
    let mut slot = Some(tab);
    let _ = target.with(|s, d| s.adopt_tab(hwnd, d, &mut slot));
    match slot.take() {
        Some(back) => Err(back),
        None => {
            sys::invalidate(hwnd);
            Ok(())
        }
    }
}

thread_local! {
    /// The bars of questions the core asked through `Host::show_offer`:
    /// the window, the question's id, the bar's id (`win::offer`).
    static QUESTIONS: RefCell<Vec<(WindowId, PromptId, u64)>> = const { RefCell::new(Vec::new()) };
}

/// `Host::hide_offer` of the window with raw handle `from`, from the
/// process's turn of the loop: the bar of question `prompt` goes, without
/// an answer. Nothing when the window shows no such bar.
pub(crate) fn question_hide(app: &mut super::app::App, from: isize, prompt: PromptId) {
    let Some(owner) = app
        .window_ids()
        .into_iter()
        .find(|id| app.hwnd_of(*id).is_some_and(|h| sys::hwnd_raw(h) == from))
    else {
        return;
    };
    let bar = QUESTIONS.with(|q| {
        let mut q = q.borrow_mut();
        let at = q.iter().position(|(o, p, _)| *o == owner && *p == prompt)?;
        Some(q.remove(at).2)
    });
    if let Some(bar) = bar {
        super::offer::dismiss(app, bar);
    }
}

/// `Host::show_offer` of the window with raw handle `from`, from the
/// process's turn of the loop: the bar of question `prompt`. A bar of an
/// earlier question of the window goes, answered with no button.
pub(crate) fn question_offer(
    app: &mut super::app::App,
    from: isize,
    prompt: PromptId,
    lines: &[String],
    buttons: Vec<String>,
) {
    let Some(owner) = app
        .window_ids()
        .into_iter()
        .find(|id| app.hwnd_of(*id).is_some_and(|h| sys::hwnd_raw(h) == from))
    else {
        return;
    };
    let shown: Vec<(WindowId, PromptId, u64)> =
        QUESTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()));
    let mut kept = Vec::with_capacity(shown.len());
    for (w, p, bar) in shown {
        if super::offer::owner(app, bar).is_none() {
            // Gone with its window.
            continue;
        }
        if w != owner {
            kept.push((w, p, bar));
            continue;
        }
        super::offer::dismiss(app, bar);
        if p != prompt {
            let _ = app.with_terminal(owner, |t, h| t.offer_answered(h, p, None));
        }
    }
    QUESTIONS.with(|q| *q.borrow_mut() = kept);
    let acts: Vec<(String, super::offer::Act)> = buttons
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let act: super::offer::Act =
                std::rc::Rc::new(move |app: &mut super::app::App, shown: Option<WindowId>| {
                    let Some(w) = shown else { return };
                    let bar = QUESTIONS.with(|q| {
                        let mut q = q.borrow_mut();
                        let at = q.iter().position(|(o, p, _)| *o == w && *p == prompt)?;
                        Some(q.remove(at).2)
                    });
                    let Some(bar) = bar else { return };
                    super::offer::dismiss(app, bar);
                    let _ = app.with_terminal(w, |t, h| t.offer_answered(h, prompt, Some(i)));
                });
            (text, act)
        })
        .collect();
    match super::offer::show(app, owner, lines, acts) {
        Some(bar) => QUESTIONS.with(|q| q.borrow_mut().push((owner, prompt, bar))),
        None => {
            let _ = app.with_terminal(owner, |t, h| t.offer_answered(h, prompt, None));
        }
    }
}
