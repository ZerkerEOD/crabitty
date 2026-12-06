//! From the config model to what the engine, the text stack and the
//! renderer take (renderer spec section 11.2). Pure functions; the window
//! calls them at start and on every live reload.

use crabitty_config::Config;
use crabitty_config::model::{CursorShape, Hinting, Window, WindowStyle};
use crabitty_render::{HighlightColors, RenderOptions};
use crabitty_text::{FontConfig, FontFeature};
use crabitty_vt_core::config::{ClipboardAccess, ClipboardPolicy, DefaultColors, Identity};
use crabitty_vt_core::grid::{Rgb, xterm_palette};
use crabitty_vt_core::term::CursorShape as VtCursorShape;
use crabitty_vt_core::{Limits, Size};

fn rgb(c: crabitty_config::ColorValue) -> Rgb {
    Rgb::new(c.r, c.g, c.b)
}

/// Smallest and largest font size in points (`font.size` range).
pub const FONT_SIZE_RANGE: (f32, f32) = (4.0, 200.0);

/// `[font]` as the text crate takes it, with an optional per-window size
/// (Ctrl+Plus / Ctrl+Minus) instead of `font.size`.
pub fn font_config(config: &Config, size_override: Option<f32>) -> FontConfig {
    let size = size_override
        .unwrap_or(config.font.size)
        .clamp(FONT_SIZE_RANGE.0, FONT_SIZE_RANGE.1);
    FontConfig {
        families: config.font.family.clone(),
        size_pt: if size.is_finite() { size } else { 11.0 },
        features: config
            .font
            .features
            .iter()
            .filter_map(|f| FontFeature::parse(f))
            .collect(),
        ligatures: config.font.ligatures,
        hinting: match config.font.hinting {
            Hinting::Auto => crabitty_text::Hinting::Auto,
            Hinting::None => crabitty_text::Hinting::None,
            Hinting::Light => crabitty_text::Hinting::Light,
            Hinting::Full => crabitty_text::Hinting::Full,
        },
        builtin_box_drawing: config.font.builtin_box_drawing,
    }
}

/// Background opacity of a glass window whose `window.opacity` is 1: glass
/// with an opaque background would show nothing behind the text.
pub const GLASS_OPACITY: f32 = 0.72;

/// What a window shows for `[window]`: whether it is glass, how opaque
/// its default background is, and whether blur is asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowLook {
    /// `window.style = "glass"`.
    pub glass: bool,
    /// Opacity of the default background, 0.05 to 1.
    pub opacity: f32,
    /// Ask for blur behind the window.
    pub blur: bool,
}

/// The look `[window]` asks for. A solid window keeps `window.opacity`
/// and `window.blur`. A glass window is always see-through, at
/// `window.opacity` when that is below 1 and at [`GLASS_OPACITY`]
/// otherwise, and always asks for blur.
pub fn window_look(window: &Window) -> WindowLook {
    let opacity = if window.opacity.is_finite() {
        window.opacity.clamp(0.05, 1.0)
    } else {
        1.0
    };
    match window.style {
        WindowStyle::Solid => WindowLook {
            glass: false,
            opacity,
            blur: window.blur,
        },
        WindowStyle::Glass => WindowLook {
            glass: true,
            opacity: glass_opacity(opacity),
            blur: true,
        },
    }
}

/// The background opacity of a glass window for `window.opacity`.
pub fn glass_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() && opacity < 1.0 {
        opacity.clamp(0.05, 1.0)
    } else {
        GLASS_OPACITY
    }
}

/// The lowest background opacity the "More Transparent" action goes to,
/// in percent.
pub const OPACITY_STEP_LOWEST: u8 = 30;

/// The highest background opacity the "More Opaque" action goes to in a
/// glass window, in percent: glass is never opaque, and a setting of 1
/// means [`GLASS_OPACITY`].
pub const GLASS_OPACITY_HIGHEST: u8 = 95;

/// One step of the "More Opaque" (`up`) or "More Transparent" action from
/// the background opacity `in_use` (0 to 1): the next multiple of 5
/// percent in that direction, from [`OPACITY_STEP_LOWEST`] to 100, or to
/// [`GLASS_OPACITY_HIGHEST`] for a `glass` window. Returns percent. At a
/// limit, and for a value already beyond it, the result is `in_use`
/// itself in whole percent.
pub fn opacity_step(in_use: f32, glass: bool, up: bool) -> u8 {
    let now = if in_use.is_finite() {
        (in_use.clamp(0.0, 1.0) * 100.0).round() as i32
    } else {
        100
    };
    let highest = if glass {
        i32::from(GLASS_OPACITY_HIGHEST)
    } else {
        100
    };
    let next = if up {
        (now / 5 + 1) * 5
    } else {
        (now + 4) / 5 * 5 - 5
    }
    .clamp(i32::from(OPACITY_STEP_LOWEST), highest);
    // Never against the direction asked for.
    let moved = if up { next > now } else { next < now };
    // 0 to 100 by construction.
    (if moved { next } else { now }) as u8
}

