//! Programs that drive sessions (feature `AUTOMATION`): close a pane, a
//! tab or a session, add a tab or a split, start a session and be told
//! its first pane, forget a dormant session, list every pane with its
//! process facts, read a pane with its colours and modes, type key names,
//! and follow screens as they change.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order. Every richer
//! request or answer is a kind of its own; nothing here changes the shape
//! of an existing message.
//!
//! Every string a daemon sends here is another party's text (a pane's
//! program sets its title, its folder and its screen). The codec refuses a
//! string over its cap; a client removes control and bidirectional
//! characters before it shows one.

use serde::{Deserialize, Serialize};

use crate::ids::{PaneId, SessionId, TabId};
use crate::intent::{Dir, Launch};
pub use crate::layout::ExitDoc;
use crate::msg::SessionInfo;
use crate::overview::TreePane;
use crate::text::{NAME_MAX, TITLE_MAX};
use crate::{Limits, ProtoError};

/// Longest grace of a close: 5 minutes.
pub const GRACE_MAX_MS: u32 = 300_000;
/// Most rows of one `PaneCaptured2` or `ScreenFrame`, screen rows and
/// history rows together.
pub const PART_ROWS_MAX: usize = 2000;
/// Most bytes of text in one `PaneCaptured2` or `ScreenFrame`: every row's
/// `text` and `ansi` together.
pub const PART_TEXT_MAX: usize = 960 << 10;
/// Most history rows a capture or a watch asks for.
pub const HISTORY_ROWS_MAX: u32 = 2000;
/// Most items of one `PaneInput`.
pub const INPUT_ITEMS_MAX: usize = 256;
/// Most bytes of text over every item of one `PaneInput`.
pub const INPUT_TEXT_MAX: usize = crate::control::SEND_MAX;
/// Most bytes of the text of one `PanePaste`: 1 MiB.
pub const PASTE_TEXT_MAX: usize = 1 << 20;
/// The reassembled-body cap of a `PanePaste`: its text at
/// [`PASTE_TEXT_MAX`] and 64 bytes for its other fields and the length
/// prefixes.
pub const PASTE_BODY_MAX: usize = PASTE_TEXT_MAX + 64;
/// Most panes one `ScreenWatch` names (the daemon's own limit may be lower).
pub const WATCH_PANES_MAX: usize = 256;
/// The interval between two frames of a pane when `interval_ms` is 0.
pub const WATCH_INTERVAL_DEFAULT_MS: u32 = 100;
/// The shortest and the longest interval a watch may ask for.
pub const WATCH_INTERVAL_MS: std::ops::RangeInclusive<u32> = 50..=60_000;
/// Most frames of one pane sent and not yet acknowledged; a newer frame
/// replaces the one waiting behind them.
pub const WATCH_UNACKED_MAX: usize = 2;
/// Most entries of `ScreenUnwatch.panes` and of `ScreenFrame.changed`.
pub const WATCH_LIST_MAX: usize = 4096;
/// Highest function key a `Key::F` names.
pub const FUNCTION_KEYS: u8 = 12;

// ------------------------------------------------------------------ manage

/// How a split places the new pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SplitAxis {
    /// Beside the pane (tmux's `-h`).
    Beside,
    /// Below the pane (tmux's `-v`, the default).
    Below,
}

/// What a `ManageLayout` does to its session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ManageOp {
    /// Close one pane.
    ClosePane {
        /// The pane.
        pane: PaneId,
        /// After the hang-up, how long the programs left in the pane's
        /// process groups have before they are ended (0: hang-up only;
        /// at most [`GRACE_MAX_MS`]).
        grace_ms: u32,
    },
    /// Close one tab and its panes.
    CloseTab {
        /// The tab.
        tab: TabId,
        /// As `ClosePane`.
        grace_ms: u32,
    },
    /// Close the whole session.
    CloseSession {
        /// As `ClosePane`.
        grace_ms: u32,
    },
    /// Add a tab after the last one.
    NewTab {
        /// What its first pane runs.
        launch: Launch,
        /// Its name, at most 1024 bytes; `None`: the title of its program.
        title: Option<String>,
        /// Make it the session's active tab.
        select: bool,
    },
    /// Split a pane in two.
    Split {
        /// The pane split.
        pane: PaneId,
        /// Where the new pane goes.
        axis: SplitAxis,
        /// What the new pane runs.
        launch: Launch,
        /// Focus the new pane and show its tab.
        select: bool,
    },
    /// A pane that shares its tab becomes a tab of its own, where new tabs
    /// go; that tab is shown and the pane focused (feature `PANE_MOVES`:
    /// the intent `PaneToTab`). Its program keeps running; its id stays.
    PaneToTab {
        /// The pane.
        pane: PaneId,
    },
    /// A pane leaves its tab and becomes a split in another tab of the
    /// same session; that tab is shown and the pane focused (feature
    /// `PANE_MOVES`: the intent `JoinPane`).
    JoinPane {
        /// The pane.
        pane: PaneId,
        /// The tab it joins.
        tab: TabId,
        /// The pane of `tab` it goes beside; `None`: that tab's focused
        /// pane.
        beside: Option<PaneId>,
        /// Where it goes; `None`: along the longer side of `beside`.
        axis: Option<SplitAxis>,
    },
    /// A pane changes places with its neighbour in a direction (feature
    /// `PANE_MOVES`: the intent `SwapPane`).
    SwapPane {
        /// The pane.
        pane: PaneId,
        /// Where its neighbour is.
        dir: Dir,
    },
}

