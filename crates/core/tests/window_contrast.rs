//! The minimum contrast (`colors.minimum_contrast`) through a window and
//! the soft backend: text a program draws too close to its background is
//! drawn lighter, a reload with another value changes the next frame, and
//! a golden of dark colours on the default theme. Ignored and run by
//! hand: pictures of the same lines with the setting on and off.

mod support;

use std::time::Instant;

use crabitty_config::ReloadEvent;
use crabitty_core::render::{GridGeometry, Image, Renderer, SurfaceSize};
use crabitty_core::{Pane, TerminalWindow};
use crabitty_text::{FaceRecord, FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::{Size, Terminal};
use support::{Harness, RecordingHost, Sink, TestWaker};

/// The family name the window's font goes by, whichever file it is.
const FAMILY: &str = "TestMono";

/// The default configuration (the default theme, the default minimum
/// contrast) with the test font, or with `minimum` as the minimum contrast.
fn config(minimum: Option<f32>) -> crabitty_config::Config {
    let mut c = crabitty_config::Config::default();
    c.font.family = vec![FAMILY.into()];
    c.font.size = 12.0;
    c.font.hinting = crabitty_config::model::Hinting::None;
    c.font.ligatures = false;
    c.cursor.blink = false;
    if let Some(m) = minimum {
        c.colors.minimum_contrast = m;
    }
    c
}

fn render(h: &mut Harness) -> Image {
    let mut img = Image::new(1, 1);
    h.window
        .render(&mut h.backend, &mut img, Instant::now())
        .expect("soft backend draws");
    img
}

fn pixel(img: &Image, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * img.width + x) * 4) as usize;
    [img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]]
}

/// Every colour in the cell at `col`, `row`.
fn cell_colours(h: &Harness, img: &Image, col: u16, row: u16) -> Vec<[u8; 3]> {
    let r = h.window.geometry().cell_rect(col, row);
    let mut seen = Vec::new();
    for y in r[1]..r[1] + r[3] {
        for x in r[0]..r[0] + r[2] {
            let p = pixel(img, x, y);
            if !seen.contains(&p) {
                seen.push(p);
            }
        }
    }
    seen
}

fn reload(h: &mut Harness, c: crabitty_config::Config) {
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
}

const BLACK: [u8; 3] = [0, 0, 0];
/// Colour 17 of the 256-colour table.
const DARK_BLUE: [u8; 3] = [0, 0, 0x5f];
/// The same drawn at a minimum contrast of 3 on black.
const LIFTED_BLUE: [u8; 3] = [0x53, 0x53, 0x93];

#[test]
fn a_reload_with_a_new_value_changes_the_next_frame() {
    // The default is in force without a setting.
    let h = Harness::with_config(12, 2, config(None));
    assert_eq!(
        h.window.config().colors.minimum_contrast,
        crabitty_config::model::DEFAULT_MINIMUM_CONTRAST
    );
    // At 3. A full block is a shape that keeps its colour; the letter
    // beside it is text.
    let mut h = Harness::with_config(12, 2, config(Some(3.0)));
    h.output("\x1b[?25l\x1b[38;5;17m\u{2588}M".as_bytes());
    let img = render(&mut h);
    assert_eq!(cell_colours(&h, &img, 0, 0), [DARK_BLUE]);
    let text = cell_colours(&h, &img, 1, 0);
    assert!(text.contains(&LIFTED_BLUE), "{text:?}");
    assert!(!text.contains(&DARK_BLUE), "{text:?}");
    assert!(text.contains(&BLACK), "{text:?}");

    // Off: as the program asked.
    reload(&mut h, config(Some(1.0)));
    let img = render(&mut h);
    assert_eq!(cell_colours(&h, &img, 0, 0), [DARK_BLUE]);
    let text = cell_colours(&h, &img, 1, 0);
    assert!(text.contains(&DARK_BLUE), "{text:?}");
    assert!(!text.contains(&LIFTED_BLUE), "{text:?}");

    // Higher: lighter than at 3.
    reload(&mut h, config(Some(7.0)));
    let img = render(&mut h);
    assert_eq!(cell_colours(&h, &img, 0, 0), [DARK_BLUE]);
    let text = cell_colours(&h, &img, 1, 0);
    assert!(
        !text.contains(&DARK_BLUE) && !text.contains(&LIFTED_BLUE),
        "{text:?}"
    );
    let lightest = text.iter().map(|p| p[1]).max().unwrap_or(0);
    assert!(lightest > LIFTED_BLUE[1], "{text:?}");

    // And back to 3.
    reload(&mut h, config(Some(3.0)));
    let img = render(&mut h);
    assert!(cell_colours(&h, &img, 1, 0).contains(&LIFTED_BLUE));
}

