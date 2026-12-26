//! The help window's model: the key sheet and the short pages.
//!
//! - **The key sheet** ([`HelpModel::sections`]): every action that has a
//!   key now, grouped ([`Group`]), with the keys in force, read from the
//!   key-bindings model ([`KeysModel`]), so a changed binding shows
//!   changed; then the fixed rows that no binding changes: the overview's
//!   own keys (`overview_model::key_sheet`, the lines the overview shows
//!   behind `?`) and what the mouse does (which follows
//!   `mouse.right_click`). [`HelpModel::filtered`] narrows it by title and
//!   key.
//! - **The pages** ([`PAGES`]): short texts shipped inside the program
//!   (`help/*.md`), in a small format read by [`parse`]: paragraphs, `#`
//!   headings, `-` list items and `` `code` `` spans. A code span written
//!   `` `action:ID` `` names an action: the page shows its title and its
//!   key in force ([`Inline::Action`]). `{product}` and `{bin}` stand for
//!   the product's and the command's names.
//! - **One window per process** ([`HelpWindow`]): what each shell keeps
//!   so that a second `open_help` brings the open window forward.
//!
//! A part of the window is named by [`part_names`]: [`KEYS`] for the key
//! sheet, then each page's name. `open_help:NAME` opens at that part.

use crabitty_config::Config;
use crabitty_config::model::RightClick;

use crate::action::{ActionRegistry, builtin};
use crate::keybind::{Chord, System};
use crate::settings::keys::{KeyList, KeyRow, KeysModel};

/// The key sheet's part name.
pub const KEYS: &str = "keys";
/// The key sheet's title in the list of parts.
pub const KEYS_TITLE: &str = "Keys";
/// The filter field's placeholder.
pub const FILTER_PLACEHOLDER: &str = "Filter actions and keys";
/// Above the key sheet.
pub const KEYS_INTRO: &str = "These are the keys in force now. To change one, open Settings and \
     choose Key bindings.";
/// The key sheet when the filter finds nothing.
pub const NO_MATCH: &str = "No action or key matches the filter.";
/// The window's title, after the product's name.
pub const WINDOW_TITLE: &str = "Help";

/// One short page as shipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageSource {
    /// Its part name (`open_help:NAME`).
    pub name: &'static str,
    /// Its title in the list of parts.
    pub title: &'static str,
    /// Its text, in the format [`parse`] reads.
    pub text: &'static str,
}

/// Every page, in the order the window lists them.
pub const PAGES: &[PageSource] = &[
    PageSource {
        name: "closing",
        title: "Sessions, and what closing does",
        text: include_str!("help/closing.md"),
    },
    PageSource {
        name: "moving",
        title: "Moving panes and tabs",
        text: include_str!("help/moving.md"),
    },
    PageSource {
        name: "overview",
        title: "The overview",
        text: include_str!("help/overview.md"),
    },
    PageSource {
        name: "agents",
        title: "Agents",
        text: include_str!("help/agents.md"),
    },
    PageSource {
        name: "repositories",
        title: "Repositories",
        text: include_str!("help/repositories.md"),
    },
    PageSource {
        name: "mouse",
        title: "The mouse",
        text: include_str!("help/mouse.md"),
    },
    PageSource {
        name: "status-bar",
        title: "The status bar",
        text: include_str!("help/status-bar.md"),
    },
    PageSource {
        name: "key-bindings",
        title: "Key bindings",
        text: include_str!("help/key-bindings.md"),
    },
    PageSource {
        name: "no-display",
        title: "Running without a display",
        text: include_str!("help/no-display.md"),
    },
];

/// Every part name, in the window's order: [`KEYS`], then the pages.
pub fn part_names() -> Vec<&'static str> {
    std::iter::once(KEYS)
        .chain(PAGES.iter().map(|p| p.name))
        .collect()
}

/// Whether `name` names a part of the window.
pub fn is_part(name: &str) -> bool {
    name == KEYS || PAGES.iter().any(|p| p.name == name)
}

// ------------------------------------------------------------- the groups

