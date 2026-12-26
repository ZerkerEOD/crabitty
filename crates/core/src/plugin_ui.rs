//! What the UI does with plugin-supplied content before it reaches a
//! renderer or a native widget (`docs/specs/plugins.md` 6.6, 7.2; work
//! package UI).
//!
//! Everything a plugin shows is attacker-controlled text (spec 2.2). The
//! plugin host already strips and caps it at the WIT boundary; the UI does
//! it again here, once for every platform, so a renderer never sees an
//! unbounded or misleading model whatever bridge produced it:
//!
//! - [`sanitize_line`] and [`sanitize_block`] remove control characters,
//!   bidirectional formatting characters and other invisible format
//!   characters (which could reorder or hide text), and cut strings to a
//!   number of characters, marking the cut with `…`. They stop reading at
//!   the limit, so a hostile gigabyte string costs no more than the limit.
//! - [`clamp_panel`] applies the limits of [`limits`] to a whole
//!   [`PanelModel`] (rows, fields, buttons, ids, every string) and reports
//!   what it cut, so the panel can say so.
//! - [`StatusBoard`] keeps the status segments of a window and coalesces
//!   updates per item (spec 4.6: at most 10 per second per item; the
//!   latest value wins).
//! - [`indicator_label`] is the high-risk capability indicator's text
//!   (spec 7.2), drawn by the core in a place and colours a plugin cannot
//!   reach.
//! - [`attribution`], [`attributed_confirm`] and [`PluginPrompt`] put the
//!   plugin's name and trust badge in host-drawn text on every prompt.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::host::ConfirmRequest;
use crate::layout::WindowId;
use crate::plugins::{
    FieldKind, FormField, PanelContent, PanelModel, PanelRow, PermissionHow, PluginDetail,
    PluginState, PluginSummary, StartWhen, StatusSegment, Tone,
};

/// Size limits the UI enforces (the WIT documentation's limits, plus
/// limits on what a native widget can show without stalling; our choice
/// where the WIT is silent).
pub mod limits {
    /// Panel and dialog titles, characters.
    pub const TITLE: usize = 128;
    /// A text panel's text, bytes (WIT: up to 1 MiB).
    pub const TEXT_BYTES: usize = 1 << 20;
    /// Lines of a text panel (a widget with millions of short lines is as
    /// slow as one with a long one).
    pub const TEXT_LINES: usize = 20_000;
    /// Characters per line of a text panel; the rest of the line is cut
    /// (a single megabyte line stalls text layout on every platform).
    pub const LINE_CHARS: usize = 2_000;
    /// Rows of a list panel (WIT).
    pub const ROWS: usize = 10_000;
    /// A row's title, characters.
    pub const ROW_TITLE: usize = 128;
    /// A row's detail, characters.
    pub const ROW_DETAIL: usize = 256;
    /// A group heading, characters.
    pub const GROUP: usize = 64;
    /// Badges per row (WIT).
    pub const BADGES: usize = 4;
    /// Characters per badge (WIT).
    pub const BADGE: usize = 16;
    /// Row actions and buttons per panel.
    pub const BUTTONS: usize = 8;
    /// A button's label, characters (WIT).
    pub const BUTTON_LABEL: usize = 32;
    /// Ids returned in events, bytes (WIT: 256 for rows, 64 for buttons
    /// and fields; the larger bound is used for all).
    pub const ID_BYTES: usize = 256;
    /// Form fields (WIT).
    pub const FIELDS: usize = 64;
    /// A field's label, characters.
    pub const FIELD_LABEL: usize = 128;
    /// Help and validation text, characters.
    pub const HELP: usize = 512;
    /// A field's value, bytes (multiline fields; one-line fields are cut to
    /// [`VALUE_LINE`]).
    pub const VALUE_BYTES: usize = 64 << 10;
    /// A one-line field's value, characters.
    pub const VALUE_LINE: usize = 4_096;
    /// Choices of a choice field.
    pub const CHOICES: usize = 256;
    /// Status segment text, characters (WIT).
    pub const STATUS_TEXT: usize = 48;
    /// Characters of a status segment's short text (beside its icon).
    pub const STATUS_SHORT: usize = 12;
    /// Status tooltip, characters (WIT).
    pub const TOOLTIP: usize = 256;
    /// Pick prompt items (WIT).
    pub const PICK_ITEMS: usize = 10_000;
    /// Prompt labels and pick titles, characters (WIT).
    pub const PROMPT_LABEL: usize = 128;
    /// Confirm prompt detail, characters.
    pub const CONFIRM_DETAIL: usize = 2_048;
    /// The plugin name in attribution text, characters.
    pub const NAME: usize = 64;
    /// The plugin name in the indicator, characters.
    pub const INDICATOR_NAME: usize = 24;
}

/// The mark put where text was cut.
pub const ELLIPSIS: char = '\u{2026}';

