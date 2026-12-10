//! Views: a tab of a terminal window that the host draws with its terminal
//! renderer from what a plugin answers (`docs/specs/plugins.md` 22).
//!
//! This module is the part of a view tab that needs no window and no
//! plugin: the data the host asks for and gets back, the limits it cuts
//! every answer to, the replay that turns stored output into bytes that
//! are safe to feed to a display terminal, the window of loaded timeline
//! blocks and the navigation state of one tab. The window connects it to a
//! display pane; the plugin host connects it to a plugin.
//!
//! - The data ([`Hit`], [`Block`], [`Page`], …) mirrors the interface's
//!   records, independent of the interface bindings and of the plugin RPC.
//! - [`clamp_hits`], [`clamp_page`] and [`clamp_details`] cut an answer to
//!   the interface's limits and clean every string; a plugin's answer is
//!   untrusted. [`ViewCuts::note`] says what was cut.
//! - [`replay`] parses stored output in a terminal of its own with nothing
//!   connected and keeps only text and colours ([`replay::replay_output`]);
//!   it also writes the host's own headers and prompt marks around blocks.
//! - [`page::PageWindow`] holds the blocks of one timeline and says when to
//!   ask for more and how the display pane changes.
//! - [`nav::ViewNav`] is one tab's navigation: Search, Timeline, Details,
//!   Back, and its keys.
//!
//! Everything here is plain and `Send`: parsing megabytes of output is
//! meant to run off the UI thread, and no function here starts a thread.

use std::collections::HashSet;

pub mod nav;
pub mod page;
pub mod replay;
#[cfg(test)]
mod tests;

use crate::plugin_ui::{is_hidden_format, sanitize_line};
pub use crate::plugins::Tone;

/// The limits every answer is cut to (the interface's documentation, plus
/// our choices where it is silent).
pub mod limits {
    /// Hits a search page keeps.
    pub const HITS: usize = 500;
    /// Bytes of a source, block or hit id (at least 1).
    pub const ID_BYTES: usize = 256;
    /// Bytes of an action id (at least 1).
    pub const ACTION_ID_BYTES: usize = 64;
    /// Characters of a hit's title.
    pub const HIT_TITLE: usize = 256;
    /// Characters of a hit's or a block's detail.
    pub const DETAIL: usize = 256;
    /// Characters of a hit's excerpt.
    pub const EXCERPT: usize = 512;
    /// Badges of a hit or a block.
    pub const BADGES: usize = 4;
    /// Characters of a badge.
    pub const BADGE: usize = 16;
    /// Bytes of the `next` token of a search page.
    pub const NEXT_BYTES: usize = 1024;
    /// Characters of a page's note.
    pub const NOTE: usize = 256;
    /// Blocks a timeline page keeps.
    pub const BLOCKS: usize = 200;
    /// Bytes of all bodies of a page together.
    pub const PAGE_BODY_BYTES: usize = 4 << 20;
    /// Bytes of one body's stored output, head and tail together.
    pub const OUTPUT_BYTES: usize = 1 << 20;
    /// Lines of a body of plain lines.
    pub const LINES: usize = 20_000;
    /// Characters of a line of such a body.
    pub const LINE_CHARS: usize = 2_000;
    /// Characters of a block's command.
    pub const COMMAND: usize = 4_096;
    /// Characters of a timeline's title.
    pub const PAGE_TITLE: usize = 128;
    /// Characters of a "missing" body's reason.
    pub const MISSING: usize = 256;
    /// The narrowest width stored output is replayed at.
    pub const COLS_MIN: u16 = 20;
    /// The widest width stored output is replayed at.
    pub const COLS_MAX: u16 = 500;
    /// The width used when a plugin gives 0 (unknown).
    pub const COLS_UNKNOWN: u16 = 80;
    /// Characters of a details title.
    pub const DETAILS_TITLE: usize = 128;
    /// Fields of a details answer.
    pub const FIELDS: usize = 32;
    /// Characters of a field's label.
    pub const FIELD_LABEL: usize = 64;
    /// Characters of a text field's value.
    pub const FIELD_TEXT: usize = 1_024;
    /// Actions of a details answer.
    pub const ACTIONS: usize = 8;
    /// Characters of an action's label.
    pub const ACTION_LABEL: usize = 32;
    /// Characters of an error sentence from a plugin.
    pub const ERROR: usize = 256;
    /// Characters of a search query the tab sends.
    pub const QUERY: usize = 256;

