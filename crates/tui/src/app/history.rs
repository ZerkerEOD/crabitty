//! The History screen (`prefix h`): the audit log's history search, a
//! pane's play-by-play and a command's details, as the window's History
//! tab shows them, drawn over the panes while it is open.
//!
//! The screen is the client's small equivalent of the window's view tab:
//!
//! - [`ViewNav`] is the navigation, exactly as the tab uses it (typing
//!   edits the query, Enter opens, Esc, Backspace on an empty query and
//!   Alt+Left go back, arrows and Page keys move, digits pick a details
//!   action).
//! - A display terminal of its own holds what the screen shows. It is fed
//!   only the bytes the two-stage replay made (`core::views::replay`:
//!   text and colours, nothing else) and the screen's own reset. Nothing
//!   is connected to it: replies are discarded, the clipboard is denied,
//!   there are no link schemes and no images, and its events are dropped.
//!   So stored output shown here cannot change this client's own terminal:
//!   the compositor draws its cells like a pane's.
//! - The questions go to a [`HistoryReader`], which the link gives
//!   ([`super::link::ClientLink::history`]): the session executable answers
//!   them with the audit log's own library, so every sentence, the scope
//!   page and its actions are the History tab's.
//!
//! Two shortcuts beside the tab's keys: Alt+r turns "Search remote
//! systems" on and off, Alt+l "Search this computer"; the status line shows
//! both. `/` in a play-by-play searches its text; `q` on an empty query
//! closes the screen, as the prefix then `h` does.

use std::ops::Range;
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId;
use crabitty_core::plugin_ui::sanitize_line;
use crabitty_core::shown_time::ShownZone;
use crabitty_core::views::nav::{Prepared, Preparer, Status, ViewEffect, ViewKey, ViewNav};
use crabitty_core::views::page::Rebuild;
use crabitty_core::views::{ViewRequest, ViewStart};
use crabitty_vt_core::config::{
    ClipboardAccess, ClipboardPolicy, EngineRole, ImageLimits, ReportPolicy,
};
use crabitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEvent, MouseEventKind,
    NamedKey,
};
use crabitty_vt_core::{Config, Limits, Size, Terminal};

use super::copy::{CopyMode, CopyOutcome};

/// Why the screen does not open: a shared account's attachment, a
/// read-only one, a paired device, or another link that is not the
/// owner's.
pub const NOT_OWNER: &str = "The audit log can only be read by its owner.";

/// What the screen says in place of this computer's windows when the
/// client does not run on the session daemon's computer as its account.
pub const WINDOWS_HIDDEN: &str =
    "Windows' history is kept by each computer's terminal window and is not reachable from here.";

/// [`WINDOWS_HIDDEN`] where the screen's line has no room for it.
pub const WINDOWS_HIDDEN_SHORT: &str = "Windows' history is not reachable";

/// The fewest characters of a machine's name the screen's line keeps when
/// it shortens it (the last one is "…").
pub const MIN_MACHINE_CHARS: usize = 8;

/// `name` in at most `k` characters: its start, ended with "…" when cut.
fn shorten(name: &str, k: usize) -> String {
    if name.chars().count() <= k {
        return name.to_owned();
    }
    let mut out: String = name.chars().take(k.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// What a changed audit key says in this client (accepting it is the
/// window's).
pub const ACCEPT_IN_WINDOW: &str =
    "Its audit key changed: accept the new key in the History tab of a window.";

/// What a computer that needs sign-in says in this client: it never asks
/// for a password.
#[must_use]
pub fn sign_in_elsewhere(host: &str) -> String {
    format!(
        "Connect to {} once in a window or with ssh, then try again here.",
        sanitize_line(host, 64)
    )
}

/// Why another computer cannot be added by name here.
pub const NO_ADDING: &str = "Computers are read here when they are marked in the SSH Manager, or for one search with on:NAME.";

/// The title of the screen, before the query or the breadcrumb.
pub const TITLE: &str = "History";

/// The id the display terminal is drawn under (no session pane has it).
pub const DISPLAY_PANE: PaneId = PaneId(u64::MAX - 7);

/// Rows of the screen's own lines above the display terminal.
pub const HEADER_ROWS: u16 = 2;

/// The display terminal's scrollback: above the page window's 20 000
/// rows and the search's 2 000 hits of two rows, so nothing shown is
/// evicted (as the window's view tab).
const SCROLLBACK_ROWS: u32 = 25_000;

/// The display terminal's scrollback memory cap.
const SCROLLBACK_BYTES: u64 = 64 << 20;

/// The screen's own bytes that empty the display terminal before new
/// content: plain colours, cursor home, screen and scrollback erased,
/// cursor hidden.
const RESET: &[u8] = b"\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[?25l";

/// Rows a wheel notch scrolls.
const WHEEL_ROWS: u64 = 3;

/// Two clicks on one row within this are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Which switch a shortcut flips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    /// "Search this computer" (Alt+l).
    Local,
    /// "Search remote systems" (Alt+r).
    Remote,
}

/// What the screen calls the logs it reads, as the reader found them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistorySources {
    /// The machine of the session daemon the client is attached to
    /// ("Sessions on {machine}").
    pub sessions_on: String,
    /// The client runs on that machine as the daemon's account: this
    /// computer's windows are read too.
    pub windows: bool,
    /// The machine the client runs on (its marked computers are the ones
    /// marked there).
    pub here: String,
    /// How many computers are marked there.
    pub marked: usize,
}

