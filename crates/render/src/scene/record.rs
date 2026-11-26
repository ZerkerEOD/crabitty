//! The recorded Phase 3 scenes (daily-driver spec section 21, rendering):
//! two panes, a 2×2 split at a divider-drag position, a tab strip with
//! markers and overflow, a drawn caption, the command palette, the search
//! bar with highlights, opacity below 1 over a transparent clear, and a
//! pane drawn from a later column and row.
//!
//! Each scene is built here with the real text stack (`FontSystem` and the
//! generated test fonts) and stored as an encoded frame in
//! `src/soft/recorded/`. `soft::scenes::all()` loads those files, so the
//! soft-backend image goldens (`src/soft/goldens/<name>.png`) and the GL
//! and wgpu comparisons cover them without fonts. The test below fails
//! when a stored frame is not what the renderer produces now;
//! `RENDER_BLESS=1` rewrites the frames (then run the tests again to bless
//! the PNGs, and inspect every changed image before committing).
//!
//! Every scene is 128 × 64 pixels (the GPU harnesses' target size).

use std::time::{Duration, Instant};

use crabitty_text::{Discovery, FontConfig, FontSystem, Hinting, Scale, test_fonts};
use crabitty_vt_core::{Config, Size, Terminal};

use crate::soft::scenes;
use crate::{
    BackendCaps, ChromeIcon, ChromeItem, ChromeText, GridWindow, Highlight, HighlightKind,
    RectKind, RenderOptions, Renderer, Scene, SceneView, Span, SurfaceSize, TextAlign, ViewInput,
    ViewKey, Viewport,
};

const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};

const W: u32 = 128;
const H: u32 = 64;

const ACCENT: [u8; 4] = [0xb3, 0x00, 0x1b, 255];
const DIVIDER: [u8; 4] = [0x55, 0x55, 0x55, 255];
const STRIP: [u8; 4] = [0x20, 0x20, 0x20, 255];
const TAB_ACTIVE: [u8; 4] = [0x38, 0x38, 0x38, 255];
const TEXT: [u8; 4] = [0xed, 0xed, 0xed, 255];
const TEXT_DIM: [u8; 4] = [0xa3, 0xa3, 0xa3, 255];

/// TestMono 7.5 pt at scale 1 (10 ppem), with the fallback faces.
fn fonts() -> FontSystem {
    let config = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 7.5,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let mut fs = FontSystem::new(&config, Scale(1.0), Some(&test_fonts::mono_record()))
        .expect("TestMono loads");
    let files = ["TestFallback-Regular.ttf", "TestColor-COLR.ttf"]
        .iter()
        .map(|f| test_fonts::path(f))
        .collect();
    let mut job = Discovery::spawn_from_files(&config, files);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(r) = job.try_take() {
            fs.install_discovery(r.expect("discovery over test files"));
            break;
        }
        assert!(Instant::now() < end, "discovery timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    fs
}

fn renderer(options: RenderOptions) -> Renderer {
    Renderer::new(
        fonts(),
        options,
        SurfaceSize {
            width: W,
            height: H,
            scale: Scale(1.0),
        },
    )
}

fn view(focused: bool) -> ViewInput<'static> {
    ViewInput {
        scroll_back: 0,
        selection: &[],
        preedit: None,
        banner: None,
        focused,
        cursor_blink_on: true,
        highlights: &[],
    }
}

fn vp(x: u32, y: u32, w: u32, h: u32) -> Viewport {
    Viewport {
        rect: [x, y, w, h],
        padding: 1,
    }
}

/// A pane: a terminal sized to `viewport` showing `bytes`.
struct Pane {
    key: ViewKey,
    viewport: Viewport,
    term: Terminal,
    focused: bool,
    dim: f32,
    window: Option<GridWindow>,
}

impl Pane {
    fn new(r: &Renderer, key: u64, viewport: Viewport, bytes: &[u8]) -> Self {
        let g = crate::GridGeometry::compute_in(r.geometry().surface, viewport, &r.metrics());
        Self::sized(key, viewport, g.grid, bytes)
    }

