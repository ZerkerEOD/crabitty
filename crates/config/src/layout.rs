//! Layout files: a TOML description of windows, tabs and panes that can be
//! opened in one step (`docs/specs/window-restore.md` section 6).
//!
//! This module reads a file into a checked tree ([`parse_layout`]), writes
//! a tree back as a file ([`write_layout`]), shows text so that it cannot
//! mislead ([`quoted`]), builds the text a person reads before trusting a
//! file from somewhere else ([`trust_summary`]) and lists the user's own
//! layouts ([`list_user_layouts`]). It opens no window and starts nothing,
//! and it depends on neither the GUI nor the session crates.
//!
//! A layout file is attacker-controlled input: a project folder may carry
//! one. Every count and length is bounded, the walk is three fixed table
//! levels deep, and no message carries file content beyond an escaped key
//! name.
//!
//! Folders are resolved while parsing: `~` at the start is the home
//! folder, and a relative folder starts at the home folder in a user
//! layout and at the file's own folder in a project file. Nothing else is
//! expanded. A `..` part is kept as written, so the folder that is shown is
//! the text that is used.

use std::path::{Component, Path, PathBuf};

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::keys;

/// The largest layout file that is read.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Windows in one file.
pub const MAX_WINDOWS: usize = 16;
/// Tabs in one window.
pub const MAX_TABS: usize = 32;
/// Panes in one tab.
pub const MAX_PANES_PER_TAB: usize = 16;
/// Panes in one file.
pub const MAX_PANES: usize = 128;
/// Panes with a `run` list in one file.
pub const MAX_PROGRAMS: usize = 64;
/// Arguments in one `run` list.
pub const MAX_ARGS: usize = 64;
/// Bytes in one argument.
pub const MAX_ARG_BYTES: usize = 4096;
/// Bytes in a session, tab, pane or profile name.
pub const MAX_NAME_BYTES: usize = 64;
/// Bytes in a workspace or monitor name.
pub const MAX_PLACE_BYTES: usize = 128;
/// Bytes in a folder, as written and after it is resolved.
pub const MAX_FOLDER_BYTES: usize = 4096;
/// Errors reported for one file.
pub const MAX_ERRORS: usize = 20;
/// The smallest share a new pane may take.
pub const MIN_RATIO: f64 = 0.1;
/// The largest share a new pane may take.
pub const MAX_RATIO: f64 = 0.9;
/// The share a new pane takes when the file names none.
pub const DEFAULT_RATIO: f64 = 0.5;
/// User layouts shown by [`list_user_layouts`].
pub const MAX_LISTED_LAYOUTS: usize = 256;
/// Directory entries [`list_user_layouts`] looks at.
const MAX_SCANNED_ENTRIES: usize = 4096;
/// Bytes of a `# was running:` comment, after escaping.
const MAX_COMMENT_BYTES: usize = 1024;
/// Bytes of a key name shown in a message, before escaping.
const MAX_SHOWN_KEY_BYTES: usize = 64;

// ---- showing text ----

/// Code point ranges that are never shown raw, lowest first.
///
/// No Unicode category table is linked into this crate, so the ranges are
/// written out. They cover: the C0 controls, DEL and the C1 controls;
/// every character of general category Cf as of Unicode 16 (which includes
/// the bidirectional controls U+061C, U+200E, U+200F, U+202A to U+202E and
/// U+2066 to U+2069, and the zero width characters U+200B to U+200D,
/// U+2060 and U+FEFF); the line and paragraph separators U+2028 and
/// U+2029. On top of that, because they are invisible or look like a plain
/// space: every space other than U+0020 (category Zs), and the code points
/// that are ignorable by default without being Cf (U+034F, the Hangul
/// fillers, U+17B4, U+17B5, the variation selectors, U+2065, U+FFF0 to
/// U+FFF8 and the rest of plane 14's first block).
const NEVER_RAW: &[(u32, u32)] = &[
    (0x0000, 0x001F),
    (0x007F, 0x00A0),
    (0x00AD, 0x00AD),
    (0x034F, 0x034F),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x115F, 0x1160),
    (0x1680, 0x1680),
    (0x17B4, 0x17B5),
    (0x180B, 0x180F),
    (0x2000, 0x200F),
    (0x2028, 0x202F),
    (0x205F, 0x206F),
    (0x3000, 0x3000),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE0FFF),
];

/// Whether `c` is shown as `\u{…}` instead of as itself: a control, a
/// format character, a line or paragraph separator, an invisible
/// character or a space that is not the plain one.
pub fn is_never_raw(c: char) -> bool {
    let c = u32::from(c);
    let after = NEVER_RAW.partition_point(|&(_, last)| last < c);
    NEVER_RAW.get(after).is_some_and(|&(first, _)| first <= c)
}

/// Appends `text` with every [`is_never_raw`] character as `\u{…}` and a
/// backslash and a double quote behind a backslash.
fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if is_never_raw(c) => {
                out.push_str("\\u{");
                out.push_str(&format!("{:x}", u32::from(c)));
                out.push('}');
            }
            c => out.push(c),
        }
    }
}

/// `text` in double quotes, safe to print: controls, format characters,
/// separators and invisible characters become `\u{…}`, and a backslash and
/// a quote are escaped. The result is one line, holds no character that
/// changes the direction of text, and its only unescaped quotes are the
/// first and the last character, so two values printed side by side can
/// never read as one.
pub fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    push_escaped(&mut out, text);
    out.push('"');
    out
}

/// A path for a message: as it is when every character is plain, in
/// quotes ([`quoted`]) otherwise. A path that is not UTF-8 is shown with
/// U+FFFD in place of the bytes that are not text.
pub fn shown_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| !is_never_raw(c) && !matches!(c, ' ' | '"' | '\\' | '\'' | '(' | ')'));
    if plain {
        text.into_owned()
    } else {
        quoted(&text)
    }
}

/// A key name from the file, for a message: clipped and in quotes.
fn shown_key(key: &str) -> String {
    let mut end = key.len().min(MAX_SHOWN_KEY_BYTES);
    while !key.is_char_boundary(end) {
        end -= 1;
    }
    quoted(&key[..end])
}

// ---- names ----

/// Whether `name` can name a user layout or a session: 1 to 64 bytes of
/// ASCII letters, digits, `.`, `_` and `-`.
///
/// This is the same rule as `valid_name` in the core crate's window
/// module. The core crate depends on this one, so the rule is written
/// here a second time; a test in each place pins the same cases.
pub fn valid_layout_name(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `name` can name a workspace or a monitor: 1 to 128 bytes of
/// ASCII letters, digits, `_`, `.`, `:`, `+` and `-`. Only such a name is
/// ever handed to a desktop.
pub fn valid_place_name(name: &str) -> bool {
    (1..=MAX_PLACE_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'+' | b'-'))
}

/// A tab, pane or profile name: 1 to 64 bytes without a control, a line
/// break or a character that changes the direction of text.
fn valid_label(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    u32::from(c),
                    0x061C | 0x200E | 0x200F | 0x2028..=0x202E | 0x2066..=0x2069
                )
        })
}

// ---- the tree ----

/// Whose file a layout is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutKind {
    /// One of the user's own layouts, in the configuration folder. A
    /// relative folder starts at the home folder.
    User,
    /// A file from anywhere else. A relative folder starts at the file's
    /// own folder.
    Project,
}

/// Where a layout's bytes came from; what the parser needs besides them.
#[derive(Clone, Copy, Debug)]
pub struct LayoutSource<'a> {
    /// Whose file it is.
    pub kind: LayoutKind,
    /// The file as the person named it. Only shown in messages.
    pub file: &'a Path,
    /// The folder the file is in, absolute.
    pub folder: &'a Path,
    /// The home folder, absolute.
    pub home: &'a Path,
}

/// A checked layout: one to sixteen windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// The windows, in file order.
    pub windows: Vec<LayoutWindow>,
}

