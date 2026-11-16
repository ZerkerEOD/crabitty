//! Renditions, protection and cursor style. Owned by WP-term-b.
//!
//! SGR: ECMA-48 8.3.117; xterm ctlseqs "Character Attributes (SGR)" for
//! 21, 53/55, 90-97, 100-107, 38/48 with `;5;n` and `;2;r;g;b`; ITU T.416
//! (ISO 8613-6) 13.1.8 for the colon forms `38:2:<cs>:r:g:b` and `38:5:n`;
//! the Kitty / VTE underline extensions `4:0`..`4:5` and 58/59.

use super::TermState;
use super::state::{CursorShape, Protection};
use crate::grid::{Color, Style, Underline};
use crate::parser::{Csi, Params};

/// The 256-colour index, or `None` when out of range.
fn index(v: Option<u16>) -> Option<Color> {
    u8::try_from(v?).ok().map(Color::Palette)
}

/// An RGB colour from three components, or `None` when one is out of range
/// (an empty component reads as 0, ITU T.416 default).
fn rgb(r: Option<u16>, g: Option<u16>, b: Option<u16>) -> Option<Color> {
    let c = |v: Option<u16>| u8::try_from(v.unwrap_or(0)).ok();
    Some(Color::Rgb(c(r)?, c(g)?, c(b)?))
}

/// Parses an extended colour (38, 48 or 58) at top-level parameter `i`.
/// Returns the colour (if valid) and the index of the next parameter to
/// read.
///
/// Colon form (one parameter with sub-parameters): `38:5:n`, `38:2:cs:r:g:b`
/// (T.416, colour-space id ignored, may be empty) and `38:2:r:g:b` (xterm
/// accepts both). Semicolon form: `38;5;n` consumes two more parameters,
/// `38;2;r;g;b` four (xterm ctlseqs). A form that runs past the end of the
/// list is ignored; other colour spaces (0, 1, 3, 4) are ignored, in the
/// semicolon form consuming only the selector.
fn extended(p: &Params, i: usize, group_len: usize) -> (Option<Color>, usize) {
    if group_len > 1 {
        let next = i + group_len;
        let colour = match p.get(i + 1) {
            Some(5) if group_len >= 3 => index(p.get(i + 2)),
            Some(2) if group_len >= 6 => rgb(p.get(i + 3), p.get(i + 4), p.get(i + 5)),
            Some(2) if group_len == 5 => rgb(p.get(i + 2), p.get(i + 3), p.get(i + 4)),
            _ => None,
        };
        return (colour, next);
    }
    // Semicolon form: the selector and arguments are top-level parameters.
    // An argument that carries sub-parameters makes the colour invalid; the
    // sub-parameters are skipped with it.
    let len = p.len();
    let skip_subs = |mut k: usize| {
        while p.is_sub(k) {
            k += 1;
        }
        k
    };
    if i + 1 >= len {
        return (None, len);
    }
    if p.is_sub(i + 2) {
        return (None, skip_subs(i + 2));
    }
    match p.get(i + 1) {
        Some(5) if i + 2 < len => {
            let c = if p.is_sub(i + 3) {
                None
            } else {
                index(p.get(i + 2))
            };
            (c, skip_subs(i + 3))
        }
        Some(2) if i + 4 < len => {
            let c = if (3..=5).any(|k| p.is_sub(i + k)) {
                None
            } else {
                rgb(p.get(i + 2), p.get(i + 3), p.get(i + 4))
            };
            (c, skip_subs(i + 5))
        }
        // Truncated `38;5` / `38;2;r;g`: nothing more to read.
        Some(5 | 2) => (None, len),
        _ => (None, i + 2),
    }
}

/// Applies the SGR parameter list to `style`.
fn apply_sgr(style: &mut Style, p: &Params) {
    if p.is_empty() {
        *style = Style::DEFAULT;
        return;
    }
    let mut i = 0;
    while i < p.len() {
        // The group: parameter `i` and its sub-parameters.
        let mut len = 1;
        while p.is_sub(i + len) {
            len += 1;
        }
        let a = &mut style.attributes;
        let mut next = i + len;
        match p.get(i).unwrap_or(0) {
            0 => *style = Style::DEFAULT,
            1 => a.bold = true,
            2 => a.faint = true,
            3 => a.italic = true,
            4 if len > 1 => {
                // `4:n` (the Kitty underline extension; `4:` reads as 4:0).
                let u = match p.get(i + 1).unwrap_or(0) {
                    0 => Some(Underline::None),
                    1 => Some(Underline::Single),
                    2 => Some(Underline::Double),
                    3 => Some(Underline::Curly),
                    4 => Some(Underline::Dotted),
                    5 => Some(Underline::Dashed),
                    _ => None,
                };
                if let Some(u) = u {
                    style.underline = u;
                }
            }
            4 => style.underline = Underline::Single,
            5 | 6 => a.blink = true,
            7 => a.inverse = true,
            8 => a.invisible = true,
            9 => a.strikethrough = true,
            // ECMA-48: doubly underlined (xterm ctlseqs agrees).
            21 => style.underline = Underline::Double,
            22 => {
                a.bold = false;
                a.faint = false;
            }
            23 => a.italic = false,
            24 => style.underline = Underline::None,
            25 => a.blink = false,
            27 => a.inverse = false,
            28 => a.invisible = false,
            29 => a.strikethrough = false,
            n @ 30..=37 => style.fg = Color::Palette((n - 30) as u8),
            39 => style.fg = Color::Default,
            n @ 40..=47 => style.bg = Color::Palette((n - 40) as u8),
            49 => style.bg = Color::Default,
            53 => a.overline = true,
            55 => a.overline = false,
            59 => style.underline_color = Color::Default,
            n @ 90..=97 => style.fg = Color::Palette((n - 90 + 8) as u8),
            n @ 100..=107 => style.bg = Color::Palette((n - 100 + 8) as u8),
            n @ (38 | 48 | 58) => {
                let (colour, after) = extended(p, i, len);
                next = after.max(i + 1);
                if let Some(c) = colour {
                    match n {
                        38 => style.fg = c,
                        48 => style.bg = c,
                        _ => style.underline_color = c,
                    }
                }
            }
            // Unknown parameters are ignored; the rest still applies.
            _ => {}
        }
        i = next;
    }
}

