//! What lies over the page: the lists (where, which agent, which program),
//! the questions (add a location, remove one), a longer note, and the page
//! of every key.

use crabitty_tui::canvas::Canvas;
use crabitty_tui::encode::{OuterStyle, attr};

use super::app::{App, Hit, Overlay};
use super::draw::{Hits, put, rect};
use super::open::{Place, What};
use super::text::{BOLD, CHOSEN, FAINT, Line, PLAIN, RED, YELLOW, hue, plus, span, width, wrap};

/// Every key: a section's name, then key and what it does.
const KEYS: &[(&str, &[(&str, &str)])] = &[
    (
        "Move",
        &[
            ("Up Down, k j", "one row"),
            ("Page Up, Page Down", "one screen"),
            ("Home, End", "the first row, the last row"),
            ("Right, l", "open a group, or show a repository's worktrees"),
            ("Left, h", "close it, or go to the row that holds this one"),
            ("Space", "open or close"),
        ],
    ),
    (
        "Open",
        &[
            ("Enter", "a shell in the folder"),
            ("e", "your editor"),
            ("a", "an agent (with the agents plugin on)"),
            ("r", "the last agent run again, where it can be resumed"),
            (
                "o",
                "one of your own programs (\"Open with\" in the settings)",
            ),
            ("Shift+Enter or w", "a shell, asking where first"),
            (
                "E, A, O, Ctrl+R",
                "editor, agent, program, resume, asking where first",
            ),
            ("y", "copy the path"),
        ],
    ),
    (
        "Show",
        &[
            ("/", "find by name or path; Escape clears it"),
            ("c", "only with changes"),
            ("u", "only not pushed"),
            ("g", "only with agents"),
            ("s", "sort by last used, changes, name"),
            ("v", "tree or flat list"),
            ("d", "details of the row"),
            ("p", "pin the row to the top, or let it go"),
            ("x", "hide the row, or bring it back"),
            ("X", "show hidden rows, or hide them again"),
            ("Tab, 1, 2", "repositories, activity"),
        ],
    ),
    (
        "Locations and reading",
        &[
            ("+", "add a location"),
            ("-", "remove the location under the cursor"),
            ("R", "read everything again, commands and GitHub too"),
            (
                "t",
                "read a repository with settings of its own once; after that only R reads it again",
            ),
            (
                "T",
                "trust it until its settings change, and read it like any other",
            ),
        ],
    ),
    (
        "Activity",
        &[
            ("Left Right", "another day"),
            ("Up Down, Enter", "choose a repository and go to it"),
            ("A", "count everybody's commits, or only yours"),
        ],
    ),
    (
        "Signs",
        &[
            ("!3 ~5 +2 ?1", "conflicts, changed, staged, untracked files"),
            ("\u{2191}2 \u{2193}3", "commits not pushed, commits behind"),
            (
                "\u{25cf}1 \u{25d0}1",
                "agents working, agents waiting for you",
            ),
            ("\u{25cb}", "from an earlier run, being read again"),
            ("\u{21b3} \u{2605}", "a worktree, a pinned row"),
        ],
    ),
    (
        "Leave",
        &[
            ("q, Ctrl+C", "leave"),
            ("Escape", "one step back; on the list, leave"),
        ],
    ),
];

/// Draws what lies over the page.
pub fn draw(app: &mut App, c: &mut Canvas, hits: &mut Hits) {
    let Some(overlay) = app.overlay.clone() else {
        return;
    };
    match overlay {
        Overlay::Keys { top } => keys(app, c, top, hits),
        Overlay::Where { what, dir, sel } => {
            let lines = Place::ALL
                .iter()
                .enumerate()
                .map(|(i, p)| entry(i, p.title(), None, app.places.why_not(*p)))
                .collect();
            let title = format!("Open {} where?", what.label());
            let under = app.shown_path(&dir);
            panel(c, &title, &[under], lines, Some(sel), CHOOSE, hits);
        }
        Overlay::Which {
            title,
            items,
            dir,
            sel,
            ..
        } => {
            let lines = items
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    let full = match w {
                        What::Program(argv) | What::Agent { argv, .. } => argv.join(" "),
                        _ => String::new(),
                    };
                    let name = w.label();
                    let more = (full != name && !full.is_empty()).then_some(full);
                    entry(i, &name, more.as_deref(), None)
                })
                .collect();
            let under = app.shown_path(&dir);
            panel(c, title, &[under], lines, Some(sel), CHOOSE, hits);
        }
        Overlay::Remove { folder } => {
            let text = format!(
                "Remove {} from your locations? Nothing in the folder changes.",
                app.shown_path(&folder)
            );
            panel(
                c,
                "Remove a location",
                &[text],
                Vec::new(),
                None,
                "y removes it, n keeps it",
                hits,
            );
        }
        Overlay::Note { title, lines } => {
            panel(c, &title, &lines, Vec::new(), None, "Enter closes", hits);
        }
        Overlay::Add { sel, path, problem } => add(app, c, sel, path, problem, hits),
    }
}

