//! The snapshot section container (spec 6.5, ADR 0115 option 3) and
//! history pages (spec 6.6). Normative byte layout: `WIRE.md`.
//!
//! Container: magic `HMSS`, container version 1, then sections `{id: u8,
//! flags: u8 (bit 0 critical), len: varint, body}` in increasing id order;
//! unknown non-critical sections are skipped, an unknown critical one
//! refuses the snapshot.
//!
//! Decoding treats the bytes as hostile: every count is checked against the
//! bytes left before anything is reserved, rows are rebuilt with
//! `Row::from_parts` (which validates them), and the cells a container may
//! expand to are capped (run-length encoding would otherwise let a small
//! container describe a huge grid): `Limits::snapshot_bytes / 2` cells for a
//! snapshot (16 Mi cells, 128 MiB, at the default), `history_rows ×
//! MAX_COLS` for a page. The engine-level validation of the state is
//! `Terminal::restore_state`'s, which the receiver runs.

mod bytes;

use hermitty_vt_core::EngineParams;
use hermitty_vt_core::config::{C1Policy, ImageLimits, Limits as VtLimits, MAX_COLS, MAX_ROWS};
use hermitty_vt_core::grid::{
    Attributes, Cell, CellFlags, Color, Hyperlink, HyperlinkId, LineAttr, LinkSpan, PromptKind,
    PromptMark, Rgb, Row, Screen, Size, Style, StyleId, Underline,
};
use hermitty_vt_core::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use hermitty_vt_core::parser::ParserMode;
use hermitty_vt_core::snapshot::{
    DeferredPayload, SavedCharsets, SavedCursor, SavedGrid, SavedHistoryPage, SavedImage,
    SavedImageData, SavedImages, SavedLastPrint, SavedPlacement, SavedState, SavedUpload,
};
use hermitty_vt_core::term::{Charset, CursorShape, Mode, WorkingDirectory};

use crate::{Limits, ProtoError};
use bytes::{R, Rd, W, bad};

/// The container's magic.
pub const MAGIC: [u8; 4] = *b"HMSS";
/// The container's version.
pub const CONTAINER_VERSION: u8 = 1;

/// Section ids (spec 6.5). 0x23 to 0x2F stay reserved (Sixel, iTerm2).
pub mod section {
    /// Header: saved-state version, conformance revision, size, active
    /// screen, geometry epoch, oldest row id, rows of history on the daemon.
    pub const HEADER: u8 = 0x01;
    /// Every non-grid field of `SavedState`.
    pub const EXECUTOR: u8 = 0x02;
    /// Hyperlinks.
    pub const HYPERLINKS: u8 = 0x03;
    /// Primary grid.
    pub const PRIMARY: u8 = 0x04;
    /// Alternate grid.
    pub const ALTERNATE: u8 = 0x05;
    /// Engine parameters (critical).
    pub const ENGINE_PARAMS: u8 = 0x06;
    /// Images: metadata and blob references.
    pub const IMAGES: u8 = 0x20;
    /// Placements.
    pub const PLACEMENTS: u8 = 0x21;
    /// Transmission in progress.
    pub const UPLOAD: u8 = 0x22;
    /// Stream binding (`seq`, `input_ack`).
    pub const STREAM: u8 = 0x30;
    /// History page: geometry epoch, first row, rows older still.
    pub const PAGE: u8 = 0x40;
    /// History page: style table and rows, oldest first.
    pub const PAGE_ROWS: u8 = 0x41;
    /// Section flag bit 0: an unknown section with it refuses the snapshot.
    pub const FLAG_CRITICAL: u8 = 1;
}

/// A reference to image pixel data sent as a blob (spec 6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobRef {
    /// SHA-256 of the bytes.
    pub sha256: [u8; 32],
    /// Length in bytes.
    pub len: u64,
}

/// What to put in a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Newest history rows to include; `None`: all.
    pub history_rows: Option<usize>,
    /// Inline image pixels in the container instead of blob references
    /// (persistence; never on the wire).
    pub inline_images: bool,
    /// The stream position the state reflects.
    pub seq: u64,
    /// The last input sequence written to the PTY.
    pub input_ack: u32,
}

/// An encoded snapshot and the blobs it references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Encoded {
    /// Container bytes.
    pub bytes: Vec<u8>,
    /// Blobs in reference order (index = `Deferred` tag on decode).
    pub blobs: Vec<(BlobRef, Vec<u8>)>,
}

/// A decoded snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// The state; images sent as blob references are
    /// `SavedImageData::Deferred` with `tag` = index into `blobs` (images
    /// sent inline keep their data).
    pub state: SavedState,
    /// The daemon engine's parameters (section 0x06).
    pub params: EngineParams,
    /// Blobs to fetch or wait for.
    pub blobs: Vec<BlobRef>,
    /// Stream position.
    pub seq: u64,
    /// Input acknowledged.
    pub input_ack: u32,
    /// History rows the daemon holds for this pane.
    pub history_on_daemon: u64,
}

/// SHA-256 of a blob (complete).
#[must_use]
pub fn blob_ref(bytes: &[u8]) -> BlobRef {
    use sha2::Digest;
    BlobRef {
        sha256: sha2::Sha256::digest(bytes).into(),
        len: bytes.len() as u64,
    }
}

// ------------------------------------------------------------------ container

fn container() -> W {
    let mut w = W::default();
    w.0.extend_from_slice(&MAGIC);
    w.u8(CONTAINER_VERSION);
    w
}

fn section(out: &mut W, id: u8, body: &W) {
    out.u8(id);
    out.u8(section::FLAG_CRITICAL);
    out.bytes(&body.0);
}

