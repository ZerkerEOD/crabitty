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
//! | `osc.rs` | WP-osc | OSC 0-2, 4, 7, 8, 9 (and 9;4), 10-12, 22, 52, 99, 104, 110-112, 133, 777 |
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

mod capture;
mod charset;
mod control;
mod cursor;
mod dcs;
mod dispatch;
mod erase;
mod graphics;
mod graphics_save;
mod keyboard;
mod margins;
mod modes;
mod modes_handlers;
mod osc;
mod pins;
mod print;
mod rect;
mod remote;
mod reports;
mod save;
mod sgr;
mod state;
mod window;

pub use capture::{CaptureMark, MAX_CAPTURE_MARKS};
pub use graphics::Z_BELOW_BACKGROUNDS;
pub use modes::{KNOWN_MODES, Mode, ModeState, PERMANENT_MODES};
pub use pins::{Pin, PinLoss};
pub use state::{Charset, CursorShape, CursorView, Stats, WorkingDirectory};

use std::collections::VecDeque;

use crate::config::{Config, EngineRole};
use crate::event::{ClipboardRequestId, ClipboardTargets, Event};
use crate::grid::ops::Anchor;
use crate::grid::{Damage, Grid, Hyperlink, HyperlinkId, HyperlinkTable, Rgb, Screen, Size};
use crate::input::{
    InputModes, KeyEvent, KittyKeyboardFlags, MouseEncoding, MouseEvent, MouseTracking,
};
use crate::parser::{Parser, ParserMode, ParserTail, Terminator};
use crate::snapshot::{RestoreError, SaveOptions, SavedState};
use crate::unicode::GraphemeState;

use modes::Modes;
use state::{Charsets, ColorOverrides, Cursor, Margins, Protection, SavedCursor, TabStops};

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
    /// DECSCUSR 1-6 since power-on, RIS or DECSCUSR 0 (WP-term-b).
    pub cursor_shape_chosen: bool,
    pub title: String,
    pub icon_title: String,
    pub title_stack: Vec<(String, String)>,
    pub colors: ColorOverrides,
    /// Kitty keyboard flag stacks, per screen; the top is the current value.
    pub kitty: [Vec<KittyKeyboardFlags>; 2],
    pub modify_other_keys: u8,
    /// Interned OSC 8 links, shared by both grids (WP-osc interns; cells
    /// and the pen refer to them by id).
    pub hyperlinks: HyperlinkTable,
    /// Mouse tracking in force: the last of modes 9/1000/1002/1003 set
    /// (see [`TermState::mouse_mode_changed`]).
    pub mouse_tracking: MouseTracking,
    /// Mouse encoding in force: the last of modes 1005/1006/1015/1016 set.
    pub mouse_encoding: MouseEncoding,
    /// Last mouse report sent through `Terminal::encode_mouse`, for motion
    /// de-duplication (WP-input, `keyboard.rs`). Not snapshot state.
    pub last_mouse: Option<state::LastMouseReport>,
    pub cwd: Option<WorkingDirectory>,
    pub events: VecDeque<Event>,
    pub replies: Vec<u8>,
    pub clipboard_requests: Vec<ClipboardRequest>,
    pub next_request: u32,
    /// OSC 99 notifications in assembly (WP-osc, Phase 3). Not snapshot
    /// state.
    pub osc99: osc::Osc99Pending,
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
    /// S8C1T in force: replies use 8-bit C1 controls (WP-term-a).
    pub reply_c1: bool,
    /// Protection model last selected by SPA or DECSCA (WP-term-b).
    pub protection: Protection,
    /// DECSACE: DECCARA/DECRARA act on the exact rectangle (`true`, Ps 2)
    /// or on the character stream (`false`, Ps 0/1, power-on) (WP-term-b).
    pub attr_change_rect: bool,
    /// DECSCL conformance level, 61..=65 (power-on 65) (WP-term-b; read by
    /// DECRQSS `" p`).
    pub conformance_level: u16,
    /// Inline images: image table, placements, transmission in progress
    /// (`term/graphics.rs`; inline-images spec).
    pub graphics: crate::graphics::Graphics,
    /// Position pins of the primary screen (`term/pins.rs`). Not snapshot
    /// state.
    pub pins: pins::PinTable,
    pub stats: Stats,
    /// Offsets for an output capture (`term/capture.rs`). Not snapshot
    /// state.
    pub capture: capture::CaptureLog,
    /// The key an OSC 133 mark carries when the shell the embedder started
    /// wrote it ([`Terminal::set_mark_key`]). Not snapshot state.
    pub mark_key: Option<Box<[u8]>>,
}

