//! Colour resolution: from a cell's [`Style`] plus the terminal's colour
//! state and the view (selection) to the colours the frame draws
//! (renderer spec sections 5.1 and 7.4).
//!
//! Rules, in order:
//! 1. `bold_is_bright`: a bold cell whose foreground is palette 0-7 uses
//!    8-15 instead (foreground only).
//! 2. Default colours come from `Terminal::foreground_color` and
//!    `background_color` (theme plus OSC 10/11), palette entries from
//!    `Terminal::palette_color` (theme plus OSC 4).
//! 3. Inverse: SGR 7 exclusive-or DECSCNM (reverse video) swaps foreground
//!    and background. With DECSCNM the screen's own background (the clear
//!    colour) is the default foreground.
//! 4. Selection replaces the background with `selection_bg` and, when set,
//!    the foreground with `selection_fg`.
//! 5. Faint (SGR 2) draws text and its decorations at 50% alpha over the
//!    background (our choice).
//! 6. Invisible (SGR 8) draws no glyph and no decoration; the background
//!    stays.
//! 7. The underline colour is SGR 58 if set (palette or direct, no
//!    bold-is-bright), else the final foreground.
//!
//! There is no minimum-contrast adjustment: the spec does not define one.

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{Color, Rgb, Style, Underline};

use crate::RenderOptions;

/// The terminal's colour state, copied under the lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Colors {
    pub palette: [Rgb; 256],
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Option<Rgb>,
    /// DECSCNM (mode 5).
    pub reverse: bool,
}

impl Default for Colors {
    fn default() -> Self {
        let d = crabitty_vt_core::config::DefaultColors::default();
        Self {
            palette: d.palette,
            fg: d.foreground,
            bg: d.background,
            cursor: d.cursor,
            reverse: false,
        }
    }
}

impl Colors {
    pub fn from_terminal(term: &Terminal) -> Self {
        let mut palette = [Rgb::default(); 256];
        for (i, p) in palette.iter_mut().enumerate() {
            *p = term.palette_color(i as u8);
        }
        Self {
            palette,
            fg: term.foreground_color(),
            bg: term.background_color(),
            cursor: term.cursor_color(),
            reverse: term
                .mode(crabitty_vt_core::Mode::Dec(5))
                .as_bool()
                .unwrap_or(false),
        }
    }

    /// The screen background: what the clear colour and default-background
    /// cells show.
    pub fn screen_bg(&self) -> Rgb {
        if self.reverse { self.fg } else { self.bg }
    }

    /// The screen foreground (text of default-coloured cells).
    pub fn screen_fg(&self) -> Rgb {
        if self.reverse { self.bg } else { self.fg }
    }

    fn resolve(&self, c: Color, default: Rgb) -> Rgb {
        match c {
            Color::Default => default,
            Color::Palette(i) => self.palette[usize::from(i)],
            Color::Rgb(r, g, b) => Rgb::new(r, g, b),
        }
    }
}

/// Paint bits.
pub(crate) const STRIKE: u8 = 1;
pub(crate) const OVERLINE: u8 = 2;
pub(crate) const HIDDEN: u8 = 4;
pub(crate) const FAINT: u8 = 8;
/// The background is the screen background: no rectangle is drawn (the
/// clear colour shows, which carries the window opacity).
pub(crate) const BG_DEFAULT: u8 = 16;

/// The resolved colours and decorations of one cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Paint {
    pub fg: Rgb,
    pub bg: Rgb,
    pub deco: Rgb,
    pub underline: Underline,
    pub bits: u8,
}

impl Paint {
    pub fn has(&self, bit: u8) -> bool {
        self.bits & bit != 0
    }

    /// Text alpha: 50% when faint.
    pub fn alpha(&self) -> u8 {
        if self.has(FAINT) { 128 } else { 255 }
    }

    /// Premultiplied text colour.
    pub fn fg_premul(&self) -> [u8; 4] {
        premul(self.fg, self.alpha())
    }

    /// Premultiplied decoration colour.
    pub fn deco_premul(&self) -> [u8; 4] {
        premul(self.deco, self.alpha())
    }
}

/// `rgb * a / 255`, rounded, plus alpha.
pub(crate) fn premul(c: Rgb, a: u8) -> [u8; 4] {
    let m = |v: u8| ((u16::from(v) * u16::from(a) + 127) / 255) as u8;
    [m(c.r), m(c.g), m(c.b), a]
}

/// Opaque colour as an instance colour.
pub(crate) fn opaque(c: Rgb) -> [u8; 4] {
    [c.r, c.g, c.b, 255]
}

