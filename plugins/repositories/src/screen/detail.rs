//! The detail side: everything known about the row under the cursor, in
//! sections that appear only when they have something to say.

use crabitty_gitread::status::Change;
use crabitty_tui::CellRect;
use crabitty_tui::canvas::Canvas;

use super::app::{App, Hit};
use super::draw::{Hits, empty_location, midway, put, signs};
use super::rows;
use super::text::{
    BLUE, BOLD, CYAN, FAINT, GREEN, Line, MAGENTA, PLAIN, RED, Span, YELLOW, age, ago, count, hue,
    length, moment, sentence, span, wrap,
};
use crate::model::{
    CiState, Details, FetchState, GithubFacts, HeadFact, Node, NodeKind, ReadState, RepoFacts,
    RunFact, RunState, SourceState, UsedFrom,
};

/// Most changed files shown.
const FILES: usize = 12;
/// Most runs shown.
const RUNS: usize = 8;
/// Most worktrees shown.
const WORKTREES: usize = 12;
/// Most pull requests shown.
const PULLS: usize = 8;

/// Draws the detail of the row under the cursor into `area`.
pub fn draw(app: &mut App, c: &mut Canvas, area: CellRect, hits: &mut Hits) {
    hits.push((area, Hit::Detail));
    let lines = lines(app, area.cols.saturating_sub(2));
    let height = usize::from(area.rows);
    let most = u16::try_from(lines.len().saturating_sub(height)).unwrap_or(u16::MAX);
    app.detail_scroll = app.detail_scroll.min(most);
    let top = usize::from(app.detail_scroll);
    let end = area.x + area.cols;
    for (i, l) in lines.iter().skip(top).take(height).enumerate() {
        put(
            c,
            area.x + 1,
            area.y + i as u16,
            end.saturating_sub(1),
            &l.spans,
        );
    }
    for (more, y) in [
        (top > 0, area.y),
        (
            app.detail_scroll < most,
            area.y + area.rows.saturating_sub(1),
        ),
    ] {
        if more && area.cols > 0 {
            let sign = if y == area.y { "\u{2191}" } else { "\u{2193}" };
            c.text(end - 1, y, end, sign, BOLD);
        }
    }
}

struct Writer {
    cols: u16,
    lines: Vec<Line>,
}

impl Writer {
    fn say(&mut self, text: &str, style: crabitty_tui::encode::OuterStyle) {
        for l in wrap(text, self.cols) {
            self.lines.push(Line::of(l, style));
        }
    }

    fn line(&mut self, spans: Vec<Span>) {
        self.lines.push(Line::new(spans));
    }

    fn heading(&mut self, text: &str, mut more: Vec<Span>) {
        if !self.lines.is_empty() {
            self.lines.push(Line::default());
        }
        let mut spans = vec![span(text, BOLD)];
        if !more.is_empty() {
            spans.push(span("  ", PLAIN));
            spans.append(&mut more);
        }
        self.line(spans);
    }
}

/// The lines for the row under the cursor, `cols` cells wide.
#[must_use]
pub fn lines(app: &App, cols: u16) -> Vec<Line> {
    let mut w = Writer {
        cols,
        lines: Vec::new(),
    };
    let Some(node) = app.current() else {
        return w.lines;
    };
    let details = app.details.as_deref().filter(|d| d.path == node.path);
    w.line(vec![span(node.name.clone(), BOLD)]);
    let path = app.shown_path(&node.path);
    if path != node.name {
        w.say(&path, FAINT);
    }
    match &node.repo {
        Some(r) => repository(app, node, r, details, &mut w),
        None => group(app, node, &mut w),
    }
    if app.agents_on() {
        runs(app, node, &mut w);
    }
    if app.snap.history == SourceState::On {
        commands(app, details, &mut w);
    }
    if node.repo.is_some() {
        github(app, node, details, &mut w);
    }
    for (name, s) in [
        ("The agents plugin", &app.snap.agents),
        ("The audit log", &app.snap.history),
    ] {
        if let SourceState::NotReachable(why) = s {
            w.lines.push(Line::default());
            w.say(&format!("{name} did not answer. {}", sentence(why)), FAINT);
        }
    }
    w.lines
}

