//! The command palette (`docs/specs/daily-driver.md` section 6.4).
//!
//! Renderer-drawn overlay over the focused window, keyboard first: typing
//! filters with [`fuzzy_score`](crate::action::fuzzy_score), Up/Down move,
//! Enter runs, Escape closes. Modes narrow the list; `open_palette:MODE`
//! opens one directly. The palette also hosts the one-line text prompts
//! Phase 3 needs (rename tab, search field input is the search bar's own).
//!
//! Lifecycle (the window drives it):
//!
//! 1. `open_palette[:mode]` runs: the window creates [`Palette::new`] and
//!    gives it its candidates with [`Palette::set_candidates`], usually
//!    `registry.palette_entries(mode, Some(&keymap), &tabs)` and the
//!    process's [`RecentActions`](crate::action::RecentActions).
//! 2. Key presses while open go to [`Palette::key`] (IME commits to
//!    [`Palette::insert_text`]); the outcome says whether to redraw, close,
//!    run an action (record it in the recent list) or apply prompt text.
//!    In [`PaletteMode::Themes`] the window previews
//!    [`Palette::selected_entry`] after every key and restores the previous
//!    theme on [`PaletteOutcome::Closed`].
//! 3. Each frame the window draws [`Palette::overlay`] into the overlay
//!    layer.
//!
//! Choices where the spec is silent (ours): Up/Down wrap around, PageUp /
//! PageDown move by a page and stop at the ends; the query is edited at its
//! end only (Backspace removes one character); Enter with no row does
//! nothing; queries are capped at [`MAX_PALETTE_QUERY`] bytes.

use crabitty_config::ActionRef;
use crabitty_render::{ChromeIcon, ChromeItem, ChromeText, RectKind, TextAlign};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
use crabitty_vt_core::unicode;

use crate::action::{Entry, rank};

/// Rows the palette shows at once (spec section 6.4).
pub const PALETTE_ROWS: usize = 12;

/// Longest palette query or prompt text, in bytes.
pub const MAX_PALETTE_QUERY: usize = 256;

/// The "plugin" of the core's own pick lists ([`Palette::core_pick`]):
/// not a valid plugin id, so no plugin can answer as it.
pub const CORE_PICK: &str = "core:pick";

/// What the palette lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PaletteMode {
    /// Every action and dynamic entry.
    #[default]
    Actions,
    /// Open tabs and panes of this window (switcher).
    Tabs,
    /// Profiles (new tab).
    Profiles,
    /// Themes (live preview while moving; Escape restores).
    Themes,
    /// Parked tasks of this window: restore here, in a split, in a tab,
    /// dismiss (background-tasks spec 5).
    Parked,
    /// The focused pane's shell jobs: foreground, background
    /// (background-tasks spec 7.2).
    Jobs,
    /// The local daemon's sessions, to attach in a new window
    /// (remote-sessions spec 10.1, "Sessions: attach…"); in a session
    /// window also detach, kill, follow and the size policy.
    Sessions,
    /// "Sessions on host…": an SSH alias, then that host's sessions.
    SessionHosts,
    /// "Sessions: new…": a name for a new session of the local daemon.
    SessionNew,
    /// The programs that control this window's session (session-control
    /// 4.4), with "Disconnect" where the window may manage the session.
    SessionPrograms,
}

impl PaletteMode {
    /// Parses the `open_palette` argument.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "actions" => Self::Actions,
            "tabs" => Self::Tabs,
            "profiles" => Self::Profiles,
            "themes" => Self::Themes,
            "parked" => Self::Parked,
            "jobs" => Self::Jobs,
            "sessions" => Self::Sessions,
            "session_hosts" => Self::SessionHosts,
            "session_new" => Self::SessionNew,
            "session_programs" => Self::SessionPrograms,
            _ => return None,
        })
    }
}