/// Format characters that change how text is ordered or shown without
/// being visible themselves: the bidirectional embeddings, overrides,
/// isolates and marks (Unicode UAX #9), the Arabic letter mark, the word
/// joiner and invisible operators, the byte-order mark, the interlinear
/// annotation characters and the Mongolian vowel separator. Zero-width
/// joiner and non-joiner stay (emoji sequences and scripts need them).
pub fn is_hidden_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// Whether `c` is dropped from plugin text (controls and hidden format
/// characters).
fn dropped(c: char) -> bool {
    c.is_control() || is_hidden_format(c)
}

/// One line of plain text: control and hidden format characters removed
/// (line breaks and tabs become one space each, runs of spaces from them
/// collapse), leading and trailing white space trimmed, at most `max`
/// characters with `…` as the last one when cut. Reads at most a bounded
/// prefix of `s`.
pub fn sanitize_line(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0usize;
    let mut space = false;
    let mut cut = false;
    // A hostile string of nothing but dropped characters is read up to a
    // bound, then given up on.
    let budget = max.saturating_mul(4).max(256);
    for (seen, c) in s.chars().enumerate() {
        if seen >= budget {
            cut = true;
            break;
        }
        let c = if matches!(c, '\n' | '\r' | '\t') {
            ' '
        } else {
            c
        };
        if dropped(c) {
            continue;
        }
        if c == ' ' {
            if space || count == 0 {
                continue;
            }
            space = true;
        } else {
            space = false;
        }
        if count == max {
            cut = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    if cut && max > 0 {
        if out.chars().count() >= max {
            out.pop();
        }
        out.push(ELLIPSIS);
    }
    out
}

/// What [`sanitize_block`] had to cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockCuts {
    /// The text was longer than the byte or line limit.
    pub truncated: bool,
    /// Lines longer than the line limit were cut.
    pub long_lines: usize,
}

/// Several lines of plain text: CR LF and CR become LF, other control and
/// hidden format characters are removed (tabs stay), each line is cut to
/// `line_chars` characters, and the text to `max_bytes` bytes and
/// `max_lines` lines.
pub fn sanitize_block(
    s: &str,
    max_bytes: usize,
    max_lines: usize,
    line_chars: usize,
) -> (String, BlockCuts) {
    let mut out = String::with_capacity(s.len().min(max_bytes));
    let mut cuts = BlockCuts::default();
    let mut lines = 1usize;
    let mut col = 0usize;
    let mut line_cut = false;
    let mut prev_cr = false;
    let budget = max_bytes.saturating_mul(4).max(4096);
    for (seen, c) in s.chars().enumerate() {
        if seen >= budget {
            cuts.truncated = true;
            break;
        }
        let c = match c {
            '\r' => {
                prev_cr = true;
                '\n'
            }
            '\n' if prev_cr => {
                prev_cr = false;
                continue;
            }
            c => {
                prev_cr = false;
                c
            }
        };
        if c == '\n' {
            if lines == max_lines {
                cuts.truncated = true;
                break;
            }
            if out.len() + 1 > max_bytes {
                cuts.truncated = true;
                break;
            }
            out.push('\n');
            lines += 1;
            col = 0;
            line_cut = false;
            continue;
        }
        if c != '\t' && dropped(c) {
            continue;
        }
        if line_cut {
            continue;
        }
        if col == line_chars {
            out.push(ELLIPSIS);
            cuts.long_lines += 1;
            line_cut = true;
            continue;
        }
        if out.len() + c.len_utf8() > max_bytes {
            cuts.truncated = true;
            break;
        }
        out.push(c);
        col += 1;
    }
    (out, cuts)
}

/// An id returned to the plugin in events: kept byte for byte where it can
/// be (the plugin compares it), but without control characters and cut to
/// `max` bytes at a character boundary.
pub fn clamp_id(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_control() {
            continue;
        }
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// What [`clamp_panel`] cut, shown under the panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelCuts {
    /// Rows beyond [`limits::ROWS`] (and rows with a repeated id).
    pub rows_dropped: usize,
    /// Fields beyond [`limits::FIELDS`].
    pub fields_dropped: usize,
    /// Buttons and row actions beyond [`limits::BUTTONS`].
    pub buttons_dropped: usize,
    /// The text panel's text was cut.
    pub text: BlockCuts,
}

impl PanelCuts {
    /// One plain sentence for the panel, or `None` when nothing was cut.
    pub fn note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.rows_dropped > 0 {
            parts.push(format!("{} rows not shown", self.rows_dropped));
        }
        if self.fields_dropped > 0 {
            parts.push(format!("{} fields not shown", self.fields_dropped));
        }
        if self.buttons_dropped > 0 {
            parts.push(format!("{} buttons not shown", self.buttons_dropped));
        }
        if self.text.truncated {
            parts.push("the text was cut".to_owned());
        }
        if self.text.long_lines > 0 {
            parts.push(format!("{} long lines were cut", self.text.long_lines));
        }
        (!parts.is_empty()).then(|| {
            format!(
                "Shortened by {}: {}.",
                crabitty_brand::PRODUCT_NAME,
                parts.join(", ")
            )
        })
    }
}

