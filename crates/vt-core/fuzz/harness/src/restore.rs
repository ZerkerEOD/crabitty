//! `restore` target: an arbitrary [`SavedState`] decoded from structured
//! bytes into [`Terminal::restore_state`] (spec 7, `restore`; spec 8).
//!
//! Restore treats a snapshot as untrusted: it must never panic, and anything
//! it accepts must be a terminal that satisfies the structural invariants,
//! accepts further bytes and resizes, and saves to a state that restores
//! again to the same digest and the same saved state.
//!
//! The decoder biases toward plausible snapshots (correct version, sizes
//! near the declared geometry, mostly valid indices) so that inputs get past
//! the first validation checks and exercise the deeper ones.

use crabitty_vt_core::grid::{
    Attributes, Cell, CellFlags, Color, Hyperlink, HyperlinkId, LineAttr, LinkSpan, PromptKind,
    PromptMark, Row, Style, StyleId, Underline,
};
use crabitty_vt_core::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use crabitty_vt_core::parser::ParserMode;
use crabitty_vt_core::snapshot::{
    DeferredPayload, SAVED_STATE_VERSION, SaveOptions, SavedCharsets, SavedCursor, SavedGrid,
    SavedImage, SavedImageData, SavedImages, SavedLastPrint, SavedPlacement, SavedState,
    SavedUpload,
};
use crabitty_vt_core::term::{Charset, CursorShape, WorkingDirectory};
use crabitty_vt_core::{CONFORMANCE_REV, Config, Mode, Screen, Size, Terminal};

use crate::check::{self, Origin};
use crate::reader::Reader;

/// A small dimension, occasionally hostile.
fn dim(r: &mut Reader<'_>) -> u16 {
    match r.u8() {
        0xFF => u16::MAX,
        0xFE => 0,
        v => 1 + u16::from(v % 24),
    }
}

/// A count near `want`, occasionally off by a little or a lot.
fn count(r: &mut Reader<'_>, want: usize) -> usize {
    match r.u8() % 16 {
        0 => want + 1,
        1 => want.saturating_sub(1),
        2 => usize::from(r.u8()),
        _ => want,
    }
}

fn small(r: &mut Reader<'_>, n: u32) -> u16 {
    u16::try_from(r.below(n)).unwrap_or(0)
}

fn color(r: &mut Reader<'_>) -> Color {
    match r.u8() % 3 {
        0 => Color::Default,
        1 => Color::Palette(r.u8()),
        _ => Color::Rgb(r.u8(), r.u8(), r.u8()),
    }
}

fn style(r: &mut Reader<'_>) -> Style {
    let bits = r.u8();
    Style {
        fg: color(r),
        bg: color(r),
        underline_color: color(r),
        attributes: Attributes {
            bold: bits & 1 != 0,
            faint: bits & 2 != 0,
            italic: bits & 4 != 0,
            blink: bits & 8 != 0,
            inverse: bits & 16 != 0,
            invisible: bits & 32 != 0,
            strikethrough: bits & 64 != 0,
            overline: bits & 128 != 0,
        },
        underline: [
            Underline::None,
            Underline::Single,
            Underline::Double,
            Underline::Curly,
            Underline::Dotted,
            Underline::Dashed,
        ][usize::from(r.u8() % 6)],
    }
}

fn line_attr(v: u8) -> LineAttr {
    [
        LineAttr::Single,
        LineAttr::DoubleWidth,
        LineAttr::DoubleHeightTop,
        LineAttr::DoubleHeightBottom,
    ][usize::from(v % 4)]
}

fn string(r: &mut Reader<'_>, max: usize) -> String {
    let n = usize::from(r.u8()) % (max + 1);
    String::from_utf8_lossy(r.take(n)).into_owned()
}

fn link_id(r: &mut Reader<'_>, links: usize) -> HyperlinkId {
    let v = match r.u8() % 8 {
        0 => r.u32(),
        _ => 1 + r.below(u32::try_from(links.max(1)).unwrap_or(1)),
    };
    HyperlinkId::new(v).unwrap_or(HyperlinkId::new(1).unwrap_or_else(|| unreachable!()))
}