/// [`render_options`] for a window whose shell shows it as glass
/// (`glass`) or not: glass replaces the opacity by [`glass_opacity`].
pub fn render_options_for(config: &Config, glass: bool) -> RenderOptions {
    let mut o = render_options(config);
    if glass {
        o.opacity = glass_opacity(config.window.opacity);
    }
    o
}

/// `[colors]` and `[window] padding` as the renderer takes them.
pub fn render_options(config: &Config) -> RenderOptions {
    let c = &config.colors;
    RenderOptions {
        padding: config.window.padding,
        bold_is_bright: c.bold_is_bright,
        minimum_contrast: c.minimum_contrast,
        selection_bg: rgb(c.selection_background),
        selection_fg: c.selection_foreground.map(rgb),
        cursor_text: c.cursor_text.map(rgb),
        // Multiplies the default background only (daily-driver spec 16).
        opacity: config.window.opacity.clamp(0.05, 1.0),
        cursor_shape: cursor_shape(config),
    }
}

/// `colors.search_*` as the renderer takes them (daily-driver spec 5.4);
/// unset backgrounds keep the renderer's defaults.
pub fn highlight_colors(config: &Config) -> HighlightColors {
    let c = &config.colors;
    let d = HighlightColors::default();
    HighlightColors {
        search_match_bg: c.search_match_background.map_or(d.search_match_bg, rgb),
        search_match_fg: c.search_match_foreground.map(rgb),
        search_current_bg: c.search_current_background.map_or(d.search_current_bg, rgb),
        search_current_fg: c.search_current_foreground.map(rgb),
    }
}

/// The theme colours vt-core starts from (OSC 4/10/11/12 override them per
/// terminal).
pub fn default_colors(config: &Config) -> DefaultColors {
    let c = &config.colors;
    let mut palette = xterm_palette();
    for (slot, v) in palette.iter_mut().zip(&c.palette) {
        *slot = rgb(*v);
    }
    DefaultColors {
        palette,
        foreground: rgb(c.foreground),
        background: rgb(c.background),
        cursor: c.cursor.map(rgb),
    }
}

/// The engine configuration for a new pane of `size`.
///
/// OSC 52 is configured as `write = Allow`, `read = Ask` always; the
/// window applies the user's policy so changes are live (spec 9.7).
pub fn engine_config(config: &Config, size: Size) -> crabitty_vt_core::Config {
    let term = config
        .shell
        .term
        .clone()
        .unwrap_or_else(|| crate::env::DEFAULT_TERM.to_owned());
    crabitty_vt_core::Config {
        size,
        limits: Limits {
            scrollback_rows: config.scrollback.lines.as_engine_rows(),
            scrollback_max_bytes: config.scrollback.max_memory.as_engine_bytes(),
            ..Limits::default()
        },
        clipboard: ClipboardPolicy {
            write: ClipboardAccess::Allow,
            read: ClipboardAccess::Ask,
        },
        colors: default_colors(config),
        identity: Identity {
            xtversion: format!(
                "{}({})",
                crabitty_brand::BINARY_NAME,
                env!("CARGO_PKG_VERSION")
            ),
            terminal_name: term,
            ..Identity::default()
        },
        // OSC 8 links with a scheme a plugin registered attach too (panes
        // created after the plugin index was read; plugins spec 4.2).
        hyperlink_schemes: {
            let mut s = crabitty_vt_core::Config::default().hyperlink_schemes;
            s.extend(crate::links::plugin_schemes());
            // Session links (remote-sessions spec 10.1); opening one
            // always asks (`links::decide_on`).
            s.push(crate::links::SESSION_SCHEME.to_owned());
            s
        },
        ..crabitty_vt_core::Config::default()
    }
    .sanitized()
}

/// `cursor.shape` in vt-core's terms: the renderer draws it while the
/// program has not chosen a shape (`CursorView::shape_chosen`; spec 7.2).
pub fn cursor_shape(config: &Config) -> VtCursorShape {
    vt_cursor_shape(config.cursor.shape)
}