/// One window of a layout.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutWindow {
    /// The session the window belongs to; `None` is a plain window.
    pub session: Option<String>,
    /// What to do when the session exists already.
    pub if_exists: IfExists,
    /// The workspace to open on: a name, or a number as decimal digits.
    pub workspace: Option<String>,
    /// The monitor to open on.
    pub monitor: Option<String>,
    /// Columns and rows.
    pub size: Option<(u16, u16)>,
    /// Normal, maximized or full screen; `None` when the file does not say.
    pub state: Option<WindowState>,
    /// Whether this window gets the focus.
    pub focus: bool,
    /// The tabs, at least one.
    pub tabs: Vec<LayoutTab>,
}

/// One tab of a window.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutTab {
    /// The tab's name.
    pub name: Option<String>,
    /// Whether this tab is the one shown.
    pub focus: bool,
    /// The panes, at least one. The first has no split; each later one
    /// splits an earlier one.
    pub panes: Vec<LayoutPane>,
}

/// One pane of a tab.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutPane {
    /// The pane's name, unique in its tab.
    pub name: Option<String>,
    /// The folder the pane starts in, absolute: the pane's own, else the
    /// window's. `None` leaves it to the profile and the settings.
    pub cwd: Option<PathBuf>,
    /// The profile: the pane's own, else the window's. `None` is the
    /// default profile.
    pub profile: Option<String>,
    /// The program and its arguments; `None` starts the profile's shell.
    pub run: Option<Vec<String>>,
    /// Whether this pane has the focus in its tab.
    pub focus: bool,
    /// How this pane was split off; `None` for the first pane of a tab.
    pub split: Option<LayoutSplit>,
}

/// How a pane is split off an earlier pane of its tab.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutSplit {
    /// The side of the earlier pane the new pane takes.
    pub side: SplitSide,
    /// The index, in the tab, of the pane that is split. Always lower
    /// than the index of the pane that holds this value.
    pub of: usize,
    /// The share of the split the new pane takes, 0.1 to 0.9.
    pub ratio: f64,
}

/// `if_exists`: what to do when the window's session exists already.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IfExists {
    /// Attach to it and apply nothing else of that window.
    #[default]
    Attach,
    /// Stop before any window opens.
    Fail,
    /// Take the next free name.
    New,
}

/// `state`: how a window is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowState {
    /// Neither maximized nor full screen.
    Normal,
    /// Maximized.
    Maximized,
    /// Full screen.
    Fullscreen,
}

/// `split`: the side of the earlier pane a new pane takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitSide {
    /// To the right.
    Right,
    /// Below.
    Down,
    /// To the left.
    Left,
    /// Above.
    Up,
}

const IF_EXISTS: &[(&str, IfExists)] = &[
    ("attach", IfExists::Attach),
    ("fail", IfExists::Fail),
    ("new", IfExists::New),
];
const STATES: &[(&str, WindowState)] = &[
    ("normal", WindowState::Normal),
    ("maximized", WindowState::Maximized),
    ("fullscreen", WindowState::Fullscreen),
];
const SIDES: &[(&str, SplitSide)] = &[
    ("right", SplitSide::Right),
    ("down", SplitSide::Down),
    ("left", SplitSide::Left),
    ("up", SplitSide::Up),
];

fn word_of<T: Copy + PartialEq>(words: &[(&'static str, T)], value: T) -> &'static str {
    words
        .iter()
        .find(|(_, v)| *v == value)
        .map_or("", |(word, _)| word)
}

/// What a layout amounts to, for a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutSummary {
    /// Windows.
    pub windows: usize,
    /// Panes in all windows.
    pub panes: usize,
    /// Panes that start a program of their own.
    pub programs: usize,
}

impl Layout {
    /// Counts windows, panes and programs.
    pub fn summary(&self) -> LayoutSummary {
        let panes = self.panes();
        LayoutSummary {
            windows: self.windows.len(),
            panes: panes.clone().count(),
            programs: panes.filter(|p| p.run.is_some()).count(),
        }
    }

    /// Every pane, in file order.
    fn panes(&self) -> impl Iterator<Item = &LayoutPane> + Clone {
        self.windows
            .iter()
            .flat_map(|w| w.tabs.iter())
            .flat_map(|t| t.panes.iter())
    }

    /// Gives a name to every pane that a later pane splits without coming
    /// right after it, where it has none: a file can only point at such a
    /// pane by name. Call this before [`write_layout`] on a tree that was
    /// not read from a file. The names are `pane-1`, `pane-2` … by
    /// position, with a further number where that is taken.
    pub fn name_split_targets(&mut self) {
        for tab in self.windows.iter_mut().flat_map(|w| w.tabs.iter_mut()) {
            for index in 0..tab.panes.len() {
                let Some(split) = tab.panes[index].split else {
                    continue;
                };
                let of = split.of;
                if of + 1 == index || of >= index || tab.panes[of].name.is_some() {
                    continue;
                }
                let base = format!("pane-{}", of + 1);
                let mut name = base.clone();
                let mut n = 1usize;
                while tab.panes.iter().any(|p| p.name.as_deref() == Some(&name)) {
                    n += 1;
                    name = format!("{base}-{n}");
                }
                tab.panes[of].name = Some(name);
            }
        }
    }
}

// ---- positions and errors ----

/// A line and a column in the file, both from 1; the column counts
/// characters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pos {
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1.
    pub column: u32,
}

/// The part of a layout a message is about. The numbers are indexes into
/// the tree (from 0); a message shows them from 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutNode {
    /// The window, if the message is about one.
    pub window: Option<usize>,
    /// The tab in that window.
    pub tab: Option<usize>,
    /// The pane in that tab.
    pub pane: Option<usize>,
}

impl LayoutNode {
    /// The file as a whole.
    pub const FILE: Self = Self {
        window: None,
        tab: None,
        pane: None,
    };

    /// A window.
    pub fn window(window: usize) -> Self {
        Self {
            window: Some(window),
            ..Self::FILE
        }
    }

    /// A tab of a window.
    pub fn tab(window: usize, tab: usize) -> Self {
        Self {
            tab: Some(tab),
            ..Self::window(window)
        }
    }

    /// A pane of a tab.
    pub fn pane(window: usize, tab: usize, pane: usize) -> Self {
        Self {
            pane: Some(pane),
            ..Self::tab(window, tab)
        }
    }
}

impl std::fmt::Display for LayoutNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(window) = self.window else {
            return Ok(());
        };
        write!(f, "window {}", window.saturating_add(1))?;
        let Some(tab) = self.tab else {
            return Ok(());
        };
        write!(f, ", tab {}", tab.saturating_add(1))?;
        match self.pane {
            Some(pane) => write!(f, ", pane {}", pane.saturating_add(1)),
            None => Ok(()),
        }
    }
}

/// One thing wrong with a layout file: where, which part, and a sentence.
/// The sentence never holds file content beyond an escaped key name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutError {
    /// The file, as the caller named it.
    pub file: PathBuf,
    /// Where in the file.
    pub pos: Pos,
    /// The window, tab and pane it is about.
    pub node: LayoutNode,
    /// One sentence.
    pub message: String,
}

impl LayoutError {
    /// An error about `node` at `pos`. The apply step uses this to report
    /// a missing folder or profile in the same form as a parse error.
    pub fn new(file: &Path, pos: Pos, node: LayoutNode, message: impl Into<String>) -> Self {
        Self {
            file: file.to_path_buf(),
            pos,
            node,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}: ",
            shown_path(&self.file),
            self.pos.line,
            self.pos.column
        )?;
        if self.node.window.is_some() {
            write!(f, "{}: ", self.node)?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for LayoutError {}

/// Where the parts of a parsed layout stand in the file, index for index
/// with the tree, so a later step can name the line of a folder or a
/// profile that does not exist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Positions {
    /// One entry per window.
    pub windows: Vec<WindowPos>,
}

/// Where a window stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowPos {
    /// The window's header.
    pub at: Pos,
    /// Its `session` value.
    pub session: Option<Pos>,
    /// One entry per tab.
    pub tabs: Vec<TabPos>,
}

