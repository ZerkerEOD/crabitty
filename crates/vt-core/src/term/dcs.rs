//! Device control strings. Owned by WP-osc.
//!
//! Handlers buffer data up to `Limits::dcs_max_bytes` and act only at
//! unhook, so the parser tail can recreate any partial DCS (spec "Daemon
//! support"). A string the parser aborted (`dcs_unhook(true)`: over the cap,
//! or cancelled by CAN/SUB) produces no reply.

use std::fmt::Write as _;

use super::TermState;
use super::state::CursorShape;
use super::window::ReplyIntro;
use crate::grid::{Color, Style, Underline};
use crate::parser::Dcs;

/// Which DCS handler is hooked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DcsKind {
    /// DECRQSS (`DCS $ q Pt ST`).
    Decrqss,
    /// XTGETTCAP (`DCS + q Pt ST`).
    Xtgettcap,
    /// Anything else: data is discarded.
    Ignored,
}

impl TermState {
    /// Hook: chooses the handler from the header.
    pub(super) fn dcs_start(&mut self, dcs: &Dcs<'_>) {
        let kind = match (dcs.private, dcs.intermediates, dcs.final_byte) {
            (None, [b'$'], b'q') => DcsKind::Decrqss,
            (None, [b'+'], b'q') => DcsKind::Xtgettcap,
            _ => DcsKind::Ignored,
        };
        self.dcs = Some((kind, Vec::new()));
    }

    /// Data: buffered up to the cap. Past the cap the request is dropped
    /// (spec section 7: "request ignored"); the parser aborts it as well.
    pub(super) fn dcs_data(&mut self, data: &[u8]) {
        let max = self.config.limits.dcs_max_bytes;
        let Some((kind, buf)) = &mut self.dcs else {
            return;
        };
        if *kind == DcsKind::Ignored {
            return;
        }
        if buf.len().saturating_add(data.len()) > max {
            *kind = DcsKind::Ignored;
            *buf = Vec::new();
            return;
        }
        buf.extend_from_slice(data);
    }

    /// Unhook: acts on the buffer unless aborted.
    pub(super) fn dcs_end(&mut self, aborted: bool) {
        let Some((kind, buf)) = self.dcs.take() else {
            return;
        };
        if aborted {
            return;
        }
        match kind {
            DcsKind::Decrqss => self.decrqss(&buf),
            DcsKind::Xtgettcap => self.xtgettcap(&buf),
            DcsKind::Ignored => {}
        }
    }

    /// DECRQSS (VT510 "DECRQSS"; xterm ctlseqs): reply `DCS 1 $ r Pt ST`
    /// where `Pt` is the control function that would restore the setting,
    /// or `DCS 0 $ r ST` for a request the engine does not support.
    ///
    /// The VT510 manual prints the validity flag the other way round (0
    /// valid, 1 invalid); xterm ctlseqs documents 1 valid and 0 invalid and
    /// notes that this is what DEC terminals send. The engine follows xterm
    /// ctlseqs, as the vt-core spec section 4 requires.
    fn decrqss(&mut self, req: &[u8]) {
        let body = match req {
            b"m" => Some(format!("{}m", sgr_string(&self.cursor.pen.style))),
            b"r" => Some(format!(
                "{};{}r",
                self.margins.top.saturating_add(1),
                self.margins.bottom.saturating_add(1)
            )),
            b"s" => Some(format!(
                "{};{}s",
                self.margins.left.saturating_add(1),
                self.margins.right.saturating_add(1)
            )),
            b" q" => {
                let base = match self.cursor_shape {
                    CursorShape::Block => 1,
                    CursorShape::Underline => 3,
                    CursorShape::Bar => 5,
                };
                // DECSCUSR: odd values blink, even values are steady.
                Some(format!("{} q", base + u8::from(!self.cursor_blink)))
            }
            b"\"q" => Some(format!("{}\"q", u8::from(self.cursor.pen.protected))),
            // DECSCL: level and the 7-bit (1) or 8-bit (0) control choice.
            b"\"p" => Some(format!(
                "{};{}\"p",
                self.conformance_level,
                u8::from(!self.reply_c1)
            )),
            // DECSACE (VT510): 0 (the default; 1 is "same as 0") selects the
            // character stream, 2 the rectangle.
            b"*x" => Some(format!("{}*x", if self.attr_change_rect { 2 } else { 0 })),
            // DECSNLS and DECSLPP (VT510): lines per screen and lines per
            // page. There is one page, as tall as the screen.
            b"*|" => Some(format!("{}*|", self.rows())),
            b"t" => Some(format!("{}t", self.rows())),
            _ => None,
        };
        match body {
            Some(b) => self.reply_seq(ReplyIntro::Dcs, format!("1$r{b}").as_bytes()),
            None => self.reply_seq(ReplyIntro::Dcs, b"0$r"),
        }
    }

