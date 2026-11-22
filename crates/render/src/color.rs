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
//! 8. Minimum contrast (`minimum_contrast` above 1; [`readable`]): a
//!    foreground whose contrast ratio against the final background is
//!    below the setting is mixed towards white or black until it reaches
//!    it ([`ensure_contrast`](crate::ensure_contrast)). Faint text is
//!    judged as it shows after rule 5. A cell on the default background
//!    of a see-through window (`opacity` below 1) is judged against that
//!    background with a mid-grey backdrop let through
//!    ([`seen_through`](crate::seen_through)). An underline colour that follows
//!    the foreground follows the new one; an SGR 58 colour is left alone,
//!    and so is invisible text. The capture keeps the colour as asked for
//!    box-drawing, block, legacy computing and powerline characters
//!    ([`keeps_its_colour`](crate::contrast::keeps_its_colour)).

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{Color, Rgb, Style, Underline};

use crate::RenderOptions;
use crate::contrast::{ContrastMemo, FAINT_ALPHA, seen_through};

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
        if self.has(FAINT) { FAINT_ALPHA } else { 255 }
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
    let mut paint = resolve_marked(
        style,
        colors,
        selected.then_some((opts.selection_bg, opts.selection_fg)),
        opts,
    );
    readable(&mut paint, style, opts, &mut ContrastMemo::default());
    paint
}

/// Rule 8: brings the text of `paint`, which [`resolve_marked`] gave for
/// `style`, to the minimum contrast. Only a text too close to its
/// background is changed: the text colour, and the decoration colour
/// when that follows the text. Returns whether it changed anything.
/// `memo` is the capture's memo of the pairs judged so far.
///
/// The caller draws a cell whose character keeps its colour
/// ([`keeps_its_colour`](crate::contrast::keeps_its_colour)) with the
/// paint as it was. This is a step of its own, after rules 1 to 7, so
/// that with the setting off a capture pays one comparison per run of
/// cells and nothing else.
#[inline(always)]
pub(crate) fn readable(
    paint: &mut Paint,
    style: &Style,
    opts: &RenderOptions,
    memo: &mut ContrastMemo,
) -> bool {
    if opts.minimum_contrast <= 1.0 || opts.minimum_contrast.is_nan() || paint.has(HIDDEN) {
        return false;
    }
    // A cell that shows the default background shows it at the window
    // opacity: it is judged with what is behind the window let through.
    let behind = if paint.has(BG_DEFAULT) && opts.opacity < 1.0 {
        seen_through(paint.bg, opts.opacity)
    } else {
        paint.bg
    };
    let text = memo.text(paint.fg, behind, opts.minimum_contrast, paint.has(FAINT));
    if text == paint.fg {
        return false;
    }
    if style.underline_color == Color::Default {
        paint.deco = text;
    }
    paint.fg = text;
    true
}