/// The groups of the key sheet, in the window's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    /// Windows and tabs.
    Windows,
    /// Panes, the tray, shell jobs.
    Panes,
    /// Sessions, devices and hosts.
    Sessions,
    /// The overview: its action, then its own keys.
    Overview,
    /// Copy and paste, selecting.
    Clipboard,
    /// Search.
    Search,
    /// Scrolling, text size, themes and opacity.
    View,
    /// The mouse (fixed rows and the actions about it).
    Mouse,
    /// Settings, the palette and help.
    App,
    /// Actions of plugins that have keys.
    Plugins,
    /// The terminal client's keys after the prefix key.
    Client,
}

impl Group {
    /// Every group, in order.
    pub const ALL: [Self; 11] = [
        Self::Windows,
        Self::Panes,
        Self::Sessions,
        Self::Overview,
        Self::Clipboard,
        Self::Search,
        Self::View,
        Self::Mouse,
        Self::App,
        Self::Plugins,
        Self::Client,
    ];

    /// The heading a person reads.
    pub fn title(self) -> &'static str {
        match self {
            Self::Windows => "Windows and tabs",
            Self::Panes => "Panes",
            Self::Sessions => "Sessions",
            Self::Overview => "Overview",
            Self::Clipboard => "Copy and paste",
            Self::Search => "Search",
            Self::View => "Scrolling and appearance",
            Self::Mouse => "Mouse",
            Self::App => "Settings and help",
            Self::Plugins => "Plugins",
            Self::Client => "Terminal client",
        }
    }
}

/// The group of every built-in window action (`none` has none).
const GROUPS: &[(&str, Group)] = &[
    ("new_tab", Group::Windows),
    ("close_tab", Group::Windows),
    ("next_tab", Group::Windows),
    ("previous_tab", Group::Windows),
    ("goto_tab", Group::Windows),
    ("move_tab_left", Group::Windows),
    ("move_tab_right", Group::Windows),
    ("rename_tab", Group::Windows),
    ("duplicate_tab", Group::Windows),
    ("close_other_tabs", Group::Windows),
    ("move_tab_to_new_window", Group::Windows),
    ("move_tab_to_window", Group::Windows),
    ("new_window", Group::Windows),
    ("close_window", Group::Windows),
    ("restore_windows", Group::Windows),
    ("toggle_fullscreen", Group::Windows),
    ("split_right", Group::Panes),
    ("split_down", Group::Panes),
    ("close_pane", Group::Panes),
    ("focus_pane", Group::Panes),
    ("next_pane", Group::Panes),
    ("previous_pane", Group::Panes),
    ("resize_pane", Group::Panes),
    ("toggle_zoom", Group::Panes),
    ("equalize_panes", Group::Panes),
    ("swap_pane", Group::Panes),
    ("pane_to_tab", Group::Panes),
    ("move_pane_to_tab", Group::Panes),
    ("move_pane_to_window", Group::Panes),
    ("park_pane", Group::Panes),
    ("restore_parked", Group::Panes),
    ("restore_parked_split", Group::Panes),
    ("restore_parked_here", Group::Panes),
    ("restore_parked_tab", Group::Panes),
    ("dismiss_parked", Group::Panes),
    ("toggle_tray", Group::Panes),
    ("job_foreground", Group::Panes),
    ("job_background", Group::Panes),
    ("session_detach", Group::Sessions),
    ("session_promote", Group::Sessions),
    ("rename_window", Group::Sessions),
    ("session_kill", Group::Sessions),
    ("session_end_idle", Group::Sessions),
    ("session_follow", Group::Sessions),
    ("session_end_all", Group::Sessions),
    ("detach_pane", Group::Sessions),
    ("detach_tab", Group::Sessions),
    ("pair_device", Group::Sessions),
    ("pair_host", Group::Sessions),
    ("manage_devices", Group::Sessions),
    ("manage_services", Group::Sessions),
    ("manage_sync", Group::Sessions),
    ("open_overview", Group::Overview),
    ("copy", Group::Clipboard),
    ("paste", Group::Clipboard),
    ("paste_selection", Group::Clipboard),
    ("select_command_output", Group::Clipboard),
    ("copy_command_output", Group::Clipboard),
    ("select_all", Group::Clipboard),
    ("search", Group::Search),
    ("search_next", Group::Search),
    ("search_previous", Group::Search),
    ("scroll_line_up", Group::View),
    ("scroll_line_down", Group::View),
    ("scroll_page_up", Group::View),
    ("scroll_page_down", Group::View),
    ("scroll_to_top", Group::View),
    ("scroll_to_bottom", Group::View),
    ("scroll_to_previous_prompt", Group::View),
    ("scroll_to_next_prompt", Group::View),
    ("clear_scrollback", Group::View),
    ("increase_font_size", Group::View),
    ("decrease_font_size", Group::View),
    ("reset_font_size", Group::View),
    ("set_theme", Group::View),
    ("choose_theme", Group::View),
    ("opacity_up", Group::View),
    ("opacity_down", Group::View),
    ("send_right_click", Group::Mouse),
    ("open_palette", Group::App),
    ("open_settings", Group::App),
    ("open_config_file", Group::App),
    ("reload_config", Group::App),
    ("import_theme", Group::App),
    ("install_terminfo", Group::App),
    ("show_about", Group::App),
    ("open_help", Group::App),
    ("quit", Group::App),
];