fn used(app: &App, node: &Node, w: &mut Writer) {
    let Some(at) = node.last_used_ms else { return };
    let why = match node.last_used_from {
        Some(UsedFrom::Commit) => ", a commit",
        Some(UsedFrom::Agent) => ", an agent",
        Some(UsedFrom::Command) => ", a command",
        Some(UsedFrom::Index) => ", files staged or checked out",
        None => "",
    };
    w.say(&format!("Last used {}{why}", ago(app.now_ms, at)), PLAIN);
}

fn group(app: &App, node: &Node, w: &mut Writer) {
    let t = &node.totals;
    w.lines.push(Line::default());
    if node.kind == NodeKind::Location && node.children.is_empty() {
        let s = empty_location(app, node);
        w.say(&s.text, s.style);
    } else {
        w.say(&count(t.repositories, "repository", "repositories"), PLAIN);
        for (n, words, color) in [
            (t.with_changes, "with changes", YELLOW),
            (t.not_pushed, "not pushed", CYAN),
            (t.behind, "behind", MAGENTA),
            (t.working, "working now", GREEN),
            (t.waiting, "waiting for you", YELLOW),
        ] {
            if n > 0 {
                w.line(vec![span(format!("{n} {words}"), hue(color))]);
            }
        }
    }
    used(app, node, w);
    if node.kind == NodeKind::Location && !app.snap.notes.is_empty() {
        w.heading("Reading the folders", Vec::new());
        for n in &app.snap.notes {
            w.say(n, PLAIN);
        }
    }
}

fn repository(app: &App, node: &Node, r: &RepoFacts, details: Option<&Details>, w: &mut Writer) {
    if let Some(main) = &node.worktree_of {
        let whose = if node.kind == NodeKind::Worktree {
            "A worktree outside your locations, of"
        } else {
            "A worktree of a repository that is not in your locations,"
        };
        w.say(whose, FAINT);
        w.say(&app.shown_path(main), FAINT);
    }
    w.lines.push(Line::default());
    branch(app, r, w);
    if let Some(word) = midway(r) {
        w.say(&format!("In the middle of a {word}."), hue(YELLOW));
    }
    read_state(app, r, w);
    match &r.fetch {
        FetchState::Off | FetchState::Due => {}
        FetchState::Running => w.say("Fetching now.", FAINT),
        FetchState::NeedsPerson => w.say(
            "Fetching needs your key or password. Fetch it yourself once, then press R.",
            hue(YELLOW),
        ),
        FetchState::Failed(why) => w.say(
            &format!("! The last fetch failed. {}", sentence(why)),
            hue(RED),
        ),
    }
    if r.stashes > 0 {
        w.say(&count(r.stashes, "stash", "stashes"), PLAIN);
    }
    used(app, node, w);
    files(r, w);
    commits(app, r, details, w);
    worktrees(app, node, w);
}

fn branch(app: &App, r: &RepoFacts, w: &mut Writer) {
    let mut v = Vec::new();
    match &r.head {
        HeadFact::Branch(b) => v.push(span(b.clone(), hue(BLUE))),
        HeadFact::Detached(c) => v.push(span(format!("At commit {c}, on no branch"), PLAIN)),
        HeadFact::Unknown => v.push(span("The branch could not be read", PLAIN)),
    }
    if let Some(f) = &r.follows {
        v.push(span(format!(", follows {f}"), PLAIN));
    }
    if r.ahead_behind == Some((0, 0)) {
        v.push(span(", level", PLAIN));
    }
    w.line(v);
    if let Some((ahead, behind)) = r.ahead_behind {
        if ahead > 0 {
            w.line(vec![span(
                format!("\u{2191}{} not pushed", count(ahead, "commit", "commits")),
                hue(CYAN),
            )]);
        }
        if behind > 0 {
            w.line(vec![span(
                format!("\u{2193}{} behind", count(behind, "commit", "commits")),
                hue(MAGENTA),
            )]);
        }
    } else if matches!(r.read, ReadState::Fresh(_) | ReadState::Kept(_))
        && matches!(r.head, HeadFact::Branch(_))
    {
        let text = if r.follows.is_some() {
            "The branch it follows is not here."
        } else if r.has_remote {
            "It follows no branch, so nothing of it is pushed."
        } else {
            "It is only on this computer."
        };
        w.say(text, FAINT);
    }
    if r.has_remote {
        let text = match r.last_fetch_ms {
            Some(at) => format!("Last fetched {}", ago(app.now_ms, at)),
            None => "Never fetched".to_owned(),
        };
        w.say(&text, FAINT);
    }
}

