//! From the config model to what the engine, the text stack and the
//! renderer take (renderer spec section 11.2). Pure functions; the window
//! calls them at start and on every live reload.

use crabitty_config::Config;
use crabitty_config::model::{CursorShape, Hinting};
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

/// `[colors]` and `[window] padding` as the renderer takes them.
pub fn render_options(config: &Config) -> RenderOptions {
    let c = &config.colors;
    RenderOptions {
        padding: config.window.padding,
        bold_is_bright: c.bold_is_bright,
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
    match config.cursor.shape {
        CursorShape::Block => VtCursorShape::Block,
        CursorShape::Bar => VtCursorShape::Bar,
        CursorShape::Underline => VtCursorShape::Underline,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::ColorValue;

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