/// What a session's new panes do when their program ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaneOnExit {
    /// The pane closes.
    Close,
    /// The pane stays with its last screen until it is closed.
    Hold,
    /// The pane stays only when the program failed (a non-zero status or a
    /// signal).
    HoldOnError,
}

// ------------------------------------------------------------------ tree

/// One session of a `SessionTree2`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeSession2 {
    /// Its `ls` entry, exactly as `SessionList` carries it.
    pub info: SessionInfo,
    /// Its tabs, in order.
    pub tabs: Vec<TreeTab2>,
    /// Its parked panes, oldest first.
    pub parked: Vec<TreePane2>,
}

/// One tab of a [`TreeSession2`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeTab2 {
    /// The tab.
    pub tab: TabId,
    /// The tab's own name, when it was given one (at most [`TITLE_MAX`]).
    pub name: Option<String>,
    /// It is the session's active tab.
    pub active: bool,
    /// Its panes in layout order (the split tree, first to second).
    pub panes: Vec<TreePane2>,
}

/// One pane of a [`TreeTab2`] or of the parked panes: what `TreePane`
/// says, and the process facts.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreePane2 {
    /// Title, folder, program, size, focus, running and exited.
    pub pane: TreePane,
    /// The process id of the pane's program; `None` for a peer from
    /// another account, and when unknown.
    pub pid: Option<u32>,
    /// How the program ended, once it did (`pane.exited`).
    pub exit: Option<ExitDoc>,
    /// The pane is kept with its last screen after its program ended.
    pub held: bool,
}

fn n(what: &'static str, len: usize, max: usize) -> Result<(), ProtoError> {
    if len > max {
        Err(ProtoError::TooLarge {
            what,
            limit: max as u64,
        })
    } else {
        Ok(())
    }
}

impl TreeSession2 {
    /// Checks the caps of one session as [`crate::overview::TreeSession`]
    /// does: its name, its tabs, its parked panes, its panes over both and
    /// every string.
    ///
    /// # Errors
    /// [`ProtoError::TooLarge`] naming the first value over its cap.
    pub fn check(&self, l: &Limits) -> Result<(), ProtoError> {
        n("session name", self.info.name.len(), NAME_MAX)?;
        n("tree tabs", self.tabs.len(), l.layout_tabs)?;
        n("tree parked panes", self.parked.len(), l.layout_tray)?;
        let mut panes = self.parked.len();
        for t in &self.tabs {
            n(
                "tab name",
                t.name.as_ref().map_or(0, String::len),
                TITLE_MAX,
            )?;
            panes = panes.saturating_add(t.panes.len());
            n("tree panes", panes, l.layout_panes)?;
            for p in &t.panes {
                p.pane.check()?;
            }
        }
        for p in &self.parked {
            p.pane.check()?;
        }
        Ok(())
    }

    /// Removes control and bidirectional characters from every string of
    /// the session and cuts each to its cap.
    pub fn sanitize(&mut self) {
        self.info.name = crate::text::sanitize(&self.info.name, NAME_MAX);
        for t in &mut self.tabs {
            t.name = t
                .name
                .as_deref()
                .map(|x| crate::text::sanitize(x, TITLE_MAX));
            for p in &mut t.panes {
                p.pane.sanitize();
            }
        }
        for p in &mut self.parked {
            p.pane.sanitize();
        }
    }
}

/// The size of a `SessionTree2` body with these fields (its postcard
/// encoding, as the codec sends it).
#[must_use]
pub fn tree2_body_len(sessions: &[TreeSession2], truncated: bool) -> usize {
    postcard::to_stdvec(&(sessions, truncated)).map_or(usize::MAX, |v| v.len())
}

// ------------------------------------------------------------------ capture

