//! Tests against the generated test fonts in `testdata/fonts` (spec 13.1,
//! 13.2). No system font is used, so these run unchanged on Windows CI.

use std::path::PathBuf;
use std::time::Duration;

use crate::builtin::is_builtin;
use crate::{
    CellMetrics, Discovery, FaceId, FaceRecord, FaceStyle, FontConfig, FontSystem, GlyphFlags,
    GlyphFormat, GlyphKey, Hinting, RasterizedGlyph, Scale, ShapeCluster, ShapeRow, ShapedGlyph,
};

fn font(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/fonts")
        .join(name)
}

fn mono_record() -> FaceRecord {
    FaceRecord::from_path(font("TestMono-Regular.ttf"), 0, "TestMono").unwrap()
}

fn config() -> FontConfig {
    FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    }
}

fn system_with(config: &FontConfig, scale: f32) -> FontSystem {
    FontSystem::new(config, Scale(scale), Some(&mono_record())).unwrap()
}

/// TestMono at 12 pt and scale 1: 16 ppem, cell 10 x 16.
fn system() -> FontSystem {
    system_with(&config(), 1.0)
}

/// Runs discovery over test font files and installs it.
fn install(fs: &mut FontSystem, config: &FontConfig, files: &[&str]) -> bool {
    let mut job = Discovery::spawn_from_files(config, files.iter().map(|f| font(f)).collect());
    for _ in 0..500 {
        if let Some(result) = job.try_take() {
            return fs.install_discovery(result.unwrap());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("discovery did not finish");
}

fn clusters(text: &str) -> Vec<ShapeCluster<'_>> {
    text.char_indices()
        .map(|(i, c)| ShapeCluster {
            col: i as u16,
            width: 1,
            text: &text[i..i + c.len_utf8()],
            style: FaceStyle::Regular,
        })
        .collect()
}

fn shape(fs: &mut FontSystem, clusters: &[ShapeCluster<'_>], breaks: &[u16]) -> Vec<ShapedGlyph> {
    shape_cols(fs, clusters, breaks, 80)
}

fn shape_cols(
    fs: &mut FontSystem,
    clusters: &[ShapeCluster<'_>],
    breaks: &[u16],
    cols: u16,
) -> Vec<ShapedGlyph> {
    let mut out = Vec::new();
    fs.shape_row(
        &ShapeRow {
            clusters,
            breaks,
            cols,
        },
        &mut out,
    );
    out
}

/// Glyph id of an ASCII character in TestMono (see `tests/gen_fonts.rs`).
fn mono_gid(c: u8) -> u32 {
    u32::from(c - 0x21) + 2
}
const MONO_ARROW: u32 = 97;
const MONO_BOX_H: u32 = 98;
const MONO_ACUTE: u32 = 96;

// ---------------------------------------------------------------- metrics

#[test]
fn cell_metrics_at_fractional_scales() {
    // Font: upem 1000, ascent 800, descent 200, gap 0, advance 600,
    // underline -100/50, strikeout 300/50. Each value rounds independently.
    let expect = [
        (1.0, (10, 16, 13, 15, 1, 8, 1, 1024)),
        (1.25, (12, 20, 16, 18, 1, 10, 1, 1280)),
        (1.5, (14, 24, 19, 21, 1, 12, 1, 1536)),
        (2.0, (19, 32, 26, 29, 2, 16, 2, 2048)),
    ];
    for (scale, (w, h, base, ut, uth, st, sth, ppem)) in expect {
        let m = system_with(&config(), scale).metrics();
        assert_eq!(
            m,
            CellMetrics {
                cell_width: w,
                cell_height: h,
                baseline: base,
                underline_top: ut,
                underline_thickness: uth,
                strikeout_top: st,
                strikeout_thickness: sth,
                ppem_x64: ppem,
            },
            "scale {scale}"
        );
    }
}

#[test]
fn set_scale_and_set_config_bump_the_generation() {
    let mut fs = system();
    let g = fs.generation();
    assert_eq!(fs.set_scale(Scale(1.0)), fs.metrics());
    assert_eq!(fs.generation(), g, "same scale: no change");
    let m = fs.set_scale(Scale(1.25));
    assert_eq!(m.cell_width, 12);
    assert_eq!(fs.generation(), g + 1);

    let mut bigger = config();
    bigger.size_pt = 24.0;
    let m = fs.set_config(&bigger).unwrap();
    assert_eq!(m.ppem_x64, 2560, "24 pt x 96/72 x 1.25 = 40 ppem");
    assert_eq!(fs.generation(), g + 2);
    fs.set_config(&bigger).unwrap();
    assert_eq!(fs.generation(), g + 2, "same config: no change");
}

#[test]
fn startup_record_is_used_and_reported() {
    let fs = system();
    assert_eq!(fs.faces().regular.as_ref(), Some(&mono_record()));
    assert!(fs.faces().bold.is_none());
    assert!(fs.generation() > 0);
}

#[test]
fn face_record_staleness() {
    let mut record = mono_record();
    assert!(record.is_current());
    record.len += 1;
    assert!(!record.is_current());
    let mut record = mono_record();
    record.mtime_ns -= 1;
    assert!(!record.is_current());
    assert!(FaceRecord::from_path(font("no-such-font.ttf"), 0, "").is_err());
}

#[test]
fn a_broken_record_file_is_an_error_not_a_panic() {
    let dir = std::env::temp_dir().join(format!("text-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("not-a-font.ttf");
    std::fs::write(&path, b"definitely not a font").unwrap();
    let face = crate::loaded::Face::open(&path, 0);
    assert!(matches!(face, Err(crate::TextError::InvalidFont { .. })));
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------- shaping

#[test]
fn ligature_spans_two_cells() {
    let mut fs = system();
    let out = shape(&mut fs, &clusters("a->b"), &[]);
    let got: Vec<_> = out.iter().map(|g| (g.col, g.cells, g.key.glyph)).collect();
    assert_eq!(
        got,
        vec![
            (0, 1, mono_gid(b'a')),
            (1, 2, MONO_ARROW),
            (3, 1, mono_gid(b'b'))
        ]
    );
    assert!(out.iter().all(|g| g.key.face == FaceId::PRIMARY));
    assert!(out.iter().all(|g| g.offset_x64 == (0, 0)), "{out:?}");
}

#[test]
fn ligatures_off_disables_liga() {
    let mut cfg = config();
    cfg.ligatures = false;
    let mut fs = system_with(&cfg, 1.0);
    let out = shape(&mut fs, &clusters("->"), &[]);
    let got: Vec<_> = out.iter().map(|g| (g.col, g.cells, g.key.glyph)).collect();
    assert_eq!(got, vec![(0, 1, mono_gid(b'-')), (1, 1, mono_gid(b'>'))]);

    // And a feature list can do the same per feature.
    let mut cfg = config();
    cfg.features = vec![crate::FontFeature::parse("-liga").unwrap()];
    let mut fs = system_with(&cfg, 1.0);
    assert_eq!(shape(&mut fs, &clusters("->"), &[]).len(), 2);
}

#[test]
fn breaks_split_runs_before_the_listed_column() {
    let mut fs = system();
    // A break at the `>` (cursor or colour change there) splits the ligature.
    assert_eq!(shape(&mut fs, &clusters("a->b"), &[2]).len(), 4);
    // A break at the `-` starts a new run there; the ligature survives.
    let out = shape(&mut fs, &clusters("a->b"), &[1]);
    assert_eq!(out[1].key.glyph, MONO_ARROW);
    // To keep a ligature off a single cell, list the cell and the next one.
    assert_eq!(shape(&mut fs, &clusters("a->b"), &[1, 2]).len(), 4);
}

#[test]
fn gaps_and_style_changes_split_runs() {
    let mut fs = system();
    let gap = [
        ShapeCluster {
            col: 0,
            width: 1,
            text: "-",
            style: FaceStyle::Regular,
        },
        ShapeCluster {
            col: 2,
            width: 1,
            text: ">",
            style: FaceStyle::Regular,
        },
    ];
    assert_eq!(shape(&mut fs, &gap, &[]).len(), 2);

    let mut styled = clusters("->");
    styled[1].style = FaceStyle::Bold;
    let out = shape(&mut fs, &styled, &[]);
    assert_eq!(out.len(), 2);
    // No bold face before discovery: the primary face, emboldened.
    assert_eq!(out[1].key.face, FaceId::PRIMARY);
    assert_eq!(out[1].key.flags, GlyphFlags::EMBOLDEN);
    styled[1].style = FaceStyle::BoldItalic;
    let out = shape(&mut fs, &styled, &[]);
    assert_eq!(out[1].key.flags, GlyphFlags(3));
}

#[test]
fn combining_marks_stay_in_their_cluster() {
    let mut fs = system();
    let row = [ShapeCluster {
        col: 5,
        width: 1,
        text: "e\u{301}",
        style: FaceStyle::Regular,
    }];
    let out = shape(&mut fs, &row, &[]);
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(out.iter().all(|g| g.col == 5 && g.cells == 1));
    assert_eq!(out[0].key.glyph, mono_gid(b'e'));
    assert_eq!(out[1].key.glyph, MONO_ACUTE);
}

#[test]
fn builtin_glyphs_replace_font_glyphs_when_enabled() {
    let mut fs = system();
    let out = shape(&mut fs, &clusters("a─"), &[]);
    assert_eq!(out[1].key.face, FaceId::BUILTIN);
    assert_eq!(out[1].key.glyph, 0x2500);

    let mut cfg = config();
    cfg.builtin_box_drawing = false;
    let mut fs = system_with(&cfg, 1.0);
    let out = shape(&mut fs, &clusters("a─"), &[]);
    assert_eq!(out[1].key.face, FaceId::PRIMARY);
    assert_eq!(out[1].key.glyph, MONO_BOX_H);
}

// ---------------------------------------------------------------- fallback

#[test]
fn missing_clusters_until_discovery_installs_a_fallback() {
    let mut fs = system();
    let wide = [ShapeCluster {
        col: 0,
        width: 2,
        text: "中",
        style: FaceStyle::Regular,
    }];
    let out = shape(&mut fs, &wide, &[]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].key.face, FaceId::MISSING);
    assert_eq!(out[0].key.flags, GlyphFlags::WIDE);
    assert_eq!(out[0].cells, 2);

    let cfg = config();
    assert!(install(
        &mut fs,
        &cfg,
        &["TestMono-Regular.ttf", "TestFallback-Regular.ttf"]
    ));
    let out = shape(&mut fs, &wide, &[]);
    assert_eq!(out.len(), 1);
    assert_ne!(out[0].key.face, FaceId::MISSING);
    assert_ne!(out[0].key.face, FaceId::PRIMARY);
    // Centred in two cells: 2 x 10 px minus the 16 px advance, halved.
    assert_eq!(out[0].offset_x64, (128, 0));
    // Installing the same result again changes nothing.
    assert!(!install(
        &mut fs,
        &cfg,
        &["TestMono-Regular.ttf", "TestFallback-Regular.ttf"]
    ));
}

#[test]
fn fallback_order_follows_the_configuration() {
    let mut cfg = config();
    cfg.families = vec!["TestMono".into(), "TestFallback".into()];
    let mut fs = system_with(&cfg, 1.0);
    install(
        &mut fs,
        &cfg,
        &[
            "TestColor-COLR.ttf",
            "TestMono-Regular.ttf",
            "TestFallback-Regular.ttf",
        ],
    );
    let faces: Vec<_> = shape(&mut fs, &clusters("Aα♥"), &[])
        .iter()
        .map(|g| g.key.face)
        .collect();
    // `A` is in the primary face; α only in TestFallback (configured
    // second); ♥ only in TestColor (registered, not configured).
    assert_eq!(faces[0], FaceId::PRIMARY);
    assert_ne!(faces[1], faces[2]);
    let fallback = faces[1];
    let colour = faces[2];
    assert!(
        fallback.0 < colour.0,
        "configured fallback first: {faces:?}"
    );
    // The primary face wins for `A` although TestFallback also covers it.
}

#[test]
fn discovery_finds_real_bold() {
    let mut fs = system();
    let cfg = config();
    install(
        &mut fs,
        &cfg,
        &["TestMono-Regular.ttf", "TestMono-Bold.ttf"],
    );
    assert!(fs.faces().bold.is_some());
    assert!(fs.faces().italic.is_none());
    let mut row = clusters("ab");
    row[0].style = FaceStyle::Bold;
    row[1].style = FaceStyle::BoldItalic;
    let out = shape(&mut fs, &row, &[]);
    assert_ne!(out[0].key.face, FaceId::PRIMARY);
    assert_eq!(out[0].key.flags, GlyphFlags::NONE);
    assert_eq!(out[1].key.face, out[0].key.face);
    assert_eq!(out[1].key.flags, GlyphFlags::SLANT);
}

#[test]
fn emoji_presentation_prefers_colour_faces() {
    let mut fs = system();
    install(
        &mut fs,
        &config(),
        &["TestMono-Regular.ttf", "TestColor-COLR.ttf"],
    );
    let row = [ShapeCluster {
        col: 0,
        width: 2,
        text: "\u{2665}\u{FE0F}",
        style: FaceStyle::Bold,
    }];
    let out = shape(&mut fs, &row, &[]);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_ne!(out[0].key.face, FaceId::MISSING);
    assert_eq!(
        out[0].key.flags,
        GlyphFlags::NONE,
        "colour glyphs are not synthesised"
    );
}

// ------------------------------------------------- targeted fallback (14.3)

/// Waits for a discovery or fallback job and returns its result.
fn finish(mut job: Discovery) -> crate::DiscoveryResult {
    for _ in 0..500 {
        if let Some(result) = job.try_take() {
            return result.unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("job did not finish");
}

/// A font system whose discovery has finished (only TestMono found), so
/// missing clusters are queued from now on.
fn armed() -> FontSystem {
    let mut fs = system();
    install(&mut fs, &config(), &["TestMono-Regular.ttf"]);
    fs
}

fn missing(fs: &mut FontSystem, text: &str) -> bool {
    shape(fs, &clusters(text), &[])
        .iter()
        .any(|g| g.key.face == FaceId::MISSING)
}

#[test]
fn nothing_is_requested_before_discovery_finished() {
    let mut fs = system();
    assert!(missing(&mut fs, "α"));
    assert!(fs.request_fallback(std::time::Instant::now()).is_none());
}

#[test]
fn targeted_fallback_finds_a_face_for_a_missing_cluster() {
    let mut fs = armed();
    let now = std::time::Instant::now();
    assert!(missing(&mut fs, "α"));
    // Covered clusters are never requested.
    assert!(!missing(&mut fs, "a"));
    let request = fs.request_fallback(now).expect("α was missing");
    assert_eq!(request.clusters(), ["α"]);
    // Asked once: shaping it again queues nothing.
    assert!(missing(&mut fs, "α"));
    assert!(fs.request_fallback(now).is_none());

    let files = all_fonts().into_iter().map(font).collect();
    let result = finish(Discovery::spawn_fallback_from_files(request, files));
    // Only faces that cover a requested cluster are loaded.
    assert_eq!(result.loaded.fallbacks.len(), 1, "{:?}", result.loaded);
    assert!(fs.install_discovery(result), "rows must be re-shaped");
    assert!(!missing(&mut fs, "α"));
    let glyph = shape(&mut fs, &clusters("α"), &[])[0];
    assert_ne!(glyph.key.face, FaceId::PRIMARY);
    // The style faces found by the earlier discovery are untouched.
    assert_eq!(fs.faces().bold, None);
}

#[test]
fn a_cluster_no_face_covers_stays_missing_and_is_not_asked_again() {
    let mut fs = armed();
    let now = std::time::Instant::now();
    assert!(missing(&mut fs, "\u{0E01}"));
    let request = fs.request_fallback(now).unwrap();
    let files = all_fonts().into_iter().map(font).collect();
    let result = finish(Discovery::spawn_fallback_from_files(request, files));
    assert!(result.loaded.fallbacks.is_empty());
    assert!(!fs.install_discovery(result));
    assert!(missing(&mut fs, "\u{0E01}"));
    assert!(fs.request_fallback(now).is_none());
}

#[test]
fn fallback_requests_are_rate_limited() {
    let mut fs = armed();
    let t0 = std::time::Instant::now();
    // 100 distinct Hangul syllables: no test font covers them.
    let text: String = (0..100u32)
        .map(|i| char::from_u32(0xAC00 + i).unwrap())
        .collect();
    assert!(missing(&mut fs, &text));
    let first = fs.request_fallback(t0).unwrap();
    assert_eq!(first.clusters().len(), 64);
    assert!(
        fs.request_fallback(t0 + Duration::from_millis(999))
            .is_none()
    );
    let second = fs.request_fallback(t0 + Duration::from_secs(1)).unwrap();
    assert_eq!(second.clusters().len(), 36);
    let mut all: Vec<_> = first.clusters().to_vec();
    all.extend_from_slice(second.clusters());
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 100, "every cluster requested once");
}

#[test]
fn targeted_fallback_respects_the_face_budget() {
    let mut fs = armed();
    let now = std::time::Instant::now();
    // α needs TestFallback, ♥ needs TestColor: two faces.
    assert!(missing(&mut fs, "α♥"));
    let mut request = fs.request_fallback(now).unwrap();
    assert_eq!(request.max_faces, crate::discovery::MAX_EXTRA_FACES);
    request.max_faces = 1;
    let files = all_fonts().into_iter().map(font).collect();
    let result = finish(Discovery::spawn_fallback_from_files(request, files));
    assert_eq!(result.loaded.fallbacks.len(), 1);
    assert!(fs.install_discovery(result));

    // Spend the rest of the window's budget: nothing more is requested.
    fs.spend_fallback_budget_for_test();
    assert!(missing(&mut fs, "β\u{2600}x\u{1F600}"));
    assert!(fs.request_fallback(now + Duration::from_secs(5)).is_none());
}

#[test]
fn a_fallback_result_never_adds_beyond_the_budget() {
    let mut fs = armed();
    let now = std::time::Instant::now();
    assert!(missing(&mut fs, "α♥"));
    let request = fs.request_fallback(now).unwrap();
    let files = all_fonts().into_iter().map(font).collect();
    let result = finish(Discovery::spawn_fallback_from_files(request, files));
    assert_eq!(result.loaded.fallbacks.len(), 2);
    fs.spend_fallback_budget_for_test();
    // The budget was spent while the job ran: the result adds nothing.
    assert!(!fs.install_discovery(result));
    assert!(missing(&mut fs, "α"));
}

// ---------------------------------------------------------------- raster

fn raster(fs: &mut FontSystem, key: GlyphKey) -> RasterizedGlyph {
    fs.rasterize(key).unwrap().expect("glyph has pixels")
}

fn key(face: FaceId, glyph: u32, flags: GlyphFlags) -> GlyphKey {
    GlyphKey { face, glyph, flags }
}

#[test]
fn outline_raster_matches_the_rectangle() {
    let mut fs = system();
    // `A` is the rectangle x 100..500, y 0..500 units; at 16 ppem that is
    // x 1.6..8.0 px, y 0..8 px.
    let g = raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::NONE),
    );
    assert_eq!((g.width, g.height, g.left, g.top), (7, 8, 1, 8));
    assert_eq!(g.format, GlyphFormat::Mask);
    for row in g.data.chunks(7) {
        assert!((101..=103).contains(&row[0]), "{row:?}");
        assert!(row[1..].iter().all(|v| *v == 255), "{row:?}");
    }
    // A space has no pixels.
    assert_eq!(
        fs.rasterize(key(FaceId::PRIMARY, 1, GlyphFlags::NONE))
            .unwrap(),
        None
    );
}

#[test]
fn synthetic_bold_and_italic_change_the_pixels() {
    let mut fs = system();
    let plain = raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::NONE),
    );
    let bold = raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::EMBOLDEN),
    );
    let italic = raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::SLANT),
    );
    let ink = |g: &RasterizedGlyph| g.data.iter().map(|v| u32::from(*v)).sum::<u32>();
    assert!(ink(&bold) > ink(&plain));
    assert!(bold.width > plain.width);
    // A 14° shear of an 8 px tall rectangle moves its top right by 2 px.
    assert!(italic.width >= plain.width + 2);
    assert_eq!(italic.top, plain.top);
}

