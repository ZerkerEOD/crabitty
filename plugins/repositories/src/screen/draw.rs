//! Drawing: the two head lines, the list with its columns, the rules, the
//! foot line, and where the other parts go. Colours follow one rule: the
//! terminal's own default colours, its colours 1 to 6 always beside a sign
//! or a word, inverse for the selection, faint for what is secondary.

use crabitty_tui::CellRect;
use crabitty_tui::canvas::Canvas;
use crabitty_tui::encode::{OuterStyle, attr};

use super::app::{App, Hit, LEAST, Message, Page};
use super::rows::{self, Row};
use super::text::{
    BLUE, BOLD, CHOSEN, CYAN, FAINT, GREEN, Line, MAGENTA, PLAIN, RED, Span, YELLOW, age, count,
    cut_middle, hue, moment, plus, span, width,
};
use super::view_state::Sort;
use super::{activity, detail, lists};
use crate::model::{HeadFact, Node, NodeKind, ReadState, RepoFacts, SourceState, Totals};

/// Least width with the detail at the side.
const SIDE_FROM: u16 = 110;
/// Least height with the detail below.
const BELOW_FROM: u16 = 30;
/// Cells the name never falls below.
const LEAST_NAME: u16 = 24;

/// What a press does where.
pub type Hits = Vec<(CellRect, Hit)>;

/// A rectangle.
#[must_use]
pub const fn rect(x: u16, y: u16, cols: u16, rows: u16) -> CellRect {
    CellRect { x, y, cols, rows }
}

/// Where things are on the repositories page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Areas {
    /// The column headings.
    pub heads: CellRect,
    /// The rows.
    pub rows: CellRect,
    /// The detail side, when there is room and it is wanted.
    pub detail: Option<CellRect>,
    /// It is below the list, not beside it.
    pub below: bool,
    /// Everything between the head and the foot.
    pub body: CellRect,
}

impl Areas {
    /// For a screen of `size`; `detail`: the detail side is wanted.
    #[must_use]
    pub fn of(size: (u16, u16), detail: bool) -> Self {
        let (cols, rows) = size;
        let body = rect(0, 3, cols, rows.saturating_sub(5));
        let mut list = body;
        let mut side = None;
        let mut below = false;
        if detail && cols >= SIDE_FROM {
            let w = (cols / 25 * 9).clamp(38, 64);
            list.cols = cols - w - 1;
            side = Some(rect(list.cols + 1, body.y, w, body.rows));
        } else if detail && rows >= BELOW_FROM {
            let h = body.rows * 2 / 5;
            list.rows = body.rows - h - 1;
            side = Some(rect(0, list.y + list.rows + 1, cols, h));
            below = true;
        }
        Self {
            heads: rect(list.x, list.y, list.cols, 1),
            rows: rect(list.x, list.y + 1, list.cols, list.rows.saturating_sub(1)),
            detail: side,
            below,
            body,
        }
    }
}

/// Draws pieces from `x` up to `end`; what does not fit is cut with `…`.
pub fn put(c: &mut Canvas, x: u16, y: u16, end: u16, spans: &[Span]) -> u16 {
    let total: u16 = spans.iter().map(|s| width(&s.text)).sum();
    let room = end.saturating_sub(x);
    let fits = total <= room;
    let stop = if fits { end } else { end.saturating_sub(1) };
    let mut at = x;
    let mut last = PLAIN;
    for s in spans {
        let after = c.text(at, y, stop, &s.text, s.style);
        let whole = after == at + width(&s.text);
        at = after;
        last = s.style;
        if !whole {
            break;
        }
    }
    if !fits && room > 0 {
        at = c.text(at, y, end, "\u{2026}", last);
    }
    at
}

/// Draws pieces so that they end at `end`; nothing when they do not fit
/// after `from`.
fn put_right(c: &mut Canvas, from: u16, y: u16, end: u16, spans: &[Span]) {
    let total: u16 = spans.iter().map(|s| width(&s.text)).sum();
    if from + total <= end {
        put(c, end - total, y, end, spans);
    }
}