/// Splits a container into its known sections (`known` lists the ids this
/// reader understands), checking magic, version, order and criticality.
fn sections<'a>(b: &'a [u8], known: &[u8]) -> R<Vec<(u8, &'a [u8])>> {
    let mut r = Rd::new(b);
    if r.take(4).ok() != Some(&MAGIC[..]) {
        return bad("magic");
    }
    if r.u8()? != CONTAINER_VERSION {
        return bad("container version");
    }
    let mut out = Vec::new();
    let mut last: Option<u8> = None;
    while !r.done() {
        let id = r.u8()?;
        let flags = r.u8()?;
        let body = {
            let n = r.usize()?;
            r.take(n)?
        };
        if last.is_some_and(|l| id <= l) {
            return bad("section order");
        }
        last = Some(id);
        if known.contains(&id) {
            out.push((id, body));
        } else if flags & section::FLAG_CRITICAL != 0 {
            return bad("unknown critical section");
        }
    }
    Ok(out)
}

fn find<'a>(secs: &[(u8, &'a [u8])], id: u8) -> Option<&'a [u8]> {
    secs.iter().find(|(i, _)| *i == id).map(|(_, b)| *b)
}

fn need<'a>(secs: &[(u8, &'a [u8])], id: u8) -> R<Rd<'a>> {
    find(secs, id).map(Rd::new).ok_or(ProtoError::Snapshot("missing section"))
}

// ------------------------------------------------------------------ small types

fn w_color(w: &mut W, c: Color) {
    match c {
        Color::Default => w.u8(0),
        Color::Palette(i) => {
            w.u8(1);
            w.u8(i);
        }
        Color::Rgb(r, g, b) => {
            w.u8(2);
            w.u8(r);
            w.u8(g);
            w.u8(b);
        }
    }
}

fn r_color(r: &mut Rd<'_>) -> R<Color> {
    Ok(match r.u8()? {
        0 => Color::Default,
        1 => Color::Palette(r.u8()?),
        2 => Color::Rgb(r.u8()?, r.u8()?, r.u8()?),
        _ => return bad("colour"),
    })
}

fn w_style(w: &mut W, s: &Style) {
    w_color(w, s.fg);
    w_color(w, s.bg);
    w_color(w, s.underline_color);
    let a = s.attributes;
    let bits = [
        a.bold,
        a.faint,
        a.italic,
        a.blink,
        a.inverse,
        a.invisible,
        a.strikethrough,
        a.overline,
    ]
    .iter()
    .enumerate()
    .fold(0u8, |acc, (i, on)| acc | (u8::from(*on) << i));
    w.u8(bits);
    w.u8(match s.underline {
        Underline::None => 0,
        Underline::Single => 1,
        Underline::Double => 2,
        Underline::Curly => 3,
        Underline::Dotted => 4,
        Underline::Dashed => 5,
    });
}

fn r_style(r: &mut Rd<'_>) -> R<Style> {
    let fg = r_color(r)?;
    let bg = r_color(r)?;
    let underline_color = r_color(r)?;
    let b = r.u8()?;
    let bit = |i: u8| b & (1 << i) != 0;
    let attributes = Attributes {
        bold: bit(0),
        faint: bit(1),
        italic: bit(2),
        blink: bit(3),
        inverse: bit(4),
        invisible: bit(5),
        strikethrough: bit(6),
        overline: bit(7),
    };
    let underline = match r.u8()? {
        0 => Underline::None,
        1 => Underline::Single,
        2 => Underline::Double,
        3 => Underline::Curly,
        4 => Underline::Dotted,
        5 => Underline::Dashed,
        _ => return bad("underline"),
    };
    Ok(Style {
        fg,
        bg,
        underline_color,
        attributes,
        underline,
    })
}

fn w_styles(w: &mut W, s: &[Style]) {
    w.usize(s.len());
    for x in s {
        w_style(w, x);
    }
}

fn r_styles(r: &mut Rd<'_>) -> R<Vec<Style>> {
    // A style is at least 5 bytes.
    let n = r.count(5)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(r_style(r)?);
    }
    Ok(v)
}

fn w_rgb(w: &mut W, c: Rgb) {
    w.u8(c.r);
    w.u8(c.g);
    w.u8(c.b);
}

fn r_rgb(r: &mut Rd<'_>) -> R<Rgb> {
    Ok(Rgb::new(r.u8()?, r.u8()?, r.u8()?))
}

fn w_hyperlinks(w: &mut W, links: &[Hyperlink]) {
    w.usize(links.len());
    for l in links {
        w.opt(l.id(), |w, id| w.str(id));
        w.str(l.uri());
    }
}

fn r_hyperlinks(r: &mut Rd<'_>) -> R<Vec<Hyperlink>> {
    let n = r.count(2)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let id = r.opt(Rd::str)?;
        v.push(Hyperlink::new(id, r.str()?));
    }
    Ok(v)
}

fn charset_code(c: Charset) -> u8 {
    match c {
        Charset::Ascii => 0,
        Charset::DecSpecialGraphics => 1,
        Charset::Uk => 2,
        Charset::DecSupplemental => 3,
        Charset::DecTechnical => 4,
    }
}

fn r_charset(r: &mut Rd<'_>) -> R<Charset> {
    Ok(match r.u8()? {
        0 => Charset::Ascii,
        1 => Charset::DecSpecialGraphics,
        2 => Charset::Uk,
        3 => Charset::DecSupplemental,
        4 => Charset::DecTechnical,
        _ => return bad("charset"),
    })
}

fn w_charsets(w: &mut W, c: &SavedCharsets) {
    for g in c.g {
        w.u8(charset_code(g));
    }
    w.u8(c.gl);
    w.u8(c.gr);
    w.opt(c.single_shift, W::u8);
}

