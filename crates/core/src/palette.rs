//! The command palette (`docs/specs/daily-driver.md` section 6.4).
//!
//! Renderer-drawn overlay over the focused window, keyboard first: typing
//! filters with [`fuzzy_score`](crate::action::fuzzy_score), Up/Down move,
//! Enter runs, Escape closes. Modes narrow the list; `open_palette:MODE`
//! opens one directly. The palette also hosts the one-line text prompts
//! Phase 3 needs (rename tab, search field input is the search bar's own).
//!
//! **Skeleton status.** Types fixed; [`Palette::key`] closes on any key
//! until work package WP-A.

use hermitty_config::ActionRef;
use hermitty_vt_core::input::KeyEvent;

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
}

impl PaletteMode {
    /// Parses the `open_palette` argument.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "actions" => Self::Actions,
            "tabs" => Self::Tabs,
            "profiles" => Self::Profiles,
            "themes" => Self::Themes,
            _ => return None,
        })
    }
}

/// A one-line text prompt hosted by the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextPrompt {
    /// Rename the current tab.
    RenameTab,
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
}

impl Palette {
    /// Opened in `mode`.
    pub fn new(mode: PaletteMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Handles a key press (IME commits arrive as text keys).
    ///
    /// Skeleton: closes.
    pub fn key(&mut self, key: &KeyEvent) -> PaletteOutcome {
        let _ = key;
        PaletteOutcome::Closed
    }
}