/// A line across, in box-drawing characters.
fn rule(c: &mut Canvas, y: u16, cols: u16) {
    c.text(0, y, cols, &"\u{2500}".repeat(usize::from(cols)), FAINT);
}

/// Draws the screen; returns what a press does where.
pub fn screen(app: &mut App, c: &mut Canvas) -> Hits {
    let (cols, rows) = app.size;
    let mut hits = Hits::new();
    c.resize(cols, rows);
    c.clear();
    if app.too_small() {
        too_small(c, cols, rows);
        return hits;
    }
    if app.settings.folders.is_empty() && app.overlay.is_some() {
        // The first run: nothing but the question.
        put(c, 1, 0, cols, &[span("Repositories", BOLD)]);
        rule(c, 2, cols);
        rule(c, rows - 2, cols);
        message(c, rows - 1, cols, app.message.as_ref());
        lists::draw(app, c, &mut hits);
        return hits;
    }
    head(app, c, &mut hits);
    rule(c, 2, cols);
    rule(c, rows - 2, cols);
    match app.page {
        Page::Repositories if app.detail_page => {
            let body = Areas::of(app.size, false).body;
            detail::draw(app, c, body, &mut hits);
        }
        Page::Repositories => repositories(app, c, &mut hits),
        Page::Activity => activity::draw(app, c, &mut hits),
    }
    foot(app, c);
    if app.overlay.is_some() {
        // Only the list over the page answers to a press.
        hits.clear();
        lists::draw(app, c, &mut hits);
    }
    hits
}

fn too_small(c: &mut Canvas, cols: u16, rows: u16) {
    let text = format!(
        "Repositories needs {} columns and {} rows. This pane has {cols} by {rows}. \
         Make it larger, or press q to leave.",
        LEAST.0, LEAST.1
    );
    let lines = super::text::wrap(&text, cols);
    let top = rows.saturating_sub(lines.len() as u16) / 2;
    for (i, l) in lines.iter().enumerate() {
        let x = cols.saturating_sub(width(l)) / 2;
        c.text(x, top + i as u16, cols, l, PLAIN);
    }
}

// -------------------------------------------------------------------- head

fn head(app: &App, c: &mut Canvas, hits: &mut Hits) {
    let cols = app.size.0;
    let mut x = 1;
    for (page, name) in [
        (Page::Repositories, "Repositories"),
        (Page::Activity, "Activity"),
    ] {
        let style = if app.page == page { BOLD } else { FAINT };
        let end = c.text(x, 0, cols, name, style);
        hits.push((rect(x, 0, end - x, 1), Hit::Page(page)));
        x = end + 3;
    }
    totals(app, c, x, cols - 1);
    second_line(app, c, cols);
}

fn scope(app: &App) -> Option<&Node> {
    app.activity_scope()
}

fn totals(app: &App, c: &mut Canvas, from: u16, end: u16) {
    let node = scope(app);
    let t: Totals = node.map_or(app.snap.totals, |n| n.totals);
    // The number beside each says how early it gives way when it is narrow.
    let mut parts: Vec<(u8, Span)> = Vec::new();
    if let Some(n) = node {
        parts.push((6, span(cut_middle(&n.name, 28), BOLD)));
    }
    parts.push((
        5,
        span(count(t.repositories, "repository", "repositories"), PLAIN),
    ));
    for (first_out, n, one, many, color) in [
        (1, t.with_changes, "with changes", "with changes", YELLOW),
        (3, t.not_pushed, "not pushed", "not pushed", CYAN),
        (4, t.behind, "behind", "behind", MAGENTA),
        (2, t.working, "agent working", "agents working", GREEN),
        (
            0,
            t.waiting,
            "agent waiting for you",
            "agents waiting for you",
            YELLOW,
        ),
    ] {
        if n > 0 {
            parts.push((first_out, span(count(n, one, many), hue(color))));
        }
    }
    loop {
        let mut spans = Vec::new();
        for (_, s) in &parts {
            if !spans.is_empty() {
                spans.push(span(" \u{b7} ", FAINT));
            }
            spans.push(s.clone());
        }
        let total: u16 = spans.iter().map(|s| width(&s.text)).sum();
        if from + total <= end {
            put_right(c, from, 0, end, &spans);
            return;
        }
        let Some(i) = (0..parts.len()).max_by_key(|i| parts[*i].0) else {
            return;
        };
        parts.remove(i);
    }
}