#[test]
fn hinted_outlines_rasterise() {
    let mut cfg = config();
    cfg.hinting = Hinting::Light;
    let mut fs = system_with(&cfg, 1.0);
    let g = raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::NONE),
    );
    assert!(g.width >= 6 && g.height >= 7, "{g:?}");
    cfg.hinting = Hinting::Full;
    let mut fs = system_with(&cfg, 1.0);
    raster(
        &mut fs,
        key(FaceId::PRIMARY, mono_gid(b'A'), GlyphFlags::NONE),
    );
}

#[test]
fn unknown_keys_are_errors() {
    let mut fs = system();
    assert!(fs.rasterize(key(FaceId(77), 3, GlyphFlags::NONE)).is_err());
    assert!(
        fs.rasterize(key(FaceId::BUILTIN, u32::from('a'), GlyphFlags::NONE))
            .is_err()
    );
    assert!(
        fs.rasterize(key(FaceId::BUILTIN, 0xD800, GlyphFlags::NONE))
            .is_err()
    );
}

/// The single face id other than the primary that `text` resolves to after
/// installing `files`.
fn colour_key(fs: &mut FontSystem, files: &[&str], text: &str) -> GlyphKey {
    install(fs, &config(), files);
    let row = [ShapeCluster {
        col: 0,
        width: 2,
        text,
        style: FaceStyle::Regular,
    }];
    let out = shape(fs, &row, &[]);
    assert_eq!(out.len(), 1, "{out:?}");
    out[0].key
}

