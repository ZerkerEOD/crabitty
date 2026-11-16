//! One terminal window's state on the UI thread.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use hermitty_config::model::OnExit;
use hermitty_config::{Action, ApplyScope, Config, ReloadEvent, Section, Sources};
use hermitty_pty::{ExitStatus, WinSize};
use hermitty_render::{
    Backend, BackendError, GridGeometry, Preedit, Renderer, Span, SurfaceSize, ViewInput,
};
use hermitty_text::{Discovery, FontSystem};
use hermitty_vt_core::Event;
use hermitty_vt_core::event::ClipboardRequestId;
use hermitty_vt_core::grid::RowId;
use hermitty_vt_core::input::{
    Key, KeyEventKind, MouseButton, MouseEncoding, MouseEvent, MouseEventKind, MouseTracking,
};

use crate::input::{ImeEvent, KeyInput, MouseInput, MouseInputKind, ScrollInput};
use crate::keybind::Keymap;
use crate::osc52::{self, ReadAction};
use crate::selection::{GridPoint, Selection, SelectionMode};
use crate::startup::{Startup, banner_text};
use crate::{
    ClipboardKind, ClipboardToken, CoreError, Host, InputEvent, Pane, PaneEvent, PointerShape,
    PromptId, apply, cache, trace,
};

/// What one [`TerminalWindow::render`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderReport {
    /// Something visible changed since the previous frame. The frame is
    /// drawn either way (GtkGLArea needs the whole area every frame); while
    /// a synchronized update holds, it shows the previous state.
    pub drew: bool,
    /// The frame contained program output for the first time (startup
    /// trace mark `first_content_presented` follows on presentation).
    pub first_content: bool,
    /// Render again no later than this (synchronized-update timeout); the
    /// shell schedules a wake or a redraw.
    pub wake_at: Option<Instant>,
}

/// How long a warnings banner stays (renderer spec section 11.4).
const WARNING_BANNER: Duration = Duration::from_secs(10);

/// Selection autoscroll step interval (our choice).
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Most lines one autoscroll step moves.
const AUTOSCROLL_MAX_LINES: i64 = 20;

/// Poll interval for background font discovery.
const DISCOVERY_POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
enum BannerKind {
    /// Config errors: until clicked or the next good load.
    Error,
    /// Config warnings: 10 s.
    Warning,
    /// The program ended and the window holds.
    Exit,
}

#[derive(Clone, Debug)]
struct Banner {
    text: String,
    kind: BannerKind,
    until: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadPurpose {
    Paste,
    Osc52(ClipboardRequestId),
}

/// Fonts for background discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum DiscoveryPlan {
    /// The system's fonts (fontique), after the first frame.
    #[default]
    System,
    /// Only these files (tests, hermetic runs).
    Files(Vec<PathBuf>),
    /// None.
    Off,
}

/// Things that start after the first frame (renderer spec section 12).
#[derive(Debug, Default)]
struct Background {
    startup: Option<StartupInfo>,
    plan: DiscoveryPlan,
    started: bool,
    discovery: Option<Discovery>,
    watcher: Option<hermitty_config::Watcher>,
}

#[derive(Clone, Debug)]
struct StartupInfo {
    sources: Sources,
    from_cache: bool,
    load_ok: bool,
    cache_path: Option<PathBuf>,
}

/// Mouse state between events.
#[derive(Clone, Copy, Debug, Default)]
struct MouseState {
    /// The button held down, for motion reports.
    held: Option<MouseButton>,
    /// Last reported cell (motion is reported once per cell).
    last_cell: Option<(u16, u16)>,
    /// A selection drag is in progress.
    selecting: bool,
    /// Fractional wheel lines not yet used.
    scroll_accum: f64,
    /// Fractional horizontal wheel columns not yet used.
    hscroll_accum: f64,
    /// Selection autoscroll while a drag is above (`> 0`, lines per step
    /// towards older output) or below (`< 0`) the grid.
    autoscroll: i64,
    /// When the next autoscroll step is due.
    autoscroll_at: Option<Instant>,
    /// The pointer during a selection drag, in physical pixels.
    drag_pos: (f64, f64),
}

/// One window: Phase 2 has exactly one pane per window. Phase 3 tabs and
/// splits attach here as a tree of panes per window, each with its own
/// grid rectangle; the [`Host`] interface does not change.
///
/// Every method runs on the UI thread. The shell calls:
/// - [`handle_input`](Self::handle_input) for every translated input event;
/// - [`surface_changed`](Self::surface_changed) on resize and scale change;
/// - [`on_wake`](Self::on_wake) when its [`Waker`](crate::Waker) fires or a
///   scheduled wake is due;
/// - [`render`](Self::render) from its draw callback.
pub struct TerminalWindow {
    pane: Pane,
    renderer: Renderer,
    config: Config,
    keymap: Keymap,
    selection: Option<Selection>,
    /// Viewport top while scrolled back; `None` at the bottom.
    scroll_top: Option<RowId>,
    preedit: Option<Preedit>,
    focused: bool,
    blink_on: bool,
    next_blink: Option<Instant>,
    banner: Option<Banner>,
    font_size: Option<f32>,
    next_token: u64,
    reads: HashMap<u64, ReadPurpose>,
    prompt: Option<(PromptId, ClipboardRequestId, ClipboardKind)>,
    mouse: MouseState,
    pointer: PointerShape,
    consumed_keys: HashSet<Key>,
    exited: Option<Option<ExitStatus>>,
    frames: u64,
    first_content_done: bool,
    cell_pixels: (u16, u16),
    ime_area: Option<[u32; 4]>,
    background: Background,
    reload_tx: Sender<ReloadEvent>,
    reload_rx: Receiver<ReloadEvent>,
    title: String,
    pending_prompt_read: Option<(ClipboardRequestId, ClipboardKind)>,
    redraw_pending: bool,
    /// A DECCOLM size request is out; the shell answers with
    /// `surface_changed` (or never, when it cannot resize: maximised).
    awaiting_surface: bool,
}

impl std::fmt::Debug for TerminalWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalWindow")
            .field("pane", &self.pane)
            .field("geometry", &self.renderer.geometry())
            .finish_non_exhaustive()
    }
}

