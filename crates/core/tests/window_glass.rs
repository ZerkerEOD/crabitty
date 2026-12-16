//! The glass window style (`window.style = "glass"`) drawn through the soft
//! backend: what `set_glass` changes in a frame and what it leaves alone,
//! goldens of the strip, the tray and the palette for a dark and a light
//! theme and of a toast in both styles, and (ignored, run by hand)
//! pictures of the same window in both styles for looking at.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::instance::PaneRequest;
use crabitty_core::jobs::JobsToken;
use crabitty_core::plugins::{StatusSegment, Tone};
use crabitty_core::render::{GridGeometry, Image, Renderer, SurfaceSize};
use crabitty_core::{InputEvent, MouseInput, MouseInputKind, Pane, PaneInput, TerminalWindow};
use crabitty_text::{FaceRecord, FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::input::{Modifiers, MouseButton};
use crabitty_vt_core::{Size, Terminal};
use support::{Harness, RecordingHost, Sink, TestWaker};

const TOKEN: &str = "00112233445566778899aabbccddeeff";

type Spawns = Arc<Mutex<Vec<PaneInput>>>;

/// Which font a window is drawn with.
#[derive(Clone)]
enum Face {
    /// The generated test font (goldens).
    Test,
    /// A font file (pictures).
    File(std::path::PathBuf),
}

/// What a test window looks like.
#[derive(Clone)]
struct Look {
    theme: &'static str,
    glass: bool,
    scale: f32,
    face: Face,
    cols: u16,
    rows: u16,
}

impl Look {
    fn golden(theme: &'static str, glass: bool) -> Self {
        Self {
            theme,
            glass,
            scale: 1.0,
            face: Face::Test,
            cols: 80,
            rows: 24,
        }
    }
}

fn config(look: &Look) -> crabitty_config::Config {
    let style = if look.glass { "glass" } else { "solid" };
    let mut c = crabitty_config::parse_str(
        &format!(
            "theme = \"{}\"\n[window]\nstyle = \"{style}\"\n",
            look.theme
        ),
        crabitty_config::Layer::User,
    )
    .expect("the config resolves")
    .config;
    c.font.family = vec![FAMILY.into()];
    c.font.size = 12.0;
    c.font.hinting = crabitty_config::model::Hinting::None;
    c.cursor.blink = false;
    // A picture shows the characters that were typed.
    c.font.ligatures = matches!(look.face, Face::Test);
    c
}

/// The family name the window's font goes by, whichever file it is.
const FAMILY: &str = "TestMono";

fn fonts(look: &Look) -> FontSystem {
    let config = FontConfig {
        families: vec![FAMILY.into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ligatures: matches!(look.face, Face::Test),
        ..FontConfig::default()
    };
    let record = match &look.face {
        Face::Test => crabitty_text::test_fonts::mono_record(),
        Face::File(path) => FaceRecord::from_path(path, 0, FAMILY).expect("the font file exists"),
    };
    FontSystem::new(&config, Scale(look.scale), Some(&record)).expect("the font loads")
}

/// A window of `look` over recording panes started as integrated shells
/// (parking needs them). What the shell says through `set_glass` is what
/// the config asks for.
fn window(look: &Look) -> (Harness, Spawns) {
    let config = config(look);
    let size = Size::new(look.cols, look.rows);
    let engine = crabitty_core::apply::engine_config(&config, size);
    let sink = Arc::new(Sink::default());
    let waker = Arc::new(TestWaker::default());
    let (pane, input) = Pane::from_source(Terminal::new(engine), sink.clone(), waker.clone());
    let fonts = fonts(look);
    let scale = Scale(look.scale);
    let (width, height) =
        GridGeometry::surface_for(size, &fonts.metrics(), config.window.padding, scale);
    let renderer = Renderer::new(
        fonts,
        crabitty_core::apply::render_options(&config),
        SurfaceSize {
            width,
            height,
            scale,
        },
    );
    let mut window = TerminalWindow::new(config, pane, renderer);
    window.disable_discovery();
    window.set_pty_resize_debounce(Duration::ZERO);
    let mut h = Harness {
        window,
        input,
        sink,
        waker,
        host: RecordingHost::default(),
        backend: crabitty_core::render::SoftBackend::new(),
    };
    let spawned: Spawns = Arc::new(Mutex::new(Vec::new()));
    let out = spawned.clone();
    let waker = h.waker.clone();
    h.window
        .set_pane_spawner(Box::new(move |req: &PaneRequest| {
            let size = Size::new(req.size.cols, req.size.rows);
            let engine = crabitty_core::apply::engine_config(&req.config, size);
            let (mut pane, input) = Pane::from_source(
                Terminal::new(engine),
                Arc::new(Sink::default()),
                waker.clone(),
            );
            pane.set_launch(crabitty_core::PaneLaunch {
                integrated: true,
                program: "bash".into(),
                jobs_token: JobsToken::from_text(TOKEN),
                ..Default::default()
            });
            out.lock().unwrap().push(input);
            Ok(pane)
        }));
    let glass = crabitty_core::apply::window_look(&h.window.config().window).glass;
    h.window.set_glass(&mut h.host, glass);
    (h, spawned)
}

fn act(h: &mut Harness, action: &str) {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a).expect(action);
}

fn feed(h: &mut Harness, s: &Spawns, i: usize, bytes: &[u8]) {
    s.lock().unwrap()[i].feed(bytes);
    h.wake();
}

/// A prompt, a typed command line and the mark that it started running.
fn command(h: &mut Harness, s: &Spawns, i: usize, cmd: &str) {
    feed(
        h,
        s,
        i,
        format!("\r\n\x1b]133;A\x07$ \x1b]133;B\x07{cmd}\r\n\x1b]133;C\x07").as_bytes(),
    );
}

fn segment(item: &str, text: &str, tone: Tone) -> StatusSegment {
    StatusSegment {
        plugin: "sample".into(),
        item: item.into(),
        window: None,
        text: text.into(),
        tooltip: None,
        action: Some(ActionRef::parse("open_palette").unwrap()),
        tone,
        right: true,
        priority: 0,
        icon: None,
        short: None,
    }
}

/// What a shell session might show: a listing, a diff and a row of
/// coloured cells.
const SAMPLE: &str = concat!(
    "\x1b]133;A\x07\x1b[1;32muser@host\x1b[0m:\x1b[1;34m~/src/project\x1b[0m$ \x1b]133;B\x07",
    "ls --color\r\n",
    "\x1b[1;34mcrates\x1b[0m  \x1b[1;34mdocs\x1b[0m  \x1b[1;32mbuild.sh\x1b[0m  Cargo.toml  ",
    "\x1b[1;36mlatest\x1b[0m  README.md  \x1b[1;31mrelease.tar.gz\x1b[0m\r\n",
    "\x1b[1;32muser@host\x1b[0m:\x1b[1;34m~/src/project\x1b[0m$ git diff --stat\r\n",
    " src/window.rs | 42 \x1b[32m+++++++++++++++++++++++\x1b[31m---------\x1b[0m\r\n",
    " src/strip.rs  | 17 \x1b[32m+++++++++\x1b[31m----\x1b[0m\r\n",
    " 2 files changed, 44 insertions(\x1b[32m+\x1b[0m), 15 deletions(\x1b[31m-\x1b[0m)\r\n",
    "\x1b[1;32muser@host\x1b[0m:\x1b[1;34m~/src/project\x1b[0m$ cargo test\r\n",
    "\x1b[1;32m   Compiling\x1b[0m project v0.4.1\r\n",
    "\x1b[1;32m     Running\x1b[0m unittests src/lib.rs\r\n",
    "test strip::layout ... \x1b[32mok\x1b[0m\r\n",
    "test strip::colours ... \x1b[32mok\x1b[0m\r\n",
    "test window::resize ... \x1b[31mFAILED\x1b[0m\r\n",
    "\x1b[1;33mwarning\x1b[0m: unused variable `gap`\r\n",
    "\x1b[41;97m ERROR \x1b[0m \x1b[43;30m WARN \x1b[0m \x1b[42;30m PASS \x1b[0m ",
    "\x1b[44;97m INFO \x1b[0m \x1b[45;97m NOTE \x1b[0m \x1b[7m reversed \x1b[0m\r\n",
    "\x1b[2mdim text\x1b[0m  \x1b[3mitalic\x1b[0m  \x1b[4munderlined\x1b[0m  ",
    "\x1b[38;5;208morange\x1b[0m  \x1b[38;2;120;200;255msky\x1b[0m\r\n",
    "\x1b[1;32muser@host\x1b[0m:\x1b[1;34m~/src/project\x1b[0m$ ",
);

/// The window every picture and golden shows: three tabs with the second
/// selected, two status items (one a warning), sample text with coloured
/// cells and two parked tasks in the tray (one still running, one
/// finished and not looked at yet). Returns the moment to draw at, so the
/// running card's elapsed time is the same every run.
fn scene(look: &Look) -> (Harness, Spawns, Instant) {
    let (mut h, s) = window(look);
    h.output(b"\x1b]2;notes\x07$ ");
    act(&mut h, "new_tab");
    feed(&mut h, &s, 0, b"\x1b]2;project\x07");
    act(&mut h, "new_tab");
    feed(&mut h, &s, 1, b"\x1b]2;logs\x07$ tail -f app.log\r\n");
    act(&mut h, "goto_tab:2");
    let t = Instant::now();
    // Each parked pane leaves a fresh shell in its place.
    command(&mut h, &s, 0, "scan --all");
    for i in 1..=4 {
        feed(&mut h, &s, 0, format!("host 10.0.0.{i} up\r\n").as_bytes());
    }
    act(&mut h, "park_pane");
    let second = s.lock().unwrap().len() - 1;
    command(&mut h, &s, second, "make");
    feed(&mut h, &s, second, b"cc -c a.c\r\nld -o a a.o\r\n");
    act(&mut h, "park_pane");
    feed(&mut h, &s, second, b"\x1b]133;D;0\x07");
    let shown = s.lock().unwrap().len() - 1;
    feed(&mut h, &s, shown, b"\x1b]2;project\x07");
    feed(&mut h, &s, shown, SAMPLE.as_bytes());
    let now = t + Duration::from_millis(75_500);
    h.window.set_plugin_status(
        &mut h.host,
        &[
            segment("branch", "main", Tone::Normal),
            segment("sync", "3 behind", Tone::Warning),
        ],
        &[],
        now,
    );
    (h, s, now)
}

/// Renders at `now` (the cards' elapsed times follow the frame's clock).
fn render_at(h: &mut Harness, now: Instant) -> Image {
    h.window.on_wake(&mut h.host, now);
    let mut img = Image::new(1, 1);
    h.window
        .render(&mut h.backend, &mut img, now)
        .expect("soft backend draws");
    img
}

fn pixel(img: &Image, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    [
        img.pixels[i],
        img.pixels[i + 1],
        img.pixels[i + 2],
        img.pixels[i + 3],
    ]
}

/// The lowest and highest alpha in `rect` (`x, y, width, height`).
fn alpha_range(img: &Image, rect: [u32; 4]) -> (u8, u8) {
    let (mut low, mut high) = (255, 0);
    for y in rect[1]..rect[1] + rect[3] {
        for x in rect[0]..rect[0] + rect[2] {
            let a = pixel(img, x, y)[3];
            low = low.min(a);
            high = high.max(a);
        }
    }
    (low, high)
}

// ------------------------------------------------------------------ frames

/// Solid frames stay opaque everywhere, and saying "not glass" to a window
/// that never was glass changes nothing.
#[test]
fn a_solid_window_is_opaque_and_unchanged_by_set_glass_false() {
    let look = Look::golden("crab-crimson", false);
    let (mut h, _s, now) = scene(&look);
    assert!(!h.window.glass());
    let before = render_at(&mut h, now);
    assert_eq!(
        alpha_range(&before, [0, 0, before.width, before.height]),
        (255, 255)
    );
    h.window.set_glass(&mut h.host, false);
    let after = render_at(&mut h, now);
    assert_eq!(before.pixels, after.pixels);
}

/// Under glass the strip, the pane background and the tray let what is
/// behind the window through; text stays fully opaque somewhere in each.
#[test]
fn a_glass_window_is_see_through_with_opaque_text() {
    let look = Look::golden("crab-crimson", true);
    let (mut h, _s, now) = scene(&look);
    assert!(h.window.glass());
    let img = render_at(&mut h, now);
    let layout = h.window.strip_layout();
    let [sx, sy, sw, sh] = layout.strip;
    // The strip's bar away from the tabs: only the tint.
    let (low, high) = alpha_range(&img, [sx, sy, sw, sh]);
    assert!(low < 160, "the bar is a tint, lowest alpha {low}");
    assert_eq!(high, 255, "tab titles are opaque");
    // The pane: its default background at the glass opacity.
    let g = h.window.geometry();
    let cell = g.cell_rect(look.cols - 1, 0);
    let (x, y) = (cell[0] + 1, cell[1] + 1);
    let a = pixel(&img, x, y)[3];
    let want = (crabitty_core::apply::GLASS_OPACITY * 255.0).round() as u8;
    assert!(
        a.abs_diff(want) <= 1,
        "pane background alpha {a}, expected about {want}"
    );
    // The tray: tinted, its text opaque.
    let tray = [0, img.height - 20, img.width, 16];
    let (low, high) = alpha_range(&img, tray);
    assert!(low < 200, "the tray is a tint, lowest alpha {low}");
    assert_eq!(high, 255, "card text is opaque");
}

/// `window.opacity` below 1 is the pane opacity under glass too, and going
/// back to solid restores the frame the window drew before.
#[test]
fn glass_follows_the_opacity_and_returns_to_solid() {
    let look = Look::golden("crab-crimson", false);
    let (mut h, _s, now) = scene(&look);
    let solid = render_at(&mut h, now);
    h.window.set_glass(&mut h.host, true);
    let glass = render_at(&mut h, now);
    assert_ne!(solid.pixels, glass.pixels);
    h.window.set_glass(&mut h.host, false);
    let back = render_at(&mut h, now);
    assert_eq!(solid.pixels, back.pixels);

    let mut look = Look::golden("crab-crimson", true);
    look.cols = 40;
    look.rows = 8;
    let mut c = config(&look);
    c.window.opacity = 0.5;
    let (mut h, _s) = window(&look);
    h.window.config_reloaded(
        &mut h.host,
        crabitty_config::ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    h.output(b"$ ");
    let img = h.render();
    let cell = h.window.geometry().cell_rect(look.cols - 1, look.rows - 1);
    let a = pixel(&img, cell[0] + 1, cell[1] + 1)[3];
    assert!(a.abs_diff(128) <= 1, "pane background alpha {a}");
}

// ----------------------------------------------------------------- goldens

/// The strip with its status items and the tray with two cards, on a
/// dark and a light theme.
#[test]
fn glass_strip_and_tray_goldens() {
    for (theme, name) in [
        ("crab-crimson", "glass_dark"),
        ("coral-reef", "glass_light"),
    ] {
        let (mut h, _s, now) = scene(&Look::golden(theme, true));
        // The strip shows the window's name: a fixed one for the picture.
        assert!(h.window.set_window_name("strip-1"));
        let img = render_at(&mut h, now);
        support::check_golden(&format!("{name}_strip_tray"), &img);
        act(&mut h, "toggle_tray");
        let img = render_at(&mut h, now);
        support::check_golden(&format!("{name}_tray_collapsed"), &img);
    }
}

/// The palette over a glass window, on a dark and a light theme.
#[test]
fn glass_palette_goldens() {
    for (theme, name) in [
        ("crab-crimson", "glass_dark_palette"),
        ("coral-reef", "glass_light_palette"),
    ] {
        let (mut h, _s, now) = scene(&Look::golden(theme, true));
        assert!(h.window.set_window_name("palette-1"));
        act(&mut h, "open_palette");
        let img = render_at(&mut h, now);
        support::check_golden(name, &img);
    }
}

/// OSC 52: "hi" for the clipboard. The window says that a program copied.
const PROGRAM_COPY: &[u8] = b"\x1b]52;c;aGk=\x07";

/// Lets the pane shown copy to the clipboard and draws the frame at `now`,
/// which is also when the toast about it starts.
fn render_with_toast(h: &mut Harness, s: &Spawns, now: Instant) -> Image {
    let shown = s.lock().unwrap().len() - 1;
    s.lock().unwrap()[shown].feed(PROGRAM_COPY);
    let img = render_at(h, now);
    assert_eq!(h.window.toast(), Some("A program copied to the clipboard"));
    img
}

/// A toast over the sample window, in a solid and in a glass window: a
/// pill at the bottom centre of the content, above the tray. On glass it
/// is nearly opaque, so the text under it does not show through.
#[test]
fn toast_goldens() {
    for (glass, name) in [(false, "toast_dark_solid"), (true, "toast_dark_glass")] {
        let (mut h, s, now) = scene(&Look::golden("crab-crimson", glass));
        assert!(h.window.set_window_name("toast-1"));
        let plain = render_at(&mut h, now);
        let img = render_with_toast(&mut h, &s, now);
        let [x, y, w, height] = h.window.toast_rect().expect("the toast is drawn");
        let band = h.window.tray_layout().expect("the tray shows").band;
        assert!(
            y + height < band[1],
            "above the tray: {y} + {height}, {band:?}"
        );
        assert!(img.width - (2 * x + w) <= 1, "centred: {x} + {w}");
        // The middle row of the pill, between its round ends: opaque in a
        // solid window, at least the overlay's alpha in a glass one.
        let (low, _) = alpha_range(&img, [x + height / 2, y + height / 2, w - height, 1]);
        let least = if glass {
            (crabitty_core::chrome::glass::OVERLAY * 255.0).round() as u8
        } else {
            255
        };
        assert!(low >= least, "pill alpha {low}, expected {least} or more");
        // Nothing else in the frame changed.
        for py in 0..img.height {
            for px in 0..img.width {
                if pixel(&img, px, py) != pixel(&plain, px, py) {
                    assert!(
                        px >= x && px < x + w && py >= y && py < y + height,
                        "pixel {px},{py} outside the pill"
                    );
                }
            }
        }
        support::check_golden(name, &img);
    }
}

// ---------------------------------------------------------------- pictures

/// `img` (premultiplied) as a PNG with straight alpha, which is what a PNG
/// holds.
fn straight_png(img: &Image) -> Vec<u8> {
    let mut out = img.clone();
    for p in out.pixels.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    support::encode_png(&out)
}

/// Writes pictures of the sample window and of the palette over it, solid
/// and glass, for a dark and a light theme at scale 1 and 2, as PNG files
/// with straight alpha into the directory named by `GLASS_SHOTS`. The
/// compositor's blur is not part of them: put them over a blurred picture
/// to judge the look. `GLASS_SHOTS_FONT` names a font file to draw the
/// text with (the generated test font draws blocks). Run by hand:
/// `GLASS_SHOTS=/some/dir cargo test --test window_glass -- --ignored`.
#[test]
#[ignore = "writes pictures for review; needs GLASS_SHOTS"]
fn pictures() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("GLASS_SHOTS").expect("GLASS_SHOTS names the output directory"),
    );
    std::fs::create_dir_all(&dir).expect("the output directory can be made");
    let face = std::env::var_os("GLASS_SHOTS_FONT").map_or(Face::Test, |p| Face::File(p.into()));
    let themes: Vec<String> = std::env::var("GLASS_SHOTS_THEMES")
        .unwrap_or_else(|_| "crab-crimson,coral-reef".into())
        .split(',')
        .map(str::to_owned)
        .collect();
    for theme in &themes {
        let theme: &'static str = Box::leak(theme.clone().into_boxed_str());
        for glass in [false, true] {
            for scale in [1.0, 2.0] {
                let look = Look {
                    theme,
                    glass,
                    scale,
                    face: face.clone(),
                    cols: 100,
                    rows: 30,
                };
                let style = if glass { "glass" } else { "solid" };
                let (mut h, _s, now) = scene(&look);
                let save = |what: &str, img: &Image| {
                    let name = format!(
                        "{theme}_{style}_{what}_{}x_{}x{}.png",
                        scale as u32, img.width, img.height
                    );
                    std::fs::write(dir.join(name), straight_png(img))
                        .expect("the picture is written");
                };
                let img = render_at(&mut h, now);
                save("window", &img);
                act(&mut h, "open_palette");
                let img = render_at(&mut h, now);
                save("palette", &img);
                // Toasts: what a program's copy says, then the copy
                // action's own after a drag over part of a line.
                let (mut h, s, now) = scene(&look);
                let img = render_with_toast(&mut h, &s, now);
                save("toast_program", &img);
                let g = h.window.geometry();
                let drag = |h: &mut Harness, kind, col: u16| {
                    let r = g.cell_rect(col, 5);
                    h.window.handle_input(
                        &mut h.host,
                        InputEvent::Mouse(MouseInput {
                            kind,
                            x: f64::from(r[0] + r[2] / 2),
                            y: f64::from(r[1] + r[3] / 2),
                            mods: Modifiers::NONE,
                            clicks: 1,
                        }),
                    );
                };
                drag(&mut h, MouseInputKind::Press(MouseButton::Left), 1);
                drag(&mut h, MouseInputKind::Motion, 28);
                drag(&mut h, MouseInputKind::Release(MouseButton::Left), 28);
                act(&mut h, "copy");
                let img = render_at(&mut h, Instant::now());
                assert_eq!(h.window.toast(), Some("Copied"));
                save("toast_copied", &img);
                // A window too narrow for the text: the pill shrinks and
                // the text is cut.
                let narrow = Look {
                    cols: 26,
                    rows: 10,
                    ..look.clone()
                };
                let (mut h, _s) = window(&narrow);
                h.output(SAMPLE.as_bytes());
                h.input.feed(PROGRAM_COPY);
                let now = Instant::now();
                let img = render_at(&mut h, now);
                assert!(h.window.toast_rect().is_some());
                save("toast_narrow", &img);
            }
        }
    }
}