impl TermState {
    /// SPA (`ESC V`, ECMA-48 8.3.143): characters written from now on are
    /// guarded, and the ISO protection model applies.
    pub(super) fn spa(&mut self) {
        self.cursor.pen.protected = true;
        self.protection = Protection::Iso;
    }

    /// EPA (`ESC W`, ECMA-48 8.3.49): end of the guarded area.
    pub(super) fn epa(&mut self) {
        self.cursor.pen.protected = false;
    }

    /// Whether ED, EL, ECH and DECERA must keep protected cells: only under
    /// ISO protection (ECMA-48 ERM reset, PROTECT). DEC protection binds
    /// only the selective functions (DEC STD 070 DECSCA).
    pub(super) fn iso_protected(&self) -> bool {
        self.protection == Protection::Iso
    }

    /// SGR (`CSI Pm m`). The pen's cached style id is dropped when the
    /// rendition changes (spec "Styles").
    pub(super) fn sgr(&mut self, csi: &Csi<'_>) {
        let mut style = self.cursor.pen.style;
        apply_sgr(&mut style, csi.params);
        if style != self.cursor.pen.style {
            self.cursor.pen.style = style;
            self.cursor.pen.style_id = None;
        }
    }

    /// DECSCA (`CSI Ps " q`, DEC STD 070): 1 makes characters written from
    /// now on not erasable by DECSED, DECSEL and DECSERA, and selects the
    /// DEC protection model; 0 and 2 make them erasable. Other values are
    /// ignored.
    pub(super) fn decsca(&mut self, csi: &Csi<'_>) {
        match csi.params.get(0).unwrap_or(0) {
            1 => {
                self.cursor.pen.protected = true;
                self.protection = Protection::Dec;
            }
            0 | 2 => self.cursor.pen.protected = false,
            _ => {}
        }
    }

    /// DECSCUSR (`CSI Ps SP q`, xterm ctlseqs): 0 and 1 blinking block,
    /// 2 steady block, 3/4 blinking/steady underline, 5/6 blinking/steady
    /// bar. Other values are ignored. 0 also records that the program
    /// returned the choice to the host (`CursorView::shape_chosen` false);
    /// 1 to 6 record an explicit choice.
    pub(super) fn decscusr(&mut self, csi: &Csi<'_>) {
        let ps = csi.params.get(0).unwrap_or(0);
        let (shape, blink) = match ps {
            0 | 1 => (CursorShape::Block, true),
            2 => (CursorShape::Block, false),
            3 => (CursorShape::Underline, true),
            4 => (CursorShape::Underline, false),
            5 => (CursorShape::Bar, true),
            6 => (CursorShape::Bar, false),
            _ => return,
        };
        self.cursor_shape = shape;
        self.cursor_blink = blink;
        self.cursor_shape_chosen = ps != 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(s: &str) -> Params {
        // "1;2:3" -> parts
        let mut parts = Vec::new();
        let mut sub = false;
        for tok in s.split_inclusive([';', ':']) {
            let (v, sep) = match tok.strip_suffix([';', ':']) {
                Some(v) => (v, tok.chars().last()),
                None => (tok, None),
            };
            parts.push((v.parse::<u16>().ok(), sub));
            sub = sep == Some(':');
        }
        if s.ends_with([';', ':']) {
            parts.push((None, sub));
        }
        Params::from_parts(&parts)
    }

    fn sgr(s: &str) -> Style {
        let mut st = Style::DEFAULT;
        apply_sgr(&mut st, &params(s));
        st
    }

    #[test]
    fn colon_forms() {
        assert_eq!(sgr("38:2::1:2:3").fg, Color::Rgb(1, 2, 3));
        assert_eq!(sgr("38:2:9:1:2:3").fg, Color::Rgb(1, 2, 3));
        assert_eq!(sgr("38:2:1:2:3").fg, Color::Rgb(1, 2, 3));
        assert_eq!(sgr("48:5:200").bg, Color::Palette(200));
        assert_eq!(sgr("38:5").fg, Color::Default);
        assert_eq!(sgr("38:2:1:2").fg, Color::Default);
        assert_eq!(sgr("58:2::1:2:3;1").underline_color, Color::Rgb(1, 2, 3));
        assert!(sgr("58:2::1:2:3;1").attributes.bold);
    }

    #[test]
    fn semicolon_forms() {
        assert_eq!(sgr("38;2;1;2;3").fg, Color::Rgb(1, 2, 3));
        assert_eq!(sgr("38;5;7;1").fg, Color::Palette(7));
        assert!(sgr("38;5;7;1").attributes.bold);
        // An empty component is 0.
        assert_eq!(sgr("38;2;;2;3").fg, Color::Rgb(0, 2, 3));
        // Unknown colour space: only the selector is consumed.
        assert!(sgr("38;9;1").attributes.bold);
        // Mixed forms are not colours.
        assert_eq!(sgr("38;2:1:2:3").fg, Color::Default);
    }

    #[test]
    fn empty_and_zero() {
        assert_eq!(sgr(""), Style::DEFAULT);
        assert_eq!(sgr(";"), Style::DEFAULT);
        assert!(sgr(";1").attributes.bold);
    }
}