fn r_charsets(r: &mut Rd<'_>) -> R<SavedCharsets> {
    Ok(SavedCharsets {
        g: [r_charset(r)?, r_charset(r)?, r_charset(r)?, r_charset(r)?],
        gl: r.u8()?,
        gr: r.u8()?,
        single_shift: r.opt(Rd::u8)?,
    })
}

fn w_cursor(w: &mut W, c: &SavedCursor) {
    w.var(c.row.into());
    w.var(c.col.into());
    w.bool(c.pending_wrap);
    w_style(w, &c.style);
    w.bool(c.protected);
    w.opt(c.hyperlink, |w, v| w.var(v.into()));
    w_charsets(w, &c.charsets);
    w.bool(c.origin);
}

fn r_cursor(r: &mut Rd<'_>) -> R<SavedCursor> {
    Ok(SavedCursor {
        row: r.u16()?,
        col: r.u16()?,
        pending_wrap: r.bool()?,
        style: r_style(r)?,
        protected: r.bool()?,
        hyperlink: r.opt(Rd::u32)?,
        charsets: r_charsets(r)?,
        origin: r.bool()?,
    })
}

fn w_modes(w: &mut W, m: &[(Mode, bool)]) {
    w.usize(m.len());
    for (mode, on) in m {
        match mode {
            Mode::Ansi(n) => {
                w.u8(0);
                w.var((*n).into());
            }
            Mode::Dec(n) => {
                w.u8(1);
                w.var((*n).into());
            }
        }
        w.bool(*on);
    }
}

fn r_modes(r: &mut Rd<'_>) -> R<Vec<(Mode, bool)>> {
    let n = r.count(3)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let mode = match r.u8()? {
            0 => Mode::Ansi(r.u16()?),
            1 => Mode::Dec(r.u16()?),
            _ => return bad("mode"),
        };
        v.push((mode, r.bool()?));
    }
    Ok(v)
}

fn w_opt_rgb(w: &mut W, c: Option<Rgb>) {
    w.opt(c, w_rgb);
}

fn r_opt_rgb(r: &mut Rd<'_>) -> R<Option<Rgb>> {
    r.opt(r_rgb)
}

// ------------------------------------------------------------------ rows and grids

fn line_attr_code(a: LineAttr) -> u8 {
    match a {
        LineAttr::Single => 0,
        LineAttr::DoubleWidth => 1,
        LineAttr::DoubleHeightTop => 2,
        LineAttr::DoubleHeightBottom => 3,
    }
}

fn cell_content(c: Cell) -> u64 {
    u64::from(c.ch().map_or(0, u32::from)) | (u64::from(c.flags().bits()) << 21)
}

fn w_row(w: &mut W, row: &Row) {
    w.u8(u8::from(row.wrapped()) | (line_attr_code(row.line_attr()) << 1));
    let cells = row.cells();
    w.usize(cells.len());
    // Runs of equal cells: `run << 1 | style changed`, the content, and
    // the style id only when it differs from the previous run's (the
    // first run's previous style is 0).
    let mut i = 0;
    let mut style = 0u32;
    while i < cells.len() {
        let c = cells[i];
        let run = cells[i..].iter().take_while(|x| **x == c).count();
        let changed = c.style_id().0 != style;
        w.var(((run as u64) << 1) | u64::from(changed));
        w.var(cell_content(c));
        if changed {
            style = c.style_id().0;
            w.var(style.into());
        }
        i += run;
    }
    let g: Vec<(u16, &str)> = row.graphemes().collect();
    w.usize(g.len());
    for (col, s) in g {
        w.var(col.into());
        w.str(s);
    }
    let links = row.hyperlink_spans();
    w.usize(links.len());
    for s in links {
        w.var(s.start.into());
        w.var(s.end.into());
        w.var(s.link.get().into());
    }
    let marks = row.prompt_marks();
    w.usize(marks.len());
    for m in marks {
        w.u8(match m.kind {
            PromptKind::PromptStart => 0,
            PromptKind::CommandStart => 1,
            PromptKind::OutputStart => 2,
            PromptKind::CommandEnd => 3,
        });
        w.var(m.col.into());
        w.opt(m.exit_code, |w, e| w.zig(e.into()));
    }
}

/// Cells a decode may still produce.
struct Budget(u64);

impl Budget {
    fn take(&mut self, n: usize) -> R<()> {
        match self.0.checked_sub(n as u64) {
            Some(rest) => {
                self.0 = rest;
                Ok(())
            }
            None => bad("too many cells"),
        }
    }
}

