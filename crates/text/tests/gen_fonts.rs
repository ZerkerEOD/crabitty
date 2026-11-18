//! Generator for the committed test fonts (spec 13.2): rectangular glyphs
//! with known metrics, a `liga` for `->`, a fallback face, COLRv0/COLRv1,
//! CBDT/CBLC and sbix colour glyphs. No third-party font data is involved.
//!
//! `cargo test -p <text crate> --test gen_fonts` checks that the committed
//! files in `testdata/fonts/` match what this generator produces. Run it with
//! `BLESS=1` to rewrite them after changing the generator.

use std::path::PathBuf;

use skrifa::raw::tables::glyf::CurvePoint;
use write_fonts::FontBuilder;
use write_fonts::tables::cmap::Cmap;
use write_fonts::tables::colr::{
    BaseGlyphList, BaseGlyphPaint, ColorLine, ColorStop, Colr, Extend, LayerList, Paint,
    PaintColrLayers, PaintGlyph, PaintLinearGradient, PaintSolid,
};
use write_fonts::tables::cpal::{ColorRecord, Cpal};
use write_fonts::tables::glyf::{Bbox, Contour, GlyfLocaBuilder, Glyph, SimpleGlyph};
use write_fonts::tables::gsub::{
    Gsub, Ligature, LigatureSet, LigatureSubstFormat1, SubstitutionLookup, SubstitutionLookupList,
};
use write_fonts::tables::head::{Head, MacStyle};
use write_fonts::tables::hhea::Hhea;
use write_fonts::tables::hmtx::{Hmtx, LongMetric};
use write_fonts::tables::layout::{
    CoverageTable, Feature, FeatureList, FeatureRecord, LangSys, Lookup, LookupFlag, Script,
    ScriptList, ScriptRecord,
};
use write_fonts::tables::maxp::Maxp;
use write_fonts::tables::name::{Name, NameRecord};
use write_fonts::tables::os2::{Os2, SelectionFlags};
use write_fonts::tables::post::Post;
use write_fonts::types::{
    F2Dot14, FWord, Fixed, GlyphId, GlyphId16, LongDateTime, NameId, Tag, UfWord,
};

/// A rectangle in font units: x0, y0, x1, y1.
type Rect = (i16, i16, i16, i16);

/// One glyph: advance, contours (each a rectangle; a second rectangle inside
/// the first is wound the other way and becomes a hole).
struct G {
    advance: u16,
    rects: Vec<Rect>,
}

fn rect_contour(r: Rect, clockwise: bool) -> Contour {
    let (x0, y0, x1, y1) = r;
    let pts = if clockwise {
        vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0)]
    } else {
        vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
    };
    Contour::from(
        pts.into_iter()
            .map(|(x, y)| CurvePoint::on_curve(x, y))
            .collect::<Vec<_>>(),
    )
}

fn glyph_of(g: &G) -> Glyph {
    if g.rects.is_empty() {
        return Glyph::Empty;
    }
    let mut bbox = Bbox {
        x_min: i16::MAX,
        y_min: i16::MAX,
        x_max: i16::MIN,
        y_max: i16::MIN,
    };
    let mut contours = Vec::new();
    for (i, r) in g.rects.iter().enumerate() {
        bbox.x_min = bbox.x_min.min(r.0);
        bbox.y_min = bbox.y_min.min(r.1);
        bbox.x_max = bbox.x_max.max(r.2);
        bbox.y_max = bbox.y_max.max(r.3);
        // Outer contours clockwise (TrueType convention), holes the other way.
        contours.push(rect_contour(*r, i == 0 || !inside(*r, g.rects[0])));
    }
    Glyph::Simple(SimpleGlyph {
        bbox,
        contours,
        instructions: Vec::new(),
        overlaps: false,
    })
}

fn inside(a: Rect, b: Rect) -> bool {
    a.0 > b.0 && a.1 > b.1 && a.2 < b.2 && a.3 < b.3
}

/// Vertical metrics and names of one generated face.
struct Face {
    family: &'static str,
    subfamily: &'static str,
    upem: u16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    weight: u16,
    underline: (i16, i16),
    strikeout: (i16, i16),
    glyphs: Vec<G>,
    cmap: Vec<(char, u16)>,
    /// Write `glyf`/`loca` (bitmap-only fonts have none).
    outlines: bool,
}