    /// XTGETTCAP (xterm ctlseqs "Request Termcap/Terminfo String"): `Pt` is
    /// a `;`-separated list of hex-encoded names. Each supported name gets
    /// its own `DCS 1 + r name=value ST` (both hex-encoded), in order. The
    /// first unsupported or malformed name gets `DCS 0 + r ST` and ends the
    /// request. Supported: `TN`/`name` (from `Identity::terminal_name`; not
    /// answered when empty), `Co`/`colors` (256) and `RGB` (8 bits per
    /// channel, the ncurses direct-colour extension, user_caps(5)).
    fn xtgettcap(&mut self, req: &[u8]) {
        for hex in req.split(|&b| b == b';') {
            let value = hex_decode(hex).and_then(|name| match name.as_slice() {
                b"TN" | b"name" => {
                    let n = &self.config.identity.terminal_name;
                    (!n.is_empty()).then(|| n.clone().into_bytes())
                }
                b"Co" | b"colors" => Some(b"256".to_vec()),
                b"RGB" => Some(b"8".to_vec()),
                _ => None,
            });
            let Some(value) = value else {
                self.reply_seq(ReplyIntro::Dcs, b"0+r");
                return;
            };
            let mut body = b"1+r".to_vec();
            body.extend(hex.iter().map(u8::to_ascii_uppercase));
            body.push(b'=');
            hex_encode(&value, &mut body);
            self.reply_seq(ReplyIntro::Dcs, &body);
        }
    }
}