/// Which rows a `PaneCapture2` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureWhat2 {
    /// What a client shows now: the active screen, primary or alternate.
    Screen,
    /// The active screen, and up to `rows` rows of the primary screen's
    /// scrollback above it (none while the alternate screen is shown).
    /// Needs the right to read history.
    ScreenWithHistory {
        /// How many history rows at most (1 to [`HISTORY_ROWS_MAX`]).
        rows: u32,
    },
    /// The last `rows` rows of the primary grid, history included.
    Tail {
        /// How many rows, counted from the newest.
        rows: u32,
    },
    /// `count` rows from row `first` of geometry epoch `epoch` of the
    /// primary grid.
    Rows {
        /// The geometry epoch the row id belongs to.
        epoch: u64,
        /// The first row.
        first: u64,
        /// How many rows.
        count: u32,
    },
    /// The output of one command record.
    Command {
        /// The record's id.
        record: u64,
    },
}

/// One row of a pane as text, and with its colours when asked.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StyledRow {
    /// The row's text with trailing blanks removed; no colours, no styles.
    pub text: String,
    /// The line goes on in the next row.
    pub wrapped: bool,
    /// The row with SGR sequences for its colours and styles and a reset at
    /// its end, and nothing else that a terminal acts on; only when the
    /// request asked for it.
    pub ansi: Option<String>,
}

/// How the pane's mouse reports are turned on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseMode {
    /// No mouse reports.
    #[default]
    Off,
    /// Presses only (mode 9).
    X10,
    /// Presses and releases (mode 1000).
    Normal,
    /// And motion with a button held (mode 1002).
    Button,
    /// And every motion (mode 1003).
    Any,
}

impl MouseMode {
    /// The name in JSON output.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::X10 => "x10",
            Self::Normal => "normal",
            Self::Button => "button",
            Self::Any => "any",
        }
    }
}

/// The modes a pane's program set that change what keys and the mouse
/// send, and what a reader of its screen should know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneModes {
    /// Cursor keys send application sequences (DECCKM).
    pub app_cursor: bool,
    /// The keypad sends application sequences (DECKPAM).
    pub app_keypad: bool,
    /// Pastes are bracketed (mode 2004).
    pub bracketed_paste: bool,
    /// The cursor is shown (DECTCEM).
    pub cursor_visible: bool,
    /// The kitty keyboard protocol's flags in effect (0: off).
    pub kitty_flags: u8,
    /// xterm's modifyOtherKeys level (0, 1 or 2).
    pub modify_other_keys: u8,
    /// Mouse reports.
    pub mouse: MouseMode,
    /// Focus in and out are reported (mode 1004).
    pub focus_reporting: bool,
}

/// What a capture and a screen frame share: rows, the cursor, the size and
/// the modes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScreenPart {
    /// The rows asked for, oldest first (for a screen: top to bottom).
    pub rows: Vec<StyledRow>,
    /// Rows of the primary screen's scrollback above the screen, newest
    /// last; empty while the alternate screen is shown or when none was
    /// asked for.
    pub history: Vec<StyledRow>,
    /// The terminal cursor: its row from the top of the active screen and
    /// its column.
    pub cursor: (u16, u16),
    /// The pane's size: columns and rows.
    pub size: (u16, u16),
    /// The pane shows its alternate screen now.
    pub alt_screen: bool,
    /// The pane's modes now.
    pub modes: PaneModes,
}

impl ScreenPart {
    /// Checks the caps: at most [`PART_ROWS_MAX`] rows over `rows` and
    /// `history`, and at most [`PART_TEXT_MAX`] bytes of `text` and `ansi`
    /// over all of them.
    ///
    /// # Errors
    /// [`ProtoError::TooLarge`] naming what is over its cap.
    pub fn check(&self) -> Result<(), ProtoError> {
        n(
            "screen rows",
            self.rows.len().saturating_add(self.history.len()),
            PART_ROWS_MAX,
        )?;
        let bytes = self
            .rows
            .iter()
            .chain(&self.history)
            .map(|r| r.text.len() + r.ansi.as_ref().map_or(0, String::len))
            .fold(0usize, usize::saturating_add);
        n("screen text", bytes, PART_TEXT_MAX)
    }
}

// ------------------------------------------------------------------ keys

/// A named key, as a program asks for it. The daemon turns it into the
/// bytes the pane's keyboard modes call for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Key {
    /// One character.
    Char(char),
    /// Enter.
    Enter,
    /// Escape.
    Escape,
    /// Tab (Shift+Tab is `Tab` with shift).
    Tab,
    /// Backspace.
    Backspace,
    /// The space bar.
    Space,
    /// Arrow up.
    Up,
    /// Arrow down.
    Down,
    /// Arrow left.
    Left,
    /// Arrow right.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Insert.
    Insert,
    /// Delete (forward).
    Delete,
    /// A function key, 1 to [`FUNCTION_KEYS`].
    F(u8),
}