    /// A pane whose terminal has `size`, whatever fits its viewport.
    fn sized(key: u64, viewport: Viewport, size: Size, bytes: &[u8]) -> Self {
        let mut term = Terminal::new(Config {
            size,
            ..Config::default()
        });
        term.advance(bytes);
        Self {
            key: ViewKey(key),
            viewport,
            term,
            focused: false,
            dim: 0.0,
            window: None,
        }
    }

    fn scene_view(&self) -> SceneView {
        SceneView {
            key: self.key,
            viewport: self.viewport,
            dim: self.dim,
            window: self.window,
        }
    }
}

fn solid(rect: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect,
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn text(s: &str, rect: [f32; 4], color: [u8; 4], align: TextAlign) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text: s.into(),
        rect,
        color,
        align,
        bold: false,
    })
}

fn icon(icon: ChromeIcon, rect: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Icon { icon, rect, color }
}

/// Captures every pane (with `highlights` for the focused one) and encodes
/// the frame.
fn record(
    r: &mut Renderer,
    panes: &mut [Pane],
    highlights: &[Highlight],
    selection: &[Span],
    chrome: &[ChromeItem],
    overlay: &[ChromeItem],
) -> Vec<u8> {
    record_with(r, panes, highlights, selection, chrome, overlay, false)
}

fn record_with(
    r: &mut Renderer,
    panes: &mut [Pane],
    highlights: &[Highlight],
    selection: &[Span],
    chrome: &[ChromeItem],
    overlay: &[ChromeItem],
    clear_outside_views: bool,
) -> Vec<u8> {
    let now = Instant::now();
    for p in panes.iter_mut() {
        let v = ViewInput {
            highlights: if p.focused { highlights } else { &[] },
            selection: if p.focused { selection } else { &[] },
            ..view(p.focused)
        };
        r.capture_view(p.key, &mut p.term, &v, p.viewport, now);
    }
    let views: Vec<SceneView> = panes.iter().map(Pane::scene_view).collect();
    let prepared = r.prepare_scene(
        CAPS,
        &Scene {
            views: &views,
            chrome,
            overlay,
            clear_outside_views,
        },
    );
    scenes::encode_frame(&prepared.frame())
}

fn two_panes() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut left = Pane::new(
        &r,
        1,
        vp(0, 0, 63, H),
        b"$ ls\r\n\x1b[1;34msrc\x1b[0m \x1b[32mok\x1b[0m\r\n$ ",
    );
    left.focused = true;
    let right = Pane::new(
        &r,
        2,
        vp(64, 0, 64, H),
        "\x1b[44m top \x1b[0m\r\n\u{3b1}\u{3b2} \u{4e2d}->x\r\n\x1b[3;1H".as_bytes(),
    );
    let mut panes = [left, right];
    let chrome = [solid([63.0, 0.0, 1.0, H as f32], DIVIDER)];
    record(&mut r, &mut panes, &[], &[], &chrome, &[])
}

fn split_2x2() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    // The vertical divider dragged left of centre; each column split at a
    // different height.
    let mut panes = [
        Pane::new(&r, 1, vp(0, 0, 50, 30), b"\x1b[31mone\x1b[0m"),
        Pane::new(&r, 2, vp(0, 31, 50, 33), b"\x1b[42mtwo\x1b[0m\r\n2"),
        Pane::new(&r, 3, vp(51, 0, 77, 40), b"three\r\n\x1b[7m3\x1b[0m\r\n$ "),
        Pane::new(&r, 4, vp(51, 41, 77, 23), b"\x1b[33mfour\x1b[0m"),
    ];
    panes[2].focused = true;
    for i in [0, 1, 3] {
        panes[i].dim = 0.3;
    }
    let chrome = [
        solid([50.0, 0.0, 1.0, H as f32], DIVIDER),
        solid([0.0, 30.0, 50.0, 1.0], DIVIDER),
        solid([51.0, 40.0, 77.0, 1.0], DIVIDER),
        // Focused-pane border in the accent colour.
        ChromeItem::Rect {
            rect: [51.0, 0.0, 77.0, 40.0],
            color: ACCENT,
            kind: RectKind::Hollow,
            border: 1.0,
        },
    ];
    record(&mut r, &mut panes, &[], &[], &chrome, &[])
}