/// Decodes one row. Returns `None` when `Row::from_parts` rejects it (a
/// rejection is fine: restore must then never see it, and the fuzzer learns
/// to produce rows that pass).
fn row(r: &mut Reader<'_>, cols: usize, styles: usize, links: usize) -> Option<Row> {
    let n = count(r, cols);
    let mut cells = Vec::with_capacity(n.min(4096));
    let mode = r.u8();
    for _ in 0..n.min(4096) {
        let cell = match mode % 4 {
            // Blank rows are common in real snapshots.
            0 => Cell::EMPTY,
            1 => Cell::new(
                Some(char::from(0x20 + r.u8() % 0x5F)),
                StyleId(u32::from(r.u8()) % u32::try_from(styles.max(1)).unwrap_or(1)),
                CellFlags::NONE,
            ),
            _ => Cell::new(
                char::from_u32(r.u32() % 0x11_0000),
                StyleId(match r.u8() % 8 {
                    0 => r.u32(),
                    _ => u32::from(r.u8()) % u32::try_from(styles.max(1)).unwrap_or(1),
                }),
                CellFlags::from_bits(u16::from(r.u8() & 0x3F)),
            ),
        };
        cells.push(cell);
    }
    let flags = r.u8();
    let mut graphemes = Vec::new();
    for _ in 0..(flags >> 5) % 3 {
        graphemes.push((small(r, 64), string(r, 8)));
    }
    let mut spans = Vec::new();
    for _ in 0..(flags >> 3) % 3 {
        spans.push(LinkSpan {
            start: small(r, 64),
            end: small(r, 64),
            link: link_id(r, links),
        });
    }
    let mut marks = Vec::new();
    for _ in 0..(flags >> 1) % 3 {
        marks.push(PromptMark {
            kind: [
                PromptKind::PromptStart,
                PromptKind::CommandStart,
                PromptKind::OutputStart,
                PromptKind::CommandEnd,
            ][usize::from(r.u8() % 4)],
            col: small(r, 64),
            exit_code: r.bool().then(|| r.u32() as i32),
        });
    }
    Row::from_parts(
        cells,
        flags & 1 != 0,
        line_attr(r.u8()),
        graphemes,
        spans,
        marks,
    )
    .ok()
}

fn grid(r: &mut Reader<'_>, size: Size, links: usize, history: bool) -> SavedGrid {
    let nstyles = 1 + usize::from(r.u8() % 6);
    let mut styles = vec![Style::DEFAULT];
    styles.extend((1..nstyles).map(|_| style(r)));
    let rows = count(r, usize::from(size.rows)).min(256);
    let cols = usize::from(size.cols);
    let active = (0..rows)
        .map(|_| row(r, cols, nstyles, links).unwrap_or_else(|| Row::new(size.cols.max(1))))
        .collect();
    let nhist = if history { usize::from(r.u8() % 8) } else { 0 };
    let history = (0..nhist)
        .map(|_| row(r, cols, nstyles, links).unwrap_or_else(|| Row::new(size.cols.max(1))))
        .collect();
    SavedGrid {
        styles,
        history,
        history_omitted: u64::from(r.u8() % 4),
        oldest_row_id: u64::from(r.u16()),
        active,
        geometry_epoch: u64::from(r.u8()),
    }
}

fn charset(v: u8) -> Charset {
    [
        Charset::Ascii,
        Charset::DecSpecialGraphics,
        Charset::Uk,
        Charset::DecSupplemental,
        Charset::DecTechnical,
    ][usize::from(v % 5)]
}

fn charsets(r: &mut Reader<'_>) -> SavedCharsets {
    SavedCharsets {
        g: [
            charset(r.u8()),
            charset(r.u8()),
            charset(r.u8()),
            charset(r.u8()),
        ],
        gl: r.u8() % 5,
        gr: r.u8() % 5,
        single_shift: match r.u8() % 4 {
            0 => Some(2),
            1 => Some(3),
            2 => Some(r.u8()),
            _ => None,
        },
    }
}