impl HistorySources {
    /// The line under the query: each log, named for what it is.
    #[must_use]
    pub fn line(&self) -> String {
        let mut parts = vec![format!(
            "Sessions on {}",
            sanitize_line(&self.sessions_on, 64)
        )];
        parts.push(if self.windows {
            "Windows on this computer".to_owned()
        } else {
            WINDOWS_HIDDEN.to_owned()
        });
        parts.push(self.marked_text());
        parts.join(" \u{b7} ")
    }

    /// [`HistorySources::line`] in at most `width` cells, every part kept.
    /// When the whole line does not fit, in this order, until it does: the
    /// sentence about windows' history takes its short form
    /// ([`WINDOWS_HIDDEN_SHORT`]); the machine names are shortened (their
    /// start kept, ended with "…", never fewer than [`MIN_MACHINE_CHARS`]
    /// characters); "Marked computers: none" leaves out where; the parts
    /// take their shortest words ("Windows here" or "Windows: not here",
    /// "Marked: N"); "Sessions" leaves out its machine. Only a screen
    /// narrower than all of that has the line cut, with "…". The machine's
    /// full name is in the client's own status line.
    #[must_use]
    pub fn line_in(&self, width: usize) -> String {
        let session = sanitize_line(&self.sessions_on, 64);
        let here = sanitize_line(&self.here, 64);
        let (windows_long, windows_short, windows_least) = if self.windows {
            (
                "Windows on this computer",
                "Windows on this computer",
                "Windows here",
            )
        } else {
            (WINDOWS_HIDDEN, WINDOWS_HIDDEN_SHORT, "Windows: not here")
        };
        let (marked_where, marked_plain, marked_least) = match self.marked {
            0 => (
                Some("Marked computers: none on "),
                "Marked computers: none".to_owned(),
                "Marked: none".to_owned(),
            ),
            n => (None, self.marked_text(), format!("Marked: {n}")),
        };
        // (windows part, marked part, whether the marked part ends with
        // this computer's name, whether "Sessions" names its machine)
        let levels: [(&str, &str, bool, bool); 6] = [
            (
                windows_long,
                marked_where.unwrap_or(marked_plain.as_str()),
                marked_where.is_some(),
                true,
            ),
            (
                windows_short,
                marked_where.unwrap_or(marked_plain.as_str()),
                marked_where.is_some(),
                true,
            ),
            (windows_short, marked_plain.as_str(), false, true),
            (windows_least, marked_plain.as_str(), false, true),
            (windows_least, marked_least.as_str(), false, true),
            (windows_least, marked_least.as_str(), false, false),
        ];
        let fits = |l: &str| usize::from(super::status::width(l)) <= width;
        let longest = session.chars().count().max(here.chars().count());
        for (windows, marked, with_here, named) in levels {
            let build = |k: Option<usize>| {
                let cut = |name: &str| k.map_or_else(|| name.to_owned(), |k| shorten(name, k));
                let first = if named {
                    format!("Sessions on {}", cut(&session))
                } else {
                    "Sessions".to_owned()
                };
                let here = if with_here { cut(&here) } else { String::new() };
                format!("{first} \u{b7} {windows} \u{b7} {marked}{here}")
            };
            let full = build(None);
            if fits(&full) {
                return full;
            }
            if named || with_here {
                for k in (MIN_MACHINE_CHARS..longest).rev() {
                    let l = build(Some(k));
                    if fits(&l) {
                        return l;
                    }
                }
            }
        }
        let least = format!("Sessions \u{b7} {windows_least} \u{b7} {marked_least}");
        let mut out = String::new();
        for c in least.chars() {
            let mut next = out.clone();
            next.push(c);
            next.push('\u{2026}');
            if !fits(&next) {
                break;
            }
            out.push(c);
        }
        if width > 0 {
            out.push('\u{2026}');
        }
        out
    }

