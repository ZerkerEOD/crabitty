//! The activity page: commits per day, agent runs per week, the
//! repositories used most, and those left with changes.

use crabitty_tui::CellRect;
use crabitty_tui::canvas::Canvas;
use crabitty_tui::encode::{OuterStyle, attr};

use super::app::{App, Hit};
use super::draw::{Areas, Hits, put, rect};
use super::text::{
    BOLD, CHOSEN, DAY, FAINT, Line, PLAIN, YELLOW, age, count, cut_end, cut_middle, date, hue,
    span, width, wrap,
};
use crate::model::Activity;

/// From this width the lists stand beside the bars.
const TWO_FROM: u16 = 110;
/// Bars from one eighth to a whole cell.
const BARS: [&str; 8] = [
    "\u{2581}", "\u{2582}", "\u{2583}", "\u{2584}", "\u{2585}", "\u{2586}", "\u{2587}", "\u{2588}",
];

/// `value` of `most` as eighths of `cells` cells; something is never drawn
/// as nothing.
fn eighths(value: u32, most: u32, cells: u32) -> u32 {
    if value == 0 || most == 0 {
        return 0;
    }
    let all = u64::from(cells) * 8;
    let n = (u64::from(value.min(most)) * all).div_ceil(u64::from(most));
    u32::try_from(n).unwrap_or(0)
}

/// Draws the page.
pub fn draw(app: &mut App, c: &mut Canvas, hits: &mut Hits) {
    let body = Areas::of(app.size, false).body;
    let Some(a) = app.activity.clone() else {
        put(
            c,
            1,
            body.y + 1,
            body.cols,
            &[span("Reading the last 30 days.", PLAIN)],
        );
        return;
    };
    let wide = body.cols >= TWO_FROM;
    let left = if wide {
        rect(body.x, body.y, 66, body.rows)
    } else {
        body
    };
    let y = commits(app, &a, c, left, hits);
    let runs = runs(&a, left.cols.saturating_sub(2));
    let beside = if wide { left.cols + 1 } else { 0 };
    let mut lists = lists(app, &a, body.cols - beside - 2);
    let end = body.y + body.rows;
    if wide {
        for (n, l) in runs.iter().enumerate() {
            let at = y + n as u16;
            if at < end {
                put(c, left.x + 1, at, left.x + left.cols - 1, &l.spans);
            }
        }
        let x = left.x + left.cols;
        c.text(x, 2, x + 1, "\u{252c}", FAINT);
        for r in body.y..end {
            c.text(x, r, x + 1, "\u{2502}", FAINT);
        }
        c.text(x, end, x + 1, "\u{2534}", FAINT);
        let area = rect(x + 1, body.y, body.cols - x - 1, body.rows);
        scroll(app, c, area, &lists, hits);
    } else {
        let mut all = runs;
        if !all.is_empty() {
            all.push(Line::default());
        }
        all.append(&mut lists);
        let area = rect(body.x, y, body.cols, end.saturating_sub(y));
        scroll(app, c, area, &all, hits);
    }
}

/// The bars of commits per day; returns the row after them.
fn commits(app: &App, a: &Activity, c: &mut Canvas, area: CellRect, hits: &mut Hits) -> u16 {
    let x = area.x + 1;
    let end = area.x + area.cols;
    let mut y = area.y;
    let whose = if a.everybody { "everybody's" } else { "yours" };
    let days = &a.commits_per_day;
    let total = days.iter().fold(0u32, |n, d| n.saturating_add(*d));
    let mut head = vec![
        span("Commits a day", BOLD),
        span(
            format!(
                "  last 30 days, {whose}: {}",
                count(total, "commit", "commits")
            ),
            FAINT,
        ),
    ];
    if !a.complete {
        head.push(span("  still reading\u{2026}", FAINT));
    }
    put(c, x, y, end, &head);
    y += 1;
    if !a.everybody && total == 0 && app.address_known == Some(false) {
        // Bars of nothing would say that the person did nothing.
        let text = "Git's settings name no address of yours (user.email), so no commit can be \
                    told to be yours. Press A to count everybody's.";
        for l in wrap(text, area.cols.saturating_sub(2)) {
            c.text(x, y, end, &l, FAINT);
            y += 1;
        }
        return y + 1;
    }
    let height: u32 = if area.rows >= 20 { 6 } else { 3 };
    // A gap between the bars where there is room.
    let step: u16 = if area.cols >= 62 { 2 } else { 1 };
    let most = days.iter().copied().max().unwrap_or(0);
    let days_shown = days.len().min(30);
    let chosen = app.day.min(days_shown.saturating_sub(1));
    for (i, n) in days.iter().take(30).enumerate() {
        let col = x + i as u16 * step;
        let style = if i == chosen { PLAIN } else { FAINT };
        let full = eighths(*n, most, height);
        for r in 0..height {
            let row = y + (height - 1 - r) as u16;
            let left = full.saturating_sub(r * 8).min(8);
            if left > 0 {
                c.text(col, row, end, BARS[left as usize - 1], style);
            }
        }
        let foot = y + height as u16;
        let mark = if i == chosen { "\u{25b2}" } else { "\u{2500}" };
        c.text(col, foot, end, mark, if i == chosen { BOLD } else { FAINT });
        if step == 2 && i + 1 < days_shown {
            c.text(col + 1, foot, end, "\u{2500}", FAINT);
        }
        hits.push((rect(col, y, step, height as u16 + 1), Hit::Day(i)));
    }
    y += height as u16 + 1;
    if let Some(n) = days.get(chosen) {
        let back = (days_shown - 1 - chosen) as u64;
        let when = match back {
            0 => "today".to_owned(),
            1 => "yesterday".to_owned(),
            _ => format!(
                "on {}",
                date(&app.zone, app.now_ms.saturating_sub(back * DAY))
            ),
        };
        put(
            c,
            x,
            y,
            end,
            &[
                span(count(*n, "commit", "commits"), BOLD),
                span(format!(" {when}"), PLAIN),
            ],
        );
    }
    y + 2
}

