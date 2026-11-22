//! The theme chooser: a window opened on demand ("Choose Theme…" in the
//! palette, "Choose…" on the settings window's Theme row), one per
//! process, raised when it is already open. Nothing of it exists before
//! it is first opened: no widget, no list, no style sheet.
//!
//! - Left: a search field, the filter (all, dark, light) and the themes
//!   under group headings: our own first, then the families of other
//!   projects, then the user's theme files. A row has the title, "Dark" or
//!   "Light" and a strip of swatches; the theme in use has a check mark.
//! - Right: sample terminal output in the colours of the selected theme
//!   (`ProcessState::theme_colors`), in the terminal's font and size, with
//!   a line below it when some of those colours are hard to read on the
//!   background, then the title and the credit; the switch for following the
//!   system's dark and light mode with the buttons that save the choice;
//!   and the window style, the background opacity and the minimum
//!   contrast, which the sample follows while its slider moves.
//! - Selecting a row changes the sample only. A button, the switch, Enter
//!   or a double click on a row writes the user config file through
//!   `Instance::apply_setting`, as the settings window does; the running
//!   windows change through the config reload.
//!
//! The list model (grouping, filtering, the partner theme, the edits and
//! the sample with its colours) is plain data at the top of this file and
//! is tested without GTK.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::edit::{Edit, Table, Value};
use crabitty_config::model::{Colors, DEFAULT_MINIMUM_CONTRAST, DEFAULT_THEME, ThemeSetting};
use crabitty_core::chrome::ChromeColors;
use crabitty_core::instance::{ThemeInfo, ThemePreview, ThemeRgb as Rgb};
use crabitty_core::render::{contrast_ratio, ensure_contrast};
use crabitty_core::settings::{SettingRow, SettingsModel, ValueSource, Widget};
use gtk4::prelude::*;
use gtk4::{gdk, glib, graphene, gsk, pango};

use super::app::App;

/// Our light theme: the partner of [`DEFAULT_THEME`] when a theme has no
/// family of its own.
const DEFAULT_LIGHT_THEME: &str = "sand-dollar";

/// The heading over the user's own theme files.
const USER_HEADING: &str = "Your themes";

/// xterm's sixteen colours, for palette entries a theme leaves out.
const XTERM_16: [Rgb; 16] = [
    Rgb(0x00, 0x00, 0x00),
    Rgb(0xcd, 0x00, 0x00),
    Rgb(0x00, 0xcd, 0x00),
    Rgb(0xcd, 0xcd, 0x00),
    Rgb(0x00, 0x00, 0xee),
    Rgb(0xcd, 0x00, 0xcd),
    Rgb(0x00, 0xcd, 0xcd),
    Rgb(0xe5, 0xe5, 0xe5),
    Rgb(0x7f, 0x7f, 0x7f),
    Rgb(0xff, 0x00, 0x00),
    Rgb(0x00, 0xff, 0x00),
    Rgb(0xff, 0xff, 0x00),
    Rgb(0x5c, 0x5c, 0xff),
    Rgb(0xff, 0x00, 0xff),
    Rgb(0x00, 0xff, 0xff),
    Rgb(0xff, 0xff, 0xff),
];

/// Which themes the list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    /// Every theme.
    All,
    /// Dark themes.
    Dark,
    /// Light themes.
    Light,
}

impl Filter {
    /// The three choices, in the order of their buttons.
    pub(crate) const EACH: [Filter; 3] = [Filter::All, Filter::Dark, Filter::Light];

    /// The button's label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Dark => "Dark",
            Filter::Light => "Light",
        }
    }

    fn admits(self, light: bool) -> bool {
        match self {
            Filter::All => true,
            Filter::Dark => !light,
            Filter::Light => light,
        }
    }
}

/// The system's mode a theme is assigned to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Dark mode.
    Dark,
    /// Light mode.
    Light,
}

/// "Dark" or "Light", the caption of a row.
pub(crate) fn caption(light: bool) -> &'static str {
    if light { "Light" } else { "Dark" }
}

/// Whether a theme passes the filter and the search: every word of the
/// search is in the title, the name or the family, in any letter case.
pub(crate) fn matches(t: &ThemeInfo, filter: Filter, search: &str) -> bool {
    if !filter.admits(t.light) {
        return false;
    }
    let hay = format!(
        "{} {} {}",
        t.title,
        t.name,
        t.family.as_deref().unwrap_or("")
    )
    .to_lowercase();
    search
        .split_whitespace()
        .all(|word| hay.contains(&word.to_lowercase()))
}

/// The heading a theme is listed under: the product's name for our own,
/// the family for themes of other projects, and one heading for the
/// user's files.
pub(crate) fn heading(t: &ThemeInfo) -> String {
    if t.user {
        USER_HEADING.to_owned()
    } else {
        t.family
            .clone()
            .unwrap_or_else(|| crabitty_brand::PRODUCT_NAME.to_owned())
    }
}

/// The order of the rows: our own themes, then each family in the order
/// the list first names it, then the user's themes.
pub(crate) fn order(themes: &[ThemeInfo]) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::with_capacity(themes.len());
    let own = |t: &ThemeInfo| !t.user && t.family.is_none();
    out.extend((0..themes.len()).filter(|&i| own(&themes[i])));
    let mut families: Vec<&str> = Vec::new();
    for t in themes.iter().filter(|t| !t.user) {
        if let Some(f) = t.family.as_deref()
            && !families.contains(&f)
        {
            families.push(f);
        }
    }
    for f in families {
        out.extend(
            (0..themes.len())
                .filter(|&i| !themes[i].user && themes[i].family.as_deref() == Some(f)),
        );
    }
    out.extend((0..themes.len()).filter(|&i| themes[i].user));
    out
}

/// One line of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// A group heading.
    Heading(String),
    /// A theme, by name.
    Theme(String),
}

/// The list as shown: the themes that pass the filter and the search,
/// each group under its heading. A group without themes has no heading.
pub(crate) fn entries(themes: &[ThemeInfo], filter: Filter, search: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut last: Option<String> = None;
    for i in order(themes) {
        let t = &themes[i];
        if !matches(t, filter, search) {
            continue;
        }
        let h = heading(t);
        if last.as_ref() != Some(&h) {
            out.push(Entry::Heading(h.clone()));
            last = Some(h);
        }
        out.push(Entry::Theme(t.name.clone()));
    }
    out
}

/// The theme `delta` rows from the selected one among the shown themes
/// (the arrow keys); the first one when nothing shown is selected.
pub(crate) fn step(entries: &[Entry], selected: Option<&str>, delta: i32) -> Option<String> {
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Theme(n) => Some(n.as_str()),
            Entry::Heading(_) => None,
        })
        .collect();
    let last = names.len().checked_sub(1)?;
    let at = match selected.and_then(|s| names.iter().position(|n| *n == s)) {
        Some(i) => (i as i64 + i64::from(delta)).clamp(0, last as i64) as usize,
        None => 0,
    };
    Some(names[at].to_owned())
}

/// The theme in use: the single one, or the side of a `{ dark, light }`
/// pair the system's mode picks (dark when the system says nothing).
pub(crate) fn in_use(setting: &ThemeSetting, prefers_dark: Option<bool>) -> &str {
    match setting {
        ThemeSetting::Name(n) => n,
        ThemeSetting::FollowSystem { dark, light } => {
            if prefers_dark == Some(false) {
                light
            } else {
                dark
            }
        }
    }
}

/// The theme for the other mode: the same family's other variant (the one
/// with the shortest name, which is the family's main one), else our
/// default dark or light theme.
pub(crate) fn partner(themes: &[ThemeInfo], name: &str) -> String {
    let this = themes.iter().find(|t| t.name == name);
    let want_light = !this.is_some_and(|t| t.light);
    if let Some(family) = this.and_then(|t| t.family.as_ref()) {
        let other = themes
            .iter()
            .filter(|o| o.light == want_light && o.family.as_ref() == Some(family))
            .min_by_key(|o| o.name.len());
        if let Some(o) = other {
            return o.name.clone();
        }
    }
    if want_light {
        DEFAULT_LIGHT_THEME.to_owned()
    } else {
        DEFAULT_THEME.to_owned()
    }
}

/// The pair `(dark, light)` the switch starts from: `name` on its own
/// side and its [`partner`] on the other.
pub(crate) fn follow_pair(themes: &[ThemeInfo], name: &str) -> (String, String) {
    let other = partner(themes, name);
    if themes.iter().any(|t| t.name == name && t.light) {
        (other, name.to_owned())
    } else {
        (name.to_owned(), other)
    }
}

/// `pair` with `name` on the side of `mode`.
pub(crate) fn assign(pair: (&str, &str), mode: Mode, name: &str) -> (String, String) {
    match mode {
        Mode::Dark => (name.to_owned(), pair.1.to_owned()),
        Mode::Light => (pair.0.to_owned(), name.to_owned()),
    }
}

/// `theme = "name"`.
pub(crate) fn edit_single(name: &str) -> Edit {
    Edit::set("theme", Value::String(name.to_owned()))
}

/// `theme = { dark = "...", light = "..." }`.
pub(crate) fn edit_pair(dark: &str, light: &str) -> Edit {
    let mut t = Table::new();
    t.insert("dark".to_owned(), Value::String(dark.to_owned()));
    t.insert("light".to_owned(), Value::String(light.to_owned()));
    Edit::set("theme", Value::Table(t))
}

/// The edit that saves a theme setting.
pub(crate) fn edit_setting(setting: &ThemeSetting) -> Edit {
    match setting {
        ThemeSetting::Name(n) => edit_single(n),
        ThemeSetting::FollowSystem { dark, light } => edit_pair(dark, light),
    }
}

/// The lowest and highest background opacity of the slider, in percent.
pub(crate) const OPACITY_RANGE: (f64, f64) = (30.0, 100.0);

/// `window.opacity` for the slider's value in percent.
pub(crate) fn edit_opacity(percent: f64) -> Edit {
    let p = percent.round().clamp(OPACITY_RANGE.0, OPACITY_RANGE.1);
    Edit::set("window.opacity", Value::Float(p / 100.0))
}

/// The slider's highest value under glass, in percent: a glass window is
/// never fully opaque, and a setting of 1 means the glass default.
pub(crate) const GLASS_OPACITY_MAX: f64 = 95.0;

/// The help beside the slider: the settings model's text gives the range
/// as a fraction, which does not fit a slider in percent.
pub(crate) const OPACITY_HELP: &str =
    "How opaque the window's background is. Text and coloured areas stay opaque.";

/// The slider's value in percent for a `window.opacity` value.
pub(crate) fn opacity_percent(v: Option<&Value>) -> f64 {
    let f = match v {
        Some(Value::Float(f)) => *f,
        Some(Value::Integer(i)) => *i as f64,
        _ => 1.0,
    };
    (f * 100.0).round().clamp(OPACITY_RANGE.0, OPACITY_RANGE.1)
}

/// What the slider shows for a `window.opacity` value: the opacity the
/// window really has, in percent, and the slider's highest value. Under
/// glass a setting of 1 (or none) is the glass default.
pub(crate) fn opacity_shown(v: Option<&Value>, glass: bool) -> (f64, f64) {
    if !glass {
        return (opacity_percent(v), OPACITY_RANGE.1);
    }
    let f = match v {
        Some(Value::Float(f)) => *f as f32,
        Some(Value::Integer(i)) => *i as f32,
        _ => 1.0,
    };
    let percent = (f64::from(crabitty_core::apply::glass_opacity(f)) * 100.0).round();
    (
        percent.clamp(OPACITY_RANGE.0, GLASS_OPACITY_MAX),
        GLASS_OPACITY_MAX,
    )
}

/// The lowest and highest minimum contrast of the slider. The setting
/// itself goes up to 21; beyond 7 nearly all text is black or white.
pub(crate) const CONTRAST_RANGE: (f64, f64) = (1.0, 7.0);

/// The slider's step.
pub(crate) const CONTRAST_STEP: f64 = 0.5;

/// The help beside the slider: the settings model's text names the value
/// that switches it off, which the slider shows in words.
pub(crate) const CONTRAST_HELP: &str =
    "Lightens or darkens text that a program draws too close to its background.";

/// What the slider's value label says at its lowest value, where every
/// colour is drawn as the program asked.
pub(crate) const CONTRAST_OFF: &str = "Off";

/// A value on the slider: a multiple of its step within its range.
pub(crate) fn contrast_step(value: f64) -> f64 {
    if !value.is_finite() {
        return CONTRAST_RANGE.0;
    }
    ((value / CONTRAST_STEP).round() * CONTRAST_STEP).clamp(CONTRAST_RANGE.0, CONTRAST_RANGE.1)
}

/// `colors.minimum_contrast` for the slider's value.
pub(crate) fn edit_contrast(value: f64) -> Edit {
    Edit::set(
        "colors.minimum_contrast",
        Value::Float(contrast_step(value)),
    )
}