fn px(g: &RasterizedGlyph, x: usize, y: usize) -> [u8; 4] {
    let i = (y * g.width as usize + x) * 4;
    [g.data[i], g.data[i + 1], g.data[i + 2], g.data[i + 3]]
}

#[test]
fn cbdt_png_strike() {
    let mut fs = system();
    let k = colour_key(&mut fs, &["TestEmoji-CBDT.ttf"], "\u{1F600}");
    let g = raster(&mut fs, k);
    assert_eq!(g.format, GlyphFormat::ColorPremul);
    assert_eq!((g.width, g.height, g.left, g.top), (16, 16, 0, 13));
    assert_eq!(px(&g, 0, 0), [255, 0, 0, 255]);
    assert_eq!(px(&g, 15, 0), [0, 255, 0, 255]);
    assert_eq!(px(&g, 0, 15), [0, 0, 255, 255]);
    // Half-transparent white, premultiplied.
    assert_eq!(px(&g, 15, 15), [128, 128, 128, 128]);

    // At 32 ppem the strike is scaled by 2.
    fs.set_scale(Scale(2.0));
    let g = raster(&mut fs, k);
    assert_eq!((g.width, g.height, g.left, g.top), (32, 32, 0, 26));
    assert_eq!(px(&g, 31, 31), [128, 128, 128, 128]);
}

