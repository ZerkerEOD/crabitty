//! One style sheet for every GTK window of ours beside the terminal
//! window: settings, plugin panels, the consent and first-use dialogs,
//! About, the popover menus, and the bar that offers something over a
//! terminal (`offer_bar`). Coloured from the terminal's theme, in the two
//! window styles (`window.style`): solid and glass.
//!
//! - **Solid**: the theme's background, opaque whatever `window.opacity`
//!   says, the theme's text colour, cards and rows as a slightly lifted
//!   surface with a hairline border, the primary button, switches, check
//!   marks, sliders and the focus ring in the theme's accent.
//! - **Glass**: the same with the window background translucent, cards
//!   and fields as a tint of the text colour with a hairline border and a
//!   lighter top edge, and popovers nearly opaque. Text is never
//!   translucent.
//!
//! Secondary text (help, captions, row details) is the text colour moved
//! towards the background only as far as a contrast of 4.5:1 allows (WCAG
//! 2 "AA" for body text) on every surface it can stand on; under glass
//! those surfaces are taken over a black and over a white backdrop, the
//! two ends of whatever shows through. Accent, warning and error text are
//! adjusted the same way when the theme's colour is too faint.
//!
//! Every rule is scoped under the window class [`WINDOW_CLASS`], the
//! popover class [`MENU_CLASS`] (the terminal window's own menu) or the
//! bar class [`OFFER_CLASS`] (a bar over a terminal), with
//! literal colours: no other application's widgets are touched and no
//! named colour of a GTK theme is relied on. The terminal windows do not
//! carry the class, so their transparency is untouched.
//!
//! The provider is installed when the first such window or menu opens,
//! never earlier (nothing here runs before the first frame), and reloaded
//! when a config reload changes the colours or the window style.

use std::cell::RefCell;

use crabitty_config::model::Colors;
use crabitty_core::apply::{self, WindowLook};
use crabitty_core::chrome::ChromeColors;
use gtk4::gdk;

use super::app::App;

/// The CSS class of every window drawn with this style sheet.
pub(crate) const WINDOW_CLASS: &str = "app-window";

/// The CSS class of a popover of ours outside such a window (the terminal
/// window's menu).
pub(crate) const MENU_CLASS: &str = "app-menu";

/// The CSS class of a bar that offers something over a terminal
/// (`offer_bar`): a box in the terminal window, drawn as a popover's
/// contents are.
pub(crate) const OFFER_CLASS: &str = "app-offer";

/// A lifted surface with a hairline border, inside such a window.
pub(crate) const CARD_CLASS: &str = "app-card";
/// A card with its own padding (a settings row, a capability group).
pub(crate) const PADDED_CLASS: &str = "padded";
/// The page list of the settings window.
pub(crate) const SIDEBAR_CLASS: &str = "app-sidebar";
/// A page's heading.
pub(crate) const PAGE_TITLE_CLASS: &str = "app-page-title";

/// The contrast secondary text keeps against its background.
pub(crate) const MIN_CONTRAST: f64 = 4.5;

/// The contrast large text (the About title) and the focus ring keep.
const LARGE_CONTRAST: f64 = 3.0;

/// A glass window's background is this much more opaque than the
/// terminal's cells: text stands on it directly.
const GLASS_LIFT: f64 = 0.06;
/// The range of a glass window background's opacity, in percent.
const GLASS_RANGE: (u8, u8) = (60, 96);
/// A popover under glass, in percent.
const POPOVER_ALPHA: u8 = 94;

/// Tints of the text colour over the background.
mod tint {
    pub(super) const SIDEBAR: f64 = 0.035;
    pub(super) const CARD: f64 = 0.07;
    pub(super) const CARD_BORDER: f64 = 0.13;
    /// The top edge of a card under glass (light edge colour).
    pub(super) const CARD_EDGE: f64 = 0.22;
    pub(super) const FIELD: f64 = 0.08;
    pub(super) const FIELD_BORDER: f64 = 0.22;
    pub(super) const BUTTON: f64 = 0.11;
    pub(super) const BUTTON_BORDER: f64 = 0.2;
    pub(super) const BUTTON_HOVER: f64 = 0.17;
    pub(super) const BUTTON_ACTIVE: f64 = 0.24;
    pub(super) const FLAT_HOVER: f64 = 0.1;
    pub(super) const ROW_HOVER: f64 = 0.06;
    pub(super) const TRACK: f64 = 0.22;
    pub(super) const CHECK_BORDER: f64 = 0.5;
    pub(super) const SCROLL: f64 = 0.3;
    pub(super) const SCROLL_HOVER: f64 = 0.5;
    pub(super) const HAIRLINE: f64 = 0.13;
    pub(super) const POPOVER: f64 = 0.05;
    pub(super) const POPOVER_BORDER: f64 = 0.18;
    /// The accent over the popover background on the hovered item.
    pub(super) const MENU_HOVER: f64 = 0.34;
    pub(super) const PILL: f64 = 0.12;
    /// The error colour behind a destructive button under the pointer, and
    /// while it is pressed.
    pub(super) const DANGER_HOVER: f64 = 0.12;
    pub(super) const DANGER_ACTIVE: f64 = 0.2;
    pub(super) const DISABLED: f64 = 0.5;
}

/// Straight sRGB.
pub(crate) type Rgb = [u8; 3];

const BLACK: Rgb = [0, 0, 0];
const WHITE: Rgb = [255, 255, 255];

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
    if contrast(BLACK, bg) >= contrast(WHITE, bg) {
        BLACK
    } else {
        WHITE
    }
}

/// The lowest contrast of `c` over `surfaces`.
fn worst(c: Rgb, surfaces: &[Rgb]) -> f64 {
    surfaces
        .iter()
        .map(|s| contrast(c, *s))
        .fold(f64::INFINITY, f64::min)
}

/// Secondary text on `bg`: the foreground dimmed towards the background
/// (by at most 40 %) as far as [`MIN_CONTRAST`] allows. When even the
/// foreground is too faint, black or white.
pub(crate) fn secondary_text(fg: Rgb, bg: Rgb) -> Rgb {
    secondary_on(fg, bg, &[bg])
}