/// The slider's value for a `colors.minimum_contrast` value.
pub(crate) fn contrast_shown(v: Option<&Value>) -> f64 {
    contrast_step(match v {
        Some(Value::Float(f)) => *f,
        Some(Value::Integer(i)) => *i as f64,
        _ => f64::from(DEFAULT_MINIMUM_CONTRAST),
    })
}

/// The label beside the slider for its value: "Off", "3", "4.5".
pub(crate) fn contrast_label(value: f64) -> String {
    let v = contrast_step(value);
    if v <= CONTRAST_RANGE.0 {
        CONTRAST_OFF.to_owned()
    } else {
        format!("{v}")
    }
}

/// What palette colours 0 to 7 are called. Colours 8 to 15 are their
/// bright forms.
const COLOUR_NAMES: [&str; 8] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
];

/// The plain name of a colour the contrast rule judges: `None` is the
/// text colour, a number is a palette colour from 0 to 15.
fn colour_name(colour: Option<usize>) -> Option<String> {
    match colour {
        None => Some("text".to_owned()),
        Some(i @ 0..=7) => Some(COLOUR_NAMES[i].to_owned()),
        Some(i @ 8..=15) => Some(format!("bright {}", COLOUR_NAMES[i - 8])),
        Some(_) => None,
    }
}

/// The line under the sample for a theme with colours that are hard to
/// read on its background (`hard`, as [`SampleColors::hard_to_read`]
/// gives them), or nothing when every colour reads well. While the
/// minimum contrast is on (`minimum`, the slider's value), it also says
/// which way the terminal moves those colours: darker on a light theme,
/// lighter on a dark one.
pub(crate) fn hard_to_read_note(
    hard: &[Option<usize>],
    light: bool,
    minimum: f64,
) -> Option<String> {
    let names: Vec<String> = hard.iter().filter_map(|c| colour_name(*c)).collect();
    let one = names.len() == 1;
    let mut text = match names.len() {
        0 => return None,
        1 => "One colour of this theme is hard to read on its background: ".to_owned(),
        _ => "Some colours of this theme are hard to read on its background: ".to_owned(),
    };
    text.push_str(&names.join(", "));
    text.push('.');
    if contrast_step(minimum) > CONTRAST_RANGE.0 {
        text.push_str(match (one, light) {
            (true, true) => " It is drawn darker.",
            (true, false) => " It is drawn lighter.",
            (false, true) => " They are drawn darker.",
            (false, false) => " They are drawn lighter.",
        });
    }
    Some(text)
}

/// The six swatches of a row: background, text, accent and three palette
/// colours that differ from them.
pub(crate) fn swatches(p: &ThemePreview) -> [Rgb; 6] {
    let mut out = [
        p.background,
        p.foreground,
        p.accent,
        p.palette[2],
        p.palette[4],
        p.palette[3],
    ];
    let mut n = 3;
    for i in [2usize, 4, 3, 5, 6, 1] {
        let c = p.palette[i];
        if n < out.len() && !out[..n].contains(&c) {
            out[n] = c;
            n += 1;
        }
    }
    out
}

/// A licence identifier in words.
pub(crate) fn licence_text(id: &str) -> String {
    match id {
        "MIT" => "MIT licence".to_owned(),
        "Apache-2.0" => "Apache License 2.0".to_owned(),
        other => other.to_owned(),
    }
}

/// The credit under the sample: who made the theme and its licence, for
/// themes of other projects and user themes that say so.
pub(crate) fn credit(t: &ThemeInfo) -> Option<String> {
    if !t.user && t.family.is_none() {
        return None;
    }
    match (&t.author, &t.license) {
        (Some(a), Some(l)) => Some(format!("by {a}, {}", licence_text(l))),
        (Some(a), None) => Some(format!("by {a}")),
        (None, Some(l)) => Some(licence_text(l)),
        (None, None) => None,
    }
}

/// The settings row's text: the theme's title, or both of a pair.
pub(crate) fn setting_text(themes: &[ThemeInfo], setting: &ThemeSetting) -> String {
    let title = |name: &str| {
        themes
            .iter()
            .find(|t| t.name == name)
            .map_or_else(|| name.to_owned(), |t| t.title.clone())
    };
    match setting {
        ThemeSetting::Name(n) => title(n),
        ThemeSetting::FollowSystem { dark, light } => {
            format!("Dark: {}, light: {}", title(dark), title(light))
        }
    }
}

/// The `theme` value of a settings row as a setting.
pub(crate) fn setting_of(v: Option<&Value>) -> ThemeSetting {
    match v {
        Some(Value::String(s)) => ThemeSetting::Name(s.clone()),
        Some(Value::Table(t)) => {
            let side = |k: &str| match t.get(k) {
                Some(Value::String(s)) => s.clone(),
                _ => DEFAULT_THEME.to_owned(),
            };
            ThemeSetting::FollowSystem {
                dark: side("dark"),
                light: side("light"),
            }
        }
        _ => ThemeSetting::Name(DEFAULT_THEME.to_owned()),
    }
}

/// What a stretch of the sample shows, which decides its colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Plain text.
    Text,
    /// Text in one of the sixteen colours.
    Ansi(u8),
    /// Selected text.
    Selected,
    /// A search match.
    Match,
    /// The current search match.
    CurrentMatch,
    /// The cell under the block cursor.
    Cursor,
    /// A block filled with one of the sixteen colours.
    Block(u8),
    /// Text in a colour close to the background, whatever the theme: what
    /// the minimum contrast is for.
    Close,
}

/// A stretch of one sample line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    /// The text.
    pub(crate) text: &'static str,
    /// What it shows.
    pub(crate) role: Role,
    /// Bold.
    pub(crate) bold: bool,
}

const fn plain(text: &'static str) -> Span {
    Span {
        text,
        role: Role::Text,
        bold: false,
    }
}

const fn span(text: &'static str, role: Role) -> Span {
    Span {
        text,
        role,
        bold: false,
    }
}

const fn bold(text: &'static str, role: Role) -> Span {
    Span {
        text,
        role,
        bold: true,
    }
}

/// The title of the sample's selected tab.
pub(crate) const SAMPLE_TAB: &str = "~/projects/demo";
/// The title of the sample's other tab.
pub(crate) const SAMPLE_OTHER_TAB: &str = "notes";

fn prompt(command: &'static str) -> Vec<Span> {
    vec![
        bold("you@harbor", Role::Ansi(2)),
        plain(":"),
        bold("~/projects/demo", Role::Ansi(4)),
        plain("$ "),
        plain(command),
    ]
}

fn blocks(first: u8) -> Vec<Span> {
    let mut line = Vec::with_capacity(16);
    for n in first..first + 8 {
        line.push(span("     ", Role::Block(n)));
        line.push(plain(" "));
    }
    line.pop();
    line
}

/// The sample's line in a colour close to the background.
pub(crate) const SAMPLE_CLOSE: &str = "Text close to the background colour";

/// Colour 18 of the 256-colour table, a dark blue: the sample's
/// [`Role::Close`] text on a dark background.
const CLOSE_ON_DARK: Rgb = Rgb(0x00, 0x00, 0x87);
/// Colour 230 of the 256-colour table, a pale yellow: the same on a
/// light background.
const CLOSE_ON_LIGHT: Rgb = Rgb(0xff, 0xff, 0xd7);

/// The sample: a prompt, a listing, a change summary, compiler messages,
/// the sixteen colours, a selection, search matches, text close to the
/// background and the cursor.
pub(crate) fn sample_lines() -> Vec<Vec<Span>> {
    let mut last = prompt("");
    last.push(span(" ", Role::Cursor));
    vec![
        prompt("ls"),
        vec![
            bold("docs", Role::Ansi(4)),
            plain("  "),
            bold("src", Role::Ansi(4)),
            plain("  "),
            bold("build.sh", Role::Ansi(2)),
            plain("  "),
            span("latest", Role::Ansi(6)),
            plain("  Makefile  notes.txt  README.md"),
        ],
        prompt("git diff --stat"),
        vec![
            plain(" src/main.rs  | 12 "),
            span("+++++++", Role::Ansi(2)),
            span("-----", Role::Ansi(1)),
        ],
        vec![plain(" src/theme.rs |  7 "), span("+++++++", Role::Ansi(2))],
        vec![plain(" notes.txt    |  3 "), span("---", Role::Ansi(1))],
        vec![plain(" 3 files changed, 14 insertions(+), 8 deletions(-)")],
        prompt("make"),
        vec![
            plain("src/theme.rs:41: "),
            bold("error", Role::Ansi(1)),
            plain(": expected a colour, found a number"),
        ],
        vec![
            plain("src/main.rs:7: "),
            bold("warning", Role::Ansi(3)),
            plain(": unused variable \"count\""),
        ],
        vec![plain("The sixteen colours")],
        blocks(0),
        blocks(8),
        vec![
            plain("Some "),
            span("selected text", Role::Selected),
            plain(", a "),
            span("search match", Role::Match),
            plain(" and the "),
            span("current match", Role::CurrentMatch),
        ],
        vec![span(SAMPLE_CLOSE, Role::Close)],
        last,
    ]
}

/// Every colour the sample uses, with the terminal's fallbacks for what a
/// theme leaves unset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SampleColors {
    /// Terminal background.
    pub(crate) background: Rgb,
    /// Terminal text.
    pub(crate) foreground: Rgb,
    /// Cursor block.
    pub(crate) cursor: Rgb,
    /// Text under the cursor.
    pub(crate) cursor_text: Rgb,
    /// Selection background.
    pub(crate) selection_bg: Rgb,
    /// Selected text; `None` keeps the text's colour.
    pub(crate) selection_fg: Option<Rgb>,
    /// The sixteen colours.
    pub(crate) palette: [Rgb; 16],
    /// Search match background.
    pub(crate) match_bg: Rgb,
    /// Search match text; `None` keeps the text's colour.
    pub(crate) match_fg: Option<Rgb>,
    /// Current search match background.
    pub(crate) current_bg: Rgb,
    /// Current search match text; `None` keeps the text's colour.
    pub(crate) current_fg: Option<Rgb>,
    /// Tab bar background.
    pub(crate) tab_bar: Rgb,
    /// Selected tab background.
    pub(crate) tab_active_bg: Rgb,
    /// Selected tab text.
    pub(crate) tab_active_fg: Rgb,
    /// Other tabs' text.
    pub(crate) tab_inactive_fg: Rgb,
    /// The accent line on the selected tab.
    pub(crate) accent: Rgb,
}

impl SampleColors {
    /// The colours of a theme as the terminal resolves them.
    pub(crate) fn from_colors(c: &Colors) -> Self {
        let cv = |v: crabitty_config::ColorValue| Rgb(v.r, v.g, v.b);
        let chrome = ChromeColors::from_config(c);
        let ch = |v: [u8; 4]| Rgb(v[0], v[1], v[2]);
        let highlight = crabitty_core::render::HighlightColors::default();
        let mut palette = XTERM_16;
        for (slot, v) in palette.iter_mut().zip(&c.palette) {
            *slot = cv(*v);
        }
        let foreground = cv(c.foreground);
        let background = cv(c.background);
        Self {
            background,
            foreground,
            cursor: c.cursor.map_or(foreground, cv),
            cursor_text: c.cursor_text.map_or(background, cv),
            selection_bg: cv(c.selection_background),
            selection_fg: c.selection_foreground.map(cv),
            palette,
            match_bg: c.search_match_background.map_or(
                Rgb(
                    highlight.search_match_bg.r,
                    highlight.search_match_bg.g,
                    highlight.search_match_bg.b,
                ),
                cv,
            ),
            match_fg: c.search_match_foreground.map(cv),
            current_bg: c.search_current_background.map_or(
                Rgb(
                    highlight.search_current_bg.r,
                    highlight.search_current_bg.g,
                    highlight.search_current_bg.b,
                ),
                cv,
            ),
            current_fg: c.search_current_foreground.map(cv),
            tab_bar: ch(chrome.bar),
            tab_active_bg: ch(chrome.active_bg),
            tab_active_fg: ch(chrome.active_fg),
            tab_inactive_fg: ch(chrome.inactive_fg),
            accent: ch(chrome.accent),
        }
    }

    /// The text colour of a stretch and its background, if it has one.
    pub(crate) fn of(&self, role: Role) -> (Rgb, Option<Rgb>) {
        let ansi = |n: u8| self.palette[usize::from(n & 15)];
        match role {
            Role::Text => (self.foreground, None),
            Role::Ansi(n) => (ansi(n), None),
            Role::Selected => (
                self.selection_fg.unwrap_or(self.foreground),
                Some(self.selection_bg),
            ),
            Role::Match => (
                self.match_fg.unwrap_or(self.foreground),
                Some(self.match_bg),
            ),
            Role::CurrentMatch => (
                self.current_fg.unwrap_or(self.foreground),
                Some(self.current_bg),
            ),
            Role::Cursor => (self.cursor_text, Some(self.cursor)),
            Role::Block(n) => (ansi(n), Some(ansi(n))),
            Role::Close => (self.close(), None),
        }
    }