/// Resolves one cell (rules in the module documentation).
#[cfg(test)]
pub(crate) fn resolve(
    style: &Style,
    colors: &Colors,
    opts: &RenderOptions,
    selected: bool,
) -> Paint {
    resolve_marked(
        style,
        colors,
        selected.then_some((opts.selection_bg, opts.selection_fg)),
        opts,
    )
}

/// Resolves one cell; `mark` replaces the background and, when set, the
/// foreground (rule 4: the selection, or a search highlight, which uses the
/// same rule with its own colours).
pub(crate) fn resolve_marked(
    style: &Style,
    colors: &Colors,
    mark: Option<(Rgb, Option<Rgb>)>,
    opts: &RenderOptions,
) -> Paint {
    let a = style.attributes;
    let fg_color = match style.fg {
        Color::Palette(i) if a.bold && opts.bold_is_bright && i < 8 => Color::Palette(i + 8),
        c => c,
    };
    let mut fg = colors.resolve(fg_color, colors.fg);
    let mut bg = colors.resolve(style.bg, colors.bg);
    let swapped = a.inverse != colors.reverse;
    let mut bg_default = if swapped {
        std::mem::swap(&mut fg, &mut bg);
        colors.reverse && style.fg == Color::Default
    } else {
        !colors.reverse && style.bg == Color::Default
    };
    if let Some((mbg, mfg)) = mark {
        bg = mbg;
        bg_default = false;
        if let Some(sfg) = mfg {
            fg = sfg;
        }
    }
    let deco = match style.underline_color {
        Color::Default => fg,
        c => colors.resolve(c, fg),
    };
    let mut bits = 0;
    if a.strikethrough {
        bits |= STRIKE;
    }
    if a.overline {
        bits |= OVERLINE;
    }
    if a.invisible {
        bits |= HIDDEN;
    }
    if a.faint {
        bits |= FAINT;
    }
    if bg_default {
        bits |= BG_DEFAULT;
    }
    Paint {
        fg,
        bg,
        deco,
        underline: style.underline,
        bits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::grid::Attributes;

    fn colors() -> Colors {
        Colors::default()
    }

    fn style(fg: Color, bg: Color, f: impl FnOnce(&mut Attributes)) -> Style {
        let mut s = Style {
            fg,
            bg,
            ..Style::DEFAULT
        };
        f(&mut s.attributes);
        s
    }

    const FG: Rgb = Rgb::new(0xe5, 0xe5, 0xe5);
    const BG: Rgb = Rgb::new(0, 0, 0);

    /// The colour resolution table (renderer spec 13.1).
    #[test]
    fn resolution_table() {
        let c = colors();
        let p = c.palette;
        let bright = RenderOptions {
            bold_is_bright: true,
            ..RenderOptions::default()
        };
        let plain = RenderOptions::default();
        let rev = Colors {
            reverse: true,
            ..colors()
        };
        // (style, colors, options, selected) -> (fg, bg, bg_default)
        let rows: Vec<(Style, &Colors, &RenderOptions, bool, Rgb, Rgb, bool)> = vec![
            // defaults
            (Style::DEFAULT, &c, &plain, false, FG, BG, true),
            // palette fg and bg
            (
                style(Color::Palette(1), Color::Palette(4), |_| {}),
                &c,
                &plain,
                false,
                p[1],
                p[4],
                false,
            ),
            // direct colour
            (
                style(Color::Rgb(1, 2, 3), Color::Rgb(4, 5, 6), |_| {}),
                &c,
                &plain,
                false,
                Rgb::new(1, 2, 3),
                Rgb::new(4, 5, 6),
                false,
            ),
            // bold is bright: only palette 0-7, only foreground, only when on
            (
                style(Color::Palette(1), Color::Palette(1), |a| a.bold = true),
                &c,
                &bright,
                false,
                p[9],
                p[1],
                false,
            ),
            (
                style(Color::Palette(1), Color::Default, |a| a.bold = true),
                &c,
                &plain,
                false,
                p[1],
                BG,
                true,
            ),
            (
                style(Color::Palette(9), Color::Default, |a| a.bold = true),
                &c,
                &bright,
                false,
                p[9],
                BG,
                true,
            ),
            (
                style(Color::Palette(100), Color::Default, |a| a.bold = true),
                &c,
                &bright,
                false,
                p[100],
                BG,
                true,
            ),
            (
                style(Color::Default, Color::Default, |a| a.bold = true),
                &c,
                &bright,
                false,
                FG,
                BG,
                true,
            ),
            // inverse
            (
                style(Color::Default, Color::Default, |a| a.inverse = true),
                &c,
                &plain,
                false,
                BG,
                FG,
                false,
            ),
            (
                style(Color::Palette(2), Color::Palette(3), |a| a.inverse = true),
                &c,
                &plain,
                false,
                p[3],
                p[2],
                false,
            ),
            // reverse video: default cells show the screen background (fg)
            (Style::DEFAULT, &rev, &plain, false, BG, FG, true),
            (
                style(Color::Palette(2), Color::Default, |_| {}),
                &rev,
                &plain,
                false,
                BG,
                p[2],
                false,
            ),
            // reverse video plus SGR 7 cancel out
            (
                style(Color::Default, Color::Default, |a| a.inverse = true),
                &rev,
                &plain,
                false,
                FG,
                BG,
                false,
            ),
            // selection: background replaced, foreground kept
            (
                Style::DEFAULT,
                &c,
                &plain,
                true,
                FG,
                plain.selection_bg,
                false,
            ),
            (
                style(Color::Default, Color::Default, |a| a.inverse = true),
                &c,
                &plain,
                true,
                BG,
                plain.selection_bg,
                false,
            ),
        ];
        for (i, (s, cs, o, sel, fg, bg, bgd)) in rows.into_iter().enumerate() {
            let r = resolve(&s, cs, o, sel);
            assert_eq!((r.fg, r.bg, r.has(BG_DEFAULT)), (fg, bg, bgd), "row {i}");
        }
    }

    #[test]
    fn selection_foreground_override() {
        let o = RenderOptions {
            selection_fg: Some(Rgb::new(9, 9, 9)),
            ..RenderOptions::default()
        };
        let r = resolve(&Style::DEFAULT, &colors(), &o, true);
        assert_eq!(r.fg, Rgb::new(9, 9, 9));
        assert_eq!(r.deco, Rgb::new(9, 9, 9));
    }

    #[test]
    fn faint_invisible_and_decorations() {
        let c = colors();
        let o = RenderOptions::default();
        let mut s = style(Color::Rgb(200, 100, 50), Color::Default, |a| {
            a.faint = true;
            a.strikethrough = true;
            a.overline = true;
        });
        s.underline = Underline::Curly;
        let r = resolve(&s, &c, &o, false);
        assert_eq!(r.fg_premul(), [100, 50, 25, 128]);
        assert_eq!(r.deco, Rgb::new(200, 100, 50));
        assert!(r.has(STRIKE) && r.has(OVERLINE) && r.has(FAINT) && !r.has(HIDDEN));
        assert_eq!(r.underline, Underline::Curly);

        s.underline_color = Color::Palette(5);
        s.attributes.bold = true;
        let r = resolve(
            &s,
            &c,
            &RenderOptions {
                bold_is_bright: true,
                ..o.clone()
            },
            false,
        );
        assert_eq!(r.deco, c.palette[5], "SGR 58 is never brightened");

        let s = style(Color::Default, Color::Palette(1), |a| a.invisible = true);
        let r = resolve(&s, &c, &o, false);
        assert!(r.has(HIDDEN));
        assert_eq!(r.bg, c.palette[1]);
    }

    #[test]
    fn premultiplication() {
        assert_eq!(premul(Rgb::new(255, 128, 0), 255), [255, 128, 0, 255]);
        assert_eq!(premul(Rgb::new(255, 128, 0), 128), [128, 64, 0, 128]);
        assert_eq!(premul(Rgb::new(255, 255, 255), 0), [0, 0, 0, 0]);
    }

    #[test]
    fn colors_from_terminal_follow_osc() {
        let mut t = Terminal::new(crabitty_vt_core::Config::default());
        t.advance(b"\x1b]4;1;rgb:12/34/56\x07\x1b]10;rgb:01/02/03\x07\x1b]11;rgb:04/05/06\x07");
        t.advance(b"\x1b]12;rgb:07/08/09\x07\x1b[?5h");
        let c = Colors::from_terminal(&t);
        assert_eq!(c.palette[1], Rgb::new(0x12, 0x34, 0x56));
        assert_eq!(c.fg, Rgb::new(1, 2, 3));
        assert_eq!(c.bg, Rgb::new(4, 5, 6));
        assert_eq!(c.cursor, Some(Rgb::new(7, 8, 9)));
        assert!(c.reverse);
        assert_eq!(c.screen_bg(), c.fg);
    }
}