fn read_state(app: &App, r: &RepoFacts, w: &mut Writer) {
    match &r.read {
        ReadState::Fresh(_) => {}
        ReadState::Waiting => w.say("\u{25cb} Not read yet.", FAINT),
        ReadState::Kept(at) => w.say(
            &format!(
                "\u{25cb} As it was at {}; being read again.",
                moment(&app.zone, app.now_ms, *at)
            ),
            FAINT,
        ),
        ReadState::NoGit => w.say(
            "Git was not found on this computer, so only the branch is known.",
            hue(YELLOW),
        ),
        ReadState::Failed(why) => w.say(
            &format!("! It could not be read. {}", sentence(why)),
            hue(RED),
        ),
        ReadState::NotPlain(keys) => {
            w.say(
                "This repository has settings of its own that may run programs, so git was not \
                 started in it.",
                hue(YELLOW),
            );
            if !keys.is_empty() {
                w.say(&format!("Its settings: {}", keys.join(", ")), PLAIN);
            }
            w.line(vec![
                span("t", BOLD),
                span(" reads it once; R reads it again", PLAIN),
            ]);
            w.line(vec![
                span("T", BOLD),
                span(" trusts it until its settings change", PLAIN),
            ]);
        }
    }
}

fn files(r: &RepoFacts, w: &mut Writer) {
    if r.paths.is_empty() {
        return;
    }
    w.heading("Changes", signs(r));
    for p in r.paths.iter().take(FILES) {
        let (sign, style) = match p.change {
            Change::Conflict => (" !", hue(RED)),
            Change::Changed => (" ~", hue(YELLOW)),
            Change::Staged => (" +", hue(GREEN)),
            Change::StagedAndChanged => ("+~", hue(YELLOW)),
            Change::Untracked => (" ?", FAINT),
        };
        let room = w.cols.saturating_sub(3);
        w.line(vec![
            span(format!("{sign} "), style),
            span(super::text::cut_middle(&p.path, room), PLAIN),
        ]);
    }
    // A path staged and changed again counts in both numbers, so the rest
    // is counted from the paths when all of them are here.
    let all = if r.paths.len() < crabitty_gitread::status::MAX_PATHS {
        r.paths.len()
    } else {
        usize::try_from(r.staged.max(r.changed) + r.untracked + r.conflicts)
            .unwrap_or(usize::MAX)
            .max(r.paths.len())
    };
    if all > FILES {
        w.say(&format!("   and {} more", all - FILES), FAINT);
    }
}

fn commits(app: &App, r: &RepoFacts, details: Option<&Details>, w: &mut Writer) {
    let newest: Vec<_> = r.last_commit.iter().cloned().collect();
    let read = details.and_then(|d| d.commits.as_ref());
    let list = read.unwrap_or(&newest);
    if list.is_empty() {
        return;
    }
    w.heading("Commits", Vec::new());
    for k in list.iter().take(5) {
        w.line(vec![
            span(format!("{:>4} ", age(app.now_ms, k.at_ms)), FAINT),
            span(k.subject.clone(), PLAIN),
        ]);
        w.line(vec![span(
            format!(
                "     {}  {}",
                k.short.get(..8).unwrap_or(&k.short),
                k.author
            ),
            FAINT,
        )]);
    }
}

fn worktrees(app: &App, node: &Node, w: &mut Writer) {
    let list: Vec<&Node> = node
        .children
        .iter()
        .filter_map(|c| rows::get(&app.snap, *c))
        .filter(|n| n.kind == NodeKind::Worktree)
        .collect();
    if list.is_empty() {
        return;
    }
    w.heading("Worktrees", Vec::new());
    for n in list.iter().take(WORKTREES) {
        let mut v = vec![span("\u{21b3} ", FAINT), span(n.name.clone(), PLAIN)];
        if let Some(r) = &n.repo {
            if let HeadFact::Branch(b) = &r.head
                && *b != n.name
            {
                v.push(span("  ", PLAIN));
                v.push(span(b.clone(), hue(BLUE)));
            }
            let s = signs(r);
            if !s.is_empty() {
                v.push(span("  ", PLAIN));
                v.extend(s);
            }
        }
        w.line(v);
    }
    if list.len() > WORKTREES {
        w.say(&format!("  and {} more", list.len() - WORKTREES), FAINT);
    }
}