/// How another plugin stands, when it is not simply there.
fn source(name: &str, s: &SourceState) -> Option<Span> {
    match s {
        SourceState::On => None,
        SourceState::Waiting => Some(span(format!("{name}: asking"), FAINT)),
        SourceState::Off => Some(span(format!("{name}: off"), FAINT)),
        SourceState::NotReachable(_) => Some(span(format!("{name}: not reachable"), hue(RED))),
    }
}

fn second_line(app: &App, c: &mut Canvas, cols: u16) {
    let s = &app.snap;
    let mut right: Vec<Span> = Vec::new();
    let mut add = |x: Span| {
        if !right.is_empty() {
            right.push(span(" \u{b7} ", FAINT));
        }
        right.push(x);
    };
    if !s.git_found {
        add(span("git was not found", hue(RED)));
    }
    if let Some(x) = source("agents", &s.agents) {
        add(x);
    }
    if let Some(x) = source("history", &s.history) {
        add(x);
    }
    if s.reading {
        add(span("reading\u{2026}", FAINT));
    } else if let Some(at) = s.read_at_ms {
        add(span(
            format!("read {}", moment(&app.zone, app.now_ms, at)),
            FAINT,
        ));
    }
    add(span(
        if app.settings.fetch {
            "fetch on"
        } else {
            "fetch off"
        },
        FAINT,
    ));
    let mut left: Vec<Span> = Vec::new();
    let mut only: Vec<&str> = Vec::new();
    let f = &app.filter;
    for (on, word) in [
        (f.changes, "with changes"),
        (f.not_pushed, "not pushed"),
        (f.agents, "with agents"),
    ] {
        if on {
            only.push(word);
        }
    }
    if let Some(edit) = &app.find {
        left.push(span("Find: ", BOLD));
        left.push(span(edit.shown(), PLAIN));
        let at = 1 + left.iter().map(|s| width(&s.text)).sum::<u16>();
        c.set_cursor((at < cols).then_some((at, 1)));
    } else if !f.find.is_empty() {
        left.push(span("Find: ", BOLD));
        left.push(span(f.find.clone(), PLAIN));
        left.push(span(" (Escape clears)", FAINT));
    }
    if !only.is_empty() {
        if !left.is_empty() {
            left.push(span(" \u{b7} ", FAINT));
        }
        left.push(span("Only: ", BOLD));
        left.push(span(only.join(", "), PLAIN));
    }
    if left.is_empty()
        && let Some(n) = app.current()
    {
        let mut at = n;
        for _ in 0..64 {
            match at.parent.and_then(|p| rows::get(s, p)) {
                Some(up) => at = up,
                None => break,
            }
        }
        left.push(span(app.shown_path(&at.path), PLAIN));
    }
    let total: u16 = right.iter().map(|s| width(&s.text)).sum();
    let left_width: u16 = left.iter().map(|s| width(&s.text)).sum();
    // What is typed or filtered goes before the rest of the line.
    let busy = app.find.is_some() || f.active();
    let end = if busy && 1 + left_width + 2 + total > cols - 1 {
        cols - 1
    } else {
        (cols - 1).saturating_sub(total + 2)
    };
    let x = put(c, 1, 1, end.max(20), &left);
    put_right(c, x + 1, 1, cols - 1, &right);
}