#[test]
fn sbix_png_strike() {
    let mut fs = system();
    let k = colour_key(&mut fs, &["TestSbix-sbix.ttf"], "\u{1F601}");
    let g = raster(&mut fs, k);
    assert_eq!(g.format, GlyphFormat::ColorPremul);
    // Origin 3 px below the baseline: the 16 px image reaches 13 px above.
    assert_eq!((g.width, g.height, g.left, g.top), (16, 16, 0, 13));
    assert_eq!(px(&g, 3, 0), [255, 128, 0, 255]);
    assert_eq!(px(&g, 3, 5), [0, 0, 0, 0]);
}

#[test]
fn colr_v0_layers() {
    let mut fs = system();
    let k = colour_key(&mut fs, &["TestColor-COLR.ttf"], "\u{2665}");
    let g = raster(&mut fs, k);
    assert_eq!(g.format, GlyphFormat::ColorPremul);
    // Square 100..900 x 0..800 units = 1.6..14.4 x 0..12.8 px.
    assert_eq!((g.left, g.top, g.width, g.height), (1, 13, 14, 13));
    let mid = (g.width / 2) as usize;
    assert_eq!(px(&g, mid, 12), [255, 0, 0, 255], "lower half red");
    assert_eq!(px(&g, mid, 2), [0, 0, 255, 255], "upper half blue");
}

#[test]
fn colr_v1_solid_and_linear_gradient() {
    let mut fs = system();
    let k = colour_key(&mut fs, &["TestColor-COLR.ttf"], "\u{2600}");
    let g = raster(&mut fs, k);
    assert_eq!(g.format, GlyphFormat::ColorPremul);
    let mid = (g.width / 2) as usize;
    // Lower half: green at alpha 128, premultiplied.
    assert_eq!(px(&g, mid, 12), [0, 128, 0, 128]);
    // Upper half: red on the left turning blue on the right.
    let left = px(&g, 1, 2);
    let right = px(&g, g.width as usize - 2, 2);
    assert!(left[0] > 200 && left[2] < 55, "{left:?}");
    assert!(right[2] > 200 && right[0] < 55, "{right:?}");
    assert_eq!(left[3], 255);
}

// ---------------------------------------------------------------- goldens

/// A text dump of a raster: header, then one hex row per pixel row.
fn dump(g: &RasterizedGlyph) -> String {
    let bpp = match g.format {
        GlyphFormat::Mask => 1,
        GlyphFormat::ColorPremul => 4,
    };
    let mut s = format!(
        "{}x{} left {} top {} {:?}\n",
        g.width, g.height, g.left, g.top, g.format
    );
    for row in g.data.chunks((g.width as usize * bpp).max(1)) {
        for b in row {
            s.push_str(&format!("{b:02x}"));
        }
        s.push('\n');
    }
    s
}

/// Compares against `testdata/goldens/<name>.txt`; `BLESS=1` rewrites.
fn golden(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/goldens")
        .join(format!("{name}.txt"));
    if std::env::var_os("BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing golden {}; run with BLESS=1", path.display()));
    // Tolerate CRLF checkouts on Windows.
    assert_eq!(expected.replace("\r\n", "\n"), actual, "golden {name}");
}

#[test]
fn raster_goldens() {
    let mut fs = system();
    let mut all = String::new();
    let mut add = |name: &str, g: Option<RasterizedGlyph>| {
        all.push_str(&format!("# {name}\n"));
        match g {
            Some(g) => all.push_str(&dump(&g)),
            None => all.push_str("none\n"),
        }
    };
    for (name, glyph, flags) in [
        ("A", mono_gid(b'A'), GlyphFlags::NONE),
        ("A bold", mono_gid(b'A'), GlyphFlags::EMBOLDEN),
        ("A italic", mono_gid(b'A'), GlyphFlags::SLANT),
        ("arrow ligature", MONO_ARROW, GlyphFlags::NONE),
        ("notdef", 0, GlyphFlags::NONE),
    ] {
        add(
            name,
            fs.rasterize(key(FaceId::PRIMARY, glyph, flags)).unwrap(),
        );
    }
    add(
        "missing box",
        fs.rasterize(key(FaceId::MISSING, 0, GlyphFlags::NONE))
            .unwrap(),
    );
    add(
        "missing box wide",
        fs.rasterize(key(FaceId::MISSING, 0, GlyphFlags::WIDE))
            .unwrap(),
    );
    install(
        &mut fs,
        &config(),
        &[
            "TestFallback-Regular.ttf",
            "TestColor-COLR.ttf",
            "TestEmoji-CBDT.ttf",
            "TestSbix-sbix.ttf",
        ],
    );
    for text in ["中", "\u{2665}", "\u{2600}", "\u{1F600}", "\u{1F601}"] {
        let row = [ShapeCluster {
            col: 0,
            width: 2,
            text,
            style: FaceStyle::Regular,
        }];
        let out = shape(&mut fs, &row, &[]);
        add(text, fs.rasterize(out[0].key).unwrap());
    }
    golden("raster", &all);
}

// ---------------------------------------------------------------- builtin

#[test]
fn builtin_ranges() {
    assert!(is_builtin('─'));
    assert!(is_builtin('█'));
    assert!(is_builtin('\u{E0B0}'));
    assert!(!is_builtin('a'));
    assert!(!is_builtin('\u{25A0}'));
}

/// Metrics for TestMono at several sizes and scales.
fn sizes() -> Vec<CellMetrics> {
    let mut out = Vec::new();
    for size in [7.0, 9.0, 10.5, 12.0, 15.0] {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
            let cfg = FontConfig {
                size_pt: size,
                ..config()
            };
            out.push(system_with(&cfg, scale).metrics());
        }
    }
    out
}

fn draw(c: char, m: &CellMetrics) -> RasterizedGlyph {
    crate::builtin::rasterize(c, m, false).unwrap()
}

fn column(g: &RasterizedGlyph, x: usize) -> Vec<u8> {
    (0..g.height as usize)
        .map(|y| g.data[y * g.width as usize + x])
        .collect()
}

fn row(g: &RasterizedGlyph, y: usize) -> Vec<u8> {
    let w = g.width as usize;
    g.data[y * w..(y + 1) * w].to_vec()
}

/// Arm weights of the line characters, from their names (0 none, 1 light,
/// 2 heavy, 3 double), for the join test: (up, right, down, left).
fn arms(c: char) -> Option<[u8; 4]> {
    let cp = u32::from(c);
    match cp {
        0x2504..=0x250B | 0x254C..=0x254F | 0x256D..=0x2573 => None,
        0x2500..=0x257F => Some(crate::builtin::arms_of(cp)),
        _ => None,
    }
}