fn name_table(family: &str, subfamily: &str) -> Name {
    let full = format!("{family} {subfamily}");
    let ps = format!("{family}-{subfamily}");
    let entries = [
        (1u16, family.to_string()),
        (2, subfamily.to_string()),
        (4, full),
        (6, ps),
    ];
    let mut records: Vec<NameRecord> = entries
        .into_iter()
        .map(|(id, s)| NameRecord::new(3, 1, 0x409, NameId::new(id), s.into()))
        .collect();
    records.sort();
    Name::new(records)
}

fn build(face: &Face, extra: &mut dyn FnMut(&mut FontBuilder<'static>)) -> Vec<u8> {
    let num_glyphs = face.glyphs.len() as u16;
    let mut builder = FontBuilder::new();

    let mut x_min = 0i16;
    let mut y_min = 0i16;
    let mut x_max = 0i16;
    let mut y_max = 0i16;
    let mut loca_format = 0i16;
    if face.outlines {
        let mut glyf = GlyfLocaBuilder::new();
        for g in &face.glyphs {
            let glyph = glyph_of(g);
            if let Some(b) = glyph.bbox() {
                x_min = x_min.min(b.x_min);
                y_min = y_min.min(b.y_min);
                x_max = x_max.max(b.x_max);
                y_max = y_max.max(b.y_max);
            }
            glyf.add_glyph(&glyph).unwrap();
        }
        let (glyf, loca, format) = glyf.build();
        loca_format = format as i16;
        builder.add_table(&glyf).unwrap();
        builder.add_table(&loca).unwrap();
    }

    let mut head = Head::new(
        Fixed::from_f64(1.0),
        0,
        Default::default(),
        face.upem,
        LongDateTime::new(0),
        LongDateTime::new(0),
        x_min,
        y_min,
        x_max,
        y_max,
        if face.weight >= 700 {
            MacStyle::BOLD
        } else {
            MacStyle::empty()
        },
        8,
        loca_format,
    );
    head.flags = write_fonts::tables::head::Flags::BASELINE_AT_Y_0
        | write_fonts::tables::head::Flags::LSB_AT_X_0;
    builder.add_table(&head).unwrap();

    let max_adv = face.glyphs.iter().map(|g| g.advance).max().unwrap_or(0);
    let hhea = Hhea::new(
        FWord::new(face.ascender),
        FWord::new(face.descender),
        FWord::new(face.line_gap),
        UfWord::new(max_adv),
        FWord::new(0),
        FWord::new(0),
        FWord::new(x_max),
        1,
        0,
        0,
        num_glyphs,
    );
    builder.add_table(&hhea).unwrap();

    let metrics = face
        .glyphs
        .iter()
        .map(|g| LongMetric::new(g.advance, g.rects.first().map_or(0, |r| r.0)))
        .collect();
    builder.add_table(&Hmtx::new(metrics, Vec::new())).unwrap();

    let mut maxp = Maxp::new(num_glyphs);
    if face.outlines {
        maxp.max_points = Some(16);
        maxp.max_contours = Some(4);
        maxp.max_composite_points = Some(0);
        maxp.max_composite_contours = Some(0);
        maxp.max_zones = Some(1);
        maxp.max_twilight_points = Some(0);
        maxp.max_storage = Some(0);
        maxp.max_function_defs = Some(0);
        maxp.max_instruction_defs = Some(0);
        maxp.max_stack_elements = Some(0);
        maxp.max_size_of_instructions = Some(0);
        maxp.max_component_elements = Some(0);
        maxp.max_component_depth = Some(0);
    }
    builder.add_table(&maxp).unwrap();

    let cmap = Cmap::from_mappings(
        face.cmap
            .iter()
            .map(|&(c, g)| (c, GlyphId::new(u32::from(g)))),
    )
    .unwrap();
    builder.add_table(&cmap).unwrap();

    builder
        .add_table(&name_table(face.family, face.subfamily))
        .unwrap();

    let os2 = Os2 {
        x_avg_char_width: face.glyphs.get(2).map_or(0, |g| g.advance as i16),
        us_weight_class: face.weight,
        us_width_class: 5,
        y_strikeout_size: face.strikeout.1,
        y_strikeout_position: face.strikeout.0,
        fs_selection: if face.weight >= 700 {
            SelectionFlags::BOLD
        } else {
            SelectionFlags::REGULAR
        },
        us_first_char_index: 0x20,
        us_last_char_index: 0xFFFF,
        s_typo_ascender: face.ascender,
        s_typo_descender: face.descender,
        s_typo_line_gap: face.line_gap,
        us_win_ascent: face.ascender as u16,
        us_win_descent: (-face.descender) as u16,
        ul_code_page_range_1: Some(1),
        ul_code_page_range_2: Some(0),
        sx_height: Some(face.ascender / 2),
        s_cap_height: Some(face.ascender * 7 / 8),
        us_default_char: Some(0),
        us_break_char: Some(0x20),
        us_max_context: Some(2),
        ..Default::default()
    };
    builder.add_table(&os2).unwrap();

    let mut post = Post::new(
        Fixed::from_f64(0.0),
        FWord::new(face.underline.0),
        FWord::new(face.underline.1),
        1,
        0,
        0,
        0,
        0,
    );
    post.version = write_fonts::types::Version16Dot16::VERSION_3_0;
    builder.add_table(&post).unwrap();

    extra(&mut builder);
    builder.build()
}

/// A rectangle glyph whose height encodes the code point, so goldens can
/// tell glyphs apart.
fn ascii_glyph(c: u8, bold: bool) -> G {
    let h = 100 + i16::from((c - 0x21) % 7) * 100;
    let (x0, x1) = if bold { (50, 550) } else { (100, 500) };
    G {
        advance: 600,
        rects: vec![(x0, 0, x1, h)],
    }
}

/// Glyph ids in the TestMono faces.
mod mono {
    pub const SPACE: u16 = 1;
    /// `!` is 2, `~` is 95.
    pub const fn ascii(c: u8) -> u16 {
        (c - 0x21) as u16 + 2
    }
    pub const ACUTE: u16 = 96;
    pub const ARROW: u16 = 97;
    pub const BOX_H: u16 = 98;
}

fn test_mono(bold: bool) -> Vec<u8> {
    let mut glyphs = vec![
        G {
            advance: 600,
            rects: vec![(50, 0, 550, 700), (100, 50, 500, 650)],
        },
        G {
            advance: 600,
            rects: vec![],
        },
    ];
    let mut cmap = vec![(' ', mono::SPACE)];
    for c in 0x21u8..=0x7E {
        glyphs.push(ascii_glyph(c, bold));
        cmap.push((char::from(c), mono::ascii(c)));
    }
    // U+0301 COMBINING ACUTE ACCENT: zero advance, drawn left of the pen.
    glyphs.push(G {
        advance: 0,
        rects: vec![(-400, 600, -200, 700)],
    });
    cmap.push(('\u{301}', mono::ACUTE));
    // The `->` ligature: two cells wide.
    glyphs.push(G {
        advance: 1200,
        rects: vec![(100, 300, 1100, 400)],
    });
    // U+2500 from the font, to check that builtin drawing replaces it.
    glyphs.push(G {
        advance: 600,
        rects: vec![(0, 250, 600, 300)],
    });
    cmap.push(('\u{2500}', mono::BOX_H));
    assert_eq!(glyphs.len(), 99);

    let face = Face {
        family: "TestMono",
        subfamily: if bold { "Bold" } else { "Regular" },
        upem: 1000,
        ascender: 800,
        descender: -200,
        line_gap: 0,
        weight: if bold { 700 } else { 400 },
        underline: (-100, 50),
        strikeout: (300, 50),
        glyphs,
        cmap,
        outlines: true,
    };
    build(&face, &mut |b| {
        if !bold {
            b.add_table(&liga_gsub()).unwrap();
        }
    })
}

fn liga_gsub() -> Gsub {
    let lig = LigatureSubstFormat1::new(
        CoverageTable::from(vec![GlyphId16::new(mono::ascii(b'-'))]),
        vec![LigatureSet::new(vec![Ligature::new(
            GlyphId16::new(mono::ARROW),
            vec![GlyphId16::new(mono::ascii(b'>'))],
        )])],
    );
    let lookup = SubstitutionLookup::Ligature(Lookup::new(LookupFlag::empty(), vec![lig.into()]));
    let lang = LangSys::new(vec![0]);
    let scripts = ScriptList::new(vec![
        ScriptRecord::new(Tag::new(b"DFLT"), Script::new(Some(lang.clone()), vec![])),
        ScriptRecord::new(Tag::new(b"latn"), Script::new(Some(lang), vec![])),
    ]);
    let features = FeatureList::new(vec![FeatureRecord::new(
        Tag::new(b"liga"),
        Feature::new(None, vec![0]),
    )]);
    Gsub::new(scripts, features, SubstitutionLookupList::new(vec![lookup]))
}

/// A face with a different em size that covers Greek, one CJK ideograph and
/// `A`, and nothing else of ASCII.
fn test_fallback() -> Vec<u8> {
    let glyphs = vec![
        G {
            advance: 1229,
            rects: vec![(100, 0, 1129, 1400), (200, 100, 1029, 1300)],
        },
        G {
            advance: 1229,
            rects: vec![(200, 0, 1029, 1000)],
        },
        G {
            advance: 1229,
            rects: vec![(200, -400, 1029, 1400)],
        },
        G {
            advance: 2048,
            rects: vec![(100, -200, 1948, 1500)],
        },
        G {
            advance: 1229,
            rects: vec![(100, 0, 1129, 200)],
        },
    ];
    let face = Face {
        family: "TestFallback",
        subfamily: "Regular",
        upem: 2048,
        ascender: 1638,
        descender: -410,
        line_gap: 0,
        weight: 400,
        underline: (-200, 100),
        strikeout: (600, 100),
        glyphs,
        cmap: vec![('\u{3B1}', 1), ('\u{3B2}', 2), ('\u{4E2D}', 3), ('A', 4)],
        outlines: true,
    };
    build(&face, &mut |_| {})
}

/// An icon font in the Private Use Area: U+F0E7 one cell wide (600 of
/// 1000 units, like TestMono), U+F0001 (supplementary PUA) a solid
/// 1500-unit block, wider than two cells of TestMono at every size (like
/// the icons of a Nerd Font that is not a "Mono" variant), and `0` (600
/// wide, so the face's cell width is known).
fn test_symbols() -> Vec<u8> {
    let glyphs = vec![
        G {
            advance: 600,
            rects: vec![],
        },
        G {
            advance: 600,
            rects: vec![(50, 0, 550, 700)],
        },
        G {
            advance: 1500,
            rects: vec![(0, -100, 1500, 700)],
        },
        G {
            advance: 600,
            rects: vec![(100, 0, 500, 700)],
        },
    ];
    let face = Face {
        family: "TestSymbols",
        subfamily: "Regular",
        upem: 1000,
        ascender: 800,
        descender: -200,
        line_gap: 0,
        weight: 400,
        underline: (-100, 50),
        strikeout: (300, 50),
        glyphs,
        cmap: vec![('\u{F0E7}', 1), ('\u{F0001}', 2), ('0', 3)],
        outlines: true,
    };
    build(&face, &mut |_| {})
}

/// COLRv0 (U+2665) and COLRv1 (U+2600) glyphs.
fn test_colr() -> Vec<u8> {
    let full = (100, 0, 900, 800);
    let glyphs = vec![
        G {
            advance: 1000,
            rects: vec![(50, 0, 950, 800), (100, 50, 900, 750)],
        },
        // 1: COLRv0 base glyph (its outline is the monochrome fallback).
        G {
            advance: 1000,
            rects: vec![full],
        },
        // 2: lower half layer.
        G {
            advance: 1000,
            rects: vec![(100, 0, 900, 400)],
        },
        // 3: upper half layer.
        G {
            advance: 1000,
            rects: vec![(100, 400, 900, 800)],
        },
        // 4: COLRv1 base glyph.
        G {
            advance: 1000,
            rects: vec![full],
        },
    ];
    let face = Face {
        family: "TestColor",
        subfamily: "Regular",
        upem: 1000,
        ascender: 800,
        descender: -200,
        line_gap: 0,
        weight: 400,
        underline: (-100, 50),
        strikeout: (300, 50),
        glyphs,
        cmap: vec![('\u{2665}', 1), ('\u{2600}', 4)],
        outlines: true,
    };
    build(&face, &mut |b| {
        // Palette: red, blue, half-transparent green.
        let cpal = Cpal::new(
            3,
            1,
            3,
            Some(vec![
                ColorRecord::new(0, 0, 255, 255),
                ColorRecord::new(255, 0, 0, 255),
                ColorRecord::new(0, 255, 0, 128),
            ]),
            vec![0],
        );
        b.add_table(&cpal).unwrap();

        let mut colr = Colr::new(
            1,
            Some(vec![write_fonts::tables::colr::BaseGlyph::new(
                GlyphId16::new(1),
                0,
                2,
            )]),
            Some(vec![
                write_fonts::tables::colr::Layer::new(GlyphId16::new(2), 0),
                write_fonts::tables::colr::Layer::new(GlyphId16::new(3), 1),
            ]),
            2,
        );
        let one = F2Dot14::from_f32(1.0);
        let gradient = Paint::LinearGradient(PaintLinearGradient::new(
            ColorLine::new(
                Extend::Pad,
                2,
                vec![
                    ColorStop::new(F2Dot14::from_f32(0.0), 0, one),
                    ColorStop::new(one, 1, one),
                ],
            ),
            FWord::new(100),
            FWord::new(0),
            FWord::new(900),
            FWord::new(0),
            FWord::new(100),
            FWord::new(800),
        ));
        let layers = vec![
            Paint::Glyph(PaintGlyph::new(
                Paint::Solid(PaintSolid::new(2, one)),
                GlyphId16::new(2),
            )),
            Paint::Glyph(PaintGlyph::new(gradient, GlyphId16::new(3))),
        ];
        colr.layer_list = Some(LayerList::new(2, layers)).into();
        colr.base_glyph_list = Some(BaseGlyphList::new(
            1,
            vec![BaseGlyphPaint::new(
                GlyphId16::new(4),
                Paint::ColrLayers(PaintColrLayers::new(2, 0)),
            )],
        ))
        .into();
        b.add_table(&colr).unwrap();
    })
}

/// A 16x16 RGBA test picture: four quadrants (red, green, blue, white at
/// half alpha), or horizontal stripes when `stripes`.
fn picture(stripes: bool) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16 {
        for x in 0..16 {
            let px: [u8; 4] = if stripes {
                if (y / 4) % 2 == 0 {
                    [255, 128, 0, 255]
                } else {
                    [0, 0, 0, 0]
                }
            } else {
                match (x < 8, y < 8) {
                    (true, true) => [255, 0, 0, 255],
                    (false, true) => [0, 255, 0, 255],
                    (true, false) => [0, 0, 255, 255],
                    (false, false) => [255, 255, 255, 128],
                }
            };
            rgba.extend_from_slice(&px);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, 16, 16);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Balanced);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&rgba).unwrap();
    }
    out
}