fn strip_controls(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

impl TerminalWindow {
    /// Assembles a window from a pane spawned early and a renderer created
    /// once the surface (and so the scale) is known.
    pub fn new(config: Config, pane: Pane, renderer: Renderer) -> Self {
        let (keymap, errors) = Keymap::build(&config.keybinds);
        let (reload_tx, reload_rx) = mpsc::channel();
        let mut w = Self {
            pane,
            renderer,
            keymap,
            selection: None,
            scroll_top: None,
            preedit: None,
            focused: true,
            blink_on: true,
            next_blink: None,
            banner: None,
            font_size: None,
            next_token: 1,
            reads: HashMap::new(),
            prompt: None,
            mouse: MouseState::default(),
            pointer: PointerShape::Text,
            consumed_keys: HashSet::new(),
            exited: None,
            frames: 0,
            first_content_done: false,
            cell_pixels: (0, 0),
            ime_area: None,
            background: Background::default(),
            reload_tx,
            reload_rx,
            title: String::new(),
            pending_prompt_read: None,
            redraw_pending: false,
            awaiting_surface: false,
            config,
        };
        if let Some(e) = errors.first() {
            w.show_banner(e.to_string(), BannerKind::Warning);
        }
        w.sync_grid();
        w
    }

    /// The whole window from a [`Startup`]: loads the primary face (from
    /// the cached record when valid; marks `primary_font_ready`), builds
    /// the renderer for `surface`, shows any config diagnostics, and
    /// arranges the after-first-frame work (font discovery, config
    /// watcher, cache verification and write).
    pub fn create(startup: Startup, pane: Pane, surface: SurfaceSize) -> Result<Self, CoreError> {
        let fonts = startup.load_fonts(surface.scale)?;
        Ok(Self::create_with_fonts(startup, pane, fonts, surface))
    }

    /// [`create`](Self::create) with fonts the shell loaded already with
    /// [`Startup::load_fonts`] (to size its window from
    /// [`Startup::surface_size`] before the surface exists).
    pub fn create_with_fonts(
        startup: Startup,
        pane: Pane,
        fonts: FontSystem,
        surface: SurfaceSize,
    ) -> Self {
        let renderer = Renderer::new(fonts, apply::render_options(&startup.config), surface);
        let banner = startup.banner();
        let error = !startup.load_ok;
        let mut w = Self::new(startup.config.clone(), pane, renderer);
        if let Some(b) = banner {
            w.show_banner(
                b,
                if error {
                    BannerKind::Error
                } else {
                    BannerKind::Warning
                },
            );
        }
        w.background.startup = Some(StartupInfo {
            sources: startup.sources,
            from_cache: startup.from_cache,
            load_ok: startup.load_ok,
            cache_path: startup.cache_path,
        });
        w
    }

    /// The GPU context was lost and recreated (GL context loss, device
    /// removal): the next frame resets the atlas and uploads every glyph
    /// again. The shell calls it before drawing with a new backend.
    pub fn gpu_reset(&mut self) {
        self.renderer.invalidate_gpu();
    }

    /// Searches only `files` for styles and fallback fonts instead of the
    /// system's fonts (tests and hermetic environments); call before the
    /// first frame.
    pub fn set_discovery_files(&mut self, files: Vec<PathBuf>) {
        self.background.plan = DiscoveryPlan::Files(files);
    }

    /// Disables background font discovery (tests).
    pub fn disable_discovery(&mut self) {
        self.background.plan = DiscoveryPlan::Off;
    }

    /// Current layout (hit testing, IME area, window sizing).
    pub fn geometry(&self) -> GridGeometry {
        self.renderer.geometry()
    }

    /// The configuration in force for this window.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Whether `window.decorations` asks for a title bar and frame (the
    /// initial state; later changes arrive as [`Host::set_decorations`]).
    pub fn decorations(&self) -> bool {
        self.config.window.decorations == hermitty_config::model::Decorations::Auto
    }

    /// The pane.
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    /// The current selection, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    /// The selected text, as copy would put it on the clipboard.
    pub fn selection_text(&self) -> Option<String> {
        let s = self.selection?;
        let t = self.pane.lock();
        let text = s.text(&t, self.config.clipboard.trim_trailing_spaces);
        (!text.is_empty()).then_some(text)
    }

    /// Rows scrolled back into history (0 at the bottom).
    pub fn scroll_back(&self) -> u32 {
        let t = self.pane.lock();
        self.scroll_back_in(&t)
    }

    /// The banner text currently shown, if any.
    pub fn banner(&self) -> Option<&str> {
        self.banner.as_ref().map(|b| b.text.as_str())
    }

    /// The program exited (and the window holds, or is closing).
    pub fn exit_status(&self) -> Option<Option<ExitStatus>> {
        self.exited
    }

    /// The renderer (statistics, tests).
    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    // ------------------------------------------------------------ geometry

    fn scroll_back_in(&self, t: &hermitty_vt_core::Terminal) -> u32 {
        let Some(top) = self.scroll_top else { return 0 };
        let grid = t.grid();
        let bottom = grid.active_row_id(0).0;
        let top = top.0.max(grid.oldest_row_id().0);
        let sb = bottom.saturating_sub(top).min(grid.history_len() as u64);
        sb as u32
    }

    fn viewport_top(&self, t: &hermitty_vt_core::Terminal) -> RowId {
        RowId(t.grid().active_row_id(0).0 - u64::from(self.scroll_back_in(t)))
    }

    fn scroll_by(&mut self, lines: i64) {
        let t = self.pane.lock();
        let hist = t.grid().history_len() as i64;
        let sb = (i64::from(self.scroll_back_in(&t)) + lines).clamp(0, hist);
        let bottom = t.grid().active_row_id(0).0;
        drop(t);
        self.scroll_top = (sb > 0).then(|| RowId(bottom - sb as u64));
    }

    fn scroll_to_bottom(&mut self) {
        self.scroll_top = None;
    }

    /// Resizes the engine and the PTY to the renderer's grid (renderer spec
    /// section 8.5 order: engine under the lock, then PTY, then cell
    /// pixels).
    fn sync_grid(&mut self) {
        let g = self.renderer.geometry();
        let size = g.grid;
        let px = (g.cell_width, g.cell_height);
        let mut replies = Vec::new();
        let resized = {
            let mut t = self.pane.lock();
            // While the shell resizes the window for a program's DECCOLM,
            // keep the program's size instead of resizing it back.
            if self.awaiting_surface && t.size() != size {
                false
            } else if t.size() != size {
                t.resize(size);
                t.take_replies(&mut replies);
                true
            } else {
                false
            }
        };
        if resized {
            self.pane.resize(WinSize {
                cols: size.cols,
                rows: size.rows,
                pixel_width: size.cols.saturating_mul(px.0),
                pixel_height: size.rows.saturating_mul(px.1),
            });
            // Row ids change with the geometry epoch.
            self.selection = None;
            self.scroll_top = None;
        }
        if resized || self.cell_pixels != px {
            self.cell_pixels = px;
            let mut t = self.pane.lock();
            t.set_cell_pixels(px.0, px.1);
            t.take_replies(&mut replies);
        }
        self.pane.write(replies);
    }

    /// Runs `f` on the locked terminal and writes any replies it produced.
    fn with_term<R>(&mut self, f: impl FnOnce(&mut hermitty_vt_core::Terminal) -> R) -> R {
        let mut replies = Vec::new();
        let r = {
            let mut t = self.pane.lock();
            let r = f(&mut t);
            t.take_replies(&mut replies);
            r
        };
        self.pane.write(replies);
        r
    }

    // ------------------------------------------------------------- banner

    fn show_banner(&mut self, text: String, kind: BannerKind) {
        let until = (kind == BannerKind::Warning).then(|| Instant::now() + WARNING_BANNER);
        self.banner = Some(Banner {
            text: strip_controls(&text),
            kind,
            until,
        });
    }

    // -------------------------------------------------------------- input

    /// Handles one input event: key bindings first, then IME, selection,
    /// scrolling and mouse reporting, then encoding for the PTY (renderer
    /// spec section 9).
    pub fn handle_input(&mut self, host: &mut dyn Host, event: InputEvent) {
        match event {
            InputEvent::Key(k) => self.key(host, k),
            InputEvent::Ime(e) => self.ime(host, e),
            InputEvent::Mouse(m) => self.mouse(host, m),
            InputEvent::Scroll(s) => self.scroll(host, s),
            InputEvent::Focus(f) => {
                self.focused = f;
                let mut out = Vec::new();
                self.with_term(|t| t.encode_focus(f, &mut out));
                self.pane.write(out);
                self.reset_blink(host);
                host.request_redraw();
            }
        }
    }

    fn reset_blink(&mut self, host: &mut dyn Host) {
        self.blink_on = true;
        if self.next_blink.is_some() {
            let at = Instant::now() + self.blink_interval();
            self.next_blink = Some(at);
            host.schedule_wake(at);
        }
    }

    fn blink_interval(&self) -> Duration {
        Duration::from_millis(u64::from(
            self.config.cursor.blink_interval_ms.clamp(100, 5000),
        ))
    }

    fn key(&mut self, host: &mut dyn Host, mut k: KeyInput) {
        let ev = &mut k.event;
        if ev.base_layout.is_none()
            && let Some(c) = k.physical.and_then(|p| p.us_base_char())
            && ev.key != Key::Char(c)
        {
            ev.base_layout = Some(c);
        }
        let ev = k.event;
        let pressed = ev.kind != KeyEventKind::Release;
        if self.exited.is_some() {
            if ev.kind == KeyEventKind::Press {
                host.close(self.exited.flatten());
            }
            return;
        }
        // Phase 3 actions (daily-driver spec section 6) are dispatched by
        // work package WP-A; until then only the Phase 2 ones run and any
        // other bound key goes to the program.
        if pressed && let Some(action) = self.keymap.lookup(&ev).and_then(|a| a.builtin_phase2()) {
            self.consumed_keys.insert(ev.key);
            self.action(host, action);
            return;
        }
        if !pressed && self.consumed_keys.remove(&ev.key) {
            return;
        }
        if self.preedit.is_some() {
            return;
        }
        let mut out = Vec::new();
        let wrote = self.with_term(|t| t.encode_key(&ev, &mut out));
        if wrote && !out.is_empty() {
            self.pane.write(out);
            if pressed {
                self.after_typing(host);
            }
        }
    }

    fn after_typing(&mut self, host: &mut dyn Host) {
        if self.scroll_top.is_some() {
            self.scroll_to_bottom();
            host.request_redraw();
        }
        if self.config.mouse.hide_while_typing && self.pointer != PointerShape::Hidden {
            self.pointer = PointerShape::Hidden;
            host.set_pointer(PointerShape::Hidden);
        }
        self.reset_blink(host);
    }

    fn action(&mut self, host: &mut dyn Host, action: Action) {
        let rows = i64::from(self.renderer.geometry().grid.rows);
        match action {
            Action::None => {}
            Action::Copy => {
                if let Some(text) = self.selection_text() {
                    host.set_clipboard(ClipboardKind::Clipboard, text);
                }
            }
            Action::Paste => self.request_read(host, ClipboardKind::Clipboard, ReadPurpose::Paste),
            Action::PasteSelection => {
                let kind = if cfg!(windows) {
                    ClipboardKind::Clipboard
                } else {
                    ClipboardKind::Primary
                };
                self.request_read(host, kind, ReadPurpose::Paste);
            }
            Action::IncreaseFontSize => self.change_font_size(host, 1.0),
            Action::DecreaseFontSize => self.change_font_size(host, -1.0),
            Action::ResetFontSize => {
                self.font_size = None;
                self.apply_fonts(host);
            }
            Action::ScrollLineUp => self.scroll_and_redraw(host, 1),
            Action::ScrollLineDown => self.scroll_and_redraw(host, -1),
            Action::ScrollPageUp => self.scroll_and_redraw(host, rows),
            Action::ScrollPageDown => self.scroll_and_redraw(host, -rows),
            Action::ScrollToTop => self.scroll_and_redraw(host, i64::from(u32::MAX)),
            Action::ScrollToBottom => {
                self.scroll_to_bottom();
                host.request_redraw();
            }
        }
    }

    fn scroll_and_redraw(&mut self, host: &mut dyn Host, lines: i64) {
        self.scroll_by(lines);
        host.request_redraw();
    }

    fn change_font_size(&mut self, host: &mut dyn Host, delta: f32) {
        let cur = self.font_size.unwrap_or(self.config.font.size);
        let new = (cur + delta).clamp(apply::FONT_SIZE_RANGE.0, apply::FONT_SIZE_RANGE.1);
        self.font_size = Some(new);
        self.apply_fonts(host);
    }

    /// Applies `[font]` (and the per-window size) to the font system; on
    /// error the previous faces stay and the error is shown.
    fn apply_fonts(&mut self, host: &mut dyn Host) {
        let fc = apply::font_config(&self.config, self.font_size);
        let first_changed = self
            .renderer
            .fonts()
            .faces()
            .regular
            .as_ref()
            .map(|r| &r.family)
            != Some(&fc.families.first().cloned().unwrap_or_default());
        match self.renderer.fonts_mut().set_config(&fc) {
            Ok(_) => {
                let surface = self.renderer.geometry().surface;
                self.renderer.relayout(surface);
                self.sync_grid();
                if first_changed && self.background.started {
                    self.start_discovery();
                }
            }
            Err(e) => self.show_banner(e.to_string(), BannerKind::Warning),
        }
        host.request_redraw();
    }

    fn request_read(&mut self, host: &mut dyn Host, kind: ClipboardKind, purpose: ReadPurpose) {
        let token = self.next_token;
        self.next_token += 1;
        self.reads.insert(token, purpose);
        host.read_clipboard(kind, ClipboardToken(token));
    }

    fn paste(&mut self, host: &mut dyn Host, text: &str) {
        // Clipboards on Windows (and some Linux apps) use CRLF; send one
        // line end, not two. vt-core removes every control character that
        // could end the bracket or act as a command, and turns LF into CR
        // without bracketed paste (vt-core spec section 9).
        let text = text.replace("\r\n", "\n");
        let mut out = Vec::new();
        self.with_term(|t| t.encode_paste(&text, &mut out));
        if !out.is_empty() {
            self.pane.write(out);
            self.after_typing(host);
        }
    }

    fn ime(&mut self, host: &mut dyn Host, e: ImeEvent) {
        match e {
            ImeEvent::Preedit {
                text,
                caret,
                highlight,
            } => {
                if text.is_empty() {
                    self.preedit = None;
                } else {
                    let ok = |b: usize| b <= text.len() && text.is_char_boundary(b);
                    let caret = caret.filter(|&c| ok(c));
                    let highlight = highlight.filter(|&(a, b)| a <= b && ok(a) && ok(b));
                    self.preedit = Some(Preedit {
                        text: strip_controls(&text),
                        caret: caret.filter(|_| !text.chars().any(char::is_control)),
                        highlight: highlight.filter(|_| !text.chars().any(char::is_control)),
                    });
                }
                self.update_ime_area(host, true);
                host.request_redraw();
            }
            ImeEvent::Commit(text) => {
                self.preedit = None;
                let text = strip_controls(&text);
                if !text.is_empty() {
                    self.pane.write(text.into_bytes());
                    self.after_typing(host);
                }
                host.request_redraw();
            }
        }
    }

    /// Tells the shell where the cursor cell is, when it moved.
    fn update_ime_area(&mut self, host: &mut dyn Host, force: bool) {
        let (col, row) = {
            let t = self.pane.lock();
            let c = t.cursor();
            let sb = self.scroll_back_in(&t);
            (
                c.col,
                (u32::from(c.row) + sb).min(u32::from(u16::MAX)) as u16,
            )
        };
        let g = self.renderer.geometry();
        let rect = g.cell_rect(col.min(g.grid.cols - 1), row.min(g.grid.rows - 1));
        if force || self.ime_area != Some(rect) {
            self.ime_area = Some(rect);
            host.set_ime_cursor_area(rect);
        }
    }

    fn tracking(&self) -> (MouseTracking, MouseEncoding, bool, bool) {
        let t = self.pane.lock();
        let m = t.input_modes();
        (
            m.mouse_tracking,
            m.mouse_encoding,
            m.alternate_screen,
            m.alternate_scroll,
        )
    }

    fn pointer_for_modes(&self) -> PointerShape {
        if self.tracking().0 == MouseTracking::Off {
            PointerShape::Text
        } else {
            PointerShape::Default
        }
    }

    fn mouse(&mut self, host: &mut dyn Host, m: MouseInput) {
        let g = self.renderer.geometry();
        let hit = g.cell_at(m.x, m.y);
        if self.pointer == PointerShape::Hidden || m.kind == MouseInputKind::Motion {
            let want = self.pointer_for_modes();
            if self.pointer != want {
                self.pointer = want;
                host.set_pointer(want);
            }
        }
        // A click on the banner dismisses it.
        if let MouseInputKind::Press(_) = m.kind
            && hit.row == 0
            && self
                .banner
                .as_ref()
                .is_some_and(|b| b.kind != BannerKind::Exit)
        {
            self.banner = None;
            host.request_redraw();
            return;
        }
        let shift = m.mods.contains(hermitty_vt_core::input::Modifiers::SHIFT);
        let (tracking, encoding, _, _) = self.tracking();
        if tracking != MouseTracking::Off && !shift && !self.mouse.selecting {
            self.report_mouse(m, hit);
            return;
        }
        match m.kind {
            MouseInputKind::Press(MouseButton::Left) => {
                let alt = m.mods.contains(hermitty_vt_core::input::Modifiers::ALT);
                let mode = match m.clicks {
                    0 | 1 if alt => SelectionMode::Block,
                    0 | 1 => SelectionMode::Cells,
                    2 => SelectionMode::Words,
                    _ => SelectionMode::Lines,
                };
                let p = self.point_at(hit, mode);
                self.selection = Some(Selection::new(p, mode));
                self.mouse.selecting = true;
                host.request_redraw();
            }
            MouseInputKind::Motion if self.mouse.selecting => {
                self.mouse.drag_pos = (m.x, m.y);
                self.extend_selection(host, hit);
                self.update_autoscroll(host, m.y, Instant::now());
            }
            MouseInputKind::Release(MouseButton::Left) if self.mouse.selecting => {
                self.mouse.selecting = false;
                self.mouse.autoscroll = 0;
                self.mouse.autoscroll_at = None;
                match self.selection_text() {
                    Some(text) => {
                        if self.config.clipboard.copy_on_select {
                            host.set_clipboard(ClipboardKind::Clipboard, text.clone());
                        }
                        host.set_clipboard(ClipboardKind::Primary, text);
                    }
                    None => {
                        self.selection = None;
                        host.request_redraw();
                    }
                }
            }
            MouseInputKind::Press(MouseButton::Middle) if !cfg!(windows) => {
                self.request_read(host, ClipboardKind::Primary, ReadPurpose::Paste);
            }
            _ => {}
        }
        let _ = encoding;
    }

    /// Moves the selection head to `hit`.
    fn extend_selection(&mut self, host: &mut dyn Host, hit: hermitty_render::CellHit) {
        if let Some(mut s) = self.selection {
            s.head = self.point_at(hit, s.mode);
            if self.selection != Some(s) {
                self.selection = Some(s);
                host.request_redraw();
            }
        }
    }

    /// Starts, changes or stops selection autoscroll for a drag at
    /// physical `y`: above the grid scrolls towards older output, below it
    /// towards the bottom, one line per [`AUTOSCROLL_INTERVAL`] plus one
    /// per cell height of distance (our choice), at most
    /// [`AUTOSCROLL_MAX_LINES`].
    fn update_autoscroll(&mut self, host: &mut dyn Host, y: f64, now: Instant) {
        let g = self.renderer.geometry();
        let top = f64::from(g.origin.1);
        let bottom = top + f64::from(g.grid.rows) * f64::from(g.cell_height);
        let ch = f64::from(g.cell_height.max(1));
        let speed = |d: f64| (1 + (d / ch) as i64).min(AUTOSCROLL_MAX_LINES);
        let dir = if y < top {
            speed(top - y)
        } else if y >= bottom {
            -speed(y - bottom)
        } else {
            0
        };
        self.mouse.autoscroll = dir;
        if dir == 0 {
            self.mouse.autoscroll_at = None;
        } else if self.mouse.autoscroll_at.is_none() {
            let at = now + AUTOSCROLL_INTERVAL;
            self.mouse.autoscroll_at = Some(at);
            host.schedule_wake(at);
        }
    }

    /// One autoscroll step, from `on_wake`; returns whether it scrolled.
    fn autoscroll_step(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some(at) = self.mouse.autoscroll_at else {
            return false;
        };
        if !self.mouse.selecting || self.mouse.autoscroll == 0 {
            self.mouse.autoscroll_at = None;
            return false;
        }
        if now < at {
            host.schedule_wake(at);
            return false;
        }
        let before = self.scroll_back();
        self.scroll_by(self.mouse.autoscroll);
        let (x, y) = self.mouse.drag_pos;
        let hit = self.renderer.geometry().cell_at(x, y);
        self.extend_selection(host, hit);
        let next = now + AUTOSCROLL_INTERVAL;
        self.mouse.autoscroll_at = Some(next);
        host.schedule_wake(next);
        before != self.scroll_back()
    }

    fn point_at(&self, hit: hermitty_render::CellHit, mode: SelectionMode) -> GridPoint {
        let t = self.pane.lock();
        let top = self.viewport_top(&t);
        let cols = t.size().cols;
        let col = match mode {
            SelectionMode::Cells | SelectionMode::Block => {
                (hit.col + u16::from(hit.right_half)).min(cols)
            }
            SelectionMode::Words | SelectionMode::Lines => hit.col,
        };
        GridPoint {
            row: RowId(top.0 + u64::from(hit.row)),
            col,
        }
    }

    fn report_mouse(&mut self, m: MouseInput, hit: hermitty_render::CellHit) {
        let (kind, button) = match m.kind {
            MouseInputKind::Press(b) => {
                self.mouse.held = Some(b);
                (MouseEventKind::Press, Some(b))
            }
            MouseInputKind::Release(b) => {
                if self.mouse.held == Some(b) {
                    self.mouse.held = None;
                }
                (MouseEventKind::Release, Some(b))
            }
            MouseInputKind::Motion => (MouseEventKind::Motion, self.mouse.held),
            MouseInputKind::Leave => return,
        };
        let mut out = Vec::new();
        let sb = {
            let t = self.pane.lock();
            self.scroll_back_in(&t)
        };
        let row = (u32::from(hit.row).saturating_sub(sb)) as u16;
        let cell = (hit.col, row);
        let pixels = self.tracking().1 == MouseEncoding::SgrPixels;
        if kind == MouseEventKind::Motion && !pixels && self.mouse.last_cell == Some(cell) {
            return;
        }
        self.mouse.last_cell = Some(cell);
        let ev = MouseEvent {
            kind,
            button,
            col: hit.col,
            row,
            pixel: hit.pixel,
            mods: m.mods,
        };
        self.with_term(|t| t.encode_mouse(&ev, &mut out));
        self.pane.write(out);
    }

    fn scroll(&mut self, host: &mut dyn Host, s: ScrollInput) {
        let shift = s.mods.contains(hermitty_vt_core::input::Modifiers::SHIFT);
        let (tracking, _, alt_screen, alt_scroll) = self.tracking();
        let per_notch = f64::from(self.config.mouse.scroll_lines.max(1));
        let report = tracking != MouseTracking::Off && !shift;
        if s.columns.is_finite() && s.columns != 0.0 {
            self.mouse.hscroll_accum = (self.mouse.hscroll_accum + s.columns).clamp(-1e6, 1e6);
            if report {
                // One wheel-left/right report per notch (buttons 6 and 7).
                let steps = (self.mouse.hscroll_accum / per_notch).trunc();
                self.mouse.hscroll_accum -= steps * per_notch;
                let button = if steps > 0.0 {
                    MouseButton::WheelLeft
                } else {
                    MouseButton::WheelRight
                };
                self.report_wheel(s, button, steps);
            } else {
                // Nothing scrolls horizontally without mouse reporting.
                self.mouse.hscroll_accum = 0.0;
            }
        }
        if !s.lines.is_finite() || s.lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum = (self.mouse.scroll_accum + s.lines).clamp(-1e6, 1e6);
        let arrows = !report && alt_screen && alt_scroll && !shift;
        if report || arrows {
            // Tracking: one wheel event per notch; alternate scroll: one
            // arrow key per line.
            let unit = if report { per_notch } else { 1.0 };
            let steps = (self.mouse.scroll_accum / unit).trunc();
            if steps == 0.0 {
                return;
            }
            self.mouse.scroll_accum -= steps * unit;
            let button = if steps > 0.0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            self.report_wheel(s, button, steps);
            return;
        }
        let lines = self.mouse.scroll_accum.trunc();
        if lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum -= lines;
        self.scroll_and_redraw(host, lines as i64);
    }

    /// Encodes `steps` presses of a wheel button at the pointer (as mouse
    /// reports, or as arrow keys under alternate scroll: vt-core decides).
    fn report_wheel(&mut self, s: ScrollInput, button: MouseButton, steps: f64) {
        if steps == 0.0 {
            return;
        }
        let hit = self.renderer.geometry().cell_at(s.x, s.y);
        let ev = MouseEvent {
            kind: MouseEventKind::Press,
            button: Some(button),
            col: hit.col,
            row: hit.row,
            pixel: hit.pixel,
            mods: s.mods,
        };
        let mut out = Vec::new();
        let n = (steps.abs() as u32).min(1000);
        self.with_term(|t| {
            for _ in 0..n {
                t.encode_mouse(&ev, &mut out);
            }
        });
        self.pane.write(out);
    }

    // ------------------------------------------------------------ surface

    /// The surface changed size or scale. Resizes the engine (under the
    /// lock) and then the PTY when the grid changed, and requests a redraw.
    pub fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize) {
        let _ = self.renderer.set_surface(surface);
        // The shell's answer to a size request (or a user resize): the
        // window's grid wins from here on.
        self.awaiting_surface = false;
        self.sync_grid();
        self.ime_area = None;
        host.request_redraw();
    }

    // --------------------------------------------------------------- wake

    /// Drains pane events, applies them (title, bell, clipboard, exit),
    /// polls background font discovery, and requests a redraw if the pane
    /// is dirty. Schedules the next timed wake (cursor blink, sync timeout,
    /// banner expiry, discovery polling).
    pub fn on_wake(&mut self, host: &mut dyn Host, now: Instant) {
        self.pane.wake_handled();
        if self.frames > 0 && !self.background.started {
            self.start_background();
        }
        let mut redraw = self.pane.is_dirty() || std::mem::take(&mut self.redraw_pending);
        if let Some((req, kind)) = self.pending_prompt_read.take() {
            self.request_read(host, kind, ReadPurpose::Osc52(req));
        }
        while let Some(ev) = self.pane.try_event() {
            redraw |= self.pane_event(host, ev);
        }
        while let Ok(ev) = self.reload_rx.try_recv() {
            self.config_reloaded(host, ev);
        }
        if let Some(d) = self.background.discovery.as_mut() {
            match d.try_take() {
                Some(result) => {
                    self.background.discovery = None;
                    trace::mark_once("font_discovery_done");
                    if let Ok(r) = result
                        && self.renderer.fonts_mut().install_discovery(r)
                    {
                        self.renderer.invalidate_rows();
                        redraw = true;
                    }
                }
                None => host.schedule_wake(now + DISCOVERY_POLL),
            }
        }
        if let Some(b) = &self.banner
            && let Some(until) = b.until
        {
            if now >= until {
                self.banner = None;
                redraw = true;
            } else {
                host.schedule_wake(until);
            }
        }
        // Cursor blink (spec 7.2): `cursor.blink` while the program has not
        // chosen a style; a style chosen with DECSCUSR 1-6 blinks only when
        // it asks and `cursor.blink` allows it.
        let wants_blink = {
            let t = self.pane.lock();
            let c = t.cursor();
            !c.shape_chosen || c.blinking
        };
        let active =
            self.config.cursor.blink && wants_blink && self.focused && self.preedit.is_none();
        if active {
            let interval = self.blink_interval();
            match self.next_blink {
                None => self.next_blink = Some(now + interval),
                Some(at) if now >= at => {
                    self.blink_on = !self.blink_on;
                    redraw = true;
                    self.next_blink = Some(now + interval);
                }
                Some(_) => {}
            }
            if let Some(at) = self.next_blink {
                host.schedule_wake(at);
            }
        } else {
            self.next_blink = None;
            if !self.blink_on {
                self.blink_on = true;
                redraw = true;
            }
        }
        redraw |= self.autoscroll_step(host, now);
        if self.focused {
            // The IME candidate window follows the real cursor cell (spec
            // 9.3), also before a pre-edit starts.
            self.update_ime_area(host, false);
        }
        if redraw {
            host.request_redraw();
        }
    }

    /// Applies one pane event; returns whether a redraw is needed.
    fn pane_event(&mut self, host: &mut dyn Host, ev: PaneEvent) -> bool {
        match ev {
            PaneEvent::Engine(e) => self.engine_event(host, e),
            PaneEvent::Exited(status) => {
                self.exited = Some(status);
                let close = match self.config.shell.on_exit {
                    OnExit::Close => true,
                    OnExit::Hold => false,
                    OnExit::HoldOnError => status.is_some_and(|s| s.success()),
                };
                if close {
                    host.close(status);
                } else {
                    let what = match status {
                        Some(ExitStatus { code: Some(c), .. }) => format!("exited with code {c}"),
                        Some(ExitStatus {
                            signal: Some(s), ..
                        }) => format!("killed by signal {s}"),
                        _ => "exited".into(),
                    };
                    self.show_banner(
                        format!("The program {what}. Press a key to close."),
                        BannerKind::Exit,
                    );
                }
                true
            }
            PaneEvent::Failed(msg) => {
                self.show_banner(msg, BannerKind::Exit);
                self.exited.get_or_insert(None);
                true
            }
        }
    }

    fn engine_event(&mut self, host: &mut dyn Host, e: Event) -> bool {
        match e {
            Event::Bell => host.bell(),
            Event::TitleChanged => {
                let title = strip_controls(self.pane.lock().title());
                if title != self.title {
                    host.set_title(&title);
                    self.title = title;
                }
            }
            Event::ClipboardWrite { targets, data } => {
                let text = osc52::write_text(&data);
                for kind in osc52::write_targets(self.config.clipboard.osc52_write, targets) {
                    host.set_clipboard(kind, text.clone());
                }
            }
            Event::ClipboardReadRequest { id, targets } => {
                match osc52::read_action(
                    self.config.clipboard.osc52_read,
                    targets,
                    self.prompt.is_some(),
                ) {
                    ReadAction::Refuse => self.answer_read(id, None),
                    ReadAction::Read(kind) => {
                        self.request_read(host, kind, ReadPurpose::Osc52(id));
                    }
                    ReadAction::Ask(kind) => {
                        let pid = PromptId(self.next_token);
                        self.next_token += 1;
                        self.prompt = Some((pid, id, kind));
                        host.ask_clipboard_read(pid);
                    }
                }
            }
            Event::Notification { title, body, .. } => host.notify(&title, &body),
            Event::SizeChanged { cols, rows } => {
                let m = self.renderer.metrics();
                let g = self.renderer.geometry();
                let (w, h) = GridGeometry::surface_for(
                    hermitty_vt_core::Size::new(cols, rows),
                    &m,
                    self.config.window.padding,
                    g.surface.scale,
                );
                self.awaiting_surface = true;
                host.request_surface_size(w, h);
            }
            Event::InputModesChanged => {
                if self.pointer != PointerShape::Hidden {
                    let want = self.pointer_for_modes();
                    if want != self.pointer {
                        self.pointer = want;
                        host.set_pointer(want);
                    }
                }
            }
            Event::ScreenChanged => {
                self.selection = None;
                self.scroll_top = None;
                return true;
            }
            Event::Reset => {
                self.selection = None;
                return true;
            }
            Event::SynchronizedOutput(_) => return true,
            Event::IconTitleChanged | Event::WorkingDirectoryChanged | Event::PromptMark { .. } => {
            }
            // Phase 3 (daily-driver spec sections 9 and 13.1): the window
            // model and notification packages handle these.
            Event::Progress { .. } | Event::PointerShape(_) => {}
        }
        false
    }

    fn answer_read(&mut self, id: ClipboardRequestId, data: Option<&[u8]>) {
        self.with_term(|t| t.answer_clipboard_read(id, data));
    }

    // --------------------------------------------------------- clipboard

    /// Answers [`Host::read_clipboard`]: `None` if the clipboard was empty
    /// or not text.
    pub fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>) {
        match self.reads.remove(&token.0) {
            Some(ReadPurpose::Paste) => {
                if let Some(text) = text {
                    let mut host = NoHost;
                    self.paste(&mut host, &text);
                    // Scrolled to the bottom: draw on the next wake.
                    self.redraw_pending = true;
                    self.pane.waker().wake();
                }
            }
            Some(ReadPurpose::Osc52(id)) => {
                self.answer_read(id, text.as_deref().map(str::as_bytes))
            }
            None => {}
        }
    }

    /// Answers [`Host::ask_clipboard_read`].
    pub fn answer_clipboard_prompt(&mut self, id: PromptId, allow: bool) {
        let Some((pid, req, kind)) = self.prompt else {
            return;
        };
        if pid != id {
            return;
        }
        self.prompt = None;
        if allow {
            // The read goes through the host on the next wake.
            self.pending_prompt_read = Some((req, kind));
            self.pane.waker().wake();
        } else {
            self.answer_read(req, None);
        }
    }

    // ------------------------------------------------------------- render

    /// Captures (under the lock) and draws one frame with `backend`.
    ///
    /// The frame is drawn on every call (GtkGLArea needs the whole area);
    /// while a synchronized update holds, it shows the previous state and
    /// [`RenderReport::wake_at`] says when to render again. A lost device
    /// is handled here: the backend is reset, the renderer's GPU state
    /// invalidated, and `BackendError::Lost` returned so the shell draws
    /// again.
    pub fn render<B: Backend>(
        &mut self,
        backend: &mut B,
        target: B::Target<'_>,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        self.sync_grid();
        // Output parsed before this capture is in this frame.
        let had_output = self.pane.had_output();
        self.pane.take_dirty();
        let outcome = {
            let mut t = self.pane.lock();
            let sb = self.scroll_back_in(&t);
            let size = t.size();
            let spans: Vec<Span> = match &self.selection {
                Some(s) => {
                    let top = RowId(t.grid().active_row_id(0).0 - u64::from(sb));
                    s.spans(&t, top, size.rows, size.cols)
                }
                None => Vec::new(),
            };
            let banner = self.banner.as_ref().map(|b| b.text.as_str());
            let view = ViewInput {
                scroll_back: sb,
                selection: &spans,
                preedit: self.preedit.as_ref(),
                banner,
                focused: self.focused,
                cursor_blink_on: self.blink_on,
                highlights: &[],
            };
            self.renderer.capture(&mut t, &view, now)
        };
        let prepared = self.renderer.prepare_frame(backend.caps());
        match backend.draw(&prepared.frame(), target) {
            Ok(_) => {}
            Err(BackendError::Lost) => {
                backend.reset();
                self.renderer.invalidate_gpu();
                return Err(BackendError::Lost);
            }
            Err(e) => return Err(e),
        }
        self.frames += 1;
        if self.frames == 1 {
            trace::mark_with("first_frame_submitted", &[trace::Field::Int("frame", 1)]);
            // Start the after-first-frame work on the next wake.
            self.pane.waker().wake();
        }
        let first_content = had_output && !self.first_content_done && !outcome.held_by_sync;
        if first_content {
            self.first_content_done = true;
            trace::mark_with(
                "first_content_submitted",
                &[trace::Field::Int(
                    "frame",
                    i64::try_from(self.frames).unwrap_or(i64::MAX),
                )],
            );
        }
        Ok(RenderReport {
            drew: outcome.changed,
            first_content,
            wake_at: outcome.wake_at,
        })
    }

    // --------------------------------------------------------- background

    fn start_background(&mut self) {
        self.background.started = true;
        self.start_discovery();
        let Some(info) = self.background.startup.clone() else {
            return;
        };
        // Config watcher.
        let tx = self.reload_tx.clone();
        let waker = self.pane.waker().clone();
        match hermitty_config::Watcher::spawn(
            info.sources.clone(),
            self.config.clone(),
            Box::new(move |ev| {
                let _ = tx.send(ev);
                waker.wake();
            }),
        ) {
            Ok(w) => {
                self.background.watcher = Some(w);
                trace::mark("config_watch_started");
            }
            Err(e) => self.show_banner(e.to_string(), BannerKind::Warning),
        }
        // Cache verification and write, off the UI thread.
        let current = self.config.clone();
        let faces = {
            let f = self.renderer.fonts().faces();
            [&f.regular, &f.bold, &f.italic, &f.bold_italic]
                .map(|r| r.as_ref().map(cache::CachedFace::from_record))
        };
        let tx = self.reload_tx.clone();
        let waker = self.pane.waker().clone();
        let _ = std::thread::Builder::new()
            .name("cache-verify".into())
            .spawn(move || verify_and_store(info, current, faces, &tx, waker.as_ref()));
    }

    fn start_discovery(&mut self) {
        let fc = apply::font_config(&self.config, self.font_size);
        self.background.discovery = match &self.background.plan {
            DiscoveryPlan::System => Some(Discovery::spawn(&fc)),
            DiscoveryPlan::Files(files) => Some(Discovery::spawn_from_files(&fc, files.clone())),
            DiscoveryPlan::Off => None,
        };
        if self.background.discovery.is_some() {
            self.pane.waker().wake();
        }
    }

    // -------------------------------------------------------------- config

    /// Applies a config reload: live changes now, `new-surface` changes are
    /// stored for the next window, rejected loads show the banner (renderer
    /// spec section 11.4). The banner of an earlier rejected load clears on
    /// any successful load, even one whose change list is empty.
    pub fn config_reloaded(&mut self, host: &mut dyn Host, event: ReloadEvent) {
        match event {
            ReloadEvent::Rejected { diagnostics } => {
                if let Some(text) = banner_text(&diagnostics) {
                    self.show_banner(text, BannerKind::Error);
                }
            }
            ReloadEvent::Applied {
                config,
                changes,
                warnings,
            } => {
                if self
                    .banner
                    .as_ref()
                    .is_some_and(|b| b.kind != BannerKind::Exit)
                {
                    self.banner = None;
                }
                let old = std::mem::replace(&mut self.config, *config);
                // The watcher diffs against its own snapshot, which may be
                // older than ours (the cache verifier applies too), so the
                // change list is recomputed here as well.
                let mut changes = changes;
                changes.extend(hermitty_config::diff(&old, &self.config));
                let live: HashSet<Section> = changes
                    .iter()
                    .filter(|c| c.scope == ApplyScope::Live)
                    .map(|c| c.section)
                    .collect();
                if live.contains(&Section::Font) {
                    self.apply_fonts(host);
                }
                if live.contains(&Section::Colors) {
                    let colors = apply::default_colors(&self.config);
                    self.with_term(|t| t.set_default_colors(colors));
                }
                if live.contains(&Section::Colors) || live.contains(&Section::Window) {
                    self.renderer
                        .set_options(apply::render_options(&self.config));
                    self.sync_grid();
                }
                if old.window.decorations != self.config.window.decorations {
                    host.set_decorations(
                        self.config.window.decorations == hermitty_config::model::Decorations::Auto,
                    );
                }
                if live.contains(&Section::Keybinds) {
                    let (keymap, errors) = Keymap::build(&self.config.keybinds);
                    self.keymap = keymap;
                    if let Some(e) = errors.first() {
                        self.show_banner(e.to_string(), BannerKind::Warning);
                    }
                }
                if live.contains(&Section::Cursor) {
                    self.blink_on = true;
                    self.next_blink = None;
                }
                if let Some(text) = banner_text(&warnings) {
                    self.show_banner(text, BannerKind::Warning);
                }
            }
        }
        host.request_redraw();
    }

    /// Terminates the pane (window closing) and writes the startup trace
    /// if it is still pending.
    pub fn shutdown(&mut self) {
        self.background.watcher = None;
        self.pane.terminate();
        trace::finish();
    }
}