/// The SGR parameters that recreate `style` from the default: `0` followed
/// by every attribute and colour that differs (ECMA-48 8.3.117, xterm
/// ctlseqs "Character Attributes"; ITU T.416 colon forms for the underline
/// colour and underline styles, as the Kitty underline extension defines).
pub(super) fn sgr_string(style: &Style) -> String {
    let mut s = String::from("0");
    let a = style.attributes;
    for (on, code) in [
        (a.bold, "1"),
        (a.faint, "2"),
        (a.italic, "3"),
        (style.underline == Underline::Single, "4"),
        (a.blink, "5"),
        (a.inverse, "7"),
        (a.invisible, "8"),
        (a.strikethrough, "9"),
        (style.underline == Underline::Double, "21"),
        (style.underline == Underline::Curly, "4:3"),
        (style.underline == Underline::Dotted, "4:4"),
        (style.underline == Underline::Dashed, "4:5"),
        (a.overline, "53"),
    ] {
        if on {
            s.push(';');
            s.push_str(code);
        }
    }
    let color = |s: &mut String, c: Color, base: u8, bright: u8, ext: u8| match c {
        Color::Default => {}
        Color::Palette(n) if n < 8 && base != 0 => {
            let _ = write!(s, ";{}", base + n);
        }
        Color::Palette(n) if n < 16 && bright != 0 => {
            let _ = write!(s, ";{}", bright + n - 8);
        }
        Color::Palette(n) => {
            let _ = write!(s, ";{ext};5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";{ext};2;{r};{g};{b}");
        }
    };
    color(&mut s, style.fg, 30, 90, 38);
    color(&mut s, style.bg, 40, 100, 48);
    match style.underline_color {
        Color::Default => {}
        Color::Palette(n) => {
            let _ = write!(s, ";58:5:{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";58:2::{r}:{g}:{b}");
        }
    }
    s
}

/// Decodes 2-digit hex pairs (either case); `None` for an empty name, an
/// odd length or a non-hex digit.
fn hex_decode(hex: &[u8]) -> Option<Vec<u8>> {
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    hex.chunks(2)
        .map(|p| {
            let hi = char::from(*p.first()?).to_digit(16)?;
            let lo = char::from(*p.get(1)?).to_digit(16)?;
            u8::try_from(hi << 4 | lo).ok()
        })
        .collect()
}

/// Upper-case hex, 2 digits per byte.
fn hex_encode(data: &[u8], out: &mut Vec<u8>) {
    const H: &[u8; 16] = b"0123456789ABCDEF";
    for &b in data {
        out.push(H[usize::from(b >> 4)]);
        out.push(H[usize::from(b & 15)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::grid::Attributes;

    #[test]
    fn sgr_string_serialises_every_field() {
        // xterm ctlseqs DECRQSS "m": the SGR that recreates the pen.
        let mut s = Style::DEFAULT;
        assert_eq!(sgr_string(&s), "0");
        s.attributes = Attributes {
            bold: true,
            faint: true,
            italic: true,
            blink: true,
            inverse: true,
            invisible: true,
            strikethrough: true,
            overline: true,
        };
        s.underline = Underline::Single;
        s.fg = Color::Palette(1);
        s.bg = Color::Palette(12);
        s.underline_color = Color::Palette(200);
        assert_eq!(sgr_string(&s), "0;1;2;3;4;5;7;8;9;53;31;104;58:5:200");
        let s = Style {
            fg: Color::Palette(100),
            bg: Color::Rgb(1, 2, 3),
            underline_color: Color::Rgb(4, 5, 6),
            underline: Underline::Double,
            ..Style::DEFAULT
        };
        assert_eq!(sgr_string(&s), "0;21;38;5;100;48;2;1;2;3;58:2::4:5:6");
        for (u, code) in [
            (Underline::Curly, "0;4:3"),
            (Underline::Dotted, "0;4:4"),
            (Underline::Dashed, "0;4:5"),
        ] {
            let s = Style {
                underline: u,
                ..Style::DEFAULT
            };
            assert_eq!(sgr_string(&s), code);
        }
        let s = Style {
            fg: Color::Palette(9),
            bg: Color::Palette(7),
            ..Style::DEFAULT
        };
        assert_eq!(sgr_string(&s), "0;91;47");
    }

    #[test]
    fn decrqss_reads_pen_margins_and_cursor_style() {
        let mut t = TermState::new(Config::default());
        t.cursor.pen.style.attributes.bold = true;
        t.cursor.pen.style.fg = Color::Palette(2);
        t.cursor.pen.style_id = None;
        t.cursor.pen.protected = true;
        t.margins.top = 2;
        t.margins.bottom = 9;
        t.margins.left = 4;
        t.margins.right = 39;
        t.cursor_shape = CursorShape::Bar;
        t.cursor_blink = true;
        t.conformance_level = 62;
        for req in [&b"m"[..], b"r", b"s", b" q", b"\"q", b"\"p"] {
            t.decrqss(req);
        }
        assert_eq!(
            String::from_utf8_lossy(&t.replies),
            "\x1bP1$r0;1;32m\x1b\\\x1bP1$r3;10r\x1b\\\x1bP1$r5;40s\x1b\\\
             \x1bP1$r5 q\x1b\\\x1bP1$r1\"q\x1b\\\x1bP1$r62;1\"p\x1b\\"
        );
        t.replies.clear();
        // DECSACE, DECSNLS, DECSLPP (VT510 DECRQSS table); 80x24 default.
        for (rect, req, want) in [
            (false, &b"*x"[..], "0*x"),
            (true, b"*x", "2*x"),
            (false, b"*|", "24*|"),
            (false, b"t", "24t"),
            // No status line: not supported (DECSSDT, DECSASD).
            (false, b"$~", ""),
            (false, b"$}", ""),
        ] {
            t.attr_change_rect = rect;
            t.decrqss(req);
            let r = String::from_utf8_lossy(&t.replies).into_owned();
            t.replies.clear();
            let want = if want.is_empty() {
                "\x1bP0$r\x1b\\".to_owned()
            } else {
                format!("\x1bP1$r{want}\x1b\\")
            };
            assert_eq!(r, want, "{req:?}");
        }
        for (shape, blink, want) in [
            (CursorShape::Block, true, "1"),
            (CursorShape::Block, false, "2"),
            (CursorShape::Underline, true, "3"),
            (CursorShape::Underline, false, "4"),
            (CursorShape::Bar, false, "6"),
        ] {
            t.cursor_shape = shape;
            t.cursor_blink = blink;
            t.decrqss(b" q");
            let r = String::from_utf8_lossy(&t.replies).into_owned();
            t.replies.clear();
            assert_eq!(r, format!("\x1bP1$r{want} q\x1b\\"));
        }
    }
}