    /// "Marked computers" as the switch and the line name them.
    #[must_use]
    pub fn marked_text(&self) -> String {
        match self.marked {
            0 => format!(
                "Marked computers: none on {}",
                sanitize_line(&self.here, 64)
            ),
            1 => "Marked computers: 1".to_owned(),
            n => format!("Marked computers: {n}"),
        }
    }
}

/// What came from the reader.
#[derive(Clone, Debug)]
pub enum HistoryNews {
    /// The answer to the screen's request `id`, prepared.
    Answer {
        /// The request's id.
        id: u64,
        /// The answer.
        answer: Box<Prepared>,
    },
    /// What the screen shows changed (`None`: all of it): asked again.
    Invalidate(Option<String>),
    /// An action asks the screen to start again here.
    Open(ViewStart),
    /// The two switches as they are now.
    Switches {
        /// "Search this computer".
        local: bool,
        /// "Search remote systems".
        remote: bool,
    },
    /// The logs read, named.
    Sources(HistorySources),
    /// Nothing can be read; the screen closes with this sentence.
    Failed(String),
}

/// The reading side of the screen: the audit log's history view answered
/// by the session executable. Every call returns at once; answers come
/// back through [`HistoryReader::take`] after the link wakes the event
/// loop. Dropping it ends the reading.
pub trait HistoryReader: Send {
    /// Asks `request` (the screen's request `id`); `prepare` readies the
    /// answer before it comes back (a timeline page is replayed there).
    fn ask(&self, id: u64, request: ViewRequest, prepare: Option<Preparer>);
    /// Turns a switch on or off.
    fn flip(&self, which: Switch);
    /// What came since the last call.
    fn take(&self) -> Vec<HistoryNews>;
}

/// What a key or a click did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The screen stays.
    Stay,
    /// The screen closes.
    Close,
    /// Copy this text (copy mode on the play-by-play).
    Copy(String),
}

/// The engine configuration of the display terminal: nothing connected
/// (replies discarded, clipboard denied, every report off, no link
/// schemes, images and string payloads at their smallest).
fn display_config(cols: u16, rows: u16) -> Config {
    Config {
        size: Size::new(cols.max(1), rows.max(1)),
        limits: Limits {
            scrollback_rows: SCROLLBACK_ROWS,
            scrollback_max_bytes: SCROLLBACK_BYTES,
            osc_max_bytes: 256,
            dcs_max_bytes: 64,
            apc_max_bytes: 64,
            title_max_bytes: 16,
            title_stack_depth: 0,
            hyperlink_uri_max_bytes: 16,
            hyperlinks_max: 16,
            replies_max_bytes: 256,
            events_max: 16,
            clipboard_requests_max: 0,
            cwd_max_bytes: 16,
            notification_max_bytes: 16,
            images: ImageLimits {
                max_payload_bytes: 1 << 10,
                max_dimension: 1,
                max_pixels: 1,
                max_memory_bytes: 1 << 20,
                max_images: 1,
                max_placements: 1,
            },
            ..Limits::default()
        },
        role: EngineRole::Mirror,
        clipboard: ClipboardPolicy {
            write: ClipboardAccess::Deny,
            read: ClipboardAccess::Deny,
        },
        reports: ReportPolicy {
            rectangle_checksum: false,
            title_report: false,
            color_query: false,
            size_report: false,
        },
        hyperlink_schemes: Vec::new(),
        ..Config::default()
    }
}