    /// `cols` as the replay uses it: 0 (unknown) is 80, the rest is
    /// clamped to 20..=500.
    #[must_use]
    pub fn cols(cols: u16) -> u16 {
        if cols == 0 {
            COLS_UNKNOWN
        } else {
            cols.clamp(COLS_MIN, COLS_MAX)
        }
    }
}

/// One search hit, or one source when the query is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hit {
    /// Opaque id of one pane's history.
    pub source: String,
    /// The block of the source, when the hit is one.
    pub block: Option<String>,
    /// The command line or the source's name.
    pub title: String,
    /// Where (session, window, pane, host).
    pub detail: Option<String>,
    /// The matching output line.
    pub excerpt: Option<String>,
    /// Short marks shown after the title.
    pub badges: Vec<String>,
    /// How the hit is marked.
    pub tone: Tone,
    /// When, in ms since 1970.
    pub at: Option<u64>,
}

/// One page of hits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hits {
    /// The hits.
    pub hits: Vec<Hit>,
    /// Given back as `next` for the following page; `None`: no more.
    pub next: Option<String>,
    /// Shown under the list.
    pub note: Option<String>,
    /// More will come: the plugin invalidates the view.
    pub pending: bool,
    /// The hit selected when this page is first shown (API 1.6
    /// `views2-guest.selected-at-first`, asked for first pages only): an
    /// index into `hits`. `None`: the first hit. The hits above it stay on
    /// the page and are reached with Up. An index past the last hit names
    /// a hit that is still to come (a page whose results are appended
    /// when a source has loaded): the first hit is selected until then.
    pub selected: Option<usize>,
}

/// What the view tab a window shows holds, read from the model the window
/// draws it from and from its display pane's rows
/// (`TerminalWindow::view_facts`). Only tests read it: the macOS shell's
/// testing module, and the Windows shell's report, which is written only
/// while its test variable is set. Nothing in it is new: each field is
/// what the tab already shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewFacts {
    /// The plugin of the view.
    pub plugin: String,
    /// The view's id in its plugin.
    pub view: String,
    /// The breadcrumb over the content ("Search › …").
    pub breadcrumb: String,
    /// The query, while the tab shows a search.
    pub query: Option<String>,
    /// The hits of the search shown: (source, block, title), in order.
    pub hits: Vec<(String, Option<String>, String)>,
    /// The index in [`hits`](Self::hits) of the selected hit.
    pub selected_hit: Option<usize>,
    /// The title of the timeline shown, while one is.
    pub page_title: Option<String>,
    /// The selected block of the timeline shown.
    pub selected_block: Option<String>,
    /// The display pane's rows, oldest first, without trailing blanks.
    pub rows: Vec<String>,
}

/// The part of a cut output kept after the cut.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputTail {
    /// Bytes not kept between the head and this tail.
    pub skipped: u64,
    /// The tail, with the colour state at the cut already in front.
    pub bytes: Vec<u8>,
}

/// Stored output of one command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// As the program wrote it (the head when `tail` is given).
    pub bytes: Vec<u8>,
    /// The pane's width then.
    pub cols: u16,
    /// Bytes not kept before these.
    pub cut_before: u64,
    /// The rest after a cut in the middle.
    pub tail: Option<OutputTail>,
}

/// What a block shows under its command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Stored output, replayed at its width.
    Output(Output),
    /// Plain lines.
    Lines(Vec<String>),
    /// Why there is no output.
    Missing(String),
}

/// One command of a timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Unique in its source.
    pub id: String,
    /// The command line.
    pub command: String,
    /// Folder, host.
    pub detail: Option<String>,
    /// Short marks.
    pub badges: Vec<String>,
    /// How the block is marked.
    pub tone: Tone,
    /// When it started, in ms since 1970.
    pub started: Option<u64>,
    /// When it ended, in ms since 1970.
    pub ended: Option<u64>,
    /// Its exit status.
    pub exit: Option<i32>,
    /// What it shows under the command.
    pub body: Body,
}