#[test]
fn builtin_lines_join_at_every_size() {
    for m in sizes() {
        let straight_h = |w: u8| match w {
            1 => draw('─', &m),
            2 => draw('━', &m),
            _ => draw('═', &m),
        };
        let straight_v = |w: u8| match w {
            1 => draw('│', &m),
            2 => draw('┃', &m),
            _ => draw('║', &m),
        };
        for cp in 0x2500..=0x257F_u32 {
            let c = char::from_u32(cp).unwrap();
            let Some([u, r, d, l]) = arms(c) else {
                continue;
            };
            let g = draw(c, &m);
            assert_eq!(g.width, m.cell_width);
            assert_eq!(g.height, m.cell_height);
            assert_eq!(g.top, m.baseline as i16);
            let (w, h) = (g.width as usize, g.height as usize);
            let expect_edge = |weight: u8, horizontal: bool, last: bool| {
                if horizontal {
                    let s = straight_h(weight);
                    column(&s, if last { w - 1 } else { 0 })
                } else {
                    let s = straight_v(weight);
                    row(&s, if last { h - 1 } else { 0 })
                }
            };
            let blank_col = vec![0u8; h];
            let blank_row = vec![0u8; w];
            let check = |weight: u8, edge: Vec<u8>, horizontal: bool, last: bool, side: &str| {
                if weight == 0 {
                    let blank = if horizontal { &blank_col } else { &blank_row };
                    assert_eq!(&edge, blank, "{c} {side} edge not blank, {m:?}");
                } else {
                    assert_eq!(
                        edge,
                        expect_edge(weight, horizontal, last),
                        "{c} {side} edge does not join, {m:?}"
                    );
                }
            };
            check(r, column(&g, w - 1), true, true, "right");
            check(l, column(&g, 0), true, false, "left");
            check(u, row(&g, 0), false, false, "top");
            check(d, row(&g, h - 1), false, true, "bottom");
        }
    }
}

#[test]
fn builtin_arcs_join_like_light_lines() {
    for m in sizes() {
        let hline = draw('─', &m);
        let vline = draw('│', &m);
        let (w, h) = (m.cell_width as usize, m.cell_height as usize);
        for (c, down, right) in [
            ('╭', true, true),
            ('╮', true, false),
            ('╯', false, false),
            ('╰', false, true),
        ] {
            let g = draw(c, &m);
            let (vy, vline_y) = if down { (h - 1, h - 1) } else { (0, 0) };
            assert_eq!(row(&g, vy), row(&vline, vline_y), "{c} vertical end {m:?}");
            let hx = if right { w - 1 } else { 0 };
            assert_eq!(
                column(&g, hx),
                column(&hline, hx),
                "{c} horizontal end {m:?}"
            );
        }
    }
}

#[test]
fn builtin_blocks_tile_the_cell() {
    for m in sizes() {
        let full = draw('█', &m);
        assert!(full.data.iter().all(|v| *v == 255));
        let sum = |a: char, b: char| {
            let (a, b) = (draw(a, &m), draw(b, &m));
            a.data
                .iter()
                .zip(&b.data)
                .map(|(x, y)| u16::from(*x) + u16::from(*y))
                .collect::<Vec<_>>()
        };
        let all_255 = |v: Vec<u16>| v.iter().all(|x| *x == 255);
        assert!(all_255(sum('▀', '▄')), "upper + lower half {m:?}");
        assert!(all_255(sum('▌', '▐')), "left + right half {m:?}");
        assert!(all_255(sum('▚', '▞')), "diagonal quadrants {m:?}");
        assert!(all_255(sum('▙', '▝')), "three + one quadrants {m:?}");
        assert!(all_255(sum('▛', '▗')));
        assert!(all_255(sum('▜', '▖')));
        assert!(all_255(sum('▟', '▘')));
        // Eighth blocks grow monotonically.
        let ink = |c: char| draw(c, &m).data.iter().filter(|v| **v == 255).count();
        let lower: Vec<_> = "▁▂▃▄▅▆▇█".chars().map(ink).collect();
        assert!(lower.windows(2).all(|p| p[0] <= p[1]), "{lower:?}");
        let left: Vec<_> = "▏▎▍▌▋▊▉█".chars().map(ink).collect();
        assert!(left.windows(2).all(|p| p[0] <= p[1]), "{left:?}");
        // Shades are uniform.
        for (c, v) in [('░', 64), ('▒', 128), ('▓', 191)] {
            assert!(draw(c, &m).data.iter().all(|x| *x == v));
        }
    }
}

#[test]
fn builtin_every_code_point_draws() {
    for m in sizes() {
        for cp in (0x2500..=0x259F).chain(0xE0B0..=0xE0B3) {
            let c = char::from_u32(cp).unwrap();
            let g = draw(c, &m);
            assert!(
                g.data.iter().any(|v| *v > 0),
                "{c} U+{cp:04X} empty at {m:?}"
            );
            let wide = crate::builtin::rasterize(c, &m, true).unwrap();
            assert_eq!(wide.width, m.cell_width * 2);
        }
    }
}

#[test]
fn powerline_triangles_fill_the_cell_height() {
    for m in sizes() {
        let right = draw('\u{E0B0}', &m);
        let left = draw('\u{E0B2}', &m);
        let w = right.width as usize;
        // The flat side covers every row.
        assert!(column(&right, 0).iter().all(|v| *v >= 128), "{m:?}");
        assert!(column(&left, w - 1).iter().all(|v| *v >= 128), "{m:?}");
        // The tip is at mid height on the far edge.
        let tip = column(&right, w - 1);
        let peak = tip.iter().enumerate().max_by_key(|(_, v)| **v).unwrap().0;
        let mid = right.height as usize / 2;
        assert!(peak + 1 >= mid && peak <= mid + 1, "{peak} vs {mid}");
    }
}

#[test]
fn builtin_goldens() {
    let mut all = String::new();
    for scale in [1.0, 1.25, 1.5] {
        let m = system_with(&config(), scale).metrics();
        for c in "─┼╋═╬╔╡╭╱█▚░\u{E0B0}\u{E0B1}".chars() {
            all.push_str(&format!("# {c} scale {scale}\n"));
            all.push_str(&dump(&draw(c, &m)));
        }
    }
    golden("builtin", &all);
}

#[test]
fn arbitrary_input_never_panics() {
    let mut fs = system();
    install(&mut fs, &config(), &crate::tests::all_fonts());
    // A small deterministic generator (no rand dependency).
    let mut seed = 0x2545_F491_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let pool = [
        "a",
        "-",
        ">",
        "─",
        "中",
        "\u{301}",
        "\u{FE0F}",
        "\u{200D}",
        "😀",
        "\u{2665}",
        "α",
        " ",
        "\u{E0B0}",
        "\u{10FFFF}",
        "e\u{301}\u{302}",
        "",
    ];
    for _ in 0..300 {
        let n = (next() % 12) as usize;
        let mut cols = 0u16;
        let texts: Vec<&str> = (0..n).map(|_| pool[next() as usize % pool.len()]).collect();
        let row: Vec<ShapeCluster<'_>> = texts
            .iter()
            .map(|t| {
                let width = 1 + (next() % 2) as u8;
                cols = cols.saturating_add(u16::from(width) + (next() % 2) as u16);
                ShapeCluster {
                    col: cols,
                    width,
                    text: t,
                    style: match next() % 4 {
                        0 => FaceStyle::Regular,
                        1 => FaceStyle::Bold,
                        2 => FaceStyle::Italic,
                        _ => FaceStyle::BoldItalic,
                    },
                }
            })
            .collect();
        let breaks: Vec<u16> = (0..3).map(|_| (next() % 30) as u16).collect();
        let mut sorted = breaks.clone();
        sorted.sort_unstable();
        for g in shape(&mut fs, &row, &sorted) {
            let _ = fs.rasterize(g.key);
        }
    }
    for face in 0..12u16 {
        for glyph in 0..120u32 {
            for flags in [0u8, 1, 2, 3, 4] {
                let _ = fs.rasterize(key(FaceId(face), glyph, GlyphFlags(flags)));
            }
        }
    }
    // Columns at the end of the u16 range.
    let edge = [ShapeCluster {
        col: u16::MAX,
        width: 2,
        text: "->",
        style: FaceStyle::Regular,
    }];
    shape(&mut fs, &edge, &[]);
}

