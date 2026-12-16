//! The status bar's model, shared by the window's bar and the terminal
//! client's status line. No window code and no terminal code: a drawer
//! fills a [`BarInput`] with what it knows this instant, calls [`render`]
//! with the width it has and a function that measures text (pixels in the
//! window, cells in the terminal client), and draws the [`BarLine`] it gets.
//!
//! **The spec.** [`BarSpec::from_config`] takes the three lists of
//! `[status_bar]` (left, centre, right), the separator, the formats, the
//! interval and the command entries as the configuration crate has already
//! checked them (`crabitty_config::status_bar::format_error` refuses a bad
//! format when the file is read; this module adds no second check).
//! [`BarSpec::for_terminal_client`] also appends `marks` and `prefix` to the
//! right list when the person's lists leave them out: the read-only,
//! shared, control, viewport and connection marks say who else sees or
//! drives the session, and a client never hides them.
//!
//! **Fitting.** The right group gets its room first, then the left, and
//! the centre takes what is left (each after the room the others' kept
//! segments need). Inside a group, while it is too wide, the segment of the
//! lowest priority (the later one among equals) is cut in the middle with
//! `…` by the rule of the tab strip ([`crate::chrome::elide_middle`]), and
//! dropped when the cut would leave nothing but `…`. The segments of `marks`
//! and `prefix` are never dropped: when they alone are too wide they are cut,
//! down to nothing at a width of zero, so the line is never wider than the
//! width. The centre group is centred on the whole width when it fits there,
//! else moved as little as the left and right groups need.
//!
//! **Figures.** `cpu`, `load`, `memory`, `disk:PATH`, `battery` and
//! `uptime` come from the latest [`Sample`] of the machine the session runs
//! on ([`BarFigures`]). A figure that is none shows `–`; so does every
//! figure while a session's daemon is older and sends none (with a tooltip
//! that says so), and `load` on Windows, which has no load average.
//!
//! **Icons** (`tabs.status_pills = "icons"`, the window's row only): a
//! plugin's item that names an icon shows the icon and its short text, and
//! the marks of sharing and of the programs show two people and a plug
//! with their numbers; every word that left them is in their tooltip. The
//! drawer says how wide an icon is in its unit ([`BarInput::icon_side`]).
//! With `"words"`, and always in the terminal client, the line is text.
//!
//! **Time.** `time` and `date` are the person's own clock in the zone the
//! drawer gives (UTC with ` UTC` after the time when the zone could not be
//! read). The codes are those the configuration accepts
//! (`crabitty_config::status_bar::TIME_CODES`), written by this module
//! since the civil-time crate has no formatter: `%H` hours 00 to 23, `%M`
//! minutes, `%S` seconds, `%I` hours 01 to 12, `%p` AM or PM, `%a` and `%A`
//! the day's name short and long, `%d` the day 01 to 31, `%e` the day
//! padded with a space, `%b` and `%B` the month's name short and long, `%m`
//! the month 01 to 12, `%y` and `%Y` the year in two and four digits, `%j`
//! the day of the year 001 to 366, `%%` a `%`. Names are English.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crabitty_civil_time::{Zone, civil_from_days, days_from_civil, weekday};
use crabitty_config::status_bar::{BarCommand, BarFormats, BarItem, CommandPlace, StatusBar};
use crabitty_hoststat::{Battery, BatteryState, Load, MAX_DISKS, Sample, Space, What};
use crabitty_session_proto::host_stats::{
    STATS_BATTERY, STATS_CPU, STATS_DISK, STATS_LOAD, STATS_MEM, STATS_UPTIME,
};

use crabitty_render::ChromeIcon;

use crate::chrome::{PillIcon, elide_middle, status_icon};
use crate::park::TaskState;
use crate::plugins::{StatusIcon, StatusSegment, Tone};
use crate::session::controls::may_type;
use crate::session::{ConnectionState, ControlMember, Role, RosterMember, RosterWho};

/// Most characters of a tab's title in the bar.
pub const MAX_TAB_TITLE_CHARS: usize = 24;

/// Most characters of the session name and the host.
pub const MAX_NAME_CHARS: usize = 32;

/// Most characters of an account's name in the sharing mark.
pub const MAX_SHARED_NAME_CHARS: usize = 24;

/// Most characters of a command's output, a mode, a program's name or a
/// plugin's text before fitting.
pub const MAX_ITEM_CHARS: usize = 64;

/// Most characters of a folder or a tooltip.
pub const MAX_LONG_CHARS: usize = 256;

/// What a figure shows when it has no value.
pub const NO_FIGURE: &str = "\u{2013}";

/// The tooltip of every figure while the session's daemon is older and
/// sends no figures.
pub const OLDER_DAEMON_TOOLTIP: &str =
    "This session's daemon is older and does not send its computer's figures.";

// ================================================================ the spec

/// What the bar shows, from `[status_bar]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarSpec {
    /// Items on the left, in order.
    pub left: Vec<BarItem>,
    /// Items in the centre, in order.
    pub center: Vec<BarItem>,
    /// Items on the right, in order.
    pub right: Vec<BarItem>,
    /// What goes between two segments of a group.
    pub separator: String,
    /// How each figure, the time and the date are written.
    pub formats: BarFormats,
    /// How often the figures are brought up to date.
    pub interval: Duration,
    /// The command entries a `cmd:NAME` item names.
    pub commands: Vec<BarCommand>,
    /// The centre group starts right after the left group instead of in
    /// the middle of the width: the terminal client's line, whose tabs
    /// have always followed the session's name. The window centres.
    pub center_after_left: bool,
}

impl Default for BarSpec {
    fn default() -> Self {
        Self::from_config(&StatusBar::default())
    }
}

impl BarSpec {
    /// The spec of the window's bar: the three lists, the separator, the
    /// formats, the interval and the commands as the file has them.
    #[must_use]
    pub fn from_config(bar: &StatusBar) -> Self {
        Self {
            left: bar.left.clone(),
            center: bar.center.clone(),
            right: bar.right.clone(),
            separator: bar.separator.clone(),
            formats: bar.format.clone(),
            interval: bar.interval.as_std(),
            commands: bar.command.clone(),
            center_after_left: false,
        }
    }

    /// The spec of the terminal client's line: [`BarSpec::from_config`],
    /// with `marks` and then `prefix` appended to the right list when no
    /// list holds them, and the centre group right after the left one (the
    /// columns the line has always had).
    #[must_use]
    pub fn for_terminal_client(bar: &StatusBar) -> Self {
        let mut spec = Self::from_config(bar);
        spec.keep_marks_and_prefix();
        spec.center_after_left = true;
        spec
    }

    /// Appends `marks` and then `prefix` to the right list, each only when
    /// no list holds it already.
    pub fn keep_marks_and_prefix(&mut self) {
        for kept in [BarItem::Marks, BarItem::Prefix] {
            if !self.items().any(|i| *i == kept) {
                self.right.push(kept);
            }
        }
    }

    /// Every item of the three lists, left first.
    pub fn items(&self) -> impl Iterator<Item = &BarItem> {
        self.left.iter().chain(&self.center).chain(&self.right)
    }

    /// Whether any list holds `item`.
    #[must_use]
    pub fn has(&self, item: &BarItem) -> bool {
        self.items().any(|i| i == item)
    }

    /// The command entry `name`, if there is one.
    #[must_use]
    pub fn command(&self, name: &str) -> Option<&BarCommand> {
        self.commands.iter().find(|c| c.name == name)
    }
}

// =============================================================== the input

/// One tab as the bar shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarTab {
    /// Title (the tab's name, else its focused pane's title, else the
    /// program); a program's text, cleaned here.
    pub title: String,
    /// The selected tab.
    pub active: bool,
    /// A pane in it is zoomed.
    pub zoomed: bool,
    /// A bell rang in it.
    pub bell: bool,
    /// Output arrived while it was hidden.
    pub activity: bool,
}

/// The marks of the `marks` item: who else sees or drives the session, and
/// the state of the link to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarMarks {
    /// This view shows part of a larger session.
    pub viewport: bool,
    /// The sharing mark ([`shared_text`]).
    pub shared: Option<String>,
    /// The mark of the programs that control the session
    /// ([`control_text`]).
    pub control: Option<String>,
    /// On one's own session, while other accounts are attached: how many,
    /// and whether one of them can type (the sharing mark's icon form).
    pub shared_count: Option<(usize, bool)>,
    /// The programs the mark counts, and whether one can type (the mark's
    /// icon form).
    pub control_count: Option<(usize, bool)>,
    /// Attached read-only.
    pub read_only: bool,
    /// The link's state; shown only when worth showing
    /// ([`connection_text`]).
    pub connection: Option<ConnectionState>,
}

/// The machine's figures as the drawer has them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BarFigures {
    /// None yet (the first sample has not come).
    #[default]
    Waiting,
    /// The session's daemon is older and sends no figures: every figure
    /// shows `–` with [`OLDER_DAEMON_TOOLTIP`], never this machine's.
    OlderDaemon,
    /// The latest sample.
    Sample(Sample),
}

/// One plugin's status item as the bar shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarPlugin {
    /// The plugin's id.
    pub plugin: String,
    /// The item's id in the plugin's manifest.
    pub item: String,
    /// One line of text; a plugin's text, cleaned here.
    pub text: String,
    /// Colour of the text.
    pub tone: Tone,
    /// The pointer's tooltip.
    pub tooltip: Option<String>,
    /// A click runs the item's action.
    pub clickable: bool,
    /// Higher stays longer when room runs out, among plugin items.
    pub priority: i16,
    /// The icon its plugin named for it.
    pub icon: Option<StatusIcon>,
    /// The short text beside the icon; a plugin's text, cleaned here.
    pub short: Option<String>,
}

impl From<&StatusSegment> for BarPlugin {
    fn from(s: &StatusSegment) -> Self {
        Self {
            plugin: s.plugin.clone(),
            item: s.item.clone(),
            text: s.text.clone(),
            tone: s.tone,
            tooltip: s.tooltip.clone(),
            clickable: s.action.is_some(),
            priority: s.priority,
            icon: s.icon,
            short: s.short.clone(),
        }
    }
}