/// Where a tab stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabPos {
    /// The tab's header; the window's when the file wrote no tab.
    pub at: Pos,
    /// One entry per pane.
    pub panes: Vec<PanePos>,
}

/// Where a pane stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanePos {
    /// The pane's header; the tab's when the file wrote no pane.
    pub at: Pos,
    /// The `cwd` value the pane's folder came from (its own or the
    /// window's).
    pub cwd: Option<Pos>,
    /// The `profile` value the pane's profile came from.
    pub profile: Option<Pos>,
    /// The pane's `run` list.
    pub run: Option<Pos>,
}

/// A layout that passed every check, with the places of its parts.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedLayout {
    /// The tree.
    pub layout: Layout,
    /// Where its parts stand in the file.
    pub positions: Positions,
}

/// Line starts of a text, for turning byte offsets into positions.
struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|&(_, b)| b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self { text, starts }
    }

    fn pos(&self, offset: usize) -> Pos {
        let mut offset = offset.min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.starts.partition_point(|&s| s <= offset).max(1);
        let start = self.starts[line - 1];
        let column = self.text[start..offset].chars().count() + 1;
        Pos {
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    }
}

// ---- reading ----

/// Reads a layout file's bytes, at most one byte more than
/// [`MAX_FILE_BYTES`] (so [`parse_layout`] reports a file that is too
/// large). The file must be a regular file: a pipe, a device or a folder
/// under the name is refused without being opened, and on Unix the open
/// never waits, so a pipe put there in between cannot stall the caller.
/// These are the bytes to hash, to parse and to apply: read the file
/// once.
pub fn read_layout_file(path: &Path) -> Result<Vec<u8>, LayoutError> {
    use std::io::Read as _;
    let fail = |what: &str, e: &std::io::Error| {
        LayoutError::new(
            path,
            Pos { line: 1, column: 1 },
            LayoutNode::FILE,
            format!("{what}: {}", e.kind()),
        )
    };
    let not_regular = || {
        LayoutError::new(
            path,
            Pos { line: 1, column: 1 },
            LayoutNode::FILE,
            "this is not a regular file",
        )
    };
    // Looked at before it is opened: opening a device or a pipe can have
    // an effect of its own, so only a regular file is opened at all. The
    // open file is looked at again, as the name can change in between.
    let regular = std::fs::metadata(path)
        .map_err(|e| fail("cannot open the file", &e))?
        .is_file();
    if !regular {
        return Err(not_regular());
    }
    let file = crate::layout_trust::open_for_reading(path, false)
        .map_err(|e| fail("cannot open the file", &e))?;
    let regular = file
        .metadata()
        .map_err(|e| fail("cannot open the file", &e))?
        .is_file();
    if !regular {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| fail("cannot read the file", &e))?;
    Ok(bytes)
}

