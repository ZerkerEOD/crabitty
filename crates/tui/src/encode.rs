//! The minimal-update encoder (spec 9.1; WP-TUIR): cursor moves, SGR
//! changes and text for changed cells, explicit `CUP` after any cluster
//! whose width the outer terminal might count differently, wrapped in
//! synchronised output when supported. Mode set-up and restore sequences
//! for entering and leaving the alternate screen live here too, and the
//! writers of sanitised metadata (title, clipboard, notifications, bell).
//!
//! **No pass-through (spec 9.1, threat model 9 item 6).** These functions
//! are every write path to the outer terminal in this crate (the image
//! commands of [`crate::image`] are the only other, and they carry only
//! numbers and base64). Cell text reaches [`write_frame`] only through
//! [`OuterCell`], whose text is filtered of every control character
//! ([`sanitize_char`]); metadata is filtered the same way. No function
//! here copies bytes a program wrote.
//!
//! The emitted vocabulary: `CSI … H` (CUP), `CSI … m` (SGR), `CSI 2 J`,
//! `CSI ? … h/l` (modes), `CSI > … u` / `CSI < u` (Kitty keyboard flags),
//! `OSC 8` (hyperlinks with a sanitised URI), `OSC 2` (title), `OSC 52`
//! (clipboard write, base64), `OSC 9`/`99`/`777` (notifications), `BEL`,
//! and Kitty graphics `APC G` from [`crate::image`].

use crabitty_vt_core::Underline;

use crate::CursorSpot;
use crate::caps::{ColorDepth, NotifyProtocol, OuterCaps};

/// Kitty keyboard flags the client pushes: disambiguate (1), event types
/// (2), alternate keys (4), all keys as escapes (8) and associated text
/// (16). Spec 9.2 names 1 | 2 | 8; without 4 and 16 a shifted symbol
/// (`!` on Shift+1) arrives without the text it types, so the client asks
/// for those too (reported as a spec correction).
pub const KITTY_FLAGS: u8 = 1 | 2 | 4 | 8 | 16;

/// Most bytes of a title (after sanitising).
pub const MAX_TITLE_BYTES: usize = 256;

/// Most bytes of an OSC 8 URI; longer links are drawn as plain text.
pub const MAX_URI_BYTES: usize = 2048;

/// Most bytes of a clipboard write before base64.
pub const MAX_CLIPBOARD_BYTES: usize = 1 << 20;

/// Most bytes of a notification's title or body.
pub const MAX_NOTIFY_BYTES: usize = 1024;

// ------------------------------------------------------------------ cells

/// A colour as written to the outer terminal (already reduced to its
/// colour depth).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OuterColor {
    /// The outer terminal's default.
    #[default]
    Default,
    /// A palette index (below 16 at [`ColorDepth::Ansi16`]).
    Index(u8),
    /// Direct RGB (only at [`ColorDepth::TrueColor`]).
    Rgb(u8, u8, u8),
}

/// Attribute bits of an [`OuterStyle`].
pub mod attr {
    /// SGR 1.
    pub const BOLD: u8 = 1;
    /// SGR 2.
    pub const FAINT: u8 = 2;
    /// SGR 3.
    pub const ITALIC: u8 = 4;
    /// SGR 5.
    pub const BLINK: u8 = 8;
    /// SGR 7.
    pub const INVERSE: u8 = 16;
    /// SGR 8.
    pub const INVISIBLE: u8 = 32;
    /// SGR 9.
    pub const STRIKE: u8 = 64;
    /// SGR 53.
    pub const OVERLINE: u8 = 128;
}

/// A rendition as written to the outer terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OuterStyle {
    /// Foreground.
    pub fg: OuterColor,
    /// Background.
    pub bg: OuterColor,
    /// Underline colour (only with styled underlines).
    pub ul_color: OuterColor,
    /// [`attr`] bits.
    pub attrs: u8,
    /// Underline (only `None` or `Single` without styled underlines).
    pub underline: Underline,
}