/// The open screen.
pub struct HistoryScreen {
    reader: Box<dyn HistoryReader>,
    nav: ViewNav,
    zone: ShownZone,
    display: Terminal,
    /// Row id at the top of the display terminal's view; `None`: its end.
    top: Option<u64>,
    /// A debounced search: the request's id, the request, when it is due.
    debounced: Option<(u64, ViewRequest, Instant)>,
    /// The content rows last told to the navigation.
    reported: Option<(usize, usize)>,
    /// Copy mode on the display terminal (`/` in a play-by-play, or the
    /// copy keys).
    copy: Option<CopyMode>,
    sources: Option<HistorySources>,
    switches: Option<(bool, bool)>,
    /// The last click: when, and on which content row.
    click: Option<(Instant, usize)>,
    /// The display terminal's size (columns, rows).
    size: (u16, u16),
    search: crabitty_config::model::Search,
}

impl HistoryScreen {
    /// Opens the screen on `reader`, its display `cols` × `rows`, times in
    /// `zone`, at the empty query (what a search will read, the panes).
    #[must_use]
    pub fn open(
        reader: Box<dyn HistoryReader>,
        zone: ShownZone,
        cols: u16,
        rows: u16,
        search: crabitty_config::model::Search,
    ) -> Self {
        let size = (cols.max(1), rows.max(1));
        let (nav, fx) = ViewNav::new(ViewStart::Search(String::new()), zone.clone(), size.0);
        let mut s = Self {
            reader,
            nav,
            zone,
            display: Terminal::new(display_config(size.0, size.1)),
            top: None,
            debounced: None,
            reported: None,
            copy: None,
            sources: None,
            switches: None,
            click: None,
            size,
            search,
        };
        let _ = s.apply(fx, Instant::now());
        s
    }

    /// The navigation (tests and the status line).
    #[must_use]
    pub fn nav(&self) -> &ViewNav {
        &self.nav
    }

    /// The display terminal.
    #[must_use]
    pub fn display(&self) -> &Terminal {
        &self.display
    }

    /// The display terminal's size (columns, rows).
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// The switches as the reader last said (`None` before it said).
    #[must_use]
    pub fn switches(&self) -> Option<(bool, bool)> {
        self.switches
    }

    /// The logs read, as the reader last said.
    #[must_use]
    pub fn sources(&self) -> Option<&HistorySources> {
        self.sources.as_ref()
    }

    /// Copy mode on the play-by-play is on.
    #[must_use]
    pub fn copying(&self) -> Option<&CopyMode> {
        self.copy.as_ref()
    }

    // ------------------------------------------------------------ effects

    /// Carries out the navigation's effects; whether it asked to close.
    fn apply(&mut self, fx: Vec<ViewEffect>, now: Instant) -> bool {
        let mut close = false;
        for e in fx {
            match e {
                ViewEffect::Ask {
                    id,
                    request,
                    debounce: Some(d),
                } => self.debounced = Some((id, request, now + d)),
                ViewEffect::Ask {
                    id,
                    request,
                    debounce: None,
                } => self.send(id, request),
                ViewEffect::Show(r) => self.feed(r),
                ViewEffect::Redraw => {}
                ViewEffect::Close => close = true,
            }
        }
        close
    }

    fn send(&mut self, id: u64, request: ViewRequest) {
        let prepare = self.nav.preparer(id);
        self.reader.ask(id, request, prepare);
    }

    /// Feeds the display terminal: only a rebuild's bytes (replayed by the
    /// navigation) and the screen's own reset ever reach it.
    fn feed(&mut self, r: Rebuild) {
        match r {
            Rebuild::Nothing => return,
            Rebuild::Append(bytes) => {
                // The view stays where it is while rows come in below.
                if self.top.is_none() {
                    self.top = Some(self.display.grid().active_row_id(0).0);
                }
                self.display.advance(&bytes);
                let bottom = self.display.grid().active_row_id(0).0;
                if self.top.is_some_and(|t| t >= bottom) {
                    self.top = None;
                }
            }
            Rebuild::Replace { bytes, top_row } => {
                self.display.advance(RESET);
                self.display.advance(&bytes);
                self.copy = None;
                self.scroll_to_row(top_row.map(|r| r as u64));
            }
        }
        self.drop_engine_output();
        self.reported = None;
    }

    /// Whatever the display terminal would say or report goes nowhere.
    fn drop_engine_output(&mut self) {
        let mut replies = Vec::new();
        self.display.take_replies(&mut replies);
        for _ in self.display.drain_events() {}
    }