/// [`secondary_text`] for text that stands on any of `surfaces`.
fn secondary_on(fg: Rgb, bg: Rgb, surfaces: &[Rgb]) -> Rgb {
    (0..=8)
        .rev()
        .map(|step| mix(fg, bg, f64::from(step) * 0.05))
        .find(|c| worst(*c, surfaces) >= MIN_CONTRAST)
        .unwrap_or_else(|| best_pole(surfaces))
}

/// Black or white, whichever keeps the higher lowest contrast.
fn best_pole(surfaces: &[Rgb]) -> Rgb {
    if worst(BLACK, surfaces) >= worst(WHITE, surfaces) {
        BLACK
    } else {
        WHITE
    }
}

/// `tone` on `bg`, moved towards `fg` until it reaches [`MIN_CONTRAST`]
/// (black or white when nothing does).
pub(crate) fn readable(tone: Rgb, fg: Rgb, bg: Rgb) -> Rgb {
    (0..=10)
        .map(|step| mix(tone, fg, f64::from(step) * 0.1))
        .find(|c| contrast(*c, bg) >= MIN_CONTRAST)
        .unwrap_or_else(|| black_or_white(bg))
}

/// `tone` as text on every one of `surfaces` with a contrast of at least
/// `min`, keeping its hue as long as it can: on dark surfaces it is first
/// made brighter at full saturation and only then moved towards white; on
/// light ones it is moved towards black.
fn tone_on(tone: Rgb, surfaces: &[Rgb], min: f64) -> Rgb {
    if worst(tone, surfaces) >= min {
        return tone;
    }
    let dark = worst(WHITE, surfaces) >= worst(BLACK, surfaces);
    if !dark {
        return (1..=20)
            .map(|s| mix(tone, BLACK, f64::from(s) * 0.05))
            .find(|c| worst(*c, surfaces) >= min)
            .unwrap_or(BLACK);
    }
    let top = f64::from(tone.iter().copied().max().unwrap_or(0).max(1));
    let bright = tone.map(|v| (f64::from(v) * 255.0 / top).round().min(255.0) as u8);
    (1..=4)
        .map(|s| mix(tone, bright, f64::from(s) * 0.25))
        .chain((1..=20).map(|s| mix(bright, WHITE, f64::from(s) * 0.05)))
        .find(|c| worst(*c, surfaces) >= min)
        .unwrap_or(WHITE)
}

/// The colours the windows are drawn with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowColors {
    pub bg: Rgb,
    pub fg: Rgb,
    pub secondary: Rgb,
    /// Text of a disabled control.
    pub disabled: Rgb,
    /// The theme's accent as a fill (primary button, switch, check mark).
    pub accent: Rgb,
    /// Text on the accent fill.
    pub accent_fg: Rgb,
    /// The accent as a line: the focus ring, the selected page's bar.
    pub ring: Rgb,
    /// The accent as large text (the About title).
    pub title: Rgb,
    pub selected_bg: Rgb,
    pub selected_fg: Rgb,
    pub selected_secondary: Rgb,
    /// Tone text on the background: accent, warning, error.
    pub tones: [Rgb; 3],
    /// Badge backgrounds and text per tone (accent, warning, error).
    pub pill_bg: [Rgb; 3],
    pub pill_fg: [Rgb; 3],
    /// A destructive button's label and outline: the error colour,
    /// readable at rest, under the pointer and while pressed.
    pub danger: Rgb,
    /// The error colour that tints a destructive button under the pointer.
    pub danger_tint: Rgb,
    /// Popover background, its hovered item and that item's text.
    pub popover: Rgb,
    pub menu_hover: Rgb,
    pub menu_hover_fg: Rgb,
    /// The header bar.
    pub bar: Rgb,
    /// The light edge of a glass card, and the knob of a switch.
    pub edge: Rgb,
    /// `window.style = "glass"`.
    pub glass: bool,
    /// Opacity of the window background in percent (100 when solid).
    pub alpha: u8,
    /// Blur behind the window is asked for.
    pub blur: bool,
}

fn rgb(c: crabitty_config::ColorValue) -> Rgb {
    [c.r, c.g, c.b]
}

fn rgb4(c: [u8; 4]) -> Rgb {
    [c[0], c[1], c[2]]
}

/// The surfaces text stands on: the window, a card, a field, a popover.
/// Under glass (`alpha` in percent) each is taken over a black and over a
/// white backdrop.
fn surfaces(bg: Rgb, fg: Rgb, popover: Rgb, alpha: Option<u8>) -> Vec<Rgb> {
    let on = |window: Rgb, popover: Rgb| {
        [
            window,
            mix(window, fg, tint::CARD),
            mix(window, fg, tint::FIELD),
            popover,
        ]
    };
    match alpha {
        None => on(bg, popover).to_vec(),
        Some(a) => [BLACK, WHITE]
            .iter()
            .flat_map(|backdrop| {
                on(
                    mix(*backdrop, bg, f64::from(a) / 100.0),
                    mix(*backdrop, popover, f64::from(POPOVER_ALPHA) / 100.0),
                )
            })
            .collect(),
    }
}

/// The opacity of a glass window's background in percent: a little above
/// the terminal's, and raised until the theme's text reads on it over
/// any backdrop.
fn glass_alpha(opacity: f32, bg: Rgb, fg: Rgb, popover: Rgb) -> u8 {
    let start = ((f64::from(opacity) + GLASS_LIFT) * 100.0).round();
    let mut a = start.clamp(f64::from(GLASS_RANGE.0), f64::from(GLASS_RANGE.1)) as u8;
    while a < GLASS_RANGE.1 && worst(fg, &surfaces(bg, fg, popover, Some(a))) < MIN_CONTRAST {
        a = (a + 2).min(GLASS_RANGE.1);
    }
    a
}