fn buttons(list: &[(String, String, Tone)], cuts: &mut PanelCuts) -> Vec<(String, String, Tone)> {
    cuts.buttons_dropped += list.len().saturating_sub(limits::BUTTONS);
    list.iter()
        .take(limits::BUTTONS)
        .map(|(id, label, tone)| {
            let mut label = sanitize_line(label, limits::BUTTON_LABEL);
            if label.is_empty() {
                label = "?".into();
            }
            (clamp_id(id, limits::ID_BYTES), label, *tone)
        })
        .collect()
}

fn row(r: &PanelRow) -> PanelRow {
    PanelRow {
        id: clamp_id(&r.id, limits::ID_BYTES),
        title: sanitize_line(&r.title, limits::ROW_TITLE),
        detail: r
            .detail
            .as_deref()
            .map(|d| sanitize_line(d, limits::ROW_DETAIL))
            .filter(|d| !d.is_empty()),
        group: r
            .group
            .as_deref()
            .map(|g| sanitize_line(g, limits::GROUP))
            .filter(|g| !g.is_empty()),
        badges: r
            .badges
            .iter()
            .take(limits::BADGES)
            .map(|b| sanitize_line(b, limits::BADGE))
            .filter(|b| !b.is_empty())
            .collect(),
        tone: r.tone,
    }
}