const CHOOSE: &str = "Enter chooses, Escape goes back";

fn entry(i: usize, title: &str, more: Option<&str>, why_not: Option<&str>) -> Line {
    let style = if why_not.is_some() { FAINT } else { PLAIN };
    let mut spans = vec![
        span(format!("{} ", i + 1), FAINT),
        span(title.to_owned(), style),
    ];
    if let Some(m) = more {
        spans.push(span(format!("  {m}"), FAINT));
    }
    if let Some(w) = why_not {
        spans.push(span(format!("  {w}"), FAINT));
    }
    Line {
        spans,
        item: Some(i),
    }
}

fn add(
    app: &App,
    c: &mut Canvas,
    sel: usize,
    path: Option<crabitty_tui::app::prompt::LineEdit>,
    problem: Option<String>,
    hits: &mut Hits,
) {
    let first = app.settings.folders.is_empty();
    let title = if first {
        "Where are your repositories?"
    } else {
        "Add a location"
    };
    let intro = [
        "Choose a folder that holds your repositories. Everything below it is read, a few \
         levels deep, and nothing in it is changed."
            .to_owned(),
    ];
    if let Some(edit) = path {
        let foot = "Enter adds it, Escape goes back";
        let shown = edit.shown();
        let typed = Line::new(vec![span("Folder: ", BOLD), span(shown, PLAIN)]);
        let mut lines = vec![typed];
        if let Some(p) = problem {
            lines.push(Line::new(vec![span("! ", hue(RED)), span(p, PLAIN)]));
        }
        if let Some((x, y, end)) = panel(c, title, &intro, lines, None, foot, hits) {
            // The end of a long path stays in view.
            let room = end.saturating_sub(x + 9);
            let text = edit.shown();
            let mut from = 0;
            while width(&text[from..]) > room {
                from += text[from..].chars().next().map_or(1, char::len_utf8);
            }
            c.fill(rect(x + 8, y, end.saturating_sub(x + 8), 1), PLAIN);
            let at = c.text(x + 8, y, end, &text[from..], PLAIN);
            c.set_cursor(Some((at.min(end.saturating_sub(1)), y)));
        }
        return;
    }
    let choices = app.add_choices();
    let lines = choices
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let folder = a.folder.as_ref().map(|f| app.shown_path(f));
            entry(i, &a.title, folder.as_deref(), a.why_not)
        })
        .collect();
    let foot = if first {
        "Enter chooses, Escape leaves"
    } else {
        CHOOSE
    };
    panel(c, title, &intro, lines, Some(sel), foot, hits);
}