// ------------------------------------- waiting clusters draw blank (14.3)

/// A font system whose caller runs discovery and reports its end
/// (`expect_discovery`), before the full discovery.
fn expecting() -> FontSystem {
    let mut fs = system();
    assert!(!fs.expect_discovery(true));
    fs
}

/// What `text` (one cluster per character) draws: `None` blank, else
/// whether every glyph is a font glyph (not the box).
fn drawn(fs: &mut FontSystem, text: &str) -> Option<bool> {
    let out = shape(fs, &char_clusters(text), &[]);
    if out.is_empty() {
        return None;
    }
    Some(out.iter().all(|g| g.key.face != FaceId::MISSING))
}

fn from_files(fs: &mut FontSystem, request: crate::FallbackRequest, files: &[&str]) -> bool {
    let files = files.iter().map(|f| font(f)).collect();
    fs.install_discovery(finish(Discovery::spawn_fallback_from_files(request, files)))
}

#[test]
fn a_waiting_cluster_is_blank_until_a_face_is_found() {
    let mut fs = expecting();
    let now = std::time::Instant::now();
    // Before any discovery: blank, not the box.
    assert_eq!(drawn(&mut fs, "α"), None);
    assert!(
        !fs.fallback_ready(now),
        "α has a script: the discovery may cover it"
    );
    assert!(fs.request_fallback(now).is_none());
    // The full discovery does not cover it: still blank, now requested.
    install(&mut fs, &config(), &["TestMono-Regular.ttf"]);
    assert_eq!(drawn(&mut fs, "α"), None);
    assert!(fs.fallback_ready(now));
    let request = fs.request_fallback(now).unwrap();
    assert_eq!(request.clusters(), ["α"]);
    assert!(!fs.fallback_ready(now));
    // In flight: blank.
    assert_eq!(drawn(&mut fs, "α"), None);
    assert!(from_files(&mut fs, request, &all_fonts()), "rows re-shaped");
    assert_eq!(drawn(&mut fs, "α"), Some(true));
    // The face is learned for the next start, with the configuration.
    let learned = fs.take_learned_fallbacks().expect("α learned");
    assert_eq!(learned.families, config().families);
    assert_eq!(learned.entries.len(), 1);
    assert_eq!(learned.entries[0].c, 'α');
    assert_eq!(learned.entries[0].path, font("TestFallback-Regular.ttf"));
    assert!(fs.take_learned_fallbacks().is_none());
}

#[test]
fn a_cluster_no_search_finds_draws_the_box_once_answered() {
    let mut fs = expecting();
    install(&mut fs, &config(), &["TestMono-Regular.ttf"]);
    let now = std::time::Instant::now();
    assert_eq!(drawn(&mut fs, "\u{0E01}"), None);
    let request = fs.request_fallback(now).unwrap();
    assert!(
        from_files(&mut fs, request, &all_fonts()),
        "the box must replace the blank"
    );
    assert_eq!(drawn(&mut fs, "\u{0E01}"), Some(false));
    assert!(fs.request_fallback(now).is_none(), "not asked again");
    assert!(fs.take_learned_fallbacks().is_none());
}

#[test]
fn failed_searches_and_discovery_end_the_wait() {
    let mut fs = expecting();
    let now = std::time::Instant::now();
    assert_eq!(drawn(&mut fs, "α"), None);
    // The full discovery failed: the queue is served by targeted searches.
    fs.discovery_failed();
    let _request = fs.request_fallback(now).expect("served after the failure");
    assert_eq!(drawn(&mut fs, "α"), None);
    // The search's thread is gone: the box.
    assert!(fs.fallback_failed());
    assert_eq!(drawn(&mut fs, "α"), Some(false));
    assert!(!fs.fallback_failed(), "nothing more in flight");
}

#[test]
fn turning_expectation_off_shows_the_box() {
    let mut fs = expecting();
    assert_eq!(drawn(&mut fs, "α"), None);
    assert!(fs.expect_discovery(false));
    assert_eq!(drawn(&mut fs, "α"), Some(false));
    assert!(!fs.expect_discovery(false));
}

#[test]
fn without_expectation_missing_clusters_draw_the_box_at_once() {
    let mut fs = armed();
    assert_eq!(drawn(&mut fs, "α"), Some(false));
    let request = fs.request_fallback(std::time::Instant::now()).unwrap();
    assert_eq!(drawn(&mut fs, "α"), Some(false));
    assert!(from_files(&mut fs, request, &all_fonts()));
    assert_eq!(drawn(&mut fs, "α"), Some(true));
}

#[test]
fn a_spent_budget_ends_the_wait() {
    let mut fs = expecting();
    install(&mut fs, &config(), &["TestMono-Regular.ttf"]);
    let now = std::time::Instant::now();
    assert_eq!(drawn(&mut fs, "α"), None);
    let request = fs.request_fallback(now).unwrap();
    // β waits behind the request in flight.
    assert_eq!(drawn(&mut fs, "β"), None);
    fs.spend_fallback_budget_for_test();
    // The answer arrives with the budget spent: everything draws the box.
    assert!(from_files(&mut fs, request, &all_fonts()));
    assert_eq!(drawn(&mut fs, "αβ"), Some(false));
    // Clusters queued afterwards are not waited for.
    assert_eq!(drawn(&mut fs, "γ"), Some(false));
}

#[test]
fn private_use_clusters_are_requested_before_the_full_discovery() {
    let mut fs = expecting();
    let now = std::time::Instant::now();
    assert_eq!(drawn(&mut fs, "α\u{F0E7}"), None);
    assert!(fs.fallback_ready(now));
    let request = fs.request_fallback(now).unwrap();
    assert_eq!(
        request.clusters(),
        ["\u{F0E7}"],
        "α waits for the discovery"
    );
    assert!(from_files(&mut fs, request, &["TestSymbols-Regular.ttf"]));
    assert_eq!(drawn(&mut fs, "\u{F0E7}"), Some(true));
    assert_eq!(drawn(&mut fs, "α"), None);
    // The full discovery arrives and finds α; the icon face it also lists
    // joins its chain and no longer counts as an extra face.
    assert!(install(
        &mut fs,
        &config(),
        &[
            "TestMono-Regular.ttf",
            "TestFallback-Regular.ttf",
            "TestSymbols-Regular.ttf"
        ],
    ));
    assert_eq!(drawn(&mut fs, "α\u{F0E7}"), Some(true));
    assert_eq!(drawn(&mut fs, "\u{0E01}"), None);
    let request = fs.request_fallback(now + Duration::from_secs(2)).unwrap();
    assert_eq!(request.max_faces, crate::discovery::MAX_EXTRA_FACES);
}