/// A configured cursor shape (`cursor.shape`, a profile's `cursor_shape`)
/// in vt-core's terms.
pub fn vt_cursor_shape(shape: CursorShape) -> VtCursorShape {
    match shape {
        CursorShape::Block => VtCursorShape::Block,
        CursorShape::Bar => VtCursorShape::Bar,
        CursorShape::Underline => VtCursorShape::Underline,
    }
}

/// The cursor shape a pane of `profile` draws while its program has not
/// chosen one, when the profile names one ([`crate::profile::cursor_shape_of`]);
/// `None` leaves the window's `cursor.shape`.
pub fn pane_cursor_shape(config: &Config, profile: Option<&str>) -> Option<VtCursorShape> {
    crate::profile::cursor_shape_of(config, profile).map(vt_cursor_shape)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::ColorValue;

    #[test]
    fn glass_is_always_see_through_and_blurred() {
        let mut w = Config::default().window;
        // The default: opaque, no blur, not glass.
        assert_eq!(
            window_look(&w),
            WindowLook {
                glass: false,
                opacity: 1.0,
                blur: false
            }
        );
        // Solid keeps what the two keys say.
        w.opacity = 0.5;
        w.blur = true;
        assert_eq!(
            window_look(&w),
            WindowLook {
                glass: false,
                opacity: 0.5,
                blur: true
            }
        );
        // Glass at the default opacity takes its own, and asks for blur
        // whatever `window.blur` says.
        w = Config::default().window;
        w.style = WindowStyle::Glass;
        assert_eq!(
            window_look(&w),
            WindowLook {
                glass: true,
                opacity: GLASS_OPACITY,
                blur: true
            }
        );
        // An opacity below 1 is the user's choice and stays.
        for o in [0.05, 0.4, 0.99] {
            w.opacity = o;
            assert_eq!(window_look(&w).opacity, o);
            assert!(window_look(&w).blur);
        }
        // Out of range values cannot make glass opaque or invisible.
        w.opacity = 7.0;
        assert_eq!(window_look(&w).opacity, GLASS_OPACITY);
        w.opacity = f32::NAN;
        assert_eq!(window_look(&w).opacity, GLASS_OPACITY);
        w.opacity = 0.0;
        assert_eq!(window_look(&w).opacity, 0.05);
        w.style = WindowStyle::Solid;
        w.opacity = f32::NAN;
        assert_eq!(window_look(&w).opacity, 1.0);
    }

    #[test]
    fn opacity_steps_are_multiples_of_five_within_the_range() {
        // Solid: 30 to 100.
        assert_eq!(opacity_step(1.0, false, true), 100);
        assert_eq!(opacity_step(1.0, false, false), 95);
        assert_eq!(opacity_step(0.95, false, true), 100);
        assert_eq!(opacity_step(0.65, false, false), 60);
        assert_eq!(opacity_step(0.65, false, true), 70);
        assert_eq!(opacity_step(0.35, false, false), 30);
        assert_eq!(opacity_step(0.30, false, false), 30);
        // Between two steps: to the next one in the direction asked for.
        assert_eq!(opacity_step(0.72, false, true), 75);
        assert_eq!(opacity_step(0.72, false, false), 70);
        assert_eq!(opacity_step(0.31, false, false), 30);
        assert_eq!(opacity_step(0.99, false, true), 100);
        // Glass: the default is between two steps, the top is 95.
        assert_eq!(opacity_step(GLASS_OPACITY, true, true), 75);
        assert_eq!(opacity_step(GLASS_OPACITY, true, false), 70);
        assert_eq!(opacity_step(0.90, true, true), 95);
        assert_eq!(opacity_step(0.95, true, true), 95);
        assert_eq!(opacity_step(0.95, true, false), 90);
        // A value set by hand beyond a limit stays, and comes back into
        // the range from the other side.
        assert_eq!(opacity_step(0.10, false, false), 10);
        assert_eq!(opacity_step(0.10, false, true), 30);
        assert_eq!(opacity_step(0.98, true, true), 98);
        assert_eq!(opacity_step(0.98, true, false), 95);
        assert_eq!(opacity_step(f32::NAN, false, false), 95);
        // Every step from the top to the bottom and back.
        let mut at = 1.0;
        let mut seen = vec![];
        loop {
            let next = opacity_step(at, false, false);
            if f32::from(next) / 100.0 == at {
                break;
            }
            seen.push(next);
            at = f32::from(next) / 100.0;
        }
        assert_eq!(
            seen,
            [95, 90, 85, 80, 75, 70, 65, 60, 55, 50, 45, 40, 35, 30]
        );
        for want in seen.iter().rev().skip(1) {
            let next = opacity_step(at, false, true);
            assert_eq!(next, *want);
            at = f32::from(next) / 100.0;
        }
    }

    #[test]
    fn render_options_follow_the_glass_the_shell_shows() {
        let mut c = Config::default();
        // Solid: exactly what `render_options` gives.
        assert_eq!(render_options_for(&c, false), render_options(&c));
        assert_eq!(render_options_for(&c, true).opacity, GLASS_OPACITY);
        c.window.opacity = 0.6;
        assert_eq!(render_options_for(&c, true).opacity, 0.6);
        assert_eq!(render_options_for(&c, false).opacity, 0.6);
        // Only the opacity differs.
        let mut glass = render_options_for(&c, true);
        glass.opacity = render_options(&c).opacity;
        assert_eq!(glass, render_options(&c));
        // A shell that does not show glass keeps the configured opacity
        // even when the file asks for glass.
        c.window.opacity = 1.0;
        c.window.style = WindowStyle::Glass;
        assert_eq!(render_options_for(&c, false).opacity, 1.0);
    }

    #[test]
    fn conversions() {
        let mut c = Config::default();
        c.font.size = 13.0;
        c.font.features = vec!["ss01".into(), "-calt".into(), "bogus!!".into()];
        c.font.hinting = Hinting::Full;
        c.colors.palette = vec![ColorValue::new(1, 2, 3)];
        c.colors.cursor = Some(ColorValue::new(9, 9, 9));
        c.colors.cursor_text = Some(ColorValue::new(8, 8, 8));
        c.window.padding = 7;
        c.scrollback.lines = 123.into();
        c.scrollback.max_memory =
            crabitty_config::model::MemoryLimit::size(crabitty_config::model::ByteSize::mib(3));
        let f = font_config(&c, None);
        assert_eq!(f.size_pt, 13.0);
        assert_eq!(f.features.len(), 2);
        assert_eq!(f.hinting, crabitty_text::Hinting::Full);
        assert_eq!(font_config(&c, Some(1000.0)).size_pt, 200.0);
        assert_eq!(font_config(&c, Some(1.0)).size_pt, 4.0);
        let r = render_options(&c);
        assert_eq!(r.padding, 7);
        // The minimum contrast: the config's default, then what is set.
        assert_eq!(r.minimum_contrast, 4.5);
        c.colors.minimum_contrast = 4.5;
        assert_eq!(render_options(&c).minimum_contrast, 4.5);
        assert_eq!(render_options_for(&c, true).minimum_contrast, 4.5);
        assert_eq!(r.cursor_text, Some(Rgb::new(8, 8, 8)));
        let d = default_colors(&c);
        assert_eq!(d.palette[0], Rgb::new(1, 2, 3));
        assert_eq!(d.palette[1], xterm_palette()[1]);
        assert_eq!(d.cursor, Some(Rgb::new(9, 9, 9)));
        let e = engine_config(&c, Size::new(100, 30));
        assert_eq!(e.size, Size::new(100, 30));
        assert_eq!(e.limits.scrollback_rows, 123);
        assert_eq!(e.limits.scrollback_max_bytes, 3 << 20);
        // No limit reaches the engine as its own "no limit" values, kept
        // by `sanitized`.
        c.scrollback.lines = crabitty_config::model::LineLimit::UNLIMITED;
        c.scrollback.max_memory = crabitty_config::model::MemoryLimit::UNLIMITED;
        let e = engine_config(&c, Size::new(100, 30));
        assert_eq!(
            e.limits.scrollback_rows,
            crabitty_vt_core::config::UNLIMITED_SCROLLBACK_ROWS
        );
        assert_eq!(
            e.limits.scrollback_max_bytes,
            crabitty_vt_core::config::UNLIMITED_SCROLLBACK_BYTES
        );
        assert_eq!(e.clipboard.read, ClipboardAccess::Ask);
        assert_eq!(e.clipboard.write, ClipboardAccess::Allow);
        assert_eq!(e.identity.terminal_name, "xterm-256color");
        assert!(
            e.identity
                .xtversion
                .starts_with(crabitty_brand::BINARY_NAME)
        );
        assert_eq!(cursor_shape(&c), VtCursorShape::Block);
    }
}