/// The group of the built-in window action `id` (without its argument).
pub fn group_of(id: &str) -> Option<Group> {
    GROUPS.iter().find(|(i, _)| *i == id).map(|(_, g)| *g)
}

// ---------------------------------------------------------- the key sheet

/// One line of the key sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyLine {
    /// What the keys do.
    pub title: String,
    /// The keys, as a person reads them on this system.
    pub keys: Vec<String>,
    /// The action the line comes from (as `[keybinds]` writes it); `None`
    /// for a fixed line.
    pub action: Option<String>,
}

impl KeyLine {
    /// The keys on one line (`Ctrl+Shift+C, Ctrl+Insert`).
    pub fn keys_text(&self) -> String {
        self.keys.join(", ")
    }

    fn fixed(title: impl Into<String>, keys: &[&str]) -> Self {
        Self {
            title: title.into(),
            keys: keys.iter().map(|k| (*k).to_owned()).collect(),
            action: None,
        }
    }

    /// Whether the line's title or one of its keys holds `q` (folded).
    fn matches(&self, q: &str) -> bool {
        self.title.to_lowercase().contains(q)
            || self.keys.iter().any(|k| k.to_lowercase().contains(q))
    }
}

/// One group of the key sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeySection {
    /// Which group.
    pub group: Group,
    /// Its heading.
    pub title: String,
    /// A line under the heading, if any.
    pub note: Option<String>,
    /// Its lines, in order.
    pub lines: Vec<KeyLine>,
}

/// The note above the terminal client's keys.
fn client_note(prefix: Option<&str>) -> String {
    match prefix {
        Some(p) => format!(
            "In a session shown in a terminal, press the prefix key {p} first, then the key. \
             There, the prefix key followed by ? lists them too."
        ),
        None => "The prefix key is turned off (client.prefix), so these keys are not reached \
                 in the terminal client."
            .to_owned(),
    }
}

/// The note above the mouse rows when a right-click asks first.
const MOUSE_ASK_NOTE: &str = "The first right-click in a program that uses the mouse asks which \
     of the two you want, and keeps your answer.";