/// A one-line text prompt hosted by the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextPrompt {
    /// Rename the current tab.
    RenameTab,
    /// Rename the window, or the session a session window shows.
    WindowName {
        /// The window shows a session.
        session: bool,
    },
    /// An SSH alias whose sessions to list (remote-sessions spec 10.1).
    SessionHost,
    /// Another account of this machine whose shared sessions to list (an
    /// account name, or `#` and a uid; session sharing).
    SessionAccount,
    /// The name of a new session (empty: the daemon picks one), on `host`
    /// (`None`: the local daemon).
    SessionName {
        /// SSH alias.
        host: Option<String>,
        /// A paired daemon instead (supporter-services 15): its key id,
        /// the path and its name.
        paired: Option<(String, crate::launch::PairedVia, String)>,
    },
    /// An SSH prompt (remote-sessions spec 7.2): `label` is what `ssh`
    /// asks (untrusted, sanitised); a secret is not echoed.
    Askpass {
        /// Prompt id ([`crate::instance::AskpassPrompt::id`]).
        id: u64,
        /// What `ssh` asks.
        label: String,
        /// Not echoed.
        secret: bool,
    },
    /// A plugin's text prompt (`docs/specs/plugins.md` 6.6); the palette
    /// draws [`Palette::header`] (who asks) above it.
    Plugin {
        /// Plugin id.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// The plugin's label (sanitised).
        label: String,
        /// Not echoed: the field shows one bullet per character.
        secret: bool,
    },
}

impl TextPrompt {
    /// Label drawn before the text field.
    pub fn label(&self) -> &str {
        match self {
            Self::RenameTab => "Rename tab:",
            Self::WindowName { session: false } => "Rename window:",
            Self::WindowName { session: true } => "Rename session:",
            Self::SessionHost => "Sessions on host (SSH alias):",
            Self::SessionAccount if cfg!(windows) => {
                "Sessions of another account (its name, DOMAIN\\name, or its security identifier):"
            }
            Self::SessionAccount => "Sessions of another account (its name, or # and its number):",
            Self::SessionName { .. } => "New session name (empty: automatic):",
            Self::Askpass { label, .. } => label,
            Self::Plugin { label, .. } => label,
        }
    }
}

/// A plugin's pick prompt shown as the palette's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginPick {
    /// Plugin id.
    pub plugin: String,
    /// Prompt id.
    pub prompt: u64,
    /// Item ids, by candidate index.
    ids: Vec<String>,
}

/// What a key did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteOutcome {
    /// Still open; redraw.
    Open,
    /// Closed without running anything.
    Closed,
    /// Run this and close.
    Run(ActionRef),
    /// The text prompt was confirmed with this text.
    Text(TextPrompt, String),
    /// A plugin's pick prompt was answered with this item id.
    Picked {
        /// Plugin id.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Item id.
        id: String,
    },
}

/// Palette state of one window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Palette {
    /// Mode.
    pub mode: PaletteMode,
    /// The query typed so far.
    pub query: String,
    /// Index of the highlighted row.
    pub selected: usize,
    /// A text prompt instead of a list.
    pub prompt: Option<TextPrompt>,
    /// Host-drawn line above the query naming who asks (plugin prompts:
    /// the plugin's name and trust badge; plugins spec 6.6).
    pub header: Option<String>,
    /// The list is a plugin's pick prompt.
    pub pick: Option<PluginPick>,
    candidates: Vec<Entry>,
    recent: Vec<ActionRef>,
    rows: Vec<Entry>,
}

/// Cell metrics the overlays are laid out with (the window's primary face;
/// chrome text is drawn in it, spec section 4.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayMetrics {
    /// Cell width, physical pixels.
    pub cell_width: f32,
    /// Cell height, physical pixels.
    pub cell_height: f32,
    /// Scale factor (for borders).
    pub scale: f32,
}

impl OverlayMetrics {
    /// Width of `text` drawn as chrome text: the sum of its clusters' cell
    /// widths (control characters are not drawn).
    pub fn text_width(&self, text: &str) -> f32 {
        let cells: u32 = unicode::graphemes(text)
            .filter(|g| !g.chars().any(char::is_control))
            .map(|g| u32::from(unicode::cluster_width(g, false)))
            .sum();
        cells as f32 * self.cell_width
    }

    fn border(&self) -> f32 {
        self.scale.max(1.0).round()
    }

    fn pad(&self) -> f32 {
        (self.cell_height * 0.25).round()
    }
}

/// Colours of the palette and search bar, straight sRGB RGBA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayStyle {
    /// Panel background.
    pub background: [u8; 4],
    /// Text.
    pub foreground: [u8; 4],
    /// Secondary text (category, chord, count).
    pub dim: [u8; 4],
    /// Panel border.
    pub border: [u8; 4],
    /// Highlighted row and active toggles.
    pub selected_background: [u8; 4],
    /// Accent (caret, selection marker).
    pub accent: [u8; 4],
    /// Error text (invalid regular expression).
    pub error: [u8; 4],
    /// A light line just inside the top border, the edge of a pane of
    /// glass ([`OverlayStyle::glass`]); `None` draws none.
    pub edge: Option<[u8; 4]>,
}

fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 4] {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]), 255]
}

impl OverlayStyle {
    /// Derives the overlay colours from the terminal's default foreground
    /// and background and the accent colour (`colors.accent`).
    pub fn derive(foreground: [u8; 3], background: [u8; 3], accent: [u8; 3]) -> Self {
        Self {
            background: mix(background, foreground, 0.08),
            foreground: mix(foreground, foreground, 0.0),
            dim: mix(foreground, background, 0.45),
            border: mix(background, foreground, 0.25),
            selected_background: mix(background, accent, 0.35),
            accent: mix(accent, accent, 0.0),
            error: mix([0xe0, 0x5a, 0x5a], foreground, 0.1),
            edge: None,
        }
    }

    /// The overlay colours of a glass window: [`derive`](Self::derive)
    /// with a slightly see-through background, a translucent border and
    /// selection and a light top edge, at the alphas of
    /// [`crate::chrome::glass`]. Text keeps its opaque colours.
    pub fn glass(foreground: [u8; 3], background: [u8; 3], accent: [u8; 3]) -> Self {
        use crate::chrome::{glass, glass_edge, tint};
        let base = Self::derive(foreground, background, accent);
        let fg = base.foreground;
        let bg = mix(background, background, 0.0);
        Self {
            background: tint(base.background, glass::OVERLAY),
            border: tint(fg, glass::OVERLAY_BORDER),
            selected_background: tint(base.accent, glass::OVERLAY_SELECTED),
            edge: Some(tint(glass_edge(bg, fg), glass::OVERLAY_EDGE)),
            ..base
        }
    }
}

fn rect(rect: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect,
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn frame(r: [f32; 4], color: [u8; 4], border: f32) -> ChromeItem {
    ChromeItem::Rect {
        rect: r,
        color,
        kind: RectKind::Hollow,
        border,
    }
}

fn text(t: &str, r: [f32; 4], color: [u8; 4], align: TextAlign, bold: bool) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text: t.to_owned(),
        rect: r,
        color,
        align,
        bold,
    })
}

/// Text a key event types: its text when no Ctrl, Alt or Super is held,
/// without control characters.
pub(crate) fn typed_text(key: &KeyEvent) -> Option<String> {
    let held = Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0;
    if key.mods.0 & held != 0 || key.text.is_empty() {
        return None;
    }
    let t: String = key.text.chars().filter(|c| !c.is_control()).collect();
    (!t.is_empty()).then_some(t)
}

/// Appends `add` to `s` without exceeding `max` bytes (whole characters).
pub(crate) fn push_capped(s: &mut String, add: &str, max: usize) -> bool {
    let mut changed = false;
    for c in add.chars() {
        if s.len() + c.len_utf8() > max {
            break;
        }
        s.push(c);
        changed = true;
    }
    changed
}

/// Draws a text field: `value` then the pre-edit (underlined), then a caret.
pub(crate) fn field(
    out: &mut Vec<ChromeItem>,
    r: [f32; 4],
    value: &str,
    preedit: Option<&str>,
    color: [u8; 4],
    style: &OverlayStyle,
    m: &OverlayMetrics,
) {
    let pre = preedit.unwrap_or("");
    let mut shown = String::with_capacity(value.len() + pre.len());
    shown.push_str(value);
    shown.push_str(pre);
    // Keep the end of a long value visible.
    let max = r[2] - m.cell_width;
    let mut start = 0;
    while start < shown.len() && m.text_width(&shown[start..]) > max {
        start += shown[start..].chars().next().map_or(1, char::len_utf8);
    }
    let visible = &shown[start..];
    out.push(text(visible, r, color, TextAlign::Start, false));
    let b = m.border();
    if !pre.is_empty() {
        let pre_start = value.len().max(start) - start;
        let x0 = r[0] + m.text_width(&visible[..pre_start]);
        let w = m.text_width(&visible[pre_start..]);
        out.push(rect([x0, r[1] + r[3] - 2.0 * b, w, b], color));
    }
    let caret_x = (r[0] + m.text_width(visible)).min(r[0] + r[2] - b);
    let ch = m.cell_height;
    out.push(rect(
        [caret_x, r[1] + (r[3] - ch) / 2.0, b * 2.0, ch],
        style.accent,
    ));
}