// -------------------------------------------------------------------- list

/// The columns after the name, left to right; the last gives way first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Branch,
    Changes,
    Push,
    Used,
    Agents,
}

struct Columns {
    /// Where the name starts and ends.
    name: (u16, u16),
    others: Vec<(Col, u16, u16)>,
}

fn columns(list: CellRect, agents: bool) -> Columns {
    // Least and most cells of each.
    let mut all: Vec<(Col, u16, u16)> = vec![
        (Col::Branch, 12, 22),
        (Col::Changes, 12, 16),
        (Col::Push, 7, 8),
        (Col::Used, 9, 9),
    ];
    if agents {
        all.push((Col::Agents, 10, 14));
    }
    let room = list.cols.saturating_sub(2);
    let need = |v: &[(Col, u16, u16)]| LEAST_NAME + v.iter().map(|(_, w, _)| w + 2).sum::<u16>();
    while !all.is_empty() && need(&all) > room {
        all.pop();
    }
    let mut spare = room.saturating_sub(need(&all));
    let mut name = LEAST_NAME + (spare / 2).min(20);
    spare -= name - LEAST_NAME;
    for (_, w, most) in &mut all {
        let more = spare.min(*most - *w);
        *w += more;
        spare -= more;
    }
    name += spare;
    let start = list.x + 1;
    let mut x = start + name;
    let others = all
        .into_iter()
        .map(|(col, w, _)| {
            let at = x + 2;
            x = at + w;
            (col, at, x)
        })
        .collect();
    Columns {
        name: (start, start + name),
        others,
    }
}

fn repositories(app: &mut App, c: &mut Canvas, hits: &mut Hits) {
    let a = Areas::of(app.size, app.view.detail);
    let cols = columns(a.heads, app.agents_on());
    headings(app, c, &a, &cols, hits);
    let height = usize::from(a.rows.rows);
    if app.rows.is_empty() {
        nothing(app, c, a.rows);
    }
    for (line, i) in (app.top..app.rows.len()).take(height).enumerate() {
        let y = a.rows.y + line as u16;
        row(app, c, i, y, &cols, hits);
        if i == app.cursor {
            c.restyle(rect(a.rows.x, y, a.rows.cols, 1), |s| OuterStyle {
                attrs: CHOSEN.attrs | (s.attrs & attr::BOLD),
                ..PLAIN
            });
        }
        let at = (rect(a.rows.x, y, a.rows.cols, 1), Hit::Row(i));
        // Under the row's own opening sign.
        let under = hits
            .last()
            .is_some_and(|(r, h)| *h == Hit::Fold(i) && r.y == y);
        let place = hits.len() - usize::from(under);
        hits.insert(place, at);
    }
    if app.rows.len() > height {
        let text = format!(" {} of {} ", app.cursor + 1, app.rows.len());
        let y = if a.below {
            a.rows.y + a.rows.rows
        } else {
            app.size.1 - 2
        };
        if a.below {
            rule(c, y, app.size.0);
        }
        c.text(2, y, a.rows.cols, &text, FAINT);
    } else if a.below {
        rule(c, a.rows.y + a.rows.rows, app.size.0);
    }
    if let Some(d) = a.detail {
        if !a.below {
            let x = d.x - 1;
            c.text(x, 2, x + 1, "\u{252c}", FAINT);
            for y in d.y..d.y + d.rows {
                c.text(x, y, x + 1, "\u{2502}", FAINT);
            }
            c.text(x, app.size.1 - 2, x + 1, "\u{2534}", FAINT);
        }
        detail::draw(app, c, d, hits);
    }
}