fn run_length(app: &App, r: &RunFact) -> Option<String> {
    match (r.ended_ms, r.state) {
        (Some(end), _) => Some(length(end.saturating_sub(r.started_ms))),
        (None, RunState::Ended) => None,
        (None, _) => Some(length(app.now_ms.saturating_sub(r.started_ms))),
    }
}

fn runs(app: &App, node: &Node, w: &mut Writer) {
    if node.runs.is_empty() {
        return;
    }
    w.heading("Agents", Vec::new());
    for r in node.runs.iter().take(RUNS) {
        let (sign, word, style) = match r.state {
            RunState::Working => ("\u{25cf} ", "working", hue(GREEN)),
            RunState::Waiting => ("\u{25d0} ", "waiting for you", hue(YELLOW)),
            RunState::Ended if r.end_known => ("  ", "ended", FAINT),
            RunState::Ended => ("  ", "ended, the end was not seen", FAINT),
        };
        w.line(vec![
            span(sign, style),
            span(r.title.clone(), PLAIN),
            span("  ", PLAIN),
            span(word, style),
        ]);
        let mut when = format!("  started {}", moment(&app.zone, app.now_ms, r.started_ms));
        if let Some(l) = run_length(app, r) {
            when.push_str(", ");
            when.push_str(&l);
        }
        if r.cwd != node.path {
            when.push_str(", in ");
            when.push_str(&match r.cwd.strip_prefix(&node.path) {
                Ok(below) => below.to_string_lossy().into_owned(),
                Err(_) => app.shown_path(&r.cwd),
            });
        }
        w.line(vec![span(when, FAINT)]);
    }
    if node.runs.len() > RUNS {
        w.say(&format!("  and {} more", node.runs.len() - RUNS), FAINT);
    }
}

fn commands(app: &App, details: Option<&Details>, w: &mut Writer) {
    let Some(list) = details.and_then(|d| d.commands.as_ref()) else {
        return;
    };
    if list.is_empty() {
        return;
    }
    w.heading("Commands", Vec::new());
    for k in list.iter().take(5) {
        let mut v = vec![span(format!("{:>4} ", age(app.now_ms, k.at_ms)), FAINT)];
        if let Some(code) = k.exit.filter(|c| *c != 0) {
            v.push(span(format!("!{code} "), hue(RED)));
        }
        v.push(span(k.command.clone(), PLAIN));
        w.line(v);
    }
}

fn github(app: &App, node: &Node, details: Option<&Details>, w: &mut Writer) {
    let Some(repo) = node.repo.as_ref().and_then(|r| r.github.as_ref()) else {
        return;
    };
    let name = || vec![span(repo.clone(), FAINT)];
    match details.and_then(|d| d.github.as_ref()) {
        None if !app.settings.github => {}
        Some(GithubFacts::Not(why)) if why.is_empty() => {}
        None => {
            w.heading("GitHub", name());
            w.say("Asking\u{2026}", FAINT);
        }
        Some(GithubFacts::Not(why)) => {
            w.heading("GitHub", name());
            w.say(why, FAINT);
        }
        Some(GithubFacts::Read { pulls, run }) => {
            w.heading("GitHub", name());
            if let Some(ci) = run {
                let (sign, word, style) = match ci.state {
                    CiState::Running => ("\u{25d0} ", "running", hue(YELLOW)),
                    CiState::Passed => ("+ ", "passed", hue(GREEN)),
                    CiState::Failed => ("! ", "failed", hue(RED)),
                    CiState::Other => ("\u{b7} ", "ended without a result", FAINT),
                };
                w.line(vec![
                    span(sign, style),
                    span(format!("{} ", ci.workflow), PLAIN),
                    span(word, style),
                    span(format!(", {}", ago(app.now_ms, ci.at_ms)), FAINT),
                ]);
            }
            if pulls.is_empty() {
                w.say("No open pull request", FAINT);
            }
            for p in pulls.iter().take(PULLS) {
                let mut v = vec![span(format!("#{} ", p.number), BOLD)];
                if p.draft {
                    v.push(span("draft ", FAINT));
                }
                v.push(span(p.title.clone(), PLAIN));
                w.line(v);
            }
            if pulls.len() > PULLS {
                w.say(&format!("and {} more", pulls.len() - PULLS), FAINT);
            }
        }
    }
}