impl Palette {
    /// Opened in `mode`.
    pub fn new(mode: PaletteMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// A one-line text prompt (rename tab) with `initial` text.
    pub fn text_prompt(prompt: TextPrompt, initial: &str) -> Self {
        let mut p = Self {
            prompt: Some(prompt),
            ..Self::default()
        };
        push_capped(&mut p.query, initial, MAX_PALETTE_QUERY);
        p
    }

    /// A plugin's prompt (text or pick), with the attribution line.
    pub fn plugin_prompt(p: &crate::plugin_ui::PluginPrompt) -> Self {
        use crate::plugin_ui::PromptKind;
        match &p.kind {
            PromptKind::Text {
                label,
                initial,
                secret,
            } => {
                let mut out = Self::text_prompt(
                    TextPrompt::Plugin {
                        plugin: p.plugin.clone(),
                        prompt: p.prompt,
                        label: label.clone(),
                        secret: *secret,
                    },
                    initial,
                );
                out.header = Some(p.who.clone());
                out
            }
            PromptKind::Pick(items) => {
                let mut out = Self {
                    header: Some(p.who.clone()),
                    ..Self::default()
                };
                let mut entries = Vec::with_capacity(items.len());
                let mut ids = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let Ok(action) = ActionRef::parse(&format!("palette.pick:{i}")) else {
                        continue;
                    };
                    let title = match &item.detail {
                        Some(d) => format!("{}  \u{b7}  {d}", item.title),
                        None => item.title.clone(),
                    };
                    let mut e = Entry::new(action, title, crate::action::Category::Plugin);
                    e.keywords = item.keywords.clone().into();
                    entries.push(e);
                    ids.push(item.id.clone());
                }
                out.pick = Some(PluginPick {
                    plugin: p.plugin.clone(),
                    prompt: p.prompt,
                    ids,
                });
                out.set_candidates(entries, &[]);
                out
            }
        }
    }

    /// The plugin and prompt id when this is a plugin's prompt.
    pub fn plugin_prompt_id(&self) -> Option<(&str, u64)> {
        if let Some(TextPrompt::Plugin { plugin, prompt, .. }) = &self.prompt {
            return Some((plugin, *prompt));
        }
        self.pick
            .as_ref()
            .filter(|p| p.plugin != CORE_PICK)
            .map(|p| (p.plugin.as_str(), p.prompt))
    }

    /// The SSH prompt this palette answers, if it is one.
    pub fn askpass_id(&self) -> Option<u64> {
        match &self.prompt {
            Some(TextPrompt::Askpass { id, .. }) => Some(*id),
            _ => None,
        }
    }

    /// An SSH prompt (remote-sessions spec 7.2): what `ssh` asks as the
    /// header line (untrusted, sanitised), the answer in the field.
    pub fn askpass_prompt(id: u64, question: &str, secret: bool) -> Self {
        let mut out = Self::text_prompt(
            TextPrompt::Askpass {
                id,
                label: if secret { "SSH (hidden):" } else { "SSH:" }.into(),
                secret,
            },
            "",
        );
        out.header = Some(crate::notify::sanitize(question, 512));
        out
    }

    /// A pick list of the core's own (the session picker,
    /// remote-sessions spec 10.1): `header` above, one row per title;
    /// Enter answers [`PaletteOutcome::Picked`] with [`CORE_PICK`] as the
    /// plugin, `prompt` and the row's index as its id.
    pub fn core_pick(header: &str, prompt: u64, rows: &[(String, String)]) -> Self {
        let mut out = Self {
            header: Some(header.to_owned()),
            ..Self::default()
        };
        let mut entries = Vec::with_capacity(rows.len());
        let mut ids = Vec::with_capacity(rows.len());
        for (i, (title, keywords)) in rows.iter().enumerate() {
            let Ok(action) = ActionRef::parse(&format!("palette.pick:{i}")) else {
                continue;
            };
            let mut e = Entry::new(action, title.clone(), crate::action::Category::Window);
            e.keywords = keywords.clone().into();
            entries.push(e);
            ids.push(i.to_string());
        }
        out.pick = Some(PluginPick {
            plugin: CORE_PICK.to_owned(),
            prompt,
            ids,
        });
        out.set_candidates(entries, &[]);
        out
    }

    /// Sets what the palette lists (see the module docs) and the recent
    /// list (most recent first), and filters them with the current query.
    pub fn set_candidates(&mut self, candidates: Vec<Entry>, recent: &[ActionRef]) {
        self.candidates = candidates;
        self.recent = recent.to_vec();
        self.refilter();
        self.selected = 0;
    }