fn headings(app: &App, c: &mut Canvas, a: &Areas, cols: &Columns, hits: &mut Hits) {
    let y = a.heads.y;
    let mut one = |c: &mut Canvas, x: u16, end: u16, text: &str, sort: Option<Sort>| {
        let on = sort == Some(app.view.sort);
        let style = if on { BOLD } else { plus(BOLD, attr::FAINT) };
        let mut to = c.text(x, y, end, text, style);
        if on {
            to = c.text(to, y, end + 1, "\u{25be}", style);
        }
        if let Some(s) = sort {
            hits.push((rect(x, y, to.saturating_sub(x), 1), Hit::Head(s)));
        }
    };
    one(c, cols.name.0 + 2, cols.name.1, "NAME", Some(Sort::Name));
    for (col, x, end) in &cols.others {
        let (text, sort) = match col {
            Col::Branch => ("BRANCH", None),
            Col::Changes => ("CHANGES", Some(Sort::Changes)),
            Col::Push => ("PUSH", None),
            Col::Used => ("LAST USED", Some(Sort::LastUsed)),
            Col::Agents => ("AGENTS", None),
        };
        one(c, *x, *end, text, sort);
    }
}

/// The list has no row: why.
fn nothing(app: &App, c: &mut Canvas, area: CellRect) {
    let text = if app.filter.active() {
        "Nothing matches. Escape clears what was typed; c, u and g switch the filters off."
    } else if app.snap.reading || app.snap.read_at_ms.is_none() {
        "Reading your folders for the first time."
    } else if app.snap.nodes.is_empty() {
        "There is nothing in your locations yet. Press + to add another one."
    } else {
        "Every row is hidden. Press X to show hidden rows."
    };
    for (i, l) in super::text::wrap(text, area.cols.saturating_sub(4))
        .iter()
        .enumerate()
    {
        let y = area.y + 1 + i as u16;
        if y < area.y + area.rows {
            c.text(area.x + 3, y, area.x + area.cols, l, PLAIN);
        }
    }
}

/// Facts from an earlier run, or none yet: drawn faint until they are read.
fn stale(r: &RepoFacts) -> bool {
    matches!(r.read, ReadState::Waiting | ReadState::Kept(_))
}

fn row(app: &App, c: &mut Canvas, i: usize, y: u16, cols: &Columns, hits: &mut Hits) {
    let row = &app.rows[i];
    let Some(node) = rows::get(&app.snap, row.node) else {
        return;
    };
    let pale = row.hidden || node.repo.as_ref().is_some_and(stale);
    let (x0, name_end) = cols.name;
    // Deep trees keep room for the name.
    let mut x = x0 + (row.depth * 2).min(name_end.saturating_sub(x0) / 3);
    if let Some(open) = row.open {
        let sign = if open { "\u{25be}" } else { "\u{25b8}" };
        c.text(x, y, name_end, sign, PLAIN);
        hits.push((rect(x, y, 2, 1), Hit::Fold(i)));
    }
    x += 2;
    if row.pinned {
        x = c.text(x, y, name_end, "\u{2605} ", hue(YELLOW));
    }
    if node.kind == NodeKind::Worktree && !app.view.flat {
        x = c.text(x, y, name_end, "\u{21b3} ", FAINT);
    }
    let style = match node.kind {
        NodeKind::Location => BOLD,
        NodeKind::Group => hue(BLUE),
        NodeKind::Repository | NodeKind::Worktree => PLAIN,
    };
    let name = if node.kind == NodeKind::Location {
        app.shown_path(&node.path)
    } else {
        row.name.clone()
    };
    let room = name_end.saturating_sub(x);
    x = c.text(x, y, name_end, &cut_middle(&name, room), shade(style, pale));
    if row.hidden {
        x = c.text(x + 1, y, name_end, "hidden", FAINT);
    }
    if let Some(aside) = aside(app, node) {
        // Only where enough of it fits to be read.
        let room = name_end.saturating_sub(x + 2);
        if room >= 12 {
            c.text(x + 2, y, name_end, &cut_middle(&aside, room), FAINT);
        }
    }
    if node.kind == NodeKind::Location && node.children.is_empty() {
        let end = cols.others.last().map_or(name_end, |(_, _, e)| *e);
        let from = cols.others.first().map_or(x + 2, |(_, s, _)| *s);
        put(c, from, y, end, &[empty_location(app, node)]);
        return;
    }
    for (col, x, end) in &cols.others {
        let mut spans = match col {
            Col::Branch => branch(node, end - x),
            Col::Changes => changes(node),
            Col::Push => push(node, app.now_ms, end - x),
            Col::Used => node
                .last_used_ms
                .map(|at| vec![span(age(app.now_ms, at), FAINT)])
                .unwrap_or_default(),
            Col::Agents => agents(app, node),
        };
        for s in &mut spans {
            s.style = shade(s.style, pale);
        }
        if *col == Col::Used {
            // Ages end below each other.
            put_right(c, *x, y, x + 6, &spans);
        } else {
            put(c, *x, y, *end, &spans);
        }
    }
}