/// What the mouse does: fixed rows, the right-click ones as
/// `mouse.right_click` says, the other names on a Mac.
fn mouse_lines(right_click: RightClick, system: System) -> Vec<KeyLine> {
    let mac = system == System::MacOs;
    let alt = if mac { "Option+drag" } else { "Alt+drag" };
    let mut right: Vec<&str> = vec!["Right-click"];
    let mut shift_right: Vec<&str> = vec!["Shift+right-click"];
    if mac {
        right.push("Control+click");
        shift_right.push("Shift+Control+click");
    }
    let mut out = vec![
        KeyLine::fixed("Select text", &["Drag"]),
        KeyLine::fixed("Select a word", &["Double-click"]),
        KeyLine::fixed("Select a line", &["Triple-click"]),
        KeyLine::fixed("Select a block of columns", &[alt]),
        KeyLine::fixed("Extend the selection", &["Shift+click"]),
        KeyLine::fixed(
            "Select text where the program in the pane uses the mouse",
            &["Shift+drag"],
        ),
    ];
    if system != System::Windows {
        out.push(KeyLine::fixed(
            "Paste the text you selected last",
            &["Middle-click"],
        ));
    }
    match right_click {
        RightClick::Ask | RightClick::Menu => {
            out.push(KeyLine::fixed("Open the menu", &right));
            out.push(KeyLine::fixed(
                "Give a right-click to a program that uses the mouse",
                &shift_right,
            ));
        }
        RightClick::Program => {
            out.push(KeyLine::fixed(
                "Open the menu where no program in the pane uses the mouse",
                &right,
            ));
            out.push(KeyLine::fixed(
                "Open the menu where the program in the pane uses the mouse",
                &shift_right,
            ));
            out.push(KeyLine::fixed(
                "Give a right-click to a program that uses the mouse",
                &right,
            ));
        }
    }
    out
}

/// The overview's own keys, as the overview lists them behind `?`.
#[cfg(feature = "desktop")]
fn overview_lines(config: &Config, system: System) -> Vec<KeyLine> {
    crate::window::overview_model::key_sheet(config.overview.enter, system == System::MacOs)
        .into_iter()
        .map(|line| match line.split_once(": ") {
            Some((keys, what)) => KeyLine {
                title: capitalised(what),
                keys: vec![keys.to_owned()],
                action: None,
            },
            None => KeyLine {
                title: line,
                keys: Vec::new(),
                action: None,
            },
        })
        .collect()
}

/// Without the window there is no overview.
#[cfg(not(feature = "desktop"))]
fn overview_lines(_config: &Config, _system: System) -> Vec<KeyLine> {
    Vec::new()
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Where group `g` is in `sections` (every group is there while the model
/// is built).
fn index_of(sections: &[KeySection], g: Group) -> usize {
    sections
        .iter()
        .position(|s| s.group == g)
        .unwrap_or_default()
}

/// A key-bindings row as a line, `prefix` before each key of the client's.
fn line_of(row: &KeyRow, prefix: Option<&str>) -> KeyLine {
    KeyLine {
        title: row.title.clone(),
        keys: row
            .keys
            .iter()
            .map(|k| match prefix {
                Some(p) => format!("{p}, then {}", k.label),
                None => k.label.clone(),
            })
            .collect(),
        action: Some(row.action.clone()),
    }
}

// --------------------------------------------------------------- the pages

/// A piece of a line of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    /// Plain text.
    Text(String),
    /// Text to type or to read exactly (a fixed-width font where the shell
    /// has one).
    Code(String),
    /// An action: its title and its keys in force (empty when it has
    /// none). [`parse`] leaves both empty; [`HelpModel`] fills them.
    Action {
        /// The action as `[keybinds]` writes it.
        id: String,
        /// Its title.
        title: String,
        /// Its keys now.
        keys: Vec<String>,
    },
}

impl Inline {
    /// The piece as plain text: an action is its title, with its keys in
    /// brackets when it has some.
    pub fn plain(&self) -> String {
        match self {
            Self::Text(t) | Self::Code(t) => t.clone(),
            Self::Action { id, title, keys } => {
                let title = if title.is_empty() { id } else { title };
                if keys.is_empty() {
                    title.clone()
                } else {
                    format!("{title} ({})", keys.join(", "))
                }
            }
        }
    }
}

/// One block of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// A heading.
    Heading(Vec<Inline>),
    /// A paragraph.
    Paragraph(Vec<Inline>),
    /// One item of a list.
    Item(Vec<Inline>),
}

impl Block {
    /// The block's pieces.
    pub fn inlines(&self) -> &[Inline] {
        match self {
            Self::Heading(v) | Self::Paragraph(v) | Self::Item(v) => v,
        }
    }