fn r_row(r: &mut Rd<'_>, budget: &mut Budget) -> R<Row> {
    let flags = r.u8()?;
    if flags & !0b111 != 0 {
        return bad("row flags");
    }
    let wrapped = flags & 1 != 0;
    let line_attr = match flags >> 1 {
        0 => LineAttr::Single,
        1 => LineAttr::DoubleWidth,
        2 => LineAttr::DoubleHeightTop,
        _ => LineAttr::DoubleHeightBottom,
    };
    let n = r.usize()?;
    if n == 0 || n > usize::from(MAX_COLS) {
        return bad("row width");
    }
    budget.take(n)?;
    let mut cells = Vec::with_capacity(n);
    let mut style = StyleId(0);
    while cells.len() < n {
        let head = r.var()?;
        let run = usize::try_from(head >> 1).unwrap_or(usize::MAX);
        if run == 0 || run > n - cells.len() {
            return bad("cell run");
        }
        let content = r.var()?;
        let scalar = (content & 0x1F_FFFF) as u32;
        let flag_bits = content >> 21;
        if flag_bits > 0x7FF {
            return bad("cell flags");
        }
        let ch = match scalar {
            0 => None,
            s => Some(char::from_u32(s).ok_or(ProtoError::Snapshot("cell character"))?),
        };
        if head & 1 != 0 {
            let id = StyleId(r.u32()?);
            if id == style {
                // Canonical: a change bit names a different style.
                return bad("style change");
            }
            style = id;
        }
        let cell = Cell::new(ch, style, CellFlags::from_bits(flag_bits as u16));
        cells.extend(std::iter::repeat_n(cell, run));
    }
    let gn = r.count(2)?;
    let mut graphemes = Vec::with_capacity(gn);
    for _ in 0..gn {
        graphemes.push((r.u16()?, r.str()?));
    }
    let ln = r.count(3)?;
    let mut links = Vec::with_capacity(ln);
    for _ in 0..ln {
        let start = r.u16()?;
        let end = r.u16()?;
        let link = HyperlinkId::new(r.u32()?).ok_or(ProtoError::Snapshot("link id"))?;
        links.push(LinkSpan { start, end, link });
    }
    let mn = r.count(3)?;
    let mut marks = Vec::with_capacity(mn);
    for _ in 0..mn {
        let kind = match r.u8()? {
            0 => PromptKind::PromptStart,
            1 => PromptKind::CommandStart,
            2 => PromptKind::OutputStart,
            3 => PromptKind::CommandEnd,
            _ => return bad("mark kind"),
        };
        let col = r.u16()?;
        let exit_code = r.opt(Rd::i32)?;
        marks.push(PromptMark {
            kind,
            col,
            exit_code,
        });
    }
    Row::from_parts(cells, wrapped, line_attr, graphemes, links, marks)
        .or_else(|_| bad("row"))
}

/// Styles, active rows (top to bottom), then history rows newest first.
fn w_grid_rows(w: &mut W, styles: &[Style], active: &[Row], history: &[Row]) {
    w_styles(w, styles);
    w.usize(active.len());
    w.usize(history.len());
    for row in active {
        w_row(w, row);
    }
    for row in history.iter().rev() {
        w_row(w, row);
    }
}

/// The inverse of [`w_grid_rows`]: `(styles, active, history oldest
/// first)`.
fn r_grid_rows(r: &mut Rd<'_>, budget: &mut Budget) -> R<(Vec<Style>, Vec<Row>, Vec<Row>)> {
    let styles = r_styles(r)?;
    // A row is at least 6 bytes.
    let na = r.count(6)?;
    let nh = r.count(6)?;
    if na.saturating_add(nh).saturating_mul(6) > r.left() {
        return bad("row count beyond the data");
    }
    let mut active = Vec::with_capacity(na);
    for _ in 0..na {
        active.push(r_row(r, budget)?);
    }
    let mut history = Vec::with_capacity(nh);
    for _ in 0..nh {
        history.push(r_row(r, budget)?);
    }
    history.reverse();
    Ok((styles, active, history))
}

// ------------------------------------------------------------------ sections

fn w_header(s: &SavedState) -> W {
    let mut w = W::default();
    w.var(s.version.into());
    w.var(s.conformance_rev.into());
    w.var(s.size.cols.into());
    w.var(s.size.rows.into());
    w.u8(match s.active_screen {
        Screen::Primary => 0,
        Screen::Alternate => 1,
    });
    w.var(s.primary.geometry_epoch);
    w.var(s.primary.oldest_row_id);
    w
}

#[allow(clippy::too_many_lines)] // one line per field of the executor state
fn w_executor(s: &SavedState) -> W {
    let mut w = W::default();
    w_cursor(&mut w, &s.cursor);
    for c in &s.saved_cursors {
        w.opt(c.as_ref(), w_cursor);
    }
    w_charsets(&mut w, &s.charsets);
    w_modes(&mut w, &s.modes);
    w_modes(&mut w, &s.saved_modes);
    for m in s.margins {
        w.var(m.into());
    }
    w.usize(s.tab_stops.len());
    for t in &s.tab_stops {
        w.var((*t).into());
    }
    w.u8(match s.cursor_shape {
        CursorShape::Block => 0,
        CursorShape::Underline => 1,
        CursorShape::Bar => 2,
    });
    w.bool(s.cursor_blink);
    w.bool(s.cursor_shape_chosen);
    w.str(&s.title);
    w.str(&s.icon_title);
    w.usize(s.title_stack.len());
    for (a, b) in &s.title_stack {
        w.str(a);
        w.str(b);
    }
    w.usize(s.palette_overrides.len());
    for (i, c) in &s.palette_overrides {
        w.u8(*i);
        w_rgb(&mut w, *c);
    }
    w_opt_rgb(&mut w, s.foreground_override);
    w_opt_rgb(&mut w, s.background_override);
    w_opt_rgb(&mut w, s.cursor_color_override);
    for c in s.special_color_overrides {
        w_opt_rgb(&mut w, c);
    }
    for stack in &s.kitty_keyboard {
        w.usize(stack.len());
        for f in stack {
            w.u8(f.0);
        }
    }
    w.u8(s.modify_other_keys);
    w.opt(s.working_directory.as_ref(), |w, d| {
        w.opt(d.host.as_deref(), W::str);
        w.str(&d.path);
    });
    w.bool(s.eight_bit_replies);
    w.bool(s.ambiguous_wide);
    w.u8(match s.mouse_tracking {
        MouseTracking::Off => 0,
        MouseTracking::X10 => 1,
        MouseTracking::Normal => 2,
        MouseTracking::ButtonEvent => 3,
        MouseTracking::AnyEvent => 4,
    });
    w.u8(match s.mouse_encoding {
        MouseEncoding::Default => 0,
        MouseEncoding::Utf8 => 1,
        MouseEncoding::Sgr => 2,
        MouseEncoding::Urxvt => 3,
        MouseEncoding::SgrPixels => 4,
    });
    w.var(s.conformance_level.into());
    w.u8(s.protection);
    w.bool(s.attr_change_rect);
    w.opt(s.last_print.as_ref(), |w, p| {
        w.var(p.row.into());
        w.var(p.col.into());
        w.var(p.grapheme_state.into());
    });
    w.opt(s.last_char, |w, c| w.var(u32::from(c).into()));
    w.u8(match s.parser_mode {
        ParserMode::Ansi => 0,
        ParserMode::Vt52 => 1,
    });
    w.bytes(&s.parser_tail);
    w.bool(s.parser_discarding);
    w
}