    /// The [`Role::Close`] colour: dark on a background that white reads
    /// better on than black, pale on the others.
    fn close(&self) -> Rgb {
        let bg = vt(self.background);
        let white = contrast_ratio(vt(Rgb(255, 255, 255)), bg);
        let black = contrast_ratio(vt(Rgb(0, 0, 0)), bg);
        if white >= black {
            CLOSE_ON_DARK
        } else {
            CLOSE_ON_LIGHT
        }
    }

    /// The colours that are hard to read on the background by the theme
    /// contrast rule, in its order: `None` is the text colour, a number a
    /// palette colour.
    pub(crate) fn hard_to_read(&self) -> Vec<Option<usize>> {
        // The rule is the theme crate's. It is asked through the type
        // of a row's swatches, which holds the colours it judges.
        ThemePreview {
            foreground: self.foreground,
            background: self.background,
            cursor: self.cursor,
            accent: self.accent,
            selection_background: self.selection_bg,
            palette: self.palette,
        }
        .contrast_misses()
        .iter()
        .map(|m| m.palette)
        .collect()
    }

    /// Whether the background is a light one, for a theme that the list
    /// does not name.
    fn light(&self) -> bool {
        self.close() == CLOSE_ON_LIGHT
    }

    /// [`of`](Self::of) as the terminal draws it with `minimum` as the
    /// minimum contrast: text is kept that far from what is behind it.
    /// The cursor's own colours and the colour blocks stay as they are.
    pub(crate) fn drawn(&self, role: Role, minimum: f32) -> (Rgb, Option<Rgb>) {
        let (fg, bg) = self.of(role);
        if matches!(role, Role::Cursor | Role::Block(_)) {
            return (fg, bg);
        }
        let behind = vt(bg.unwrap_or(self.background));
        let c = ensure_contrast(vt(fg), behind, minimum, false);
        (Rgb(c.r, c.g, c.b), bg)
    }
}

/// A colour as the renderer takes it.
fn vt(c: Rgb) -> crabitty_core::render::Rgb {
    crabitty_core::render::Rgb::new(c.0, c.1, c.2)
}

fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn escape(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

/// The sample as Pango markup: every stretch with its colours, drawn
/// with `minimum` as the minimum contrast.
pub(crate) fn sample_markup(colors: &SampleColors, minimum: f32) -> String {
    let mut out = String::new();
    for (i, line) in sample_lines().iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        for s in line {
            let (fg, bg) = colors.drawn(s.role, minimum);
            out.push_str("<span foreground=\"");
            out.push_str(&hex(fg));
            out.push('"');
            if let Some(bg) = bg {
                out.push_str(" background=\"");
                out.push_str(&hex(bg));
                out.push('"');
            }
            if s.bold {
                out.push_str(" weight=\"bold\"");
            }
            out.push('>');
            escape(s.text, &mut out);
            out.push_str("</span>");
        }
    }
    out
}

/// The style sheet that colours the sample's box and its tab bar.
pub(crate) fn sample_css(c: &SampleColors) -> String {
    format!(
        "window.theme-chooser .theme-sample {{ background-color: {bg}; color: {fg}; }}\n\
         window.theme-chooser .theme-sample .sample-tabs {{ background-color: {bar}; }}\n\
         window.theme-chooser .theme-sample .sample-tab {{ color: {inactive}; }}\n\
         window.theme-chooser .theme-sample .sample-tab.active {{ background-color: {active_bg}; \
         color: {active_fg}; box-shadow: inset 0 2px {accent}; }}\n",
        bg = hex(c.background),
        fg = hex(c.foreground),
        bar = hex(c.tab_bar),
        inactive = hex(c.tab_inactive_fg),
        active_bg = hex(c.tab_active_bg),
        active_fg = hex(c.tab_active_fg),
        accent = hex(c.accent),
    )
}

/// The font family list for the sample: the configured families, then
/// the system's monospace font.
pub(crate) fn sample_font_family(family: &[String]) -> String {
    let mut names: Vec<&str> = family
        .iter()
        .map(|f| f.trim())
        .filter(|f| !f.is_empty() && !f.contains(','))
        .collect();
    names.push("monospace");
    names.join(",")
}

/// What stays the same for every theme: the sample's shape and the list's
/// spacing. The colours come from [`sample_css`].
const CSS: &str = "
window.theme-chooser .theme-sample { border-radius: 8px; border: 1px solid alpha(currentColor, 0.2); }
window.theme-chooser .theme-sample .sample-tab { padding: 5px 14px; font-size: smaller; }
window.theme-chooser .theme-sample .sample-text { padding: 10px 12px 12px 12px; }
window.theme-chooser .theme-list row { padding: 5px 8px; }
window.theme-chooser .theme-list .theme-group { padding: 12px 10px 4px 10px; }
window.theme-chooser .theme-card { padding: 12px; }
";

/// Swatch size in a list row and on a card, in logical pixels.
const SWATCH: f32 = 14.0;

/// How many choosers this process built (tests: none at start-up, one
/// however often it is opened).
static BUILT: AtomicUsize = AtomicUsize::new(0);

/// How many choosers this process built.
pub(crate) fn built() -> usize {
    BUILT.load(Ordering::Relaxed)
}

/// The text in the list while the themes are being listed.
pub(crate) const LOADING: &str = "Loading themes";
/// The text in the list when no theme passes the filter and the search.
pub(crate) const NO_MATCH: &str = "No themes match your search";
/// The button that saves the selected theme.
pub(crate) const USE_THIS: &str = "Use this theme";
/// The button that saves the selected theme for dark mode.
pub(crate) const USE_DARK: &str = "Use for dark mode";
/// The button that saves the selected theme for light mode.
pub(crate) const USE_LIGHT: &str = "Use for light mode";
/// The switch's label.
pub(crate) const FOLLOW: &str = "Follow the system's dark and light mode";

/// A button of the chooser (tests press them by name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    /// "Use this theme".
    Single,
    /// "Use for dark mode".
    Dark,
    /// "Use for light mode".
    Light,
}

/// The theme chooser window.
pub(crate) struct Chooser {
    pub(crate) window: gtk4::Window,
    inner: Rc<Inner>,
}

struct ListRow {
    name: String,
    row: gtk4::ListBoxRow,
    check: gtk4::Label,
}

struct Card {
    frame: gtk4::Frame,
    title: gtk4::Label,
    strip: gtk4::Picture,
    button: gtk4::Button,
}

struct StyleRow {
    control: gtk4::DropDown,
    values: Vec<String>,
    note: gtk4::Label,
}

struct OpacityRow {
    control: gtk4::Scale,
    value: gtk4::Label,
    note: gtk4::Label,
}

struct ContrastRow {
    control: gtk4::Scale,
    value: gtk4::Label,
    note: gtk4::Label,
}

struct State {
    themes: Option<Arc<Vec<ThemeInfo>>>,
    /// The theme setting in force.
    setting: ThemeSetting,
    prefers_dark: Option<bool>,
    filter: Filter,
    search: String,
    selected: Option<String>,
    /// What this window last saved, until the reload shows it.
    written: Option<(ThemeSetting, Instant)>,
}

struct Inner {
    app: Weak<App>,
    window: gtk4::Window,
    search: gtk4::SearchEntry,
    filters: Vec<gtk4::ToggleButton>,
    list: gtk4::ListBox,
    scroller: gtk4::ScrolledWindow,
    empty: gtk4::Label,
    sample_text: gtk4::Label,
    /// The line under the sample about colours that are hard to read.
    hard_note: gtk4::Label,
    name: gtk4::Label,
    credit: gtk4::Label,
    follow: gtk4::Switch,
    use_single: gtk4::Button,
    cards: gtk4::Box,
    dark: Card,
    light: Card,
    style: Option<StyleRow>,
    opacity: Option<OpacityRow>,
    contrast: Option<ContrastRow>,
    status: gtk4::Label,
    /// The sample's colours, reloaded for every selected theme.
    css: gtk4::CssProvider,
    /// The selected theme's colours, kept so that the contrast slider
    /// redraws the sample without reading the theme again.
    sample_colors: RefCell<Option<SampleColors>>,
    /// The selected theme's colours that are hard to read and whether it
    /// is a light theme, found when it is selected.
    hard_to_read: RefCell<(Vec<Option<usize>>, bool)>,
    rows: RefCell<Vec<ListRow>>,
    state: RefCell<State>,
    /// Controls are being filled from the configuration: no writes.
    filling: Cell<bool>,
    refresh_pending: Cell<bool>,
    /// Counts slider moves, so only the last one within a moment is saved.
    opacity_turn: Cell<u64>,
    /// The same for the contrast slider.
    contrast_turn: Cell<u64>,
}

fn rgba(c: Rgb) -> gdk::RGBA {
    gdk::RGBA::new(
        f32::from(c.0) / 255.0,
        f32::from(c.1) / 255.0,
        f32::from(c.2) / 255.0,
        1.0,
    )
}

/// The swatch strip: joined cells in a rounded outline that shows on
/// light and on dark window backgrounds.
fn strip_paintable(colors: &[Rgb]) -> Option<gdk::Paintable> {
    let width = SWATCH * colors.len() as f32;
    let snapshot = gtk4::Snapshot::new();
    let bounds = graphene::Rect::new(0.0, 0.0, width, SWATCH);
    let outline = gsk::RoundedRect::from_rect(bounds, 4.0);
    snapshot.push_rounded_clip(&outline);
    for (i, c) in colors.iter().enumerate() {
        snapshot.append_color(
            &rgba(*c),
            &graphene::Rect::new(i as f32 * SWATCH, 0.0, SWATCH, SWATCH),
        );
    }
    snapshot.pop();
    let edge = gdk::RGBA::new(0.5, 0.5, 0.5, 0.7);
    snapshot.append_border(&outline, &[1.0; 4], &[edge; 4]);
    snapshot.to_paintable(Some(&graphene::Size::new(width, SWATCH)))
}

fn strip_picture() -> gtk4::Picture {
    let p = gtk4::Picture::new();
    p.set_can_shrink(false);
    p.set_halign(gtk4::Align::End);
    p.set_valign(gtk4::Align::Center);
    p
}

fn dim(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.add_css_class("dim-label");
    l
}

/// The text column of a settings row: title, help and a note that is
/// shown when the value cannot be changed here.
fn setting_text_column(r: &SettingRow) -> (gtk4::Box, gtk4::Label) {
    let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let title = gtk4::Label::new(Some(&r.title));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    text.append(&title);
    if !r.help.is_empty() {
        let help = dim(&r.help);
        help.set_max_width_chars(48);
        text.append(&help);
    }
    let note = dim("");
    note.add_css_class("caption");
    note.set_visible(false);
    text.append(&note);
    (text, note)
}

fn card(caption: &str, button: &str) -> Card {
    let column = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    column.add_css_class("theme-card");
    let head = dim(caption);
    head.add_css_class("caption");
    column.append(&head);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let title = gtk4::Label::new(None);
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.add_css_class("heading");
    line.append(&title);
    let strip = strip_picture();
    line.append(&strip);
    column.append(&line);
    let button = gtk4::Button::with_label(button);
    button.set_halign(gtk4::Align::Start);
    button.set_margin_top(4);
    column.append(&button);
    let frame = gtk4::Frame::new(None);
    frame.set_child(Some(&column));
    frame.set_hexpand(true);
    Card {
        frame,
        title,
        strip,
        button,
    }
}