    fn inlines_mut(&mut self) -> &mut Vec<Inline> {
        match self {
            Self::Heading(v) | Self::Paragraph(v) | Self::Item(v) => v,
        }
    }

    /// The block as plain text (an item without its mark).
    pub fn plain(&self) -> String {
        self.inlines().iter().map(Inline::plain).collect()
    }
}

/// The text of a page with the names filled in.
fn filled(text: &str) -> String {
    text.replace("{product}", crabitty_brand::PRODUCT_NAME)
        .replace("{bin}", crabitty_brand::BINARY_NAME)
}

/// The pieces of one line of text: `` `code` `` spans, `` `action:ID` ``
/// actions; a lone backtick is kept as text.
fn inlines(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(len) = after.find('`') else {
            break;
        };
        if start > 0 {
            out.push(Inline::Text(rest[..start].to_owned()));
        }
        let code = &after[..len];
        out.push(match code.strip_prefix("action:") {
            Some(id) if !id.is_empty() => Inline::Action {
                id: id.to_owned(),
                title: String::new(),
                keys: Vec::new(),
            },
            _ => Inline::Code(code.to_owned()),
        });
        rest = &after[len + 1..];
    }
    if !rest.is_empty() {
        out.push(Inline::Text(rest.to_owned()));
    }
    out
}

/// Reads a page: a line starting with `# ` is a heading; one starting
/// with `- ` starts a list item, and the lines after it belong to it until
/// a blank line, a heading or the next item; other lines make paragraphs,
/// which blank lines end. Lines of one block are joined with a space.
/// `{product}` and `{bin}` become the product's and the command's names.
pub fn parse(text: &str) -> Vec<Block> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Paragraph,
        Item,
    }
    let text = filled(text);
    let mut out = Vec::new();
    let mut open: Option<(Kind, String)> = None;
    let flush = |open: &mut Option<(Kind, String)>, out: &mut Vec<Block>| {
        if let Some((kind, t)) = open.take() {
            let pieces = inlines(&t);
            out.push(match kind {
                Kind::Paragraph => Block::Paragraph(pieces),
                Kind::Item => Block::Item(pieces),
            });
        }
    };
    for raw in text.lines() {
        let line = raw.trim_end();
        let bare = line.trim_start();
        if bare.is_empty() {
            flush(&mut open, &mut out);
        } else if let Some(h) = line.strip_prefix("# ") {
            flush(&mut open, &mut out);
            out.push(Block::Heading(inlines(h.trim())));
        } else if let Some(item) = line.strip_prefix("- ") {
            flush(&mut open, &mut out);
            open = Some((Kind::Item, item.trim().to_owned()));
        } else {
            match &mut open {
                Some((_, t)) => {
                    t.push(' ');
                    t.push_str(bare);
                }
                None => open = Some((Kind::Paragraph, bare.to_owned())),
            }
        }
    }
    flush(&mut open, &mut out);
    out
}

/// One page, read, with its actions filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// Its part name.
    pub name: &'static str,
    /// Its title.
    pub title: &'static str,
    /// Its blocks.
    pub blocks: Vec<Block>,
}

impl Page {
    /// The page as plain text: blocks apart by a blank line, list items
    /// marked with a bullet and kept together.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut last_item = false;
        for b in &self.blocks {
            let item = matches!(b, Block::Item(_));
            if !out.is_empty() {
                out.push_str(if item && last_item { "\n" } else { "\n\n" });
            }
            if item {
                out.push_str("\u{2022} ");
            }
            out.push_str(&b.plain());
            last_item = item;
        }
        out
    }
}

// ---------------------------------------------------------------- the model

/// One entry of the window's list of parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// Its name ([`part_names`]).
    pub name: &'static str,
    /// Its title.
    pub title: &'static str,
}

/// What the help window shows ([`HelpModel::build`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpModel {
    sections: Vec<KeySection>,
    pages: Vec<Page>,
}