/// Parses a layout file. Either the whole file is good and the tree comes
/// back, or the errors do: all of them up to [`MAX_ERRORS`], in file
/// order. A file with an error is never returned in part.
pub fn parse_layout(
    bytes: &[u8],
    source: &LayoutSource<'_>,
) -> Result<ParsedLayout, Vec<LayoutError>> {
    let whole_file = |pos: Pos, message: &str| {
        vec![LayoutError::new(
            source.file,
            pos,
            LayoutNode::FILE,
            message,
        )]
    };
    if bytes.len() > MAX_FILE_BYTES {
        return Err(whole_file(
            Pos { line: 1, column: 1 },
            "the file is larger than 256 KiB",
        ));
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => {
            let good = std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or("");
            let pos = Lines::new(good).pos(good.len());
            return Err(whole_file(pos, "the file is not valid UTF-8"));
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (doc, syntax) = DeTable::parse_recoverable(text);
    let mut parser = Parser {
        source,
        lines: Lines::new(text),
        errors: Vec::new(),
        panes: 0,
        programs: 0,
        focused_window: false,
    };
    if !syntax.is_empty() {
        let headers = headers(doc.get_ref());
        for e in &syntax {
            let Some(span) = e.span() else {
                parser.err(0, LayoutNode::FILE, || syntax_sentence(e.message(), None));
                continue;
            };
            // Only a key that is given twice is known to stand inside a
            // part; any other syntax error is about the text itself.
            let duplicate = e.message().starts_with("duplicate key");
            let node = match headers.partition_point(|&(at, _)| at <= span.start) {
                n if duplicate && n > 0 => headers[n - 1].1,
                _ => LayoutNode::FILE,
            };
            let key = text.get(span.clone());
            parser.err(span.start, node, || syntax_sentence(e.message(), key));
        }
        return Err(parser.finish());
    }
    let (layout, positions) = parser.document(doc.get_ref());
    if parser.errors.is_empty() {
        Ok(ParsedLayout { layout, positions })
    } else {
        Err(parser.finish())
    }
}

/// The sentence for a syntax error of the TOML library. Its own message
/// is a fixed description plus the tokens it expected, never file content;
/// it is still reduced to printable ASCII here.
fn syntax_sentence(message: &str, key: Option<&str>) -> String {
    if message.starts_with("duplicate key") {
        let bare = key.filter(|k| {
            !k.is_empty()
                && k.len() <= MAX_SHOWN_KEY_BYTES
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
        return match bare {
            Some(key) => format!("\"{key}\" is given twice"),
            None => "a key is given twice".to_owned(),
        };
    }
    let plain: String = message
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(200)
        .collect();
    format!("this is not valid TOML: {plain}")
}

/// The header offsets of the windows, tabs and panes of a document that
/// did not parse cleanly, lowest first, to say which part a syntax error
/// is in. Bounded: at most 4096 entries.
fn headers(doc: &DeTable<'_>) -> Vec<(usize, LayoutNode)> {
    const MAX: usize = 4096;
    fn tables<'t, 'i>(
        table: &'t DeTable<'i>,
        key: &str,
    ) -> impl Iterator<Item = (usize, &'t DeTable<'i>)> {
        table
            .iter()
            .filter(move |(k, _)| k.get_ref().as_ref() == key)
            .filter_map(|(_, v)| match v.get_ref() {
                DeValue::Array(items) => Some(items),
                _ => None,
            })
            .flat_map(|items| items.iter())
            .filter_map(|item| match item.get_ref() {
                DeValue::Table(t) => Some((item.span().start, t)),
                _ => None,
            })
    }
    let mut out = Vec::new();
    'all: for (w, (at, window)) in tables(doc, "window").enumerate() {
        out.push((at, LayoutNode::window(w)));
        for (t, (at, tab)) in tables(window, "tab").enumerate() {
            out.push((at, LayoutNode::tab(w, t)));
            for (p, (at, _)) in tables(tab, "pane").enumerate() {
                out.push((at, LayoutNode::pane(w, t, p)));
                if out.len() >= MAX {
                    break 'all;
                }
            }
            if out.len() >= MAX {
                break 'all;
            }
        }
        if out.len() >= MAX {
            break 'all;
        }
    }
    out.sort_by_key(|&(at, _)| at);
    out
}

type Value<'t, 'i> = &'t Spanned<DeValue<'i>>;

/// A value with the byte offset it came from.
type Placed<T> = Option<(T, usize)>;

struct Parser<'a> {
    source: &'a LayoutSource<'a>,
    lines: Lines<'a>,
    /// The errors with the lowest offsets, lowest first, at most
    /// [`MAX_ERRORS`].
    errors: Vec<(usize, LayoutNode, String)>,
    panes: usize,
    programs: usize,
    focused_window: bool,
}

/// The keys of a pane, as read; checked against the panes before it
/// afterwards.
#[derive(Default)]
struct PaneKeys {
    name: Placed<String>,
    cwd: Placed<PathBuf>,
    profile: Placed<String>,
    run: Placed<Vec<String>>,
    focus: Placed<bool>,
    split: Placed<Option<SplitSide>>,
    of: Placed<Option<String>>,
    ratio: Placed<Option<f64>>,
}

impl Parser<'_> {
    /// Records an error unless twenty with lower offsets are held.
    fn err(&mut self, offset: usize, node: LayoutNode, message: impl FnOnce() -> String) {
        let at = self.errors.partition_point(|&(o, _, _)| o <= offset);
        if at >= MAX_ERRORS {
            return;
        }
        self.errors.insert(at, (offset, node, message()));
        self.errors.truncate(MAX_ERRORS);
    }

    fn finish(self) -> Vec<LayoutError> {
        self.errors
            .into_iter()
            .map(|(offset, node, message)| {
                LayoutError::new(self.source.file, self.lines.pos(offset), node, message)
            })
            .collect()
    }

    fn pos(&self, offset: usize) -> Pos {
        self.lines.pos(offset)
    }

    fn unknown(&mut self, key: &Spanned<toml::de::DeString<'_>>, node: LayoutNode) {
        let name: &str = key.get_ref();
        self.err(key.span().start, node, || {
            format!("{} is not a key a layout knows here", shown_key(name))
        });
    }

    fn text<'t>(&mut self, key: &str, v: Value<'t, '_>, node: LayoutNode) -> Option<&'t str> {
        match v.get_ref() {
            DeValue::String(s) => Some(s.as_ref()),
            _ => {
                self.err(v.span().start, node, || {
                    format!("\"{key}\" must be a string")
                });
                None
            }
        }
    }

    fn flag(&mut self, key: &str, v: Value<'_, '_>, node: LayoutNode) -> Placed<bool> {
        match v.get_ref() {
            DeValue::Boolean(b) => Some((*b, v.span().start)),
            _ => {
                self.err(v.span().start, node, || {
                    format!("\"{key}\" must be true or false")
                });
                None
            }
        }
    }

    fn choice<T: Copy>(
        &mut self,
        key: &str,
        v: Value<'_, '_>,
        node: LayoutNode,
        words: &[(&'static str, T)],
    ) -> Option<T> {
        let found = match v.get_ref() {
            DeValue::String(s) => words.iter().find(|(w, _)| *w == s.as_ref()),
            _ => None,
        };
        if found.is_none() {
            self.err(v.span().start, node, || {
                let mut list = String::new();
                for (i, (word, _)) in words.iter().enumerate() {
                    list.push_str(match i {
                        0 => "",
                        i if i + 1 == words.len() => " or ",
                        _ => ", ",
                    });
                    list.push('"');
                    list.push_str(word);
                    list.push('"');
                }
                format!("\"{key}\" must be {list}")
            });
        }
        found.map(|(_, value)| *value)
    }

    /// A tab, pane or profile name.
    fn label(&mut self, key: &str, v: Value<'_, '_>, node: LayoutNode) -> Option<String> {
        let s = self.text(key, v, node)?;
        if valid_label(s) {
            return Some(s.to_owned());
        }
        self.err(v.span().start, node, || {
            format!("\"{key}\" must be 1 to 64 bytes without control or text direction characters")
        });
        None
    }

    fn place(&mut self, key: &str, v: Value<'_, '_>, node: LayoutNode) -> Option<String> {
        let numbered = key == "workspace";
        let found = match v.get_ref() {
            DeValue::String(s) if valid_place_name(s) => Some(s.to_string()),
            DeValue::Integer(i) if numbered => integer(i)
                .filter(|n| (1..=i64::from(i32::MAX)).contains(n))
                .map(|n| n.to_string()),
            _ => None,
        };
        if found.is_none() {
            self.err(v.span().start, node, || {
                let name =
                    "a name of 1 to 128 letters, digits, \"_\", \".\", \":\", \"+\" or \"-\"";
                if numbered {
                    format!("\"{key}\" must be a number from 1 to 2147483647 or {name}")
                } else {
                    format!("\"{key}\" must be {name}")
                }
            });
        }
        found
    }

    fn folder(&mut self, v: Value<'_, '_>, node: LayoutNode) -> Placed<PathBuf> {
        let s = self.text("cwd", v, node)?;
        let at = v.span().start;
        if s.is_empty() || s.len() > MAX_FOLDER_BYTES {
            self.err(at, node, || {
                "\"cwd\" must be a folder of 1 to 4096 bytes".to_owned()
            });
            return None;
        }
        if s.contains('\0') {
            self.err(at, node, || {
                "\"cwd\" must not contain a NUL character".to_owned()
            });
            return None;
        }
        match resolve_folder(s, self.source) {
            Some(folder) => Some((folder, at)),
            None => {
                self.err(at, node, || {
                    "\"cwd\" must give an absolute folder of at most 4096 bytes".to_owned()
                });
                None
            }
        }
    }

    fn size(&mut self, v: Value<'_, '_>, node: LayoutNode) -> Option<(u16, u16)> {
        let (min_columns, max_columns) = keys::int_range("window.columns");
        let (min_rows, max_rows) = keys::int_range("window.rows");
        let found = match v.get_ref() {
            DeValue::Array(items) if items.len() == 2 => {
                let number = |item: Value<'_, '_>, min: i64, max: i64| match item.get_ref() {
                    DeValue::Integer(i) => integer(i)
                        .filter(|n| (min..=max).contains(n))
                        .and_then(|n| u16::try_from(n).ok()),
                    _ => None,
                };
                number(&items[0], min_columns, max_columns)
                    .zip(number(&items[1], min_rows, max_rows))
            }
            _ => None,
        };
        if found.is_none() {
            self.err(v.span().start, node, || {
                format!(
                    "\"size\" must be two whole numbers, columns from {min_columns} to \
                     {max_columns} and rows from {min_rows} to {max_rows}"
                )
            });
        }
        found
    }

    fn run(&mut self, v: Value<'_, '_>, node: LayoutNode) -> Placed<Vec<String>> {
        let at = v.span().start;
        let items = match v.get_ref() {
            DeValue::Array(items) => items,
            _ => {
                self.err(at, node, || {
                    "\"run\" must be a list of arguments such as [\"make\", \"watch\"]; for a \
                     shell command line, name the shell: run = [\"sh\", \"-c\", \"...\"]"
                        .to_owned()
                });
                return None;
            }
        };
        if items.is_empty() || items.len() > MAX_ARGS {
            self.err(at, node, || {
                "\"run\" must have 1 to 64 arguments".to_owned()
            });
            return None;
        }
        let mut good = true;
        let mut args = Vec::with_capacity(items.len());
        for item in items.iter() {
            let problem = match item.get_ref() {
                DeValue::String(s) if s.is_empty() => Some("an argument of \"run\" is empty"),
                DeValue::String(s) if s.len() > MAX_ARG_BYTES => {
                    Some("an argument of \"run\" is longer than 4096 bytes")
                }
                DeValue::String(s) if s.contains('\0') => {
                    Some("an argument of \"run\" contains a NUL character")
                }
                DeValue::String(s) => {
                    args.push(s.to_string());
                    None
                }
                _ => Some("every argument of \"run\" must be a string"),
            };
            if let Some(problem) = problem {
                good = false;
                self.err(item.span().start, node, || problem.to_owned());
            }
        }
        self.programs += 1;
        if self.programs == MAX_PROGRAMS + 1 {
            self.err(at, node, || {
                "a layout can start at most 64 programs".to_owned()
            });
        }
        good.then_some((args, at))
    }

    fn ratio(&mut self, v: Value<'_, '_>, node: LayoutNode) -> Option<f64> {
        let found = match v.get_ref() {
            DeValue::Float(f) => f.as_str().replace('_', "").parse::<f64>().ok(),
            _ => None,
        }
        .filter(|r| (MIN_RATIO..=MAX_RATIO).contains(r));
        if found.is_none() {
            self.err(v.span().start, node, || {
                "\"ratio\" must be a number from 0.1 to 0.9".to_owned()
            });
        }
        found
    }

    /// The tables under an array-of-tables key, at most `max`, with the
    /// offset of each header.
    fn tables<'t, 'i>(
        &mut self,
        key: &Spanned<toml::de::DeString<'_>>,
        v: Value<'t, 'i>,
        node: LayoutNode,
        max: usize,
        header: &str,
        too_many: &str,
    ) -> Vec<(usize, &'t DeTable<'i>)> {
        let shape = || {
            let name: &str = key.get_ref();
            format!("\"{name}\" must be written as {header}")
        };
        let DeValue::Array(items) = v.get_ref() else {
            self.err(key.span().start, node, shape);
            return Vec::new();
        };
        let mut out = Vec::with_capacity(items.len().min(max));
        for (i, item) in items.iter().enumerate() {
            if i == max {
                self.err(item.span().start, node, || too_many.to_owned());
                break;
            }
            match item.get_ref() {
                DeValue::Table(table) => out.push((item.span().start, table)),
                _ => self.err(item.span().start, node, shape),
            }
        }
        out
    }

    fn document(&mut self, doc: &DeTable<'_>) -> (Layout, Positions) {
        let mut version = false;
        // No `window` key, or an empty list: said once. A `window` key of
        // the wrong shape has its own error.
        let mut no_window = true;
        let mut windows = Vec::new();
        for (key, value) in doc.iter() {
            match key.get_ref().as_ref() {
                "version" => {
                    version = true;
                    let one =
                        matches!(value.get_ref(), DeValue::Integer(i) if integer(i) == Some(1));
                    if !one {
                        self.err(value.span().start, LayoutNode::FILE, || {
                            "\"version\" must be 1".to_owned()
                        });
                    }
                }
                "window" => {
                    no_window = matches!(value.get_ref(), DeValue::Array(a) if a.is_empty());
                    windows = self.tables(
                        key,
                        value,
                        LayoutNode::FILE,
                        MAX_WINDOWS,
                        "[[window]]",
                        "a layout can have at most 16 windows",
                    );
                }
                _ => self.unknown(key, LayoutNode::FILE),
            }
        }
        if !version {
            self.err(0, LayoutNode::FILE, || {
                "\"version\" is missing; add the line version = 1".to_owned()
            });
        }
        if no_window {
            self.err(0, LayoutNode::FILE, || {
                "a layout needs at least one [[window]]".to_owned()
            });
        }
        let mut layout = Layout {
            windows: Vec::with_capacity(windows.len()),
        };
        let mut positions = Positions::default();
        for (w, (at, table)) in windows.into_iter().enumerate() {
            let (window, pos) = self.window(w, at, table);
            layout.windows.push(window);
            positions.windows.push(pos);
        }
        (layout, positions)
    }

    fn window(&mut self, w: usize, at: usize, table: &DeTable<'_>) -> (LayoutWindow, WindowPos) {
        let node = LayoutNode::window(w);
        let mut window = LayoutWindow {
            session: None,
            if_exists: IfExists::default(),
            workspace: None,
            monitor: None,
            size: None,
            state: None,
            focus: false,
            tabs: Vec::new(),
        };
        let mut pos = WindowPos {
            at: self.pos(at),
            session: None,
            tabs: Vec::new(),
        };
        let mut if_exists_at = None;
        let mut profile: Placed<String> = None;
        let mut cwd: Placed<PathBuf> = None;
        let mut tabs = Vec::new();
        for (key, value) in table.iter() {
            let value_at = value.span().start;
            match key.get_ref().as_ref() {
                "session" => {
                    let name = self.text("session", value, node);
                    match name {
                        Some(name) if valid_layout_name(name) => {
                            window.session = Some(name.to_owned());
                            pos.session = Some(self.pos(value_at));
                        }
                        Some(_) => self.err(value_at, node, || {
                            "\"session\" must be 1 to 64 letters, digits, \".\", \"_\" or \"-\""
                                .to_owned()
                        }),
                        None => {}
                    }
                }
                "if_exists" => {
                    if_exists_at = Some(key.span().start);
                    if let Some(v) = self.choice("if_exists", value, node, IF_EXISTS) {
                        window.if_exists = v;
                    }
                }
                "profile" => {
                    profile = self
                        .label("profile", value, node)
                        .map(|name| (name, value_at));
                }
                "cwd" => cwd = self.folder(value, node),
                "workspace" => window.workspace = self.place("workspace", value, node),
                "monitor" => window.monitor = self.place("monitor", value, node),
                "size" => window.size = self.size(value, node),
                "state" => window.state = self.choice("state", value, node, STATES),
                "focus" => {
                    if let Some((true, focus_at)) = self.flag("focus", value, node) {
                        if self.focused_window {
                            self.err(focus_at, node, || {
                                "only one window can have \"focus\"".to_owned()
                            });
                        }
                        self.focused_window = true;
                        window.focus = true;
                    }
                }
                "tab" => {
                    tabs = self.tables(
                        key,
                        value,
                        node,
                        MAX_TABS,
                        "[[window.tab]]",
                        "a window can have at most 32 tabs",
                    );
                }
                _ => self.unknown(key, node),
            }
        }
        if let Some(key_at) = if_exists_at
            && window.session.is_none()
            && !table.iter().any(|(k, _)| k.get_ref().as_ref() == "session")
        {
            self.err(key_at, node, || {
                "\"if_exists\" needs a \"session\" in the same window".to_owned()
            });
        }
        if tabs.is_empty() {
            // A window without a tab is one tab with one pane.
            let (tab, tab_pos) = self.tab(w, 0, at, None, &profile, &cwd);
            window.tabs.push(tab);
            pos.tabs.push(tab_pos);
        }
        let mut focused = false;
        for (t, (tab_at, tab_table)) in tabs.into_iter().enumerate() {
            let (tab, tab_pos) = self.tab(w, t, tab_at, Some(tab_table), &profile, &cwd);
            if tab.focus && std::mem::replace(&mut focused, true) {
                let focus_at = tab_table
                    .iter()
                    .find(|(k, _)| k.get_ref().as_ref() == "focus")
                    .map_or(tab_at, |(_, v)| v.span().start);
                self.err(focus_at, LayoutNode::tab(w, t), || {
                    "only one tab of a window can have \"focus\"".to_owned()
                });
            }
            window.tabs.push(tab);
            pos.tabs.push(tab_pos);
        }
        (window, pos)
    }

    fn tab(
        &mut self,
        w: usize,
        t: usize,
        at: usize,
        table: Option<&DeTable<'_>>,
        profile: &Placed<String>,
        cwd: &Placed<PathBuf>,
    ) -> (LayoutTab, TabPos) {
        let node = LayoutNode::tab(w, t);
        let mut tab = LayoutTab {
            name: None,
            focus: false,
            panes: Vec::new(),
        };
        let mut pos = TabPos {
            at: self.pos(at),
            panes: Vec::new(),
        };
        let mut panes = Vec::new();
        for (key, value) in table.into_iter().flat_map(|t| t.iter()) {
            match key.get_ref().as_ref() {
                "name" => tab.name = self.label("name", value, node),
                "focus" => {
                    tab.focus = self.flag("focus", value, node).is_some_and(|(f, _)| f);
                }
                "pane" => {
                    panes = self.tables(
                        key,
                        value,
                        node,
                        MAX_PANES_PER_TAB,
                        "[[window.tab.pane]]",
                        "a tab can have at most 16 panes",
                    );
                }
                _ => self.unknown(key, node),
            }
        }
        // A tab without a pane is one pane.
        let panes: Vec<(usize, Option<&DeTable<'_>>)> = if panes.is_empty() {
            vec![(at, None)]
        } else {
            panes.into_iter().map(|(at, t)| (at, Some(t))).collect()
        };
        let mut focused = false;
        for (p, (pane_at, pane_table)) in panes.into_iter().enumerate() {
            let node = LayoutNode::pane(w, t, p);
            self.panes += 1;
            if self.panes == MAX_PANES + 1 {
                self.err(pane_at, node, || {
                    "a layout can have at most 128 panes".to_owned()
                });
            }
            let keys = match pane_table {
                Some(table) => self.pane_keys(node, table),
                None => PaneKeys::default(),
            };
            let (pane, pane_pos) = self.pane(node, pane_at, keys, &tab.panes, profile, cwd);
            if pane.focus && std::mem::replace(&mut focused, true) {
                let focus_at = pane_table
                    .into_iter()
                    .flat_map(|t| t.iter())
                    .find(|(k, _)| k.get_ref().as_ref() == "focus")
                    .map_or(pane_at, |(_, v)| v.span().start);
                self.err(focus_at, node, || {
                    "only one pane of a tab can have \"focus\"".to_owned()
                });
            }
            tab.panes.push(pane);
            pos.panes.push(pane_pos);
        }
        (tab, pos)
    }

    fn pane_keys(&mut self, node: LayoutNode, table: &DeTable<'_>) -> PaneKeys {
        // A first pane is told that it cannot have these keys, at the key;
        // their values are not looked at.
        let first = node.pane == Some(0);
        let mut keys = PaneKeys::default();
        for (key, value) in table.iter() {
            let at = value.span().start;
            let key_at = key.span().start;
            match key.get_ref().as_ref() {
                "name" => keys.name = self.label("name", value, node).map(|name| (name, at)),
                "cwd" => keys.cwd = self.folder(value, node),
                "profile" => {
                    keys.profile = self.label("profile", value, node).map(|name| (name, at));
                }
                "run" => keys.run = self.run(value, node),
                "focus" => keys.focus = self.flag("focus", value, node),
                "split" if first => keys.split = Some((None, key_at)),
                "of" if first => keys.of = Some((None, key_at)),
                "ratio" if first => keys.ratio = Some((None, key_at)),
                "split" => keys.split = Some((self.choice("split", value, node, SIDES), at)),
                "of" => keys.of = Some((self.text("of", value, node).map(str::to_owned), at)),
                "ratio" => keys.ratio = Some((self.ratio(value, node), at)),
                _ => self.unknown(key, node),
            }
        }
        keys
    }

    fn pane(
        &mut self,
        node: LayoutNode,
        at: usize,
        keys: PaneKeys,
        earlier: &[LayoutPane],
        profile: &Placed<String>,
        cwd: &Placed<PathBuf>,
    ) -> (LayoutPane, PanePos) {
        let first = earlier.is_empty();
        let mut name = None;
        if let Some((wanted, name_at)) = keys.name {
            if earlier.iter().any(|p| p.name.as_ref() == Some(&wanted)) {
                self.err(name_at, node, || {
                    "\"name\" is already the name of another pane of this tab".to_owned()
                });
            } else {
                name = Some(wanted);
            }
        }
        let mut split = None;
        if first {
            let given = [
                ("split", keys.split.as_ref().map(|&(_, at)| at)),
                ("of", keys.of.as_ref().map(|&(_, at)| at)),
                ("ratio", keys.ratio.as_ref().map(|&(_, at)| at)),
            ];
            for (key, key_at) in given {
                if let Some(key_at) = key_at {
                    self.err(key_at, node, || {
                        format!("the first pane of a tab cannot have \"{key}\"")
                    });
                }
            }
        } else {
            let of = match &keys.of {
                None => Some(earlier.len() - 1),
                Some((None, _)) => None,
                Some((Some(wanted), of_at)) => {
                    let found = earlier.iter().position(|p| p.name.as_ref() == Some(wanted));
                    if found.is_none() {
                        self.err(*of_at, node, || {
                            "\"of\" must be the name of an earlier pane of this tab".to_owned()
                        });
                    }
                    found
                }
            };
            let ratio = match keys.ratio {
                None => Some(DEFAULT_RATIO),
                Some((ratio, _)) => ratio,
            };
            match keys.split {
                None => self.err(at, node, || {
                    "\"split\" is missing; every pane after the first of a tab needs one".to_owned()
                }),
                Some((side, _)) => {
                    if let (Some(side), Some(of), Some(ratio)) = (side, of, ratio) {
                        split = Some(LayoutSplit { side, of, ratio });
                    }
                }
            }
        }
        let pos = PanePos {
            at: self.pos(at),
            cwd: keys
                .cwd
                .as_ref()
                .or(cwd.as_ref())
                .map(|&(_, at)| self.pos(at)),
            profile: keys
                .profile
                .as_ref()
                .or(profile.as_ref())
                .map(|&(_, at)| self.pos(at)),
            run: keys.run.as_ref().map(|&(_, at)| self.pos(at)),
        };
        let pane = LayoutPane {
            name,
            cwd: keys.cwd.or_else(|| cwd.clone()).map(|(folder, _)| folder),
            profile: keys
                .profile
                .or_else(|| profile.clone())
                .map(|(name, _)| name),
            run: keys.run.map(|(args, _)| args),
            focus: keys.focus.is_some_and(|(focus, _)| focus),
            split,
        };
        (pane, pos)
    }
}

fn integer(i: &toml::de::DeInteger<'_>) -> Option<i64> {
    i64::from_str_radix(i.as_str(), i.radix()).ok()
}

/// The folder `text` names: `~` and `~/…` start at the home folder, an
/// absolute path is itself, anything else starts at the home folder (user
/// layout) or the file's folder (project file). `None` when the result is
/// not absolute or longer than [`MAX_FOLDER_BYTES`].
fn resolve_folder(text: &str, source: &LayoutSource<'_>) -> Option<PathBuf> {
    let under_home = if text == "~" {
        Some("")
    } else {
        text.strip_prefix("~/")
            .or_else(|| text.strip_prefix("~\\").filter(|_| cfg!(windows)))
    };
    let (mut out, rest) = match under_home {
        Some(rest) => (source.home.to_path_buf(), Path::new(rest)),
        None if Path::new(text).is_absolute() => (PathBuf::new(), Path::new(text)),
        None => {
            let base = match source.kind {
                LayoutKind::User => source.home,
                LayoutKind::Project => source.folder,
            };
            (base.to_path_buf(), Path::new(text))
        }
    };
    let absolute = out.as_os_str().is_empty();
    for part in rest.components() {
        match part {
            // Only an absolute path may bring its own root; elsewhere a
            // root or a drive would replace the base.
            Component::Prefix(_) | Component::RootDir if absolute => out.push(part.as_os_str()),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Normal(_) => out.push(part.as_os_str()),
        }
    }
    (out.is_absolute() && out.as_os_str().len() <= MAX_FOLDER_BYTES).then_some(out)
}

// ---- writing ----

/// What a shell pane was running when a layout was saved: written as a
/// comment, never as `run`, because the process itself controls that text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasRunning {
    /// The window's index.
    pub window: usize,
    /// The tab's index in the window.
    pub tab: usize,
    /// The pane's index in the tab.
    pub pane: usize,
    /// The foreground command's arguments, as read.
    pub command: Vec<String>,
}

/// Why a tree could not be written as a layout file.
#[derive(Clone, Debug, PartialEq)]
pub enum WriteError {
    /// A pane's folder is not absolute or not UTF-8 text.
    Folder(LayoutNode),
    /// A pane splits an earlier pane that is not the one right before it
    /// and has no name ([`Layout::name_split_targets`] gives it one).
    UnnamedTarget(LayoutNode),
    /// The tree breaks a rule of the file format; these are the errors
    /// the written text would get.
    Invalid(Vec<LayoutError>),
    /// The written text would read back as a different tree (for example
    /// `if_exists` on a window without a session, which a file cannot
    /// say).
    Changed,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Folder(node) => write!(f, "{node}: the folder is not an absolute path in UTF-8"),
            Self::UnnamedTarget(node) => {
                write!(f, "{node}: the pane it splits has no name to point at")
            }
            Self::Invalid(errors) => match errors.first() {
                Some(e) => write!(f, "{e}"),
                None => f.write_str("the layout breaks a rule of the file format"),
            },
            Self::Changed => f.write_str("the layout cannot be written without changing it"),
        }
    }
}