#[test]
fn remembered_faces_never_change_what_the_chain_draws() {
    // Primary TestSymbols (no `A`); TestMono and TestFallback both have
    // `A`. A face found by a targeted search (TestFallback) is installed
    // before the full discovery, as remembered faces are; the chain
    // installed later (TestMono) goes first, so `A` is drawn as on a start
    // without the earlier face.
    let cfg = FontConfig {
        families: vec!["TestSymbols".into()],
        ..config()
    };
    let record = FaceRecord::from_path(font("TestSymbols-Regular.ttf"), 0, "TestSymbols").unwrap();
    let mut fs = FontSystem::new(&cfg, Scale(1.0), Some(&record)).unwrap();
    fs.expect_discovery(true);
    fs.discovery_failed();
    assert_eq!(drawn(&mut fs, "A"), None);
    let request = fs.request_fallback(std::time::Instant::now()).unwrap();
    assert!(from_files(&mut fs, request, &["TestFallback-Regular.ttf"]));
    const FALLBACK_A: u32 = 4;
    assert_eq!(shape(&mut fs, &clusters("A"), &[])[0].key.glyph, FALLBACK_A);
    assert!(install(
        &mut fs,
        &cfg,
        &["TestSymbols-Regular.ttf", "TestMono-Regular.ttf"],
    ));
    assert_eq!(
        shape(&mut fs, &clusters("A"), &[])[0].key.glyph,
        mono_gid(b'A'),
        "the chain's face first"
    );
}