/// What the drawer knows this instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarInput {
    /// The session's name; empty for a window that is no session (then the
    /// `session` item shows nothing).
    pub session: String,
    /// The tooltip of the session's segment (the label's tooltip in the
    /// window).
    pub session_tooltip: Option<String>,
    /// The name of the computer the session runs on; empty for none.
    pub host: String,
    /// The tabs, in order.
    pub tabs: Vec<BarTab>,
    /// The parked tasks' states.
    pub tray: Vec<TaskState>,
    /// Jobs of the focused pane's shell.
    pub jobs: usize,
    /// A mode's label (`COPY`, `SEARCH`).
    pub mode: Option<String>,
    /// The marks.
    pub marks: BarMarks,
    /// The terminal client's prefix, while it is armed: its label.
    pub prefix: Option<String>,
    /// The focused pane's folder, as the drawer wants it shown.
    pub folder: Option<String>,
    /// The focused pane's program.
    pub program: Option<String>,
    /// The machine's figures.
    pub figures: BarFigures,
    /// The latest first line of each command, by name.
    pub commands: BTreeMap<String, String>,
    /// The plugins' status items, in display order.
    pub plugins: Vec<BarPlugin>,
    /// Now, milliseconds since 1970 (UTC).
    pub now_ms: u64,
    /// The person's own zone; none when it could not be read (the time is
    /// then UTC and says so).
    pub zone: Option<Arc<Zone>>,
    /// Icons in place of words where all is well (`tabs.status_pills =
    /// "icons"`): only the window's row; the terminal client shows words.
    pub icons: bool,
    /// The width of an icon in the measure's unit.
    pub icon_side: u32,
    /// The space between an icon and the text after it.
    pub icon_gap: u32,
}

// ============================================================== the output

/// What a click on a segment does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum BarHit {
    /// Nothing.
    #[default]
    Nothing,
    /// The session's label: its menu (window) or the session picker.
    Session,
    /// A tab, by its index in [`BarInput::tabs`].
    Tab(usize),
    /// A plugin's clickable item: run its action.
    Plugin {
        /// The plugin's id.
        plugin: String,
        /// The item's id.
        item: String,
    },
    /// A command's item, by the command's name.
    Command(String),
}

/// One segment of the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarSegment {
    /// The item that made it.
    pub item: BarItem,
    /// Its text, cleaned and, where room ran out, cut with `…`; empty for
    /// a segment that shows its icon alone.
    pub text: String,
    /// An icon before the text (the window's row in icon form only).
    pub icon: Option<PillIcon>,
    /// Colour of the text ([`Tone::Accent`] is the terminal client's
    /// highlight).
    pub tone: Tone,
    /// The pointer's tooltip (the whole text when it was cut).
    pub tooltip: Option<String>,
    /// What a click does.
    pub hit: BarHit,
    /// Where it starts, in the measure's unit from the line's left end.
    pub x: u32,
    /// Its width in the measure's unit.
    pub width: u32,
}

impl BarSegment {
    /// The terminal client's highlight: any tone but [`Tone::Normal`].
    #[must_use]
    pub fn highlight(&self) -> bool {
        self.tone != Tone::Normal
    }
}

/// The line: three groups of segments. Two lines that compare equal draw
/// the same, so a drawer redraws only when its line changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarLine {
    /// The left group, from `x` 0.
    pub left: Vec<BarSegment>,
    /// The centre group.
    pub center: Vec<BarSegment>,
    /// The right group, ending at the width.
    pub right: Vec<BarSegment>,
    /// What the drawer writes between two segments of a group (in the gap
    /// the positions leave).
    pub separator: String,
}

impl BarLine {
    /// Every segment, left to right.
    pub fn segments(&self) -> impl Iterator<Item = &BarSegment> {
        self.left.iter().chain(&self.center).chain(&self.right)
    }

    /// What a click at `x` does.
    #[must_use]
    pub fn hit(&self, x: u32) -> BarHit {
        self.segments()
            .find(|s| s.width > 0 && x >= s.x && x < s.x + s.width)
            .map_or(BarHit::Nothing, |s| s.hit.clone())
    }

    /// The tooltip at `x`, if any.
    #[must_use]
    pub fn tooltip(&self, x: u32) -> Option<&str> {
        self.segments()
            .find(|s| s.width > 0 && x >= s.x && x < s.x + s.width)
            .and_then(|s| s.tooltip.as_deref())
    }
}

// ============================================================ text helpers

/// Bidirectional formatting characters, which could reorder what a person
/// reads (dropped from a program's text).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` without control and bidirectional formatting characters, cut to at
/// most `max` characters (and `4 * max + 4` bytes) without a mark.
fn clean(s: &str, max: usize) -> String {
    let cap = 4 * max + 4;
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > cap {
            break;
        }
        out.push(c);
    }
    out.chars()
        .filter(|c| !is_bidi_control(*c))
        .take(max)
        .collect()
}

/// `s` cleaned of control and bidirectional formatting characters and
/// clipped to `max` characters, with `…` when cut (the terminal client's
/// rule for names and titles).
#[must_use]
pub fn clip(s: &str, max: usize) -> String {
    let cap = 4 * max + 4;
    let mut kept = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if kept.len() + c.len_utf8() > cap {
            break;
        }
        kept.push(c);
    }
    let s: String = kept.chars().filter(|c| !is_bidi_control(*c)).collect();
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The width of `s` in terminal cells (a wide character is two, a control
/// character one), as the terminal client's compositor counts it: the
/// terminal client's `measure`.
#[must_use]
pub fn cell_width(s: &str) -> u32 {
    crabitty_vt_core::unicode::graphemes(s)
        .map(|g| {
            if g.chars().next().is_some_and(char::is_control) {
                1
            } else {
                u32::from(crabitty_vt_core::unicode::cluster_width(g, false).min(2))
            }
        })
        .sum()
}

/// A tab's text: `index:title` (1-based) and its marks: ` Z` zoomed, `!`
/// a bell, `#` output while hidden.
#[must_use]
pub fn tab_text(index: usize, t: &BarTab) -> String {
    let mut s = format!("{}:{}", index + 1, clip(&t.title, MAX_TAB_TITLE_CHARS));
    if t.zoomed {
        s.push_str(" Z");
    }
    if t.bell {
        s.push('!');
    }
    if t.activity && !t.active {
        s.push('#');
    }
    s
}

/// The tray's text: `tray N`, with the running and ended counts; none for
/// an empty tray.
#[must_use]
pub fn tray_text(tray: &[TaskState]) -> Option<String> {
    if tray.is_empty() {
        return None;
    }
    let running = tray
        .iter()
        .filter(|s| matches!(s, TaskState::Running))
        .count();
    let ended = tray
        .iter()
        .filter(|s| matches!(s, TaskState::Ended { .. } | TaskState::Done { .. }))
        .count();
    let mut s = format!("tray {}", tray.len());
    let mut parts = Vec::new();
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    if ended > 0 {
        parts.push(format!("{ended} done"));
    }
    if !parts.is_empty() {
        let _ = write!(s, " ({})", parts.join(", "));
    }
    Some(s)
}

/// The link's state as text, when it is worth showing.
#[must_use]
pub fn connection_text(c: &ConnectionState) -> Option<String> {
    match c {
        ConnectionState::Connected { screen_mode: false } => None,
        ConnectionState::Connected { screen_mode: true } => Some("screen mode".into()),
        ConnectionState::Connecting => Some("connecting".into()),
        ConnectionState::Reconnecting {
            next_attempt_ms,
            unacked_input,
        } => {
            let mut s = format!("reconnecting in {}s", next_attempt_ms.div_ceil(1000));
            if *unacked_input > 0 {
                let _ = write!(s, ", {unacked_input} B unsent");
            }
            Some(s)
        }
        ConnectionState::Prompting => Some("waiting for ssh".into()),
        ConnectionState::Closed(t) => Some(clip(t, 48)),
    }
}

/// The sharing mark. On one's own session, while another account is
/// attached: `[shared: NAME]` for one, `[shared: N]` for more, with `rw`
/// after `shared` when any of them can type; nothing while none is. On
/// another account's session (`guest_of`), always: `[OWNER: watching]` or
/// `[OWNER: can type]`, by this attachment's role as the daemon lists it
/// (`role` until it has). Names are another party's text: cleaned and
/// clipped here.
#[must_use]
pub fn shared_text(roster: &[RosterMember], guest_of: Option<&str>, role: Role) -> Option<String> {
    if let Some(owner) = guest_of {
        let role = roster.iter().find(|m| m.me).map_or(role, |m| m.role);
        let what = match role {
            Role::ReadOnly => "watching",
            Role::ReadWrite => "can type",
        };
        return Some(format!("[{}: {what}]", clip(owner, MAX_SHARED_NAME_CHARS)));
    }
    let others: Vec<&RosterMember> = roster
        .iter()
        .filter(|m| m.who == RosterWho::Account && !m.me)
        .collect();
    let first = others.first()?;
    let rw = if others.iter().any(|m| m.role == Role::ReadWrite) {
        " rw"
    } else {
        ""
    };
    let who = if others.len() == 1 {
        clip(&first.label, MAX_SHARED_NAME_CHARS)
    } else {
        others.len().to_string()
    };
    Some(format!("[shared{rw}: {who}]"))
}

/// The mark of the programs that control the session: `[control: N]`
/// while N programs do, `[control rw: N]` when one of them can type
/// without a person allowing each write; nothing while none does.
#[must_use]
pub fn control_text(list: &[ControlMember]) -> Option<String> {
    control_mark_text(list.len(), list.iter().any(may_type))
}

/// [`control_text`] from the count and whether one can type (a held
/// mark's, [`crate::calm::HeldMark`]).
#[must_use]
pub fn control_mark_text(count: usize, can_type: bool) -> Option<String> {
    if count == 0 {
        return None;
    }
    let rw = if can_type { " rw" } else { "" };
    Some(format!("[control{rw}: {count}]"))
}

/// A count as an icon's pill shows it: the number, and `· can type` when
/// one of them can.
#[must_use]
pub fn count_text(count: usize, can_type: bool) -> String {
    if can_type {
        format!("{count} \u{b7} can type")
    } else {
        count.to_string()
    }
}

// ================================================================= formats

const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The codes of a time or date format, in order (`%%` included as `%`).
fn time_codes(format: &str) -> impl Iterator<Item = char> + '_ {
    let mut chars = format.chars();
    std::iter::from_fn(move || {
        loop {
            if chars.next()? == '%' {
                return chars.next();
            }
        }
    })
}