/// Colours 16, 17 and 18 of the 256-colour table on the default black
/// background, the same three behind text, faint text, shapes that keep
/// their colour, and text that needs no change.
const SCENE: &str = concat!(
    "\x1b[?25l",
    "\x1b[38;5;16mcolour 16 black\x1b[0m  \x1b[38;5;17mcolour 17\x1b[0m  ",
    "\x1b[38;5;18mcolour 18\x1b[0m\r\n",
    "\x1b[4;38;5;17munderlined 17\x1b[0m  \x1b[4;58;5;18;38;5;17mits own line colour\x1b[0m\r\n",
    "\x1b[2mfaint text\x1b[0m  \x1b[2;38;5;244mfaint grey\x1b[0m  ",
    "\x1b[2;38;5;18mfaint colour 18\x1b[0m\r\n",
    "\x1b[38;5;18m\u{250c}\u{2500}\u{2500}\u{2510} \u{2588}\u{2593}\u{2592}\u{2591} ",
    "\u{2580}\u{2584} shapes keep 18\x1b[0m\r\n",
    "\x1b[48;5;17m on colour 17 \x1b[0m \x1b[30;48;5;18m black on 18 \x1b[0m ",
    "\x1b[8;38;5;17mhidden\x1b[0m\r\n",
    "plain  \x1b[31mred\x1b[0m  \x1b[34mblue\x1b[0m  \x1b[90mcolour 8\x1b[0m  ",
    "\x1b[30mcolour 0\x1b[0m",
);

const SCENE_SIZE: (u16, u16) = (48, 6);

/// A window showing [`SCENE`] with the default theme.
fn scene(minimum: Option<f32>, fonts: FontSystem, scale: f32) -> Harness {
    let config = config(minimum);
    let size = Size::new(SCENE_SIZE.0, SCENE_SIZE.1);
    let engine = crabitty_core::apply::engine_config(&config, size);
    let sink = std::sync::Arc::new(Sink::default());
    let waker = std::sync::Arc::new(TestWaker::default());
    let (pane, input) = Pane::from_source(Terminal::new(engine), sink.clone(), waker.clone());
    let scale = Scale(scale);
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
    let mut h = Harness {
        window,
        input,
        sink,
        waker,
        host: RecordingHost::default(),
        backend: crabitty_core::render::SoftBackend::new(),
    };
    h.output(SCENE.as_bytes());
    h
}

/// Whether the cells `cols` of `row` are drawn the same in both images.
fn same_cells(h: &Harness, a: &Image, b: &Image, row: u16, cols: std::ops::Range<u16>) -> bool {
    cols.into_iter().all(|col| {
        let r = h.window.geometry().cell_rect(col, row);
        (r[1]..r[1] + r[3]).all(|y| (r[0]..r[0] + r[2]).all(|x| pixel(a, x, y) == pixel(b, x, y)))
    })
}

#[test]
fn dark_colours_on_the_default_theme_golden() {
    let mut h = scene(Some(3.0), support::fonts(), 1.0);
    let img = render(&mut h);
    // What the setting changes at 3, against the same frame with it off.
    let mut off = scene(Some(1.0), support::fonts(), 1.0);
    let plain = render(&mut off);
    assert_eq!((img.width, img.height), (plain.width, plain.height));
    let same = |row, cols| same_cells(&h, &img, &plain, row, cols);
    // Each of the three dark colours is drawn lighter.
    assert!(!same(0, 0..15) && !same(0, 17..26) && !same(0, 28..37));
    // Faint text that still reads stays; the two that do not are lifted.
    assert!(same(2, 0..10) && !same(2, 12..22) && !same(2, 24..39));
    // The shapes keep the colour asked for, the words after them do not.
    assert!(same(3, 0..12) && !same(3, 13..27));
    // Light text on a dark blue cell stays, black on it does not, and
    // hidden text stays hidden.
    assert!(same(4, 0..14) && !same(4, 15..28) && same(4, 29..35));
    let hidden = cell_colours(&h, &img, 30, 4);
    assert_eq!(hidden, [BLACK]);
    // Text that reads well is untouched, colour 8 of the theme included;
    // colour 0 on the black background is lifted.
    assert!(same(5, 0..26) && !same(5, 28..36));
    support::check_golden("contrast_dark_colours", &img);
}

/// Writes the scene as PNG files into the directory named by
/// `CONTRAST_SHOTS`: with the default minimum contrast and with it off,
/// at scale 1 and 2. `CONTRAST_SHOTS_FONT` names a font file to draw the
/// text with (the generated test font draws blocks). Run by hand:
/// `CONTRAST_SHOTS=/some/dir cargo test --test window_contrast -- --ignored`.
#[test]
#[ignore = "writes pictures for review; needs CONTRAST_SHOTS"]
fn pictures() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("CONTRAST_SHOTS").expect("CONTRAST_SHOTS names the output directory"),
    );
    std::fs::create_dir_all(&dir).expect("the output directory can be made");
    let file = std::env::var_os("CONTRAST_SHOTS_FONT").map(std::path::PathBuf::from);
    for scale in [1.0, 2.0] {
        for (minimum, name) in [(Some(3.0), "at-3"), (Some(1.0), "at-1"), (None, "default")] {
            let font = FontConfig {
                families: vec![FAMILY.into()],
                size_pt: 12.0,
                hinting: Hinting::None,
                ligatures: false,
                ..FontConfig::default()
            };
            let record = match &file {
                None => crabitty_text::test_fonts::mono_record(),
                Some(path) => FaceRecord::from_path(path, 0, FAMILY).expect("the font file exists"),
            };
            let fonts =
                FontSystem::new(&font, Scale(scale), Some(&record)).expect("the font loads");
            let mut h = scene(minimum, fonts, scale);
            let img = render(&mut h);
            let name = format!(
                "contrast_{name}_{}x_{}x{}.png",
                scale as u32, img.width, img.height
            );
            std::fs::write(dir.join(name), support::encode_png(&img))
                .expect("the picture is written");
        }
    }
}
