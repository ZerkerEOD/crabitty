//! The plugin panels' style sheet, coloured from the terminal's theme.
//!
//! Panels are drawn on the theme's background with its foreground, so a
//! panel looks like part of the terminal rather than a stock GTK window.
//! Secondary text (row details, captions, help) is the foreground moved
//! towards the background only as far as a contrast of 4.5:1 allows
//! (WCAG 2 "AA" for body text); warning, error and accent tones come from
//! the theme's palette (as the tab strip resolves them) and are adjusted
//! the same way when the theme's colour is too faint on its background.
//!
//! The provider is installed when the first panel opens, never earlier
//! (nothing here runs before the first frame), and reloaded when a config
//! reload changes the colours. Every rule is scoped to the panel window's
//! class, so the terminal windows (and their transparency) are untouched,
//! and the panel background is opaque whatever `window.opacity` says.

use std::cell::RefCell;

use crabitty_config::model::Colors;
use crabitty_core::chrome::ChromeColors;
use gtk4::gdk;

/// The CSS class of a plugin panel window.
pub(crate) const WINDOW_CLASS: &str = "plugin-panel";

/// The contrast secondary text keeps against its background.
pub(crate) const MIN_CONTRAST: f64 = 4.5;

/// Straight sRGB.
pub(crate) type Rgb = [u8; 3];

fn channel(v: u8) -> f64 {
    let c = f64::from(v) / 255.0;
    if c <= 0.039_28 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2 relative luminance.
fn luminance(c: Rgb) -> f64 {
    0.2126 * channel(c[0]) + 0.7152 * channel(c[1]) + 0.0722 * channel(c[2])
}

/// WCAG 2 contrast ratio, 1 to 21.
pub(crate) fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// `a` moved towards `b` by `t` (0..=1).
fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let m = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// Black or white, whichever reads better on `bg` (at least 4.58:1 on
/// any colour).
fn black_or_white(bg: Rgb) -> Rgb {
    if contrast([0, 0, 0], bg) >= contrast([255, 255, 255], bg) {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    }
}

/// Secondary text on `bg`: the foreground dimmed towards the background
/// (by at most 40 %) as far as [`MIN_CONTRAST`] allows. When even the
/// foreground is too faint, black or white.
pub(crate) fn secondary_text(fg: Rgb, bg: Rgb) -> Rgb {
    (0..=8)
        .rev()
        .map(|step| mix(fg, bg, f64::from(step) * 0.05))
        .find(|c| contrast(*c, bg) >= MIN_CONTRAST)
        .unwrap_or_else(|| black_or_white(bg))
}

/// `tone` on `bg`, moved towards `fg` until it reaches [`MIN_CONTRAST`]
/// (black or white when nothing does).
pub(crate) fn readable(tone: Rgb, fg: Rgb, bg: Rgb) -> Rgb {
    (0..=10)
        .map(|step| mix(tone, fg, f64::from(step) * 0.1))
        .find(|c| contrast(*c, bg) >= MIN_CONTRAST)
        .unwrap_or_else(|| black_or_white(bg))
}

/// The colours a panel is drawn with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelColors {
    pub bg: Rgb,
    pub fg: Rgb,
    pub secondary: Rgb,
    /// Entries, text views, the search field.
    pub field: Rgb,
    /// Buttons, neutral badges.
    pub raised: Rgb,
    pub raised_hover: Rgb,
    pub border: Rgb,
    pub selected_bg: Rgb,
    pub selected_fg: Rgb,
    pub selected_secondary: Rgb,
    /// Tone text on the background: accent, warning, error.
    pub tones: [Rgb; 3],
    /// Badge backgrounds and text per tone (accent, warning, error).
    pub pill_bg: [Rgb; 3],
    pub pill_fg: [Rgb; 3],
    /// Button fills per tone (accent, error) and their text.
    pub button_bg: [Rgb; 2],
    pub button_fg: [Rgb; 2],
}

fn rgb(c: crabitty_config::ColorValue) -> Rgb {
    [c.r, c.g, c.b]
}

fn rgb4(c: [u8; 4]) -> Rgb {
    [c[0], c[1], c[2]]
}

impl PanelColors {
    /// From the theme's resolved `[colors]`.
    pub(crate) fn from_theme(c: &Colors) -> Self {
        let bg = rgb(c.background);
        let fg = rgb(c.foreground);
        let chrome = ChromeColors::from_config(c);
        let raw = [
            rgb4(chrome.accent),
            rgb4(chrome.warning),
            rgb4(chrome.error),
        ];
        let tones = raw.map(|t| readable(t, fg, bg));
        let pill_bg = raw.map(|t| mix(bg, t, 0.22));
        let pill_fg = [0, 1, 2].map(|i| readable(raw[i], fg, pill_bg[i]));
        let selected_bg = rgb(c.selection_background);
        let selected_fg = c.selection_foreground.map_or(fg, rgb);
        let selected_fg = readable(selected_fg, selected_fg, selected_bg);
        let button_bg = [raw[0], raw[2]];
        Self {
            bg,
            fg,
            secondary: secondary_text(fg, bg),
            field: mix(bg, fg, 0.06),
            raised: mix(bg, fg, 0.12),
            raised_hover: mix(bg, fg, 0.18),
            border: mix(bg, fg, 0.25),
            selected_bg,
            selected_fg,
            selected_secondary: secondary_text(selected_fg, selected_bg),
            tones,
            pill_bg,
            pill_fg,
            button_bg,
            button_fg: button_bg.map(black_or_white),
        }
    }
}

fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// The style sheet for `c`. Every rule is under `window.plugin-panel`.
pub(crate) fn css(c: &PanelColors) -> String {
    let w = format!("window.{WINDOW_CLASS}");
    let (bg, fg, sec) = (hex(c.bg), hex(c.fg), hex(c.secondary));
    let (field, raised, hover, border) = (
        hex(c.field),
        hex(c.raised),
        hex(c.raised_hover),
        hex(c.border),
    );
    let (sel_bg, sel_fg, sel_sec) = (
        hex(c.selected_bg),
        hex(c.selected_fg),
        hex(c.selected_secondary),
    );
    let mut s = format!(
        "{w}, {w}.translucent-background {{ background-color: {bg}; color: {fg}; }}\n\
         {w} .view, {w} listview, {w} textview, {w} textview > text, \
         {w} scrolledwindow {{ background-color: {bg}; color: {fg}; }}\n\
         {w} .dim-label {{ opacity: 1; color: {sec}; }}\n\
         {w} .panel-heading {{ font-weight: bold; font-size: 1.15em; }}\n\
         {w} .panel-caption {{ color: {sec}; font-size: 0.9em; }}\n\
         {w} listview > row {{ padding: 0; background-color: {bg}; color: {fg}; }}\n\
         {w} listview > row:hover {{ background-color: {field}; }}\n\
         {w} listview > row:selected {{ background-color: {sel_bg}; color: {sel_fg}; }}\n\
         {w} .panel-row-detail {{ color: {sec}; font-size: 0.92em; }}\n\
         {w} listview > row:selected .panel-row-detail {{ color: {sel_sec}; }}\n\
         {w} .panel-group {{ font-weight: bold; color: {fg}; }}\n\
         {w} .panel-empty {{ color: {sec}; }}\n\
         {w} .panel-pill {{ font-size: 0.85em; padding: 1px 8px; border-radius: 999px; \
         background-color: {raised}; color: {fg}; }}\n\
         {w} entry, {w} spinbutton, {w} dropdown > button, {w} textview.panel-field > text \
         {{ background-color: {field}; background-image: none; color: {fg}; \
         border: 1px solid {border}; box-shadow: none; }}\n\
         {w} button {{ background-color: {raised}; background-image: none; color: {fg}; \
         border: 1px solid {border}; box-shadow: none; }}\n\
         {w} button:hover {{ background-color: {hover}; }}\n\
         {w} button:disabled {{ color: {sec}; }}\n\
         {w} popover > contents {{ background-color: {field}; color: {fg}; }}\n"
    );
    for (i, tone) in ["accent", "warning", "error"].iter().enumerate() {
        let (t, pb, pf) = (hex(c.tones[i]), hex(c.pill_bg[i]), hex(c.pill_fg[i]));
        s.push_str(&format!(
            "{w} .tone-{tone} {{ color: {t}; }}\n\
             {w} listview > row:selected .tone-{tone} {{ color: {sel_fg}; }}\n\
             {w} .panel-pill.tone-{tone}, {w} listview > row:selected .panel-pill.tone-{tone} \
             {{ background-color: {pb}; color: {pf}; }}\n"
        ));
    }
    // The caption of an untrusted plugin is a warning.
    s.push_str(&format!(
        "{w} .panel-caption.untrusted {{ color: {}; }}\n",
        hex(c.tones[1])
    ));
    for (i, class) in ["suggested-action", "destructive-action"]
        .iter()
        .enumerate()
    {
        let (b, f) = (hex(c.button_bg[i]), hex(c.button_fg[i]));
        s.push_str(&format!(
            "{w} button.{class} {{ background-color: {b}; color: {f}; border-color: {b}; }}\n"
        ));
    }
    s
}

thread_local! {
    static PROVIDER: RefCell<Option<(gtk4::CssProvider, PanelColors)>> =
        const { RefCell::new(None) };
}