#[allow(clippy::too_many_lines)] // the inverse of `w_executor`
fn r_executor(r: &mut Rd<'_>, s: &mut SavedState) -> R<()> {
    s.cursor = r_cursor(r)?;
    s.saved_cursors = [r.opt(r_cursor)?, r.opt(r_cursor)?];
    s.charsets = r_charsets(r)?;
    s.modes = r_modes(r)?;
    s.saved_modes = r_modes(r)?;
    s.margins = [r.u16()?, r.u16()?, r.u16()?, r.u16()?];
    let n = r.count(1)?;
    s.tab_stops = Vec::with_capacity(n);
    for _ in 0..n {
        s.tab_stops.push(r.u16()?);
    }
    s.cursor_shape = match r.u8()? {
        0 => CursorShape::Block,
        1 => CursorShape::Underline,
        2 => CursorShape::Bar,
        _ => return bad("cursor shape"),
    };
    s.cursor_blink = r.bool()?;
    s.cursor_shape_chosen = r.bool()?;
    s.title = r.str()?;
    s.icon_title = r.str()?;
    let n = r.count(2)?;
    s.title_stack = Vec::with_capacity(n);
    for _ in 0..n {
        s.title_stack.push((r.str()?, r.str()?));
    }
    let n = r.count(4)?;
    s.palette_overrides = Vec::with_capacity(n);
    for _ in 0..n {
        s.palette_overrides.push((r.u8()?, r_rgb(r)?));
    }
    s.foreground_override = r_opt_rgb(r)?;
    s.background_override = r_opt_rgb(r)?;
    s.cursor_color_override = r_opt_rgb(r)?;
    for c in &mut s.special_color_overrides {
        *c = r_opt_rgb(r)?;
    }
    for stack in &mut s.kitty_keyboard {
        let n = r.count(1)?;
        *stack = Vec::with_capacity(n);
        for _ in 0..n {
            stack.push(KittyKeyboardFlags(r.u8()?));
        }
    }
    s.modify_other_keys = r.u8()?;
    s.working_directory = r.opt(|r| {
        Ok(WorkingDirectory {
            host: r.opt(Rd::str)?,
            path: r.str()?,
        })
    })?;
    s.eight_bit_replies = r.bool()?;
    s.ambiguous_wide = r.bool()?;
    s.mouse_tracking = match r.u8()? {
        0 => MouseTracking::Off,
        1 => MouseTracking::X10,
        2 => MouseTracking::Normal,
        3 => MouseTracking::ButtonEvent,
        4 => MouseTracking::AnyEvent,
        _ => return bad("mouse tracking"),
    };
    s.mouse_encoding = match r.u8()? {
        0 => MouseEncoding::Default,
        1 => MouseEncoding::Utf8,
        2 => MouseEncoding::Sgr,
        3 => MouseEncoding::Urxvt,
        4 => MouseEncoding::SgrPixels,
        _ => return bad("mouse encoding"),
    };
    s.conformance_level = r.u16()?;
    s.protection = r.u8()?;
    s.attr_change_rect = r.bool()?;
    s.last_print = r.opt(|r| {
        Ok(SavedLastPrint {
            row: r.u16()?,
            col: r.u16()?,
            grapheme_state: r.u32()?,
        })
    })?;
    s.last_char = r.opt(|r| char::from_u32(r.u32()?).ok_or(ProtoError::Snapshot("character")))?;
    s.parser_mode = match r.u8()? {
        0 => ParserMode::Ansi,
        1 => ParserMode::Vt52,
        _ => return bad("parser mode"),
    };
    s.parser_tail = r.bytes()?;
    s.parser_discarding = r.bool()?;
    r.end("executor section")
}

fn w_params(p: &EngineParams) -> W {
    let mut w = W::default();
    let l = &p.limits;
    w.var(l.scrollback_rows.into());
    w.var(l.scrollback_max_bytes);
    for v in [
        l.osc_max_bytes,
        l.dcs_max_bytes,
        l.apc_max_bytes,
        l.title_max_bytes,
        l.title_stack_depth,
        l.kitty_keyboard_stack_depth,
        l.hyperlink_uri_max_bytes,
        l.hyperlink_id_max_bytes,
    ] {
        w.usize(v);
    }
    w.var(l.hyperlinks_max.into());
    for v in [
        l.grapheme_max_codepoints,
        l.replies_max_bytes,
        l.events_max,
        l.clipboard_requests_max,
        l.cwd_max_bytes,
        l.notification_max_bytes,
    ] {
        w.usize(v);
    }
    let i = &l.images;
    w.usize(i.max_payload_bytes);
    w.var(i.max_dimension.into());
    w.var(i.max_pixels);
    w.var(i.max_memory_bytes);
    w.var(i.max_images.into());
    w.var(i.max_placements.into());
    w.u8(match p.c1 {
        C1Policy::Ignore => 0,
        C1Policy::Execute => 1,
    });
    w.usize(p.hyperlink_schemes.len());
    for s in &p.hyperlink_schemes {
        w.str(s);
    }
    w.var(p.cell_pixels.0.into());
    w.var(p.cell_pixels.1.into());
    w
}