impl OuterStyle {
    /// The default rendition.
    pub const DEFAULT: Self = Self {
        fg: OuterColor::Default,
        bg: OuterColor::Default,
        ul_color: OuterColor::Default,
        attrs: 0,
        underline: Underline::None,
    };
}

/// Which part of a character a cell holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellWidth {
    /// A one-column character.
    #[default]
    Narrow,
    /// The first column of a two-column character.
    Wide,
    /// The second column of a two-column character (draws nothing).
    Spacer,
}

/// One cell of the outer screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OuterCell {
    /// First code point (never a control character; `' '` when empty).
    pub ch: char,
    /// The rest of the grapheme cluster, filtered like `ch`.
    pub tail: Option<Box<str>>,
    /// Width part.
    pub width: CellWidth,
    /// Rendition.
    pub style: OuterStyle,
    /// Hyperlink: 0 none, else 1 + an index into the frame's links.
    pub link: u32,
}

impl OuterCell {
    /// A blank cell in `style`.
    #[must_use]
    pub const fn blank(style: OuterStyle) -> Self {
        Self {
            ch: ' ',
            tail: None,
            width: CellWidth::Narrow,
            style,
            link: 0,
        }
    }

    /// The cell's text.
    #[must_use]
    pub fn text(&self) -> String {
        let mut s = String::new();
        if self.width != CellWidth::Spacer {
            s.push(self.ch);
            if let Some(t) = &self.tail {
                s.push_str(t);
            }
        }
        s
    }
}

/// Replaces control characters (C0, DEL, C1) with U+FFFD: nothing a
/// program printed can become a control function in the outer terminal.
#[must_use]
pub fn sanitize_char(c: char) -> char {
    if c.is_control() { '\u{fffd}' } else { c }
}

/// A sanitised copy of `s`: control characters dropped, at most `max`
/// bytes, cut at a character boundary.
#[must_use]
pub fn sanitize_text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// A URI safe to put in `OSC 8`: printable ASCII only (anything else
/// refuses the link), at most [`MAX_URI_BYTES`], with a scheme from
/// `schemes` (lower case, without `:`).
#[must_use]
pub fn sanitize_uri(uri: &str, schemes: &[&str]) -> Option<String> {
    if uri.is_empty()
        || uri.len() > MAX_URI_BYTES
        || !uri.bytes().all(|b| (0x21..0x7f).contains(&b))
    {
        return None;
    }
    let (scheme, _) = uri.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    schemes.contains(&scheme.as_str()).then(|| uri.to_owned())
}

/// The URI schemes the outer terminal's `OSC 8` links may use (the
/// engine's default policy).
pub const LINK_SCHEMES: &[&str] = &["http", "https", "mailto", "file"];

/// One composed outer screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    cols: u16,
    rows: u16,
    pub(crate) cells: Vec<OuterCell>,
    pub(crate) links: Vec<String>,
}