/// Installs the style sheet for `colors` (the first panel), or reloads it
/// when the colours changed.
pub(crate) fn ensure(display: &gdk::Display, colors: &Colors) {
    let want = PanelColors::from_theme(colors);
    PROVIDER.with(|p| {
        let mut p = p.borrow_mut();
        match p.as_mut() {
            Some((provider, have)) => {
                if *have != want {
                    provider.load_from_string(&css(&want));
                    *have = want;
                }
            }
            None => {
                let provider = gtk4::CssProvider::new();
                provider.load_from_string(&css(&want));
                gtk4::style_context_add_provider_for_display(
                    display,
                    &provider,
                    gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
                *p = Some((provider, want));
            }
        }
    });
}

/// A config reload: restyles open panels when a panel has been opened
/// before (otherwise nothing; the first panel reads the theme itself).
pub(crate) fn theme_changed(colors: &Colors) {
    let installed = PROVIDER.with(|p| p.borrow().is_some());
    if installed && let Some(d) = gdk::Display::default() {
        ensure(&d, colors);
    }
}

/// The colours in force, when the style sheet is installed (tests).
pub(crate) fn installed() -> Option<PanelColors> {
    PROVIDER.with(|p| p.borrow().as_ref().map(|(_, c)| *c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light() -> Colors {
        crabitty_config::theme_colors(
            None,
            &crabitty_config::model::ThemeSetting::Name("sand-dollar".into()),
        )
        .expect("bundled light theme")
    }

    #[test]
    fn contrast_matches_wcag() {
        assert!((contrast([0, 0, 0], [255, 255, 255]) - 21.0).abs() < 1e-9);
        assert!((contrast([10, 20, 30], [10, 20, 30]) - 1.0).abs() < 1e-9);
        // #767676 on white is the classic 4.5:1 grey.
        assert!((contrast([0x76, 0x76, 0x76], [255, 255, 255]) - 4.54).abs() < 0.01);
    }

    #[test]
    fn secondary_text_is_dimmer_but_readable_on_default_and_light_themes() {
        for colors in [Colors::default(), light()] {
            let (fg, bg) = (rgb(colors.foreground), rgb(colors.background));
            let s = secondary_text(fg, bg);
            assert!(contrast(s, bg) >= MIN_CONTRAST, "{s:?} on {bg:?}");
            assert!(
                contrast(s, bg) < contrast(fg, bg),
                "secondary {s:?} is dimmer than {fg:?}"
            );
            let p = PanelColors::from_theme(&colors);
            assert_eq!(p.secondary, s);
            assert!(contrast(p.selected_secondary, p.selected_bg) >= MIN_CONTRAST);
            assert!(contrast(p.selected_fg, p.selected_bg) >= MIN_CONTRAST);
            for i in 0..3 {
                assert!(contrast(p.tones[i], bg) >= MIN_CONTRAST, "tone {i}");
                assert!(
                    contrast(p.pill_fg[i], p.pill_bg[i]) >= MIN_CONTRAST,
                    "pill {i}"
                );
            }
            for i in 0..2 {
                assert!(contrast(p.button_fg[i], p.button_bg[i]) >= 4.5);
            }
        }
        // The light theme really is light: the check covers both kinds.
        assert!(luminance(rgb(light().background)) > 0.5);
        assert!(luminance(rgb(Colors::default().background)) < 0.1);
    }

    #[test]
    fn secondary_text_always_reaches_the_minimum() {
        // Including themes whose own foreground is too faint.
        let steps = [0u8, 40, 90, 128, 170, 220, 255];
        for &a in &steps {
            for &b in &steps {
                for &c in &steps {
                    let bg = [a, b, c];
                    for fg in [[a, b, c], [255 - a, b, 255 - c], [128, 128, 128]] {
                        assert!(contrast(secondary_text(fg, bg), bg) >= MIN_CONTRAST);
                        assert!(contrast(readable([200, 30, 30], fg, bg), bg) >= MIN_CONTRAST);
                    }
                }
            }
        }
    }

    #[test]
    fn css_is_scoped_opaque_and_themed() {
        let p = PanelColors::from_theme(&Colors::default());
        let s = css(&p);
        assert!(s.contains("window.plugin-panel, window.plugin-panel.translucent-background { background-color: #000000;"));
        assert!(!s.contains("transparent"));
        assert!(s.contains(&hex(p.secondary)));
        for line in s.lines() {
            assert!(line.starts_with("window.plugin-panel"), "{line}");
        }
    }

    #[test]
    fn captions_cover_every_trust_level() {
        use crabitty_core::plugin_ui::attribution_parts;
        use crabitty_core::plugins::{PluginState, PluginSummary};
        use crabitty_plugin_api::trust::TrustLevel;
        for (level, caption) in [
            (TrustLevel::Bundled, "Bundled plugin"),
            (TrustLevel::Trusted, "Trusted plugin"),
            (TrustLevel::Signed, "Signed plugin, publisher not verified"),
            (TrustLevel::Unsigned, "Unsigned plugin"),
        ] {
            let s = PluginSummary {
                id: "dev.example.x".into(),
                name: "X".into(),
                version: "1.0.0".into(),
                trust: level.label(),
                untrusted: level.is_untrusted(),
                state: PluginState::Active,
                high_risk_active: false,
                high_risk_capability: None,
            };
            let a = attribution_parts(Some(&s), &s.id);
            assert_eq!(a.caption, caption);
            assert_eq!(a.untrusted, level.is_untrusted());
        }
    }
}