impl std::error::Error for WriteError {}

/// A TOML basic string. Everything [`is_never_raw`] is written as a
/// `\u` escape, so a saved file holds no invisible character either.
fn toml_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if is_never_raw(c) => {
                let n = u32::from(c);
                if n <= 0xFFFF {
                    out.push_str(&format!("\\u{n:04X}"));
                } else {
                    out.push_str(&format!("\\U{n:08X}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn toml_line(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(" = ");
    toml_string(out, value);
    out.push('\n');
}

/// The comment line for a foreground command: every argument in quotes
/// ([`quoted`]), so no argument can end the line; at most
/// 1024 bytes, cut between arguments with `...` when longer.
pub fn was_running_comment(command: &[String]) -> String {
    let mut out = String::from("# was running:");
    for (i, arg) in command.iter().enumerate() {
        let shown = quoted(arg);
        if i >= MAX_ARGS || out.len() + 1 + shown.len() > MAX_COMMENT_BYTES {
            out.push_str(" ...");
            break;
        }
        out.push(' ');
        out.push_str(&shown);
    }
    out
}

/// Writes `layout` as a layout file. The text parses back to the same
/// tree: this is checked before it is returned, and a tree that cannot be
/// written faithfully is refused.
///
/// `run` is written for exactly the panes whose [`LayoutPane::run`] is
/// set, with exactly that list: set it only for a pane that was started
/// with an explicit argument list. A command read from a running process
/// goes into `was_running` and becomes a comment in that pane's table.
pub fn write_layout(layout: &Layout, was_running: &[WasRunning]) -> Result<String, WriteError> {
    let mut out = String::from("version = 1\n");
    for (w, window) in layout.windows.iter().enumerate() {
        out.push_str("\n[[window]]\n");
        if let Some(session) = &window.session {
            toml_line(&mut out, "session", session);
            if window.if_exists != IfExists::Attach {
                toml_line(&mut out, "if_exists", word_of(IF_EXISTS, window.if_exists));
            }
        }
        if let Some(workspace) = &window.workspace {
            toml_line(&mut out, "workspace", workspace);
        }
        if let Some(monitor) = &window.monitor {
            toml_line(&mut out, "monitor", monitor);
        }
        if let Some((columns, rows)) = window.size {
            out.push_str(&format!("size = [{columns}, {rows}]\n"));
        }
        if let Some(state) = window.state {
            toml_line(&mut out, "state", word_of(STATES, state));
        }
        if window.focus {
            out.push_str("focus = true\n");
        }
        for (t, tab) in window.tabs.iter().enumerate() {
            out.push_str("\n[[window.tab]]\n");
            if let Some(name) = &tab.name {
                toml_line(&mut out, "name", name);
            }
            if tab.focus {
                out.push_str("focus = true\n");
            }
            for (p, pane) in tab.panes.iter().enumerate() {
                let node = LayoutNode::pane(w, t, p);
                out.push_str("\n[[window.tab.pane]]\n");
                if let Some(name) = &pane.name {
                    toml_line(&mut out, "name", name);
                }
                if let Some(cwd) = &pane.cwd {
                    match cwd.to_str() {
                        Some(text) if cwd.is_absolute() => toml_line(&mut out, "cwd", text),
                        _ => return Err(WriteError::Folder(node)),
                    }
                }
                if let Some(profile) = &pane.profile {
                    toml_line(&mut out, "profile", profile);
                }
                for note in was_running
                    .iter()
                    .filter(|n| (n.window, n.tab, n.pane) == (w, t, p))
                {
                    out.push_str(&was_running_comment(&note.command));
                    out.push('\n');
                }
                if let Some(run) = &pane.run {
                    out.push_str("run = [");
                    for (i, arg) in run.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        toml_string(&mut out, arg);
                    }
                    out.push_str("]\n");
                }
                if pane.focus {
                    out.push_str("focus = true\n");
                }
                if let Some(split) = pane.split {
                    toml_line(&mut out, "split", word_of(SIDES, split.side));
                    if split.of + 1 != p {
                        match tab.panes.get(split.of).and_then(|p| p.name.as_ref()) {
                            Some(name) => toml_line(&mut out, "of", name),
                            None => return Err(WriteError::UnnamedTarget(node)),
                        }
                    }
                    out.push_str(&format!("ratio = {:?}\n", split.ratio));
                }
            }
        }
        // A tree bigger than any file may be is not written out in full.
        if out.len() > 2 * MAX_FILE_BYTES {
            break;
        }
    }
    // Every folder is absolute, so neither the kind nor the folders given
    // here take part in reading the text back.
    let root = Path::new("/");
    let source = LayoutSource {
        kind: LayoutKind::User,
        file: Path::new("layout"),
        folder: root,
        home: root,
    };
    match parse_layout(out.as_bytes(), &source) {
        Ok(parsed) if parsed.layout == *layout => Ok(out),
        Ok(_) => Err(WriteError::Changed),
        Err(errors) => Err(WriteError::Invalid(errors)),
    }
}

// ---- the trust text ----

/// The last line of the trust prompt, after [`trust_summary`]. The answer
/// that trusts the file is the three letters `yes`.
pub const TRUST_QUESTION: &str = "Type yes to trust this file: ";

/// What a project file would do, as the text shown before it is trusted
/// and by a check that applies nothing: the same bytes in both places.
///
/// `file` is the path the trust record is about and `sha256` the hash of
/// the bytes that were parsed. `find_on_path` looks up a program name
/// without a slash and returns where it was found; a name with a slash is
/// resolved here against the pane's folder. Every program, folder and
/// profile is listed and nothing is cut short. Every value from the file
/// goes through [`quoted`] or [`shown_path`], so the text holds no raw
/// control or format character; its only line breaks are its own.
pub fn trust_summary(
    file: &Path,
    sha256: &[u8; 32],
    layout: &Layout,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
) -> String {
    summary_text(LayoutKind::Project, file, sha256, layout, find_on_path)
}

/// What a layout would do, for a check that applies nothing. For a file
/// that needs trust ([`LayoutKind::Project`]) this is [`trust_summary`],
/// byte for byte. One of the user's own layouts is never asked about, so
/// its text has the same list between a first sentence and a last one
/// that do not speak of trust.
pub fn check_summary(
    kind: LayoutKind,
    file: &Path,
    sha256: &[u8; 32],
    layout: &Layout,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
) -> String {
    summary_text(kind, file, sha256, layout, find_on_path)
}

fn summary_text(
    kind: LayoutKind,
    file: &Path,
    sha256: &[u8; 32],
    layout: &Layout,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
) -> String {
    let count = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let folder_of = |pane: &LayoutPane| match &pane.cwd {
        Some(cwd) => shown_path(cwd),
        None => "the default folder".to_owned(),
    };
    let summary = layout.summary();
    let mut out = String::new();
    out.push_str(&format!("Layout file  {}\n", shown_path(file)));
    out.push_str(&format!(
        "SHA-256      {}\n",
        crate::layout_trust::hex(sha256)
    ));
    out.push_str(match kind {
        LayoutKind::Project => {
            "This file is not one of your own layouts. If you trust it, applying it will:\n\n"
        }
        LayoutKind::User => "This file is one of your own layouts. Applying it will:\n\n",
    });
    out.push_str(&format!(
        "  open {} with {}\n",
        count(summary.windows, "window", "windows"),
        count(summary.panes, "pane", "panes")
    ));
    for window in &layout.windows {
        let Some(session) = &window.session else {
            continue;
        };
        out.push_str(&format!("  create session {}", quoted(session)));
        out.push_str(match window.if_exists {
            IfExists::Attach => "\n",
            IfExists::Fail => " (and stop if it exists already)\n",
            IfExists::New => " (under the next free name if it exists already)\n",
        });
    }
    if summary.programs > 0 {
        out.push_str(&format!(
            "  start {}:\n",
            count(summary.programs, "program", "programs")
        ));
        let programs = layout
            .panes()
            .filter_map(|pane| pane.run.as_ref().map(|run| (pane, run)));
        for (n, (pane, run)) in programs.enumerate() {
            let args: Vec<String> = run.iter().map(|arg| quoted(arg)).collect();
            let program = run.first().map_or("", String::as_str);
            let is_path = program.contains('/') || (cfg!(windows) && program.contains('\\'));
            let found = if !is_path {
                match find_on_path(program) {
                    Some(path) => format!("found: {}", shown_path(&path)),
                    None => "not found on PATH".to_owned(),
                }
            } else if Path::new(program).is_absolute() {
                format!("is: {}", shown_path(Path::new(program)))
            } else if let Some(cwd) = &pane.cwd {
                let mut path = cwd.clone();
                for part in Path::new(program).components() {
                    if matches!(part, Component::ParentDir | Component::Normal(_)) {
                        path.push(part.as_os_str());
                    }
                }
                format!("is: {}", shown_path(&path))
            } else {
                format!(
                    "is: {} in the default folder",
                    shown_path(Path::new(program))
                )
            };
            let profile = match &pane.profile {
                Some(profile) => format!("profile {}", quoted(profile)),
                None => "the default profile".to_owned(),
            };
            out.push_str(&format!("    {}. {}  ({found})\n", n + 1, args.join(" ")));
            out.push_str(&format!("       in {}  {profile}\n", folder_of(pane)));
        }
    }
    let mut shells: Vec<(String, usize)> = Vec::new();
    for pane in layout.panes().filter(|pane| pane.run.is_none()) {
        let folder = folder_of(pane);
        match shells.iter_mut().find(|(f, _)| *f == folder) {
            Some((_, n)) => *n += 1,
            None => shells.push((folder, 1)),
        }
    }
    if !shells.is_empty() {
        out.push_str("  open shells in:\n");
        for (folder, n) in &shells {
            out.push_str(&format!("    {folder}  ({})\n", count(*n, "pane", "panes")));
        }
    }
    let mut list = |title: &str, values: &mut dyn Iterator<Item = String>| {
        let mut seen: Vec<String> = Vec::new();
        for value in values {
            if !seen.contains(&value) {
                seen.push(value);
            }
        }
        if !seen.is_empty() {
            out.push_str(&format!("  {title}: {}\n", seen.join(", ")));
        }
    };
    list(
        "use profiles",
        &mut layout
            .panes()
            .filter_map(|pane| pane.profile.as_deref())
            .map(quoted),
    );
    let windows = || layout.windows.iter();
    list(
        "place windows on workspaces",
        &mut windows().filter_map(|w| w.workspace.as_deref()).map(quoted),
    );
    list(
        "place windows on monitors",
        &mut windows().filter_map(|w| w.monitor.as_deref()).map(quoted),
    );
    list(
        "show windows",
        &mut windows().filter_map(|w| match w.state {
            Some(WindowState::Maximized) => Some("maximized".to_owned()),
            Some(WindowState::Fullscreen) => Some("full screen".to_owned()),
            Some(WindowState::Normal) | None => None,
        }),
    );
    out.push_str(match kind {
        LayoutKind::Project => "\nNothing else is run. If the file changes you are asked again.\n",
        LayoutKind::User => "\nNothing else is run.\n",
    });
    out
}

/// The whole trust prompt: [`trust_summary`] and then [`TRUST_QUESTION`],
/// with no line break after the question.
pub fn trust_prompt(
    file: &Path,
    sha256: &[u8; 32],
    layout: &Layout,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
) -> String {
    let mut out = trust_summary(file, sha256, layout, find_on_path);
    out.push_str(TRUST_QUESTION);
    out
}

// ---- the user's own layouts ----

/// The folder of the user's own layouts, inside the configuration folder.
pub fn user_layouts_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("layouts")
}

/// The file of the user layout `name`; `None` when `name` is not a valid
/// layout name (so no name can point outside the folder).
pub fn user_layout_path(config_dir: &Path, name: &str) -> Option<PathBuf> {
    valid_layout_name(name).then(|| user_layouts_dir(config_dir).join(format!("{name}.toml")))
}

/// A number no other writer is likely to pick. The temporary file is
/// created with "must not exist", so a guessed name makes the write fail,
/// not follow.
fn random() -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.finish()
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Writes `text` as the file `name` in `dir`, readable by its owner only:
/// whole in a file beside it first, which then takes the name. Without
/// `replace`, a file that has the name stays as it is, and the answer is
/// `false`. The one write of a layout file: the command line and the
/// plugin host both save through it.
pub fn write_layout_file(
    dir: &Path,
    name: &str,
    text: &[u8],
    replace: bool,
) -> std::io::Result<bool> {
    create_private_dir(dir)?;
    let file = dir.join(name);
    let temp = dir.join(format!(".{name}.{:016x}.tmp", random()));
    let written = (|| {
        use std::io::Write as _;
        let mut new = create_private(&temp)?;
        new.write_all(text)?;
        new.sync_all()?;
        drop(new);
        if replace {
            return std::fs::rename(&temp, &file).map(|()| true);
        }
        // A second name for the new file fails when the name is taken,
        // which a rename would not.
        match std::fs::hard_link(&temp, &file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            // No second names in this folder: the name was free a moment
            // ago, when the command looked.
            Err(_) if std::fs::symlink_metadata(&file).is_err() => {
                std::fs::rename(&temp, &file).map(|()| true)
            }
            Err(e) => Err(e),
        }
    })();
    // Gone already when it took the name by a rename.
    let _ = std::fs::remove_file(&temp);
    written
}

/// One of the user's own layouts, for a list.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedLayout {
    /// The name: the file name without `.toml`.
    pub name: String,
    /// The file.
    pub path: PathBuf,
    /// What it holds, or the first thing wrong with it.
    pub summary: Result<LayoutSummary, LayoutError>,
}