/// The cache verifier (renderer spec section 11.5): re-reads the TOML
/// sources, hands any difference to the UI thread like a hot reload, and
/// writes the cache for the next start.
fn verify_and_store(
    info: StartupInfo,
    current: Config,
    faces: [Option<cache::CachedFace>; 4],
    tx: &Sender<ReloadEvent>,
    waker: &dyn crate::Waker,
) {
    let fingerprint = info.sources.fingerprint();
    match hermitty_config::load(&info.sources) {
        Ok(loaded) => {
            let same = loaded.config == current;
            if !same {
                let changes = hermitty_config::diff(&current, &loaded.config);
                let _ = tx.send(ReloadEvent::Applied {
                    config: Box::new(loaded.config.clone()),
                    changes,
                    warnings: Vec::new(),
                });
                waker.wake();
            }
            if !(same && info.from_cache)
                && let Some(path) = &info.cache_path
            {
                let _ = cache::store(
                    path,
                    &cache::StartupCache::new(fingerprint, loaded.config, faces),
                );
            }
        }
        Err(rejected) => {
            // Shown here only when the start used the cache; a start from
            // the TOML files showed it already.
            if info.load_ok && info.from_cache {
                let _ = tx.send(ReloadEvent::Rejected {
                    diagnostics: rejected.diagnostics,
                });
                waker.wake();
            }
        }
    }
}

/// A host that ignores everything, for answers that arrive without one.
struct NoHost;

impl Host for NoHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
}
