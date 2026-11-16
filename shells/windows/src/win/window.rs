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

use hermitty_core::input::{Modifiers, MouseButton};
use hermitty_core::render::BackendError;
use hermitty_core::{
    ClipboardKind, ClipboardToken, ExitAfter, Host, ImeEvent, InputEvent, MouseInput,
    MouseInputKind, PointerShape, PromptId, ScrollInput, TerminalWindow, Waker, trace,
};
use hermitty_render_wgpu::{GpuContext, GpuOptions, SurfaceTarget, WgpuBackend, WgpuTarget};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HTCLIENT, SIZE_MINIMIZED, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CHAR, WM_DEADCHAR,
    WM_DESTROY, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION,
    WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP,
    WS_OVERLAPPEDWINDOW,
};

use super::startup::{self, ExitStatus};
use super::sys::{self, Composition, Cursor, Keyboard, WindowProc};
use crate::keys::{
    self, AltNumpad, KeyMsg, KeyStates, KeyTranslator, Layout, SystemKey, Translated,
    Utf16Assembler, vk,
};
use crate::mouse::{self, ClickCounter, WheelAccumulator};
use crate::waker::WakeSlot;
use crate::{clipboard, geometry, ime};

/// The private wake message (`WM_APP` range is ours).
pub(crate) const WM_APP_WAKE: u32 = WM_APP + 1;
/// `WM_MOUSELEAVE` (declared in `windows` under `UI_Controls`, a feature
/// pulled in for this one constant otherwise).
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Timer id for [`Host::schedule_wake`].
const WAKE_TIMER: usize = 1;
/// Timer id for [`RenderReport::wake_at`](hermitty_core::RenderReport)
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

/// Window styles: a standard overlapped window. ADR 0110's custom caption
/// (`WM_NCCALCSIZE`/`WM_NCHITTEST`) waits for a core API to draw the
/// caption strip (report); DirectComposition needs no redirection bitmap.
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
}

struct WinHost<'a> {
    hwnd: HWND,
    st: &'a mut HostState,
    deferred: &'a mut Vec<Deferred>,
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
            sys::set_cursor(cursor_for(shape));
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
        // Phase 2 keeps the standard frame; `window.decorations = none`
        // needs the custom caption (ADR 0110), which waits for the core
        // caption API (report).
        let _ = visible;
    }

    fn close(&mut self, status: Option<ExitStatus>) {
        // The exit status is not reported anywhere in Phase 2; the window
        // closes once `Shell::check_close` allows it.
        let _ = status;
        self.st.close_requested = true;
    }
}

fn cursor_for(shape: PointerShape) -> Cursor {
    use hermitty_core::Win32Cursor;
    // The shell loads four system cursors so far; the resize and program
    // shapes fall back to the arrow until it loads the rest
    // (`PointerShape::win32_cursor` names each one's `IDC_*`).
    match shape.win32_cursor() {
        None => Cursor::Hidden,
        Some(Win32Cursor::IBeam) => Cursor::IBeam,
        Some(Win32Cursor::Hand) => Cursor::Hand,
        Some(_) => Cursor::Arrow,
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
    in_size_move: bool,
    device_resets: u32,
    reported_error: bool,
    colors: Option<(u8, u8, u8, u8, u8, u8)>,
}

impl Shell {
    pub(crate) fn new(waker: Arc<WinWaker>, exit_after: Option<ExitAfter>) -> Self {
        Self {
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

    /// Installs the terminal and the GPU objects once both exist.
    pub(crate) fn attach(&mut self, hwnd: HWND, terminal: TerminalWindow, gpu: Gpu) {
        self.dpi = sys::dpi_for_window(hwnd);
        self.terminal = Some(terminal);
        self.gpu = Some(gpu);
        self.apply_title_colors(hwnd);
        sys::invalidate(hwnd);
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
            deferred,
        };
        t.handle_input(&mut host, event);
    }

    fn wake(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        if let Some(t) = self.terminal.as_mut() {
            let mut host = WinHost {
                hwnd,
                st: &mut self.host,
                deferred,
            };
            t.on_wake(&mut host, Instant::now());
        }
        self.apply_title_colors(hwnd);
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
                if let Some(at) = report.wake_at {
                    sys::set_timer(hwnd, REDRAW_TIMER, timer_ms(at, Instant::now()));
                }
                if !self.first_frame {
                    self.first_frame = true;
                    trace::mark_at("first_frame_presented", presented, PRESENT_SOURCE);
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
                    eprintln!("{}: {e}", hermitty_brand::BINARY_NAME);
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
        eprintln!("{}: {text}", hermitty_brand::BINARY_NAME);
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
                None
            }
            WM_SIZE => {
                if wparam.0 != SIZE_MINIMIZED as usize {
                    self.refresh_surface(hwnd, deferred);
                    // While the user drags the frame, DefWindowProc runs a
                    // modal loop that still dispatches WM_PAINT, WM_TIMER
                    // and posted wakes to us; drawing right here as well
                    // keeps the content in step with the frame instead of
                    // waiting for the queue to empty (spec 4.1 revisit
                    // note; owner checklist W-3).
                    if self.in_size_move {
                        self.paint(hwnd, deferred);
                    }
                }
                zero
            }
            WM_DPICHANGED => {
                self.dpi = geometry::dpi_from_wparam(wparam.0);
                deferred.push(Deferred::ApplyRect(sys::dpi_changed_rect(lparam)));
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
            WM_MOUSEMOVE => {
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
                sys::set_cursor(cursor_for(self.host.pointer));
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
                sys::kill_timer(hwnd, WAKE_TIMER);
                sys::kill_timer(hwnd, REDRAW_TIMER);
                sys::post_quit(0);
                zero
            }
            _ => None,
        }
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
                    hermitty_brand::PRODUCT_NAME
                );
                let allow = sys::ask_yes_no(Some(hwnd), hermitty_brand::PRODUCT_NAME, &text);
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
                    let (ww, wh) = sys::window_size_for_client(w, h, STYLE, EX_STYLE, dpi);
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
        }
        for op in more {
            Self::run_op(state, hwnd, op);
        }
    }
}