/// The user's own layouts, by name: every `NAME.toml` in the layouts
/// folder whose name is a valid layout name. A folder that does not exist
/// is an empty list. At most 4096 directory entries are looked at and at
/// most [`MAX_LISTED_LAYOUTS`] layouts are returned.
pub fn list_user_layouts(config_dir: &Path, home: &Path) -> std::io::Result<Vec<ListedLayout>> {
    let dir = user_layouts_dir(config_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names: Vec<String> = entries
        .take(MAX_SCANNED_ENTRIES)
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|file| file.strip_suffix(".toml").map(str::to_owned))
        .filter(|name| valid_layout_name(name))
        .collect();
    names.sort();
    names.truncate(MAX_LISTED_LAYOUTS);
    Ok(names
        .into_iter()
        .map(|name| {
            let path = dir.join(format!("{name}.toml"));
            let source = LayoutSource {
                kind: LayoutKind::User,
                file: &path,
                folder: &dir,
                home,
            };
            let summary =
                read_layout_file(&path).and_then(|bytes| match parse_layout(&bytes, &source) {
                    Ok(parsed) => Ok(parsed.layout.summary()),
                    Err(errors) => Err(errors.into_iter().next().unwrap_or_else(|| {
                        LayoutError::new(
                            &path,
                            Pos { line: 1, column: 1 },
                            LayoutNode::FILE,
                            "the file is not a layout".to_owned(),
                        )
                    })),
                });
            ListedLayout {
                name,
                path,
                summary,
            }
        })
        .collect())
}