/// Which blocks a timeline page holds, from the anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Blocks before the anchor.
    Older,
    /// Blocks after the anchor.
    Newer,
    /// Blocks on both sides of the anchor, the anchor included.
    Around,
}

/// One page of a timeline. Its blocks are oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// The source as people name it.
    pub title: String,
    /// The blocks, oldest first.
    pub blocks: Vec<Block>,
    /// There are older blocks.
    pub older: bool,
    /// There are newer blocks.
    pub newer: bool,
    /// Shown under the page.
    pub note: Option<String>,
    /// More will come: the plugin invalidates the view.
    pub pending: bool,
}

/// The value of one details field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValue {
    /// Plain text.
    Text(String),
    /// A time in ms since 1970, shown in local time.
    Time(u64),
    /// A duration in ms.
    DurationMs(u64),
    /// An exit status.
    Exit(i32),
}

/// The details of one block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockDetails {
    /// The title.
    pub title: String,
    /// Label and value.
    pub fields: Vec<(String, FieldValue)>,
    /// Id and label.
    pub actions: Vec<(String, String)>,
}

/// Where a view starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewStart {
    /// In search with this query (may be empty).
    Search(String),
    /// In a source's timeline, at a block when given.
    Timeline(String, Option<String>),
}

/// A call the host makes to the plugin for one view (the view's id is the
/// caller's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewRequest {
    /// Search; an empty query asks for the sources.
    Search {
        /// The query.
        query: String,
        /// The `next` of the previous page.
        next: Option<String>,
        /// The most hits wanted.
        max: u32,
    },
    /// A page of a source's timeline.
    Timeline {
        /// The source.
        source: String,
        /// The block the page is counted from; `None`: the newest.
        anchor: Option<String>,
        /// Which side of the anchor.
        direction: Direction,
        /// The most blocks wanted.
        max: u32,
    },
    /// One block's details.
    Details {
        /// The source.
        source: String,
        /// The block.
        block: String,
    },
    /// A details action was chosen.
    Action {
        /// The source.
        source: String,
        /// The block.
        block: String,
        /// The action's id.
        action: String,
    },
    /// The view's last tab closed.
    Closed,
}

/// The plugin's answer to a [`ViewRequest`]; an error is the plugin's own
/// sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewAnswer {
    /// To [`ViewRequest::Search`].
    Hits(Result<Hits, String>),
    /// To [`ViewRequest::Timeline`].
    Page(Result<Page, String>),
    /// To [`ViewRequest::Details`].
    Details(Result<BlockDetails, String>),
    /// To [`ViewRequest::Action`].
    Done(Result<(), String>),
}

/// What the clamps cut from an answer, said under the view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewCuts {
    /// Hits beyond the limit.
    pub results: usize,
    /// Blocks beyond the limit, and blocks with a repeated id.
    pub commands: usize,
    /// Hits, blocks and actions dropped for an id that cannot be used.
    pub unreadable: usize,
    /// Outputs cut to the body limit.
    pub outputs_cut: usize,
    /// Bodies not shown because the page's bodies were over its limit.
    pub outputs_hidden: usize,
    /// Lines of plain-line bodies not shown.
    pub lines: usize,
    /// Lines cut to the line limit.
    pub long_lines: usize,
    /// Details fields beyond the limit.
    pub fields: usize,
    /// Details actions beyond the limit.
    pub actions: usize,
}

impl ViewCuts {
    /// One plain sentence, or `None` when nothing was cut.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        let counted = [
            (self.results, "results not shown"),
            (self.commands, "commands not shown"),
            (self.unreadable, "entries that could not be read not shown"),
            (self.outputs_cut, "outputs were cut"),
            (self.outputs_hidden, "outputs not shown"),
            (self.lines, "lines not shown"),
            (self.long_lines, "long lines were cut"),
            (self.fields, "fields not shown"),
            (self.actions, "actions not shown"),
        ];
        let parts: Vec<String> = counted
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        (!parts.is_empty()).then(|| {
            format!(
                "Shortened by {}: {}.",
                crabitty_brand::PRODUCT_NAME,
                parts.join(", ")
            )
        })
    }
}

/// Whether `c` is dropped from plugin text: control characters and the
/// invisible format characters that reorder or hide text.
pub(crate) fn dropped(c: char) -> bool {
    c.is_control() || is_hidden_format(c)
}