fn field(f: &FormField) -> FormField {
    let kind = match &f.kind {
        FieldKind::Integer(a, b) => FieldKind::Integer((*a).min(*b), (*a).max(*b)),
        FieldKind::Choice(c) => FieldKind::Choice(
            c.iter()
                .take(limits::CHOICES)
                .map(|(v, l)| {
                    (
                        clamp_id(v, limits::ID_BYTES),
                        sanitize_line(l, limits::FIELD_LABEL),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    };
    let value = match kind {
        FieldKind::Multiline => {
            sanitize_block(
                &f.value,
                limits::VALUE_BYTES,
                limits::TEXT_LINES,
                limits::LINE_CHARS,
            )
            .0
        }
        FieldKind::Integer(min, max) => f
            .value
            .trim()
            .parse::<i64>()
            .map_or(min, |v| v.clamp(min, max))
            .to_string(),
        FieldKind::Toggle => (f.value.trim() == "true").to_string(),
        // One-line text keeps its spaces (a value, not a label).
        _ => {
            let mut v = String::new();
            for c in f.value.chars() {
                if dropped(c) {
                    continue;
                }
                if v.chars().count() >= limits::VALUE_LINE {
                    break;
                }
                v.push(c);
            }
            v
        }
    };
    FormField {
        id: clamp_id(&f.id, limits::ID_BYTES),
        label: sanitize_line(&f.label, limits::FIELD_LABEL),
        help: f
            .help
            .as_deref()
            .map(|h| sanitize_line(h, limits::HELP))
            .filter(|h| !h.is_empty()),
        kind,
        value,
        error: f
            .error
            .as_deref()
            .map(|e| sanitize_line(e, limits::HELP))
            .filter(|e| !e.is_empty()),
    }
}

/// The model a renderer may draw: every string sanitised and cut, lists
/// bounded, row ids unique (the first row with an id wins), integer ranges
/// ordered and values inside them. Never takes longer than the limits
/// allow, whatever the input's size.
pub fn clamp_panel(model: &PanelModel) -> (PanelModel, PanelCuts) {
    let mut cuts = PanelCuts::default();
    let content = match &model.content {
        PanelContent::Text(t) => {
            let (text, c) = sanitize_block(
                t,
                limits::TEXT_BYTES,
                limits::TEXT_LINES,
                limits::LINE_CHARS,
            );
            cuts.text = c;
            PanelContent::Text(text)
        }
        PanelContent::List { rows, row_actions } => {
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::with_capacity(rows.len().min(limits::ROWS));
            // Rows with repeated ids are skipped, but never more than a
            // list's worth of them is looked at.
            for r in rows.iter().take(2 * limits::ROWS) {
                if out.len() == limits::ROWS {
                    break;
                }
                let r = row(r);
                if seen.insert(r.id.clone()) {
                    out.push(r);
                }
            }
            cuts.rows_dropped = rows.len() - out.len();
            PanelContent::List {
                rows: out,
                row_actions: buttons(row_actions, &mut cuts),
            }
        }
        PanelContent::Form(fields) => {
            cuts.fields_dropped = fields.len().saturating_sub(limits::FIELDS);
            PanelContent::Form(fields.iter().take(limits::FIELDS).map(field).collect())
        }
    };
    let buttons = buttons(&model.buttons, &mut cuts);
    (
        PanelModel {
            plugin: model.plugin.clone(),
            panel: clamp_id(&model.panel, limits::ID_BYTES),
            title: sanitize_line(&model.title, limits::TITLE),
            window: model.window,
            content,
            buttons,
        },
        cuts,
    )
}

/// Rows of a list panel that match `query` (case-insensitive substring of
/// the title, detail, group or a badge; empty matches everything), as
/// indices into `rows`, keeping list order.
pub fn filter_rows(rows: &[PanelRow], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    rows.iter()
        .enumerate()
        .filter(|(_, r)| {
            q.is_empty()
                || r.title.to_lowercase().contains(&q)
                || r.detail
                    .as_deref()
                    .is_some_and(|d| d.to_lowercase().contains(&q))
                || r.group
                    .as_deref()
                    .is_some_and(|g| g.to_lowercase().contains(&q))
                || r.badges.iter().any(|b| b.to_lowercase().contains(&q))
        })
        .map(|(i, _)| i)
        .collect()
}

/// Rows grouped for display: rows of one group are shown together under
/// its heading, groups in the order they first appear, rows in list order
/// (WIT `list-row.group`). Returns (heading, row indices).
pub fn group_rows(rows: &[PanelRow], shown: &[usize]) -> Vec<(Option<String>, Vec<usize>)> {
    let mut order: Vec<Option<String>> = Vec::new();
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &i in shown {
        let g = rows[i].group.clone();
        let at = match order.iter().position(|o| *o == g) {
            Some(p) => p,
            None => {
                order.push(g);
                order.len() - 1
            }
        };
        groups.entry(at).or_default().push(i);
    }
    order
        .into_iter()
        .enumerate()
        .map(|(n, g)| (g, groups.remove(&n).unwrap_or_default()))
        .collect()
}

/// The values a form submits: one per field, in field order (the WIT
/// `ui-event::submitted` payload).
pub fn form_values(fields: &[FormField]) -> Vec<(String, String)> {
    fields
        .iter()
        .map(|f| (f.id.clone(), f.value.clone()))
        .collect()
}

// ------------------------------------------------------------- status

/// Shortest time between two shown updates of one status item (spec 4.6:
/// 10 per second per item, coalesced): the floor of every change, the
/// urgent ones included.
pub const STATUS_INTERVAL: Duration = Duration::from_millis(100);

/// How urgent a tone is: normal and accent, then warning, then error.
fn urgency(tone: Tone) -> u8 {
    match tone {
        Tone::Normal | Tone::Accent => 0,
        Tone::Warning => 1,
        Tone::Error => 2,
    }
}

/// How long after the last change shown an item may show `next` in place
/// of `shown` (the settle rule, `crate::calm`): a first appearance and a
/// change towards a more urgent tone after [`STATUS_INTERVAL`], any other
/// change, its going included, after [`crate::calm::SETTLE`].
fn settle_time(shown: Option<&StatusSegment>, next: Option<&StatusSegment>) -> Duration {
    match (shown, next) {
        (None, Some(_)) => STATUS_INTERVAL,
        (Some(a), Some(b)) if urgency(b.tone) > urgency(a.tone) => STATUS_INTERVAL,
        _ => crate::calm::SETTLE,
    }
}

/// The key of a status item: plugin, item id, window.
type StatusKey = (String, String, Option<WindowId>);

#[derive(Clone, Debug)]
struct Slot {
    shown: Option<StatusSegment>,
    /// A newer value waiting for the interval to pass (`Some(None)`: the
    /// item is to be hidden).
    pending: Option<Option<StatusSegment>>,
    last: Option<Instant>,
}

/// A window's status segments, with per-item coalescing and the settle
/// rule: an item's first appearance and a change towards a more urgent
/// tone show at most once per [`STATUS_INTERVAL`], any other change (its
/// going included) at most once per [`crate::calm::SETTLE`] after the last
/// change shown; a newer value replaces a waiting one, and the waiting one
/// is shown when its time has come.
#[derive(Clone, Debug, Default)]
pub struct StatusBoard {
    slots: BTreeMap<StatusKey, Slot>,
    generation: u64,
}

/// A status segment's text as shown: one line, at most
/// [`limits::STATUS_TEXT`] characters.
pub fn sanitize_segment(s: &StatusSegment) -> StatusSegment {
    StatusSegment {
        plugin: s.plugin.clone(),
        item: clamp_id(&s.item, limits::ID_BYTES),
        window: s.window,
        text: sanitize_line(&s.text, limits::STATUS_TEXT),
        tooltip: s
            .tooltip
            .as_deref()
            .map(|t| sanitize_line(t, limits::TOOLTIP))
            .filter(|t| !t.is_empty()),
        action: s.action.clone(),
        tone: s.tone,
        right: s.right,
        priority: s.priority,
        icon: s.icon,
        short: s
            .short
            .as_deref()
            .map(|t| sanitize_line(t, limits::STATUS_SHORT))
            .filter(|t| !t.is_empty()),
    }
}

impl StatusBoard {
    /// An empty board.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bumped whenever what is shown changes.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Takes the current set of segments (all of a bridge's
    /// contributions; items missing from `segments` are hidden). Returns
    /// when [`tick`](Self::tick) must run next, if an update waits.
    pub fn update(&mut self, segments: &[StatusSegment], now: Instant) -> Option<Instant> {
        let mut next: BTreeMap<StatusKey, Option<StatusSegment>> =
            self.slots.keys().map(|k| (k.clone(), None)).collect();
        for s in segments {
            let s = sanitize_segment(s);
            next.insert((s.plugin.clone(), s.item.clone(), s.window), Some(s));
        }
        for (key, value) in next {
            let slot = self.slots.entry(key).or_insert(Slot {
                shown: None,
                pending: None,
                last: None,
            });
            if slot.shown == value {
                slot.pending = None;
                continue;
            }
            // An item that goes stays for the settle time too, so one that
            // comes and goes does not flicker.
            let wait = settle_time(slot.shown.as_ref(), value.as_ref());
            let ready = slot
                .last
                .is_none_or(|t| now.saturating_duration_since(t) >= wait);
            if ready {
                slot.shown = value;
                slot.pending = None;
                slot.last = Some(now);
                self.generation += 1;
            } else {
                slot.pending = Some(value);
            }
        }
        self.cleanup(now);
        self.deadline()
    }

    /// Shows waiting updates whose interval has passed. Returns whether
    /// anything shown changed, and the next deadline.
    pub fn tick(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut changed = false;
        for slot in self.slots.values_mut() {
            let due = slot.pending.as_ref().is_some_and(|next| {
                let wait = settle_time(slot.shown.as_ref(), next.as_ref());
                slot.last
                    .is_none_or(|t| now.saturating_duration_since(t) >= wait)
            });
            if due && let Some(v) = slot.pending.take() {
                slot.shown = v;
                slot.last = Some(now);
                changed = true;
            }
        }
        if changed {
            self.generation += 1;
        }
        self.cleanup(now);
        (changed, self.deadline())
    }

    fn cleanup(&mut self, now: Instant) {
        // Hidden items with nothing waiting are forgotten once the settle
        // time after their last change is over (one that comes back sooner
        // is still coalesced; after it nothing waits any more). An item of
        // a window that closed goes this way too.
        self.slots.retain(|_, s| {
            s.shown.is_some()
                || s.pending.is_some()
                || s.last
                    .is_some_and(|t| now.saturating_duration_since(t) < crate::calm::SETTLE)
        });
    }

    fn deadline(&self) -> Option<Instant> {
        self.slots
            .values()
            .filter_map(|s| {
                let next = s.pending.as_ref()?;
                let wait = settle_time(s.shown.as_ref(), next.as_ref());
                s.last.map(|t| t + wait)
            })
            .min()
    }

    /// The segments shown in `window` (items for every window and items
    /// for this one), ordered by side, then priority (higher first), then
    /// plugin and item id.
    pub fn visible(&self, window: WindowId) -> Vec<StatusSegment> {
        let mut out: Vec<StatusSegment> = self
            .slots
            .values()
            .filter_map(|s| s.shown.clone())
            .filter(|s| {
                s.window.is_none_or(|w| w == window) && (!s.text.is_empty() || s.icon.is_some())
            })
            .collect();
        out.sort_by(|a, b| {
            a.right
                .cmp(&b.right)
                .then(b.priority.cmp(&a.priority))
                .then_with(|| a.plugin.cmp(&b.plugin))
                .then_with(|| a.item.cmp(&b.item))
        });
        out
    }
}

// ---------------------------------------------------------- indicator

/// What a plugin is doing while it uses each high-risk permission, as the
/// end of "Audit Log is ...": short, so the label fits the indicator. The
/// keys are the permission names the plugin host reports; every high-risk
/// permission has a row (a test in the plugin UI crate checks it against
/// the permission list, which this crate cannot see).
pub const ACTIVITY: &[(&str, &str)] = &[
    ("scrollback.read", "reading the screen"),
    ("terminal.commands", "reading commands"),
    ("terminal.record", "recording output"),
    ("terminal.capture", "reading command output"),
    ("terminal.processes", "reading process ids"),
    ("pty.write", "typing in a terminal"),
    ("events.read", "reading events"),
    ("clipboard.read", "reading the clipboard"),
    ("fs.read", "reading files"),
    ("fs.write", "changing files"),
    ("process.spawn", "running programs"),
    ("agent.sock", "using your SSH agent"),
    ("net.connect", "connecting out"),
    ("plugins.capability-log", "reading plugin activity"),
    ("processes.list", "looking at running programs"),
];

/// Said of a permission without a row in [`ACTIVITY`] (or when the host
/// did not say which one).
const ACTIVITY_UNKNOWN: &str = "using a risky permission";

/// The phrase for `permission` (a name such as `terminal.commands`; a
/// scope after `:` is ignored), `None` when it has no row.
pub fn activity_phrase(permission: &str) -> Option<&'static str> {
    let name = permission.split(':').next().unwrap_or_default();
    ACTIVITY
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, phrase)| *phrase)
}

fn activity(p: &PluginSummary) -> &'static str {
    p.high_risk_capability
        .as_deref()
        .and_then(activity_phrase)
        .unwrap_or(ACTIVITY_UNKNOWN)
}