fn bitmap_face(family: &'static str, c: char) -> Face {
    Face {
        family,
        subfamily: "Regular",
        upem: 1000,
        ascender: 800,
        descender: -200,
        line_gap: 0,
        weight: 400,
        underline: (-100, 50),
        strikeout: (300, 50),
        glyphs: vec![
            G {
                advance: 1000,
                rects: vec![],
            },
            G {
                advance: 1000,
                rects: vec![],
            },
        ],
        cmap: vec![(c, 1)],
        outlines: false,
    }
}

fn be16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

/// CBLC/CBDT version 3 with one 16 ppem strike holding glyph 1 as a format 17
/// (small metrics + PNG) image, indexed by an index subtable of format 1.
fn test_cbdt() -> Vec<u8> {
    let png = picture(false);
    let mut cbdt = Vec::new();
    be16(&mut cbdt, 3);
    be16(&mut cbdt, 0);
    let image_offset = cbdt.len() as u32;
    // smallGlyphMetrics: height, width, bearingX, bearingY, advance.
    cbdt.extend_from_slice(&[16, 16, 0, 13, 16]);
    be32(&mut cbdt, png.len() as u32);
    cbdt.extend_from_slice(&png);
    let image_len = cbdt.len() as u32 - image_offset;

    let mut cblc = Vec::new();
    be16(&mut cblc, 3);
    be16(&mut cblc, 0);
    be32(&mut cblc, 1); // numSizes
    let list_offset = 8 + 48;
    // IndexSubtableList: one record, then the format 1 subtable.
    let mut list = Vec::new();
    be16(&mut list, 1); // firstGlyphIndex
    be16(&mut list, 1); // lastGlyphIndex
    be32(&mut list, 8); // indexSubtableOffset from list start
    be16(&mut list, 1); // indexFormat
    be16(&mut list, 17); // imageFormat
    be32(&mut list, image_offset);
    be32(&mut list, 0); // sbitOffsets[0]
    be32(&mut list, image_len); // sbitOffsets[1]
    // BitmapSize record.
    be32(&mut cblc, list_offset);
    be32(&mut cblc, list.len() as u32);
    be32(&mut cblc, 1); // numberOfIndexSubtables
    be32(&mut cblc, 0); // colorRef
    // hori and vert SbitLineMetrics (12 bytes each).
    let line = [
        13u8,
        (-3i8) as u8,
        16,
        1,
        0,
        0,
        0,
        0,
        13,
        (-3i8) as u8,
        0,
        0,
    ];
    cblc.extend_from_slice(&line);
    cblc.extend_from_slice(&line);
    be16(&mut cblc, 1); // startGlyphIndex
    be16(&mut cblc, 1); // endGlyphIndex
    cblc.extend_from_slice(&[16, 16, 32, 1]); // ppemX, ppemY, bitDepth, flags
    assert_eq!(cblc.len() as u32, list_offset);
    cblc.extend_from_slice(&list);

    build(&bitmap_face("TestEmoji", '\u{1F600}'), &mut |b| {
        b.add_raw(Tag::new(b"CBLC"), cblc.clone());
        b.add_raw(Tag::new(b"CBDT"), cbdt.clone());
    })
}