/// What stands beside the name of a worktree that is not where it would be
/// looked for: whose it is, or where it is.
fn aside(app: &App, node: &Node) -> Option<String> {
    let main = node.worktree_of.as_ref()?;
    Some(if node.kind == NodeKind::Worktree {
        app.shown_path(&node.path)
    } else {
        let name = main
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "worktree of {}",
            crabitty_core::status_bar::clip(&name, 200)
        )
    })
}

fn shade(s: OuterStyle, pale: bool) -> OuterStyle {
    if pale { plus(s, attr::FAINT) } else { s }
}

/// What a location without rows says.
pub(super) fn empty_location(app: &App, node: &Node) -> Span {
    if app.missing.get(&node.path) == Some(&true) {
        span("! This folder does not exist.", hue(RED))
    } else if app.snap.reading {
        span("Reading this folder.", FAINT)
    } else {
        let depth = u32::from(app.settings.depth);
        span(
            format!(
                "No repository in {} below it.",
                count(depth, "folder level", "folder levels")
            ),
            FAINT,
        )
    }
}

fn branch(node: &Node, room: u16) -> Vec<Span> {
    let Some(r) = &node.repo else {
        return Vec::new();
    };
    vec![match &r.head {
        HeadFact::Branch(b) => span(cut_middle(b, room), hue(BLUE)),
        HeadFact::Detached(c) => span(cut_middle(&format!("at {c}"), room), PLAIN),
        HeadFact::Unknown => span("not known", FAINT),
    }]
}

/// The signs of what differs, with a space between them.
pub(super) fn signs(r: &RepoFacts) -> Vec<Span> {
    let mut v: Vec<Span> = Vec::new();
    for (n, sign, style) in [
        (r.conflicts, '!', hue(RED)),
        (r.changed, '~', hue(YELLOW)),
        (r.staged, '+', hue(GREEN)),
        (r.untracked, '?', FAINT),
    ] {
        if n > 0 {
            if !v.is_empty() {
                v.push(span(" ", PLAIN));
            }
            v.push(span(format!("{sign}{n}"), style));
        }
    }
    v
}

/// What the repository is in the middle of, in one word.
pub(super) fn midway(r: &RepoFacts) -> Option<&'static str> {
    let m = &r.midway;
    [
        (m.merge, "merge"),
        (m.rebase, "rebase"),
        (m.cherry_pick, "cherry-pick"),
        (m.revert, "revert"),
        (m.bisect, "bisect"),
    ]
    .into_iter()
    .find_map(|(on, word)| on.then_some(word))
}