impl HelpModel {
    /// The model for `config` and the keys in force `keys` (built from the
    /// same configuration).
    pub fn build(config: &Config, keys: &KeysModel) -> Self {
        let system = keys.system();
        let mut sections: Vec<KeySection> = Group::ALL
            .iter()
            .map(|g| KeySection {
                group: *g,
                title: g.title().to_owned(),
                note: None,
                lines: Vec::new(),
            })
            .collect();
        for i in keys.rows_of(KeyList::Window) {
            let Some(row) = keys.row_at(i) else { continue };
            if row.keys.is_empty() || row.id == "none" {
                continue;
            }
            let group = if row.plugin {
                Group::Plugins
            } else {
                group_of(&row.id).unwrap_or(Group::App)
            };
            let at = index_of(&sections, group);
            sections[at].lines.push(line_of(row, None));
        }
        let at = index_of(&sections, Group::Overview);
        sections[at].lines.extend(overview_lines(config, system));
        let at = index_of(&sections, Group::Mouse);
        if config.mouse.right_click == RightClick::Ask {
            sections[at].note = Some(MOUSE_ASK_NOTE.to_owned());
        }
        // The mouse's fixed rows first, then the actions about it.
        let actions = std::mem::take(&mut sections[at].lines);
        sections[at].lines = mouse_lines(config.mouse.right_click, system);
        sections[at].lines.extend(actions);
        let prefix = if config.client.prefix_disabled() {
            None
        } else {
            Chord::parse(&config.client.prefix)
                .ok()
                .map(|c| c.label(system))
        };
        let at = index_of(&sections, Group::Client);
        sections[at].note = Some(client_note(prefix.as_deref()));
        for i in keys.rows_of(KeyList::Client) {
            let Some(row) = keys.row_at(i) else { continue };
            if !row.keys.is_empty() {
                sections[at].lines.push(line_of(row, prefix.as_deref()));
            }
        }
        sections.retain(|s| !s.lines.is_empty());
        let pages = PAGES
            .iter()
            .map(|p| {
                let mut blocks = parse(p.text);
                for b in &mut blocks {
                    for piece in b.inlines_mut() {
                        fill_action(piece, keys);
                    }
                }
                Page {
                    name: p.name,
                    title: p.title,
                    blocks,
                }
            })
            .collect();
        Self { sections, pages }
    }

    /// The model for `config` alone (no plugins).
    pub fn from_config(config: &Config) -> Self {
        Self::build(config, &KeysModel::from_config(config))
    }

    /// The model for the process's configuration in force and its
    /// plugins, as the help window opens it.
    pub fn for_process(state: &crate::instance::ProcessState) -> Self {
        let config = state.config().current().unwrap_or_default();
        let keys = KeysModel::for_process(state).unwrap_or_else(|| KeysModel::from_config(&config));
        Self::build(&config, &keys)
    }

    /// The parts of the window, in order: the key sheet, then the pages.
    pub fn parts(&self) -> Vec<Part> {
        std::iter::once(Part {
            name: KEYS,
            title: KEYS_TITLE,
        })
        .chain(self.pages.iter().map(|p| Part {
            name: p.name,
            title: p.title,
        }))
        .collect()
    }

    /// The index of part `name` in [`parts`](Self::parts).
    pub fn part_index(&self, name: &str) -> Option<usize> {
        self.parts().iter().position(|p| p.name == name)
    }

    /// The key sheet, every group that has a line.
    pub fn sections(&self) -> &[KeySection] {
        &self.sections
    }

    /// The key sheet narrowed to lines whose title or keys hold `text`
    /// (case folded); a group whose heading holds it keeps every line.
    /// Groups left without a line are dropped. Empty text: everything.
    pub fn filtered(&self, text: &str) -> Vec<KeySection> {
        let q = text.trim().to_lowercase();
        if q.is_empty() {
            return self.sections.clone();
        }
        self.sections
            .iter()
            .filter_map(|s| {
                if s.title.to_lowercase().contains(&q) {
                    return Some(s.clone());
                }
                let lines: Vec<KeyLine> =
                    s.lines.iter().filter(|l| l.matches(&q)).cloned().collect();
                (!lines.is_empty()).then(|| KeySection { lines, ..s.clone() })
            })
            .collect()
    }