/// `now_ms` written by `format` in `zone` (UTC when none). The codes are
/// those listed in the module's documentation; an unknown code is written
/// as it is (the configuration refuses one when the file is read).
#[must_use]
pub fn format_time(format: &str, now_ms: u64, zone: Option<&Zone>) -> String {
    let secs = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX / 2);
    let offset = zone.map_or(0, |z| z.offset_at(secs));
    let local = secs.saturating_add(i64::from(offset));
    let days = local.div_euclid(86_400);
    let in_day = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let wd = weekday(days) as usize % 7;
    let month_name = MONTH_NAMES[(month as usize).clamp(1, 12) - 1];
    let day_name = DAY_NAMES[wd];
    let yday = days - days_from_civil(year, 1, 1) + 1;
    let (hh, mm, ss) = (in_day / 3600, in_day % 3600 / 60, in_day % 60);
    let mut out = String::with_capacity(format.len() + 8);
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let _ = match chars.next() {
            Some('H') => write!(out, "{hh:02}"),
            Some('M') => write!(out, "{mm:02}"),
            Some('S') => write!(out, "{ss:02}"),
            Some('I') => write!(out, "{:02}", if hh % 12 == 0 { 12 } else { hh % 12 }),
            Some('p') => write!(out, "{}", if hh < 12 { "AM" } else { "PM" }),
            Some('a') => write!(out, "{}", &day_name[..3]),
            Some('A') => write!(out, "{day_name}"),
            Some('d') => write!(out, "{day:02}"),
            Some('e') => write!(out, "{day:>2}"),
            Some('b') => write!(out, "{}", &month_name[..3]),
            Some('B') => write!(out, "{month_name}"),
            Some('m') => write!(out, "{month:02}"),
            Some('y') => write!(out, "{:02}", year.rem_euclid(100)),
            Some('Y') => write!(out, "{year}"),
            Some('j') => write!(out, "{yday:03}"),
            Some('%') => write!(out, "%"),
            Some(other) => write!(out, "%{other}"),
            None => write!(out, "%"),
        };
    }
    out
}

/// `format` with each `{field}` replaced by `value(field)`; a field
/// without a value, or a brace without its pair, is written as it is (the
/// configuration refuses both when the file is read).
fn fill(format: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(format.len() + 8);
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        match value(name) {
            Some(v) => out.push_str(&v),
            None => {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// An amount of bytes in binary units: `512 B`, `3.4 KiB`, `15 GiB` (one
/// decimal under ten).
#[must_use]
pub fn bytes_text(n: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut unit = 0usize;
    let mut div: u128 = 1;
    while unit + 1 < UNITS.len() && u128::from(n) >= div * 1024 {
        div *= 1024;
        unit += 1;
    }
    if unit == 0 {
        return format!("{n} B");
    }
    let tenths = (u128::from(n) * 10 + div / 2) / div;
    if tenths < 100 {
        format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
    } else {
        format!("{} {}", (tenths + 5) / 10, UNITS[unit])
    }
}

/// `part` of `whole` in whole percent, rounded; none for a whole of zero.
fn percent(part: u64, whole: u64) -> Option<String> {
    (whole > 0).then(|| {
        let p = (u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole);
        p.to_string()
    })
}

/// A load average from hundredths: `0.52`.
fn load_text(x100: u32) -> String {
    format!("{}.{:02}", x100 / 100, x100 % 100)
}

/// A time since start in days and hours (`3d 4h`), hours alone under a
/// day (`4h`), minutes alone under an hour (`35m`).
#[must_use]
pub fn uptime_text(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{m}m")
    }
}

/// What a battery's `{state}` says.
#[must_use]
pub fn battery_state_text(state: BatteryState) -> &'static str {
    match state {
        BatteryState::Charging => "charging",
        BatteryState::Discharging => "on battery",
        BatteryState::Full => "full",
        BatteryState::NotCharging => "not charging",
        BatteryState::Unknown => "",
    }
}

/// The text of a figure item from `sample`, written by its format; none
/// when the figure is none (or the item is no figure).
#[must_use]
pub fn figure_text(item: &BarItem, formats: &BarFormats, sample: &Sample) -> Option<String> {
    let text = match item {
        BarItem::Cpu => {
            let p = sample.cpu_permille?;
            let pct = (u32::from(p.min(1000)) + 5) / 10;
            fill(&formats.cpu, |f| (f == "percent").then(|| pct.to_string()))
        }
        BarItem::Load => {
            let l: Load = sample.load?;
            fill(&formats.load, |f| match f {
                "1m" => Some(load_text(l.one)),
                "5m" => Some(load_text(l.five)),
                "15m" => Some(load_text(l.fifteen)),
                _ => None,
            })
        }
        BarItem::Memory => {
            let m: Space = sample.memory?;
            let pct = percent(m.used(), m.total)?;
            fill(&formats.memory, |f| match f {
                "used" => Some(bytes_text(m.used())),
                "free" => Some(bytes_text(m.free)),
                "total" => Some(bytes_text(m.total)),
                "percent" => Some(pct.clone()),
                _ => None,
            })
        }
        BarItem::Disk(path) => {
            let want = Path::new(path);
            let space = sample.disks.iter().find(|d| d.path == want)?.space?;
            let pct = percent(space.used(), space.total)?;
            let shown = clean(path, MAX_ITEM_CHARS);
            fill(&formats.disk, |f| match f {
                "path" => Some(shown.clone()),
                "free" => Some(bytes_text(space.free)),
                "used" => Some(bytes_text(space.used())),
                "total" => Some(bytes_text(space.total)),
                "percent" => Some(pct.clone()),
                _ => None,
            })
        }
        BarItem::Battery => {
            let b: Battery = sample.battery?;
            fill(&formats.battery, |f| match f {
                "percent" => Some(b.percent.min(100).to_string()),
                "state" => Some(battery_state_text(b.state).to_owned()),
                _ => None,
            })
        }
        BarItem::Uptime => {
            let s = sample.uptime_secs?;
            fill(&formats.uptime, |f| (f == "uptime").then(|| uptime_text(s)))
        }
        _ => return None,
    };
    Some(text.trim().to_owned())
}

// ======================================================= wire and sampling

/// What a drawer must sample, or subscribe to, for a spec.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarNeeds {
    /// The figures.
    pub what: What,
    /// The folders of the `disk:PATH` items, each once, in order, at most
    /// [`MAX_DISKS`].
    pub disks: Vec<String>,
    /// The command entries the `cmd:NAME` items name, each once, in order.
    pub commands: Vec<BarCommand>,
}

impl BarNeeds {
    /// Nothing to sample and no command to run.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.what.any() && self.disks.is_empty() && self.commands.is_empty()
    }

    /// The `what` bits of a `StatsSubscribe` (the disk bit with any disk).
    #[must_use]
    pub fn stats_bits(&self) -> u32 {
        let mut bits = 0;
        for (on, bit) in [
            (self.what.cpu, STATS_CPU),
            (self.what.load, STATS_LOAD),
            (self.what.memory, STATS_MEM),
            (!self.disks.is_empty(), STATS_DISK),
            (self.what.battery, STATS_BATTERY),
            (self.what.uptime, STATS_UPTIME),
        ] {
            if on {
                bits |= bit;
            }
        }
        bits
    }

    /// The folders for `crabitty_hoststat::Sampler::new`.
    #[must_use]
    pub fn disk_paths(&self) -> Vec<PathBuf> {
        self.disks.iter().map(PathBuf::from).collect()
    }

    /// The names of the commands the session's machine runs
    /// (`on = "session"`), for a `StatsSubscribe`.
    #[must_use]
    pub fn session_commands(&self) -> Vec<String> {
        self.commands
            .iter()
            .filter(|c| c.on == CommandPlace::Session)
            .map(|c| c.name.clone())
            .collect()
    }

    /// The commands this machine runs (`on = "here"`).
    pub fn local_commands(&self) -> impl Iterator<Item = &BarCommand> {
        self.commands.iter().filter(|c| c.on == CommandPlace::Here)
    }
}

/// What the drawer must sample or subscribe to for `spec`: nothing when the
/// lists hold no figure and no command.
#[must_use]
pub fn what_to_sample(spec: &BarSpec) -> BarNeeds {
    let mut needs = BarNeeds::default();
    for item in spec.items() {
        match item {
            BarItem::Cpu => needs.what.cpu = true,
            BarItem::Load => needs.what.load = true,
            BarItem::Memory => needs.what.memory = true,
            BarItem::Battery => needs.what.battery = true,
            BarItem::Uptime => needs.what.uptime = true,
            BarItem::Disk(p) => {
                if !needs.disks.contains(p) && needs.disks.len() < MAX_DISKS {
                    needs.disks.push(p.clone());
                }
            }
            BarItem::Cmd(name) => {
                if let Some(c) = spec.command(name)
                    && !needs.commands.iter().any(|k| k.name == *name)
                {
                    needs.commands.push(c.clone());
                }
            }
            _ => {}
        }
    }
    needs
}

/// When the bar must be drawn again at the latest: the sooner of the
/// interval and the next second (a time or date format with `%S`) or
/// minute (any other time or date item) boundary after `now_ms`.
#[must_use]
pub fn next_wake(spec: &BarSpec, now_ms: u64) -> Duration {
    let mut period_ms = None;
    for item in spec.items() {
        let format = match item {
            BarItem::Time => &spec.formats.time,
            BarItem::Date => &spec.formats.date,
            _ => continue,
        };
        let p = if time_codes(format).any(|c| c == 'S') {
            1_000
        } else {
            60_000
        };
        period_ms = Some(period_ms.map_or(p, |q: u64| q.min(p)));
    }
    match period_ms {
        Some(p) => spec.interval.min(Duration::from_millis(p - now_ms % p)),
        None => spec.interval,
    }
}

// ============================================================= the segments

/// A segment before fitting.
struct Draft {
    item: BarItem,
    text: String,
    icon: Option<PillIcon>,
    tone: Tone,
    tooltip: Option<String>,
    hit: BarHit,
    /// Drop order: lower goes first.
    rank: (u8, i16),
    /// `marks` and `prefix`: cut, never dropped.
    kept: bool,
}

impl Draft {
    fn new(item: &BarItem, text: String, tone: Tone, rank: u8) -> Self {
        Self {
            kept: matches!(item, BarItem::Marks | BarItem::Prefix),
            item: item.clone(),
            text,
            icon: None,
            tone,
            tooltip: None,
            hit: BarHit::Nothing,
            rank: (rank, 0),
        }
    }