/// One tab of the strip: background, title, markers.
fn tab(
    items: &mut Vec<ChromeItem>,
    x: f32,
    w: f32,
    title: &str,
    active: bool,
    marker: Option<ChromeIcon>,
) {
    let h = 16.0;
    if active {
        items.push(solid([x, 0.0, w, h], TAB_ACTIVE));
        items.push(solid([x, h - 2.0, w, 2.0], ACCENT));
    }
    let marker_w = if marker.is_some() || active { 9.0 } else { 0.0 };
    let color = if active { TEXT } else { TEXT_DIM };
    items.push(text(
        title,
        [x + 2.0, 0.0, w - 4.0 - marker_w, h],
        color,
        TextAlign::Start,
    ));
    if let Some(m) = marker {
        items.push(icon(
            m,
            [x + w - 10.0, 4.0, 7.0, 7.0],
            [0xe5, 0x24, 0x3b, 255],
        ));
    } else if active {
        items.push(icon(ChromeIcon::Close, [x + w - 9.0, 5.0, 6.0, 6.0], TEXT));
    }
}

fn tab_strip() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(&r, 1, vp(0, 16, W, 48), b"$ vim main.rs\r\n$ ");
    pane.focused = true;
    let mut chrome = vec![solid([0.0, 0.0, W as f32, 16.0], STRIP)];
    // Five tabs at the minimum width do not fit: titles are ellipsised and
    // the overflow chevron is shown.
    tab(&mut chrome, 0.0, 30.0, "bash", true, None);
    tab(
        &mut chrome,
        30.0,
        26.0,
        "vim main.rs",
        false,
        Some(ChromeIcon::Bell),
    );
    tab(
        &mut chrome,
        56.0,
        26.0,
        "htop",
        false,
        Some(ChromeIcon::Activity),
    );
    tab(&mut chrome, 82.0, 22.0, "ssh host", false, None);
    chrome.push(icon(ChromeIcon::Add, [106.0, 4.0, 8.0, 8.0], TEXT));
    chrome.push(icon(ChromeIcon::ChevronDown, [118.0, 4.0, 8.0, 8.0], TEXT));
    record(&mut r, &mut [pane], &[], &[], &chrome, &[])
}

fn caption() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(&r, 1, vp(0, 20, W, 44), b"$ ");
    pane.focused = false;
    // An unfocused window: caption text at 60% alpha.
    let faded = [TEXT[0], TEXT[1], TEXT[2], 153];
    let mut chrome = vec![
        solid([0.0, 0.0, W as f32, 20.0], STRIP),
        solid([0.0, 0.0, 50.0, 20.0], TAB_ACTIVE),
        solid([0.0, 18.0, 50.0, 2.0], ACCENT),
        text("~/src", [3.0, 0.0, 40.0, 20.0], faded, TextAlign::Start),
        icon(ChromeIcon::Add, [54.0, 6.0, 8.0, 8.0], faded),
    ];
    // Minimise, maximise (hovered), close (pressed: the platform red).
    chrome.push(icon(ChromeIcon::Minimize, [72.0, 6.0, 8.0, 8.0], TEXT));
    chrome.push(solid([86.0, 0.0, 21.0, 20.0], [0x40, 0x40, 0x40, 255]));
    chrome.push(icon(ChromeIcon::Maximize, [92.0, 6.0, 8.0, 8.0], TEXT));
    chrome.push(solid([107.0, 0.0, 21.0, 20.0], [0xc4, 0x2b, 0x1c, 255]));
    chrome.push(icon(
        ChromeIcon::Close,
        [113.0, 6.0, 8.0, 8.0],
        [255, 255, 255, 255],
    ));
    record(&mut r, &mut [pane], &[], &[], &chrome, &[])
}