    /// Puts content row `row` at the top (`None`: the end).
    fn scroll_to_row(&mut self, row: Option<u64>) {
        let g = self.display.grid();
        let bottom = g.active_row_id(0).0;
        self.top = row
            .map(|r| g.oldest_row_id().0.saturating_add(r))
            .filter(|r| *r < bottom);
    }

    /// The row id at the top of the view.
    fn top_id(&self) -> u64 {
        let g = self.display.grid();
        let (oldest, live) = (g.oldest_row_id().0, g.active_row_id(0).0);
        self.top.unwrap_or(live).clamp(oldest, live)
    }

    /// Rows scrolled back from the end (what the compositor draws).
    #[must_use]
    pub fn scroll(&self) -> usize {
        if let Some(c) = &self.copy {
            return c.scroll(&self.display);
        }
        let live = self.display.grid().active_row_id(0).0;
        usize::try_from(live.saturating_sub(self.top_id())).unwrap_or(usize::MAX)
    }

    /// The content rows the view shows (first, last).
    fn shown_rows(&self) -> (usize, usize) {
        let oldest = self.display.grid().oldest_row_id().0;
        let top = usize::try_from(self.top_id().saturating_sub(oldest)).unwrap_or(usize::MAX);
        let rows = usize::from(self.size.1.max(1));
        (top, top.saturating_add(rows - 1))
    }

    /// Tells the navigation which rows show, when that changed (it may ask
    /// for more blocks or hits).
    fn report(&mut self, now: Instant) -> bool {
        let shown = self.shown_rows();
        if self.reported == Some(shown) {
            return false;
        }
        self.reported = Some(shown);
        let fx = self.nav.scrolled(shown.0, shown.1);
        self.apply(fx, now)
    }

    /// Scrolls the least that shows the selected rows.
    fn reveal(&mut self) {
        let Some(r) = self.nav.selected_rows() else {
            return;
        };
        let (top, bottom) = self.shown_rows();
        let rows = bottom - top + 1;
        let want = if r.start < top {
            r.start
        } else if r.end > bottom + 1 {
            r.end.saturating_sub(rows).min(r.start)
        } else {
            return;
        };
        self.scroll_to_row(Some(want as u64));
    }

    /// The selected hit or block as a selection of the view (start row,
    /// start column, end row, end column), or copy mode's selection.
    #[must_use]
    pub fn selection(&self) -> Option<(u16, u16, u16, u16)> {
        if let Some(c) = &self.copy {
            return c.selection(&self.display);
        }
        let r = self.nav.selected_rows()?;
        let oldest = self.display.grid().oldest_row_id().0;
        let top = self.top_id();
        let rows = u64::from(self.size.1.max(1));
        let first = oldest.saturating_add(r.start as u64).max(top);
        let last = oldest
            .saturating_add((r.end as u64).saturating_sub(1))
            .min(top + rows - 1);
        if r.is_empty() || first > last {
            return None;
        }
        let at = |id: u64| u16::try_from(id - top).unwrap_or(u16::MAX);
        Some((at(first), 0, at(last), self.size.0.saturating_sub(1)))
    }

    /// Where copy mode's cursor is in the view.
    #[must_use]
    pub fn copy_cursor(&self) -> Option<(u16, u16)> {
        self.copy.as_ref().and_then(|c| c.cursor(&self.display))
    }

    // ------------------------------------------------------------ news

    /// Takes what the reader sent; `Err` with a sentence when the screen
    /// must close because nothing can be read, `Ok(true)` when the
    /// navigation asked to close.
    pub fn poll(&mut self, now: Instant) -> Result<bool, String> {
        let mut close = false;
        for n in self.reader.take() {
            match n {
                HistoryNews::Answer { id, answer } => {
                    let fx = self.nav.answer_prepared(id, *answer);
                    close |= self.apply(fx, now);
                }
                HistoryNews::Invalidate(source) => {
                    let fx = self.nav.invalidate(source.as_deref());
                    // A search asked again waits no debounce.
                    close |= self.apply(fx, now);
                }
                HistoryNews::Open(start) => {
                    let (nav, fx) = ViewNav::new(start, self.zone.clone(), self.size.0);
                    self.nav = nav;
                    self.debounced = None;
                    self.copy = None;
                    self.display.advance(RESET);
                    self.top = None;
                    close |= self.apply(fx, now);
                }
                HistoryNews::Switches { local, remote } => self.switches = Some((local, remote)),
                HistoryNews::Sources(s) => self.sources = Some(s),
                HistoryNews::Failed(why) => return Err(why),
            }
        }
        close |= self.report(now);
        Ok(close)
    }