    fn icon(mut self, icon: PillIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    fn hit(mut self, hit: BarHit) -> Self {
        self.hit = hit;
        self
    }

    fn tooltip(mut self, tooltip: Option<String>) -> Self {
        self.tooltip = tooltip;
        self
    }
}

/// The drop rank of each item: higher stays longer.
fn rank(item: &BarItem) -> u8 {
    match item {
        BarItem::Marks | BarItem::Prefix => u8::MAX,
        BarItem::Mode => 90,
        BarItem::Session => 80,
        BarItem::Tabs => 70,
        BarItem::Tray => 60,
        BarItem::Jobs => 55,
        BarItem::Time => 50,
        BarItem::Plugins | BarItem::Plugin(_) => 45,
        BarItem::Cmd(_) => 40,
        BarItem::Date => 35,
        BarItem::Host => 30,
        BarItem::Folder | BarItem::Program => 25,
        BarItem::Cpu
        | BarItem::Load
        | BarItem::Memory
        | BarItem::Disk(_)
        | BarItem::Battery
        | BarItem::Uptime => 20,
        BarItem::Text(_) => 10,
    }
}

fn plugin_draft(item: &BarItem, p: &BarPlugin, icons: bool) -> Draft {
    let tooltip = p.tooltip.as_deref().map(|t| clean(t, MAX_LONG_CHARS));
    let mut d = match p.icon.filter(|_| icons) {
        // The icon and its short text; every word that left is in the
        // tooltip (the plugin's own, else its whole text).
        Some(icon) => {
            let short = p
                .short
                .as_deref()
                .map(|t| clean(t, MAX_ITEM_CHARS))
                .unwrap_or_default();
            let whole = clean(&p.text, MAX_LONG_CHARS);
            Draft::new(item, short, p.tone, rank(item))
                .icon(status_icon(icon))
                .tooltip(tooltip.or_else(|| (!whole.is_empty()).then_some(whole)))
        }
        None => {
            Draft::new(item, clean(&p.text, MAX_ITEM_CHARS), p.tone, rank(item)).tooltip(tooltip)
        }
    };
    d.rank.1 = p.priority;
    if p.clickable {
        d = d.hit(BarHit::Plugin {
            plugin: p.plugin.clone(),
            item: p.item.clone(),
        });
    }
    d
}

/// The segments of one item, in order (none, one or several).
fn drafts(item: &BarItem, spec: &BarSpec, input: &BarInput, out: &mut Vec<Draft>) {
    let r = rank(item);
    match item {
        BarItem::Session => {
            if !input.session.is_empty() {
                out.push(
                    Draft::new(item, clip(&input.session, MAX_NAME_CHARS), Tone::Accent, r)
                        .hit(BarHit::Session)
                        .tooltip(input.session_tooltip.clone()),
                );
            }
        }
        BarItem::Host => {
            if !input.host.is_empty() {
                out.push(Draft::new(
                    item,
                    format!("@{}", clip(&input.host, MAX_NAME_CHARS)),
                    Tone::Normal,
                    r,
                ));
            }
        }
        BarItem::Tabs => {
            for (i, t) in input.tabs.iter().enumerate() {
                let tone = if t.active { Tone::Accent } else { Tone::Normal };
                let tooltip = (t.title.chars().count() > MAX_TAB_TITLE_CHARS)
                    .then(|| clean(&t.title, MAX_LONG_CHARS));
                let mut d = Draft::new(item, tab_text(i, t), tone, r)
                    .hit(BarHit::Tab(i))
                    .tooltip(tooltip);
                // The selected tab stays longer than the others.
                d.rank.1 = i16::from(t.active);
                out.push(d);
            }
        }
        BarItem::Mode => {
            if let Some(m) = &input.mode {
                out.push(Draft::new(item, clip(m, MAX_ITEM_CHARS), Tone::Accent, r));
            }
        }
        BarItem::Tray => {
            if let Some(t) = tray_text(&input.tray) {
                out.push(Draft::new(item, t, Tone::Normal, r));
            }
        }
        BarItem::Jobs => {
            if input.jobs > 0 {
                out.push(Draft::new(
                    item,
                    format!("jobs {}", input.jobs),
                    Tone::Normal,
                    r,
                ));
            }
        }
        BarItem::Marks => {
            let m = &input.marks;
            if m.viewport {
                out.push(Draft::new(item, "[viewport]".into(), Tone::Normal, r));
            }
            if let Some(s) = &m.shared {
                let words = clean(s, MAX_ITEM_CHARS);
                out.push(match m.shared_count.filter(|_| input.icons) {
                    Some((n, rw)) => counted(item, n, rw, words, ChromeIcon::People, r),
                    None => Draft::new(item, words, Tone::Accent, r),
                });
            }
            if let Some(c) = &m.control {
                let words = clean(c, MAX_ITEM_CHARS);
                out.push(match m.control_count.filter(|_| input.icons) {
                    Some((n, rw)) => counted(item, n, rw, words, ChromeIcon::Plug, r),
                    None => Draft::new(item, words, Tone::Accent, r),
                });
            }
            if m.read_only {
                out.push(Draft::new(item, "read-only".into(), Tone::Normal, r));
            }
            if let Some(c) = m.connection.as_ref().and_then(connection_text) {
                out.push(Draft::new(item, c, Tone::Accent, r));
            }
        }
        BarItem::Prefix => {
            if let Some(p) = &input.prefix {
                out.push(Draft::new(item, clean(p, MAX_ITEM_CHARS), Tone::Accent, r));
            }
        }
        BarItem::Time => {
            let mut t = format_time(&spec.formats.time, input.now_ms, input.zone.as_deref());
            if input.zone.is_none() {
                t.push_str(" UTC");
            }
            out.push(Draft::new(item, clean(&t, MAX_ITEM_CHARS), Tone::Normal, r));
        }
        BarItem::Date => {
            let t = format_time(&spec.formats.date, input.now_ms, input.zone.as_deref());
            out.push(Draft::new(item, clean(&t, MAX_ITEM_CHARS), Tone::Normal, r));
        }
        BarItem::Cpu
        | BarItem::Load
        | BarItem::Memory
        | BarItem::Disk(_)
        | BarItem::Battery
        | BarItem::Uptime => {
            let (text, tooltip) = match &input.figures {
                BarFigures::Waiting => (None, None),
                BarFigures::OlderDaemon => (None, Some(OLDER_DAEMON_TOOLTIP.to_owned())),
                BarFigures::Sample(s) => (figure_text(item, &spec.formats, s), None),
            };
            let text = text.map_or_else(|| NO_FIGURE.to_owned(), |t| clean(&t, MAX_ITEM_CHARS));
            out.push(Draft::new(item, text, Tone::Normal, r).tooltip(tooltip));
        }
        BarItem::Folder => {
            if let Some(f) = input.folder.as_deref().filter(|f| !f.is_empty()) {
                let shown = clean(f, MAX_LONG_CHARS);
                out.push(Draft::new(item, shown.clone(), Tone::Normal, r).tooltip(Some(shown)));
            }
        }
        BarItem::Program => {
            if let Some(p) = input.program.as_deref().filter(|p| !p.is_empty()) {
                out.push(Draft::new(item, clip(p, MAX_ITEM_CHARS), Tone::Normal, r));
            }
        }
        BarItem::Plugins => {
            for p in &input.plugins {
                out.push(plugin_draft(item, p, input.icons));
            }
        }
        BarItem::Plugin(id) => {
            for p in input.plugins.iter().filter(|p| p.plugin == *id) {
                out.push(plugin_draft(item, p, input.icons));
            }
        }
        BarItem::Cmd(name) => {
            let text = input
                .commands
                .get(name)
                .map(|o| clip(o, MAX_ITEM_CHARS))
                .filter(|o| !o.is_empty())
                .unwrap_or_else(|| NO_FIGURE.to_owned());
            out.push(Draft::new(item, text, Tone::Normal, r).hit(BarHit::Command(name.clone())));
        }
        BarItem::Text(t) => {
            out.push(Draft::new(item, clip(t, MAX_ITEM_CHARS), Tone::Normal, r));
        }
    }
}

/// A mark in icon form: `icon` and the count, in the warning tone with
/// `· can type` when one of them can; its words are the tooltip.
fn counted(item: &BarItem, n: usize, rw: bool, words: String, icon: ChromeIcon, r: u8) -> Draft {
    let tone = if rw { Tone::Warning } else { Tone::Accent };
    Draft::new(item, count_text(n, rw), tone, r)
        .icon(PillIcon::plain(icon))
        .tooltip(Some(words))
}

fn group_drafts(items: &[BarItem], spec: &BarSpec, input: &BarInput) -> Vec<Draft> {
    let mut out = Vec::new();
    for item in items {
        drafts(item, spec, input, &mut out);
    }
    // An empty text (an empty mode or prefix label) is no segment, unless
    // it shows an icon.
    out.retain(|d| !d.text.is_empty() || d.icon.is_some());
    out
}

// ================================================================ fitting

/// How a drawer measures text: pixels of the bar's font in the window,
/// cells ([`cell_width`]) in the terminal client.
pub type Measure<'a> = &'a dyn Fn(&str) -> u32;

/// The width of a group: its segments and one separator between each two
/// that are not empty.
fn group_width(segs: &[(Draft, u32)], sep_w: u32) -> u32 {
    let shown = segs.iter().filter(|(_, w)| *w > 0).count() as u32;
    segs.iter()
        .map(|(_, w)| *w)
        .fold(0u32, u32::saturating_add)
        .saturating_add(sep_w.saturating_mul(shown.saturating_sub(1)))
}

/// How a segment's icon is measured: its side, and the gap before text.
#[derive(Clone, Copy)]
struct IconSize {
    side: u32,
    gap: u32,
}

impl IconSize {
    /// The room of `d`'s icon (none without one): its side, and the gap
    /// when text follows.
    fn of(self, d: &Draft) -> u32 {
        match (&d.icon, d.text.is_empty()) {
            (None, _) => 0,
            (Some(_), true) => self.side,
            (Some(_), false) => self.side.saturating_add(self.gap),
        }
    }
}

/// A draft's width: its icon's room and its text's.
fn draft_width(d: &Draft, measure: Measure<'_>, icon: IconSize) -> u32 {
    let text = if d.text.is_empty() {
        0
    } else {
        measure(&d.text)
    };
    icon.of(d).saturating_add(text)
}

/// The room the kept segments of a group need, whole.
fn kept_width(drafts: &[Draft], sep_w: u32, measure: Measure<'_>, icon: IconSize) -> u32 {
    let widths: Vec<u32> = drafts
        .iter()
        .filter(|d| d.kept)
        .map(|d| draft_width(d, measure, icon))
        .filter(|w| *w > 0)
        .collect();
    let n = widths.len() as u32;
    widths
        .into_iter()
        .fold(0u32, u32::saturating_add)
        .saturating_add(sep_w.saturating_mul(n.saturating_sub(1)))
}

/// `text` cut in the middle with `…` to at most `room` (empty for a room
/// of zero), by the strip's rule.
fn elide(text: &str, room: u32, measure: Measure<'_>) -> String {
    if room == 0 {
        String::new()
    } else {
        elide_middle(text, room, measure)
    }
}

/// `seg` now shows `text`; its whole text becomes the tooltip when it had
/// none.
fn set_cut(seg: &mut (Draft, u32), text: String, measure: Measure<'_>, icon: IconSize) {
    if seg.0.tooltip.is_none() && !seg.0.text.is_empty() {
        seg.0.tooltip = Some(std::mem::take(&mut seg.0.text));
    }
    seg.0.text = text;
    seg.1 = draft_width(&seg.0, measure, icon);
}

/// The room `seg`'s text may have when it must lose `over`.
fn text_room(seg: &(Draft, u32), over: u32, icon: IconSize) -> u32 {
    seg.1.saturating_sub(over).saturating_sub(icon.of(&seg.0))
}

/// The group cut and thinned until it is at most `room` wide.
fn fit(
    drafts: Vec<Draft>,
    room: u32,
    sep_w: u32,
    measure: Measure<'_>,
    icon: IconSize,
) -> Vec<(Draft, u32)> {
    let mut segs: Vec<(Draft, u32)> = drafts
        .into_iter()
        .map(|d| {
            let w = draft_width(&d, measure, icon);
            (d, w)
        })
        .collect();
    loop {
        let total = group_width(&segs, sep_w);
        if total <= room {
            return segs;
        }
        let over = total - room;
        // The lowest rank first; among equals, the later one.
        let pick = segs
            .iter()
            .enumerate()
            .filter(|(_, (d, _))| !d.kept)
            .min_by(|(ia, (a, _)), (ib, (b, _))| a.rank.cmp(&b.rank).then(ib.cmp(ia)))
            .map(|(i, _)| i);
        if let Some(i) = pick {
            let text = elide(&segs[i].0.text, text_room(&segs[i], over, icon), measure);
            if text.is_empty() || text == "\u{2026}" {
                segs.remove(i);
            } else {
                set_cut(&mut segs[i], text, measure, icon);
            }
            continue;
        }
        // Only kept segments are left: cut the widest.
        let Some(i) = segs
            .iter()
            .enumerate()
            .filter(|(_, (_, w))| *w > 0)
            .max_by_key(|(i, (_, w))| (*w, usize::MAX - *i))
            .map(|(i, _)| i)
        else {
            return segs;
        };
        // An icon whose text is gone already goes too.
        if segs[i].0.icon.is_some() && segs[i].0.text.is_empty() {
            segs[i].0.icon = None;
            segs[i].1 = 0;
            continue;
        }
        let text = elide(&segs[i].0.text, text_room(&segs[i], over, icon), measure);
        set_cut(&mut segs[i], text, measure, icon);
    }
}

/// The segments with their places, from `x`.
fn place(segs: Vec<(Draft, u32)>, mut x: u32, sep_w: u32) -> Vec<BarSegment> {
    let mut out = Vec::with_capacity(segs.len());
    let mut any = false;
    for (d, w) in segs {
        if w > 0 {
            if any {
                x = x.saturating_add(sep_w);
            }
            any = true;
        }
        out.push(BarSegment {
            item: d.item,
            text: d.text,
            icon: d.icon,
            tone: d.tone,
            tooltip: d.tooltip,
            hit: d.hit,
            x,
            width: w,
        });
        x = x.saturating_add(w);
    }
    out
}

/// The bar for `input`, `width` wide in the unit of `measure` (pixels in
/// the window, cells in the terminal client, where [`cell_width`] counts
/// wide characters as two). Never wider than `width`; the segments of
/// `marks` and `prefix` are always there (cut, at worst to nothing).
#[must_use]
pub fn render(spec: &BarSpec, input: &BarInput, width: u32, measure: Measure<'_>) -> BarLine {
    let separator: String = clean(&spec.separator, 64);
    let sep_w = if separator.is_empty() {
        0
    } else {
        measure(&separator)
    };
    // Between two groups at least the width of a space, so that they never
    // touch even with an empty separator.
    let gap = sep_w.max(measure(" "));
    // A group's width with the gap that parts it from the next.
    let with_gap = |w: u32| if w > 0 { w.saturating_add(gap) } else { 0 };

    let icon = IconSize {
        side: input.icon_side,
        gap: input.icon_gap,
    };
    let left = group_drafts(&spec.left, spec, input);
    let center = group_drafts(&spec.center, spec, input);
    let right = group_drafts(&spec.right, spec, input);
    let need_l = kept_width(&left, sep_w, measure, icon);
    let need_c = kept_width(&center, sep_w, measure, icon);

    let right_room = width
        .saturating_sub(with_gap(need_l))
        .saturating_sub(with_gap(need_c));
    let right = fit(right, right_room, sep_w, measure, icon);
    let used_r = group_width(&right, sep_w);

    let left_room = width
        .saturating_sub(with_gap(used_r))
        .saturating_sub(with_gap(need_c));
    let left = fit(left, left_room, sep_w, measure, icon);
    let used_l = group_width(&left, sep_w);

    let center_room = width
        .saturating_sub(with_gap(used_l))
        .saturating_sub(with_gap(used_r));
    let center = fit(center, center_room, sep_w, measure, icon);
    let used_c = group_width(&center, sep_w);

    let lo = with_gap(used_l);
    let hi = width
        .saturating_sub(with_gap(used_r))
        .saturating_sub(used_c)
        .max(lo);
    let cx = if spec.center_after_left {
        lo
    } else {
        (width.saturating_sub(used_c) / 2).clamp(lo, hi)
    };
    BarLine {
        left: place(left, 0, sep_w),
        center: place(center, cx, sep_w),
        right: place(right, width.saturating_sub(used_r), sep_w),
        separator,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::units;
    use crabitty_hoststat::Disk;

    /// One unit per character: a stand-in for a font where every
    /// character is as wide.
    fn chars(s: &str) -> u32 {
        s.chars().count() as u32
    }

    /// The terminal client's measure.
    fn cells(s: &str) -> u32 {
        cell_width(s)
    }

    fn texts(segs: &[BarSegment]) -> Vec<&str> {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    fn highlights(segs: &[BarSegment]) -> Vec<bool> {
        segs.iter().map(BarSegment::highlight).collect()
    }

    fn at(y: i64, mo: u32, d: u32, h: i64, mi: i64, s: i64) -> u64 {
        let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s;
        u64::try_from(secs).unwrap() * 1000
    }

    /// The terminal client's first case (its `status.rs`), as data.
    fn client_input() -> BarInput {
        BarInput {
            session: "work".into(),
            host: "box".into(),
            tabs: vec![
                BarTab {
                    title: "vim".into(),
                    active: true,
                    zoomed: true,
                    ..BarTab::default()
                },
                BarTab {
                    title: "logs\x1b]2;x\x07".into(),
                    bell: true,
                    activity: true,
                    ..BarTab::default()
                },
            ],
            ..BarInput::default()
        }
    }

    fn full_sample() -> Sample {
        Sample {
            cpu_permille: Some(123),
            load: Some(Load {
                one: 52,
                five: 110,
                fifteen: 7,
            }),
            memory: Some(Space::new(16 << 30, 4 << 30)),
            swap: None,
            disks: vec![
                Disk {
                    path: PathBuf::from("/"),
                    space: Some(Space::new(500 << 30, 125 << 30)),
                },
                Disk {
                    path: PathBuf::from("/mnt/gone"),
                    space: None,
                },
            ],
            battery: Some(Battery {
                percent: 80,
                state: BatteryState::Charging,
            }),
            uptime_secs: Some(3 * 86_400 + 4 * 3600 + 59),
        }
    }

    /// Broken, this shows the default lists no longer reproducing the
    /// terminal client's line: a text, an order or a highlight of its
    /// first case (session, host, two tabs with their marks and a title
    /// with escape bytes) differs from what its `status.rs` builds.
    #[test]
    fn the_default_line_is_the_terminal_clients_line() {
        let spec = BarSpec::for_terminal_client(&StatusBar::default());
        assert_eq!(
            spec,
            BarSpec {
                center_after_left: true,
                ..BarSpec::default()
            },
            "the defaults hold marks and prefix"
        );
        let line = render(&spec, &client_input(), 80, &cells);
        assert_eq!(texts(&line.left), ["work", "@box"]);
        // The tabs follow the session and host, one cell apart, as the
        // terminal client has always drawn them ("work @box" is 9 cells).
        assert_eq!(line.center[0].x, 10);
        assert_eq!(highlights(&line.left), [true, false]);
        assert_eq!(texts(&line.center), ["1:vim Z", "2:logs]2;x!#"]);
        assert_eq!(highlights(&line.center), [true, false]);
        assert!(line.right.is_empty());
        assert_eq!(line.separator, " ");
    }

    /// Broken, this shows the right side of the terminal client's line in
    /// another order or with other words than its `status.rs` gives (its
    /// second case: tray, jobs, viewport, reconnecting, prefix), or a mark
    /// highlighted differently.
    #[test]
    fn the_default_right_side_is_the_terminal_clients() {
        let spec = BarSpec::default();
        let mut i = client_input();
        i.tray = vec![
            TaskState::Running,
            TaskState::Ended {
                code: Some(0),
                signal: None,
            },
        ];
        i.jobs = 2;
        i.marks.connection = Some(ConnectionState::Reconnecting {
            next_attempt_ms: 1500,
            unacked_input: 3,
        });
        i.prefix = Some("^B".into());
        i.marks.viewport = true;
        let line = render(&spec, &i, 120, &cells);
        assert_eq!(
            texts(&line.right),
            [
                "tray 2 (1 running, 1 done)",
                "jobs 2",
                "[viewport]",
                "reconnecting in 2s, 3 B unsent",
                "^B"
            ]
        );
        assert_eq!(highlights(&line.right), [false, false, false, true, true]);
        // Every mark in the order the terminal client's `build` pushes
        // them, after the mode.
        let mut i = client_input();
        i.mode = Some("COPY".into());
        i.tray = vec![TaskState::Running];
        i.jobs = 1;
        i.marks = BarMarks {
            viewport: true,
            shared: Some("[shared: dana]".into()),
            control: Some("[control: 1]".into()),
            read_only: true,
            connection: Some(ConnectionState::Connecting),
            ..BarMarks::default()
        };
        i.prefix = Some("^B".into());
        let line = render(&spec, &i, 200, &cells);
        assert_eq!(
            texts(&line.right),
            [
                "COPY",
                "tray 1 (1 running)",
                "jobs 1",
                "[viewport]",
                "[shared: dana]",
                "[control: 1]",
                "read-only",
                "connecting",
                "^B"
            ]
        );
        assert_eq!(
            highlights(&line.right),
            [true, false, false, false, true, true, false, true, true]
        );
        let connected = ConnectionState::Connected { screen_mode: false };
        assert_eq!(connection_text(&connected), None);
    }

    /// Broken, this shows a list of the file not reaching the spec, the
    /// terminal client hiding its marks or prefix when the person's lists
    /// leave them out, or adding them twice.
    #[test]
    fn parsing_to_spec() {
        let mut bar = StatusBar {
            left: vec![BarItem::Time, BarItem::Disk("/".into())],
            center: vec![],
            right: vec![BarItem::Cpu],
            separator: " | ".into(),
            interval: units::Duration::from_secs(5),
            ..StatusBar::default()
        };
        let spec = BarSpec::from_config(&bar);
        assert_eq!(spec.left, bar.left);
        assert_eq!(spec.right, [BarItem::Cpu]);
        assert_eq!(spec.separator, " | ");
        assert_eq!(spec.interval, Duration::from_secs(5));
        assert_eq!(spec.formats, BarFormats::default());
        assert!(!spec.has(&BarItem::Marks));
        let client = BarSpec::for_terminal_client(&bar);
        assert_eq!(
            client.right,
            [BarItem::Cpu, BarItem::Marks, BarItem::Prefix]
        );
        // Already there (on the left): not added again.
        bar.left.push(BarItem::Prefix);
        bar.center = vec![BarItem::Marks];
        let client = BarSpec::for_terminal_client(&bar);
        assert_eq!(client.right, [BarItem::Cpu]);
        assert_eq!(client.items().filter(|i| **i == BarItem::Prefix).count(), 1);
    }

    /// Broken, this shows a time or date code written wrong, the zone
    /// ignored, a day boundary in the zone missed, or the time read in UTC
    /// without saying so.
    #[test]
    fn time_and_date_codes() {
        let now = at(2026, 12, 5, 14, 7, 9);
        let plus1 = Zone::fixed(3600);
        assert_eq!(format_time("%H:%M:%S", now, Some(&plus1)), "15:07:09");
        assert_eq!(format_time("%I %p", now, Some(&plus1)), "03 PM");
        assert_eq!(
            format_time("%I %p", at(2026, 12, 5, 0, 30, 0), None),
            "12 AM"
        );
        assert_eq!(format_time("%a %d %b", now, None), "Sat 05 Dec");
        assert_eq!(format_time("%A %e %B", now, None), "Saturday  5 December");
        assert_eq!(format_time("%m/%y %Y %j", now, None), "12/26 2026 339");
        assert_eq!(format_time("100%% %", now, None), "100% %");
        assert_eq!(format_time("%Q", now, None), "%Q");
        // 23:30 UTC is the next day an hour east.
        let late = at(2026, 12, 5, 23, 30, 0);
        assert_eq!(format_time("%a %d", late, Some(&plus1)), "Sun 06");
        assert_eq!(format_time("%j", at(2024, 12, 31, 12, 0, 0), None), "366");
        // Every code the configuration accepts is written as something
        // other than itself.
        for c in crabitty_config::status_bar::TIME_CODES {
            let f = format!("%{c}");
            assert_ne!(format_time(&f, now, None), f, "{f}");
        }
        let spec = BarSpec {
            left: vec![BarItem::Time, BarItem::Date],
            ..BarSpec::default()
        };
        let mut input = BarInput {
            now_ms: now,
            ..BarInput::default()
        };
        let line = render(&spec, &input, 80, &chars);
        assert_eq!(texts(&line.left), ["14:07 UTC", "Sat 05 Dec"]);
        input.zone = Some(Arc::new(plus1));
        let line = render(&spec, &input, 80, &chars);
        assert_eq!(texts(&line.left), ["15:07", "Sat 05 Dec"]);
    }

    /// Broken, this shows a figure written wrong by its default or its own
    /// Broken, this shows a field the configuration accepts in a figure's
    /// format (its list of fields) that this module leaves unfilled, so
    /// that a valid file would show "{field}" in the bar.
    #[test]
    fn every_field_the_configuration_accepts_is_filled() {
        let s = full_sample();
        for (key, fields) in crabitty_config::status_bar::FORMAT_FIELDS {
            let (item, mut formats) = match *key {
                "cpu" => (BarItem::Cpu, BarFormats::default()),
                "load" => (BarItem::Load, BarFormats::default()),
                "memory" => (BarItem::Memory, BarFormats::default()),
                "disk" => (BarItem::Disk("/".into()), BarFormats::default()),
                "battery" => (BarItem::Battery, BarFormats::default()),
                "uptime" => (BarItem::Uptime, BarFormats::default()),
                other => panic!("a figure this module does not know: {other}"),
            };
            for field in *fields {
                let f = format!("<{{{field}}}>");
                assert_eq!(crabitty_config::status_bar::format_error(key, &f), None);
                match *key {
                    "cpu" => formats.cpu = f,
                    "load" => formats.load = f,
                    "memory" => formats.memory = f,
                    "disk" => formats.disk = f,
                    "battery" => formats.battery = f,
                    _ => formats.uptime = f,
                }
                let text = figure_text(&item, &formats, &s).unwrap();
                assert!(
                    !text.contains('{') && text.len() > 2,
                    "{key} {field}: {text}"
                );
            }
        }
    }

    /// Broken, this shows a figure written wrong by its default or its own
    /// format, a figure that is none shown as anything but "–", the older
    /// daemon's figures shown without its tooltip, or a command's line not
    /// reaching its item.
    #[test]
    fn every_format_and_its_dash() {
        let f = BarFormats::default();
        let s = full_sample();
        let text = |item: BarItem| figure_text(&item, &f, &s);
        assert_eq!(text(BarItem::Cpu).as_deref(), Some("cpu 12%"));
        assert_eq!(text(BarItem::Load).as_deref(), Some("load 0.52"));
        assert_eq!(text(BarItem::Memory).as_deref(), Some("mem 75%"));
        assert_eq!(
            text(BarItem::Disk("/".into())).as_deref(),
            Some("/ 125 GiB")
        );
        assert_eq!(text(BarItem::Battery).as_deref(), Some("bat 80%"));
        assert_eq!(text(BarItem::Uptime).as_deref(), Some("up 3d 4h"));
        assert_eq!(text(BarItem::Disk("/mnt/gone".into())), None);
        assert_eq!(text(BarItem::Disk("/elsewhere".into())), None);
        assert_eq!(text(BarItem::Time), None);
        // Every field of every figure.
        let own = BarFormats {
            cpu: "{percent}% busy".into(),
            load: "{1m} {5m} {15m}".into(),
            memory: "{used}/{total} ({free} free, {percent}%)".into(),
            disk: "{path}: {free} of {total}, {used} used, {percent}%".into(),
            battery: "{percent}% {state}".into(),
            uptime: "{uptime}".into(),
            ..BarFormats::default()
        };
        let text = |item: BarItem| figure_text(&item, &own, &s);
        assert_eq!(text(BarItem::Cpu).as_deref(), Some("12% busy"));
        assert_eq!(text(BarItem::Load).as_deref(), Some("0.52 1.10 0.07"));
        assert_eq!(
            text(BarItem::Memory).as_deref(),
            Some("12 GiB/16 GiB (4.0 GiB free, 75%)")
        );
        assert_eq!(
            text(BarItem::Disk("/".into())).as_deref(),
            Some("/: 125 GiB of 500 GiB, 375 GiB used, 75%")
        );
        assert_eq!(text(BarItem::Battery).as_deref(), Some("80% charging"));
        let mut quiet = s.clone();
        quiet.battery = Some(Battery {
            percent: 50,
            state: BatteryState::Unknown,
        });
        assert_eq!(
            figure_text(&BarItem::Battery, &own, &quiet).as_deref(),
            Some("50%"),
            "an unknown state leaves no trailing space"
        );
        assert_eq!(uptime_text(4 * 3600 + 120), "4h");
        assert_eq!(uptime_text(35 * 60), "35m");
        assert_eq!(bytes_text(512), "512 B");
        assert_eq!(bytes_text(3 * 1024 + 400), "3.4 KiB");
        assert_eq!(bytes_text(1024 * 1024), "1.0 MiB");
        assert_eq!(bytes_text(u64::MAX), "16 EiB");

        // A figure that is none, a sample still to come, an older daemon
        // and Windows (no load average): a dash.
        let items = vec![
            BarItem::Cpu,
            BarItem::Load,
            BarItem::Memory,
            BarItem::Disk("/".into()),
            BarItem::Battery,
            BarItem::Uptime,
        ];
        let spec = BarSpec {
            left: items.clone(),
            center: vec![],
            right: vec![],
            ..BarSpec::default()
        };
        let windows = Sample {
            load: None,
            ..full_sample()
        };
        let line = render(
            &spec,
            &BarInput {
                figures: BarFigures::Sample(windows),
                ..BarInput::default()
            },
            200,
            &chars,
        );
        assert_eq!(
            texts(&line.left),
            [
                "cpu 12%",
                "\u{2013}",
                "mem 75%",
                "/ 125 GiB",
                "bat 80%",
                "up 3d 4h"
            ]
        );
        for figures in [
            BarFigures::Waiting,
            BarFigures::OlderDaemon,
            BarFigures::Sample(Sample::default()),
        ] {
            let older = figures == BarFigures::OlderDaemon;
            let line = render(
                &spec,
                &BarInput {
                    figures,
                    ..BarInput::default()
                },
                200,
                &chars,
            );
            assert_eq!(line.left.len(), items.len());
            for seg in &line.left {
                assert_eq!(seg.text, NO_FIGURE);
                assert_eq!(
                    seg.tooltip.as_deref(),
                    older.then_some(OLDER_DAEMON_TOOLTIP)
                );
            }
        }

        // A command: its line, a dash before the first, a click target.
        let spec = BarSpec {
            left: vec![BarItem::Cmd("w".into()), BarItem::Cmd("v".into())],
            center: vec![],
            right: vec![],
            ..BarSpec::default()
        };
        let mut input = BarInput::default();
        input
            .commands
            .insert("w".into(), "sunny\u{1b}[31m 4\u{b0}C".into());
        let line = render(&spec, &input, 80, &chars);
        assert_eq!(texts(&line.left), ["sunny[31m 4\u{b0}C", "\u{2013}"]);
        assert_eq!(line.left[0].hit, BarHit::Command("w".into()));
    }

    /// Broken, this shows the line wider than its width at some width, a
    /// mark or the prefix dropped, segments overlapping, or a segment left
    /// as a lone "…".
    #[test]
    fn fitting_at_every_width_keeps_marks_and_prefix() {
        let spec = BarSpec {
            left: vec![
                BarItem::Session,
                BarItem::Host,
                BarItem::Folder,
                BarItem::Time,
            ],
            center: vec![BarItem::Tabs],
            right: vec![
                BarItem::Mode,
                BarItem::Cpu,
                BarItem::Text("on call".into()),
                BarItem::Marks,
                BarItem::Prefix,
            ],
            ..BarSpec::default()
        };
        let mut input = client_input();
        input.folder = Some("/home/someone/projects/a-rather-long-folder".into());
        input.mode = Some("SEARCH".into());
        input.figures = BarFigures::Sample(full_sample());
        input.marks = BarMarks {
            viewport: true,
            shared: Some("[shared rw: 2]".into()),
            control: None,
            read_only: true,
            connection: Some(ConnectionState::Connecting),
            ..BarMarks::default()
        };
        input.prefix = Some("^B".into());
        for measure in [&chars as Measure<'_>, &cells] {
            for width in 0..=160u32 {
                let line = render(&spec, &input, width, measure);
                let mut end = 0u32;
                for seg in line.segments() {
                    assert!(
                        seg.x >= end || seg.width == 0,
                        "{width}: overlap at {seg:?}"
                    );
                    assert!(seg.x + seg.width <= width, "{width}: {seg:?}");
                    assert_eq!(
                        seg.width,
                        if seg.text.is_empty() {
                            0
                        } else {
                            measure(&seg.text)
                        }
                    );
                    if !matches!(seg.item, BarItem::Marks | BarItem::Prefix) {
                        assert_ne!(seg.text, "\u{2026}", "{width}");
                        assert!(!seg.text.is_empty(), "{width}");
                    }
                    end = end.max(seg.x + seg.width);
                }
                let marks = line.segments().filter(|s| s.item == BarItem::Marks).count();
                assert_eq!(marks, 4, "{width}: viewport, shared, read-only, connecting");
                assert_eq!(
                    line.segments()
                        .filter(|s| s.item == BarItem::Prefix)
                        .count(),
                    1,
                    "{width}"
                );
            }
            // With room enough, everything whole.
            let line = render(&spec, &input, 400, measure);
            assert!(line.segments().all(|s| !s.text.contains('\u{2026}')));
        }
    }

    /// Broken, this shows segments dropped in the wrong order (a higher
    /// priority before a lower one, the left group before the right, the
    /// selected tab before another), or a cut that is not the strip's
    /// middle cut with its whole text as the tooltip.
    #[test]
    fn drop_order() {
        let spec = BarSpec {
            left: vec![],
            center: vec![],
            right: vec![
                BarItem::Cpu,
                BarItem::Time,
                BarItem::Text("note".into()),
                BarItem::Prefix,
            ],
            ..BarSpec::default()
        };
        let input = BarInput {
            figures: BarFigures::Sample(full_sample()),
            prefix: Some("^B".into()),
            now_ms: at(2026, 12, 5, 15, 7, 0),
            zone: Some(Arc::new(Zone::utc())),
            ..BarInput::default()
        };
        let right = |w: u32| render(&spec, &input, w, &chars).right;
        // "cpu 12%" "15:07" "note" "^B": 7 + 5 + 4 + 2 and 3 separators.
        assert_eq!(texts(&right(21)), ["cpu 12%", "15:07", "note", "^B"]);
        let r = right(20);
        assert_eq!(texts(&r), ["cpu 12%", "15:07", "n\u{2026}e", "^B"]);
        assert_eq!(r[2].tooltip.as_deref(), Some("note"));
        assert_eq!(texts(&right(18)), ["cpu 12%", "15:07", "^B"]);
        let r = right(15);
        assert_eq!(texts(&r), ["cp\u{2026}12%", "15:07", "^B"]);
        assert_eq!(texts(&right(8)), ["15:07", "^B"]);
        assert_eq!(texts(&right(4)), ["^B"]);
        assert_eq!(texts(&right(1)), ["\u{2026}"]);
        assert_eq!(texts(&right(0)), [""]);
        assert_eq!(right(0)[0].item, BarItem::Prefix);

        // The right group is kept first: the session gives way to the time
        // although its own priority is higher.
        let spec = BarSpec {
            left: vec![BarItem::Session],
            center: vec![],
            right: vec![BarItem::Time],
            ..BarSpec::default()
        };
        let input = BarInput {
            session: "work".into(),
            ..input
        };
        let line = render(&spec, &input, 10, &chars);
        assert_eq!(texts(&line.left), ["work"]);
        assert_eq!(texts(&line.right), ["15:07"]);
        // The strip's cut keeps more of the end.
        let line = render(&spec, &input, 8, &chars);
        assert_eq!(texts(&line.left), ["\u{2026}k"]);
        assert_eq!(line.left[0].tooltip.as_deref(), Some("work"));
        let line = render(&spec, &input, 6, &chars);
        assert!(line.left.is_empty());
        assert_eq!(texts(&line.right), ["15:07"]);

        // Tabs: the others go before the selected one, the later first.
        let spec = BarSpec {
            left: vec![],
            center: vec![BarItem::Tabs],
            right: vec![],
            ..BarSpec::default()
        };
        let tab = |t: &str, active: bool| BarTab {
            title: t.into(),
            active,
            ..BarTab::default()
        };
        let input = BarInput {
            tabs: vec![tab("aaaa", false), tab("bbbb", true), tab("cccc", false)],
            ..BarInput::default()
        };
        // "1:aaaa 2:bbbb 3:cccc" is 20.
        assert_eq!(texts(&render(&spec, &input, 20, &chars).center).len(), 3);
        assert_eq!(
            texts(&render(&spec, &input, 13, &chars).center),
            ["1:aaaa", "2:bbbb"]
        );
        assert_eq!(texts(&render(&spec, &input, 6, &chars).center), ["2:bbbb"]);
    }

    /// Broken, this shows a wide character counted as one cell (the line
    /// then overflows the terminal), or a cut in the middle of the
    /// measure's unit.
    #[test]
    fn wide_characters() {
        assert_eq!(cell_width("ab"), 2);
        assert_eq!(cell_width("日本"), 4);
        let spec = BarSpec {
            left: vec![BarItem::Session],
            center: vec![BarItem::Tabs],
            right: vec![BarItem::Prefix],
            ..BarSpec::default()
        };
        let input = BarInput {
            session: "仕事".into(),
            tabs: vec![BarTab {
                title: "日本語のタイトル".into(),
                active: true,
                ..BarTab::default()
            }],
            prefix: Some("^B".into()),
            ..BarInput::default()
        };
        let full = render(&spec, &input, 80, &cells);
        assert_eq!(full.left[0].width, 4);
        assert_eq!(full.center[0].width, 2 + 16);
        for width in 0..=40 {
            let line = render(&spec, &input, width, &cells);
            for seg in line.segments() {
                assert!(seg.x + seg.width <= width, "{width}: {seg:?}");
                assert_eq!(seg.width, cell_width(&seg.text));
            }
        }
        // 4 (仕事) + 1 + tab + 1 + 2 (^B) in 15 cells: the tab is cut to
        // at most 7 cells, wide characters whole.
        let line = render(&spec, &input, 15, &cells);
        let tab = &line.center[0];
        assert_eq!(tab.text, "1:\u{2026}トル");
        assert_eq!(tab.width, 7);
        assert_eq!(tab.tooltip.as_deref(), Some("1:日本語のタイトル"));
    }

    /// Broken, this shows a click on a segment doing the wrong thing, a
    /// click between segments doing anything, or the centre group not
    /// centred when it has room.
    #[test]
    fn hits_tooltips_and_the_centre() {
        let spec = BarSpec {
            left: vec![BarItem::Session],
            center: vec![BarItem::Tabs],
            right: vec![BarItem::Plugins, BarItem::Cmd("w".into())],
            ..BarSpec::default()
        };
        let mut input = client_input();
        input.session_tooltip = Some("Session work".into());
        input.plugins = vec![
            BarPlugin {
                plugin: "com.example.a".into(),
                item: "x".into(),
                text: "A".into(),
                clickable: true,
                ..BarPlugin::default()
            },
            BarPlugin {
                plugin: "com.example.b".into(),
                item: "y".into(),
                text: "B".into(),
                tooltip: Some("bee".into()),
                ..BarPlugin::default()
            },
        ];
        input.commands.insert("w".into(), "rain".into());
        let line = render(&spec, &input, 60, &chars);
        assert_eq!(line.hit(0), BarHit::Session);
        assert_eq!(line.tooltip(0), Some("Session work"));
        assert_eq!(line.hit(4), BarHit::Nothing, "the gap after the session");
        let t0 = &line.center[0];
        let t1 = &line.center[1];
        assert_eq!(line.hit(t0.x), BarHit::Tab(0));
        assert_eq!(line.hit(t1.x + t1.width - 1), BarHit::Tab(1));
        // "1:vim Z 2:logs]2;x!#" is 20 wide: centred on 60.
        assert_eq!(t0.x, 20);
        let a = line.right.iter().find(|s| s.text == "A").unwrap();
        assert_eq!(
            line.hit(a.x),
            BarHit::Plugin {
                plugin: "com.example.a".into(),
                item: "x".into()
            }
        );
        let b = line.right.iter().find(|s| s.text == "B").unwrap();
        assert_eq!(line.hit(b.x), BarHit::Nothing, "no action, no click");
        assert_eq!(line.tooltip(b.x), Some("bee"));
        let w = line.right.last().unwrap();
        assert_eq!(w.text, "rain");
        assert_eq!(w.x + w.width, 60);
        assert_eq!(line.hit(w.x), BarHit::Command("w".into()));
        // One plugin by its id.
        let spec = BarSpec {
            right: vec![BarItem::Plugin("com.example.b".into())],
            ..spec
        };
        let line = render(&spec, &input, 60, &chars);
        assert_eq!(texts(&line.right), ["B"]);
        // A long left group pushes the centre right instead of covering it.
        let mut long = input.clone();
        long.session = "a-very-long-session-name".into();
        let line = render(&spec, &long, 60, &chars);
        assert!(line.center[0].x > line.left[0].x + line.left[0].width);
    }

    /// Broken, this shows the bar waking later than the next minute for a
    /// clock without seconds (the clock would lag), later than the next
    /// second for one with seconds, or more often than its interval
    /// without a clock.
    #[test]
    fn next_wake_at_boundaries() {
        let mut spec = BarSpec {
            left: vec![BarItem::Time],
            ..BarSpec::default()
        };
        let minute = at(2026, 12, 5, 14, 7, 0);
        assert_eq!(
            next_wake(&spec, minute + 59_500),
            Duration::from_millis(500)
        );
        assert_eq!(next_wake(&spec, minute + 10_000), Duration::from_secs(2));
        assert_eq!(next_wake(&spec, minute), Duration::from_secs(2));
        spec.formats.time = "%H:%M:%S".into();
        assert_eq!(next_wake(&spec, minute + 250), Duration::from_millis(750));
        // "%%S" is a "%" and an "S", not seconds.
        spec.formats.time = "%H:%M %%S".into();
        spec.interval = Duration::from_secs(60);
        assert_eq!(
            next_wake(&spec, minute + 250),
            Duration::from_millis(59_750)
        );
        // The date alone wakes at the minute too (midnight is one).
        let spec = BarSpec {
            left: vec![BarItem::Date],
            interval: Duration::from_secs(60),
            ..BarSpec::default()
        };
        assert_eq!(next_wake(&spec, minute + 1), Duration::from_millis(59_999));
        // No clock: the interval.
        let spec = BarSpec::default();
        assert_eq!(next_wake(&spec, minute + 59_500), Duration::from_secs(2));
    }

    fn command(name: &str, on: CommandPlace) -> BarCommand {
        BarCommand {
            name: name.into(),
            argv: if on == CommandPlace::Here {
                vec!["date".into()]
            } else {
                Vec::new()
            },
            command: None,
            shell: false,
            interval: units::Duration::from_secs(10),
            timeout: units::Duration::from_secs(2),
            on,
        }
    }

    /// Broken, this shows the drawer told to sample with no figure in the
    /// lists, a figure or disk asked for twice or missed, more than four
    /// disks, or a command sent to the session's computer that runs here.
    #[test]
    fn what_to_sample_names_exactly_what_the_lists_show() {
        let needs = what_to_sample(&BarSpec::default());
        assert!(needs.is_empty());
        assert_eq!(needs.stats_bits(), 0);
        let spec = BarSpec {
            left: vec![
                BarItem::Cpu,
                BarItem::Disk("/".into()),
                BarItem::Cmd("here".into()),
            ],
            center: vec![BarItem::Disk("/".into()), BarItem::Disk("/home".into())],
            right: vec![
                BarItem::Battery,
                BarItem::Cmd("there".into()),
                BarItem::Cmd("here".into()),
                BarItem::Cmd("missing".into()),
            ],
            commands: vec![
                command("here", CommandPlace::Here),
                command("there", CommandPlace::Session),
            ],
            ..BarSpec::default()
        };
        let needs = what_to_sample(&spec);
        assert!(!needs.is_empty());
        assert_eq!(
            needs.what,
            What {
                cpu: true,
                battery: true,
                ..What::NONE
            }
        );
        assert_eq!(needs.disks, ["/", "/home"]);
        assert_eq!(
            needs.disk_paths(),
            [PathBuf::from("/"), PathBuf::from("/home")]
        );
        assert_eq!(needs.stats_bits(), STATS_CPU | STATS_DISK | STATS_BATTERY);
        let names: Vec<&str> = needs.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["here", "there"]);
        assert_eq!(needs.session_commands(), ["there"]);
        let local: Vec<&str> = needs.local_commands().map(|c| c.name.as_str()).collect();
        assert_eq!(local, ["here"]);
        // Five disks: four asked for.
        let spec = BarSpec {
            left: (0..5).map(|i| BarItem::Disk(format!("/d{i}"))).collect(),
            ..BarSpec::default()
        };
        assert_eq!(what_to_sample(&spec).disks.len(), MAX_DISKS);
        // Only static items: nothing.
        let spec = BarSpec {
            left: vec![BarItem::Time, BarItem::Text("x".into()), BarItem::Folder],
            ..BarSpec::default()
        };
        assert!(what_to_sample(&spec).is_empty());
    }

    fn member(who: RosterWho, label: &str, role: Role, me: bool) -> RosterMember {
        RosterMember {
            client: 1,
            me,
            who,
            label: label.into(),
            role,
            focused: None,
            typing: false,
        }
    }

    /// Broken, this shows the sharing mark in a form other than the
    /// terminal client's (one name, a count, `rw`, the guest's two forms),
    /// or another party's name reaching the bar with escape or
    /// direction-changing characters.
    #[test]
    fn the_sharing_mark_is_the_terminal_clients() {
        let me = member(RosterWho::Owner, "alex", Role::ReadWrite, true);
        let dana = member(RosterWho::Account, "dana", Role::ReadOnly, false);
        let sam = member(RosterWho::Account, "sam", Role::ReadWrite, false);
        let rw = Role::ReadWrite;
        assert_eq!(shared_text(&[], None, rw), None);
        assert_eq!(
            shared_text(&[me.clone(), dana.clone()], None, rw).as_deref(),
            Some("[shared: dana]")
        );
        assert_eq!(
            shared_text(&[me.clone(), dana, sam], None, rw).as_deref(),
            Some("[shared rw: 2]")
        );
        assert_eq!(
            shared_text(&[], Some("alex"), Role::ReadOnly).as_deref(),
            Some("[alex: watching]")
        );
        let evil = member(
            RosterWho::Account,
            "da\u{1b}]0;x\u{7}na\u{202e}",
            Role::ReadOnly,
            false,
        );
        let t = shared_text(&[me, evil], None, rw).unwrap();
        assert!(!t.chars().any(char::is_control), "{t:?}");
        assert!(!t.contains('\u{202e}'), "{t:?}");
        assert_eq!(control_text(&[]), None);
        assert_eq!(clip("a\u{202e}b\u{2066}c", 10), "abc");
        let long = clip(&"x".repeat(100), MAX_TAB_TITLE_CHARS);
        assert_eq!(long.chars().count(), MAX_TAB_TITLE_CHARS);
        assert!(long.ends_with('\u{2026}'));
    }

    /// The input of the window's row with icons: a plugin item with an
    /// icon and a short text, one with an icon alone, one without, and
    /// both marks.
    fn icon_input(icons: bool) -> BarInput {
        BarInput {
            icons,
            icon_side: 2,
            icon_gap: 1,
            marks: BarMarks {
                shared: Some("[shared rw: 2]".into()),
                shared_count: Some((2, true)),
                control: Some("[control: 1]".into()),
                control_count: Some((1, false)),
                ..BarMarks::default()
            },
            plugins: vec![
                BarPlugin {
                    plugin: "a".into(),
                    item: "x".into(),
                    text: "Audit on".into(),
                    icon: Some(StatusIcon::Shield),
                    short: Some("on".into()),
                    ..BarPlugin::default()
                },
                BarPlugin {
                    plugin: "b".into(),
                    item: "y".into(),
                    text: "3 agents".into(),
                    icon: Some(StatusIcon::Robot),
                    ..BarPlugin::default()
                },
                BarPlugin {
                    plugin: "c".into(),
                    item: "z".into(),
                    text: "main".into(),
                    ..BarPlugin::default()
                },
            ],
            ..BarInput::default()
        }
    }

    /// Broken, the row would show icons where the person chose words (or
    /// in the terminal client), lose the words an icon stands for, or
    /// measure an icon as nothing.
    #[test]
    fn the_rows_icons_follow_the_setting() {
        let spec = BarSpec {
            left: vec![BarItem::Plugins],
            right: vec![BarItem::Marks],
            ..BarSpec::default()
        };
        let line = render(&spec, &icon_input(true), 200, &chars);
        let shown: Vec<(Option<ChromeIcon>, &str, u32)> = line
            .left
            .iter()
            .chain(&line.right)
            .map(|s| (s.icon.map(|i| i.icon), s.text.as_str(), s.width))
            .collect();
        assert_eq!(
            shown,
            [
                (Some(ChromeIcon::Shield), "on", 2 + 1 + 2),
                (Some(ChromeIcon::Robot), "", 2),
                (None, "main", 4),
                (Some(ChromeIcon::People), "2 \u{b7} can type", 2 + 1 + 12),
                (Some(ChromeIcon::Plug), "1", 2 + 1 + 1),
            ]
        );
        // The words that left are the tooltips; a warning where one can
        // type.
        assert_eq!(line.left[0].tooltip.as_deref(), Some("Audit on"));
        assert_eq!(line.left[1].tooltip.as_deref(), Some("3 agents"));
        assert_eq!(line.right[0].tooltip.as_deref(), Some("[shared rw: 2]"));
        assert_eq!(line.right[0].tone, Tone::Warning);
        assert_eq!(line.right[1].tone, Tone::Accent);
        assert_eq!(
            line.left[1].icon.and_then(|i| i.over).map(|o| o.0),
            Some(ChromeIcon::RobotEyes)
        );
        // Words: exactly the line of before, no icon anywhere.
        let words = render(&spec, &icon_input(false), 200, &chars);
        assert!(words.segments().all(|s| s.icon.is_none()));
        assert_eq!(texts(&words.left), ["Audit on", "3 agents", "main"]);
        assert_eq!(texts(&words.right), ["[shared rw: 2]", "[control: 1]"]);
        // A row too short for a mark's words: its icon goes last, never
        // looping.
        let tight = render(&spec, &icon_input(true), 3, &chars);
        assert!(tight.segments().map(|s| s.width).sum::<u32>() <= 3);
    }
}