fn palette() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(
        &r,
        1,
        vp(0, 0, W, H),
        b"$ cargo build\r\n\x1b[32m   Compiling\x1b[0m x\r\n$ ",
    );
    pane.focused = true;
    let row = |items: &mut Vec<ChromeItem>, y: f32, title: &str, chord: &str, selected| {
        if selected {
            items.push(solid([15.0, y, 98.0, 11.0], ACCENT));
        }
        items.push(text(title, [18.0, y, 62.0, 11.0], TEXT, TextAlign::Start));
        items.push(text(chord, [78.0, y, 33.0, 11.0], TEXT_DIM, TextAlign::End));
    };
    let mut overlay = vec![
        solid([14.0, 4.0, 100.0, 50.0], [0x18, 0x18, 0x18, 245]),
        ChromeItem::Rect {
            rect: [14.0, 4.0, 100.0, 50.0],
            color: [0x55, 0x55, 0x55, 255],
            kind: RectKind::Hollow,
            border: 1.0,
        },
        icon(ChromeIcon::Search, [18.0, 7.0, 8.0, 8.0], TEXT_DIM),
        text("spl", [29.0, 5.0, 80.0, 12.0], TEXT, TextAlign::Start),
        solid([15.0, 17.0, 98.0, 1.0], [0x55, 0x55, 0x55, 255]),
    ];
    row(&mut overlay, 19.0, "Split right", "C-S-d", true);
    row(&mut overlay, 30.0, "Split down", "C-S-e", false);
    row(&mut overlay, 41.0, "Split pane with profile", "", false);
    record(&mut r, &mut [pane], &[], &[], &[], &overlay)
}

fn search_bar() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(
        &r,
        1,
        vp(0, 0, W, H),
        b"\r\nerror: one\r\nok error x\r\nan error\x1b[?25l",
    );
    pane.focused = true;
    let hl = |row, start, end, kind| Highlight {
        span: Span { row, start, end },
        kind,
    };
    let highlights = [
        hl(1, 0, 5, HighlightKind::SearchMatch),
        hl(2, 3, 8, HighlightKind::SearchMatch),
        hl(2, 3, 8, HighlightKind::SearchCurrent),
        hl(3, 3, 8, HighlightKind::SearchMatch),
        hl(3, 0, 2, HighlightKind::LinkHover),
    ];
    let selection = [Span {
        row: 3,
        start: 5,
        end: 8,
    }];
    let overlay = [
        solid([58.0, 1.0, 69.0, 12.0], [0x28, 0x28, 0x28, 255]),
        icon(ChromeIcon::Search, [60.0, 3.0, 8.0, 8.0], TEXT_DIM),
        text("error", [70.0, 1.0, 32.0, 12.0], TEXT, TextAlign::Start),
        text("2/3", [100.0, 1.0, 18.0, 12.0], TEXT_DIM, TextAlign::End),
        icon(ChromeIcon::Close, [118.0, 4.0, 6.0, 6.0], TEXT),
    ];
    record(&mut r, &mut [pane], &highlights, &selection, &[], &overlay)
}

fn opacity() -> Vec<u8> {
    let mut r = renderer(RenderOptions {
        opacity: 0.8,
        ..RenderOptions::default()
    });
    let mut left = Pane::new(&r, 1, vp(0, 14, 63, 50), b"\x1b[41m red \x1b[0m bg\r\n$ ");
    left.focused = true;
    // The right pane changed its default background (OSC 11): the clear is
    // transparent and each pane draws its own translucent background.
    let right = Pane::new(
        &r,
        2,
        vp(64, 14, 64, 50),
        b"\x1b]11;rgb:20/30/50\x07text\r\n\x1b[42mgreen\x1b[0m",
    );
    let chrome = [
        // A translucent strip (backdrop showing through) and the divider.
        solid([0.0, 0.0, W as f32, 14.0], [0x10, 0x10, 0x10, 96]),
        text("tab", [2.0, 0.0, 30.0, 14.0], TEXT, TextAlign::Start),
        solid([63.0, 14.0, 1.0, 50.0], DIVIDER),
    ];
    record(&mut r, &mut [left, right], &[], &[], &chrome, &[])
}