fn r_params(r: &mut Rd<'_>) -> R<EngineParams> {
    let limits = VtLimits {
        scrollback_rows: r.u32()?,
        scrollback_max_bytes: r.var()?,
        osc_max_bytes: r.usize()?,
        dcs_max_bytes: r.usize()?,
        apc_max_bytes: r.usize()?,
        title_max_bytes: r.usize()?,
        title_stack_depth: r.usize()?,
        kitty_keyboard_stack_depth: r.usize()?,
        hyperlink_uri_max_bytes: r.usize()?,
        hyperlink_id_max_bytes: r.usize()?,
        hyperlinks_max: r.u32()?,
        grapheme_max_codepoints: r.usize()?,
        replies_max_bytes: r.usize()?,
        events_max: r.usize()?,
        clipboard_requests_max: r.usize()?,
        cwd_max_bytes: r.usize()?,
        notification_max_bytes: r.usize()?,
        images: ImageLimits {
            max_payload_bytes: r.usize()?,
            max_dimension: r.u32()?,
            max_pixels: r.var()?,
            max_memory_bytes: r.var()?,
            max_images: r.u32()?,
            max_placements: r.u32()?,
        },
    };
    let c1 = match r.u8()? {
        0 => C1Policy::Ignore,
        1 => C1Policy::Execute,
        _ => return bad("C1 policy"),
    };
    let n = r.count(1)?;
    let mut hyperlink_schemes = Vec::with_capacity(n);
    for _ in 0..n {
        hyperlink_schemes.push(r.str()?);
    }
    let cell_pixels = (r.u16()?, r.u16()?);
    r.end("engine parameters section")?;
    Ok(EngineParams {
        limits,
        c1,
        hyperlink_schemes,
        cell_pixels,
    })
}

/// Section 0x20: the image clock, the blob table, then the images.
fn w_images(imgs: &SavedImages, inline: bool, blobs: &mut Vec<(BlobRef, Vec<u8>)>) -> W {
    let mut body = W::default();
    let mut table: Vec<BlobRef> = Vec::new();
    let mut index = |bytes: &[u8], blobs: &mut Vec<(BlobRef, Vec<u8>)>| -> usize {
        let r = blob_ref(bytes);
        if let Some(i) = table.iter().position(|t| *t == r) {
            return i;
        }
        table.push(r);
        blobs.push((r, bytes.to_vec()));
        table.len() - 1
    };
    let mut images = W::default();
    images.usize(imgs.images.len());
    for img in &imgs.images {
        let w = &mut images;
        w.var(img.id.into());
        w.var(img.number.into());
        w.var(img.width.into());
        w.var(img.height.into());
        w.var(img.last_use);
        w.var(img.charge);
        match &img.data {
            SavedImageData::Failed => w.u8(0),
            SavedImageData::Encoded {
                format,
                zlib,
                bytes,
            } => {
                w.u8(if inline { 3 } else { 1 });
                w.var((*format).into());
                w.bool(*zlib);
                if inline {
                    w.bytes(bytes);
                } else {
                    w.usize(index(bytes, blobs));
                }
            }
            SavedImageData::Decoded(bytes) => {
                if inline {
                    w.u8(4);
                    w.bytes(bytes);
                } else {
                    w.u8(2);
                    w.usize(index(bytes, blobs));
                }
            }
            SavedImageData::Deferred { tag, payload, len } => {
                w.u8(5);
                w.var(*tag);
                match payload {
                    DeferredPayload::Rgba => w.u8(0),
                    DeferredPayload::Encoded { format, zlib } => {
                        w.u8(1);
                        w.var((*format).into());
                        w.bool(*zlib);
                    }
                }
                w.var(*len);
            }
        }
    }
    body.var(imgs.tick);
    body.var(imgs.seq);
    body.usize(table.len());
    for t in &table {
        body.0.extend_from_slice(&t.sha256);
        body.var(t.len);
    }
    body.0.extend_from_slice(&images.0);
    body
}

fn r_images(r: &mut Rd<'_>, l: &Limits, imgs: &mut SavedImages) -> R<Vec<BlobRef>> {
    imgs.tick = r.var()?;
    imgs.seq = r.var()?;
    let n = r.count(33)?;
    let mut table = Vec::with_capacity(n);
    for _ in 0..n {
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(r.take(32)?);
        let len = r.var()?;
        if len > l.blob_bytes {
            return bad("blob over its cap");
        }
        table.push(BlobRef { sha256, len });
    }
    let blob = |r: &mut Rd<'_>| -> R<(u64, u64)> {
        let i = r.usize()?;
        let b = table.get(i).ok_or(ProtoError::Snapshot("blob index"))?;
        Ok((i as u64, b.len))
    };
    let n = r.count(7)?;
    imgs.images = Vec::with_capacity(n);
    for _ in 0..n {
        let id = r.u32()?;
        let number = r.u32()?;
        let width = r.u32()?;
        let height = r.u32()?;
        let last_use = r.var()?;
        let charge = r.var()?;
        let data = match r.u8()? {
            0 => SavedImageData::Failed,
            1 => {
                let format = r.u32()?;
                let zlib = r.bool()?;
                let (tag, len) = blob(r)?;
                SavedImageData::Deferred {
                    tag,
                    payload: DeferredPayload::Encoded { format, zlib },
                    len,
                }
            }
            2 => {
                let (tag, len) = blob(r)?;
                SavedImageData::Deferred {
                    tag,
                    payload: DeferredPayload::Rgba,
                    len,
                }
            }
            3 => SavedImageData::Encoded {
                format: r.u32()?,
                zlib: r.bool()?,
                bytes: r.bytes()?,
            },
            4 => SavedImageData::Decoded(r.bytes()?),
            5 => {
                let tag = r.var()?;
                let payload = match r.u8()? {
                    0 => DeferredPayload::Rgba,
                    1 => DeferredPayload::Encoded {
                        format: r.u32()?,
                        zlib: r.bool()?,
                    },
                    _ => return bad("deferred payload"),
                };
                SavedImageData::Deferred {
                    tag,
                    payload,
                    len: r.var()?,
                }
            }
            _ => return bad("image data"),
        };
        imgs.images.push(SavedImage {
            id,
            number,
            width,
            height,
            data,
            last_use,
            charge,
        });
    }
    r.end("images section")?;
    Ok(table)
}