impl Chooser {
    /// Builds the window (not shown) and starts filling it.
    pub(crate) fn new(app: &Rc<App>) -> Self {
        BUILT.fetch_add(1, Ordering::Relaxed);
        let window = gtk4::Window::builder()
            .title("Themes")
            .default_width(1100)
            .default_height(780)
            .build();
        // One of our windows: the shared style sheet draws it from the
        // theme, solid or glass.
        super::window_style::adopt(Some(app), &window);
        window.add_css_class("theme-chooser");
        // The fixed part of the style sheet once per process, when the
        // chooser first opens.
        thread_local! {
            static STYLED: Cell<bool> = const { Cell::new(false) };
        }
        let display = WidgetExt::display(&window);
        if !STYLED.with(|s| s.replace(true)) {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        let css = gtk4::CssProvider::new();
        gtk4::style_context_add_provider_for_display(
            &display,
            &css,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );

        // Left: search, filter, list.
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search themes"));
        search.set_key_capture_widget(Some(&window));
        let filter_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        filter_box.add_css_class("linked");
        filter_box.set_homogeneous(true);
        let mut filters: Vec<gtk4::ToggleButton> = Vec::new();
        for f in Filter::EACH {
            let b = gtk4::ToggleButton::with_label(f.label());
            if let Some(first) = filters.first() {
                b.set_group(Some(first));
            } else {
                b.set_active(true);
            }
            filter_box.append(&b);
            filters.push(b);
        }
        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Browse);
        list.set_activate_on_single_click(false);
        list.add_css_class("theme-list");
        let empty = dim(LOADING);
        empty.set_xalign(0.5);
        empty.set_margin_top(24);
        list.set_placeholder(Some(&empty));
        let scroller = gtk4::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let left = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        left.set_margin_top(12);
        left.set_margin_bottom(12);
        left.set_margin_start(12);
        left.set_margin_end(12);
        left.set_size_request(390, -1);
        left.append(&search);
        search.grab_focus();
        left.append(&filter_box);
        left.append(&scroller);

        // Right: the sample.
        let tabs = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        tabs.add_css_class("sample-tabs");
        let tab = gtk4::Label::new(Some(SAMPLE_TAB));
        tab.add_css_class("sample-tab");
        tab.add_css_class("active");
        tabs.append(&tab);
        let tab = gtk4::Label::new(Some(SAMPLE_OTHER_TAB));
        tab.add_css_class("sample-tab");
        tabs.append(&tab);
        let sample_text = gtk4::Label::new(None);
        sample_text.set_xalign(0.0);
        sample_text.set_yalign(0.0);
        sample_text.set_halign(gtk4::Align::Start);
        sample_text.set_selectable(false);
        sample_text.add_css_class("sample-text");
        // A sample wider than the window is cut at the edge, as a narrow
        // terminal cuts its lines; it never widens the window.
        let clip = gtk4::ScrolledWindow::builder()
            .child(&sample_text)
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_width(true)
            .build();
        let sample = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        sample.add_css_class("theme-sample");
        sample.set_overflow(gtk4::Overflow::Hidden);
        sample.append(&tabs);
        sample.append(&clip);
        let hard_note = dim("");
        hard_note.add_css_class("caption");
        hard_note.set_visible(false);

        // Title, credit and the button for a single theme.
        let name = gtk4::Label::new(None);
        name.set_xalign(0.0);
        name.add_css_class("title-3");
        let credit = dim("");
        let naming = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        naming.set_hexpand(true);
        naming.set_valign(gtk4::Align::Center);
        naming.append(&name);
        naming.append(&credit);
        let use_single = gtk4::Button::with_label(USE_THIS);
        use_single.add_css_class("suggested-action");
        use_single.set_valign(gtk4::Align::Center);
        let head = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        head.append(&naming);
        head.append(&use_single);

        // Dark and light.
        let follow = gtk4::Switch::new();
        follow.set_valign(gtk4::Align::Center);
        let follow_label = gtk4::Label::new(Some(FOLLOW));
        follow_label.set_xalign(0.0);
        follow_label.set_hexpand(true);
        follow_label.add_css_class("heading");
        let follow_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        follow_row.append(&follow_label);
        follow_row.append(&follow);
        let dark = card("Dark mode", USE_DARK);
        let light = card("Light mode", USE_LIGHT);
        let cards = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        cards.set_homogeneous(true);
        cards.append(&dark.frame);
        cards.append(&light.frame);
        cards.set_visible(false);

        // The window's look, with the settings window's wording.
        let model = app.instance.borrow().settings_model();
        let (style_box, style) = style_row(&model);
        let (opacity_box, opacity) = opacity_row(&model);
        let (contrast_box, contrast) = contrast_row(&model);

        let status = gtk4::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);

        let right = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        right.set_margin_top(12);
        right.set_margin_bottom(12);
        right.set_margin_start(16);
        right.set_margin_end(16);
        right.append(&sample);
        right.append(&hard_note);
        right.append(&head);
        right.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        right.append(&follow_row);
        right.append(&cards);
        right.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        if let Some(b) = &style_box {
            right.append(b);
        }
        if let Some(b) = &opacity_box {
            right.append(b);
        }
        if let Some(b) = &contrast_box {
            right.append(b);
        }
        right.append(&status);
        let right_scroll = gtk4::ScrolledWindow::builder()
            .child(&right)
            .hexpand(true)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let columns = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        columns.append(&left);
        columns.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        columns.append(&right_scroll);
        window.set_child(Some(&columns));

        let inner = Rc::new(Inner {
            app: Rc::downgrade(app),
            window: window.clone(),
            search,
            filters,
            list,
            scroller,
            empty,
            sample_text,
            hard_note,
            name,
            credit,
            follow,
            use_single,
            cards,
            dark,
            light,
            style,
            opacity,
            contrast,
            status,
            css,
            sample_colors: RefCell::new(None),
            hard_to_read: RefCell::new((Vec::new(), false)),
            rows: RefCell::new(Vec::new()),
            state: RefCell::new(State {
                themes: None,
                setting: ThemeSetting::Name(DEFAULT_THEME.to_owned()),
                prefers_dark: None,
                filter: Filter::All,
                search: String::new(),
                selected: None,
                written: None,
            }),
            filling: Cell::new(false),
            refresh_pending: Cell::new(false),
            opacity_turn: Cell::new(0),
            contrast_turn: Cell::new(0),
        });
        inner.connect();
        inner.refresh();
        let name = {
            let st = inner.state.borrow();
            in_use(&st.setting, st.prefers_dark).to_owned()
        };
        inner.state.borrow_mut().selected = Some(name);
        inner.show_sample();
        if !inner.load_list() {
            // The list is made after the first frame: look again shortly
            // until it is there.
            let weak = Rc::downgrade(&inner);
            glib::timeout_add_local(Duration::from_millis(100), move || match weak.upgrade() {
                Some(inner) if !inner.load_list() => glib::ControlFlow::Continue,
                _ => glib::ControlFlow::Break,
            });
        }
        if inner.path_unknown() {
            inner
                .status
                .set_text("The location of your config file is not known.");
        }
        let weak_app = Rc::downgrade(app);
        let weak = Rc::downgrade(&inner);
        window.connect_close_request(move |w| {
            if let Some(inner) = weak.upgrade() {
                gtk4::style_context_remove_provider_for_display(&WidgetExt::display(w), &inner.css);
            }
            if let Some(a) = weak_app.upgrade() {
                a.theme_chooser.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        Self { window, inner }
    }

    /// The config was reloaded: read it again (from a fresh main-loop
    /// turn).
    pub(crate) fn refresh_later(&self) {
        self.inner.refresh_later();
    }

    /// Closes the window when the process stops.
    pub(crate) fn destroy(&self) {
        gtk4::style_context_remove_provider_for_display(
            &WidgetExt::display(&self.window),
            &self.inner.css,
        );
        self.window.destroy();
    }

    /// Whether the list of themes has arrived (tests).
    pub(crate) fn loaded(&self) -> bool {
        self.inner.state.borrow().themes.is_some()
    }

    /// Selects a theme's row; `false` when the list does not show it
    /// (tests).
    pub(crate) fn select(&self, name: &str) -> bool {
        self.inner.select(name)
    }

    /// The selected theme (tests).
    pub(crate) fn selected(&self) -> Option<String> {
        self.inner.state.borrow().selected.clone()
    }

    /// The names of the rows on screen, in order (tests).
    pub(crate) fn shown(&self) -> Vec<String> {
        self.inner
            .rows
            .borrow()
            .iter()
            .filter(|r| r.row.is_mapped())
            .map(|r| r.name.clone())
            .collect()
    }

    /// The names of the rows that carry the check mark (tests).
    pub(crate) fn marked(&self) -> Vec<String> {
        self.inner
            .rows
            .borrow()
            .iter()
            .filter(|r| !r.check.text().is_empty())
            .map(|r| r.name.clone())
            .collect()
    }

    /// Types into the search field (tests).
    pub(crate) fn set_search(&self, text: &str) {
        self.inner.search.set_text(text);
    }

    /// Presses a filter button (tests).
    pub(crate) fn set_filter(&self, filter: Filter) {
        if let Some(i) = Filter::EACH.iter().position(|f| *f == filter) {
            self.inner.filters[i].set_active(true);
        }
    }

    /// Flips the switch as a click would (tests).
    pub(crate) fn set_follow(&self, on: bool) {
        self.inner.follow.set_active(on);
    }

    /// Whether the switch is on (tests).
    pub(crate) fn follows(&self) -> bool {
        self.inner.follow.is_active()
    }

    /// Presses a button as a click would (tests).
    pub(crate) fn press(&self, which: Press) {
        match which {
            Press::Single => self.inner.use_single.emit_clicked(),
            Press::Dark => self.inner.dark.button.emit_clicked(),
            Press::Light => self.inner.light.button.emit_clicked(),
        }
    }

    /// Picks a window style by its config value (tests).
    pub(crate) fn set_style(&self, value: &str) -> bool {
        let Some(s) = &self.inner.style else {
            return false;
        };
        match s.values.iter().position(|v| v == value) {
            Some(i) => {
                s.control.set_selected(i as u32);
                true
            }
            None => false,
        }
    }

    /// The opacity slider's value and its highest value, in percent (tests).
    pub(crate) fn opacity(&self) -> Option<(f64, f64)> {
        self.inner
            .opacity
            .as_ref()
            .map(|o| (o.control.value(), o.control.adjustment().upper()))
    }

    /// Moves the opacity slider (tests).
    pub(crate) fn set_opacity(&self, percent: f64) {
        if let Some(o) = &self.inner.opacity {
            o.control.set_value(percent);
        }
    }

    /// The contrast slider's value (tests).
    pub(crate) fn contrast(&self) -> Option<f64> {
        self.inner.contrast.as_ref().map(|c| c.control.value())
    }

    /// Moves the contrast slider (tests).
    pub(crate) fn set_contrast(&self, value: f64) {
        if let Some(c) = &self.inner.contrast {
            c.control.set_value(value);
        }
    }

    /// The label beside the contrast slider (tests).
    pub(crate) fn contrast_text(&self) -> Option<String> {
        self.inner
            .contrast
            .as_ref()
            .map(|c| c.value.text().to_string())
    }

    /// The sample's markup as it is shown (tests).
    pub(crate) fn sample(&self) -> String {
        self.inner.sample_text.label().to_string()
    }

    /// The line under the sample about colours that are hard to read,
    /// when it is shown (tests).
    pub(crate) fn hard_to_read(&self) -> Option<String> {
        let l = &self.inner.hard_note;
        l.is_visible().then(|| l.text().to_string())
    }

    /// The status line (last write error, if any).
    pub(crate) fn status(&self) -> String {
        self.inner.status.text().to_string()
    }

    /// The title and the credit under the sample (tests).
    pub(crate) fn named(&self) -> (String, String) {
        (
            self.inner.name.text().to_string(),
            self.inner.credit.text().to_string(),
        )
    }

    /// The text shown in place of the list, when it is (tests).
    pub(crate) fn placeholder(&self) -> Option<String> {
        let e = &self.inner.empty;
        e.is_mapped().then(|| e.text().to_string())
    }

    /// The titles on the two cards, dark then light (tests).
    pub(crate) fn cards(&self) -> (String, String) {
        (
            self.inner.dark.title.text().to_string(),
            self.inner.light.title.text().to_string(),
        )
    }
}

fn editable(r: &SettingRow) -> bool {
    r.editable && r.source != ValueSource::CommandLine
}

/// Why a row's control is off, if it is.
fn note_for(r: &SettingRow) -> Option<&'static str> {
    (r.source == ValueSource::CommandLine).then(|| super::settings_ui::source_label(r.source))
}

fn style_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<StyleRow>) {
    let Some(r) = model.row("window.style") else {
        return (None, None);
    };
    let Widget::Choice(values) = &r.widget else {
        return (None, None);
    };
    let labels = r.choice_labels();
    let names: Vec<&str> = labels.iter().map(String::as_str).collect();
    let control = gtk4::DropDown::from_strings(&names);
    control.set_valign(gtk4::Align::Center);
    let (text, note) = setting_text_column(r);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    (
        Some(line),
        Some(StyleRow {
            control,
            values: values.clone(),
            note,
        }),
    )
}

fn opacity_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<OpacityRow>) {
    let Some(r) = model.row("window.opacity") else {
        return (None, None);
    };
    let control = gtk4::Scale::with_range(
        gtk4::Orientation::Horizontal,
        OPACITY_RANGE.0,
        OPACITY_RANGE.1,
        5.0,
    );
    control.set_draw_value(false);
    control.set_size_request(200, -1);
    control.set_valign(gtk4::Align::Center);
    let value = gtk4::Label::new(None);
    value.set_width_chars(5);
    value.set_xalign(1.0);
    let mut shown = r.clone();
    shown.help = OPACITY_HELP.into();
    let (text, note) = setting_text_column(&shown);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    line.append(&value);
    (
        Some(line),
        Some(OpacityRow {
            control,
            value,
            note,
        }),
    )
}