fn changes(node: &Node) -> Vec<Span> {
    let Some(r) = &node.repo else {
        let t = &node.totals;
        let style = if t.with_changes > 0 {
            hue(YELLOW)
        } else {
            FAINT
        };
        return vec![span(
            format!("{} of {}", t.with_changes, t.repositories),
            style,
        )];
    };
    let mut v = match &r.read {
        ReadState::NotPlain(_) => return vec![span("asks first", hue(YELLOW))],
        ReadState::NoGit => return vec![span("no git", FAINT)],
        ReadState::Failed(_) => return vec![span("! not read", hue(RED))],
        ReadState::Waiting => return vec![span("\u{25cb}", FAINT)],
        ReadState::Kept(_) => vec![span("\u{25cb} ", FAINT)],
        ReadState::Fresh(_) => Vec::new(),
    };
    if let Some(word) = midway(r) {
        v.push(span(format!("{word} "), hue(YELLOW)));
    }
    let s = signs(r);
    if s.is_empty() {
        v.push(span("\u{b7}", FAINT));
    }
    v.extend(s);
    v
}

fn push(node: &Node, now_ms: u64, room: u16) -> Vec<Span> {
    let Some(r) = &node.repo else {
        return match node.totals.not_pushed {
            0 => vec![span("\u{b7}", FAINT)],
            n => vec![span(format!("{n}"), PLAIN)],
        };
    };
    if !matches!(r.read, ReadState::Kept(_) | ReadState::Fresh(_)) {
        return Vec::new();
    }
    match r.ahead_behind {
        Some((0, 0)) => vec![span("\u{b7}", FAINT)],
        Some((ahead, behind)) => {
            let mut v = Vec::new();
            if ahead > 0 {
                v.push(span(format!("\u{2191}{ahead}"), hue(CYAN)));
            }
            if behind > 0 {
                if !v.is_empty() {
                    v.push(span(" ", PLAIN));
                }
                v.push(span(format!("\u{2193}{behind}"), hue(MAGENTA)));
                // How old that knowledge is: the time of the last fetch.
                if let Some(at) = r.last_fetch_ms {
                    let old = format!(" {}", age(now_ms, at));
                    let used: u16 = v.iter().map(|s| width(&s.text)).sum();
                    if used + width(&old) <= room {
                        v.push(span(old, FAINT));
                    }
                }
            }
            v
        }
        // Not pushed, though there is somewhere to push it to.
        None if r.not_pushed() => vec![span("local", hue(CYAN))],
        None => Vec::new(),
    }
}

fn agents(app: &App, node: &Node) -> Vec<Span> {
    let t = &node.totals;
    let mut v = Vec::new();
    if t.working > 0 {
        v.push(span(format!("\u{25cf}{}", t.working), hue(GREEN)));
    }
    if t.waiting > 0 {
        if !v.is_empty() {
            v.push(span(" ", PLAIN));
        }
        v.push(span(format!("\u{25d0}{}", t.waiting), hue(YELLOW)));
    }
    if v.is_empty()
        && let Some(r) = node.runs.first()
    {
        let at = r.ended_ms.unwrap_or(r.started_ms);
        v.push(span(format!("{} {}", r.agent, age(app.now_ms, at)), FAINT));
    }
    v
}

// -------------------------------------------------------------------- foot

fn message(c: &mut Canvas, y: u16, cols: u16, m: Option<&Message>) -> bool {
    let Some(m) = m else { return false };
    let spans = if m.problem {
        vec![span("! ", hue(RED)), span(m.text.clone(), PLAIN)]
    } else {
        vec![span(m.text.clone(), PLAIN)]
    };
    put(c, 1, y, cols - 1, &spans);
    true
}