/// An id is used byte for byte (the plugin compares it): 1 to `max` bytes
/// without a control character, or it is not usable.
fn usable_id(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

/// A command line for showing: control and hidden format characters
/// dropped, line breaks and tabs one space each, other spaces kept,
/// trimmed, at most `max` characters with `…` as the last one when cut.
/// Reads a bounded prefix of `s`.
pub(crate) fn clean_command(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0usize;
    let mut cut = false;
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
        if dropped(c) || (count == 0 && c == ' ') {
            continue;
        }
        if count == max {
            cut = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    let end = out.trim_end().len();
    out.truncate(end);
    if cut && max > 0 {
        if out.chars().count() >= max {
            out.pop();
        }
        out.push(crate::plugin_ui::ELLIPSIS);
    }
    out
}

/// One line of plain output for showing: control and hidden format
/// characters dropped, tabs expanded to the next multiple of 8 columns,
/// at most `max` characters with `…` as the last one when cut. Returns
/// the line and whether it was cut.
pub(crate) fn clean_output_line(s: &str, max: usize) -> (String, bool) {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut col = 0usize;
    let budget = max.saturating_mul(4).max(256);
    for (seen, c) in s.chars().enumerate() {
        if seen >= budget {
            return (cut_line(out, max), true);
        }
        if c == '\t' {
            let to = (col / 8 + 1) * 8;
            if to > max {
                return (cut_line(out, max), true);
            }
            while col < to {
                out.push(' ');
                col += 1;
            }
            continue;
        }
        if dropped(c) {
            continue;
        }
        if col == max {
            return (cut_line(out, max), true);
        }
        out.push(c);
        col += 1;
    }
    (out, false)
}

fn cut_line(mut out: String, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if out.chars().count() >= max {
        out.pop();
    }
    out.push(crate::plugin_ui::ELLIPSIS);
    out
}

fn opt_line(s: Option<String>, max: usize) -> Option<String> {
    s.map(|s| sanitize_line(&s, max)).filter(|s| !s.is_empty())
}

fn badges(list: &[String]) -> Vec<String> {
    list.iter()
        .take(limits::BADGES)
        .map(|b| sanitize_line(b, limits::BADGE))
        .filter(|b| !b.is_empty())
        .collect()
}

/// A search page cut to the limits: hits with an unusable source or block
/// id dropped and counted, at most [`limits::HITS`] hits, every string
/// cleaned and cut, a `next` token over [`limits::NEXT_BYTES`] or with a
/// control character dropped (no further page).
#[must_use]
pub fn clamp_hits(h: Hits) -> (Hits, ViewCuts) {
    let mut cuts = ViewCuts::default();
    let total = h.hits.len();
    let mut hits = Vec::with_capacity(total.min(limits::HITS));
    let mut examined = 0usize;
    // The selected hit keeps being the one the plugin named when hits
    // before it are dropped; one dropped or cut itself selects none. An
    // index past the page's last hit names a hit that has not come yet
    // (results of a source still loading are appended later): it is kept
    // as the place after the last hit of this page.
    let mut selected = None;
    let to_come = h.selected.is_some_and(|i| i >= total);
    for hit in h.hits.into_iter().take(2 * limits::HITS) {
        examined += 1;
        let named = h.selected == Some(examined - 1);
        if !usable_id(&hit.source, limits::ID_BYTES)
            || hit
                .block
                .as_deref()
                .is_some_and(|b| !usable_id(b, limits::ID_BYTES))
        {
            cuts.unreadable += 1;
            continue;
        }
        if hits.len() == limits::HITS {
            cuts.results += 1;
            continue;
        }
        let Hit {
            source,
            block,
            title,
            detail,
            excerpt,
            badges: marks,
            tone,
            at,
        } = hit;
        if named {
            selected = Some(hits.len());
        }
        hits.push(Hit {
            source,
            block,
            title: sanitize_line(&title, limits::HIT_TITLE),
            detail: opt_line(detail, limits::DETAIL),
            excerpt: opt_line(excerpt, limits::EXCERPT),
            badges: badges(&marks),
            tone,
            at,
        });
    }
    cuts.results += total - examined;
    let next = h.next.filter(|n| usable_id(n, limits::NEXT_BYTES));
    if to_come && cuts.results == 0 {
        selected = Some(hits.len());
    }
    (
        Hits {
            hits,
            next,
            note: opt_line(h.note, limits::NOTE),
            pending: h.pending,
            selected,
        },
        cuts,
    )
}

/// The host's sentence in place of a body when a page's bodies were over
/// [`limits::PAGE_BODY_BYTES`].
pub const PAGE_TOO_LARGE: &str = "Output not shown: this page held too much output.";

/// `o` cut to [`limits::OUTPUT_BYTES`] for head and tail together, `cols`
/// read with [`limits::cols`]. A tail keeps its end (at most half the
/// budget when the head is large); the head is cut at its end; what is
/// cut is added to the tail's `skipped`. A head over the budget without a
/// tail gets an empty tail. Returns whether anything was cut.
fn clamp_output(mut o: Output) -> (Output, bool) {
    const M: usize = limits::OUTPUT_BYTES;
    o.cols = limits::cols(o.cols);
    let h = o.bytes.len();
    let t = o.tail.as_ref().map_or(0, |t| t.bytes.len());
    if h.saturating_add(t) <= M {
        return (o, false);
    }
    match o.tail.as_mut() {
        Some(tail) => {
            let t_keep = t.min((M / 2).max(M.saturating_sub(h)));
            let h_keep = M - t_keep;
            let t_drop = t - t_keep;
            tail.bytes.drain(..t_drop);
            let h_drop = h - h_keep;
            o.bytes.truncate(h_keep);
            tail.skipped = tail
                .skipped
                .saturating_add(t_drop as u64)
                .saturating_add(h_drop as u64);
        }
        None => {
            o.bytes.truncate(M);
            o.tail = Some(OutputTail {
                skipped: (h - M) as u64,
                bytes: Vec::new(),
            });
        }
    }
    (o, true)
}

/// A body cut to its limits within `budget` bytes left of its page.
/// Returns the body and the bytes it counts against the page.
fn clamp_body(body: Body, budget: usize, cuts: &mut ViewCuts) -> (Body, usize) {
    match body {
        Body::Output(o) => {
            let (o, cut) = clamp_output(o);
            let size = o.bytes.len() + o.tail.as_ref().map_or(0, |t| t.bytes.len());
            if size > budget {
                cuts.outputs_hidden += 1;
                return (Body::Missing(PAGE_TOO_LARGE.to_owned()), 0);
            }
            if cut {
                cuts.outputs_cut += 1;
            }
            (Body::Output(o), size)
        }
        Body::Lines(lines) => {
            let total = lines.len();
            let mut out = Vec::with_capacity(total.min(limits::LINES));
            let mut size = 0usize;
            for l in lines.into_iter().take(limits::LINES) {
                let (line, cut) = clean_output_line(&l, limits::LINE_CHARS);
                if size + line.len() + 1 > budget {
                    break;
                }
                size += line.len() + 1;
                if cut {
                    cuts.long_lines += 1;
                }
                out.push(line);
            }
            cuts.lines += total - out.len();
            (Body::Lines(out), size)
        }
        Body::Missing(why) => (Body::Missing(sanitize_line(&why, limits::MISSING)), 0),
    }
}

/// A timeline page cut to the limits: blocks with an unusable or repeated
/// id dropped and counted, at most [`limits::BLOCKS`] blocks (for
/// [`Direction::Older`] the newest ones, else the oldest ones), every
/// string cleaned and cut, each body cut to its limits, and bodies past
/// [`limits::PAGE_BODY_BYTES`] replaced by [`PAGE_TOO_LARGE`] (counted
/// from the newest block for `Older`, else from the oldest).
#[must_use]
pub fn clamp_page(page: Page, direction: Direction) -> (Page, ViewCuts) {
    let mut cuts = ViewCuts::default();
    let total = page.blocks.len();
    let from_newest = direction == Direction::Older;
    let mut blocks: Vec<Block> = page.blocks;
    if from_newest {
        blocks.reverse();
    }
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(total.min(limits::BLOCKS));
    let mut budget = limits::PAGE_BODY_BYTES;
    let mut examined = 0usize;
    for b in blocks.into_iter().take(2 * limits::BLOCKS) {
        examined += 1;
        if !usable_id(&b.id, limits::ID_BYTES) {
            cuts.unreadable += 1;
            continue;
        }
        if kept.len() == limits::BLOCKS || !seen.insert(b.id.clone()) {
            cuts.commands += 1;
            continue;
        }
        let (body, size) = clamp_body(b.body, budget, &mut cuts);
        budget -= size;
        kept.push(Block {
            id: b.id,
            command: clean_command(&b.command, limits::COMMAND),
            detail: opt_line(b.detail, limits::DETAIL),
            badges: badges(&b.badges),
            tone: b.tone,
            started: b.started,
            ended: b.ended,
            exit: b.exit,
            body,
        });
    }
    cuts.commands += total - examined;
    if from_newest {
        kept.reverse();
    }
    (
        Page {
            title: sanitize_line(&page.title, limits::PAGE_TITLE),
            blocks: kept,
            older: page.older,
            newer: page.newer,
            note: opt_line(page.note, limits::NOTE),
            pending: page.pending,
        },
        cuts,
    )
}

/// A details answer cut to the limits: at most [`limits::FIELDS`] fields
/// and [`limits::ACTIONS`] actions, actions with an unusable id dropped
/// and counted, every string cleaned and cut.
#[must_use]
pub fn clamp_details(d: BlockDetails) -> (BlockDetails, ViewCuts) {
    let mut cuts = ViewCuts {
        fields: d.fields.len().saturating_sub(limits::FIELDS),
        ..ViewCuts::default()
    };
    let fields = d
        .fields
        .into_iter()
        .take(limits::FIELDS)
        .map(|(label, value)| {
            let value = match value {
                FieldValue::Text(t) => FieldValue::Text(sanitize_line(&t, limits::FIELD_TEXT)),
                other => other,
            };
            (sanitize_line(&label, limits::FIELD_LABEL), value)
        })
        .collect();
    let mut actions = Vec::new();
    for (i, (id, label)) in d.actions.into_iter().enumerate() {
        if i >= 2 * limits::ACTIONS {
            cuts.actions += 1;
            continue;
        }
        if !usable_id(&id, limits::ACTION_ID_BYTES) {
            cuts.unreadable += 1;
            continue;
        }
        if actions.len() == limits::ACTIONS {
            cuts.actions += 1;
            continue;
        }
        let mut label = sanitize_line(&label, limits::ACTION_LABEL);
        if label.is_empty() {
            label = "?".to_owned();
        }
        actions.push((id, label));
    }
    (
        BlockDetails {
            title: sanitize_line(&d.title, limits::DETAILS_TITLE),
            fields,
            actions,
        },
        cuts,
    )
}

/// A plugin's error sentence for showing: one clean line of at most
/// [`limits::ERROR`] characters ("No reason was given." when empty). The
/// caller puts the plugin's name in front.
#[must_use]
pub fn clamp_error(s: &str) -> String {
    let s = sanitize_line(s, limits::ERROR);
    if s.is_empty() {
        "No reason was given.".to_owned()
    } else {
        s
    }
}

/// Fuzz bodies (`crates/core/fuzz`), also replayed on stable by
/// `tests/fuzz_replay.rs`.
pub mod fuzz {
    use super::{Output, OutputTail, replay};

    /// Any bytes as stored output: the first two bytes are the width, the
    /// third says whether there is a tail, the next two where the head
    /// ends; the rest is the output. Never panics, and the replay holds
    /// only text, SGR, CR and LF; framed as a block it holds only those and
    /// the host's prompt marks.
    pub fn view_replay(data: &[u8]) {
        if data.len() < 5 {
            return;
        }
        let cols = u16::from_le_bytes([data[0], data[1]]);
        let has_tail = data[2] & 1 == 1;
        let split = usize::from(u16::from_le_bytes([data[3], data[4]]));
        let rest = &data[5..];
        let split = split.min(rest.len());
        let (head, tail) = rest.split_at(split);
        let out = Output {
            bytes: head.to_vec(),
            cols,
            cut_before: u64::from(data[2] >> 1),
            tail: has_tail.then(|| OutputTail {
                skipped: u64::from(data[0]),
                bytes: tail.to_vec(),
            }),
        };
        let r = replay::replay_output(&out, &replay::ReplayLimits::default());
        assert!(
            replay::only_text_and_sgr(&r.bytes),
            "replay holds more than text and SGR"
        );
    }
}