/// A transparent strip over a system backdrop (Windows Mica; spec 4.3,
/// 16): the strip area is cleared fully transparent, the panes keep the
/// window opacity, tabs and text are drawn as usual.
fn transparent_strip() -> Vec<u8> {
    let mut r = renderer(RenderOptions {
        opacity: 0.8,
        ..RenderOptions::default()
    });
    let mut left = Pane::new(&r, 1, vp(0, 14, 63, 50), b"$ ls\r\nsrc ok\r\n$ ");
    left.focused = true;
    let right = Pane::new(&r, 2, vp(64, 14, 64, 50), b"text");
    let chrome = [
        // No bar: the selected tab, its accent and text, then the divider.
        solid([0.0, 0.0, 40.0, 14.0], [0x18, 0x18, 0x18, 255]),
        solid([0.0, 0.0, 40.0, 2.0], ACCENT),
        text("tab", [2.0, 0.0, 30.0, 14.0], TEXT, TextAlign::Start),
        icon(ChromeIcon::Add, [44.0, 2.0, 10.0, 10.0], TEXT),
        solid([63.0, 14.0, 1.0, 50.0], DIVIDER),
    ];
    record_with(&mut r, &mut [left, right], &[], &[], &chrome, &[], true)
}

/// The indicator's fixed colours (core `chrome::INDICATOR_*`).
const INDICATOR_BG: [u8; 4] = [0xc4, 0x2b, 0x1c, 255];
const INDICATOR_FG: [u8; 4] = [0xff, 0xff, 0xff, 255];

/// Plugin status segments and the high-risk indicator in the strip
/// (plugins spec 6.6, 7.2): a tab, a divider, a hovered segment with a
/// warning tone, a plain one, then the indicator's red label with the eye
/// and a bold name, drawn last.
fn status_strip() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(&r, 1, vp(0, 16, W, 48), b"$ make\r\n$ ");
    pane.focused = true;
    let mut chrome = vec![solid([0.0, 0.0, W as f32, 16.0], STRIP)];
    tab(&mut chrome, 0.0, 26.0, "sh", true, None);
    chrome.push(solid([30.0, 4.0, 1.0, 8.0], DIVIDER));
    chrome.push(solid([30.0, 0.0, 30.0, 16.0], [0x40, 0x40, 0x40, 255]));
    chrome.push(text(
        "3 fail",
        [32.0, 0.0, 27.0, 16.0],
        [0xcd, 0xcd, 0x00, 255],
        TextAlign::Start,
    ));
    chrome.push(text(
        "rec",
        [62.0, 0.0, 20.0, 16.0],
        TEXT_DIM,
        TextAlign::Start,
    ));
    chrome.push(solid([84.0, 2.0, 44.0, 12.0], INDICATOR_BG));
    chrome.push(icon(ChromeIcon::Eye, [86.0, 4.0, 8.0, 8.0], INDICATOR_FG));
    chrome.push(ChromeItem::Text(ChromeText {
        text: "Audit".into(),
        rect: [96.0, 2.0, 31.0, 12.0],
        color: INDICATOR_FG,
        align: TextAlign::Start,
        bold: true,
    }));
    record(&mut r, &mut [pane], &[], &[], &chrome, &[])
}