impl WindowColors {
    /// From the theme's resolved `[colors]` and the look `[window]` asks
    /// for.
    pub(crate) fn from_theme(c: &Colors, look: WindowLook) -> Self {
        let bg = rgb(c.background);
        let fg = rgb(c.foreground);
        let chrome = ChromeColors::from_config(c);
        let raw = [
            rgb4(chrome.accent),
            rgb4(chrome.warning),
            rgb4(chrome.error),
        ];
        let popover = mix(bg, fg, tint::POPOVER);
        let alpha = look
            .glass
            .then(|| glass_alpha(look.opacity, bg, fg, popover));
        let on = surfaces(bg, fg, popover, alpha);
        let dark = luminance(fg) > luminance(bg);
        let pill_bg = raw.map(|t| mix(bg, t, 0.22));
        let pill_fg = [0, 1, 2].map(|i| readable(raw[i], fg, pill_bg[i]));
        let selected_bg = rgb(c.selection_background);
        let selected_fg = c.selection_foreground.map_or(fg, rgb);
        let selected_fg = readable(selected_fg, selected_fg, selected_bg);
        // A destructive button has no fill: its label stands on whatever
        // is below it, plain or tinted with the error colour.
        let danger_on: Vec<Rgb> = on
            .iter()
            .flat_map(|s| {
                [
                    *s,
                    mix(*s, raw[2], tint::DANGER_HOVER),
                    mix(*s, raw[2], tint::DANGER_ACTIVE),
                ]
            })
            .collect();
        let menu_hover = mix(popover, raw[0], tint::MENU_HOVER);
        Self {
            bg,
            fg,
            secondary: secondary_on(fg, bg, &on),
            disabled: mix(fg, bg, tint::DISABLED),
            accent: raw[0],
            accent_fg: black_or_white(raw[0]),
            ring: tone_on(raw[0], &on, LARGE_CONTRAST),
            title: tone_on(raw[0], &on, LARGE_CONTRAST),
            selected_bg,
            selected_fg,
            selected_secondary: secondary_text(selected_fg, selected_bg),
            tones: raw.map(|t| tone_on(t, &on, MIN_CONTRAST)),
            pill_bg,
            pill_fg,
            danger: tone_on(raw[2], &danger_on, MIN_CONTRAST),
            danger_tint: raw[2],
            popover,
            menu_hover,
            menu_hover_fg: readable(fg, fg, menu_hover),
            bar: rgb4(chrome.bar),
            edge: if dark { fg } else { WHITE },
            glass: look.glass,
            alpha: alpha.unwrap_or(100),
            blur: look.glass && look.blur,
        }
    }

    /// The surfaces text stands on (see [`surfaces`]).
    #[cfg(test)]
    fn surfaces(&self) -> Vec<Rgb> {
        surfaces(
            self.bg,
            self.fg,
            self.popover,
            self.glass.then_some(self.alpha),
        )
    }
}

fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn rgba(c: Rgb, a: f64) -> String {
    format!("rgba({}, {}, {}, {a:.2})", c[0], c[1], c[2])
}

const WINDOW: &str = "window.app-window";
const MENU: &str = "popover.app-menu";
const OFFER: &str = "box.app-offer";
/// A window of ours and everything in it.
const IN_WINDOW: [&str; 1] = [WINDOW];
/// Popovers: those inside a window of ours, and the terminal's menu.
const POPOVERS: [&str; 2] = ["window.app-window popover", MENU];
/// Controls that also sit in the terminal's menu.
const EVERYWHERE: [&str; 2] = [WINDOW, MENU];

/// The style sheet under construction: one rule per line, every selector
/// under a scope.
struct Sheet(String);

impl Sheet {
    /// One rule. Each of `selectors` is appended to each of `scopes` as
    /// written (`" button"` for a descendant, `".x"` for the scope itself).
    fn rule(&mut self, scopes: &[&str], selectors: &[&str], body: &str) {
        let list: Vec<String> = scopes
            .iter()
            .flat_map(|scope| selectors.iter().map(move |s| format!("{scope}{s}")))
            .collect();
        self.0.push_str(&list.join(", "));
        self.0.push_str(" { ");
        self.0.push_str(body);
        self.0.push_str(" }\n");
    }
}