fn runs(a: &Activity, cols: u16) -> Vec<Line> {
    if a.runs_per_week.is_empty() {
        return Vec::new();
    }
    let mut v = vec![Line::new(vec![
        span("Agent runs a week", BOLD),
        span("  last 12 weeks", FAINT),
    ])];
    let most = a
        .runs_per_week
        .iter()
        .flat_map(|(_, w)| w.iter().copied())
        .max()
        .unwrap_or(0);
    // Two cells a week where there is room.
    let each = if cols >= 56 { 2 } else { 1 };
    for (title, weeks) in &a.runs_per_week {
        let name = cut_end(title, 18);
        let pad = " ".repeat(usize::from(18 - width(&name)));
        let mut bars = String::new();
        for n in weeks.iter().take(12) {
            let bar = match eighths(*n, most, 1) {
                0 => "\u{b7}",
                e => BARS[e as usize - 1],
            };
            bars.push_str(&bar.repeat(each));
        }
        let total = weeks.iter().fold(0u32, |n, w| n.saturating_add(*w));
        v.push(Line::new(vec![
            span(format!("{name}{pad} "), PLAIN),
            span(bars, FAINT),
            span(format!("  {}", count(total, "run", "runs")), PLAIN),
        ]));
    }
    v
}

/// The two lists of repositories; their entries are numbered through.
fn lists(app: &App, a: &Activity, cols: u16) -> Vec<Line> {
    let mut v = Vec::new();
    let mut item = 0;
    if !a.most_used.is_empty() {
        v.push(Line::new(vec![
            span("Used most", BOLD),
            span("  in the last 30 days", FAINT),
        ]));
        let agents = app.agents_on();
        for (path, commits, runs, commands) in &a.most_used {
            let mut facts = vec![count(*commits, "commit", "commits")];
            if agents && *runs > 0 {
                facts.push(count(*runs, "run", "runs"));
            }
            if *commands > 0 {
                facts.push(count(*commands, "command", "commands"));
            }
            v.push(two(
                &app.shown_path(path),
                span(facts.join(", "), FAINT),
                cols,
                item,
            ));
            item += 1;
        }
    }
    if !v.is_empty() {
        v.push(Line::default());
    }
    v.push(Line::new(vec![
        span("Left with changes", BOLD),
        span("  not used for more than 14 days", FAINT),
    ]));
    for (path, last) in &a.left_with_changes {
        v.push(two(
            &app.shown_path(path),
            span(format!("~ {}", age(app.now_ms, *last)), hue(YELLOW)),
            cols,
            item,
        ));
        item += 1;
    }
    if a.left_with_changes.is_empty() {
        let text = if a.complete {
            "None: every repository with changes was used lately."
        } else {
            "Still reading."
        };
        for l in wrap(text, cols) {
            v.push(Line::of(l, FAINT));
        }
    }
    v
}

/// A path and a fact at the right edge.
fn two(path: &str, fact: super::text::Span, cols: u16, item: usize) -> Line {
    let room = cols.saturating_sub(width(&fact.text) + 2);
    let path = cut_middle(path, room);
    let gap = " ".repeat(usize::from(room - width(&path)) + 2);
    Line {
        spans: vec![span(path, PLAIN), span(gap, PLAIN), fact],
        item: Some(item),
    }
}

/// Draws lines in `area`, scrolled so that the chosen entry is in view when
/// it moved, and as the wheel left them otherwise.
fn scroll(app: &mut App, c: &mut Canvas, area: CellRect, lines: &[Line], hits: &mut Hits) {
    let height = usize::from(area.rows);
    if height == 0 {
        return;
    }
    let most = lines.len().saturating_sub(height);
    let mut top = usize::from(app.named_top).min(most);
    if app.named_moved()
        && let Some(i) = lines.iter().position(|l| l.item == Some(app.named))
    {
        // The first entry brings the headings above it along.
        if app.named == 0 {
            top = if i < height { 0 } else { i + 1 - height };
        } else if i < top {
            top = i;
        } else if i >= top + height {
            top = i + 1 - height;
        }
    }
    app.named_top = u16::try_from(top).unwrap_or(u16::MAX);
    for (n, l) in lines.iter().skip(top).take(height).enumerate() {
        let y = area.y + n as u16;
        put(c, area.x + 1, y, area.x + area.cols - 1, &l.spans);
        if let Some(i) = l.item {
            let line = rect(area.x, y, area.cols, 1);
            hits.push((line, Hit::Named(i)));
            if i == app.named {
                c.restyle(line, |s| OuterStyle {
                    attrs: CHOSEN.attrs | (s.attrs & attr::BOLD),
                    ..PLAIN
                });
            }
        }
    }
    for (more, y, sign) in [
        (top > 0, area.y, "\u{2191}"),
        (top < most, area.y + area.rows - 1, "\u{2193}"),
    ] {
        if more {
            let end = area.x + area.cols;
            c.text(end - 1, y, end, sign, BOLD);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a day with one commit as a day with none, or a
    /// bar taller than its room.
    #[test]
    fn bars_show_every_value() {
        assert_eq!(eighths(0, 9, 5), 0);
        assert_eq!(eighths(1, 1_000_000, 5), 1);
        assert_eq!(eighths(9, 9, 5), 40);
        assert_eq!(eighths(u32::MAX, u32::MAX, 6), 48);
        assert_eq!(eighths(3, 0, 5), 0);
    }
}
