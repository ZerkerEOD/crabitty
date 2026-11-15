//! The executor and [`Terminal`], the type embedders use.
//!
//! [`Terminal`] owns a [`Parser`] and a crate-internal `TermState`, which
//! implements [`Perform`]. The dispatch table in `dispatch.rs` routes every
//! Phase 1 sequence to a handler in the file of the work package that owns it:
//!
//! | File | Owner | Handles |
//! |---|---|---|
//! | `print.rs` | WP-term-a | print, ASCII fast path, wrap, IRM, grapheme join, REP |
//! | `control.rs` | WP-term-a | C0/C1, IND, NEL, RI, HTS, RIS, DECSTR, ESC routing, VT52 |
//! | `cursor.rs` | WP-term-a | cursor motion, tabs, DECSC/DECRC, SCOSC/SCORC |
//! | `erase.rs` | WP-term-a | ED, EL, ECH, ICH, DCH, IL, DL, SU, SD, SL, SR, DECSED, DECSEL |
//! | `reports.rs` | WP-term-a | DSR, CPR, DECXCPR, DA1-3, DECRQM, DECRQCRA, XTVERSION |
//! | `modes_handlers.rs` | WP-term-b | SM/RM, DECSET/DECRST, XTSAVE/XTRESTORE, alt screens, DECCOLM |
//! | `sgr.rs` | WP-term-b | SGR, DECSCA, DECSCUSR, SPA/EPA |
//! | `charset.rs` | WP-term-b | SCS, LS*, SS2/SS3 |
//! | `margins.rs` | WP-term-b | DECSTBM, DECSLRM, TBC, DECALN, line attributes |
//! | `rect.rs` | WP-term-b | DECCRA, DECFRA, DECERA, DECSERA, DECCARA, DECRARA, DECSACE, DECIC, DECDC |
//! | `osc.rs` | WP-osc | OSC 0-2, 4, 7, 8, 9, 10-12, 52, 104, 110-112, 133, 777 |
//! | `dcs.rs` | WP-osc | DECRQSS, XTGETTCAP |
//! | `window.rs` | WP-osc | XTWINOPS (reports, title stack) |
//! | `keyboard.rs` | WP-input | Kitty `CSI u` flag ops, XTMODKEYS, XTQMODKEYS |
//! | `save.rs` | WP-snapshot | save/restore of every field |
//!
//! Adding a sequence means adding a route in `dispatch.rs` and a handler in
//! the owner's file; the route table is integration-owned (spec "Work
//! packages").

// Skeleton: state fields and helpers are written by the work packages as they
// land. WP-integration removes this allow before the Phase 1 exit review.
#![allow(dead_code)]