/// The style sheet for `c`. Every rule is under `window.app-window`,
/// `popover.app-menu` or `box.app-offer`. `blur_supported`: asking for blur can give one here
/// (`appearance::can_blur`).
pub(crate) fn css(c: &WindowColors, blur_supported: bool) -> String {
    // A tint of the text colour: see-through under glass, the same colour
    // mixed into the background when solid.
    let t = |a: f64| {
        if c.glass {
            rgba(c.fg, a)
        } else {
            hex(mix(c.bg, c.fg, a))
        }
    };
    let (fg, sec, disabled) = (hex(c.fg), hex(c.secondary), hex(c.disabled));
    let (accent, accent_fg, ring) = (hex(c.accent), hex(c.accent_fg), hex(c.ring));
    let (sel_bg, sel_fg, sel_sec) = (
        hex(c.selected_bg),
        hex(c.selected_fg),
        hex(c.selected_secondary),
    );
    let hairline = t(tint::HAIRLINE);
    let mut s = Sheet(String::with_capacity(16 * 1024));
    let w = &IN_WINDOW;

    // ---- the window
    let window_bg = if c.glass {
        rgba(c.bg, f64::from(c.alpha) / 100.0)
    } else {
        hex(c.bg)
    };
    let blur = if c.blur && blur_supported {
        " backdrop-filter: blur(16px);"
    } else {
        ""
    };
    s.rule(
        w,
        &[""],
        &format!("background-color: {window_bg}; color: {fg};{blur}"),
    );
    s.rule(w, &[" *"], &format!("outline-color: {ring};"));
    let bar = if c.glass {
        t(tint::SIDEBAR)
    } else {
        hex(c.bar)
    };
    s.rule(
        w,
        &[" headerbar"],
        &format!(
            "background-color: {bar}; background-image: none; color: {fg}; \
             border-bottom: 1px solid {hairline}; box-shadow: none;"
        ),
    );
    s.rule(
        w,
        &[" headerbar windowcontrols > button"],
        "background-color: transparent; border-color: transparent;",
    );
    s.rule(
        w,
        &[" headerbar windowcontrols > button:hover"],
        &format!("background-color: {};", t(tint::BUTTON_HOVER)),
    );

    // ---- text
    s.rule(
        w,
        &[" selection"],
        &format!("background-color: {sel_bg}; color: {sel_fg};"),
    );
    s.rule(w, &[" .dim-label"], &format!("opacity: 1; color: {sec};"));
    s.rule(w, &[" .heading"], "font-weight: bold;");
    s.rule(w, &[" .title-3"], "font-weight: bold; font-size: 1.3em;");
    s.rule(w, &[" .title-4"], "font-weight: bold; font-size: 1.1em;");
    s.rule(w, &[" .caption"], "font-weight: normal; font-size: 0.86em;");
    s.rule(
        w,
        &[" .app-page-title"],
        "font-weight: bold; font-size: 1.45em;",
    );
    for (i, class) in ["accent", "warning", "error"].iter().enumerate() {
        s.rule(
            w,
            &[&format!(" .{class}")],
            &format!("color: {};", hex(c.tones[i])),
        );
    }

    // ---- surfaces
    let card_edge = if c.glass {
        format!(" border-top-color: {};", rgba(c.edge, tint::CARD_EDGE))
    } else {
        String::new()
    };
    s.rule(
        w,
        &[" .app-card", " frame"],
        &format!(
            "background-color: {}; border: 1px solid {};{card_edge} border-radius: 8px; \
             box-shadow: none;",
            t(tint::CARD),
            t(tint::CARD_BORDER)
        ),
    );
    s.rule(w, &[" .app-card.padded"], "padding: 12px 14px;");
    s.rule(
        w,
        &[" .app-sidebar"],
        &format!("background-color: {}; padding: 10px;", t(tint::SIDEBAR)),
    );
    s.rule(
        w,
        &[
            " list",
            " listview",
            " .view",
            " textview",
            " textview > text",
            " scrolledwindow",
            " viewport",
        ],
        &format!("background-color: transparent; color: {fg};"),
    );
    s.rule(
        w,
        &[" separator"],
        &format!(
            "background-color: {hairline}; background-image: none; min-width: 1px; min-height: 1px;"
        ),
    );
    s.rule(
        w,
        &[" paned > separator"],
        &format!("background-color: transparent; background-image: image({hairline});"),
    );
    s.rule(
        w,
        &[" overshoot", " undershoot"],
        "background-color: transparent; background-image: none; box-shadow: none;",
    );
    s.rule(
        w,
        &[" scrollbar", " scrollbar > range > trough"],
        "background-color: transparent; border-color: transparent; box-shadow: none;",
    );
    s.rule(
        w,
        &[" scrollbar > range > trough > slider"],
        &format!(
            "background-color: {}; border-radius: 99px;",
            t(tint::SCROLL)
        ),
    );
    s.rule(
        w,
        &[" scrollbar > range > trough > slider:hover"],
        &format!("background-color: {};", t(tint::SCROLL_HOVER)),
    );

    // ---- lists
    s.rule(
        w,
        &[" list > row", " listview > row"],
        &format!("background-color: transparent; background-image: none; color: {fg}; outline-offset: -2px;"),
    );
    s.rule(
        w,
        &[" list > row:hover", " listview > row:hover"],
        &format!("background-color: {};", t(tint::ROW_HOVER)),
    );
    s.rule(
        w,
        &[
            " list > row:selected",
            " listview > row:selected",
            " list > row:selected:hover",
            " listview > row:selected:hover",
        ],
        &format!("background-color: {sel_bg}; color: {sel_fg};"),
    );
    s.rule(
        w,
        &[" list > row:focus-visible", " listview > row:focus-visible"],
        &format!("outline: 2px solid {ring}; outline-offset: -2px;"),
    );
    s.rule(
        w,
        &[" .app-sidebar list > row"],
        "padding: 7px 10px; margin: 1px 0; border-radius: 6px;",
    );
    s.rule(
        w,
        &[" .app-sidebar list > row:selected"],
        &format!("box-shadow: inset 3px 0 0 0 {ring};"),
    );
    s.rule(w, &[" listview > row"], "padding: 0;");

    // ---- buttons
    s.rule(
        w,
        &[" button"],
        &format!(
            "min-height: 22px; padding: 4px 12px; border-radius: 6px; background-color: {}; \
             background-image: none; color: {fg}; border: 1px solid {}; box-shadow: none; \
             text-shadow: none; -gtk-icon-shadow: none;",
            t(tint::BUTTON),
            t(tint::BUTTON_BORDER)
        ),
    );
    s.rule(
        w,
        &[" button:hover"],
        &format!("background-color: {};", t(tint::BUTTON_HOVER)),
    );
    s.rule(
        w,
        &[" button:active", " button:checked"],
        &format!("background-color: {};", t(tint::BUTTON_ACTIVE)),
    );
    // A linked group of toggle buttons is one control in segments: square
    // inner corners, one line between neighbours, and the chosen segment
    // marked with the accent.
    s.rule(
        w,
        &[" .linked > button:not(:first-child)"],
        "border-top-left-radius: 0; border-bottom-left-radius: 0; margin-left: -1px;",
    );
    s.rule(
        w,
        &[" .linked > button:not(:last-child)"],
        "border-top-right-radius: 0; border-bottom-right-radius: 0;",
    );
    s.rule(
        w,
        &[" .linked > button:checked"],
        &format!("box-shadow: inset 0 -2px 0 0 {ring};"),
    );
    s.rule(
        w,
        &[" button:focus-visible"],
        &format!("outline: 2px solid {ring}; outline-offset: 1px;"),
    );
    s.rule(
        w,
        &[" button.flat", " button.link"],
        "background-color: transparent; border-color: transparent;",
    );
    s.rule(
        w,
        &[" button.flat:hover", " button.link:hover"],
        &format!("background-color: {};", t(tint::FLAT_HOVER)),
    );
    s.rule(
        w,
        &[" button.link", " button.link > label", " link"],
        &format!("color: {};", hex(c.tones[0])),
    );
    // The primary button is filled with the accent.
    s.rule(
        w,
        &[" button.suggested-action"],
        &format!("background-color: {accent}; color: {accent_fg}; border-color: {accent};"),
    );
    for (state, amount) in [("hover", 0.12), ("active", 0.22)] {
        s.rule(
            w,
            &[&format!(" button.suggested-action:{state}")],
            &format!(
                "background-color: {0}; border-color: {0};",
                hex(mix(c.accent, c.accent_fg, amount))
            ),
        );
    }
    // A destructive button is an outline in the error colour, so it is not
    // taken for the primary one in a theme whose accent is red.
    let danger = hex(c.danger);
    s.rule(
        w,
        &[" button.destructive-action"],
        &format!("background-color: transparent; color: {danger}; border-color: {danger};"),
    );
    for (state, amount) in [
        ("hover", tint::DANGER_HOVER),
        ("active", tint::DANGER_ACTIVE),
    ] {
        s.rule(
            w,
            &[&format!(" button.destructive-action:{state}")],
            &format!(
                "background-color: {};",
                if c.glass {
                    rgba(c.danger_tint, amount)
                } else {
                    hex(mix(c.bg, c.danger_tint, amount))
                }
            ),
        );
    }
    s.rule(
        w,
        &[
            " button:disabled",
            " button.suggested-action:disabled",
            " button.destructive-action:disabled",
        ],
        &format!(
            "color: {disabled}; background-color: {}; border-color: {};",
            t(tint::ROW_HOVER),
            t(tint::HAIRLINE)
        ),
    );
    s.rule(
        w,
        &[" button.flat:disabled", " button.link:disabled"],
        "background-color: transparent; border-color: transparent;",
    );

    // ---- fields
    // A colour button's swatch: its edge is a line in the text colour, not
    // the toolkit theme's (which differs between its light and dark form).
    s.rule(w, &[" colorswatch"], "box-shadow: none;");
    s.rule(
        w,
        &[" colorswatch overlay"],
        &format!("border: 1px solid {}; box-shadow: none;", t(0.3)),
    );
    s.rule(
        w,
        &[" entry", " spinbutton", " textview.panel-field"],
        &format!(
            "background-color: {}; background-image: none; color: {fg}; caret-color: {fg}; \
             border: 1px solid {}; border-radius: 6px; box-shadow: none;",
            t(tint::FIELD),
            t(tint::FIELD_BORDER)
        ),
    );
    s.rule(
        w,
        &[
            " entry:focus-within",
            " spinbutton:focus-within",
            " textview.panel-field:focus-within",
        ],
        &format!("border-color: {ring}; box-shadow: inset 0 0 0 1px {ring}; outline: none;"),
    );
    s.rule(
        w,
        &[
            " entry:disabled",
            " spinbutton:disabled",
            " spinbutton:disabled > text",
        ],
        &format!("color: {disabled};"),
    );
    s.rule(
        w,
        &[" entry > text > placeholder", " entry > image"],
        &format!("opacity: 1; color: {sec};"),
    );
    s.rule(
        w,
        &[" spinbutton > text", " textview.panel-field > text"],
        &format!("background-color: transparent; color: {fg}; caret-color: {fg};"),
    );
    s.rule(
        w,
        &[" spinbutton > button"],
        &format!(
            "background-color: transparent; border-style: none none none solid; \
             border-width: 1px; border-color: {}; border-radius: 0; padding: 0 7px; \
             min-height: 0;",
            t(tint::HAIRLINE)
        ),
    );
    s.rule(
        w,
        &[" spinbutton > button:hover"],
        &format!("background-color: {};", t(tint::FLAT_HOVER)),
    );
    s.rule(
        w,
        &[" spinbutton > button:disabled"],
        &format!(
            "background-color: transparent; border-color: {}; color: {disabled};",
            t(tint::HAIRLINE)
        ),
    );
    s.rule(
        w,
        &[" dropdown > button"],
        &format!("padding: 4px 10px; background-color: {};", t(tint::FIELD)),
    );
    s.rule(
        w,
        &[" dropdown > button:hover"],
        &format!("background-color: {};", t(tint::BUTTON_HOVER)),
    );

    // ---- switches, check marks, sliders
    let knob = hex(c.edge);
    s.rule(
        w,
        &[" switch"],
        &format!(
            "background-color: {}; background-image: none; border: 1px solid {}; \
             border-radius: 99px; box-shadow: none;",
            t(tint::TRACK),
            t(tint::FIELD_BORDER)
        ),
    );
    s.rule(
        w,
        &[" switch:checked"],
        &format!("background-color: {accent}; border-color: {accent};"),
    );
    s.rule(
        w,
        &[" switch:disabled"],
        &format!("background-color: {};", t(tint::ROW_HOVER)),
    );
    s.rule(
        w,
        &[" switch > slider"],
        &format!(
            "background-color: {knob}; background-image: none; \
             border: 1px solid rgba(0, 0, 0, 0.25); border-radius: 99px; box-shadow: none;"
        ),
    );
    s.rule(
        w,
        &[" switch:disabled > slider"],
        &format!("background-color: {disabled};"),
    );
    s.rule(
        w,
        &[
            " switch:focus-visible",
            " checkbutton:focus-visible",
            " scale:focus-visible",
        ],
        &format!("outline: 2px solid {ring}; outline-offset: 2px;"),
    );
    let e = &EVERYWHERE;
    s.rule(
        e,
        &[" check", " radio"],
        &format!(
            "background-color: {}; background-image: none; border: 1px solid {}; \
             box-shadow: none;",
            t(tint::FIELD),
            t(tint::CHECK_BORDER)
        ),
    );
    s.rule(e, &[" check"], "border-radius: 4px;");
    s.rule(e, &[" radio"], "border-radius: 99px;");
    s.rule(
        e,
        &[
            " check:checked",
            " check:indeterminate",
            " radio:checked",
            " radio:indeterminate",
        ],
        &format!("background-color: {accent}; border-color: {accent}; color: {accent_fg};"),
    );
    s.rule(
        e,
        &[" check:disabled", " radio:disabled"],
        &format!(
            "background-color: {}; border-color: {};",
            t(tint::ROW_HOVER),
            t(tint::FIELD_BORDER)
        ),
    );
    s.rule(
        w,
        &[" scale > trough", " progressbar > trough"],
        &format!(
            "background-color: {}; background-image: none; border-color: transparent; \
             border-radius: 99px; box-shadow: none;",
            t(tint::TRACK)
        ),
    );
    s.rule(
        w,
        &[
            " scale > trough > highlight",
            " progressbar > trough > progress",
        ],
        &format!(
            "background-color: {accent}; background-image: none; border-color: {accent}; \
             border-radius: 99px; box-shadow: none;"
        ),
    );
    s.rule(
        w,
        &[" scale > trough > slider"],
        &format!(
            "background-color: {knob}; background-image: none; \
             border: 1px solid rgba(0, 0, 0, 0.25); border-radius: 99px; box-shadow: none;"
        ),
    );
    s.rule(
        w,
        &[" expander-widget > box > title"],
        &format!("color: {fg}; border-radius: 6px;"),
    );
    s.rule(w, &[" expander"], &format!("color: {sec};"));

    // ---- popovers and menus
    let p = &POPOVERS;
    let popover_bg = if c.glass {
        rgba(c.popover, f64::from(POPOVER_ALPHA) / 100.0)
    } else {
        hex(c.popover)
    };
    let popover_border = t(tint::POPOVER_BORDER);
    s.rule(
        p,
        &[" > contents"],
        &format!(
            "background-color: {popover_bg}; background-image: none; color: {fg}; \
             border: 1px solid {popover_border}; border-radius: 8px; padding: 5px; \
             box-shadow: 0 3px 12px 0 rgba(0, 0, 0, 0.3);"
        ),
    );
    s.rule(
        p,
        &[" > arrow"],
        &format!("background-color: {popover_bg}; border: 1px solid {popover_border};"),
    );
    // The bar over a terminal: the same surface, as a box of the window.
    s.rule(
        &[OFFER],
        &[""],
        &format!(
            "background-color: {popover_bg}; background-image: none; color: {fg}; \
             border: 1px solid {popover_border}; border-radius: 8px; padding: 12px 14px; \
             box-shadow: 0 3px 12px 0 rgba(0, 0, 0, 0.3);"
        ),
    );
    s.rule(
        p,
        &[" modelbutton"],
        &format!(
            "min-height: 24px; padding: 3px 10px; border-radius: 5px; \
             background-color: transparent; background-image: none; color: {fg}; \
             box-shadow: none; outline-offset: -2px;"
        ),
    );
    let (hover, hover_fg) = (hex(c.menu_hover), hex(c.menu_hover_fg));
    s.rule(
        p,
        &[
            " modelbutton:hover",
            " modelbutton:selected",
            " listview > row:hover",
            " listview > row:selected:hover",
        ],
        &format!("background-color: {hover}; color: {hover_fg};"),
    );
    s.rule(
        p,
        &[" modelbutton:disabled"],
        &format!("color: {disabled};"),
    );
    s.rule(p, &[" modelbutton accelerator"], &format!("color: {sec};"));
    s.rule(
        p,
        &[
            " modelbutton:hover accelerator",
            " modelbutton:selected accelerator",
        ],
        &format!("color: {hover_fg};"),
    );
    s.rule(
        p,
        &[" separator"],
        &format!(
            "background-color: {}; background-image: none; min-height: 1px; margin: 4px 0;",
            t(tint::HAIRLINE)
        ),
    );
    s.rule(
        p,
        &[" listview > row"],
        &format!(
            "padding: 5px 10px; border-radius: 5px; background-color: transparent; color: {fg};"
        ),
    );
    s.rule(
        p,
        &[" listview > row:selected"],
        &format!("background-color: {}; color: {fg};", t(tint::FLAT_HOVER)),
    );

    // ---- plugin panels
    s.rule(
        w,
        &[" .panel-heading"],
        "font-weight: bold; font-size: 1.25em;",
    );
    s.rule(
        w,
        &[" .panel-caption"],
        &format!("color: {sec}; font-size: 0.9em;"),
    );
    s.rule(
        w,
        &[" .panel-row-detail"],
        &format!("color: {sec}; font-size: 0.92em;"),
    );
    s.rule(
        w,
        &[" listview > row:selected .panel-row-detail"],
        &format!("color: {sel_sec};"),
    );
    s.rule(
        w,
        &[" .panel-group"],
        &format!("font-weight: bold; font-size: 0.9em; color: {sec};"),
    );
    s.rule(w, &[" .panel-empty"], &format!("color: {sec};"));
    s.rule(
        w,
        &[" .panel-pill"],
        &format!(
            "font-size: 0.85em; padding: 1px 8px; border-radius: 99px; \
             background-color: {}; color: {fg};",
            t(tint::PILL)
        ),
    );
    for (i, tone) in ["accent", "warning", "error"].iter().enumerate() {
        s.rule(
            w,
            &[&format!(" .tone-{tone}")],
            &format!("color: {};", hex(c.tones[i])),
        );
        s.rule(
            w,
            &[&format!(" listview > row:selected .tone-{tone}")],
            &format!("color: {sel_fg};"),
        );
        s.rule(
            w,
            &[
                &format!(" .panel-pill.tone-{tone}"),
                &format!(" listview > row:selected .panel-pill.tone-{tone}"),
            ],
            &format!(
                "background-color: {}; color: {};",
                hex(c.pill_bg[i]),
                hex(c.pill_fg[i])
            ),
        );
        // On the selected row a pill keeps an edge, so it stays a pill
        // when the selection's colour is close to its own.
        s.rule(
            w,
            &[&format!(" listview > row:selected .panel-pill.tone-{tone}")],
            &format!(
                "box-shadow: inset 0 0 0 1px {};",
                hex(mix(c.pill_bg[i], c.pill_fg[i], 0.45))
            ),
        );
    }
    // The caption of an untrusted plugin is a warning.
    s.rule(
        w,
        &[" .panel-caption.untrusted"],
        &format!("color: {};", hex(c.tones[1])),
    );

    // ---- About
    s.rule(
        w,
        &[" .about-title"],
        &format!(
            "color: {}; font-size: 20pt; font-weight: bold;",
            hex(c.title)
        ),
    );
    s.rule(w, &[" .about-avatar"], "border-radius: 9999px;");
    s.0
}