/// A plugin's name as the indicator shows it: sanitised, short, its id
/// when the name is empty.
fn indicator_name(p: &PluginSummary) -> String {
    let name = sanitize_line(&p.name, limits::INDICATOR_NAME);
    if name.is_empty() {
        sanitize_line(&p.id, limits::INDICATOR_NAME)
    } else {
        name
    }
}

fn lit(plugins: &[PluginSummary]) -> Vec<&PluginSummary> {
    plugins.iter().filter(|p| p.high_risk_active).collect()
}

/// The high-risk indicator's label (spec 7.2): what the one plugin using a
/// high-risk permission is doing ("Audit Log is reading commands"), or
/// how many are; `None` when none is. A disabled plugin still lights it
/// while its flag is set (the host clears the flag; the core never hides
/// an indicator early).
pub fn indicator_label(plugins: &[PluginSummary]) -> Option<String> {
    match lit(plugins).as_slice() {
        [] => None,
        [one] => Some(format!("{} is {}", indicator_name(one), activity(one))),
        many => {
            let first = activity(many[0]);
            Some(if many.iter().all(|p| activity(p) == first) {
                format!("{} plugins are {first}", many.len())
            } else {
                format!("{} plugins use risky permissions", many.len())
            })
        }
    }
}

/// Plugins named one by one in the indicator's tooltip; the rest are
/// counted.
const TOOLTIP_NAMES: usize = 4;