fn contrast_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<ContrastRow>) {
    let Some(r) = model.row("colors.minimum_contrast") else {
        return (None, None);
    };
    let control = gtk4::Scale::with_range(
        gtk4::Orientation::Horizontal,
        CONTRAST_RANGE.0,
        CONTRAST_RANGE.1,
        CONTRAST_STEP,
    );
    control.set_draw_value(false);
    control.set_size_request(200, -1);
    control.set_valign(gtk4::Align::Center);
    let value = gtk4::Label::new(None);
    value.set_width_chars(5);
    value.set_xalign(1.0);
    let mut shown = r.clone();
    shown.help = CONTRAST_HELP.into();
    let (text, note) = setting_text_column(&shown);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    line.append(&value);
    (
        Some(line),
        Some(ContrastRow {
            control,
            value,
            note,
        }),
    )
}

impl Inner {
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.list.set_filter_func(move |row| {
            let Some(inner) = weak.upgrade() else {
                return true;
            };
            let st = inner.state.borrow();
            let name = row.widget_name();
            st.themes
                .as_ref()
                .and_then(|l| l.iter().find(|t| t.name == name.as_str()))
                .is_some_and(|t| matches(t, st.filter, &st.search))
        });
        let weak = Rc::downgrade(self);
        self.list.set_header_func(move |row, before| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let st = inner.state.borrow();
            let group = |r: &gtk4::ListBoxRow| {
                let name = r.widget_name();
                st.themes
                    .as_ref()
                    .and_then(|l| l.iter().find(|t| t.name == name.as_str()))
                    .map(heading)
            };
            let mine = group(row);
            if mine.is_some() && mine != before.and_then(group) {
                let l = dim(mine.as_deref().unwrap_or_default());
                l.add_css_class("heading");
                l.add_css_class("theme-group");
                row.set_header(Some(&l));
            } else {
                row.set_header(gtk4::Widget::NONE);
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_selected(move |_, row| {
            let (Some(inner), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            let name = row.widget_name().to_string();
            let changed = inner.state.borrow().selected.as_deref() != Some(name.as_str());
            if changed {
                inner.state.borrow_mut().selected = Some(name);
                inner.show_sample();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.use_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_search_changed(move |s| {
            if let Some(inner) = weak.upgrade() {
                inner.state.borrow_mut().search = s.text().to_string();
                inner.filter_changed();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.use_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_stop_search(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.escape();
            }
        });
        // Up and Down move through the list while the search field has
        // the keyboard.
        let weak = Rc::downgrade(self);
        let arrows = gtk4::EventControllerKey::new();
        arrows.set_propagation_phase(gtk4::PropagationPhase::Capture);
        arrows.connect_key_pressed(move |_, key, _, _| {
            let delta = match key {
                gdk::Key::Down | gdk::Key::KP_Down => 1,
                gdk::Key::Up | gdk::Key::KP_Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(inner) = weak.upgrade() {
                inner.step(delta);
            }
            glib::Propagation::Stop
        });
        self.search.add_controller(arrows);
        let weak = Rc::downgrade(self);
        let esc = gtk4::EventControllerKey::new();
        esc.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(inner) = weak.upgrade()
            {
                inner.escape();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(esc);
        for (b, f) in self.filters.iter().zip(Filter::EACH) {
            let weak = Rc::downgrade(self);
            b.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(inner) = weak.upgrade()
                {
                    inner.state.borrow_mut().filter = f;
                    inner.filter_changed();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.use_single.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.use_for(None);
            }
        });
        for (card, mode) in [(&self.dark, Mode::Dark), (&self.light, Mode::Light)] {
            let weak = Rc::downgrade(self);
            card.button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.use_for(Some(mode));
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.follow.connect_active_notify(move |s| {
            if let Some(inner) = weak.upgrade()
                && !inner.filling.get()
            {
                inner.follow_switched(s.is_active());
            }
        });
        if let Some(style) = &self.style {
            let weak = Rc::downgrade(self);
            style.control.connect_selected_notify(move |d| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.filling.get() {
                    return;
                }
                let value = inner
                    .style
                    .as_ref()
                    .and_then(|s| s.values.get(d.selected() as usize).cloned());
                if let Some(v) = value {
                    inner.write(vec![Edit::set("window.style", Value::String(v))]);
                    inner.refresh_soon();
                }
            });
        }
        if let Some(opacity) = &self.opacity {
            let weak = Rc::downgrade(self);
            opacity.control.connect_value_changed(move |scale| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let percent = scale.value().round();
                if let Some(o) = &inner.opacity {
                    o.value.set_text(&format!("{percent:.0}%"));
                }
                if inner.filling.get() {
                    return;
                }
                // Saved once the slider rests, not for every step of a drag.
                let turn = inner.opacity_turn.get() + 1;
                inner.opacity_turn.set(turn);
                let weak = Rc::downgrade(&inner);
                glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    if let Some(inner) = weak.upgrade()
                        && inner.opacity_turn.get() == turn
                    {
                        inner.write(vec![edit_opacity(percent)]);
                        inner.refresh_soon();
                    }
                });
            });
        }
        if let Some(contrast) = &self.contrast {
            let weak = Rc::downgrade(self);
            contrast.control.connect_value_changed(move |scale| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let value = contrast_step(scale.value());
                if let Some(c) = &inner.contrast {
                    c.value.set_text(&contrast_label(value));
                }
                // The sample follows the slider at once, and so does the
                // line under it.
                inner.draw_sample();
                inner.show_hard_to_read();
                if inner.filling.get() {
                    return;
                }
                // Saved once the slider rests, not for every step of a drag.
                let turn = inner.contrast_turn.get() + 1;
                inner.contrast_turn.set(turn);
                let weak = Rc::downgrade(&inner);
                glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    if let Some(inner) = weak.upgrade()
                        && inner.contrast_turn.get() == turn
                    {
                        inner.write(vec![edit_contrast(value)]);
                        inner.refresh_soon();
                    }
                });
            });
        }
        let weak = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |w| {
            if w.is_active()
                && let Some(inner) = weak.upgrade()
            {
                inner.refresh_later();
            }
        });
    }

    fn path_unknown(&self) -> bool {
        self.app
            .upgrade()
            .is_none_or(|a| a.instance.borrow().user_config_path().is_none())
    }

    /// Escape: clears the search, then closes the window.
    fn escape(&self) {
        if self.search.text().is_empty() {
            self.window.close();
        } else {
            self.search.set_text("");
        }
    }

    fn theme(&self, name: &str) -> Option<ThemeInfo> {
        let st = self.state.borrow();
        st.themes.as_ref()?.iter().find(|t| t.name == name).cloned()
    }

    /// Takes the list when it is ready and builds the rows; `false` while
    /// it is not.
    fn load_list(self: &Rc<Self>) -> bool {
        if self.state.borrow().themes.is_some() {
            return true;
        }
        let Some(app) = self.app.upgrade() else {
            return true;
        };
        let themes = app.instance.borrow().process_state().themes();
        let Some(themes) = themes else {
            return false;
        };
        self.state.borrow_mut().themes = Some(themes.clone());
        let mut rows = Vec::with_capacity(themes.len());
        for i in order(&themes) {
            let t = &themes[i];
            let row = gtk4::ListBoxRow::new();
            row.set_widget_name(&t.name);
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            let check = gtk4::Label::new(None);
            check.set_width_chars(2);
            check.set_xalign(0.5);
            line.append(&check);
            let title = gtk4::Label::new(Some(&t.title));
            title.set_xalign(0.0);
            title.set_hexpand(true);
            title.set_ellipsize(pango::EllipsizeMode::End);
            line.append(&title);
            let kind = gtk4::Label::new(Some(caption(t.light)));
            kind.add_css_class("dim-label");
            kind.add_css_class("caption");
            kind.set_width_chars(5);
            kind.set_xalign(1.0);
            line.append(&kind);
            let strip = strip_picture();
            strip.set_paintable(strip_paintable(&swatches(&t.preview)).as_ref());
            line.append(&strip);
            row.set_child(Some(&line));
            self.list.append(&row);
            rows.push(ListRow {
                name: t.name.clone(),
                row,
                check,
            });
        }
        *self.rows.borrow_mut() = rows;
        self.empty.set_text(NO_MATCH);
        self.list.invalidate_filter();
        self.list.invalidate_headers();
        self.update_marks();
        self.update_follow();
        // The sample was drawn before the list: its title and credit are
        // known now.
        self.show_sample();
        let selected = self.state.borrow().selected.clone();
        if !selected.is_some_and(|n| self.select(&n)) {
            self.select_first();
        }
        true
    }

    fn shown_entries(&self) -> Vec<Entry> {
        let st = self.state.borrow();
        st.themes
            .as_ref()
            .map(|l| entries(l, st.filter, &st.search))
            .unwrap_or_default()
    }