/// The keys that do something for the row under the cursor.
fn keys(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut v: Vec<(&str, &str)> = Vec::new();
    if app.page == Page::Activity {
        if !app.named_folders().is_empty() {
            v.push(("Enter", "go to it"));
        }
        v.push(("\u{2190}\u{2192}", "day"));
        v.push((
            "A",
            if app.everybody {
                "only you"
            } else {
                "everybody"
            },
        ));
        v.push(("Tab", "repositories"));
        return v;
    }
    if app.find.is_some() {
        return vec![
            ("Enter", "keep"),
            ("Escape", "clear"),
            ("\u{2191}\u{2193}", "move"),
        ];
    }
    let row: Option<&Row> = app.rows.get(app.cursor);
    if let Some(n) = app.current() {
        if n.repo
            .as_ref()
            .is_some_and(|r| matches!(r.read, ReadState::NotPlain(_)))
        {
            v.push(("t", "read once"));
            v.push(("T", "trust"));
        }
        v.push(("Enter", "shell"));
        v.push(("e", "editor"));
        if app.agents_on() {
            v.push(("a", "agent"));
            if app.resumable().is_some() {
                v.push(("r", "resume"));
            }
        }
        if !app.settings.open_with.is_empty() {
            v.push(("o", "open with"));
        }
    }
    if app.detail_page {
        v.push(("d", "back"));
        return v;
    }
    if Areas::of(app.size, true).detail.is_none() {
        v.push(("d", "details"));
    }
    match row.and_then(|r| r.open) {
        Some(true) => v.push(("Space", "close")),
        Some(false) => v.push(("Space", "open")),
        None => {}
    }
    v.push(("/", "find"));
    v.push(("c", "changes"));
    v.push(("u", "not pushed"));
    v.push(("Tab", "activity"));
    v
}

fn foot(app: &App, c: &mut Canvas) {
    let (cols, rows) = app.size;
    let y = rows - 1;
    if message(c, y, cols, app.message.as_ref()) {
        return;
    }
    let last = Line::new(vec![
        span("?", BOLD),
        span(" keys  ", FAINT),
        span("q", BOLD),
        span(" quit", FAINT),
    ]);
    let end = cols - 1 - last.width();
    let mut x = 1;
    for (key, word) in keys(app) {
        let pair = [span(key, BOLD), span(format!(" {word}  "), FAINT)];
        let w: u16 = pair.iter().map(|s| width(&s.text)).sum();
        if x + w > end {
            break;
        }
        x = put(c, x, y, end, &pair);
    }
    put(c, x, y, cols, &last.spans);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a name squeezed below 24 cells, columns over each
    /// other, or a column kept while one to its left was dropped.
    #[test]
    fn columns_give_way_from_the_right() {
        let mut before = 0;
        for cols in 60..220 {
            for agents in [false, true] {
                let c = columns(rect(0, 3, cols, 1), agents);
                assert!(c.name.1 - c.name.0 >= LEAST_NAME, "{cols}");
                let mut at = c.name.1;
                let order = [Col::Branch, Col::Changes, Col::Push, Col::Used, Col::Agents];
                for (i, (col, x, end)) in c.others.iter().enumerate() {
                    assert_eq!(*col, order[i], "{cols}");
                    assert!(*x >= at + 2 && end > x, "{cols}");
                    at = *end;
                }
                assert!(at < cols, "{cols}: ends at {at}");
                if agents {
                    assert!(c.others.len() >= before, "{cols}: fewer with more room");
                    before = c.others.len();
                } else {
                    assert!(c.others.iter().all(|(c, ..)| *c != Col::Agents));
                }
            }
        }
        assert_eq!(before, 5);
    }

    /// Broken, this shows parts drawn over each other or outside the
    /// screen at some size.
    #[test]
    fn the_areas_fit_every_size() {
        for cols in 60..200 {
            for rows in 16..80 {
                for wanted in [false, true] {
                    let a = Areas::of((cols, rows), wanted);
                    assert!(a.rows.rows >= 8, "{cols}x{rows}: {a:?}");
                    assert!(a.rows.y + a.rows.rows <= rows - 2);
                    let Some(d) = a.detail else {
                        assert!(!wanted || (cols < SIDE_FROM && rows < BELOW_FROM));
                        continue;
                    };
                    assert!(d.x + d.cols <= cols && d.y + d.rows <= rows - 2);
                    if a.below {
                        assert_eq!(d.y, a.rows.y + a.rows.rows + 1);
                    } else {
                        assert_eq!(d.x, a.rows.cols + 1);
                        assert!(a.rows.cols >= LEAST.0);
                    }
                }
            }
        }
    }
}