fn w_placements(imgs: &SavedImages) -> W {
    let mut w = W::default();
    for list in &imgs.placements {
        w.usize(list.len());
        for p in list {
            w.var(p.image.into());
            w.var(p.id.into());
            w.zig(p.row);
            for v in [p.col, p.cols, p.rows, p.clip_top, p.clip_bottom] {
                w.var(v.into());
            }
            for v in p.dest {
                w.var(v.into());
            }
            w.var(p.cell.0.into());
            w.var(p.cell.1.into());
            for v in p.src {
                w.var(v.into());
            }
            w.zig(p.z.into());
            w.var(p.seq);
        }
    }
    w
}

fn r_placements(r: &mut Rd<'_>, imgs: &mut SavedImages) -> R<()> {
    for list in &mut imgs.placements {
        // A placement is at least 20 bytes.
        let n = r.count(20)?;
        *list = Vec::with_capacity(n);
        for _ in 0..n {
            list.push(SavedPlacement {
                image: r.u32()?,
                id: r.u32()?,
                row: r.zig()?,
                col: r.u16()?,
                cols: r.u16()?,
                rows: r.u16()?,
                clip_top: r.u16()?,
                clip_bottom: r.u16()?,
                dest: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
                cell: (r.u16()?, r.u16()?),
                src: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
                z: r.i32()?,
                seq: r.var()?,
            });
        }
    }
    r.end("placements section")
}

fn w_upload(u: &SavedUpload) -> W {
    let mut w = W::default();
    w.bytes(&u.control);
    w.bytes(&u.bytes);
    w.bytes(&u.carry);
    w.bool(u.padded);
    w.opt(u.error.as_deref(), W::str);
    w
}

fn r_upload(r: &mut Rd<'_>) -> R<SavedUpload> {
    let u = SavedUpload {
        control: r.bytes()?,
        bytes: r.bytes()?,
        carry: r.bytes()?,
        padded: r.bool()?,
        error: r.opt(Rd::str)?,
    };
    r.end("upload section")?;
    Ok(u)
}

// ------------------------------------------------------------------ snapshot

/// Encodes a snapshot (spec 6.5): the state's newest `o.history_rows`
/// history rows (all if `None`), image pixels as blob references (or
/// inline with `o.inline_images`), and the stream binding. Never fails for
/// a state the engine saved; the `Result` is for future section checks.
pub fn encode(s: &SavedState, p: &EngineParams, o: &EncodeOptions) -> Result<Encoded, ProtoError> {
    let mut out = container();
    let mut blobs = Vec::new();

    let hist = &s.primary.history;
    let keep = o.history_rows.map_or(hist.len(), |n| n.min(hist.len()));
    let included = &hist[hist.len() - keep..];
    let history_on_daemon = s.primary.history_omitted + hist.len() as u64;

    let mut header = w_header(s);
    header.var(history_on_daemon);
    section(&mut out, section::HEADER, &header);
    section(&mut out, section::EXECUTOR, &w_executor(s));
    let mut links = W::default();
    w_hyperlinks(&mut links, &s.hyperlinks);
    section(&mut out, section::HYPERLINKS, &links);
    let mut primary = W::default();
    w_grid_rows(&mut primary, &s.primary.styles, &s.primary.active, included);
    section(&mut out, section::PRIMARY, &primary);
    if let Some(alt) = &s.alternate {
        let mut w = W::default();
        w.var(alt.geometry_epoch);
        w.var(alt.oldest_row_id);
        w.var(alt.history_omitted);
        w_grid_rows(&mut w, &alt.styles, &alt.active, &alt.history);
        section(&mut out, section::ALTERNATE, &w);
    }
    section(&mut out, section::ENGINE_PARAMS, &w_params(p));
    section(
        &mut out,
        section::IMAGES,
        &w_images(&s.images, o.inline_images, &mut blobs),
    );
    section(&mut out, section::PLACEMENTS, &w_placements(&s.images));
    if let Some(u) = &s.images.upload {
        section(&mut out, section::UPLOAD, &w_upload(u));
    }
    let mut stream = W::default();
    stream.var(o.seq);
    stream.var(o.input_ack.into());
    section(&mut out, section::STREAM, &stream);
    Ok(Encoded {
        bytes: out.0,
        blobs,
    })
}

const SNAPSHOT_SECTIONS: [u8; 10] = [
    section::HEADER,
    section::EXECUTOR,
    section::HYPERLINKS,
    section::PRIMARY,
    section::ALTERNATE,
    section::ENGINE_PARAMS,
    section::IMAGES,
    section::PLACEMENTS,
    section::UPLOAD,
    section::STREAM,
];