fn cursor(r: &mut Reader<'_>, size: Size, links: usize) -> SavedCursor {
    SavedCursor {
        row: if r.u8() & 7 == 0 {
            r.u16()
        } else {
            small(r, u32::from(size.rows.max(1)))
        },
        col: if r.u8() & 7 == 0 {
            r.u16()
        } else {
            small(r, u32::from(size.cols.max(1)))
        },
        pending_wrap: r.bool(),
        style: style(r),
        protected: r.bool(),
        hyperlink: match r.u8() % 4 {
            0 => Some(r.u32()),
            1 => Some(1 + r.below(u32::try_from(links.max(1)).unwrap_or(1))),
            _ => None,
        },
        charsets: charsets(r),
        origin: r.bool(),
    }
}

fn mode(r: &mut Reader<'_>) -> (Mode, bool) {
    let m = match r.u8() % 4 {
        0 => Mode::Ansi(u16::from(r.u8() % 24)),
        1 => Mode::Dec(r.u16()),
        _ => Mode::Dec(
            [
                1, 2, 3, 5, 6, 7, 25, 47, 66, 67, 69, 1000, 1002, 1003, 1004, 1006, 1007, 1049,
                2004, 2026,
            ][usize::from(r.u8() % 20)],
        ),
    };
    (m, r.bool())
}

fn rgb(r: &mut Reader<'_>) -> crabitty_vt_core::grid::Rgb {
    crabitty_vt_core::grid::Rgb::new(r.u8(), r.u8(), r.u8())
}

