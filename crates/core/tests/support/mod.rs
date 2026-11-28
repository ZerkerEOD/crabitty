//! Shared helpers for the core's integration tests: a recording host, a
//! waker that can be waited on, a recording pane source, a window over the
//! generated test fonts, and a small PNG encoder for image goldens.

#![allow(dead_code)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::chrome::{Edge, TabProgress};
use crabitty_core::instance::{PaneRequest, WindowRequest};
use crabitty_core::render::{GridGeometry, Image, Renderer, SurfaceSize};
use crabitty_core::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, MenuItem, Pane, PaneInput, PaneSource,
    PointerShape, PromptId, TerminalWindow, Waker,
};
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::{Size, Terminal};

/// Everything the window asked the host for.
#[derive(Debug, Default)]
pub struct RecordingHost {
    pub redraws: u32,
    pub wakes: Vec<Instant>,
    pub titles: Vec<String>,
    pub bells: u32,
    pub clipboard: Vec<(ClipboardKind, String)>,
    pub reads: Vec<(ClipboardKind, ClipboardToken)>,
    pub prompts: Vec<PromptId>,
    pub pointers: Vec<PointerShape>,
    pub ime_areas: Vec<[u32; 4]>,
    pub surface_requests: Vec<(u32, u32)>,
    pub decorations: Vec<bool>,
    pub closed: Option<Option<ExitStatus>>,
    pub notifications: Vec<(String, String)>,
    // Phase 3.
    /// What `confirm` answers (`false`: a shell without a prompt).
    pub confirm_answer: bool,
    pub confirms: Vec<(PromptId, ConfirmRequest)>,
    pub chrome_changes: u32,
    pub menus: Vec<Vec<MenuItem>>,
    pub window_requests: Vec<WindowRequest>,
    pub progress: Vec<Option<TabProgress>>,
    pub window_ops: Vec<&'static str>,
    pub resizes: Vec<Edge>,
    /// `show_notification` calls (the default would forward to `notify`).
    pub shown: Vec<crabitty_core::notify::DesktopNotification>,
    pub opened: Vec<String>,
    pub revealed: Vec<std::path::PathBuf>,
    pub opened_files: Vec<std::path::PathBuf>,
    pub picks: Vec<(ClipboardToken, crabitty_core::FilePurpose)>,
    /// What `move_tab_to_new_window` does: keep the tab (`true`) or give
    /// it back.
    pub take_tabs: bool,
    pub moved_tabs: Vec<crabitty_core::DetachedTab>,
    /// `colors_shown` calls: the colours of a theme preview and of its undo.
    pub colors_shown: Vec<crabitty_config::model::Colors>,
    /// What `view_tabs` answers (`false`: a shell without view tabs).
    pub view_tabs: bool,
}

impl Host for RecordingHost {
    fn request_redraw(&mut self) {
        self.redraws += 1;
    }
    fn view_tabs(&self) -> bool {
        self.view_tabs
    }
    fn schedule_wake(&mut self, at: Instant) {
        self.wakes.push(at);
    }
    fn set_title(&mut self, title: &str) {
        self.titles.push(title.to_owned());
    }
    fn bell(&mut self) {
        self.bells += 1;
    }
    fn set_clipboard(&mut self, kind: ClipboardKind, text: String) {
        self.clipboard.push((kind, text));
    }
    fn read_clipboard(&mut self, kind: ClipboardKind, token: ClipboardToken) {
        self.reads.push((kind, token));
    }
    fn ask_clipboard_read(&mut self, id: PromptId) {
        self.prompts.push(id);
    }
    fn set_pointer(&mut self, shape: PointerShape) {
        self.pointers.push(shape);
    }
    fn set_ime_cursor_area(&mut self, rect: [u32; 4]) {
        self.ime_areas.push(rect);
    }
    fn request_surface_size(&mut self, width: u32, height: u32) {
        self.surface_requests.push((width, height));
    }
    fn set_decorations(&mut self, visible: bool) {
        self.decorations.push(visible);
    }
    fn close(&mut self, status: Option<ExitStatus>) {
        self.closed = Some(status);
    }
    fn notify(&mut self, title: &str, body: &str) {
        self.notifications.push((title.into(), body.into()));
    }
    fn confirm(&mut self, id: PromptId, request: &ConfirmRequest) -> bool {
        self.confirms.push((id, request.clone()));
        self.confirm_answer
    }
    fn chrome_changed(&mut self) {
        self.chrome_changes += 1;
    }
    fn colors_shown(
        &mut self,
        colors: &crabitty_config::model::Colors,
        _look: crabitty_core::apply::WindowLook,
    ) {
        self.colors_shown.push(colors.clone());
    }
    fn show_menu(&mut self, items: &[MenuItem], _x: f64, _y: f64) {
        self.menus.push(items.to_vec());
    }
    fn request_window(&mut self, request: WindowRequest) {
        self.window_requests.push(request);
    }
    fn set_progress(&mut self, progress: Option<TabProgress>) {
        self.progress.push(progress);
    }
    fn begin_move(&mut self) {
        self.window_ops.push("begin_move");
    }
    fn begin_resize(&mut self, edge: Edge) {
        self.resizes.push(edge);
    }
    fn minimize(&mut self) {
        self.window_ops.push("minimize");
    }
    fn toggle_maximize(&mut self) {
        self.window_ops.push("toggle_maximize");
    }
    fn toggle_fullscreen(&mut self) {
        self.window_ops.push("toggle_fullscreen");
    }
    fn show_window_menu(&mut self, _x: f64, _y: f64) {
        self.window_ops.push("window_menu");
    }
    fn show_notification(&mut self, n: &crabitty_core::notify::DesktopNotification) {
        self.notifications.push((n.title.clone(), n.body.clone()));
        self.shown.push(n.clone());
    }
    fn open_uri(&mut self, uri: &str) {
        self.opened.push(uri.to_owned());
    }
    fn reveal_path(&mut self, path: &std::path::Path) {
        self.revealed.push(path.to_owned());
    }
    fn open_file(&mut self, path: &std::path::Path) -> bool {
        self.opened_files.push(path.to_owned());
        true
    }
    fn pick_file(&mut self, token: ClipboardToken, purpose: crabitty_core::FilePurpose) {
        self.picks.push((token, purpose));
    }
    fn move_tab_to_new_window(
        &mut self,
        tab: crabitty_core::DetachedTab,
    ) -> Result<(), crabitty_core::DetachedTab> {
        if self.take_tabs {
            self.moved_tabs.push(tab);
            Ok(())
        } else {
            Err(tab)
        }
    }
}