/// The indicator's tooltip: one sentence naming each plugin and what it is
/// doing ("Audit Log is reading commands and Hosts is typing in a
/// terminal."); `None` when the indicator is off.
pub fn indicator_tooltip(plugins: &[PluginSummary]) -> Option<String> {
    let lit = lit(plugins);
    if lit.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = lit
        .iter()
        .take(TOOLTIP_NAMES)
        .map(|p| format!("{} is {}", indicator_name(p), activity(p)))
        .collect();
    let rest = lit.len().saturating_sub(TOOLTIP_NAMES);
    match rest {
        0 => {}
        1 => parts.push("one more plugin is using a risky permission".into()),
        n => parts.push(format!("{n} more plugins are using risky permissions")),
    }
    let last = parts.pop().unwrap_or_default();
    let mut s = parts.join(", ");
    if !s.is_empty() {
        s.push_str(" and ");
    }
    s.push_str(&last);
    s.push('.');
    Some(s)
}

// -------------------------------------------------------- attribution

/// How a plugin is named on every prompt, panel and dialog it causes: its
/// name (or id) and a caption saying how far it is trusted. A plugin that
/// is untrusted (or unknown) is `untrusted`: its caption is drawn in the
/// warning tone, and every UI element it causes carries the caption
/// (spec 6.6: "every UI element of an untrusted plugin carries its badge").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribution {
    /// The plugin's name, sanitised (its id when it has no name).
    pub name: String,
    /// "Bundled plugin", "Trusted plugin", "Signed plugin, publisher not
    /// verified", "Unsigned plugin" or "Unknown plugin".
    pub caption: &'static str,
    /// Draw the caption as a warning.
    pub untrusted: bool,
}

impl Attribution {
    /// The one-line form, `"{name} ({caption in lower case})"`.
    pub fn line(&self) -> String {
        format!("{} ({})", self.name, self.caption.to_lowercase())
    }
}

/// The caption of a trust label (`TrustLevel::label` of the plugin API:
/// `bundled`, `trusted`, `signed (not endorsed)`, `unsigned`). A label
/// that does not agree with the untrusted flag, or that is not one of
/// these, reads "Unknown plugin" and is treated as untrusted.
fn trust_caption(summary: Option<&PluginSummary>) -> (&'static str, bool) {
    const UNKNOWN: (&str, bool) = ("Unknown plugin", true);
    let Some(s) = summary else {
        return UNKNOWN;
    };
    match (s.trust, s.untrusted) {
        ("bundled", false) => ("Bundled plugin", false),
        ("trusted", false) => ("Trusted plugin", false),
        ("signed (not endorsed)", true) => ("Signed plugin, publisher not verified", true),
        ("unsigned", true) => ("Unsigned plugin", true),
        _ => UNKNOWN,
    }
}