/// Modifiers held with a key, as a set of bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyMods(pub u8);

impl KeyMods {
    /// Shift.
    pub const SHIFT: u8 = 1 << 0;
    /// Alt (Meta).
    pub const ALT: u8 = 1 << 1;
    /// Control.
    pub const CTRL: u8 = 1 << 2;
    /// Every bit this build knows.
    pub const KNOWN: u8 = Self::SHIFT | Self::ALT | Self::CTRL;

    /// Whether every bit of `bits` is held.
    #[must_use]
    pub const fn has(self, bits: u8) -> bool {
        self.0 & bits == bits
    }
}

/// A key and the modifiers held with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyPress {
    /// The key.
    pub key: Key,
    /// The modifiers.
    pub mods: KeyMods,
}

/// One item of a `PaneInput`, written in order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputItem {
    /// Text typed as it is.
    Text(String),
    /// Text as a paste (filtered, and bracketed when the program asked).
    Paste(String),
    /// A named key.
    Key(KeyPress),
}

/// Checks a `PaneInput`'s items: 1 to [`INPUT_ITEMS_MAX`], text of at most
/// [`INPUT_TEXT_MAX`] bytes over all of them, known modifier bits and
/// function keys from 1 to [`FUNCTION_KEYS`].
///
/// # Errors
/// [`ProtoError::TooLarge`] or [`ProtoError::Malformed`].
pub fn check_input(items: &[InputItem]) -> Result<(), ProtoError> {
    if items.is_empty() {
        return Err(ProtoError::Malformed("input without an item"));
    }
    n("input items", items.len(), INPUT_ITEMS_MAX)?;
    let mut bytes = 0usize;
    for i in items {
        match i {
            InputItem::Text(t) | InputItem::Paste(t) => bytes = bytes.saturating_add(t.len()),
            InputItem::Key(k) => {
                if k.mods.0 & !KeyMods::KNOWN != 0 {
                    return Err(ProtoError::Malformed("unknown key modifier"));
                }
                if let Key::F(f) = k.key
                    && !(1..=FUNCTION_KEYS).contains(&f)
                {
                    return Err(ProtoError::Malformed("function key out of range"));
                }
            }
        }
    }
    n("input text", bytes, INPUT_TEXT_MAX)
}

// ------------------------------------------------------------------ watch

/// One pane a `ScreenWatch` follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WatchTarget {
    /// Its session.
    pub session: SessionId,
    /// The pane.
    pub pane: PaneId,
}

/// Why the daemon stopped sending a pane's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScreenEnd {
    /// The pane's program ended.
    Exited {
        /// How, when known.
        exit: Option<ExitDoc>,
    },
    /// The pane or its tab was closed.
    Closed,
    /// The connection may no longer read the pane.
    Forbidden,
    /// The pane's session ended (it was closed, or its last pane went).
    SessionEnded,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_checked_over_rows_history_and_text() {
        let row = |t: &str, a: Option<&str>| StyledRow {
            text: t.into(),
            wrapped: false,
            ansi: a.map(str::to_owned),
        };
        let mut p = ScreenPart {
            rows: vec![row("a", Some("\x1b[0ma\x1b[m")); PART_ROWS_MAX],
            ..ScreenPart::default()
        };
        assert_eq!(p.check(), Ok(()));
        p.history.push(row("", None));
        assert!(p.check().is_err());
        let big = "x".repeat(PART_TEXT_MAX / 2);
        let p = ScreenPart {
            rows: vec![row(&big, Some(&big)), row("y", None)],
            ..ScreenPart::default()
        };
        assert!(p.check().is_err());
    }

    #[test]
    fn input_items_are_checked() {
        let key = |key, mods| {
            InputItem::Key(KeyPress {
                key,
                mods: KeyMods(mods),
            })
        };
        assert!(check_input(&[]).is_err());
        assert_eq!(check_input(&[key(Key::Enter, KeyMods::KNOWN)]), Ok(()));
        assert!(check_input(&[key(Key::Enter, 8)]).is_err());
        assert!(check_input(&[key(Key::F(0), 0)]).is_err());
        assert!(check_input(&[key(Key::F(13), 0)]).is_err());
        assert_eq!(check_input(&[key(Key::F(12), 0)]), Ok(()));
        let items = vec![InputItem::Text(String::new()); INPUT_ITEMS_MAX + 1];
        assert!(check_input(&items).is_err());
        let text = "x".repeat(INPUT_TEXT_MAX);
        assert_eq!(check_input(&[InputItem::Paste(text.clone())]), Ok(()));
        assert!(check_input(&[InputItem::Paste(text), InputItem::Text("y".into())]).is_err());
    }
}