/// sbix version 1 with one 16 ppem strike; glyph 1 is a PNG whose origin is
/// 3 pixels below the baseline.
fn test_sbix() -> Vec<u8> {
    let png = picture(true);
    let mut sbix = Vec::new();
    be16(&mut sbix, 1); // version
    be16(&mut sbix, 1); // flags
    be32(&mut sbix, 1); // numStrikes
    be32(&mut sbix, 12); // strikeOffsets[0]
    let mut strike = Vec::new();
    be16(&mut strike, 16); // ppem
    be16(&mut strike, 72); // ppi
    // glyphDataOffsets for 2 glyphs + 1.
    let data_start = 4 + 3 * 4;
    let glyph_len = 8 + png.len() as u32;
    be32(&mut strike, data_start);
    be32(&mut strike, data_start);
    be32(&mut strike, data_start + glyph_len);
    strike.extend_from_slice(&0i16.to_be_bytes());
    strike.extend_from_slice(&(-3i16).to_be_bytes());
    strike.extend_from_slice(b"png ");
    strike.extend_from_slice(&png);
    sbix.extend_from_slice(&strike);

    build(&bitmap_face("TestSbix", '\u{1F601}'), &mut |b| {
        b.add_raw(Tag::new(b"sbix"), sbix.clone());
    })
}

fn fonts() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("TestMono-Regular.ttf", test_mono(false)),
        ("TestMono-Bold.ttf", test_mono(true)),
        ("TestFallback-Regular.ttf", test_fallback()),
        ("TestColor-COLR.ttf", test_colr()),
        ("TestEmoji-CBDT.ttf", test_cbdt()),
        ("TestSbix-sbix.ttf", test_sbix()),
        ("TestSymbols-Regular.ttf", test_symbols()),
    ]
}

#[test]
fn committed_test_fonts_are_up_to_date() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/fonts");
    let bless = std::env::var_os("BLESS").is_some();
    let mut stale = Vec::new();
    for (name, bytes) in fonts() {
        let path = dir.join(name);
        if bless {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, &bytes).unwrap();
        } else if std::fs::read(&path).ok().as_deref() != Some(&bytes[..]) {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "stale test fonts {stale:?}: rerun this test with BLESS=1"
    );
}