/// The plugin's name and trust caption, separately (panels draw the name
/// as a heading and the caption beneath it).
pub fn attribution_parts(summary: Option<&PluginSummary>, plugin: &str) -> Attribution {
    let name = summary
        .map(|s| sanitize_line(&s.name, limits::NAME))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| sanitize_line(plugin, limits::NAME));
    let (caption, untrusted) = trust_caption(summary);
    Attribution {
        name,
        caption,
        untrusted,
    }
}

/// [`attribution_parts`] on one line, for places with room for one:
/// `"Hosts (unsigned plugin)"`.
pub fn attribution(summary: Option<&PluginSummary>, plugin: &str) -> String {
    attribution_parts(summary, plugin).line()
}

/// A panel window's title: the panel's title alone when it is the
/// plugin's name or starts with it (ignoring case), otherwise
/// `"{title} · {name}"`; the name alone for an untitled panel. Both are
/// sanitised already.
pub fn panel_window_title(title: &str, name: &str) -> String {
    if title.is_empty() {
        return name.to_owned();
    }
    if name.is_empty() || title.to_lowercase().starts_with(&name.to_lowercase()) {
        return title.to_owned();
    }
    format!("{title} \u{b7} {name}")
}

/// A plugin's yes/no question as the shell asks it (`Host::confirm`): the
/// heading is host text naming the plugin, the plugin's own title and
/// detail follow in the body, and the accept label cannot impersonate the
/// cancel button.
pub fn attributed_confirm(who: &str, request: &ConfirmRequest) -> ConfirmRequest {
    let title = sanitize_line(&request.title, limits::TITLE);
    let (detail, _) = sanitize_block(&request.detail, limits::CONFIRM_DETAIL * 4, 64, 512);
    let detail: String = detail.chars().take(limits::CONFIRM_DETAIL).collect();
    let mut accept = sanitize_line(&request.accept, limits::BUTTON_LABEL);
    let lower = accept.to_lowercase();
    if accept.is_empty() || lower == "cancel" || lower == "no" || lower == "deny" {
        accept = "OK".into();
    }
    ConfirmRequest {
        title: format!("{who} asks"),
        detail: if detail.is_empty() {
            title
        } else {
            format!("{title}\n\n{detail}")
        },
        accept,
        destructive: request.destructive,
    }
}

/// One pick prompt item, sanitised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickItem {
    /// Returned to the plugin.
    pub id: String,
    /// Title.
    pub title: String,
    /// Shown dimmed after the title.
    pub detail: Option<String>,
    /// Matched, not shown.
    pub keywords: String,
}

/// What a plugin prompt asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// One line of text in the palette's prompt line.
    Text {
        /// Label.
        label: String,
        /// Initial text.
        initial: String,
        /// Not echoed.
        secret: bool,
    },
    /// One of these items in the palette's list.
    Pick(Vec<PickItem>),
}

/// A plugin prompt in the palette (spec 6.6: text and pick prompts use the
/// palette's prompt line and list), with the host-drawn attribution line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginPrompt {
    /// Plugin id (the answer goes to it).
    pub plugin: String,
    /// Prompt id.
    pub prompt: u64,
    /// [`attribution`] of the plugin.
    pub who: String,
    /// What is asked.
    pub kind: PromptKind,
}

impl PluginPrompt {
    /// A text prompt, sanitised.
    pub fn text(
        plugin: &str,
        prompt: u64,
        who: String,
        label: &str,
        initial: &str,
        secret: bool,
    ) -> Self {
        // A secret prompt starts empty: a plugin cannot pre-fill a
        // password field the user cannot read back.
        let mut init = String::new();
        if !secret {
            crate::palette::push_capped(
                &mut init,
                &sanitize_line(initial, crate::palette::MAX_PALETTE_QUERY),
                crate::palette::MAX_PALETTE_QUERY,
            );
        }
        Self {
            plugin: plugin.to_owned(),
            prompt,
            who,
            kind: PromptKind::Text {
                label: sanitize_line(label, limits::PROMPT_LABEL),
                initial: init,
                secret,
            },
        }
    }

    /// A pick prompt from (id, title, detail, keywords), sanitised and
    /// bounded.
    pub fn pick(
        plugin: &str,
        prompt: u64,
        who: String,
        items: &[(String, String, Option<String>, String)],
    ) -> Self {
        let items = items
            .iter()
            .take(limits::PICK_ITEMS)
            .map(|(id, title, detail, keywords)| PickItem {
                id: clamp_id(id, limits::ID_BYTES),
                title: sanitize_line(title, limits::PROMPT_LABEL),
                detail: detail
                    .as_deref()
                    .map(|d| sanitize_line(d, limits::PROMPT_LABEL))
                    .filter(|d| !d.is_empty()),
                keywords: sanitize_line(keywords, limits::PROMPT_LABEL * 2),
            })
            .collect();
        Self {
            plugin: plugin.to_owned(),
            prompt,
            who,
            kind: PromptKind::Pick(items),
        }
    }
}