impl Frame {
    /// A blank frame.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cells: vec![
                OuterCell::blank(OuterStyle::DEFAULT);
                usize::from(cols) * usize::from(rows)
            ],
            links: Vec::new(),
        }
    }

    /// Size (columns, rows).
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// The cell at a position.
    #[must_use]
    pub fn cell(&self, col: u16, row: u16) -> Option<&OuterCell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.cols) + usize::from(col))
    }

    pub(crate) fn cell_mut(&mut self, col: u16, row: u16) -> Option<&mut OuterCell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let cols = usize::from(self.cols);
        self.cells
            .get_mut(usize::from(row) * cols + usize::from(col))
    }

    /// A cell's hyperlink URI.
    #[must_use]
    pub fn link(&self, cell: &OuterCell) -> Option<&str> {
        let i = usize::try_from(cell.link).ok()?.checked_sub(1)?;
        self.links.get(i).map(String::as_str)
    }

    /// A row's text (spacers add nothing).
    #[must_use]
    pub fn row_text(&self, row: u16) -> String {
        (0..self.cols)
            .filter_map(|c| self.cell(c, row))
            .map(OuterCell::text)
            .collect()
    }

    /// Interns a link URI, returning its cell value.
    pub(crate) fn intern_link(&mut self, uri: &str) -> u32 {
        if let Some(i) = self.links.iter().position(|l| l == uri) {
            return i as u32 + 1;
        }
        self.links.push(uri.to_owned());
        self.links.len() as u32
    }

    /// Repairs wide pairs broken by overlapping draws: a head without its
    /// spacer, or a spacer without its head, becomes a blank.
    pub(crate) fn fix_wide(&mut self) {
        let cols = usize::from(self.cols);
        if cols == 0 {
            return;
        }
        for row in self.cells.chunks_mut(cols) {
            for i in 0..row.len() {
                match row[i].width {
                    CellWidth::Wide => {
                        if row.get(i + 1).is_none_or(|n| n.width != CellWidth::Spacer) {
                            let s = row[i].style;
                            row[i] = OuterCell::blank(s);
                        }
                    }
                    CellWidth::Spacer => {
                        if i == 0 || row[i - 1].width != CellWidth::Wide {
                            let s = row[i].style;
                            row[i] = OuterCell::blank(s);
                        }
                    }
                    CellWidth::Narrow => {}
                }
            }
        }
    }

    fn same(&self, a: &OuterCell, other: &Self, b: &OuterCell) -> bool {
        a.ch == b.ch
            && a.width == b.width
            && a.style == b.style
            && a.tail == b.tail
            && self.link(a) == other.link(b)
    }
}

// ------------------------------------------------------------------ writer