    fn refilter(&mut self) {
        self.rows = rank(
            self.candidates.iter().cloned(),
            &self.query,
            &self.recent,
            usize::MAX,
        );
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn query_changed(&mut self) {
        self.selected = 0;
        if self.prompt.is_none() {
            self.refilter();
        }
    }

    /// The matching rows, best first.
    pub fn rows(&self) -> &[Entry] {
        &self.rows
    }

    /// The highlighted row.
    pub fn selected_entry(&self) -> Option<&Entry> {
        self.rows.get(self.selected)
    }

    /// Index of the first row shown: the list scrolls so the selection is
    /// always among the [`PALETTE_ROWS`] visible rows.
    pub fn first_visible(&self) -> usize {
        (self.selected + 1).saturating_sub(PALETTE_ROWS)
    }

    /// Appends committed text (IME commit, paste) to the query.
    pub fn insert_text(&mut self, text: &str) -> PaletteOutcome {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if push_capped(&mut self.query, &clean, MAX_PALETTE_QUERY) {
            self.query_changed();
        }
        PaletteOutcome::Open
    }

    fn move_by(&mut self, delta: isize, wrap: bool) {
        let n = self.rows.len();
        if n == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(n - 1) as isize;
        let next = cur + delta;
        self.selected = if wrap {
            next.rem_euclid(n as isize) as usize
        } else {
            next.clamp(0, n as isize - 1) as usize
        };
    }

    /// Handles a key press (IME commits arrive as text keys).
    pub fn key(&mut self, key: &KeyEvent) -> PaletteOutcome {
        if key.kind == KeyEventKind::Release {
            return PaletteOutcome::Open;
        }
        let held = Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0;
        let plain = key.mods.0 & held == 0;
        match key.key {
            Key::Named(NamedKey::Escape) => return PaletteOutcome::Closed,
            Key::Named(NamedKey::Enter) => {
                if let Some(p) = &self.prompt {
                    return PaletteOutcome::Text(p.clone(), self.query.clone());
                }
                if let Some(pick) = &self.pick {
                    let id = self
                        .selected_entry()
                        .and_then(|e| e.action.arg())
                        .and_then(|a| a.parse::<usize>().ok())
                        .and_then(|i| pick.ids.get(i));
                    return match id {
                        Some(id) => PaletteOutcome::Picked {
                            plugin: pick.plugin.clone(),
                            prompt: pick.prompt,
                            id: id.clone(),
                        },
                        None => PaletteOutcome::Open,
                    };
                }
                return match self.selected_entry() {
                    Some(e) => PaletteOutcome::Run(e.action.clone()),
                    None => PaletteOutcome::Open,
                };
            }
            Key::Named(NamedKey::Up) if self.prompt.is_none() => self.move_by(-1, true),
            Key::Named(NamedKey::Down) if self.prompt.is_none() => self.move_by(1, true),
            Key::Named(NamedKey::PageUp) if self.prompt.is_none() => {
                self.move_by(-(PALETTE_ROWS as isize), false);
            }
            Key::Named(NamedKey::PageDown) if self.prompt.is_none() => {
                self.move_by(PALETTE_ROWS as isize, false);
            }
            Key::Named(NamedKey::Tab) if self.prompt.is_none() && plain => {
                if let Some(e) = self.selected_entry() {
                    let mut q = String::new();
                    push_capped(&mut q, &e.title, MAX_PALETTE_QUERY);
                    self.query = q;
                    self.query_changed();
                }
            }
            Key::Named(NamedKey::Backspace) => {
                if self.query.pop().is_some() {
                    self.query_changed();
                }
            }
            _ => {
                if let Some(t) = typed_text(key) {
                    return self.insert_text(&t);
                }
            }
        }
        PaletteOutcome::Open
    }

    /// Overlay items: a panel centred at the top of `area` (`x, y, width,
    /// height` in physical pixels: the window's content below the tab
    /// strip), at most 72 cells wide, with the query line (and the IME
    /// pre-edit) and up to [`PALETTE_ROWS`] rows of title, category and
    /// bound chord; the selected row highlighted. A text prompt draws its
    /// label and field only.
    pub fn overlay(
        &self,
        area: [f32; 4],
        m: &OverlayMetrics,
        style: &OverlayStyle,
        preedit: Option<&str>,
    ) -> Vec<ChromeItem> {
        let mut out = Vec::new();
        let (cw, ch) = (m.cell_width.max(1.0), m.cell_height.max(1.0));
        let pad = m.pad();
        let b = m.border();
        let row_h = ch + 2.0 * pad;
        let width = (72.0 * cw).min(area[2] - 2.0 * cw).max(8.0 * cw);
        let x = area[0] + ((area[2] - width) / 2.0).max(0.0);
        let y = area[1] + ch;
        let inner_x = x + cw;
        let inner_w = width - 2.0 * cw;
        let visible: &[Entry] = if self.prompt.is_some() {
            &[]
        } else {
            let first = self.first_visible();
            let end = (first + PALETTE_ROWS).min(self.rows.len());
            &self.rows[first..end]
        };
        let list_rows = if self.prompt.is_some() {
            0
        } else {
            visible.len().max(1)
        };
        let header = usize::from(self.header.is_some());
        let height = row_h * (1 + header + list_rows) as f32 + if list_rows > 0 { b } else { 0.0 };
        out.push(rect([x, y, width, height], style.background));
        out.push(frame([x, y, width, height], style.border, b));
        if let Some(edge) = style.edge {
            out.push(rect([x + b, y + b, width - 2.0 * b, b], edge));
        }
        // Who asks: host text, bold, on its own line
        // above anything the plugin supplied.
        let y = if let Some(h) = &self.header {
            out.push(rect(
                [x + b, y + row_h - b, width - 2.0 * b, b],
                style.border,
            ));
            out.push(text(
                h,
                [inner_x, y, inner_w, row_h],
                style.foreground,
                TextAlign::Start,
                true,
            ));
            y + row_h
        } else {
            y
        };
        // Query line.
        let mut fx = inner_x;
        let mut fw = inner_w;
        if let Some(p) = &self.prompt {
            let label = p.label();
            let lw = m.text_width(label) + cw;
            out.push(text(
                label,
                [fx, y, lw, row_h],
                style.dim,
                TextAlign::Start,
                false,
            ));
            fx += lw;
            fw -= lw;
        } else {
            out.push(ChromeItem::Icon {
                icon: ChromeIcon::Search,
                rect: crate::chrome::icon_box([fx, y, 2.0 * cw, row_h], m.scale),
                color: style.dim,
            });
            fx += 2.0 * cw;
            fw -= 2.0 * cw;
        }
        let masked;
        let (value, preedit) = match &self.prompt {
            Some(
                TextPrompt::Plugin { secret: true, .. } | TextPrompt::Askpass { secret: true, .. },
            ) => {
                masked = "\u{2022}".repeat(self.query.chars().count());
                (masked.as_str(), None)
            }
            _ => (self.query.as_str(), preedit),
        };
        field(
            &mut out,
            [fx, y, fw.max(cw), row_h],
            value,
            preedit,
            style.foreground,
            style,
            m,
        );
        if self.prompt.is_some() {
            return out;
        }
        let list_y = y + row_h;
        out.push(rect([x + b, list_y, width - 2.0 * b, b], style.border));
        let list_y = list_y + b;
        if visible.is_empty() {
            out.push(text(
                "No matching entries",
                [inner_x, list_y, inner_w, row_h],
                style.dim,
                TextAlign::Start,
                false,
            ));
            return out;
        }
        let first = self.first_visible();
        let cat_w = 10.0 * cw;
        for (i, e) in visible.iter().enumerate() {
            let ry = list_y + row_h * i as f32;
            if first + i == self.selected {
                out.push(rect(
                    [x + b, ry, width - 2.0 * b, row_h],
                    style.selected_background,
                ));
                out.push(rect([x + b, ry, 2.0 * b, row_h], style.accent));
            }
            let chord_w = e
                .chord
                .as_deref()
                .map_or(0.0, |c| (m.text_width(c) + cw).min(inner_w / 3.0));
            let title_w = (inner_w - cat_w - chord_w).max(cw);
            out.push(text(
                &e.title,
                [inner_x, ry, title_w, row_h],
                style.foreground,
                TextAlign::Start,
                false,
            ));
            out.push(text(
                e.category.title(),
                [inner_x + title_w, ry, cat_w, row_h],
                style.dim,
                TextAlign::Start,
                false,
            ));
            if let Some(c) = &e.chord {
                out.push(text(
                    c,
                    [inner_x + inner_w - chord_w, ry, chord_w, row_h],
                    style.dim,
                    TextAlign::End,
                    false,
                ));
            }
        }
        out
    }
}