    /// Every page.
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    /// Page `name`.
    pub fn page(&self, name: &str) -> Option<&Page> {
        self.pages.iter().find(|p| p.name == name)
    }

    /// The key sheet narrowed by `filter`, as plain text: each group's
    /// heading, its note, then one line per action (`Copy: Ctrl+Shift+C`).
    pub fn keys_text(&self, filter: &str) -> String {
        let sections = self.filtered(filter);
        if sections.is_empty() {
            return NO_MATCH.to_owned();
        }
        let mut out = vec![KEYS_INTRO.to_owned()];
        for s in sections {
            out.push(String::new());
            out.push(s.title);
            if let Some(n) = s.note {
                out.push(n);
            }
            for l in s.lines {
                out.push(format!("{}: {}", l.title, l.keys_text()));
            }
        }
        out.join("\n")
    }

    /// Part `name` as plain text (the key sheet narrowed by `filter`).
    pub fn part_text(&self, name: &str, filter: &str) -> Option<String> {
        if name == KEYS {
            return Some(self.keys_text(filter));
        }
        self.page(name).map(Page::text)
    }
}

/// Fills an action's title and keys from the window's key list.
fn fill_action(piece: &mut Inline, keys: &KeysModel) {
    let Inline::Action { id, title, keys: k } = piece else {
        return;
    };
    match keys.find(KeyList::Window, id).and_then(|i| keys.row_at(i)) {
        Some(row) => {
            title.clone_from(&row.title);
            *k = row.keys.iter().map(|b| b.label.clone()).collect();
        }
        None => {
            let base = id.split_once(':').map_or(id.as_str(), |(i, _)| i);
            *title = builtin(base).map_or_else(|| id.clone(), |s| s.title.to_owned());
            k.clear();
        }
    }
}

/// Whether `id` (as a page writes it after `action:`) names an action
/// the window runs.
pub fn action_exists(id: &str) -> bool {
    crabitty_config::ActionRef::parse(id)
        .is_ok_and(|a| !a.is_namespaced() && ActionRegistry::new().check(&a).is_ok())
}

// ---------------------------------------------------- one window per process

/// What a request to open the help window does ([`HelpWindow::open`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// No help window was open: the shell builds one.
    New,
    /// The one help window is open: the shell brings it forward.
    Again,
}

/// The one help window of a process, as each shell keeps it: whether it
/// is open, which part it shows and the key sheet's filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HelpWindow {
    open: bool,
    part: usize,
    filter: String,
}

impl HelpWindow {
    /// A request to open the window at `page` (a part name; `None` or an
    /// unknown name keeps the part it showed, the key sheet at first).
    pub fn open(&mut self, model: &HelpModel, page: Option<&str>) -> Opened {
        if let Some(i) = page.and_then(|p| model.part_index(p)) {
            self.part = i;
        }
        if self.part >= model.parts().len() {
            self.part = 0;
        }
        if std::mem::replace(&mut self.open, true) {
            Opened::Again
        } else {
            Opened::New
        }
    }

    /// The window closed (Escape, its close button). The part it showed is
    /// kept for the next time; the filter is cleared.
    pub fn closed(&mut self) {
        self.open = false;
        self.filter.clear();
    }

    /// Whether the window is open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The person chose part `i`.
    pub fn choose(&mut self, i: usize) {
        self.part = i;
    }

    /// The part shown.
    pub fn part(&self) -> usize {
        self.part
    }

    /// The name of the part shown.
    pub fn part_name(&self, model: &HelpModel) -> &'static str {
        model.parts().get(self.part).map_or(KEYS, |p| p.name)
    }

    /// The key sheet's filter changed.
    pub fn set_filter(&mut self, text: &str) {
        text.clone_into(&mut self.filter);
    }

    /// The key sheet's filter.
    pub fn filter(&self) -> &str {
        &self.filter
    }
}

#[cfg(test)]
#[path = "help_tests.rs"]
mod tests;