fn num(out: &mut Vec<u8>, n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    let mut n = n;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

fn cup(out: &mut Vec<u8>, col: u16, row: u16) {
    out.extend_from_slice(b"\x1b[");
    num(out, u32::from(row) + 1);
    out.push(b';');
    num(out, u32::from(col) + 1);
    out.push(b'H');
}

fn color_params(c: OuterColor, base: u32, out: &mut Vec<u8>) {
    // base: 30 foreground, 40 background.
    match c {
        OuterColor::Default => num(out, base + 9),
        OuterColor::Index(i) if i < 8 => num(out, base + u32::from(i)),
        OuterColor::Index(i) if i < 16 => num(out, base + 60 + u32::from(i - 8)),
        OuterColor::Index(i) => {
            num(out, base + 8);
            out.extend_from_slice(b";5;");
            num(out, u32::from(i));
        }
        OuterColor::Rgb(r, g, b) => {
            num(out, base + 8);
            out.extend_from_slice(b";2;");
            num(out, u32::from(r));
            out.push(b';');
            num(out, u32::from(g));
            out.push(b';');
            num(out, u32::from(b));
        }
    }
}

fn ul_color_params(c: OuterColor, out: &mut Vec<u8>) {
    match c {
        OuterColor::Default => out.extend_from_slice(b"59"),
        OuterColor::Index(i) => {
            out.extend_from_slice(b"58:5:");
            num(out, u32::from(i));
        }
        OuterColor::Rgb(r, g, b) => {
            out.extend_from_slice(b"58:2::");
            num(out, u32::from(r));
            out.push(b':');
            num(out, u32::from(g));
            out.push(b':');
            num(out, u32::from(b));
        }
    }
}

const ATTR_ON: [(u8, &[u8]); 8] = [
    (attr::BOLD, b"1"),
    (attr::FAINT, b"2"),
    (attr::ITALIC, b"3"),
    (attr::BLINK, b"5"),
    (attr::INVERSE, b"7"),
    (attr::INVISIBLE, b"8"),
    (attr::STRIKE, b"9"),
    (attr::OVERLINE, b"53"),
];

/// Writes the SGR that changes the pen from `from` to `to` (nothing when
/// equal). Anything switched off resets first (`0`), so the sequence never
/// depends on how a terminal pairs the "off" codes.
pub(crate) fn sgr(from: &OuterStyle, to: &OuterStyle, styled_ul: bool, out: &mut Vec<u8>) {
    if from == to {
        return;
    }
    if *to == OuterStyle::DEFAULT {
        out.extend_from_slice(b"\x1b[0m");
        return;
    }
    let mut params: Vec<u8> = Vec::with_capacity(32);
    let sep = |p: &mut Vec<u8>| {
        if !p.is_empty() {
            p.push(b';');
        }
    };
    let reset = from.attrs & !to.attrs != 0
        || (from.underline != Underline::None && to.underline == Underline::None);
    let base = if reset {
        params.push(b'0');
        OuterStyle::DEFAULT
    } else {
        *from
    };
    for (bit, code) in ATTR_ON {
        if to.attrs & bit != 0 && base.attrs & bit == 0 {
            sep(&mut params);
            params.extend_from_slice(code);
        }
    }
    if to.underline != base.underline {
        sep(&mut params);
        if styled_ul {
            params.extend_from_slice(match to.underline {
                Underline::None => b"4:0",
                Underline::Single => b"4:1",
                Underline::Double => b"4:2",
                Underline::Curly => b"4:3",
                Underline::Dotted => b"4:4",
                Underline::Dashed => b"4:5",
            });
        } else {
            params.extend_from_slice(if to.underline == Underline::None {
                b"24"
            } else {
                b"4"
            });
        }
    }
    if to.fg != base.fg {
        sep(&mut params);
        color_params(to.fg, 30, &mut params);
    }
    if to.bg != base.bg {
        sep(&mut params);
        color_params(to.bg, 40, &mut params);
    }
    if styled_ul && to.ul_color != base.ul_color {
        sep(&mut params);
        ul_color_params(to.ul_color, &mut params);
    }
    out.extend_from_slice(b"\x1b[");
    out.extend_from_slice(&params);
    out.push(b'm');
}

fn osc8(out: &mut Vec<u8>, uri: &str) {
    out.extend_from_slice(b"\x1b]8;;");
    out.extend_from_slice(uri.as_bytes());
    out.extend_from_slice(b"\x1b\\");
}

fn write_cell_text(cell: &OuterCell, out: &mut Vec<u8>) {
    let mut b = [0u8; 4];
    out.extend_from_slice(sanitize_char(cell.ch).encode_utf8(&mut b).as_bytes());
    if let Some(t) = &cell.tail {
        for c in t.chars().filter(|c| !c.is_control()) {
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        }
    }
}

/// Appends the bytes that take the outer terminal from `prev` to `next`.
/// `prev` is `None` for a full repaint (clear, then draw every non-blank
/// cell). `images` holds image commands to send after the text (they move
/// the cursor). Writes nothing when nothing changed.
pub(crate) fn write_frame(
    prev: Option<&Frame>,
    prev_cursor: Option<CursorSpot>,
    next: &Frame,
    cursor: Option<CursorSpot>,
    caps: &OuterCaps,
    images: &[u8],
    out: &mut Vec<u8>,
) {
    let start = out.len();
    let full = prev.is_none_or(|p| p.size() != next.size());
    let blank;
    let prev = if full {
        blank = Frame::new(next.cols, next.rows);
        &blank
    } else {
        prev.unwrap_or(next)
    };
    let mut body: Vec<u8> = Vec::new();
    if full {
        body.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J");
    }
    let styled = caps.styled_underline;
    let mut pen = OuterStyle::DEFAULT;
    let mut link: u32 = 0;
    let mut pos: Option<(u16, u16)> = None;
    let cols = usize::from(next.cols);
    let mut dirty = vec![false; cols];
    for row in 0..next.rows {
        let base = usize::from(row) * cols;
        let (p, n) = (
            &prev.cells[base..base + cols],
            &next.cells[base..base + cols],
        );
        let mut any = false;
        for i in 0..cols {
            dirty[i] = !prev.same(&p[i], next, &n[i]);
            any |= dirty[i];
        }
        if !any {
            continue;
        }
        // A wide pair is rewritten whole when either half changed, in either
        // frame.
        for i in 0..cols.saturating_sub(1) {
            let pair = p[i].width == CellWidth::Wide || n[i].width == CellWidth::Wide;
            if pair && (dirty[i] || dirty[i + 1]) {
                dirty[i] = true;
                dirty[i + 1] = true;
            }
        }
        for i in 0..cols {
            if !dirty[i] || n[i].width == CellWidth::Spacer {
                continue;
            }
            let col = i as u16;
            if pos != Some((col, row)) {
                cup(&mut body, col, row);
            }
            let c = &n[i];
            if c.link != link {
                let uri = next.link(c);
                if link != 0 {
                    osc8(&mut body, "");
                }
                if let Some(u) = uri {
                    osc8(&mut body, u);
                }
                link = if uri.is_some() { c.link } else { 0 };
            }
            sgr(&pen, &c.style, styled, &mut body);
            pen = c.style;
            write_cell_text(c, &mut body);
            let ascii = c.width == CellWidth::Narrow && c.ch.is_ascii() && c.tail.is_none();
            pos = (ascii && i + 1 < cols).then_some((col + 1, row));
        }
    }
    if link != 0 {
        osc8(&mut body, "");
    }
    if pen != OuterStyle::DEFAULT {
        body.extend_from_slice(b"\x1b[0m");
    }
    body.extend_from_slice(images);
    let wrote = !body.is_empty();
    if !wrote && cursor == prev_cursor && !full {
        return;
    }
    if caps.sync_output {
        out.extend_from_slice(b"\x1b[?2026h");
    }
    if wrote {
        out.extend_from_slice(b"\x1b[?25l");
        out.extend_from_slice(&body);
    }
    match cursor {
        Some(c) if c.visible && c.col < next.cols && c.row < next.rows => {
            cup(out, c.col, c.row);
            out.extend_from_slice(b"\x1b[?25h");
        }
        _ => out.extend_from_slice(b"\x1b[?25l"),
    }
    if caps.sync_output {
        out.extend_from_slice(b"\x1b[?2026l");
    }
    debug_assert!(out.len() > start);
}

// ------------------------------------------------------------------ modes

/// Appends the sequences that set the outer terminal up for the client
/// (alternate screen, mouse, paste, focus, keyboard flags).
pub fn enter(caps: &OuterCaps, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?1049h"); // alternate screen
    out.extend_from_slice(b"\x1b[?7l"); // no autowrap: the screen never scrolls
    out.extend_from_slice(b"\x1b[?25l\x1b[0m\x1b[H\x1b[2J");
    // Mouse is always requested (spec 9.2): button-event tracking and SGR.
    out.extend_from_slice(b"\x1b[?1002h\x1b[?1006h");
    if caps.bracketed_paste {
        out.extend_from_slice(b"\x1b[?2004h");
    }
    if caps.focus_events {
        out.extend_from_slice(b"\x1b[?1004h");
    }
    if caps.grapheme_clusters {
        out.extend_from_slice(b"\x1b[?2027h");
    }
    if caps.kitty_keyboard {
        out.extend_from_slice(b"\x1b[>");
        num(out, u32::from(KITTY_FLAGS));
        out.push(b'u');
    }
}

/// Appends the sequences that take the outer terminal from the modes
/// [`enter`] set for `old` to the ones it sets for `new` (the config file
/// forced a capability on or off while the client runs); nothing when they
/// set the same modes.
pub fn modes_changed(old: &OuterCaps, new: &OuterCaps, out: &mut Vec<u8>) {
    let flips: [(bool, bool, &[u8], &[u8]); 3] = [
        (
            old.bracketed_paste,
            new.bracketed_paste,
            b"\x1b[?2004h",
            b"\x1b[?2004l",
        ),
        (
            old.focus_events,
            new.focus_events,
            b"\x1b[?1004h",
            b"\x1b[?1004l",
        ),
        (
            old.grapheme_clusters,
            new.grapheme_clusters,
            b"\x1b[?2027h",
            b"\x1b[?2027l",
        ),
    ];
    for (was, now, on, off) in flips {
        if was != now {
            out.extend_from_slice(if now { on } else { off });
        }
    }
    if old.kitty_keyboard != new.kitty_keyboard {
        if new.kitty_keyboard {
            out.extend_from_slice(b"\x1b[>");
            num(out, u32::from(KITTY_FLAGS));
            out.push(b'u');
        } else {
            out.extend_from_slice(b"\x1b[<u");
        }
    }
}

/// Switches mouse reporting between button-event (`?1002`) and any-event
/// (`?1003`) tracking, for a pane that asked for all motion (spec 9.2).
pub fn mouse_any_motion(on: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(if on {
        b"\x1b[?1003h"
    } else {
        b"\x1b[?1003l\x1b[?1002h"
    });
}

/// Appends the sequences that restore the outer terminal (on detach, exit,
/// panic and fatal signals). Safe to send more than once.
pub fn leave(caps: &OuterCaps, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?2026l");
    if caps.kitty_keyboard {
        out.extend_from_slice(b"\x1b[<u");
    }
    if caps.grapheme_clusters {
        out.extend_from_slice(b"\x1b[?2027l");
    }
    out.extend_from_slice(b"\x1b[?1004l\x1b[?2004l");
    out.extend_from_slice(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l");
    out.extend_from_slice(b"\x1b]8;;\x1b\\");
    out.extend_from_slice(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
}

// ------------------------------------------------------------------ metadata

/// The window title (`OSC 2`), sanitised: controls dropped, at most
/// [`MAX_TITLE_BYTES`].
pub fn title(text: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]2;");
    out.extend_from_slice(sanitize_text(text, MAX_TITLE_BYTES).as_bytes());
    out.extend_from_slice(b"\x1b\\");
}

/// The bell (`client.bell = "forward"`).
pub fn bell(out: &mut Vec<u8>) {
    out.push(0x07);
}

/// A clipboard write (`OSC 52 ; c ; base64`). Nothing when the outer
/// terminal does not take OSC 52 or `data` is over
/// [`MAX_CLIPBOARD_BYTES`]; returns whether it wrote.
pub fn clipboard_write(caps: &OuterCaps, data: &[u8], out: &mut Vec<u8>) -> bool {
    if !caps.osc52 || data.len() > MAX_CLIPBOARD_BYTES {
        return false;
    }
    out.extend_from_slice(b"\x1b]52;c;");
    base64(data, out);
    out.extend_from_slice(b"\x1b\\");
    true
}

/// A desktop notification in the outer terminal's protocol; returns false
/// (nothing written) when it has none.
pub fn notify(caps: &OuterCaps, title: &str, body: &str, out: &mut Vec<u8>) -> bool {
    // `;` separates fields in every one of these forms.
    let clean = |s: &str| sanitize_text(s, MAX_NOTIFY_BYTES).replace(';', ",");
    let (t, b) = (clean(title), clean(body));
    match caps.notify {
        NotifyProtocol::None => return false,
        NotifyProtocol::Osc99 => {
            // kitty: the title (d=0 keeps the notification open), then the
            // body (p=body) closes it.
            out.extend_from_slice(b"\x1b]99;i=1:d=0;");
            out.extend_from_slice(t.as_bytes());
            out.extend_from_slice(b"\x1b\\\x1b]99;i=1:p=body;");
            out.extend_from_slice(b.as_bytes());
            out.extend_from_slice(b"\x1b\\");
        }
        NotifyProtocol::Osc777 => {
            out.extend_from_slice(b"\x1b]777;notify;");
            out.extend_from_slice(t.as_bytes());
            out.push(b';');
            out.extend_from_slice(b.as_bytes());
            out.extend_from_slice(b"\x1b\\");
        }
        NotifyProtocol::Osc9 => {
            out.extend_from_slice(b"\x1b]9;");
            // A leading digit would read as a ConEmu sub-command.
            let text = format!("{t}: {b}");
            if text.starts_with(|c: char| c.is_ascii_digit()) {
                out.push(b' ');
            }
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(b"\x1b\\");
        }
    }
    true
}

/// Standard base64 with padding (RFC 4648 section 4).
pub(crate) fn base64(data: &[u8], out: &mut Vec<u8>) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for ch in data.chunks(3) {
        let b = [ch[0], *ch.get(1).unwrap_or(&0), *ch.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63]);
        out.push(T[(n >> 12) as usize & 63]);
        out.push(if ch.len() > 1 {
            T[(n >> 6) as usize & 63]
        } else {
            b'='
        });
        out.push(if ch.len() > 2 {
            T[n as usize & 63]
        } else {
            b'='
        });
    }
}