    /// Sends a search whose debounce is over.
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, _, due)) = &self.debounced
            && now >= *due
            && let Some((id, request, _)) = self.debounced.take()
            && self.nav.is_current(id)
        {
            self.send(id, request);
        }
    }

    /// When a debounced search is due.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.debounced.as_ref().map(|d| d.2)
    }

    /// The display's size: a new width rebuilds the content (the
    /// navigation's `set_width`), a new height keeps the rows shown.
    pub fn layout(&mut self, cols: u16, rows: u16, now: Instant) {
        let size = (cols.max(1), rows.max(1));
        if size == self.size {
            return;
        }
        let (top, _) = self.shown_rows();
        let kept = self.top.map(|_| top as u64);
        let width_changed = size.0 != self.size.0;
        self.size = size;
        self.display.resize(Size::new(size.0, size.1));
        self.drop_engine_output();
        self.copy = None;
        if width_changed {
            let fx = self.nav.set_width(size.0);
            let _ = self.apply(fx, now);
        } else {
            self.scroll_to_row(kept);
        }
        self.reported = None;
        let _ = self.report(now);
    }

    // ------------------------------------------------------------ keys

    /// Keys to the navigation, then the selection kept in view.
    fn nav_keys(&mut self, keys: &[ViewKey], now: Instant) -> Outcome {
        let mut close = false;
        for k in keys {
            let fx = self.nav.key(*k);
            close |= self.apply(fx, now);
            if close {
                return Outcome::Close;
            }
        }
        self.reveal();
        if self.report(now) {
            return Outcome::Close;
        }
        Outcome::Stay
    }

    /// A key while the screen is open (the prefix and the overlays had
    /// it first).
    pub fn key(&mut self, ev: &KeyEvent, now: Instant) -> Outcome {
        if ev.kind == KeyEventKind::Release {
            return Outcome::Stay;
        }
        if let Some(mut c) = self.copy.take() {
            match c.key(ev, &self.display) {
                CopyOutcome::Stay => self.copy = Some(c),
                CopyOutcome::Leave => self.top = Some(c.top_row()),
                CopyOutcome::Copy(text) => {
                    self.top = Some(c.top_row());
                    return Outcome::Copy(text);
                }
            }
            self.reported = None;
            let _ = self.report(now);
            return Outcome::Stay;
        }
        let m = ev.mods;
        let command = m.contains(Modifiers::CTRL) || m.contains(Modifiers::SUPER);
        let alt = m.contains(Modifiers::ALT);
        let shift = m.contains(Modifiers::SHIFT);
        let plain = !alt && !shift;
        if alt && !command {
            match ev.key {
                Key::Char('r' | 'R') => {
                    self.reader.flip(Switch::Remote);
                    return Outcome::Stay;
                }
                Key::Char('l' | 'L') => {
                    self.reader.flip(Switch::Local);
                    return Outcome::Stay;
                }
                _ => {}
            }
        }
        let k = match ev.key {
            _ if command => None,
            Key::Named(NamedKey::Up) if !alt => Some(ViewKey::Up),
            Key::Named(NamedKey::Down) if !alt => Some(ViewKey::Down),
            Key::Named(NamedKey::PageUp) if plain => Some(ViewKey::PageUp),
            Key::Named(NamedKey::PageDown) if plain => Some(ViewKey::PageDown),
            Key::Named(NamedKey::Home) if plain => Some(ViewKey::Home),
            Key::Named(NamedKey::End) if plain => Some(ViewKey::End),
            Key::Named(NamedKey::Enter | NamedKey::Keypad(KeypadKey::Enter)) => Some(if alt {
                ViewKey::AltEnter
            } else {
                ViewKey::Enter
            }),
            Key::Named(NamedKey::Escape) if plain => Some(ViewKey::Back),
            Key::Named(NamedKey::Left) if alt && !shift => Some(ViewKey::Back),
            Key::Named(NamedKey::Backspace) if !alt => Some(ViewKey::Backspace),
            _ => None,
        };
        if let Some(k) = k {
            return self.nav_keys(&[k], now);
        }
        if command || alt {
            return Outcome::Stay;
        }
        let text = typed_text(ev);
        if text.is_empty() {
            return Outcome::Stay;
        }
        let in_search = self.nav.query();
        if in_search == Some("") && text == "q" {
            return Outcome::Close;
        }
        if in_search.is_none() && text == "/" {
            self.copy_mode(true);
            return Outcome::Stay;
        }
        let keys: Vec<ViewKey> = text
            .chars()
            .map(|c| match c.to_digit(10) {
                Some(d) => ViewKey::Digit(d as u8),
                None => ViewKey::Char(c),
            })
            .collect();
        self.nav_keys(&keys, now)
    }

    /// Pasted text goes into the query (as typed); nothing elsewhere.
    pub fn paste(&mut self, text: &str, now: Instant) -> Outcome {
        if let Some(c) = &mut self.copy {
            if let Some(s) = &mut c.search {
                s.edit.insert(text);
            }
            return Outcome::Stay;
        }
        if self.nav.query().is_none() {
            return Outcome::Stay;
        }
        let keys: Vec<ViewKey> = text
            .chars()
            .filter(|c| !c.is_control())
            .take(crabitty_core::views::limits::QUERY)
            .map(ViewKey::Char)
            .collect();
        self.nav_keys(&keys, now)
    }

    /// Copy mode on the display terminal at the rows shown; with
    /// `searching`, its search prompt open.
    pub fn copy_mode(&mut self, searching: bool) {
        if self.copy.is_none() {
            let mut c = CopyMode::new(DISPLAY_PANE, &self.display, &self.search);
            let back = i64::try_from(self.scroll()).unwrap_or(i64::MAX);
            c.scroll_by(&self.display, -back);
            self.copy = Some(c);
        }
        if searching && let Some(c) = &mut self.copy {
            c.open_search(true);
        }
    }

    /// Scrolls the view by `rows` (negative: towards the top).
    pub fn scroll_by(&mut self, rows: i64, now: Instant) {
        if let Some(c) = &mut self.copy {
            c.scroll_by(&self.display, rows);
            return;
        }
        let g = self.display.grid();
        let (oldest, live) = (g.oldest_row_id().0, g.active_row_id(0).0);
        let top = self.top_id();
        let to = if rows < 0 {
            top.saturating_sub(rows.unsigned_abs())
        } else {
            top.saturating_add(rows.unsigned_abs())
        }
        .clamp(oldest, live);
        self.top = (to < live).then_some(to);
        let _ = self.report(now);
    }

    /// Selects the hit or block on content row `row` by the navigation's
    /// own keys (Home, then Down), so the navigation stays the one that
    /// knows the selection.
    fn select_row(&mut self, row: usize, now: Instant) -> Outcome {
        let mut keys = Vec::new();
        if let Some(page) = self.nav.page() {
            let Some(index) = page.rows().iter().position(|r| r.contains(&row)) else {
                return Outcome::Stay;
            };
            keys.push(ViewKey::Home);
            keys.extend(std::iter::repeat_n(ViewKey::Down, index));
        } else if let Some(rows) = self.hit_rows() {
            let Some(index) = rows.iter().position(|r| r.contains(&row)) else {
                return Outcome::Stay;
            };
            keys.push(ViewKey::Home);
            keys.extend(std::iter::repeat_n(ViewKey::Down, index));
        }
        if keys.is_empty() {
            return Outcome::Stay;
        }
        // Moving only: no Enter, no request beyond more hits.
        for k in keys {
            let fx = self.nav.key(k);
            if self.apply(fx, now) {
                return Outcome::Close;
            }
        }
        Outcome::Stay
    }

    /// The content rows of each hit shown (measured by stepping the
    /// selection: the navigation keeps them).
    fn hit_rows(&self) -> Option<Vec<Range<usize>>> {
        let n = self.nav.hits_shown()?.len();
        let mut rows = Vec::with_capacity(n);
        let mut probe = self.nav.clone();
        let _ = probe.key(ViewKey::Home);
        for _ in 0..n {
            match probe.selected_rows() {
                Some(r) => {
                    if rows.last() == Some(&r) {
                        break;
                    }
                    rows.push(r);
                }
                None => break,
            }
            let _ = probe.key(ViewKey::Down);
        }
        Some(rows)
    }

    /// A mouse event inside the display terminal, `row` and `col` counted
    /// from its top left cell.
    pub fn mouse(&mut self, m: &MouseEvent, row: u16, col: u16, now: Instant) -> Outcome {
        match (m.kind, m.button) {
            (MouseEventKind::Press, Some(MouseButton::WheelUp)) => {
                self.scroll_by(-(WHEEL_ROWS as i64), now);
                Outcome::Stay
            }
            (MouseEventKind::Press, Some(MouseButton::WheelDown)) => {
                self.scroll_by(WHEEL_ROWS as i64, now);
                Outcome::Stay
            }
            (MouseEventKind::Press, Some(MouseButton::Left)) => {
                if let Some(c) = &mut self.copy {
                    c.point(&self.display, row, col, false);
                    return Outcome::Stay;
                }
                let (top, _) = self.shown_rows();
                let content = top + usize::from(row);
                let double = self
                    .click
                    .is_some_and(|(at, r)| r == content && now.duration_since(at) < DOUBLE_CLICK);
                let out = self.select_row(content, now);
                if out == Outcome::Close {
                    return out;
                }
                if double {
                    self.click = None;
                    return self.nav_keys(&[ViewKey::Enter], now);
                }
                self.click = Some((now, content));
                self.reveal();
                let _ = self.report(now);
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    // ------------------------------------------------------------ lines

    /// The screen's first line: the query being typed (with the caret's
    /// column), or where the screen is.
    #[must_use]
    pub fn top_line(&self) -> (String, Option<usize>) {
        match self.nav.query() {
            Some(q) => {
                let lead = format!("{TITLE} \u{b7} Search: ");
                let text = format!("{lead}{}", sanitize_line(q, 256));
                let caret = super::status::width(&text) as usize;
                (text, Some(caret))
            }
            None => (
                format!(
                    "{TITLE} \u{b7} {}",
                    sanitize_line(&self.nav.breadcrumb(), 256)
                ),
                None,
            ),
        }
    }

    /// The screen's second line: the logs it reads, named, in at most
    /// `width` cells ([`HistorySources::line_in`]).
    #[must_use]
    pub fn sources_line(&self, width: usize) -> String {
        self.sources
            .as_ref()
            .map(|s| s.line_in(width))
            .unwrap_or_default()
    }

    /// The status under the content: the navigation's status, and whether
    /// it is an error.
    #[must_use]
    pub fn status(&self) -> (String, bool) {
        if let Some(c) = &self.copy {
            if let Some(s) = &c.search {
                return (format!("search: {}", s.edit.shown()), false);
            }
            if let Some(m) = &c.message {
                return (m.clone(), false);
            }
        }
        let s = self.nav.status();
        let error = matches!(s, Status::Error(_));
        (sanitize_line(&s.text(), 512), error)
    }

    /// The two switches as the status line shows them, each with its
    /// switch: `[x] This computer` and `[ ] Marked computers`.
    #[must_use]
    pub fn switch_labels(&self) -> Vec<(String, Switch)> {
        let Some((local, remote)) = self.switches else {
            return Vec::new();
        };
        let mark = |on: bool| if on { "[x]" } else { "[ ]" };
        let marked = match &self.sources {
            Some(s) if s.marked == 0 => s.marked_text(),
            _ => "Marked computers".to_owned(),
        };
        vec![
            (format!("{} This computer", mark(local)), Switch::Local),
            (format!("{} {marked}", mark(remote)), Switch::Remote),
        ]
    }

    /// Turns a switch (a click on it in the status line).
    pub fn flip(&self, which: Switch) {
        self.reader.flip(which);
    }
}

/// What a key types (empty for none).
fn typed_text(ev: &KeyEvent) -> String {
    if !ev.text.is_empty() {
        return ev.text.chars().filter(|c| !c.is_control()).collect();
    }
    match ev.key {
        Key::Char(c) if ev.mods.contains(Modifiers::SHIFT) => ev
            .shifted
            .unwrap_or_else(|| c.to_ascii_uppercase())
            .to_string(),
        Key::Char(c) => c.to_string(),
        Key::Named(_) => String::new(),
    }
}