/// A plugin's state as the plugin page shows it.
pub fn state_text(state: &PluginState) -> String {
    match state {
        PluginState::Idle => "Installed, not running".into(),
        PluginState::Activating => "Starting".into(),
        PluginState::Active => "Running".into(),
        PluginState::Disabled => "Disabled".into(),
        PluginState::Failed(why) => format!("Stopped: {}", sanitize_line(why, limits::HELP)),
        PluginState::Unavailable(why) => {
            format!("Unavailable: {}", sanitize_line(why, limits::HELP))
        }
    }
}

/// What [`activity_text`] says of a plugin that runs only in the
/// session daemon and not in the window.
pub const RUNS_IN_SERVICE: &str = "Runs in the session daemon";

/// What a plugin is doing, in one line beside its switch on the plugins
/// page (`summary` and `detail` of the same plugin). Plugin-supplied
/// reasons are sanitised and cut.
pub fn activity_text(summary: &PluginSummary, detail: &PluginDetail) -> String {
    match &summary.state {
        PluginState::Disabled => "Off".into(),
        PluginState::Unavailable(_) if detail.daemon && !detail.gui => RUNS_IN_SERVICE.into(),
        PluginState::Unavailable(why) => {
            let why = if why.starts_with("needs plugin API") {
                format!("needs a newer version of {}", crabitty_brand::PRODUCT_NAME)
            } else {
                sanitize_line(why, limits::HELP)
            };
            format!("Cannot start: {why}")
        }
        PluginState::Failed(why) => format!("Stopped: {}", sanitize_line(why, limits::HELP)),
        PluginState::Activating => "Starting\u{2026}".into(),
        PluginState::Active => "Running".into(),
        PluginState::Idle if detail.startup_pending => "Starts in a moment".into(),
        PluginState::Idle if detail.ran_this_session => {
            "Not running now; starts again when needed".into()
        }
        PluginState::Idle => {
            let mut triggers: Vec<String> = Vec::new();
            for s in &detail.starts {
                let t = trigger_text(s);
                if !triggers.contains(&t) {
                    triggers.push(t);
                }
            }
            match triggers.split_last() {
                None => "Not running now".into(),
                Some((last, [])) => format!("Starts when needed: {last}"),
                Some((last, rest)) => {
                    format!("Starts when needed: {} or {last}", rest.join(", "))
                }
            }
        }
    }
}

/// One thing that starts a plugin, as the end of "Starts when needed: …".
fn trigger_text(when: &StartWhen) -> String {
    match when {
        StartWhen::Command => "when you use one of its commands".into(),
        StartWhen::View => "when you open one of its windows".into(),
        StartWhen::Uri(scheme) => format!("when you open a {}: link", sanitize_line(scheme, 32)),
        StartWhen::Event(kind) => match kind.as_str() {
            "commands" => "when a command runs".into(),
            "panes" => "when a pane opens or closes".into(),
            "bell" => "when a terminal rings its bell".into(),
            _ => "when something it listens for happens".into(),
        },
        StartWhen::BusEvent => "when something it listens for happens".into(),
        StartWhen::NotifyKind => "when a notification is sent through it".into(),
        StartWhen::Hook => "when a program it works with calls it".into(),
        StartWhen::Channel => "when another part of it connects".into(),
        StartWhen::Session => "when a session starts or is attached".into(),
    }
}

/// A second, quiet line for a plugin that runs in the window and in the
/// session daemon.
pub fn background_line(detail: &PluginDetail) -> Option<String> {
    (detail.gui && detail.daemon)
        .then(|| "Also runs in the session daemon, for your sessions.".into())
}

/// Where a plugin comes from, after its version on the plugins page
/// ("Version 0.1.0 · Comes with …"). A trust label it does not know reads
/// as not signed.
pub fn trust_text(summary: &PluginSummary) -> String {
    match summary.trust {
        "bundled" => format!("Comes with {}", crabitty_brand::PRODUCT_NAME),
        "trusted" => "From a trusted publisher".into(),
        t if t.starts_with("signed") => "Signed by a publisher you have not trusted".into(),
        _ => "Not signed".into(),
    }
}

/// How a plugin came to hold a permission, under the permission's
/// sentence on the plugins page.
pub fn permission_caption(how: &PermissionHow) -> String {
    match how {
        PermissionHow::Bundled => format!("Comes with {}", crabitty_brand::PRODUCT_NAME),
        PermissionHow::Declared => "Allowed by its declaration".into(),
        PermissionHow::Stored { .. } => "Allowed when installed".into(),
        PermissionHow::AsksFirst => "Asks the first time".into(),
        PermissionHow::AllowedThisSession => "Allowed this session".into(),
        PermissionHow::RefusedThisSession => "Refused this session".into(),
    }
}

#[cfg(test)]
#[path = "plugin_ui_tests.rs"]
mod tests;