/// Decodes a [`SavedState`].
pub fn decode(r: &mut Reader<'_>) -> SavedState {
    let flags = r.u8();
    let size = Size::new(dim(r), dim(r));
    let nlinks = usize::from(r.u8() % 4);
    let hyperlinks = (0..nlinks)
        .map(|_| {
            let id = r.bool().then(|| string(r, 8));
            Hyperlink::new(id, string(r, 32))
        })
        .collect();
    let primary = grid(r, size, nlinks, true);
    let alternate = (flags & 2 != 0).then(|| grid(r, size, nlinks, false));
    let tab_n = usize::from(r.u8() % 8);
    let kitty_n = [usize::from(r.u8() % 20), usize::from(r.u8() % 20)];
    // Read inside the literal below, in field order.
    let shape_byte;
    SavedState {
        version: if flags & 0x80 != 0 {
            r.u32()
        } else {
            SAVED_STATE_VERSION
        },
        conformance_rev: if flags & 0x40 != 0 {
            r.u32()
        } else {
            CONFORMANCE_REV
        },
        size,
        active_screen: if flags & 4 != 0 {
            Screen::Alternate
        } else {
            Screen::Primary
        },
        primary,
        alternate,
        cursor: cursor(r, size, nlinks),
        saved_cursors: [
            r.bool().then(|| cursor(r, size, nlinks)),
            r.bool().then(|| cursor(r, size, nlinks)),
        ],
        charsets: charsets(r),
        modes: (0..r.u8() % 6).map(|_| mode(r)).collect(),
        saved_modes: (0..r.u8() % 4).map(|_| mode(r)).collect(),
        margins: [r.u16() % 32, r.u16() % 32, r.u16() % 32, r.u16() % 32],
        tab_stops: (0..tab_n).map(|_| small(r, 128)).collect(),
        // One byte for shape and flag (keeps the committed inputs' layout):
        // low bits the shape, bit 7 clear = chosen (mostly valid).
        cursor_shape: {
            shape_byte = r.u8();
            [CursorShape::Block, CursorShape::Underline, CursorShape::Bar]
                [usize::from(shape_byte % 3)]
        },
        cursor_shape_chosen: shape_byte & 0x80 == 0,
        cursor_blink: r.bool(),
        title: string(r, 32),
        icon_title: string(r, 8),
        title_stack: (0..r.u8() % 12)
            .map(|_| (string(r, 4), string(r, 4)))
            .collect(),
        palette_overrides: (0..r.u8() % 4).map(|_| (r.u8(), rgb(r))).collect(),
        foreground_override: r.bool().then(|| rgb(r)),
        background_override: r.bool().then(|| rgb(r)),
        cursor_color_override: r.bool().then(|| rgb(r)),
        kitty_keyboard: [
            (0..kitty_n[0])
                .map(|_| KittyKeyboardFlags(r.u8()))
                .collect(),
            (0..kitty_n[1])
                .map(|_| KittyKeyboardFlags(r.u8()))
                .collect(),
        ],
        modify_other_keys: r.u8() % 4,
        hyperlinks,
        working_directory: r.bool().then(|| WorkingDirectory {
            host: r.bool().then(|| string(r, 8)),
            path: string(r, 32),
        }),
        eight_bit_replies: r.bool(),
        ambiguous_wide: r.bool(),
        mouse_tracking: [
            MouseTracking::Off,
            MouseTracking::X10,
            MouseTracking::Normal,
            MouseTracking::ButtonEvent,
            MouseTracking::AnyEvent,
        ][usize::from(r.u8() % 5)],
        mouse_encoding: [
            MouseEncoding::Default,
            MouseEncoding::Utf8,
            MouseEncoding::Sgr,
            MouseEncoding::Urxvt,
            MouseEncoding::SgrPixels,
        ][usize::from(r.u8() % 5)],
        conformance_level: match r.u8() % 8 {
            0 => r.u16(),
            v => 60 + u16::from(v),
        },
        protection: r.u8() % 4,
        attr_change_rect: r.bool(),
        last_print: r.bool().then(|| SavedLastPrint {
            row: small(r, u32::from(size.rows.max(1))),
            col: small(r, u32::from(size.cols.max(1))),
            grapheme_state: if r.bool() {
                r.u32()
            } else {
                u32::from(r.u8() % 16)
            },
        }),
        last_char: r
            .bool()
            .then(|| char::from_u32(r.u32() % 0x11_0000))
            .flatten(),
        parser_mode: if r.bool() {
            ParserMode::Vt52
        } else {
            ParserMode::Ansi
        },
        parser_tail: {
            let n = usize::from(r.u8() % 32);
            r.take(n).to_vec()
        },
        parser_discarding: r.bool(),
        // Read last so the bytes earlier fields consume are unchanged.
        special_color_overrides: [(); 5].map(|()| r.bool().then(|| rgb(r))),
        // Images after everything older inputs already decode.
        images: images(r, size),
    }
}

