//! The theme chooser's model, shared by the shells that draw the chooser
//! with their own controls (GTK and macOS): the groups and order of the
//! themes, the filter and the search, the theme for the other mode, the
//! edits a button writes, the sliders' values, the sample terminal output
//! with its colours, the line about colours that are hard to read, the
//! swatches and the credit. Plain data; nothing here draws.

use crabitty_config::edit::{Edit, Table, Value};
use crabitty_config::model::{Colors, DEFAULT_MINIMUM_CONTRAST, DEFAULT_THEME, ThemeSetting};

use crate::chrome::ChromeColors;
use crate::instance::{ThemeInfo, ThemePreview, ThemeRgb as Rgb};
use crate::render::{contrast_ratio, ensure_contrast};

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
pub enum Filter {
    /// Every theme.
    All,
    /// Dark themes.
    Dark,
    /// Light themes.
    Light,
}

impl Filter {
    /// The three choices, in the order of their buttons.
    pub const EACH: [Filter; 3] = [Filter::All, Filter::Dark, Filter::Light];

    /// The button's label.
    pub fn label(self) -> &'static str {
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
pub enum Mode {
    /// Dark mode.
    Dark,
    /// Light mode.
    Light,
}

/// "Dark" or "Light", the caption of a row.
pub fn caption(light: bool) -> &'static str {
    if light { "Light" } else { "Dark" }
}