impl TermState {
    fn new(config: Config) -> Self {
        let size = config.size;
        let mut primary = Grid::new(Screen::Primary, size);
        primary.set_history_limits(
            config.limits.scrollback_rows,
            config.limits.scrollback_max_bytes,
        );
        Self {
            primary,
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
            cursor_shape_chosen: false,
            title: String::new(),
            icon_title: String::new(),
            title_stack: Vec::new(),
            colors: ColorOverrides::default(),
            kitty: [Vec::new(), Vec::new()],
            modify_other_keys: 0,
            hyperlinks: HyperlinkTable::default(),
            mouse_tracking: MouseTracking::Off,
            mouse_encoding: MouseEncoding::Default,
            last_mouse: None,
            cwd: None,
            events: VecDeque::new(),
            replies: Vec::new(),
            clipboard_requests: Vec::new(),
            next_request: 1,
            osc99: osc::Osc99Pending::default(),
            last_print: None,
            last_char: None,
            dcs: None,
            mode_request: None,
            reply_c1: false,
            protection: Protection::Off,
            attr_change_rect: false,
            conformance_level: 65,
            graphics: crate::graphics::Graphics::default(),
            pins: pins::PinTable::default(),
            stats: Stats::default(),
            capture: capture::CaptureLog::default(),
            mark_key: None,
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

    /// Keeps the mouse tracking and encoding winners in step with modes
    /// 9/1000/1002/1003 and 1005/1006/1015/1016 (xterm ctlseqs, "Mouse
    /// Tracking": the modes are alternatives, the last one set wins).
    ///
    /// The DECSET/DECRST handler (WP-term-b) calls this for every mode it
    /// changes, **after** storing the new value in `self.modes`. Setting a
    /// tracking or encoding mode makes it the winner; resetting the winner
    /// falls back to the highest-numbered one still set, or to Off/Default.
    /// Resetting a mode that is not the winner changes nothing. Other modes
    /// are ignored.
    pub(crate) fn mouse_mode_changed(&mut self, mode: u16, on: bool) {
        const TRACKING: [(u16, MouseTracking); 4] = [
            (1003, MouseTracking::AnyEvent),
            (1002, MouseTracking::ButtonEvent),
            (1000, MouseTracking::Normal),
            (9, MouseTracking::X10),
        ];
        const ENCODING: [(u16, MouseEncoding); 4] = [
            (1016, MouseEncoding::SgrPixels),
            (1015, MouseEncoding::Urxvt),
            (1006, MouseEncoding::Sgr),
            (1005, MouseEncoding::Utf8),
        ];
        if TRACKING.iter().any(|(m, _)| *m == mode) || ENCODING.iter().any(|(m, _)| *m == mode) {
            // Any tracking or encoding change starts motion de-duplication
            // afresh (WP-input).
            self.last_mouse = None;
        }
        if let Some(&(_, t)) = TRACKING.iter().find(|(m, _)| *m == mode) {
            if on {
                self.mouse_tracking = t;
            } else if self.mouse_tracking == t {
                self.mouse_tracking = TRACKING
                    .iter()
                    .find(|(m, _)| self.modes.get(Mode::Dec(*m)))
                    .map_or(MouseTracking::Off, |&(_, t)| t);
            }
        } else if let Some(&(_, e)) = ENCODING.iter().find(|(m, _)| *m == mode) {
            if on {
                self.mouse_encoding = e;
            } else if self.mouse_encoding == e {
                self.mouse_encoding = ENCODING
                    .iter()
                    .find(|(m, _)| self.modes.get(Mode::Dec(*m)))
                    .map_or(MouseEncoding::Default, |&(_, e)| e);
            }
        }
    }

    /// Resize (spec 6): reflows the primary grid, truncates the alternate,
    /// moves the cursor and both DECSC slots as anchors, resets the margins,
    /// keeps tab stops on surviving columns and adds the default stops on new
    /// ones, clears pending wrap and the grapheme join position.
    fn resize(&mut self, size: Size) {
        let old_cols = self.config.size.cols;
        let anchor = |c: &Cursor| Anchor {
            row: c.row,
            col: c.col,
        };
        let cur = anchor(&self.cursor);
        let s0 = self.saved[0].map(|s| anchor(&s.cursor));
        let s1 = self.saved[1].map(|s| anchor(&s.cursor));
        let alt_active = self.active == Screen::Alternate && self.alternate.is_some();
        // anchors[0] is the live cursor of that grid when it is active.
        let mut p_anchors: Vec<Anchor> = Vec::with_capacity(2);
        let mut a_anchors: Vec<Anchor> = Vec::with_capacity(2);
        if alt_active {
            a_anchors.push(cur);
            a_anchors.extend(s1);
            p_anchors.extend(s0);
        } else {
            p_anchors.push(cur);
            p_anchors.extend(s0);
            a_anchors.extend(s1);
        }
        let mut p_marks = self.image_marks(0);
        let mut a_marks = self.image_marks(1);
        // Pins ride the same reflow, after the image anchors.
        let images = p_marks.len();
        self.pins.push_marks(&self.primary, &mut p_marks);
        self.primary
            .resize_with_marks(size, &mut p_anchors, &mut p_marks);
        self.pins.apply_marks(&self.primary, &p_marks[images..]);
        p_marks.truncate(images);
        self.primary.set_history_limits(
            self.config.limits.scrollback_rows,
            self.config.limits.scrollback_max_bytes,
        );
        if let Some(alt) = &mut self.alternate {
            alt.resize_with_marks(size, &mut a_anchors, &mut a_marks);
        } else {
            a_marks.clear();
        }
        self.apply_image_marks(0, &p_marks);
        self.apply_image_marks(1, &a_marks);
        let (mut p, mut a) = (p_anchors.into_iter(), a_anchors.into_iter());
        let (live, sp, sa) = if alt_active {
            (a.next(), p.next(), a.next())
        } else {
            (p.next(), p.next(), a.next())
        };
        let clamp = |x: Anchor| (x.row.min(size.rows - 1), x.col.min(size.cols - 1));
        let place = |c: &mut Cursor, x: Option<Anchor>| {
            let (row, col) = match x {
                Some(x) => clamp(x),
                None => (c.row.min(size.rows - 1), c.col.min(size.cols - 1)),
            };
            c.row = row;
            c.col = col;
            c.pending_wrap = false;
        };
        place(&mut self.cursor, live);
        if let Some(s) = &mut self.saved[0] {
            place(&mut s.cursor, sp);
        }
        if let Some(s) = &mut self.saved[1] {
            place(&mut s.cursor, sa);
        }
        self.config.size = size;
        self.margins = Margins {
            top: 0,
            bottom: size.rows - 1,
            left: 0,
            right: size.cols - 1,
        };
        self.tabs.resize(old_cols, size.cols);
        self.last_print = None;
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
            mouse_tracking: self.mouse_tracking,
            mouse_encoding: self.mouse_encoding,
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
    /// Restored in [`RestoreMode::Display`](crate::snapshot::RestoreMode):
    /// never parses bytes (remote-sessions spec 6.5).
    display_only: bool,
}

impl Terminal {
    /// A terminal in its power-on state. The configuration is sanitised first
    /// ([`Config::sanitized`]).
    pub fn new(config: Config) -> Self {
        let config = config.sanitized();
        Self {
            parser: Parser::new(&config.limits, config.c1),
            state: TermState::new(config),
            display_only: false,
        }
    }

    /// The (sanitised) configuration.
    pub fn config(&self) -> &Config {
        &self.state.config
    }

    /// Feeds program output. Any bytes, split anywhere.
    ///
    /// A terminal restored in display mode
    /// ([`Terminal::restore_state_mode`]) never parses: this is a debug
    /// assertion there, and in release builds does nothing and counts the
    /// call ([`Stats::display_advance_refused`]).
    pub fn advance(&mut self, bytes: &[u8]) {
        debug_assert!(!self.display_only, "advance on a display-mode terminal");
        if self.display_only {
            self.state.stats.display_advance_refused += 1;
            return;
        }
        if self.state.capture.on {
            self.state.capture.begin();
            self.parser.advance_tracked(&mut self.state, bytes);
        } else {
            self.parser.advance(&mut self.state, bytes);
        }
    }

    /// Starts or stops recording where marks and screen switches happen
    /// in each [`advance`](Self::advance) call (an output capture; see
    /// [`CaptureMark`]). Off by default; while off nothing is recorded and
    /// the parser runs as it always does.
    pub fn set_capture(&mut self, on: bool) {
        self.state.capture.on = on;
        self.state.capture.begin();
    }

    /// Sets the key that tells the marks of the shell the embedder started
    /// from those of any other program: an OSC 133 mark that carries the
    /// option `k=<key>` after its letter (and after a command end's exit
    /// status) is reported as signed ([`crate::Event::PromptMark`]'s
    /// `signed`).
    /// `None`, or an empty key, reports every mark unsigned (the default).
    /// The key never appears in an event, a reply or a snapshot.
    pub fn set_mark_key(&mut self, key: Option<&[u8]>) {
        self.state.mark_key = key.filter(|k| !k.is_empty()).map(Box::from);
    }

    /// Whether a mark key is set ([`set_mark_key`](Self::set_mark_key)).
    pub fn has_mark_key(&self) -> bool {
        self.state.mark_key.is_some()
    }

    /// What the last [`advance`](Self::advance) call recorded while
    /// capture was on, and whether more happened than was kept
    /// ([`MAX_CAPTURE_MARKS`]).
    pub fn capture_marks(&self) -> (&[CaptureMark], bool) {
        (&self.state.capture.marks, self.state.capture.overflow)
    }

    /// The last offset of the last [`advance`](Self::advance) call at
    /// which the parser was in its ground state with no character
    /// unfinished, while capture was on (`None`: not in that call).
    pub fn capture_last_ground(&self) -> Option<usize> {
        let g = self.state.capture.ground;
        (self.state.capture.on && g != usize::MAX).then_some(g)
    }

    /// The pen's rendition now (what the next printed character gets).
    pub fn pen_style(&self) -> crate::grid::Style {
        self.state.cursor.pen.style
    }

    /// The character set invoked into GL now.
    pub fn gl_charset(&self) -> Charset {
        let c = &self.state.charsets;
        c.g.get(usize::from(c.gl)).copied().unwrap_or_default()
    }

    /// Resizes (spec "Resize and reflow"). Clamped to the hard maxima. Safe
    /// mid-sequence: parser state is unaffected. Damage becomes full.
    pub fn resize(&mut self, size: Size) {
        self.state.resize(crate::config::clamp_size(size));
    }

    /// Out-of-band hard reset, equivalent to RIS (`ESC c`) plus dropping any
    /// partial sequence. Size and configuration are kept.
    pub fn reset(&mut self) {
        self.parser.reset();
        // RIS sets DECANM (ANSI mode), so the parser grammar follows; a reset
        // issued in VT52 mode would otherwise leave the two contradicting.
        self.parser.set_mode(ParserMode::Ansi);
        // RIS state; the primary grid keeps its row-id sequence.
        self.state.full_reset();
        self.state.events.clear();
        self.state.replies.clear();
        self.state.clipboard_requests.clear();
        self.state.mode_request = None;
        self.state.stats = Stats::default();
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
            shape_chosen: self.state.cursor_shape_chosen,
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
        self.state.hyperlinks.get(id)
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
        let request = self.state.clipboard_requests.remove(i);
        // `OSC 52 ; Pc ; base64` with the request's terminator (osc.rs).
        data.is_some_and(|d| self.state.clipboard_reply(request, d))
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

    /// Encodes a mouse event for the current modes. Motion to the cell (or,
    /// under mode 1016, the pixel) of the last report is dropped (xterm
    /// ctlseqs "Button-event tracking"), so this takes `&mut self`: the
    /// terminal remembers the last reported position until the tracking or
    /// encoding mode changes. Returns whether bytes were written.
    pub fn encode_mouse(&mut self, event: &MouseEvent, out: &mut Vec<u8>) -> bool {
        self.state.encode_mouse(event, out)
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
        save::restore(&mut t.state, &mut t.parser, state, false)?;
        Ok(t)
    }

    // ---------------------------------------------------------- images

    /// Moves the images waiting to be decoded to `out` (each image once;
    /// a restored terminal hands out its undecoded images again). The
    /// embedder decodes them off the parser thread and calls
    /// [`Terminal::finish_image_decode`] (inline-images spec 2).
    pub fn take_image_decodes(&mut self, out: &mut Vec<crate::graphics::DecodeJob>) {
        use crate::graphics::{DecodeJob, ImageData, ImageKey};
        for (key, img) in &mut self.state.graphics.images {
            if let ImageData::Pending {
                format,
                zlib,
                bytes,
                queued,
            } = &mut img.data
                && !*queued
            {
                *queued = true;
                out.push(DecodeJob {
                    key: ImageKey(*key),
                    format: *format,
                    zlib: *zlib,
                    width: img.width,
                    height: img.height,
                    data: bytes.clone(),
                });
            }
        }
    }

    /// Delivers a decode result. Pixels of the wrong size count as a
    /// failure. Unknown or already finished keys are ignored (the image was
    /// replaced or deleted meanwhile). Queues the deferred response, if
    /// any; the embedder then takes replies as after `advance`.
    pub fn finish_image_decode(
        &mut self,
        key: crate::graphics::ImageKey,
        result: Result<
            std::sync::Arc<dyn crate::graphics::ImagePixels>,
            crate::graphics::DecodeError,
        >,
    ) {
        self.state.finish_decode(key.0, result);
    }

    /// Whether a chunked transmission is in assembly.
    pub fn image_upload_in_progress(&self) -> bool {
        self.state.graphics.upload.is_some()
    }

    /// Bytes assembled so far by the transmission in progress (0 if none).
    pub fn image_upload_bytes(&self) -> usize {
        self.state
            .graphics
            .upload
            .as_ref()
            .map_or(0, |u| u.bytes.len())
    }

    /// Aborts a chunked transmission in assembly, without a response (the
    /// core does this when one stalls; inline-images spec 4.2). Returns
    /// whether one was in progress.
    pub fn abort_image_upload(&mut self) -> bool {
        self.state.graphics.upload.take().is_some()
    }

    /// Changes whenever images or placements change in a way a renderer
    /// must see; full-screen scrolls are reported by grid damage instead.
    pub fn graphics_generation(&self) -> u64 {
        self.state.graphics.generation
    }

    /// Whether any placement exists on the active screen.
    pub fn has_image_placements(&self) -> bool {
        self.state
            .graphics
            .has_placements(usize::from(self.state.active == Screen::Alternate))
    }

    /// The placements of the active screen, in creation order.
    pub fn image_placements(&self) -> impl Iterator<Item = crate::graphics::PlacementView> + '_ {
        let g = &self.state.graphics;
        let slot = usize::from(self.state.active == Screen::Alternate);
        let top = g.top_abs[slot];
        g.placements[slot]
            .iter()
            .map(move |p| crate::graphics::PlacementView {
                image: crate::graphics::ImageKey(p.image),
                image_id: g.images.get(&p.image).map_or(0, |i| i.id),
                id: p.id,
                row: p.abs_row - top,
                col: p.col,
                cols: p.cols,
                rows: p.rows,
                clip_top: p.clip_top,
                clip_bottom: p.clip_bottom,
                dest: p.dest,
                cell: p.cell,
                src: p.src,
                z: p.z,
                seq: p.seq,
            })
    }

    /// Every stored image.
    pub fn images(&self) -> impl Iterator<Item = crate::graphics::ImageInfo> + '_ {
        self.state
            .graphics
            .images
            .iter()
            .map(|(k, i)| crate::graphics::ImageInfo {
                key: crate::graphics::ImageKey(*k),
                id: i.id,
                number: i.number,
                width: i.width,
                height: i.height,
                state: i.state(),
            })
    }

    /// The decoded pixels of an image, once decoding finished.
    pub fn image_pixels(
        &self,
        key: crate::graphics::ImageKey,
    ) -> Option<&std::sync::Arc<dyn crate::graphics::ImagePixels>> {
        match &self.state.graphics.images.get(&key.0)?.data {
            crate::graphics::ImageData::Ready(px) => Some(px),
            _ => None,
        }
    }

    /// Bytes counted against `ImageLimits::max_memory_bytes`, plus the
    /// transmission in assembly.
    pub fn image_memory_bytes(&self) -> u64 {
        self.state.graphics.memory()
    }

    /// A deterministic 64-bit digest of the visible state (active grid
    /// cells, cursor, active screen, modes) for divergence detection between
    /// daemon and client (ADR 0115 `Digest` record). Not a security control.
    ///
    /// FNV-1a 64 (offset basis `0xcbf29ce484222325`, prime `0x100000001b3`)
    /// over this byte sequence; integers are little-endian, `bool` is one
    /// byte 0/1, and a string is its UTF-8 length as `u32` then its bytes:
    ///
    /// 1. the ASCII bytes `vt-digest-1`;
    /// 2. size: columns `u16`, rows `u16`; active screen `u8` (1 alternate);
    /// 3. cursor: row `u16`, column `u16`, pending wrap, visible (DECTCEM),
    ///    shape `u8` (0 block, 1 underline, 2 bar), blinking, shape chosen by
    ///    the program (DECSCUSR 1 to 6 since power-on, RIS or DECSCUSR 0);
    /// 4. one `bool` per entry of [`KNOWN_MODES`], in that order;
    /// 5. the window title;
    /// 6. each active row, top to bottom: line attribute `u8` (0 single,
    ///    1 double width, 2 double height top, 3 bottom), wrapped; then each
    ///    cell, left to right: flags `u16` limited to `WIDE`, `SPACER`,
    ///    `WRAP_SPACER`, `PROTECTED`; the cluster text (empty for an empty
    ///    cell or a spacer); the resolved style (foreground, background,
    ///    underline colour as 4 bytes each: `0 0 0 0` default, `1 i 0 0`
    ///    palette, `2 r g b` direct; attribute bits bold, faint, italic,
    ///    blink, inverse, invisible, strikethrough, overline from bit 0;
    ///    underline `u8` 0 none to 5 dashed in declaration order); the link:
    ///    `u8` 0 none, 1 without `id=`, 2 with, then the `id` string (empty
    ///    if none) and the URI string.
    ///
    /// Not covered: scrollback, row ids, style and link numbering (so two
    /// terminals that render alike digest alike), the inactive screen,
    /// palette and colour overrides, the icon title, OSC 133 marks, input
    /// modes outside [`KNOWN_MODES`] and the parser tail.
    pub fn digest(&self) -> u64 {
        save::digest(&self.state)
    }
}