/// Declares CSI handlers with the uniform signature
/// `fn(&mut self, csi: &Csi<'_>)` and an empty body. Each work package
/// replaces its stubs with real bodies in place; the signature stays.
macro_rules! csi_stubs {
    ($( $(#[$m:meta])* $name:ident ),* $(,)?) => {
        impl crate::term::TermState {
            $(
                $(#[$m])*
                #[allow(clippy::unused_self)]
                pub(super) fn $name(&mut self, csi: &crate::parser::Csi<'_>) {
                    let _ = csi;
                }
            )*
        }
    };
}

mod charset;
mod control;
mod cursor;
mod dcs;
mod dispatch;
mod erase;
mod keyboard;
mod margins;
mod modes;
mod modes_handlers;
mod osc;
mod print;
mod rect;
mod reports;
mod save;
mod sgr;
mod state;
mod window;

pub use modes::{KNOWN_MODES, Mode, ModeState, PERMANENT_MODES};
pub use state::{Charset, CursorShape, CursorView, Stats, WorkingDirectory};

use std::collections::VecDeque;

use crate::config::{Config, EngineRole};
use crate::event::{ClipboardRequestId, ClipboardTargets, Event};
use crate::grid::{Damage, Grid, Hyperlink, HyperlinkId, Rgb, Screen, Size};
use crate::input::{InputModes, KeyEvent, KittyKeyboardFlags, MouseEvent};
use crate::parser::{Parser, ParserMode, ParserTail, Terminator};
use crate::snapshot::{RestoreError, SaveOptions, SavedState};
use crate::unicode::GraphemeState;

use modes::Modes;
use state::{Charsets, ColorOverrides, Cursor, Margins, SavedCursor, TabStops};

/// A pending OSC 52 read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardRequest {
    pub id: ClipboardRequestId,
    pub targets: ClipboardTargets,
    pub terminator: Terminator,
}

/// Everything the executor mutates. Crate-internal; see `state.rs` for field
/// ownership.
#[derive(Clone, Debug)]
pub(crate) struct TermState {
    pub config: Config,
    pub primary: Grid,
    /// Allocated on first use of the alternate screen (idle memory).
    pub alternate: Option<Grid>,
    pub active: Screen,
    pub cursor: Cursor,
    /// DECSC slots, indexed by screen (0 primary, 1 alternate).
    pub saved: [Option<SavedCursor>; 2],
    pub charsets: Charsets,
    pub modes: Modes,
    /// XTSAVE slots (`CSI ? Pm s`).
    pub saved_modes: Vec<(Mode, bool)>,
    pub margins: Margins,
    pub tabs: TabStops,
    pub cursor_shape: CursorShape,
    pub cursor_blink: bool,
    pub title: String,
    pub icon_title: String,
    pub title_stack: Vec<(String, String)>,
    pub colors: ColorOverrides,
    /// Kitty keyboard flag stacks, per screen; the top is the current value.
    pub kitty: [Vec<KittyKeyboardFlags>; 2],
    pub modify_other_keys: u8,
    pub hyperlinks: Vec<Hyperlink>,
    pub cwd: Option<WorkingDirectory>,
    pub events: VecDeque<Event>,
    pub replies: Vec<u8>,
    pub clipboard_requests: Vec<ClipboardRequest>,
    pub next_request: u32,
    /// Grapheme state after the last printed cluster, and that cluster's
    /// position. A code point joins it only while the cursor still sits right
    /// after it (spec "Grapheme clusters"); RIS and screen switches clear it.
    pub last_print: Option<(u16, u16, GraphemeState)>,
    /// Last printed character, for REP.
    pub last_char: Option<char>,
    /// DCS scratch: identifies the hooked handler and buffers its data until
    /// unhook (never part of a snapshot; recreated by the parser tail).
    pub dcs: Option<(dcs::DcsKind, Vec<u8>)>,
    pub mode_request: Option<ParserMode>,
    pub stats: Stats,
}

impl TermState {
    fn new(config: Config) -> Self {
        let size = config.size;
        Self {
            primary: Grid::new(Screen::Primary, size),
            alternate: None,
            active: Screen::Primary,
            cursor: Cursor::default(),
            saved: [None, None],
            charsets: Charsets::default(),
            modes: Modes::default(),
            saved_modes: Vec::new(),
            margins: Margins {
                top: 0,
                bottom: size.rows - 1,
                left: 0,
                right: size.cols - 1,
            },
            tabs: TabStops::every_eight(size.cols),
            cursor_shape: CursorShape::Block,
            cursor_blink: false,
            title: String::new(),
            icon_title: String::new(),
            title_stack: Vec::new(),
            colors: ColorOverrides::default(),
            kitty: [Vec::new(), Vec::new()],
            modify_other_keys: 0,
            hyperlinks: Vec::new(),
            cwd: None,
            events: VecDeque::new(),
            replies: Vec::new(),
            clipboard_requests: Vec::new(),
            next_request: 1,
            last_print: None,
            last_char: None,
            dcs: None,
            mode_request: None,
            stats: Stats::default(),
            config,
        }
    }

    /// The active grid.
    pub(crate) fn grid(&self) -> &Grid {
        match (self.active, &self.alternate) {
            (Screen::Alternate, Some(g)) => g,
            _ => &self.primary,
        }
    }

    /// The active grid, mutably.
    pub(crate) fn grid_mut(&mut self) -> &mut Grid {
        match (self.active, &mut self.alternate) {
            (Screen::Alternate, Some(g)) => g,
            _ => &mut self.primary,
        }
    }

    /// Queues reply bytes, whole or not at all (spec "Limits").
    pub(crate) fn reply(&mut self, bytes: &[u8]) {
        if self.config.role == EngineRole::Mirror {
            return;
        }
        if self.replies.len() + bytes.len() > self.config.limits.replies_max_bytes {
            self.stats.replies_dropped += 1;
            return;
        }
        self.replies.extend_from_slice(bytes);
    }

    /// Queues an event, coalescing or dropping on overflow.
    pub(crate) fn emit(&mut self, event: Event) {
        let coalesces = matches!(
            event,
            Event::Bell
                | Event::TitleChanged
                | Event::IconTitleChanged
                | Event::InputModesChanged
                | Event::WorkingDirectoryChanged
        );
        if coalesces && self.events.contains(&event) {
            return;
        }
        if self.events.len() >= self.config.limits.events_max {
            self.stats.events_dropped += 1;
            return;
        }
        self.events.push_back(event);
    }

    fn screen_index(&self) -> usize {
        usize::from(self.active == Screen::Alternate)
    }

    fn input_modes(&self) -> InputModes {
        InputModes {
            cursor_keys_application: self.modes.get(Mode::Dec(1)),
            keypad_application: self.modes.get(Mode::Dec(66)),
            newline: self.modes.get(Mode::Ansi(20)),
            backarrow_sends_bs: self.modes.get(Mode::Dec(67)),
            kitty: self.kitty[self.screen_index()]
                .last()
                .copied()
                .unwrap_or_default(),
            modify_other_keys: self.modify_other_keys,
            mouse_tracking: crate::input::MouseTracking::Off,
            mouse_encoding: crate::input::MouseEncoding::Default,
            focus_reporting: self.modes.get(Mode::Dec(1004)),
            bracketed_paste: self.modes.get(Mode::Dec(2004)),
            alternate_scroll: self.modes.get(Mode::Dec(1007)),
            alternate_screen: self.active == Screen::Alternate,
            alt_sends_escape: self.config.alt_sends_escape,
            backspace_sends_del: self.config.backspace_sends_del,
        }
    }
}

/// A terminal: parser, executor state, both screens, and the output channels.
///
/// All methods accept any input and never panic. The engine reads no clock or
/// randomness: identical byte streams, resizes and configuration yield
/// identical states (spec "Daemon support").
#[derive(Clone, Debug)]
pub struct Terminal {
    parser: Parser,
    state: TermState,
}

impl Terminal {
    /// A terminal in its power-on state. The configuration is sanitised first
    /// ([`Config::sanitized`]).
    pub fn new(config: Config) -> Self {
        let config = config.sanitized();
        Self {
            parser: Parser::new(&config.limits, config.c1),
            state: TermState::new(config),
        }
    }

    /// The (sanitised) configuration.
    pub fn config(&self) -> &Config {
        &self.state.config
    }

    /// Feeds program output. Any bytes, split anywhere.
    pub fn advance(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.state, bytes);
    }

    /// Resizes (spec "Resize and reflow"). Clamped to the hard maxima. Safe
    /// mid-sequence: parser state is unaffected. Damage becomes full.
    pub fn resize(&mut self, size: Size) {
        let size = crate::config::clamp_size(size);
        self.state.primary.resize(size, &mut []);
        if let Some(alt) = &mut self.state.alternate {
            alt.resize(size, &mut []);
        }
        self.state.config.size = size;
    }

    /// Out-of-band hard reset, equivalent to RIS (`ESC c`) plus dropping any
    /// partial sequence. Size and configuration are kept.
    pub fn reset(&mut self) {
        self.parser.reset();
        let config = self.state.config.clone();
        self.state = TermState::new(config);
    }

    /// Current size.
    pub fn size(&self) -> Size {
        self.state.config.size
    }

    /// Whether the parser is at ground (no partial sequence or UTF-8).
    pub fn at_ground(&self) -> bool {
        self.parser.at_ground()
    }

    /// Which screen is active.
    pub fn active_screen(&self) -> Screen {
        self.state.active
    }

    /// The active grid.
    pub fn grid(&self) -> &Grid {
        self.state.grid()
    }

    /// The primary grid.
    pub fn primary_grid(&self) -> &Grid {
        &self.state.primary
    }

    /// The alternate grid, if it has ever been used.
    pub fn alternate_grid(&self) -> Option<&Grid> {
        self.state.alternate.as_ref()
    }

    /// The cursor of the active screen.
    pub fn cursor(&self) -> CursorView {
        let c = &self.state.cursor;
        CursorView {
            col: c.col,
            row: c.row,
            pending_wrap: c.pending_wrap,
            visible: self.state.modes.get(Mode::Dec(25)),
            shape: self.state.cursor_shape,
            blinking: self.state.cursor_blink,
        }
    }

    /// DECRQM state of a mode.
    pub fn mode(&self, mode: Mode) -> ModeState {
        self.state.modes.state(mode)
    }

    /// The modes the input encoders use.
    pub fn input_modes(&self) -> InputModes {
        self.state.input_modes()
    }

    /// Whether a synchronized update (mode 2026) is open: the renderer should
    /// keep presenting the previous frame until it closes or times out.
    pub fn synchronized_output(&self) -> bool {
        self.state.modes.get(Mode::Dec(2026))
    }

    /// Window title (OSC 0 / 2), already capped.
    pub fn title(&self) -> &str {
        &self.state.title
    }

    /// Icon title (OSC 0 / 1).
    pub fn icon_title(&self) -> &str {
        &self.state.icon_title
    }

    /// Working directory from OSC 7.
    pub fn working_directory(&self) -> Option<&WorkingDirectory> {
        self.state.cwd.as_ref()
    }

    /// The effective colour of palette entry `index` (theme plus OSC 4).
    pub fn palette_color(&self, index: u8) -> Rgb {
        self.state
            .colors
            .palette
            .iter()
            .rev()
            .find(|(i, _)| *i == index)
            .map_or(
                self.state.config.colors.palette[usize::from(index)],
                |(_, c)| *c,
            )
    }

    /// Effective default foreground (theme plus OSC 10).
    pub fn foreground_color(&self) -> Rgb {
        self.state
            .colors
            .foreground
            .unwrap_or(self.state.config.colors.foreground)
    }

    /// Effective default background (theme plus OSC 11).
    pub fn background_color(&self) -> Rgb {
        self.state
            .colors
            .background
            .unwrap_or(self.state.config.colors.background)
    }

    /// Effective cursor colour (theme plus OSC 12); `None` means "cell
    /// foreground".
    pub fn cursor_color(&self) -> Option<Rgb> {
        self.state.colors.cursor.or(self.state.config.colors.cursor)
    }

    /// Replaces the theme. Overrides from OSC 4/10/11/12 stay in force.
    /// Damage becomes full.
    pub fn set_default_colors(&mut self, colors: crate::config::DefaultColors) {
        self.state.config.colors = colors;
        self.state.primary.mark_full_damage();
        if let Some(a) = &mut self.state.alternate {
            a.mark_full_damage();
        }
    }

    /// Updates the cell pixel size used by size reports and mode 1016.
    pub fn set_cell_pixels(&mut self, width: u16, height: u16) {
        self.state.config.cell_pixels = (width, height);
    }

    /// A hyperlink by id.
    pub fn hyperlink_by_id(&self, id: HyperlinkId) -> Option<&Hyperlink> {
        self.state
            .hyperlinks
            .get(usize::try_from(id.get()).ok()? - 1)
    }

    /// Takes the next event.
    pub fn pop_event(&mut self) -> Option<Event> {
        self.state.events.pop_front()
    }

    /// Drains all pending events in order.
    pub fn drain_events(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.state.events.drain(..)
    }

    /// Appends all pending reply bytes to `out` and clears them. The embedder
    /// writes them to the PTY, in order, after each [`Terminal::advance`].
    pub fn take_replies(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.state.replies);
    }

    /// Whether reply bytes are pending.
    pub fn has_replies(&self) -> bool {
        !self.state.replies.is_empty()
    }

    /// Answers an OSC 52 read request. `data` is the clipboard content, or
    /// `None` to refuse (then no reply is sent). Unknown or stale ids are
    /// ignored. Returns whether a reply was queued.
    pub fn answer_clipboard_read(&mut self, id: ClipboardRequestId, data: Option<&[u8]>) -> bool {
        let Some(i) = self
            .state
            .clipboard_requests
            .iter()
            .position(|r| r.id == id)
        else {
            return false;
        };
        let _request = self.state.clipboard_requests.remove(i);
        // Stub (WP-osc): base64-encode `data` into `OSC 52 ; Pc ; b64` with
        // the request's terminator.
        let _ = data;
        false
    }

    /// Damage of the active grid since the last clear.
    pub fn damage(&self) -> Damage<'_> {
        self.state.grid().damage()
    }

    /// Clears damage after rendering.
    pub fn clear_damage(&mut self) {
        self.state.grid_mut().clear_damage();
    }

    /// Encodes a key for the current modes (see [`crate::input`]).
    pub fn encode_key(&self, event: &KeyEvent, out: &mut Vec<u8>) -> bool {
        crate::input::encode_key(event, &self.state.input_modes(), out)
    }

    /// Encodes a mouse event for the current modes.
    pub fn encode_mouse(&self, event: &MouseEvent, out: &mut Vec<u8>) -> bool {
        crate::input::encode_mouse(event, &self.state.input_modes(), out)
    }

    /// Encodes a focus change (mode 1004).
    pub fn encode_focus(&self, focused: bool, out: &mut Vec<u8>) -> bool {
        crate::input::encode_focus(focused, &self.state.input_modes(), out)
    }

    /// Encodes pasted text (filtering; mode 2004).
    pub fn encode_paste(&self, text: &str, out: &mut Vec<u8>) {
        crate::input::encode_paste(text, &self.state.input_modes(), out);
    }

    /// Counters of refused input.
    pub fn stats(&self) -> Stats {
        self.state.stats
    }

    /// The parser tail for a snapshot (spec "Daemon support").
    pub fn parser_tail(&self) -> ParserTail<'_> {
        self.parser.tail()
    }

    /// Exports the complete state (ADR 0115 checklist).
    pub fn save_state(&self, options: &SaveOptions) -> SavedState {
        save::save(&self.state, &self.parser, options)
    }

    /// Rebuilds a terminal from a saved state, validating every value
    /// (a snapshot is attacker-influenced input). `config` supplies the
    /// local policy; the saved limits are not trusted beyond it.
    pub fn restore_state(state: &SavedState, config: Config) -> Result<Self, RestoreError> {
        let mut t = Self::new(config);
        save::restore(&mut t.state, &mut t.parser, state)?;
        Ok(t)
    }

    /// A deterministic 64-bit digest of the visible state (active grid
    /// cells, cursor, active screen, modes) for divergence detection between
    /// daemon and client (ADR 0115 `Digest` record). Not a security control.
    pub fn digest(&self) -> u64 {
        save::digest(&self.state)
    }
}