/// A framed box in the middle: a title, text, entries and a last line.
/// Returns where the first line after the text is (column, row, end).
fn panel(
    c: &mut Canvas,
    title: &str,
    text: &[String],
    lines: Vec<Line>,
    sel: Option<usize>,
    foot: &str,
    hits: &mut Hits,
) -> Option<(u16, u16, u16)> {
    let (cols, rows) = c.size();
    let w = cols.saturating_sub(4).min(76);
    let inner = w.saturating_sub(4);
    let mut all: Vec<Line> = Vec::new();
    for t in text {
        if t.is_empty() {
            continue;
        }
        for l in wrap(t, inner) {
            all.push(Line::of(l, FAINT));
        }
    }
    if !lines.is_empty() && !all.is_empty() {
        all.push(Line::default());
    }
    // An entry too long for one line (a greyed one says why) goes on below.
    let mut first = None;
    for l in lines {
        first.get_or_insert(all.len());
        if l.width() <= inner || l.spans.len() < 3 {
            all.push(l);
            continue;
        }
        let item = l.item;
        let mut spans = l.spans;
        let rest = spans.split_off(2);
        all.push(Line { spans, item });
        for s in rest {
            for part in wrap(s.text.trim(), inner.saturating_sub(2)) {
                all.push(Line {
                    spans: vec![span(format!("  {part}"), s.style)],
                    item,
                });
            }
        }
    }
    let most = usize::from(rows.saturating_sub(6)).max(1);
    // Keep the chosen entry in view when the list is longer than the box.
    let chosen = sel.and_then(|s| all.iter().rposition(|l| l.item == Some(s)));
    let top = chosen.map_or(0, |i| (i + 1).saturating_sub(most));
    let shown = all.len().min(most);
    let h = shown as u16 + 4;
    let x = (cols - w) / 2;
    let y = rows.saturating_sub(h) / 2;
    frame(c, x, y, w, h, title);
    hits.push((rect(x, y, w, h), Hit::Panel));
    for (n, l) in all.iter().skip(top).take(shown).enumerate() {
        let at = y + 1 + n as u16;
        put(c, x + 2, at, x + 2 + inner, &l.spans);
        if let Some(i) = l.item {
            let line = rect(x + 1, at, w.saturating_sub(2), 1);
            hits.push((line, Hit::Item(i)));
            if sel == Some(i) {
                c.restyle(line, |s| OuterStyle {
                    attrs: CHOSEN.attrs | (s.attrs & attr::BOLD),
                    ..PLAIN
                });
            }
        }
    }
    put(c, x + 2, y + h - 2, x + 2 + inner, &[span(foot, FAINT)]);
    first
        .filter(|f| *f >= top && *f < top + shown)
        .map(|f| (x + 2, y + 1 + (f - top) as u16, x + 2 + inner))
}

fn frame(c: &mut Canvas, x: u16, y: u16, w: u16, h: u16, title: &str) {
    c.fill(rect(x, y, w, h), PLAIN);
    let across = "\u{2500}".repeat(usize::from(w.saturating_sub(2)));
    let end = x + w;
    c.text(x, y, end, &format!("\u{256d}{across}\u{256e}"), FAINT);
    for r in y + 1..y + h - 1 {
        c.text(x, r, end, "\u{2502}", FAINT);
        c.text(end - 1, r, end, "\u{2502}", FAINT);
    }
    c.text(
        x,
        y + h - 1,
        end,
        &format!("\u{2570}{across}\u{256f}"),
        FAINT,
    );
    put(c, x + 2, y, end - 2, &[span(format!(" {title} "), BOLD)]);
}

fn keys(app: &mut App, c: &mut Canvas, top: u16, hits: &mut Hits) {
    let (cols, rows) = c.size();
    let w = cols.saturating_sub(4).min(76);
    let h = rows.saturating_sub(2);
    let (x, y) = ((cols - w) / 2, 1);
    let mut lines: Vec<Line> = Vec::new();
    for (section, list) in KEYS {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::of(*section, hue(YELLOW)));
        for (key, does) in *list {
            // The words start below each other; a key's name is never cut.
            let pad = usize::from(20u16.saturating_sub(width(key)));
            let key = format!("{key}{}", " ".repeat(pad));
            for (n, part) in wrap(does, w.saturating_sub(4 + 21)).into_iter().enumerate() {
                let head = if n == 0 { key.clone() } else { " ".repeat(20) };
                lines.push(Line::new(vec![
                    span(head, BOLD),
                    span(format!(" {part}"), PLAIN),
                ]));
            }
        }
    }
    let height = usize::from(h.saturating_sub(4)).max(1);
    let most = u16::try_from(lines.len().saturating_sub(height)).unwrap_or(0);
    let top = top.min(most);
    if let Some(Overlay::Keys { top: t }) = &mut app.overlay {
        *t = top;
    }
    frame(c, x, y, w, h, "Keys");
    hits.push((rect(x, y, w, h), Hit::Panel));
    for (n, l) in lines.iter().skip(usize::from(top)).take(height).enumerate() {
        put(c, x + 2, y + 1 + n as u16, x + w - 2, &l.spans);
    }
    let foot = match (top > 0, top < most) {
        (false, false) => "Escape closes",
        (false, true) => "Down shows more, Escape closes",
        (true, true) => "Up and Down show more, Escape closes",
        (true, false) => "Up shows more, Escape closes",
    };
    put(
        c,
        x + 2,
        y + h - 2,
        x + w - 2,
        &[span(foot, plus(PLAIN, attr::FAINT))],
    );
}