/// The indicator floating top right over a window without a strip, last
/// in the overlay layer (over the palette's corner).
fn indicator_floating() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let mut pane = Pane::new(&r, 1, vp(0, 0, W, H), b"$ cat secrets.txt\r\nhunter2\r\n$ ");
    pane.focused = true;
    let overlay = [
        solid([60.0, 4.0, 64.0, 30.0], [0x18, 0x18, 0x18, 245]),
        solid([74.0, 2.0, 52.0, 14.0], INDICATOR_BG),
        icon(ChromeIcon::Eye, [76.0, 5.0, 8.0, 8.0], INDICATOR_FG),
        ChromeItem::Text(ChromeText {
            text: "2 plug".into(),
            rect: [86.0, 2.0, 39.0, 14.0],
            color: INDICATOR_FG,
            align: TextAlign::Start,
            bold: true,
        }),
    ];
    record(&mut r, &mut [pane], &[], &[], &[], &overlay)
}

/// A window smaller than what it shows: the left pane has 14 columns and 6
/// rows and is drawn from its column 3 and row 1, 8 columns and 3 rows of
/// it. The coloured run, the wide character at column 2 and the underlines
/// are cut at the first column drawn; the pane on the right is drawn
/// whole. Lines on the left and top edges mark where more lies.
fn view_part() -> Vec<u8> {
    let mut r = renderer(RenderOptions::default());
    let m = r.metrics();
    let (cw, ch) = (u32::from(m.cell_width), u32::from(m.cell_height));
    let part = GridWindow {
        col: 3,
        row: 1,
        cols: 8,
        rows: 3,
    };
    let (w, h) = (u32::from(part.cols) * cw, u32::from(part.rows) * ch);
    let mut left = Pane::sized(
        1,
        Viewport {
            rect: [2, 2, w, h],
            padding: 0,
        },
        Size::new(14, 6),
        "0123456789abcd\r\n\
         ab\x1b[44mcdefgh\x1b[0mijklmn\r\n\
         xy\u{4e2d}\u{4e2d}\x1b[4munder\x1b[0m li\r\n\
         \x1b[4:3mcurly line\x1b[0m $\r\n\
         below\r\n\
         last\x1b[4;10H"
            .as_bytes(),
    );
    left.focused = true;
    left.window = Some(part);
    let x = 2 + w + 1;
    let right = Pane::new(&r, 2, vp(x, 2, W - x, H - 2), b"\x1b[32mwhole\x1b[0m\r\n$ ");
    let chrome = [
        solid([2.0 + w as f32, 2.0, 1.0, (H - 2) as f32], DIVIDER),
        solid([2.0, 2.0 + h as f32, w as f32, 1.0], DIVIDER),
        solid([0.0, 0.0, 2.0, H as f32], ACCENT),
        solid([0.0, 0.0, W as f32, 2.0], ACCENT),
    ];
    record(&mut r, &mut [left, right], &[], &[], &chrome, &[])
}

#[test]
fn recorded_frames_are_current() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/soft/recorded");
    let bless = std::env::var_os("RENDER_BLESS").is_some();
    type Build = fn() -> Vec<u8>;
    let built: [(&str, Build); 11] = [
        ("two_panes", two_panes),
        ("split_2x2", split_2x2),
        ("tab_strip", tab_strip),
        ("caption", caption),
        ("palette", palette),
        ("search_bar", search_bar),
        ("opacity", opacity),
        ("transparent_strip", transparent_strip),
        ("status_strip", status_strip),
        ("indicator_floating", indicator_floating),
        ("view_part", view_part),
    ];
    assert_eq!(built.map(|(n, _)| n), scenes::RECORDED);
    let mut stale = Vec::new();
    for (name, build) in built {
        let bytes = build();
        let frame = scenes::decode_frame(&bytes).expect("encoded frames decode");
        assert_eq!(frame.size, [W, H], "{name}");
        frame.with(|f| assert_eq!(scenes::encode_frame(f), bytes, "{name} round trip"));
        let path = dir.join(format!("{name}.frame"));
        if bless {
            std::fs::write(&path, &bytes).unwrap();
        } else if std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "recorded frames differ (RENDER_BLESS=1 regenerates): {stale:?}"
    );
}