/// Decodes and validates a snapshot under `l` (spec 6.5, 6.13: at most
/// `snapshot_bytes`; see the module documentation for the cell cap).
pub fn decode(b: &[u8], l: &Limits) -> Result<Decoded, ProtoError> {
    if b.len() > l.snapshot_bytes {
        return Err(ProtoError::TooLarge {
            what: "snapshot",
            limit: l.snapshot_bytes as u64,
        });
    }
    let secs = sections(b, &SNAPSHOT_SECTIONS)?;
    let mut budget = Budget((l.snapshot_bytes / 2) as u64);
    let mut s = SavedState::default();

    let mut r = need(&secs, section::HEADER)?;
    s.version = r.u32()?;
    s.conformance_rev = r.u32()?;
    s.size = Size::new(r.u16()?, r.u16()?);
    if !(1..=MAX_COLS).contains(&s.size.cols) || !(1..=MAX_ROWS).contains(&s.size.rows) {
        return bad("size");
    }
    s.active_screen = match r.u8()? {
        0 => Screen::Primary,
        1 => Screen::Alternate,
        _ => return bad("active screen"),
    };
    s.primary.geometry_epoch = r.var()?;
    s.primary.oldest_row_id = r.var()?;
    let history_on_daemon = r.var()?;
    r.end("header section")?;

    r_executor(&mut need(&secs, section::EXECUTOR)?, &mut s)?;

    let mut r = need(&secs, section::HYPERLINKS)?;
    s.hyperlinks = r_hyperlinks(&mut r)?;
    r.end("hyperlinks section")?;

    let mut r = need(&secs, section::PRIMARY)?;
    let (styles, active, history) = r_grid_rows(&mut r, &mut budget)?;
    r.end("primary section")?;
    s.primary.history_omitted = history_on_daemon
        .checked_sub(history.len() as u64)
        .ok_or(ProtoError::Snapshot("history count"))?;
    s.primary.styles = styles;
    s.primary.active = active;
    s.primary.history = history;

    if let Some(body) = find(&secs, section::ALTERNATE) {
        let mut r = Rd::new(body);
        let geometry_epoch = r.var()?;
        let oldest_row_id = r.var()?;
        let history_omitted = r.var()?;
        let (styles, active, history) = r_grid_rows(&mut r, &mut budget)?;
        r.end("alternate section")?;
        s.alternate = Some(SavedGrid {
            styles,
            history,
            history_omitted,
            oldest_row_id,
            active,
            geometry_epoch,
        });
    }

    let params = r_params(&mut need(&secs, section::ENGINE_PARAMS)?)?;
    let blobs = r_images(&mut need(&secs, section::IMAGES)?, l, &mut s.images)?;
    r_placements(&mut need(&secs, section::PLACEMENTS)?, &mut s.images)?;
    if let Some(body) = find(&secs, section::UPLOAD) {
        s.images.upload = Some(r_upload(&mut Rd::new(body))?);
    }
    let mut r = need(&secs, section::STREAM)?;
    let seq = r.var()?;
    let input_ack = r.u32()?;
    r.end("stream section")?;

    Ok(Decoded {
        state: s,
        params,
        blobs,
        seq,
        input_ack,
        history_on_daemon,
    })
}

// ------------------------------------------------------------------ history pages

/// Encodes a history page (spec 6.6): sections 0x03 (its hyperlinks),
/// 0x40 (epoch, first row, rows older still) and 0x41 (its style table and
/// rows, oldest first).
pub fn encode_page(p: &SavedHistoryPage) -> Result<Vec<u8>, ProtoError> {
    let mut out = container();
    let mut links = W::default();
    w_hyperlinks(&mut links, &p.hyperlinks);
    section(&mut out, section::HYPERLINKS, &links);
    let mut head = W::default();
    head.var(p.geometry_epoch);
    head.var(p.first_row);
    head.var(p.older_remaining);
    section(&mut out, section::PAGE, &head);
    let mut rows = W::default();
    w_styles(&mut rows, &p.styles);
    rows.usize(p.rows.len());
    for row in &p.rows {
        w_row(&mut rows, row);
    }
    section(&mut out, section::PAGE_ROWS, &rows);
    Ok(out.0)
}

/// Decodes a history page under `l` (spec 6.13: at most `history_rows`
/// rows and `history_bytes` bytes; refuse the page otherwise).
pub fn decode_page(b: &[u8], l: &Limits) -> Result<SavedHistoryPage, ProtoError> {
    if b.len() > l.history_bytes {
        return Err(ProtoError::TooLarge {
            what: "history page",
            limit: l.history_bytes as u64,
        });
    }
    let secs = sections(
        b,
        &[section::HYPERLINKS, section::PAGE, section::PAGE_ROWS],
    )?;
    let mut p = SavedHistoryPage::default();
    let mut r = need(&secs, section::HYPERLINKS)?;
    p.hyperlinks = r_hyperlinks(&mut r)?;
    r.end("hyperlinks section")?;
    let mut r = need(&secs, section::PAGE)?;
    p.geometry_epoch = r.var()?;
    p.first_row = r.var()?;
    p.older_remaining = r.var()?;
    r.end("page section")?;
    let mut r = need(&secs, section::PAGE_ROWS)?;
    p.styles = r_styles(&mut r)?;
    let n = r.count(6)?;
    if n > l.history_rows {
        return Err(ProtoError::TooLarge {
            what: "history rows",
            limit: l.history_rows as u64,
        });
    }
    let mut budget = Budget((l.history_rows as u64) * u64::from(MAX_COLS));
    p.rows = Vec::with_capacity(n);
    for _ in 0..n {
        p.rows.push(r_row(&mut r, &mut budget)?);
    }
    r.end("rows section")?;
    Ok(p)
}

#[cfg(test)]
mod tests;