    /// Selects a row that the list shows.
    fn select(self: &Rc<Self>, name: &str) -> bool {
        let shown = self
            .shown_entries()
            .iter()
            .any(|e| matches!(e, Entry::Theme(n) if n == name));
        let row = self
            .rows
            .borrow()
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.row.clone());
        match row {
            Some(row) if shown => {
                self.list.select_row(Some(&row));
                self.scroll_to(row, 20);
                true
            }
            _ => false,
        }
    }

    fn select_first(self: &Rc<Self>) {
        if let Some(name) = step(&self.shown_entries(), None, 0) {
            self.select(&name);
        }
    }

    /// The arrow keys from the search field.
    fn step(self: &Rc<Self>, delta: i32) {
        let selected = self.state.borrow().selected.clone();
        if let Some(name) = step(&self.shown_entries(), selected.as_deref(), delta) {
            self.select(&name);
        }
    }

    /// Brings a row into view once the list has its size.
    fn scroll_to(self: &Rc<Self>, row: gtk4::ListBoxRow, tries: u8) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let bounds = row.compute_bounds(&inner.list).filter(|b| b.height() > 0.0);
            let Some(b) = bounds else {
                if tries > 0 && row.parent().is_some() {
                    let weak = Rc::downgrade(&inner);
                    glib::timeout_add_local_once(Duration::from_millis(30), move || {
                        if let Some(inner) = weak.upgrade() {
                            inner.scroll_to(row, tries - 1);
                        }
                    });
                }
                return;
            };
            let adj = inner.scroller.vadjustment();
            let top = f64::from(b.y());
            let bottom = f64::from(b.y() + b.height());
            // Room above for the group's heading.
            let lead = 40.0;
            if top - lead < adj.value() {
                adj.set_value((top - lead).max(0.0));
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        });
    }

    /// The filter or the search changed.
    fn filter_changed(self: &Rc<Self>) {
        self.list.invalidate_filter();
        self.list.invalidate_headers();
        let selected = self.state.borrow().selected.clone();
        if !selected.is_some_and(|n| self.select(&n)) {
            self.select_first();
        }
    }

    /// Draws the sample in the selected theme's colours.
    fn show_sample(&self) {
        let Some(name) = self.state.borrow().selected.clone() else {
            return;
        };
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let colors = app.instance.borrow().process_state().theme_colors(&name);
        let info = self.theme(&name);
        match colors {
            Ok(c) => {
                let colors = SampleColors::from_colors(&c);
                self.css.load_from_string(&sample_css(&colors));
                let light = info.as_ref().map_or_else(|| colors.light(), |t| t.light);
                *self.hard_to_read.borrow_mut() = (colors.hard_to_read(), light);
                *self.sample_colors.borrow_mut() = Some(colors);
                self.draw_sample();
            }
            Err(_) => {
                *self.sample_colors.borrow_mut() = None;
                self.hard_to_read.borrow_mut().0.clear();
                self.sample_text.set_text("This theme could not be read.");
            }
        }
        self.show_hard_to_read();
        self.name
            .set_text(info.as_ref().map_or(name.as_str(), |t| t.title.as_str()));
        let credit = info.as_ref().and_then(credit);
        self.credit.set_text(credit.as_deref().unwrap_or(""));
        self.credit.set_visible(credit.is_some());
    }

    /// The minimum contrast the sample is drawn with: the slider's value,
    /// which is the setting's until the slider moves.
    fn sample_contrast(&self) -> f32 {
        self.contrast
            .as_ref()
            .map_or(DEFAULT_MINIMUM_CONTRAST, |c| {
                contrast_step(c.control.value()) as f32
            })
    }

    /// Shows or hides the line about colours that are hard to read, for
    /// the colours last read and the contrast slider's value.
    fn show_hard_to_read(&self) {
        let note = {
            let hard = self.hard_to_read.borrow();
            hard_to_read_note(&hard.0, hard.1, f64::from(self.sample_contrast()))
        };
        self.hard_note.set_text(note.as_deref().unwrap_or(""));
        self.hard_note.set_visible(note.is_some());
    }

    /// Draws the sample text in the colours last read, with the contrast
    /// slider's value.
    fn draw_sample(&self) {
        if let Some(colors) = self.sample_colors.borrow().as_ref() {
            self.sample_text
                .set_markup(&sample_markup(colors, self.sample_contrast()));
        }
    }

    /// Reads the configuration in force: the theme setting, the system's
    /// mode, the terminal font and the window rows.
    fn refresh(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let config = app.config_in_force().unwrap_or_default();
        let prefers_dark = app
            .instance
            .borrow()
            .process_state()
            .config()
            .sources()
            .and_then(|s| s.prefers_dark);
        {
            let mut st = self.state.borrow_mut();
            let mut setting = config.theme.clone();
            // A reload takes a moment after a save: until it shows what
            // this window wrote, the written value stands.
            let pending = st
                .written
                .as_ref()
                .filter(|(want, at)| *want != setting && at.elapsed() < Duration::from_secs(3))
                .map(|(want, _)| want.clone());
            match pending {
                Some(want) => setting = want,
                None => st.written = None,
            }
            st.setting = setting;
            st.prefers_dark = prefers_dark;
        }
        let mut font = pango::FontDescription::new();
        font.set_family(&sample_font_family(&config.font.family));
        font.set_size((config.font.size.clamp(4.0, 200.0) * pango::SCALE as f32).round() as i32);
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFontDesc::new(&font));
        self.sample_text.set_attributes(Some(&attrs));
        self.update_marks();
        self.update_follow();
        let model = app.instance.borrow().settings_model();
        self.filling.set(true);
        if let (Some(s), Some(r)) = (&self.style, model.row("window.style")) {
            let current = match &r.current {
                Some(Value::String(v)) => Some(v.as_str()),
                _ => None,
            };
            if let Some(i) = s.values.iter().position(|v| Some(v.as_str()) == current) {
                s.control.set_selected(i as u32);
            }
            s.control.set_sensitive(editable(r));
            s.note.set_text(note_for(r).unwrap_or(""));
            s.note.set_visible(note_for(r).is_some());
        }
        if let (Some(o), Some(r)) = (&self.opacity, model.row("window.opacity")) {
            let glass = model
                .row("window.style")
                .is_some_and(|s| matches!(&s.current, Some(Value::String(v)) if v == "glass"));
            let (percent, highest) = opacity_shown(r.current.as_ref(), glass);
            o.control.set_range(OPACITY_RANGE.0, highest);
            o.control.set_value(percent);
            o.value.set_text(&format!("{percent:.0}%"));
            o.control.set_sensitive(editable(r));
            o.note.set_text(note_for(r).unwrap_or(""));
            o.note.set_visible(note_for(r).is_some());
        }
        if let (Some(c), Some(r)) = (&self.contrast, model.row("colors.minimum_contrast")) {
            let value = contrast_shown(r.current.as_ref());
            c.control.set_value(value);
            c.value.set_text(&contrast_label(value));
            c.control.set_sensitive(editable(r));
            c.note.set_text(note_for(r).unwrap_or(""));
            c.note.set_visible(note_for(r).is_some());
        }
        self.filling.set(false);
    }

    fn refresh_later(self: &Rc<Self>) {
        if self.refresh_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_pending.set(false);
                inner.refresh();
            }
        });
    }

    /// Reads the configuration again once the reload after a save has
    /// had time to arrive.
    fn refresh_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(700), move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_later();
            }
        });
    }

    /// The check mark on the row of the theme in use.
    fn update_marks(&self) {
        let name = {
            let st = self.state.borrow();
            in_use(&st.setting, st.prefers_dark).to_owned()
        };
        for r in self.rows.borrow().iter() {
            r.check
                .set_text(if r.name == name { "\u{2713}" } else { "" });
        }
    }

    /// The switch, the single button and the two cards.
    fn update_follow(&self) {
        let setting = self.state.borrow().setting.clone();
        let pair = match &setting {
            ThemeSetting::FollowSystem { dark, light } => Some((dark.clone(), light.clone())),
            ThemeSetting::Name(_) => None,
        };
        self.filling.set(true);
        self.follow.set_active(pair.is_some());
        self.filling.set(false);
        self.use_single.set_visible(pair.is_none());
        self.cards.set_visible(pair.is_some());
        if let Some((dark, light)) = pair {
            for (card, name) in [(&self.dark, dark), (&self.light, light)] {
                let info = self.theme(&name);
                card.title
                    .set_text(info.as_ref().map_or(name.as_str(), |t| t.title.as_str()));
                let strip = info
                    .as_ref()
                    .and_then(|t| strip_paintable(&swatches(&t.preview)));
                card.strip.set_paintable(strip.as_ref());
            }
        }
    }

    /// Writes edits to the user file, as the settings window does.
    fn write(&self, edits: Vec<Edit>) -> bool {
        let Some(app) = self.app.upgrade() else {
            return false;
        };
        if app.instance.borrow().user_config_path().is_none() {
            self.status
                .set_text("The location of your config file is not known.");
            return false;
        }
        // The core reads the file with its stamp, writes it losslessly and
        // retries once when another writer saved in between; a saved
        // `theme` replaces the session's (palette) choice.
        let result = app.instance.borrow_mut().apply_setting(&edits);
        match result {
            Ok(()) => {
                self.status.set_text("");
                true
            }
            Err(e) => {
                self.status.set_text(&format!("Not saved: {e}"));
                false
            }
        }
    }

    /// Saves a theme setting and shows it as saved.
    fn save(self: &Rc<Self>, setting: ThemeSetting) {
        if self.write(vec![edit_setting(&setting)]) {
            let mut st = self.state.borrow_mut();
            st.setting = setting.clone();
            st.written = Some((setting, Instant::now()));
        }
        self.update_marks();
        self.update_follow();
        self.refresh_soon();
    }

    /// A button: the selected theme as the single theme, or for one mode
    /// of the pair.
    fn use_for(self: &Rc<Self>, mode: Option<Mode>) {
        let (selected, setting) = {
            let st = self.state.borrow();
            (st.selected.clone(), st.setting.clone())
        };
        let Some(name) = selected else {
            return;
        };
        let setting = match (mode, &setting) {
            (Some(mode), ThemeSetting::FollowSystem { dark, light }) => {
                let (dark, light) = assign((dark, light), mode, &name);
                ThemeSetting::FollowSystem { dark, light }
            }
            _ => ThemeSetting::Name(name),
        };
        self.save(setting);
    }

    /// Enter or a double click: the single button, or the button of the
    /// selected theme's own mode.
    fn use_selected(self: &Rc<Self>) {
        let (follows, light) = {
            let st = self.state.borrow();
            let light = st.selected.as_ref().is_some_and(|n| {
                st.themes
                    .as_ref()
                    .is_some_and(|l| l.iter().any(|t| &t.name == n && t.light))
            });
            (
                matches!(st.setting, ThemeSetting::FollowSystem { .. }),
                light,
            )
        };
        let mode = follows.then_some(if light { Mode::Light } else { Mode::Dark });
        self.use_for(mode);
    }

    /// The switch was flipped by hand. On: the theme in use stays on its
    /// own side and gets a partner for the other. Off: the theme shown
    /// becomes the single theme.
    fn follow_switched(self: &Rc<Self>, on: bool) {
        let setting = {
            let st = self.state.borrow();
            let now = in_use(&st.setting, st.prefers_dark).to_owned();
            if on {
                let themes = st.themes.as_ref().map_or(&[][..], |l| l.as_slice());
                let (dark, light) = follow_pair(themes, &now);
                ThemeSetting::FollowSystem { dark, light }
            } else {
                ThemeSetting::Name(st.selected.clone().unwrap_or(now))
            }
        };
        self.save(setting);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The width of the sample in cells: no line is longer.
    const SAMPLE_COLUMNS: usize = 60;

    fn rgb(n: u8) -> Rgb {
        Rgb(n, n, n)
    }

    fn preview() -> ThemePreview {
        let mut palette = [rgb(0); 16];
        for (i, p) in palette.iter_mut().enumerate() {
            *p = rgb(100 + i as u8);
        }
        ThemePreview {
            foreground: rgb(1),
            background: rgb(2),
            cursor: rgb(3),
            accent: rgb(4),
            selection_background: rgb(5),
            palette,
        }
    }

    fn theme(name: &str, title: &str, family: Option<&str>, light: bool) -> ThemeInfo {
        ThemeInfo {
            name: name.to_owned(),
            title: title.to_owned(),
            family: family.map(str::to_owned),
            light,
            user: false,
            author: family.map(|f| format!("{f} authors")),
            license: family.map(|_| "MIT".to_owned()),
            preview: preview(),
        }
    }

    fn list() -> Vec<ThemeInfo> {
        let mut mine = theme("kelp", "Kelp", None, true);
        mine.user = true;
        vec![
            theme("crab-crimson", "Crab Crimson", None, false),
            theme("sand-dollar", "Sand Dollar", None, true),
            theme(
                "catppuccin-frappe",
                "Catppuccin Frappé",
                Some("Catppuccin"),
                false,
            ),
            theme(
                "catppuccin-latte",
                "Catppuccin Latte",
                Some("Catppuccin"),
                true,
            ),
            theme(
                "catppuccin-macchiato",
                "Catppuccin Macchiato",
                Some("Catppuccin"),
                false,
            ),
            theme(
                "catppuccin-mocha",
                "Catppuccin Mocha",
                Some("Catppuccin"),
                false,
            ),
            theme("dracula", "Dracula", Some("Dracula"), false),
            mine,
            theme("tokyo-night", "Tokyo Night", Some("Tokyo Night"), false),
            theme(
                "tokyo-night-day",
                "Tokyo Night Day",
                Some("Tokyo Night"),
                true,
            ),
            theme(
                "tokyo-night-storm",
                "Tokyo Night Storm",
                Some("Tokyo Night"),
                false,
            ),
        ]
    }

    fn h(s: &str) -> Entry {
        Entry::Heading(s.to_owned())
    }

    fn t(s: &str) -> Entry {
        Entry::Theme(s.to_owned())
    }

    #[test]
    fn groups_ours_first_then_families_then_the_users() {
        let got = entries(&list(), Filter::All, "");
        assert_eq!(
            got,
            vec![
                h(crabitty_brand::PRODUCT_NAME),
                t("crab-crimson"),
                t("sand-dollar"),
                h("Catppuccin"),
                t("catppuccin-frappe"),
                t("catppuccin-latte"),
                t("catppuccin-macchiato"),
                t("catppuccin-mocha"),
                h("Dracula"),
                t("dracula"),
                h("Tokyo Night"),
                t("tokyo-night"),
                t("tokyo-night-day"),
                t("tokyo-night-storm"),
                h("Your themes"),
                t("kelp"),
            ]
        );
    }

    #[test]
    fn filter_keeps_one_variant_and_drops_empty_groups() {
        let got = entries(&list(), Filter::Light, "");
        assert_eq!(
            got,
            vec![
                h(crabitty_brand::PRODUCT_NAME),
                t("sand-dollar"),
                h("Catppuccin"),
                t("catppuccin-latte"),
                h("Tokyo Night"),
                t("tokyo-night-day"),
                h("Your themes"),
                t("kelp"),
            ]
        );
        let dark = entries(&list(), Filter::Dark, "");
        assert!(dark.contains(&t("dracula")));
        assert!(!dark.contains(&t("catppuccin-latte")));
        assert!(!dark.contains(&h("Your themes")));
    }

    #[test]
    fn search_matches_title_name_and_family_in_any_case() {
        let names = |q: &str, f: Filter| entries(&list(), f, q);
        assert_eq!(
            names("TOKYO", Filter::All),
            vec![
                h("Tokyo Night"),
                t("tokyo-night"),
                t("tokyo-night-day"),
                t("tokyo-night-storm"),
            ]
        );
        // Every word must match; the filter still applies.
        assert_eq!(
            names("tokyo st", Filter::All),
            vec![h("Tokyo Night"), t("tokyo-night-storm")]
        );
        assert_eq!(
            names("tokyo", Filter::Light),
            vec![h("Tokyo Night"), t("tokyo-night-day")]
        );
        // The name finds a title written with an accent.
        assert_eq!(
            names("frappe", Filter::All),
            vec![h("Catppuccin"), t("catppuccin-frappe")]
        );
        assert_eq!(names("no such theme", Filter::All), Vec::new());
        assert_eq!(names("   ", Filter::All).len(), 16);
    }

    #[test]
    fn arrows_step_through_the_shown_themes_only() {
        let shown = entries(&list(), Filter::All, "tokyo");
        let s = |sel: Option<&str>, d: i32| step(&shown, sel, d);
        assert_eq!(
            s(Some("tokyo-night"), 1).as_deref(),
            Some("tokyo-night-day")
        );
        assert_eq!(s(Some("tokyo-night"), -1).as_deref(), Some("tokyo-night"));
        assert_eq!(
            s(Some("tokyo-night-storm"), 1).as_deref(),
            Some("tokyo-night-storm")
        );
        // A selection the list no longer shows: start at the top.
        assert_eq!(s(Some("dracula"), 1).as_deref(), Some("tokyo-night"));
        assert_eq!(s(None, -1).as_deref(), Some("tokyo-night"));
        assert_eq!(step(&[], None, 1), None);
        assert_eq!(step(&[h("Empty")], None, 1), None);
    }

    #[test]
    fn theme_in_use_follows_the_systems_mode() {
        let single = ThemeSetting::Name("dracula".into());
        assert_eq!(in_use(&single, Some(false)), "dracula");
        let pair = ThemeSetting::FollowSystem {
            dark: "tokyo-night".into(),
            light: "tokyo-night-day".into(),
        };
        assert_eq!(in_use(&pair, Some(true)), "tokyo-night");
        assert_eq!(in_use(&pair, Some(false)), "tokyo-night-day");
        // Unknown counts as dark.
        assert_eq!(in_use(&pair, None), "tokyo-night");
    }

    #[test]
    fn partner_is_the_familys_other_variant_or_our_default() {
        let l = list();
        assert_eq!(partner(&l, "tokyo-night-storm"), "tokyo-night-day");
        assert_eq!(partner(&l, "tokyo-night-day"), "tokyo-night");
        // Three dark variants: the family's main one.
        assert_eq!(partner(&l, "catppuccin-latte"), "catppuccin-mocha");
        assert_eq!(partner(&l, "catppuccin-frappe"), "catppuccin-latte");
        // A family without the other variant, and our own themes.
        assert_eq!(partner(&l, "dracula"), DEFAULT_LIGHT_THEME);
        assert_eq!(partner(&l, "crab-crimson"), DEFAULT_LIGHT_THEME);
        assert_eq!(partner(&l, "sand-dollar"), DEFAULT_THEME);
        assert_eq!(partner(&l, "kelp"), DEFAULT_THEME);
        // A theme the list does not have counts as dark.
        assert_eq!(partner(&l, "gone"), DEFAULT_LIGHT_THEME);
        assert_eq!(partner(&[], "crab-crimson"), DEFAULT_LIGHT_THEME);
    }

    #[test]
    fn switch_starts_from_the_theme_in_use_on_its_own_side() {
        let l = list();
        assert_eq!(
            follow_pair(&l, "tokyo-night-storm"),
            ("tokyo-night-storm".to_owned(), "tokyo-night-day".to_owned())
        );
        assert_eq!(
            follow_pair(&l, "catppuccin-latte"),
            ("catppuccin-mocha".to_owned(), "catppuccin-latte".to_owned())
        );
        assert_eq!(
            follow_pair(&l, "crab-crimson"),
            ("crab-crimson".to_owned(), "sand-dollar".to_owned())
        );
        assert_eq!(
            follow_pair(&l, "sand-dollar"),
            ("crab-crimson".to_owned(), "sand-dollar".to_owned())
        );
    }

    #[test]
    fn our_default_themes_exist_with_the_right_variant() {
        // The partner defaults name bundled themes of ours.
        assert_eq!(DEFAULT_THEME, "crab-crimson");
        let l = list();
        assert!(l.iter().any(|t| t.name == DEFAULT_THEME && !t.light));
        assert!(l.iter().any(|t| t.name == DEFAULT_LIGHT_THEME && t.light));
    }

    #[test]
    fn buttons_write_a_name_a_pair_and_a_name_again() {
        // "Use this theme".
        assert_eq!(
            edit_single("dracula"),
            Edit::set("theme", Value::String("dracula".into()))
        );
        assert_eq!(
            edit_setting(&ThemeSetting::Name("dracula".into())),
            edit_single("dracula")
        );
        // The switch on, then "Use for light mode" with another theme.
        let (dark, light) = follow_pair(&list(), "dracula");
        let on = edit_pair(&dark, &light);
        let mut table = Table::new();
        table.insert("dark".into(), Value::String("dracula".into()));
        table.insert("light".into(), Value::String("sand-dollar".into()));
        assert_eq!(on, Edit::set("theme", Value::Table(table)));
        assert_eq!(on.path, vec!["theme".to_owned()]);
        let (dark, light) = assign((&dark, &light), Mode::Light, "catppuccin-latte");
        assert_eq!(
            (dark.as_str(), light.as_str()),
            ("dracula", "catppuccin-latte")
        );
        let (dark, light) = assign((&dark, &light), Mode::Dark, "tokyo-night");
        assert_eq!(
            (dark.as_str(), light.as_str()),
            ("tokyo-night", "catppuccin-latte")
        );
        let pair = ThemeSetting::FollowSystem { dark, light };
        let mut table = Table::new();
        table.insert("dark".into(), Value::String("tokyo-night".into()));
        table.insert("light".into(), Value::String("catppuccin-latte".into()));
        assert_eq!(edit_setting(&pair), Edit::set("theme", Value::Table(table)));
        // The switch off: a single name again.
        assert_eq!(
            edit_setting(&ThemeSetting::Name("tokyo-night".into())),
            Edit::set("theme", Value::String("tokyo-night".into()))
        );
    }

    #[test]
    fn opacity_is_written_as_a_fraction_within_the_sliders_range() {
        assert_eq!(
            edit_opacity(85.0),
            Edit::set("window.opacity", Value::Float(0.85))
        );
        assert_eq!(
            edit_opacity(100.0),
            Edit::set("window.opacity", Value::Float(1.0))
        );
        assert_eq!(
            edit_opacity(12.0),
            Edit::set("window.opacity", Value::Float(0.3))
        );
        assert_eq!(opacity_percent(Some(&Value::Float(0.85))), 85.0);
        assert_eq!(opacity_percent(Some(&Value::Float(0.05))), 30.0);
        assert_eq!(opacity_percent(Some(&Value::Integer(1))), 100.0);
        assert_eq!(opacity_percent(None), 100.0);
        // Solid: the setting as it is. Glass: what the window really has,
        // and never fully opaque.
        assert_eq!(opacity_shown(None, false), (100.0, 100.0));
        assert_eq!(
            opacity_shown(Some(&Value::Float(0.6)), false),
            (60.0, 100.0)
        );
        let glass = (f64::from(crabitty_core::apply::GLASS_OPACITY) * 100.0).round();
        assert_eq!(opacity_shown(None, true), (glass, GLASS_OPACITY_MAX));
        assert_eq!(
            opacity_shown(Some(&Value::Float(1.0)), true),
            (glass, GLASS_OPACITY_MAX)
        );
        assert_eq!(
            opacity_shown(Some(&Value::Float(0.85)), true),
            (85.0, GLASS_OPACITY_MAX)
        );
        assert_eq!(
            opacity_shown(Some(&Value::Float(0.99)), true),
            (GLASS_OPACITY_MAX, GLASS_OPACITY_MAX)
        );
    }

    #[test]
    fn contrast_is_written_in_half_steps_within_the_sliders_range() {
        assert_eq!(
            edit_contrast(4.5),
            Edit::set("colors.minimum_contrast", Value::Float(4.5))
        );
        // A drag stops anywhere: the nearest half step is saved.
        assert_eq!(
            edit_contrast(3.3),
            Edit::set("colors.minimum_contrast", Value::Float(3.5))
        );
        assert_eq!(
            edit_contrast(0.2),
            Edit::set("colors.minimum_contrast", Value::Float(1.0))
        );
        assert_eq!(
            edit_contrast(12.0),
            Edit::set("colors.minimum_contrast", Value::Float(7.0))
        );
        assert_eq!(
            edit_contrast(f64::NAN),
            Edit::set("colors.minimum_contrast", Value::Float(1.0))
        );
        // What the slider shows: the setting, the default when it is not
        // set, and its own highest value for a setting beyond it.
        assert_eq!(contrast_shown(Some(&Value::Float(4.5))), 4.5);
        assert_eq!(contrast_shown(Some(&Value::Integer(2))), 2.0);
        assert_eq!(contrast_shown(Some(&Value::Float(21.0))), 7.0);
        assert_eq!(contrast_shown(Some(&Value::Float(3.2))), 3.0);
        assert_eq!(contrast_shown(None), 3.0);
        assert_eq!(contrast_label(1.0), "Off");
        assert_eq!(contrast_label(3.0), "3");
        assert_eq!(contrast_label(4.5), "4.5");
        assert_eq!(contrast_label(7.0), "7");
    }

    #[test]
    fn sample_text_follows_the_minimum_contrast() {
        let dark = SampleColors::from_colors(&colors());
        // On a dark theme the line is dark blue, as a program would ask.
        assert_eq!(dark.of(Role::Close), (CLOSE_ON_DARK, None));
        assert_eq!(dark.drawn(Role::Close, 1.0), (CLOSE_ON_DARK, None));
        let ratio = |c: &SampleColors, minimum: f32| {
            let (fg, _) = c.drawn(Role::Close, minimum);
            contrast_ratio(vt(fg), vt(c.background))
        };
        assert!(ratio(&dark, 1.0) < 1.5);
        for minimum in [3.0, 4.5, 7.0] {
            assert!(ratio(&dark, minimum) >= f64::from(minimum), "{minimum}");
        }
        // On a light theme it is a pale colour, and is darkened.
        let v = |n: u8| crabitty_config::ColorValue::new(n, n, n);
        let light = SampleColors::from_colors(&Colors {
            foreground: v(20),
            background: v(250),
            ..colors()
        });
        assert_eq!(light.of(Role::Close), (CLOSE_ON_LIGHT, None));
        assert!(ratio(&light, 1.0) < 1.5);
        assert!(ratio(&light, 3.0) >= 3.0);
        // Every other text of the sample is drawn as the terminal draws
        // it: kept as it is where it reads, corrected against what is
        // behind it where it does not.
        assert_eq!(dark.drawn(Role::Text, 3.0), dark.of(Role::Text));
        assert_eq!(dark.drawn(Role::Selected, 3.0), dark.of(Role::Selected));
        let (fg, bg) = dark.drawn(Role::Selected, 7.0);
        assert_eq!(bg, Some(dark.selection_bg));
        assert!(contrast_ratio(vt(fg), vt(dark.selection_bg)) >= 7.0);
        // The cursor and the colour blocks are never changed.
        for role in [Role::Cursor, Role::Block(0), Role::Block(9)] {
            assert_eq!(dark.drawn(role, 21.0), dark.of(role), "{role:?}");
        }
        // The markup carries the corrected colour.
        let line = |m: &str| {
            m.lines()
                .find(|l| l.contains(SAMPLE_CLOSE))
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            line(&sample_markup(&dark, 1.0)),
            format!("<span foreground=\"#000087\">{SAMPLE_CLOSE}</span>")
        );
        let corrected = line(&sample_markup(&dark, 3.0));
        assert_ne!(corrected, line(&sample_markup(&dark, 1.0)));
        assert_ne!(corrected, line(&sample_markup(&dark, 7.0)));
    }

    #[test]
    fn hard_to_read_line_names_the_colours_and_follows_the_slider() {
        const SOME: &str = "Some colours of this theme are hard to read on its background: ";
        const ONE: &str = "One colour of this theme is hard to read on its background: ";
        let note = |hard: &[Option<usize>], light, minimum| {
            hard_to_read_note(hard, light, minimum).unwrap_or_default()
        };
        // Every colour reads well: no line.
        assert_eq!(hard_to_read_note(&[], false, 3.0), None);
        assert_eq!(hard_to_read_note(&[], true, 1.0), None);
        let blues = [Some(4), Some(12)];
        assert_eq!(
            note(&blues, false, 3.0),
            format!("{SOME}blue, bright blue. They are drawn lighter.")
        );
        assert_eq!(
            note(&blues, true, 3.0),
            format!("{SOME}blue, bright blue. They are drawn darker.")
        );
        // With the minimum contrast off, the colours are drawn as they are.
        assert_eq!(
            note(&blues, false, 1.0),
            format!("{SOME}blue, bright blue.")
        );
        assert_eq!(note(&blues, true, 1.2), format!("{SOME}blue, bright blue."));
        assert_eq!(
            note(&blues, true, 1.5),
            format!("{SOME}blue, bright blue. They are drawn darker.")
        );
        // The text colour first, then the palette in its order.
        let all: Vec<Option<usize>> = std::iter::once(None)
            .chain((1..=6).chain(9..=14).map(Some))
            .collect();
        assert_eq!(
            note(&all, false, 1.0),
            format!(
                "{SOME}text, red, green, yellow, blue, magenta, cyan, bright red, bright green, \
                 bright yellow, bright blue, bright magenta, bright cyan."
            )
        );
        // One colour is not "some".
        assert_eq!(
            note(&[Some(1)], false, 3.0),
            format!("{ONE}red. It is drawn lighter.")
        );
        assert_eq!(
            note(&[None], true, 4.5),
            format!("{ONE}text. It is drawn darker.")
        );
        assert_eq!(note(&[Some(10)], true, 1.0), format!("{ONE}bright green."));
        // A number that is no colour of the sixteen is not named.
        assert_eq!(hard_to_read_note(&[Some(16)], false, 3.0), None);
        for text in [note(&all, true, 3.0), note(&[Some(1)], false, 3.0)] {
            assert!(!text.contains(['!', ';', '_', '(']), "{text}");
        }
    }

    #[test]
    fn bundled_themes_with_colours_that_are_hard_to_read() {
        // Every bundled theme as the chooser reads it, with no config
        // file: the ones that get the line, and the colours it names.
        let mut got = Vec::new();
        for t in crabitty_config::Sources::default().list_themes() {
            let setting = ThemeSetting::Name(t.name.clone());
            let colors = crabitty_config::theme_colors(None, &setting).unwrap();
            let sample = SampleColors::from_colors(&colors);
            let names: Vec<String> = sample
                .hard_to_read()
                .into_iter()
                .filter_map(colour_name)
                .collect();
            if !names.is_empty() {
                got.push((t.name, names.join(", "), sample.light()));
            }
        }
        let got: Vec<(&str, &str, bool)> = got
            .iter()
            .map(|(name, names, light)| (name.as_str(), names.as_str(), *light))
            .collect();
        assert_eq!(
            got,
            [
                ("classic", "blue", false),
                (
                    "ayu-light",
                    "red, green, yellow, blue, cyan, bright red, bright green, bright yellow, \
                     bright blue, bright cyan",
                    true
                ),
                (
                    "catppuccin-latte",
                    "green, yellow, magenta, bright green, bright yellow, bright magenta, \
                     bright cyan",
                    true
                ),
                (
                    "everforest-light",
                    "green, yellow, magenta, cyan, bright green, bright yellow, bright magenta, \
                     bright cyan",
                    true
                ),
                ("gruvbox-dark", "red", false),
                ("gruvbox-light", "green, yellow, cyan", true),
                (
                    "rose-pine-dawn",
                    "yellow, cyan, bright yellow, bright cyan",
                    true
                ),
                ("solarized-dark", "bright green", false),
                (
                    "solarized-light",
                    "text, green, yellow, cyan, bright blue, bright cyan",
                    true
                ),
                (
                    "tokyo-night-day",
                    "bright red, bright blue, bright magenta",
                    true
                ),
            ],
            "{got:#?}"
        );
    }

    #[test]
    fn swatches_are_background_text_accent_and_three_other_colours() {
        let p = preview();
        assert_eq!(
            swatches(&p),
            [rgb(2), rgb(1), rgb(4), rgb(102), rgb(104), rgb(103)]
        );
        // A palette colour equal to the accent is not shown twice.
        let mut q = preview();
        q.accent = q.palette[4];
        assert_eq!(
            swatches(&q),
            [rgb(2), rgb(1), rgb(104), rgb(102), rgb(103), rgb(105)]
        );
    }

    #[test]
    fn credit_names_the_author_and_licence_of_other_projects_themes() {
        let l = list();
        let by = |n: &str| credit(l.iter().find(|t| t.name == n).unwrap());
        assert_eq!(by("crab-crimson"), None);
        assert_eq!(
            by("dracula").as_deref(),
            Some("by Dracula authors, MIT licence")
        );
        let mut apache = theme("x", "X", Some("X"), false);
        apache.license = Some("Apache-2.0".into());
        assert_eq!(
            credit(&apache).as_deref(),
            Some("by X authors, Apache License 2.0")
        );
        apache.author = None;
        assert_eq!(credit(&apache).as_deref(), Some("Apache License 2.0"));
        // A user theme without either says nothing.
        assert_eq!(by("kelp"), None);
    }

    #[test]
    fn settings_row_text_uses_titles() {
        let l = list();
        assert_eq!(
            setting_text(&l, &ThemeSetting::Name("tokyo-night".into())),
            "Tokyo Night"
        );
        assert_eq!(
            setting_text(
                &l,
                &ThemeSetting::FollowSystem {
                    dark: "dracula".into(),
                    light: "sand-dollar".into()
                }
            ),
            "Dark: Dracula, light: Sand Dollar"
        );
        // No list yet, or a theme it does not have: the name.
        assert_eq!(
            setting_text(&[], &ThemeSetting::Name("kelp".into())),
            "kelp"
        );
        let mut table = Table::new();
        table.insert("dark".into(), Value::String("dracula".into()));
        table.insert("light".into(), Value::String("sand-dollar".into()));
        assert_eq!(
            setting_of(Some(&Value::Table(table))),
            ThemeSetting::FollowSystem {
                dark: "dracula".into(),
                light: "sand-dollar".into()
            }
        );
        assert_eq!(
            setting_of(Some(&Value::String("kelp".into()))),
            ThemeSetting::Name("kelp".into())
        );
        assert_eq!(setting_of(None), ThemeSetting::Name(DEFAULT_THEME.into()));
    }

    fn colors() -> Colors {
        let v = |n: u8| crabitty_config::ColorValue::new(n, n, n);
        Colors {
            foreground: v(200),
            background: v(10),
            selection_background: v(60),
            palette: (0..16).map(|i| v(100 + i)).collect(),
            // The defaults are a whole theme: unset every optional part.
            cursor: None,
            cursor_text: None,
            selection_foreground: None,
            accent: None,
            divider: None,
            tab_bar_background: None,
            tab_active_background: None,
            tab_active_foreground: None,
            tab_inactive_foreground: None,
            search_match_background: None,
            search_match_foreground: None,
            search_current_background: None,
            search_current_foreground: None,
            ..Colors::default()
        }
    }

    #[test]
    fn sample_has_every_part_and_fits_its_width() {
        let lines = sample_lines();
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.iter().map(|s| s.text).collect())
            .collect();
        for line in &text {
            assert!(line.is_ascii(), "{line}");
            assert!(line.len() <= SAMPLE_COLUMNS, "{line}");
        }
        assert!(text[0].ends_with("$ ls"));
        assert!(text.iter().any(|l| l.ends_with("$ git diff --stat")));
        assert!(text.iter().any(|l| l.contains("error: ")));
        assert!(text.iter().any(|l| l.contains("warning: ")));
        let roles: Vec<Role> = lines.iter().flatten().map(|s| s.role).collect();
        for n in 0..16 {
            assert!(roles.contains(&Role::Block(n)), "block {n}");
        }
        for want in [
            Role::Selected,
            Role::Match,
            Role::CurrentMatch,
            Role::Cursor,
            Role::Ansi(1),
            Role::Ansi(2),
            Role::Ansi(3),
            Role::Ansi(4),
            Role::Ansi(6),
            Role::Close,
        ] {
            assert!(roles.contains(&want), "{want:?}");
        }
        assert!(text.iter().any(|l| l == SAMPLE_CLOSE));
        // Two rows of eight blocks, and the cursor ends the last line.
        let blocks = |l: &Vec<Span>| {
            l.iter()
                .filter(|s| matches!(s.role, Role::Block(_)))
                .count()
        };
        assert_eq!(lines.iter().filter(|l| blocks(l) == 8).count(), 2);
        assert_eq!(lines.last().unwrap().last().unwrap().role, Role::Cursor);
        // Added lines are green and removed lines red; the error is red
        // and the warning yellow.
        let role_of = |needle: &str| {
            lines
                .iter()
                .flatten()
                .find(|s| s.text == needle)
                .map(|s| s.role)
        };
        assert_eq!(role_of("+++++++"), Some(Role::Ansi(2)));
        assert_eq!(role_of("-----"), Some(Role::Ansi(1)));
        assert_eq!(role_of("error"), Some(Role::Ansi(1)));
        assert_eq!(role_of("warning"), Some(Role::Ansi(3)));
    }

    #[test]
    fn sample_parts_take_the_themes_colours() {
        let v = |n: u8| crabitty_config::ColorValue::new(n, n, n);
        let c = SampleColors::from_colors(&colors());
        assert_eq!(c.of(Role::Text), (rgb(200), None));
        assert_eq!(c.of(Role::Ansi(2)), (rgb(102), None));
        assert_eq!(c.of(Role::Block(15)), (rgb(115), Some(rgb(115))));
        // Unset: the selection and the matches keep the text's colour, the
        // cursor is the text colour on the background, the matches have
        // the terminal's default backgrounds.
        assert_eq!(c.of(Role::Selected), (rgb(200), Some(rgb(60))));
        assert_eq!(c.of(Role::Cursor), (rgb(10), Some(rgb(200))));
        let d = crabitty_core::render::HighlightColors::default();
        let (m, cur) = (d.search_match_bg, d.search_current_bg);
        assert_eq!(c.of(Role::Match), (rgb(200), Some(Rgb(m.r, m.g, m.b))));
        assert_eq!(
            c.of(Role::CurrentMatch),
            (rgb(200), Some(Rgb(cur.r, cur.g, cur.b)))
        );
        // The tab bar is derived as the window's is.
        let chrome = ChromeColors::from_config(&colors());
        assert_eq!(c.tab_bar, Rgb(chrome.bar[0], chrome.bar[1], chrome.bar[2]));
        assert_eq!(c.tab_active_bg, rgb(10));
        assert_eq!(c.tab_active_fg, rgb(200));
        // No accent set: red, as in the window.
        assert_eq!(c.accent, rgb(101));

        // Set: each part takes its own key.
        let set = Colors {
            cursor: Some(v(1)),
            cursor_text: Some(v(2)),
            selection_foreground: Some(v(3)),
            search_match_background: Some(v(4)),
            search_match_foreground: Some(v(5)),
            search_current_background: Some(v(6)),
            search_current_foreground: Some(v(7)),
            accent: Some(v(8)),
            tab_bar_background: Some(v(9)),
            tab_active_background: Some(v(11)),
            tab_active_foreground: Some(v(12)),
            tab_inactive_foreground: Some(v(13)),
            ..colors()
        };
        let c = SampleColors::from_colors(&set);
        assert_eq!(c.of(Role::Cursor), (rgb(2), Some(rgb(1))));
        assert_eq!(c.of(Role::Selected), (rgb(3), Some(rgb(60))));
        assert_eq!(c.of(Role::Match), (rgb(5), Some(rgb(4))));
        assert_eq!(c.of(Role::CurrentMatch), (rgb(7), Some(rgb(6))));
        assert_eq!(
            (
                c.accent,
                c.tab_bar,
                c.tab_active_bg,
                c.tab_active_fg,
                c.tab_inactive_fg
            ),
            (rgb(8), rgb(9), rgb(11), rgb(12), rgb(13))
        );

        // A short palette is completed with xterm's colours.
        let short = Colors {
            palette: vec![v(50)],
            ..colors()
        };
        let c = SampleColors::from_colors(&short);
        assert_eq!(c.palette[0], rgb(50));
        assert_eq!(c.palette[1], XTERM_16[1]);
        assert_eq!(c.palette[15], XTERM_16[15]);
    }

    #[test]
    fn markup_and_style_sheet_carry_the_colours() {
        let c = SampleColors::from_colors(&colors());
        let m = sample_markup(&c, 1.0);
        assert_eq!(m.lines().count(), sample_lines().len());
        assert!(m.contains("<span foreground=\"#666666\" weight=\"bold\">you@harbor</span>"));
        assert!(
            m.contains("<span foreground=\"#c8c8c8\" background=\"#3c3c3c\">selected text</span>")
        );
        assert!(m.contains("<span foreground=\"#0a0a0a\" background=\"#c8c8c8\"> </span>"));
        // Quotes in the sample are escaped.
        assert!(m.contains("&quot;count&quot;"));
        assert!(!m.contains("\"count\""));
        let css = sample_css(&c);
        assert!(css.contains(".theme-sample { background-color: #0a0a0a; color: #c8c8c8; }"));
        assert!(css.contains("box-shadow: inset 0 2px #656565;"));
        let mut out = String::new();
        escape("a<b>&\"c\"", &mut out);
        assert_eq!(out, "a&lt;b&gt;&amp;&quot;c&quot;");
    }

    #[test]
    fn sample_font_is_the_terminals_then_monospace() {
        assert_eq!(sample_font_family(&[]), "monospace");
        assert_eq!(
            sample_font_family(&["Fira Code".into(), " ".into(), "Hack".into()]),
            "Fira Code,Hack,monospace"
        );
    }

    #[test]
    fn user_visible_text_is_plain() {
        for text in [
            LOADING,
            NO_MATCH,
            USE_THIS,
            USE_DARK,
            USE_LIGHT,
            FOLLOW,
            USER_HEADING,
            OPACITY_HELP,
            CONTRAST_HELP,
            CONTRAST_OFF,
            SAMPLE_CLOSE,
        ] {
            assert!(!text.contains(['!', ';', '_']), "{text}");
            assert!(!text.to_lowercase().contains("please"), "{text}");
            assert!(
                text.chars().next().is_some_and(char::is_uppercase),
                "{text}"
            );
        }
        assert_eq!(Filter::EACH.map(Filter::label), ["All", "Dark", "Light"]);
        assert_eq!((caption(false), caption(true)), ("Dark", "Light"));
    }
}