#[test]
fn a_job_notifies_when_done() {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut job = Discovery::spawn_from_files(&config(), vec![font("TestMono-Regular.ttf")]);
    let t = tx.clone();
    job.notify_when_done(move || {
        let _ = t.send(1);
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(1));
    assert!(
        job.try_take().is_some(),
        "the result is ready when notified"
    );
    // Asked after the job finished: called at once.
    job.notify_when_done(move || {
        let _ = tx.send(2);
    });
    assert_eq!(rx.try_recv(), Ok(2));
}

#[test]
fn remembered_faces_load_from_the_cache_file() {
    let dir = std::env::temp_dir().join(format!("text-remembered-{}", std::process::id()));
    let path = dir.join("fallback");
    let mut fs = expecting();
    install(&mut fs, &config(), &["TestMono-Regular.ttf"]);
    assert_eq!(drawn(&mut fs, "α"), None);
    let request = fs.request_fallback(std::time::Instant::now()).unwrap();
    from_files(&mut fs, request, &all_fonts());
    fs.take_learned_fallbacks().unwrap().store(&path).unwrap();
    // The next start: loaded by the job, checked against the files only
    // here (the test fonts are not installed for fontconfig).
    let faces =
        crate::remember::remembered_with(&path, &config().families, |p| vec![true; p.len()]);
    assert_eq!(faces.len(), 1);
    assert_eq!(faces[0].0.path, font("TestFallback-Regular.ttf"));
    // The job itself: on Linux fontconfig does not list the test fonts, so
    // nothing is opened; elsewhere nothing is remembered.
    let result = finish(Discovery::spawn_remembered(&config(), path.clone()));
    assert!(result.targeted && result.answered.is_empty());
    assert!(result.loaded.fallbacks.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------- private-use icons

/// One cluster per character, one column each (`clusters` numbers columns
/// by byte offset).
fn char_clusters(text: &str) -> Vec<ShapeCluster<'_>> {
    text.char_indices()
        .enumerate()
        .map(|(col, (i, c))| ShapeCluster {
            col: col as u16,
            width: 1,
            text: &text[i..i + c.len_utf8()],
            style: FaceStyle::Regular,
        })
        .collect()
}

/// TestMono with TestSymbols (U+F0E7 one cell, U+F0001 wider than two
/// cells) found as a fallback.
fn with_symbols() -> FontSystem {
    let mut fs = system();
    install(
        &mut fs,
        &config(),
        &["TestMono-Regular.ttf", "TestSymbols-Regular.ttf"],
    );
    fs
}

#[test]
fn private_use_icons_are_marked_to_fit_their_cells() {
    let mut fs = with_symbols();
    // Alone (the next cell is blank): fit two cells.
    let g = shape(&mut fs, &char_clusters("\u{F0001}"), &[])[0];
    assert_ne!(g.key.face, FaceId::MISSING, "supplementary PUA is found");
    assert!(g.key.flags.contains(GlyphFlags::FIT));
    assert!(g.key.flags.contains(GlyphFlags::WIDE));
    assert_eq!(g.cells, 1, "the engine's width is kept");
    // Followed by a space: still two.
    let g = shape(&mut fs, &char_clusters("\u{F0001} x"), &[])[0];
    assert!(g.key.flags.contains(GlyphFlags::WIDE));
    // Followed by text: one cell.
    let out = shape(&mut fs, &char_clusters("\u{F0001}x"), &[]);
    assert!(out[0].key.flags.contains(GlyphFlags::FIT));
    assert!(!out[0].key.flags.contains(GlyphFlags::WIDE));
    // Text is never marked.
    assert_eq!(out[1].key.flags, GlyphFlags::NONE);
    let g = shape(&mut fs, &char_clusters("a"), &[])[0];
    assert_eq!(g.key.flags, GlyphFlags::NONE);
}

#[test]
fn private_use_icon_in_the_last_column_fits_one_cell() {
    let mut fs = with_symbols();
    // `x` then the icon in the last of two columns: no next cell.
    let out = shape_cols(&mut fs, &char_clusters("x\u{F0001}"), &[], 2);
    assert!(out[1].key.flags.contains(GlyphFlags::FIT));
    assert!(!out[1].key.flags.contains(GlyphFlags::WIDE));
    // One column wider: the blank cell after it is used.
    let out = shape_cols(&mut fs, &char_clusters("x\u{F0001}"), &[], 3);
    assert!(out[1].key.flags.contains(GlyphFlags::WIDE));
    // A one-column grid.
    let g = shape_cols(&mut fs, &char_clusters("\u{F0001}"), &[], 1)[0];
    assert!(g.key.flags.contains(GlyphFlags::FIT));
    assert!(!g.key.flags.contains(GlyphFlags::WIDE));
}

#[test]
fn oversized_private_use_glyphs_shrink_into_their_cells() {
    let mut fs = with_symbols();
    let cell = i32::from(fs.metrics().cell_width);
    let wide = shape(&mut fs, &char_clusters("\u{F0001}"), &[])[0].key;
    let natural = GlyphKey {
        flags: GlyphFlags::NONE,
        ..wide
    };
    let n = raster(&mut fs, natural);
    assert!(
        i32::from(n.width) > 2 * cell,
        "the test glyph is wider than two cells"
    );
    let two = raster(&mut fs, wide);
    assert!(
        i32::from(two.width) <= 2 * cell,
        "{} > {}",
        two.width,
        2 * cell
    );
    assert!(two.left >= 0 && i32::from(two.left) + i32::from(two.width) <= 2 * cell);
    let one = raster(
        &mut fs,
        GlyphKey {
            flags: GlyphFlags::FIT,
            ..wide
        },
    );
    assert!(i32::from(one.width) <= cell, "{} > {cell}", one.width);
    assert!(one.left >= 0 && i32::from(one.left) + i32::from(one.width) <= cell);
    // Shrunk about the cell's vertical centre: it stays inside the cell.
    let m = fs.metrics();
    let top_from_cell_top = i32::from(m.baseline) - i32::from(one.top);
    assert!(top_from_cell_top >= 0, "{one:?}");
    assert!(top_from_cell_top + i32::from(one.height) <= i32::from(m.cell_height));
    // A glyph that already fits keeps its own placement.
    let narrow = shape(&mut fs, &char_clusters("\u{F0E7}"), &[])[0].key;
    assert!(narrow.flags.contains(GlyphFlags::FIT));
    let plain = raster(
        &mut fs,
        GlyphKey {
            flags: GlyphFlags::NONE,
            ..narrow
        },
    );
    assert_eq!(raster(&mut fs, narrow), plain);
}

/// Targeted fallback by code point against the installed fonts (Linux,
/// fontconfig): a private-use icon no script fallback finds. Skips with a
/// message when no installed face covers it (CI images without icon
/// fonts).
#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
#[test]
fn targeted_fallback_finds_private_use_icons_by_code_point() {
    for icon in ["\u{F0E7}", "\u{F0001}"] {
        let c = icon.chars().next().unwrap();
        let listed = crate::sys::fontconfig::covering(&[c]);
        if listed[0].is_empty() {
            eprintln!(
                "skipped U+{:04X}: no installed font covers it",
                u32::from(c)
            );
            continue;
        }
        let mut fs = armed();
        let now = std::time::Instant::now();
        assert!(missing(&mut fs, icon));
        let request = fs.request_fallback(now).expect("the icon was missing");
        let result = finish(Discovery::spawn_fallback(request));
        assert!(
            !result.loaded.fallbacks.is_empty(),
            "U+{:04X}",
            u32::from(c)
        );
        assert!(result.loaded.fallbacks.len() <= 16);
        for (record, _) in &result.loaded.fallbacks {
            eprintln!(
                "U+{:04X}: {} {:?}",
                u32::from(c),
                record.family,
                record.path
            );
        }
        fs.install_discovery(result);
        assert!(
            !missing(&mut fs, icon),
            "U+{:04X} still missing",
            u32::from(c)
        );
        let g = shape(&mut fs, &char_clusters(icon), &[])[0];
        let r = raster(&mut fs, g.key);
        assert!(r.width > 0 && r.height > 0);
    }
}

/// fontconfig's coverage query: every listed face exists and maps the code
/// point. Skips when no font is installed.
#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
#[test]
fn fontconfig_lists_faces_that_cover_a_code_point() {
    let lists = crate::sys::fontconfig::covering(&['A', '\u{10FFFD}']);
    assert_eq!(lists.len(), 2);
    if lists[0].is_empty() {
        eprintln!("skipped: fontconfig lists no font covering 'A'");
        return;
    }
    for f in lists[0].iter().take(8) {
        let face = crate::loaded::Face::open(&f.path, f.index).expect("listed face opens");
        assert!(face.glyph('A').is_some(), "{f:?}");
    }
    assert!(lists[1].len() < lists[0].len());
}

fn all_fonts() -> Vec<&'static str> {
    vec![
        "TestMono-Regular.ttf",
        "TestMono-Bold.ttf",
        "TestFallback-Regular.ttf",
        "TestColor-COLR.ttf",
        "TestEmoji-CBDT.ttf",
        "TestSbix-sbix.ttf",
        "TestSymbols-Regular.ttf",
    ]
}

// ------------------------------------------- system fonts (local only)

/// Real-font smoke test: the platform default face, system discovery,
/// shaping and rasterising mixed text. Needs installed fonts, so it is
/// ignored in CI (spec 13.2).
#[test]
#[ignore = "uses the fonts installed on this machine"]
fn system_fonts_smoke() {
    let cfg = FontConfig::default();
    let mut fs = FontSystem::new(&cfg, Scale(1.25), None).unwrap();
    let mut job = Discovery::spawn(&cfg);
    let result = loop {
        if let Some(r) = job.try_take() {
            break r.unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    eprintln!("discovered: {:?}", result.faces);
    eprintln!("fallbacks: {}", result.loaded.fallbacks.len());
    fs.install_discovery(result);
    let text = "fn x() -> u8 { 0 } αβγ 中文 😀 ┌─┐ ⣿";
    let clusters: Vec<_> = text
        .char_indices()
        .map(|(i, c)| ShapeCluster {
            col: i as u16,
            width: if c > '\u{3000}' { 2 } else { 1 },
            text: &text[i..i + c.len_utf8()],
            style: FaceStyle::Regular,
        })
        .collect();
    let out = shape(&mut fs, &clusters, &[]);
    let missing: Vec<_> = out
        .iter()
        .filter(|g| g.key.face == FaceId::MISSING)
        .collect();
    for g in &out {
        fs.rasterize(g.key).unwrap();
    }
    eprintln!("{} glyphs, missing {missing:?}", out.len());
    assert!(missing.is_empty());
}

/// Timings for the report: opening the primary face from a startup-cache
/// record (spec 6.2 step 1, target < 1 ms) and the direct family lookup
/// (step 2, fallback threshold 10 ms). Run with
/// `cargo test -p <crate> --release -- --ignored --nocapture measure`.
#[test]
#[ignore = "timing measurement on this machine's fonts"]
fn measure_primary_open_and_family_lookup() {
    use std::time::Instant;
    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }
    let family = std::env::var("MEASURE_FAMILY").unwrap_or_else(|_| "Noto Sans Mono".into());
    let cfg = FontConfig {
        families: vec![family.clone()],
        ..FontConfig::default()
    };
    // Step 2: one family lookup through fontique (fontconfig here).
    let t = Instant::now();
    let loc = crate::resolve::primary(Some(&family)).expect("family installed");
    let first_lookup = t.elapsed().as_secs_f64() * 1e3;
    let lookups: Vec<f64> = (0..10)
        .map(|_| {
            let t = Instant::now();
            crate::resolve::primary(Some(&family)).unwrap();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    let record = FaceRecord::from_path(&loc.0, loc.1, family.as_str()).unwrap();
    // Step 1: open from the record (stat, mmap, parse, metrics).
    let opens: Vec<f64> = (0..50)
        .map(|_| {
            let t = Instant::now();
            let fs = FontSystem::new(&cfg, Scale(1.25), Some(&record)).unwrap();
            std::hint::black_box(fs.metrics());
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    // Primary open plus shaping and rasterising one line (first glyphs).
    let first_glyphs: Vec<f64> = (0..20)
        .map(|_| {
            let t = Instant::now();
            let mut fs = FontSystem::new(&cfg, Scale(1.25), Some(&record)).unwrap();
            let out = shape(&mut fs, &clusters("user@host:~$ ls -la"), &[]);
            for g in &out {
                std::hint::black_box(fs.rasterize(g.key).unwrap());
            }
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    let mut discovery = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        let mut job = Discovery::spawn(&cfg);
        loop {
            if let Some(r) = job.try_take() {
                r.unwrap();
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        discovery.push(t.elapsed().as_secs_f64() * 1e3);
    }
    eprintln!("face: {}", loc.0.display());
    eprintln!(
        "family lookup: first {first_lookup:.2} ms, then median {:.2} ms (n=10)",
        median(lookups)
    );
    eprintln!(
        "open from record: median {:.3} ms (n=50)",
        median(opens.clone())
    );
    eprintln!(
        "open + shape + rasterise one prompt line: median {:.3} ms (n=20)",
        median(first_glyphs)
    );
    eprintln!("background discovery: {discovery:.1?} ms");
}