/// A waker whose wakes can be awaited.
#[derive(Debug, Default)]
pub struct TestWaker {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Waker for TestWaker {
    fn wake(&self) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }
}

impl TestWaker {
    pub fn count(&self) -> u64 {
        *self.count.lock().unwrap()
    }

    /// Waits until the wake count exceeds `seen`, or `timeout`.
    pub fn wait_past(&self, seen: u64, timeout: Duration) -> u64 {
        let g = self.count.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |c| *c <= seen)
            .unwrap();
        *g
    }
}

/// A pane source that records what the window writes.
#[derive(Debug, Default)]
pub struct Sink {
    pub written: Mutex<Vec<u8>>,
    pub sizes: Mutex<Vec<WinSize>>,
    pub terminated: Mutex<bool>,
    /// What `program_running` reports (Phase 3 close confirmation).
    pub running: Mutex<Option<bool>>,
    /// What `process_cwd` reports.
    pub cwd: Mutex<Option<std::path::PathBuf>>,
}

impl PaneSource for Sink {
    fn write(&self, bytes: Vec<u8>) {
        self.written.lock().unwrap().extend(bytes);
    }
    fn resize(&self, size: WinSize) {
        self.sizes.lock().unwrap().push(size);
    }
    fn terminate(&self) {
        *self.terminated.lock().unwrap() = true;
    }
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
    fn program_running(&self) -> Option<bool> {
        *self.running.lock().unwrap()
    }
    fn process_cwd(&self) -> Option<std::path::PathBuf> {
        self.cwd.lock().unwrap().clone()
    }
}

/// A pane the window started through the test spawner.
pub struct Spawned {
    pub request: PaneRequest,
    pub input: PaneInput,
    pub sink: Arc<Sink>,
}

/// Makes the window start recording panes instead of PTYs; returns where
/// they land, in spawn order.
pub fn record_spawns(
    window: &mut TerminalWindow,
    waker: Arc<TestWaker>,
) -> Arc<Mutex<Vec<Spawned>>> {
    let spawned = Arc::new(Mutex::new(Vec::new()));
    let out = spawned.clone();
    window.set_pane_spawner(Box::new(move |req: &PaneRequest| {
        let size = Size::new(req.size.cols, req.size.rows);
        let engine = crabitty_core::apply::engine_config(&req.config, size);
        let sink = Arc::new(Sink::default());
        let (pane, input) = Pane::from_source(Terminal::new(engine), sink.clone(), waker.clone());
        out.lock().unwrap().push(Spawned {
            request: req.clone(),
            input,
            sink,
        });
        Ok(pane)
    }));
    spawned
}

impl Sink {
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.written.lock().unwrap())
    }
}

/// TestMono 12 pt at scale 1: a 10 × 16 cell.
pub fn font_config() -> FontConfig {
    FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    }
}

/// Config matching [`font_config`].
pub fn config() -> crabitty_config::Config {
    // The goldens use the Phase 2 colours (the `classic` theme), not the
    // default theme (daily-driver spec 9.3).
    let mut c = crabitty_config::parse_str("theme = \"classic\"", crabitty_config::Layer::User)
        .expect("classic resolves")
        .config;
    c.font.family = vec!["TestMono".into()];
    c.font.size = 12.0;
    c.font.hinting = crabitty_config::model::Hinting::None;
    c.cursor.blink = false;
    c
}