thread_local! {
    /// The provider, the colours it was written for and whether it asks
    /// for blur.
    static PROVIDER: RefCell<Option<(gtk4::CssProvider, WindowColors, bool)>> =
        const { RefCell::new(None) };
}

/// Installs the style sheet for `colors` and `look` (the first window or
/// menu), or reloads it when either changed.
pub(crate) fn ensure(display: &gdk::Display, colors: &Colors, look: WindowLook) {
    let want = WindowColors::from_theme(colors, look);
    // The display is asked about blur only for a look that wants it.
    let blur = want.blur && super::appearance::can_blur(display);
    PROVIDER.with(|p| {
        let mut p = p.borrow_mut();
        match p.as_mut() {
            Some((provider, have, have_blur)) => {
                if *have != want || *have_blur != blur {
                    provider.load_from_string(&css(&want, blur));
                    *have = want;
                    *have_blur = blur;
                }
            }
            None => {
                let provider = gtk4::CssProvider::new();
                provider.load_from_string(&css(&want, blur));
                gtk4::style_context_add_provider_for_display(
                    display,
                    &provider,
                    gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
                *p = Some((provider, want, blur));
            }
        }
    });
}

/// A config reload: restyles the open windows when one has been opened
/// before (otherwise nothing; the first one reads the theme itself).
pub(crate) fn changed(colors: &Colors, look: WindowLook) {
    let installed = PROVIDER.with(|p| p.borrow().is_some());
    if installed && let Some(d) = gdk::Display::default() {
        ensure(&d, colors, look);
    }
}

/// The colours in force, when the style sheet is installed (tests).
pub(crate) fn installed() -> Option<WindowColors> {
    PROVIDER.with(|p| p.borrow().as_ref().map(|(_, c, _)| *c))
}

/// The theme and look in force: a window's (what the user sees), else the
/// process's configuration, else the defaults.
fn in_force(app: Option<&App>) -> (Colors, WindowLook) {
    let Some(app) = app else {
        let config = crabitty_config::model::Config::default();
        return (config.colors.clone(), apply::window_look(&config.window));
    };
    for s in app.shells() {
        let seen = s.with_term(|t, _| {
            let c = t.config();
            (c.colors.clone(), apply::window_look(&c.window))
        });
        if let Some(seen) = seen {
            return seen;
        }
    }
    let config = app.config_in_force().unwrap_or_default();
    (config.colors.clone(), apply::window_look(&config.window))
}

/// [`ensure`] with what is in force, before one of our windows or menus
/// opens.
pub(crate) fn ensure_for(app: &App) {
    if let Some(d) = gdk::Display::default() {
        let (colors, look) = in_force(Some(app));
        ensure(&d, &colors, look);
    }
}

/// Marks `window` as one of ours and makes sure the style sheet is there.
///
/// A dialog that does not know the process (`app` is `None`) relies on
/// the sheet a window before it installed, which reloads keep current;
/// when it is the first window of ours it gets the default theme's sheet,
/// replaced as soon as a window that knows the process opens.
pub(crate) fn adopt(app: Option<&App>, window: &impl gtk4::prelude::IsA<gtk4::Widget>) {
    use gtk4::prelude::WidgetExt;
    match app {
        Some(app) => ensure_for(app),
        None => {
            if installed().is_none()
                && let Some(d) = gdk::Display::default()
            {
                let (colors, look) = in_force(None);
                ensure(&d, &colors, look);
            }
        }
    }
    window.add_css_class(WINDOW_CLASS);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOLID: WindowLook = WindowLook {
        glass: false,
        opacity: 1.0,
        blur: false,
    };
    const GLASS: WindowLook = WindowLook {
        glass: true,
        opacity: apply::GLASS_OPACITY,
        blur: true,
    };

    fn theme(name: &str) -> Colors {
        crabitty_config::theme_colors(
            None,
            &crabitty_config::model::ThemeSetting::Name(name.into()),
        )
        .expect("bundled theme")
    }

    fn light() -> Colors {
        theme("sand-dollar")
    }

    /// The default dark theme and the light one the windows must hold for.
    fn themes() -> [Colors; 3] {
        [Colors::default(), theme("coral-reef"), light()]
    }

    /// A rule: its selectors and its declarations (property, value).
    type Rule = (Vec<String>, Vec<(String, String)>);

    /// The rules of a style sheet.
    fn rules(css: &str) -> Vec<Rule> {
        css.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let (selectors, body) = line.split_once(" { ").expect("one rule per line");
                let body = body.strip_suffix(" }").expect("closed rule");
                let declarations = body
                    .split(';')
                    .filter(|d| !d.trim().is_empty())
                    .map(|d| {
                        let (k, v) = d.split_once(':').expect("declaration");
                        (k.trim().to_owned(), v.trim().to_owned())
                    })
                    .collect();
                (
                    selectors.split(", ").map(str::to_owned).collect(),
                    declarations,
                )
            })
            .collect()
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
            let p = WindowColors::from_theme(&colors, SOLID);
            assert!(contrast(p.secondary, bg) >= MIN_CONTRAST);
            assert!(contrast(p.secondary, bg) < contrast(fg, bg));
            assert!(contrast(p.selected_secondary, p.selected_bg) >= MIN_CONTRAST);
            assert!(contrast(p.selected_fg, p.selected_bg) >= MIN_CONTRAST);
            for i in 0..3 {
                assert!(contrast(p.tones[i], bg) >= MIN_CONTRAST, "tone {i}");
                assert!(
                    contrast(p.pill_fg[i], p.pill_bg[i]) >= MIN_CONTRAST,
                    "pill {i}"
                );
            }
            assert!(contrast(p.accent_fg, p.accent) >= 4.5);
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
                        assert!(contrast(tone_on([200, 30, 30], &[bg], 4.5), bg) >= MIN_CONTRAST);
                    }
                }
            }
        }
    }

    /// Text reads on every surface of a solid and of a glass window, the
    /// glass one over a black and over a white backdrop.
    #[test]
    fn text_reads_on_every_surface_solid_and_glass() {
        for colors in themes() {
            for look in [SOLID, GLASS] {
                let p = WindowColors::from_theme(&colors, look);
                let on = p.surfaces();
                assert_eq!(on.len(), if look.glass { 8 } else { 4 });
                let what = format!("{:?} glass={}", p.bg, p.glass);
                assert!(worst(p.fg, &on) >= MIN_CONTRAST, "text, {what}");
                assert!(worst(p.secondary, &on) >= MIN_CONTRAST, "secondary, {what}");
                assert!(
                    worst(p.secondary, &on) <= worst(p.fg, &on),
                    "secondary is not brighter than the text, {what}"
                );
                for (i, tone) in p.tones.iter().enumerate() {
                    assert!(worst(*tone, &on) >= MIN_CONTRAST, "tone {i}, {what}");
                }
                assert!(worst(p.title, &on) >= LARGE_CONTRAST, "title, {what}");
                assert!(worst(p.ring, &on) >= LARGE_CONTRAST, "ring, {what}");
                assert!(contrast(p.menu_hover_fg, p.menu_hover) >= MIN_CONTRAST);
                assert!(contrast(p.accent_fg, p.accent) >= MIN_CONTRAST);
            }
        }
    }

    #[test]
    fn glass_is_translucent_and_solid_is_opaque() {
        for colors in themes() {
            let solid = WindowColors::from_theme(&colors, SOLID);
            assert_eq!((solid.glass, solid.alpha, solid.blur), (false, 100, false));
            // A solid window is opaque whatever `window.opacity` says.
            let faint = WindowLook {
                glass: false,
                opacity: 0.4,
                blur: true,
            };
            assert_eq!(WindowColors::from_theme(&colors, faint), solid);
            let s = css(&solid, true);
            assert!(!s.contains("backdrop-filter"));
            let window = &rules(&s)[0];
            assert_eq!(window.0, ["window.app-window"]);
            assert_eq!(
                window.1[0],
                ("background-color".to_owned(), hex(solid.bg)),
                "an opaque background"
            );

            let glass = WindowColors::from_theme(&colors, GLASS);
            assert!(glass.glass && glass.blur);
            assert!((78..=96).contains(&glass.alpha), "{}", glass.alpha);
            let s = css(&glass, false);
            assert!(!s.contains("backdrop-filter"), "not where GTK lacks it");
            let window = &rules(&s)[0];
            let [r, g, b] = glass.bg;
            assert_eq!(
                window.1[0].1,
                format!("rgba({r}, {g}, {b}, 0.{})", glass.alpha)
            );
            assert!(css(&glass, true).contains("backdrop-filter: blur(16px);"));
        }
        // The default theme's glass is the terminal's opacity and a little.
        let p = WindowColors::from_theme(&Colors::default(), GLASS);
        assert_eq!(p.alpha, 78);
        // The user's lower opacity is followed as far as text stays readable.
        let low = WindowLook {
            opacity: 0.3,
            ..GLASS
        };
        let p = WindowColors::from_theme(&Colors::default(), low);
        assert!((60..78).contains(&p.alpha), "{}", p.alpha);
        assert!(worst(p.fg, &p.surfaces()) >= MIN_CONTRAST);
    }

    /// Every selector is under the window class, the menu class or the
    /// bar class; every text colour is a plain opaque colour.
    #[test]
    fn css_is_scoped_and_text_is_opaque() {
        for colors in themes() {
            for look in [SOLID, GLASS] {
                let p = WindowColors::from_theme(&colors, look);
                let s = css(&p, true);
                assert!(!s.contains('@'), "no named theme colours");
                for (selectors, declarations) in rules(&s) {
                    for sel in &selectors {
                        let rest = sel
                            .strip_prefix("window.app-window")
                            .or_else(|| sel.strip_prefix("popover.app-menu"))
                            .or_else(|| sel.strip_prefix("box.app-offer"))
                            .unwrap_or_else(|| panic!("not scoped: {sel}"));
                        assert!(
                            rest.is_empty() || rest.starts_with([' ', '.', ':']),
                            "not scoped: {sel}"
                        );
                    }
                    for (k, v) in &declarations {
                        if k == "color" || k == "caret-color" {
                            assert!(
                                v.starts_with('#') && v.len() == 7,
                                "{k}: {v} in {selectors:?}"
                            );
                        }
                    }
                }
                assert!(s.contains(&hex(p.secondary)));
                if !look.glass {
                    // Nothing see-through but shadows and the knob's rim.
                    for (selectors, declarations) in rules(&s) {
                        for (k, v) in &declarations {
                            if v.contains("rgba(") {
                                assert!(v.contains("rgba(0, 0, 0, "), "{k}: {v} in {selectors:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// The primary button is filled with the accent. A destructive one is
    /// an outline in the error colour, with no fill until it is pointed at
    /// or pressed, and then only a tint that keeps its label readable.
    #[test]
    fn primary_button_is_filled_and_destructive_is_an_outline() {
        for colors in themes() {
            for look in [SOLID, GLASS] {
                let p = WindowColors::from_theme(&colors, look);
                let s = css(&p, false);
                assert!(s.contains(&format!(
                    "window.app-window button.suggested-action {{ background-color: {}; color: {};",
                    hex(p.accent),
                    hex(p.accent_fg)
                )));
                let all = rules(&s);
                let rule = |selector: &str| {
                    all.iter()
                        .find(|(selectors, _)| selectors.as_slice() == [selector])
                        .unwrap_or_else(|| panic!("no rule for {selector}"))
                        .1
                        .clone()
                };
                let value = |declarations: &[(String, String)], key: &str| {
                    declarations
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                };
                let rest = rule("window.app-window button.destructive-action");
                assert_eq!(
                    value(&rest, "background-color").as_deref(),
                    Some("transparent")
                );
                assert_eq!(value(&rest, "color"), Some(hex(p.danger)));
                assert_eq!(value(&rest, "border-color"), Some(hex(p.danger)));
                for (_, v) in &rest {
                    for fill in [p.accent, p.danger_tint] {
                        assert!(
                            v == &hex(p.danger) || !v.contains(&hex(fill)),
                            "a fill at rest: {v}"
                        );
                    }
                }
                for (state, amount) in [
                    ("hover", tint::DANGER_HOVER),
                    ("active", tint::DANGER_ACTIVE),
                ] {
                    let r = rule(&format!(
                        "window.app-window button.destructive-action:{state}"
                    ));
                    let want = if look.glass {
                        rgba(p.danger_tint, amount)
                    } else {
                        hex(mix(p.bg, p.danger_tint, amount))
                    };
                    assert_eq!(value(&r, "background-color"), Some(want), "{state}");
                    assert!(amount <= 0.25, "a tint, not a fill");
                    // The label reads on every surface under that tint.
                    for surface in p.surfaces() {
                        for below in [surface, mix(surface, p.danger_tint, amount)] {
                            assert!(
                                contrast(p.danger, below) >= MIN_CONTRAST,
                                "{:?} on {below:?}, {state}, glass={}",
                                p.danger,
                                p.glass
                            );
                        }
                    }
                }
            }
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