/// Whether a theme passes the filter and the search: every word of the
/// search is in the title, the name or the family, in any letter case.
pub fn matches(t: &ThemeInfo, filter: Filter, search: &str) -> bool {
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
pub fn heading(t: &ThemeInfo) -> String {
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
pub fn order(themes: &[ThemeInfo]) -> Vec<usize> {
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
pub enum Entry {
    /// A group heading.
    Heading(String),
    /// A theme, by name.
    Theme(String),
}

/// The list as shown: the themes that pass the filter and the search,
/// each group under its heading. A group without themes has no heading.
pub fn entries(themes: &[ThemeInfo], filter: Filter, search: &str) -> Vec<Entry> {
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
pub fn step(entries: &[Entry], selected: Option<&str>, delta: i32) -> Option<String> {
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
pub fn in_use(setting: &ThemeSetting, prefers_dark: Option<bool>) -> &str {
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
pub fn partner(themes: &[ThemeInfo], name: &str) -> String {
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
pub fn follow_pair(themes: &[ThemeInfo], name: &str) -> (String, String) {
    let other = partner(themes, name);
    if themes.iter().any(|t| t.name == name && t.light) {
        (other, name.to_owned())
    } else {
        (name.to_owned(), other)
    }
}

/// `pair` with `name` on the side of `mode`.
pub fn assign(pair: (&str, &str), mode: Mode, name: &str) -> (String, String) {
    match mode {
        Mode::Dark => (name.to_owned(), pair.1.to_owned()),
        Mode::Light => (pair.0.to_owned(), name.to_owned()),
    }
}

/// `theme = "name"`.
pub fn edit_single(name: &str) -> Edit {
    Edit::set("theme", Value::String(name.to_owned()))
}

/// `theme = { dark = "...", light = "..." }`.
pub fn edit_pair(dark: &str, light: &str) -> Edit {
    let mut t = Table::new();
    t.insert("dark".to_owned(), Value::String(dark.to_owned()));
    t.insert("light".to_owned(), Value::String(light.to_owned()));
    Edit::set("theme", Value::Table(t))
}

/// The edit that saves a theme setting.
pub fn edit_setting(setting: &ThemeSetting) -> Edit {
    match setting {
        ThemeSetting::Name(n) => edit_single(n),
        ThemeSetting::FollowSystem { dark, light } => edit_pair(dark, light),
    }
}

/// The lowest and highest background opacity of the slider, in percent.
pub const OPACITY_RANGE: (f64, f64) = (30.0, 100.0);

/// `window.opacity` for the slider's value in percent.
pub fn edit_opacity(percent: f64) -> Edit {
    let p = percent.round().clamp(OPACITY_RANGE.0, OPACITY_RANGE.1);
    Edit::set("window.opacity", Value::Float(p / 100.0))
}

/// The slider's highest value under glass, in percent: a glass window is
/// never fully opaque, and a setting of 1 means the glass default.
pub const GLASS_OPACITY_MAX: f64 = 95.0;

/// The help beside the slider: the settings model's text gives the range
/// as a fraction, which does not fit a slider in percent.
pub const OPACITY_HELP: &str =
    "How opaque the window's background is. Text and coloured areas stay opaque.";

/// The slider's value in percent for a `window.opacity` value.
pub fn opacity_percent(v: Option<&Value>) -> f64 {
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
pub fn opacity_shown(v: Option<&Value>, glass: bool) -> (f64, f64) {
    if !glass {
        return (opacity_percent(v), OPACITY_RANGE.1);
    }
    let f = match v {
        Some(Value::Float(f)) => *f as f32,
        Some(Value::Integer(i)) => *i as f32,
        _ => 1.0,
    };
    let percent = (f64::from(crate::apply::glass_opacity(f)) * 100.0).round();
    (
        percent.clamp(OPACITY_RANGE.0, GLASS_OPACITY_MAX),
        GLASS_OPACITY_MAX,
    )
}

/// The lowest and highest minimum contrast of the slider. The setting
/// itself goes up to 21; beyond 7 nearly all text is black or white.
pub const CONTRAST_RANGE: (f64, f64) = (1.0, 7.0);

/// The slider's step.
pub const CONTRAST_STEP: f64 = 0.5;

/// The help beside the slider: the settings model's text names the value
/// that switches it off, which the slider shows in words.
pub const CONTRAST_HELP: &str =
    "Lightens or darkens text that a program draws too close to its background.";

/// What the slider's value label says at its lowest value, where every
/// colour is drawn as the program asked.
pub const CONTRAST_OFF: &str = "Off";

/// A value on the slider: a multiple of its step within its range.
pub fn contrast_step(value: f64) -> f64 {
    if !value.is_finite() {
        return CONTRAST_RANGE.0;
    }
    ((value / CONTRAST_STEP).round() * CONTRAST_STEP).clamp(CONTRAST_RANGE.0, CONTRAST_RANGE.1)
}

/// `colors.minimum_contrast` for the slider's value.
pub fn edit_contrast(value: f64) -> Edit {
    Edit::set(
        "colors.minimum_contrast",
        Value::Float(contrast_step(value)),
    )
}

/// The slider's value for a `colors.minimum_contrast` value.
pub fn contrast_shown(v: Option<&Value>) -> f64 {
    contrast_step(match v {
        Some(Value::Float(f)) => *f,
        Some(Value::Integer(i)) => *i as f64,
        _ => f64::from(DEFAULT_MINIMUM_CONTRAST),
    })
}

/// The label beside the slider for its value: "Off", "3", "4.5".
pub fn contrast_label(value: f64) -> String {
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
pub fn hard_to_read_note(hard: &[Option<usize>], light: bool, minimum: f64) -> Option<String> {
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
pub fn swatches(p: &ThemePreview) -> [Rgb; 6] {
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
pub fn licence_text(id: &str) -> String {
    match id {
        "MIT" => "MIT licence".to_owned(),
        "Apache-2.0" => "Apache License 2.0".to_owned(),
        other => other.to_owned(),
    }
}

/// The credit under the sample: who made the theme and its licence, for
/// themes of other projects and user themes that say so.
pub fn credit(t: &ThemeInfo) -> Option<String> {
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
pub fn setting_text(themes: &[ThemeInfo], setting: &ThemeSetting) -> String {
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
pub fn setting_of(v: Option<&Value>) -> ThemeSetting {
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
pub enum Role {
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
pub struct Span {
    /// The text.
    pub text: &'static str,
    /// What it shows.
    pub role: Role,
    /// Bold.
    pub bold: bool,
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
pub const SAMPLE_TAB: &str = "~/projects/demo";
/// The title of the sample's other tab.
pub const SAMPLE_OTHER_TAB: &str = "notes";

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
pub const SAMPLE_CLOSE: &str = "Text close to the background colour";

/// Colour 18 of the 256-colour table, a dark blue: the sample's
/// [`Role::Close`] text on a dark background.
const CLOSE_ON_DARK: Rgb = Rgb(0x00, 0x00, 0x87);
/// Colour 230 of the 256-colour table, a pale yellow: the same on a
/// light background.
const CLOSE_ON_LIGHT: Rgb = Rgb(0xff, 0xff, 0xd7);

/// The sample: a prompt, a listing, a change summary, compiler messages,
/// the sixteen colours, a selection, search matches, text close to the
/// background and the cursor.
pub fn sample_lines() -> Vec<Vec<Span>> {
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
pub struct SampleColors {
    /// Terminal background.
    pub background: Rgb,
    /// Terminal text.
    pub foreground: Rgb,
    /// Cursor block.
    pub cursor: Rgb,
    /// Text under the cursor.
    pub cursor_text: Rgb,
    /// Selection background.
    pub selection_bg: Rgb,
    /// Selected text; `None` keeps the text's colour.
    pub selection_fg: Option<Rgb>,
    /// The sixteen colours.
    pub palette: [Rgb; 16],
    /// Search match background.
    pub match_bg: Rgb,
    /// Search match text; `None` keeps the text's colour.
    pub match_fg: Option<Rgb>,
    /// Current search match background.
    pub current_bg: Rgb,
    /// Current search match text; `None` keeps the text's colour.
    pub current_fg: Option<Rgb>,
    /// Tab bar background.
    pub tab_bar: Rgb,
    /// Selected tab background.
    pub tab_active_bg: Rgb,
    /// Selected tab text.
    pub tab_active_fg: Rgb,
    /// Other tabs' text.
    pub tab_inactive_fg: Rgb,
    /// The accent line on the selected tab.
    pub accent: Rgb,
}

impl SampleColors {
    /// The colours of a theme as the terminal resolves them.
    pub fn from_colors(c: &Colors) -> Self {
        let cv = |v: crabitty_config::ColorValue| Rgb(v.r, v.g, v.b);
        let chrome = ChromeColors::from_config(c);
        let ch = |v: [u8; 4]| Rgb(v[0], v[1], v[2]);
        let highlight = crate::render::HighlightColors::default();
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
    pub fn of(&self, role: Role) -> (Rgb, Option<Rgb>) {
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
    pub fn hard_to_read(&self) -> Vec<Option<usize>> {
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
    pub fn light(&self) -> bool {
        self.close() == CLOSE_ON_LIGHT
    }

    /// [`of`](Self::of) as the terminal draws it with `minimum` as the
    /// minimum contrast: text is kept that far from what is behind it.
    /// The cursor's own colours and the colour blocks stay as they are.
    pub fn drawn(&self, role: Role, minimum: f32) -> (Rgb, Option<Rgb>) {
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
fn vt(c: Rgb) -> crate::render::Rgb {
    crate::render::Rgb::new(c.0, c.1, c.2)
}

/// A colour as `#rrggbb`.
pub fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

/// The text in the list while the themes are being listed.
pub const LOADING: &str = "Loading themes";
/// The text in the list when no theme passes the filter and the search.
pub const NO_MATCH: &str = "No themes match your search";
/// The button that saves the selected theme.
pub const USE_THIS: &str = "Use this theme";
/// The button that saves the selected theme for dark mode.
pub const USE_DARK: &str = "Use for dark mode";
/// The button that saves the selected theme for light mode.
pub const USE_LIGHT: &str = "Use for light mode";
/// The switch's label.
pub const FOLLOW: &str = "Follow the system's dark and light mode";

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
        let glass = (f64::from(crate::apply::GLASS_OPACITY) * 100.0).round();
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
        assert_eq!(contrast_shown(None), 4.5);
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
        // The line close to the background is drawn in the corrected
        // colour (the shells' sample text takes `drawn`).
        let close = |minimum: f32| dark.drawn(Role::Close, minimum).0;
        assert_eq!(close(1.0), Rgb(0x00, 0x00, 0x87));
        assert_ne!(close(3.0), close(1.0));
        assert_ne!(close(3.0), close(7.0));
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
        let d = crate::render::HighlightColors::default();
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