// ------------------------------------------------------------------ colours

/// The xterm 256-colour palette's RGB values (used to pick nearest colours).
fn palette() -> &'static [crabitty_vt_core::grid::Rgb; 256] {
    static P: std::sync::OnceLock<[crabitty_vt_core::grid::Rgb; 256]> = std::sync::OnceLock::new();
    P.get_or_init(crabitty_vt_core::grid::xterm_palette)
}

fn dist(a: (u8, u8, u8), b: crabitty_vt_core::grid::Rgb) -> u32 {
    // Weighted squared distance (a common perceptual approximation).
    let dr = i32::from(a.0) - i32::from(b.r);
    let dg = i32::from(a.1) - i32::from(b.g);
    let db = i32::from(a.2) - i32::from(b.b);
    (2 * dr * dr + 4 * dg * dg + 3 * db * db) as u32
}

/// The nearest of the 16 ANSI colours.
#[must_use]
pub fn nearest16(rgb: (u8, u8, u8)) -> u8 {
    let p = palette();
    (0..16u8)
        .min_by_key(|&i| dist(rgb, p[usize::from(i)]))
        .unwrap_or(0)
}

/// The nearest entry of the 256-colour cube or grey ramp (16..=255).
#[must_use]
pub fn nearest256(rgb: (u8, u8, u8)) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let level = |v: u8| -> usize {
        (0..6)
            .min_by_key(|&i| (i32::from(LEVELS[i]) - i32::from(v)).abs())
            .unwrap_or(0)
    };
    let (r, g, b) = (level(rgb.0), level(rgb.1), level(rgb.2));
    let cube = 16 + 36 * r + 6 * g + b;
    let avg = (u32::from(rgb.0) + u32::from(rgb.1) + u32::from(rgb.2)) / 3;
    let grey = if avg <= 8 {
        232
    } else {
        (232 + ((avg - 8) / 10).min(23)) as usize
    };
    let p = palette();
    if dist(rgb, p[grey]) < dist(rgb, p[cube]) {
        grey as u8
    } else {
        cube as u8
    }
}

/// An RGB colour at a colour depth.
#[must_use]
pub fn rgb_at(depth: ColorDepth, rgb: (u8, u8, u8)) -> OuterColor {
    match depth {
        ColorDepth::TrueColor => OuterColor::Rgb(rgb.0, rgb.1, rgb.2),
        ColorDepth::Indexed256 => OuterColor::Index(nearest256(rgb)),
        ColorDepth::Ansi16 => OuterColor::Index(nearest16(rgb)),
    }
}

/// A palette index at a colour depth (indices pass through as indices so
/// the outer theme shows, spec 9.2).
#[must_use]
pub fn index_at(depth: ColorDepth, i: u8) -> OuterColor {
    if depth == ColorDepth::Ansi16 && i >= 16 {
        let c = palette()[usize::from(i)];
        OuterColor::Index(nearest16((c.r, c.g, c.b)))
    } else {
        OuterColor::Index(i)
    }
}