/// Mostly plausible saved images (inline-images spec 7.5).
fn images(r: &mut Reader<'_>, size: Size) -> SavedImages {
    let n = usize::from(r.u8() % 4);
    let images: Vec<SavedImage> = (0..n)
        .map(|_| {
            let (w, h) = (1 + r.below(6), 1 + r.below(6));
            let data = match r.u8() % 7 {
                0 => SavedImageData::Failed,
                1 => SavedImageData::Decoded(vec![r.u8(); (w * h * 4) as usize]),
                2 => SavedImageData::Encoded {
                    format: 24,
                    zlib: false,
                    bytes: vec![r.u8(); (w * h * 3) as usize],
                },
                3 => SavedImageData::Encoded {
                    format: [24, 32, 100, 7][r.below(4) as usize],
                    zlib: r.bool(),
                    bytes: {
                        let n = usize::from(r.u8() % 40);
                        r.take(n).to_vec()
                    },
                },
                // Data that arrives later (version 6): mostly plausible.
                4 => SavedImageData::Deferred {
                    tag: u64::from(r.u8() % 4),
                    payload: DeferredPayload::Rgba,
                    len: if r.u8() == 0xFF {
                        u64::from(r.u32())
                    } else {
                        u64::from(w * h * 4)
                    },
                },
                5 => SavedImageData::Deferred {
                    tag: u64::from(r.u8() % 4),
                    payload: DeferredPayload::Encoded {
                        format: [24, 32, 100, 7][r.below(4) as usize],
                        zlib: r.bool(),
                    },
                    len: match r.u8() % 4 {
                        0 => u64::from(w * h * 3),
                        1 => u64::from(w * h * 4),
                        2 => u64::from(r.u32()),
                        _ => u64::from(r.u8()),
                    },
                },
                _ => SavedImageData::Decoded({
                    let n = usize::from(r.u8());
                    r.take(n).to_vec()
                }),
            };
            let last_use = u64::from(r.u8());
            // The charge (version 6): the pixels plus the payload held, the
            // honest value; sometimes a little more (a payload since
            // decoded), 0 or arbitrary.
            let held = match &data {
                SavedImageData::Encoded { bytes, .. } => bytes.len() as u64,
                SavedImageData::Deferred {
                    payload: DeferredPayload::Encoded { .. },
                    len,
                    ..
                } => *len,
                _ => 0,
            };
            let honest = u64::from(w * h * 4).saturating_add(held);
            let charge = match r.u8() % 8 {
                0 => 0,
                1 => u64::from(r.u32()),
                2 => honest + u64::from(r.u8()),
                _ => honest,
            };
            SavedImage {
                id: r.below(4),
                number: r.below(3),
                width: w,
                height: h,
                data,
                last_use,
                charge,
            }
        })
        .collect();
    let placement = |r: &mut Reader<'_>| SavedPlacement {
        image: r.below(n as u32 + 1),
        id: r.below(3),
        row: i64::from(r.u8() as i8) % (i64::from(size.rows.max(1)) + 4),
        col: small(r, u32::from(size.cols.max(1)) + 1),
        cols: 1 + r.below(4) as u16,
        rows: 1 + r.below(4) as u16,
        clip_top: r.below(2) as u16,
        clip_bottom: r.below(2) as u16,
        dest: [r.below(8), r.below(8), 1 + r.below(30), 1 + r.below(30)],
        cell: (r.below(12) as u16, 1 + r.below(20) as u16),
        src: [0, 0, 1 + r.below(3), 1 + r.below(3)],
        z: i32::from(r.u8() as i8),
        seq: u64::from(r.u8() % 8),
    };
    let n0 = r.u8() % 4;
    let p0 = (0..n0).map(|_| placement(r)).collect();
    let n1 = r.u8() % 3;
    let p1 = (0..n1).map(|_| placement(r)).collect();
    let upload = r.bool().then(|| SavedUpload {
        control: [&b"a=T,f=24,s=1,v=1,m=1"[..], b"a=q,m=1", b"a=d", b"i=x"][r.below(4) as usize]
            .to_vec(),
        bytes: {
            let n = usize::from(r.u8() % 8);
            r.take(n).to_vec()
        },
        carry: {
            let n = usize::from(r.u8() % 5);
            r.take(n).to_vec()
        },
        padded: r.bool(),
        error: r.bool().then(|| "EINVAL:invalid base64 data".to_owned()),
    });
    SavedImages {
        images,
        placements: [p0, p1],
        upload,
        tick: u64::from(r.u8()),
        seq: u64::from(r.u8() % 10),
    }
}

/// Target body: decode a state, restore it, and if accepted check it, feed
/// the remaining bytes, resize, and round-trip it again.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let saved = decode(&mut r);
    let mut config = Config::default();
    config.limits.scrollback_rows = 16;
    let Ok(mut t) = Terminal::restore_state(&saved, config.clone()) else {
        return;
    };
    check::terminal(&t, Origin::Restored);
    let resave = t.save_state(&SaveOptions::default());
    let again = Terminal::restore_state(&resave, config)
        .unwrap_or_else(|e| panic!("restore of a restored terminal's save failed: {e}"));
    assert_eq!(again.digest(), t.digest(), "digest changed by re-save");
    assert_eq!(
        again.save_state(&SaveOptions::default()),
        resave,
        "save(restore(save(t))) != save(t)"
    );
    t.advance(r.rest());
    let _ = check::drain(&mut t);
    check::terminal(&t, Origin::Restored);
    t.resize(Size::new(7, 3));
    check::terminal(&t, Origin::Restored);
}