pub fn fonts() -> FontSystem {
    FontSystem::new(
        &font_config(),
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads")
}

/// The surface that holds exactly `size` with `config`'s padding.
pub fn surface_for(size: Size, config: &crabitty_config::Config) -> SurfaceSize {
    let f = fonts();
    let (w, h) = GridGeometry::surface_for(size, &f.metrics(), config.window.padding, Scale(1.0));
    SurfaceSize {
        width: w,
        height: h,
        scale: Scale(1.0),
    }
}

/// A window over a recording source, the engine `cols` × `rows`.
pub struct Harness {
    pub window: TerminalWindow,
    pub input: PaneInput,
    pub sink: Arc<Sink>,
    pub waker: Arc<TestWaker>,
    pub host: RecordingHost,
    pub backend: crabitty_core::render::SoftBackend,
}

impl Harness {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(cols, rows, config())
    }

    pub fn with_config(cols: u16, rows: u16, config: crabitty_config::Config) -> Self {
        let size = Size::new(cols, rows);
        let engine = crabitty_core::apply::engine_config(&config, size);
        let sink = Arc::new(Sink::default());
        let waker = Arc::new(TestWaker::default());
        let (pane, input) = Pane::from_source(Terminal::new(engine), sink.clone(), waker.clone());
        let renderer = Renderer::new(
            fonts(),
            crabitty_core::apply::render_options(&config),
            surface_for(size, &config),
        );
        let mut window = TerminalWindow::new(config, pane, renderer);
        window.disable_discovery();
        // Sizes reach the PTY at once: these tests read them back.
        window.set_pty_resize_debounce(std::time::Duration::ZERO);
        Self {
            window,
            input,
            sink,
            waker,
            host: RecordingHost::default(),
            backend: crabitty_core::render::SoftBackend::new(),
        }
    }

    /// Feeds program output and lets the window handle the wake.
    pub fn output(&mut self, bytes: &[u8]) {
        self.input.feed(bytes);
        self.wake();
    }

    pub fn wake(&mut self) {
        self.window.on_wake(&mut self.host, Instant::now());
    }

    pub fn send(&mut self, ev: crabitty_core::InputEvent) {
        self.window.handle_input(&mut self.host, ev);
    }

    pub fn written(&self) -> Vec<u8> {
        self.sink.take()
    }

    /// Renders through the soft backend.
    pub fn render(&mut self) -> Image {
        let mut img = Image::new(1, 1);
        self.window
            .render(&mut self.backend, &mut img, Instant::now())
            .expect("soft backend draws");
        img
    }

    pub fn row_text(&self, row: u16) -> String {
        let t = self.window.pane().lock();
        t.grid()
            .active_row(row)
            .map(|r| r.text().trim_end().to_owned())
            .unwrap_or_default()
    }

    /// The pixel position of the centre of a cell.
    pub fn cell_center(&self, col: u16, row: u16) -> (f64, f64) {
        let r = self.window.geometry().cell_rect(col, row);
        (
            f64::from(r[0]) + f64::from(r[2]) / 2.0 - 1.0,
            f64::from(r[1]) + f64::from(r[3]) / 2.0,
        )
    }
}

// ------------------------------------------------------------------- PNG

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &d in data {
        a = (a + u32::from(d)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Encodes an RGBA image as a PNG with stored (uncompressed) deflate
/// blocks: byte-exact and deterministic, which is all goldens need.
pub fn encode_png(img: &Image) -> Vec<u8> {
    let mut raw = Vec::with_capacity((img.width * img.height * 4 + img.height) as usize);
    for y in 0..img.height {
        raw.push(0);
        let s = (y * img.width * 4) as usize;
        raw.extend_from_slice(&img.pixels[s..s + (img.width * 4) as usize]);
    }
    let mut z = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        z.push(u8::from(chunks.peek().is_none()));
        let len = c.len() as u16;
        z.extend(len.to_le_bytes());
        z.extend((!len).to_le_bytes());
        z.extend_from_slice(c);
    }
    z.extend(adler32(&raw).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let mut c = kind.to_vec();
        c.extend_from_slice(data);
        out.extend_from_slice(&c);
        out.extend(crc32(&c).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend(img.width.to_be_bytes());
    ihdr.extend(img.height.to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

/// Compares `img` with the golden `name` under `tests/goldens/`
/// (`CORE_BLESS=1` rewrites it). On a mismatch the actual image is written
/// next to the target directory for inspection.
pub fn check_golden(name: &str, img: &Image) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens");
    let path = dir.join(format!("{name}.png"));
    let png = encode_png(img);
    if std::env::var_os("CORE_BLESS").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &png).unwrap();
        return;
    }
    let expected = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (CORE_BLESS=1 creates it)", path.display()));
    if expected != png {
        let out = std::env::temp_dir().join(format!("{name}.actual.png"));
        let _ = std::fs::write(&out, &png);
        panic!(
            "image golden {name} differs; actual written to {}",
            out.display()
        );
    }
}