/// Resolves one cell by rules 1 to 7: the paint as the program asked for
/// it. `mark` replaces the background and, when set, the foreground (rule
/// 4: the selection, or a search highlight, which uses the same rule with
/// its own colours). Rule 8 is [`readable`], applied to the result.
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

    /// The paint drawn and the paint as asked.
    fn two(
        style: &Style,
        colors: &Colors,
        mark: Option<(Rgb, Option<Rgb>)>,
        opts: &RenderOptions,
    ) -> (Paint, Paint) {
        let asked = resolve_marked(style, colors, mark, opts);
        let mut drawn = asked;
        let changed = readable(&mut drawn, style, opts, &mut ContrastMemo::default());
        assert_eq!(changed, drawn != asked);
        (drawn, asked)
    }

    fn at_least(minimum: f32) -> RenderOptions {
        RenderOptions {
            minimum_contrast: minimum,
            ..RenderOptions::default()
        }
    }

    const DARK_BLUE: Rgb = Rgb::new(0, 0, 0x5f);

    #[test]
    fn minimum_contrast_changes_only_text_that_is_too_close() {
        let c = colors();
        let o = at_least(3.0);
        assert_eq!(c.palette[17], DARK_BLUE);
        // Colour 17 on the black default background: drawn lighter, and
        // the caller gets the colour as asked beside it.
        let mut s = style(Color::Palette(17), Color::Default, |_| {});
        s.underline = Underline::Single;
        let (drawn, asked) = two(&s, &c, None, &o);
        assert_eq!(asked, two(&s, &c, None, &at_least(1.0)).0);
        assert_eq!((asked.fg, asked.deco), (DARK_BLUE, DARK_BLUE));
        assert_eq!(drawn.fg, Rgb::new(0x53, 0x53, 0x93));
        assert_eq!(drawn.deco, drawn.fg, "the underline follows the text");
        assert_eq!(
            (drawn.bg, drawn.bits, drawn.underline),
            (asked.bg, asked.bits, asked.underline)
        );
        assert!(drawn.has(BG_DEFAULT));
        // An underline colour of its own stays as asked.
        s.underline_color = Color::Palette(18);
        let (drawn, asked) = two(&s, &c, None, &o);
        assert_eq!(drawn.fg, Rgb::new(0x53, 0x53, 0x93));
        assert_eq!((drawn.deco, asked.deco), (c.palette[18], c.palette[18]));
        // Text that reads well is the same paint twice.
        let s = style(Color::Palette(1), Color::Default, |_| {});
        let (drawn, asked) = two(&s, &c, None, &o);
        assert_eq!(drawn, asked);
        assert_eq!(drawn.fg, c.palette[1]);
        // Text in exactly the background's colour becomes readable.
        let s = style(Color::Palette(16), Color::Default, |_| {});
        assert_eq!(resolve(&s, &c, &o, false).fg, Rgb::new(0x5a, 0x5a, 0x5a));
        // Invisible text stays as it is: nothing of it is drawn.
        let s = style(Color::Palette(17), Color::Default, |a| a.invisible = true);
        let (drawn, asked) = two(&s, &c, None, &o);
        assert_eq!(drawn, asked);
        assert!(drawn.has(HIDDEN));
        assert_eq!(drawn.fg, DARK_BLUE);
    }

    #[test]
    fn text_on_a_see_through_background_is_judged_with_the_backdrop() {
        let c = colors();
        let opaque = at_least(3.0);
        let glass = RenderOptions {
            opacity: 0.72,
            ..at_least(3.0)
        };
        let behind = crate::seen_through(c.bg, 0.72);
        // Black text on the default background: raised further where the
        // background lets the backdrop through, and it reads on both.
        let s = style(Color::Palette(16), Color::Default, |_| {});
        let (solid, _) = two(&s, &c, None, &opaque);
        let (seen, asked) = two(&s, &c, None, &glass);
        assert_eq!(solid.fg, Rgb::new(0x5a, 0x5a, 0x5a));
        assert!(crate::contrast_ratio(solid.fg, behind) < 3.0);
        assert!(crate::contrast_ratio(seen.fg, behind) >= 3.0);
        assert!(crate::contrast_ratio(seen.fg, c.bg) > crate::contrast_ratio(solid.fg, c.bg));
        // The cell keeps its background and stays see-through.
        assert_eq!((seen.bg, seen.bits), (asked.bg, asked.bits));
        assert!(seen.has(BG_DEFAULT));
        // The default text reads there as it is.
        let (seen, asked) = two(&Style::DEFAULT, &c, None, &glass);
        assert_eq!(seen, asked);
        // A background a program set is drawn opaque: the same text as in
        // an opaque window.
        let s = style(Color::Palette(17), Color::Palette(16), |_| {});
        assert_eq!(two(&s, &c, None, &glass).0, two(&s, &c, None, &opaque).0);
        // So is the selection's.
        let sel = Some((glass.selection_bg, glass.selection_fg));
        let s = style(Color::Palette(16), Color::Default, |_| {});
        assert_eq!(two(&s, &c, sel, &glass).0, two(&s, &c, sel, &opaque).0);
        // Off stays off.
        let off = RenderOptions {
            opacity: 0.72,
            ..at_least(1.0)
        };
        let (seen, asked) = two(&s, &c, None, &off);
        assert_eq!(seen, asked);
    }

    #[test]
    fn minimum_contrast_is_judged_against_the_background_drawn() {
        let c = colors();
        let o = at_least(3.0);
        // Inverse: the dark blue is the background, the black default
        // background the text.
        let s = style(Color::Palette(17), Color::Default, |a| a.inverse = true);
        let r = resolve(&s, &c, &o, false);
        assert_eq!(r.bg, DARK_BLUE);
        assert_ne!(r.fg, BG);
        assert!(crate::contrast_ratio(r.fg, r.bg) >= 3.0);
        // Selected: readable text on the selection's background stays,
        // and text that the selection's colour swallows is corrected
        // against that colour, not against the cell's own background.
        let sel = RenderOptions {
            selection_bg: Rgb::new(0xdd, 0xdd, 0xdd),
            ..at_least(3.0)
        };
        let r = resolve(&Style::DEFAULT, &c, &sel, true);
        assert_eq!(r.bg, sel.selection_bg);
        assert_ne!(r.fg, FG, "light text on a light selection");
        assert!(crate::contrast_ratio(r.fg, r.bg) >= 3.0);
        assert!(crate::contrast_ratio(FG, BG) >= 3.0);
        let s = style(Color::Palette(17), Color::Default, |_| {});
        assert_eq!(
            resolve(&s, &c, &sel, true).fg,
            DARK_BLUE,
            "dark text reads on the light selection"
        );
        // A selection text colour of its own is corrected the same way.
        let both = RenderOptions {
            selection_fg: Some(Rgb::new(0xd0, 0xd0, 0xd0)),
            ..sel.clone()
        };
        let r = resolve(&Style::DEFAULT, &c, &both, true);
        assert!(crate::contrast_ratio(r.fg, r.bg) >= 3.0);
        assert_eq!(r.deco, r.fg);
        // A search match: its background, with and without its own text
        // colour.
        let mark_bg = Rgb::new(0x10, 0x10, 0x40);
        let s = style(Color::Palette(17), Color::Default, |_| {});
        let (drawn, asked) = two(&s, &c, Some((mark_bg, None)), &o);
        assert_eq!(
            (asked.fg, asked.bg, drawn.bg),
            (DARK_BLUE, mark_bg, mark_bg)
        );
        assert!(crate::contrast_ratio(drawn.fg, mark_bg) >= 3.0);
        let (drawn, asked) = two(
            &s,
            &c,
            Some((mark_bg, Some(Rgb::new(0x20, 0x20, 0x50)))),
            &o,
        );
        assert_eq!(asked.fg, Rgb::new(0x20, 0x20, 0x50));
        assert!(crate::contrast_ratio(drawn.fg, mark_bg) >= 3.0);
        assert!(!drawn.has(BG_DEFAULT));
    }

    #[test]
    fn minimum_contrast_judges_faint_text_as_it_shows() {
        let c = colors();
        let o = at_least(3.0);
        // A mid grey reads on black (5.3) but not at half strength (2).
        let grey = Color::Rgb(0x80, 0x80, 0x80);
        let plain = resolve(&style(grey, Color::Default, |_| {}), &c, &o, false);
        assert_eq!(plain.fg, Rgb::new(0x80, 0x80, 0x80));
        let faint = resolve(
            &style(grey, Color::Default, |a| a.faint = true),
            &c,
            &o,
            false,
        );
        assert!(faint.has(FAINT));
        assert_eq!(faint.fg, Rgb::new(0xb3, 0xb3, 0xb3));
        assert_eq!(faint.fg_premul(), [0x5a, 0x5a, 0x5a, 128]);
        // Off: as asked.
        let off = resolve(
            &style(grey, Color::Default, |a| a.faint = true),
            &c,
            &at_least(1.0),
            false,
        );
        assert_eq!(off.fg, Rgb::new(0x80, 0x80, 0x80));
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
