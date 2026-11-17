//! The tray band (spec 9.3; background-tasks 4): one row per parked task
//! in collapsed form, the selected card with its preview lines from
//! `TrayPreview` below it. It sits above the status line while expanded,
//! and its rows are left out of the area the client reports (5.3).

use std::collections::HashMap;
use std::time::Duration;

use hermitty_core::layout::PaneId;
use hermitty_core::park::TaskState;

use super::link::ViewCard;
use super::status::clip;

/// Preview lines shown under the selected card.
pub const PREVIEW_LINES: usize = 3;

/// Most rows the band takes, whatever the number of cards.
pub const MAX_BAND_ROWS: usize = 12;

/// Most characters of a card's title.
pub const MAX_CARD_TITLE_CHARS: usize = 40;

/// `1h02m`, `3m05s`, `12s`.
#[must_use]
pub fn elapsed_text(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// A task state as a word.
#[must_use]
pub fn state_text(s: TaskState) -> String {
    match s {
        TaskState::Running => "running".into(),
        TaskState::Idle => "idle".into(),
        TaskState::Done { exit: Some(c) } => format!("done ({c})"),
        TaskState::Done { exit: None } => "done".into(),
        TaskState::Ended {
            code: Some(c),
            signal: _,
        } => format!("ended ({c})"),
        TaskState::Ended {
            code: None,
            signal: Some(s),
        } => format!("ended (signal {s})"),
        TaskState::Ended { .. } => "ended".into(),
    }
}

/// The band's lines and, per line, the card it belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Band {
    /// Lines, top first.
    pub lines: Vec<String>,
    /// The card index of each line.
    pub cards: Vec<usize>,
    /// The selected card's first line.
    pub selected: Option<usize>,
}

/// Lays out the band for `cards`, `selected` highlighted with its
/// previews; `elapsed(card)` is the time its task has run.
#[must_use]
pub fn band(
    cards: &[ViewCard],
    selected: usize,
    previews: &HashMap<PaneId, Vec<String>>,
    elapsed: &dyn Fn(&ViewCard) -> Duration,
    max_rows: usize,
) -> Band {
    let mut b = Band::default();
    if cards.is_empty() {
        b.lines.push(" tray: no parked tasks".into());
        b.cards.push(0);
        return b;
    }
    let max_rows = max_rows.min(MAX_BAND_ROWS).max(1);
    // Keep the selected card in view: start so that it and its previews fit.
    let sel = selected.min(cards.len() - 1);
    let preview: Vec<String> = previews
        .get(&cards[sel].pane)
        .map(|p| {
            p.iter()
                .rev()
                .take(PREVIEW_LINES)
                .rev()
                .map(|l| format!("     {}", clip(l, 200)))
                .collect()
        })
        .unwrap_or_default();
    let room = max_rows.saturating_sub(preview.len()).max(1);
    let first = sel.saturating_sub(room - 1);
    for (i, c) in cards.iter().enumerate().skip(first) {
        if b.lines.len() >= max_rows {
            break;
        }
        let mut marks = String::new();
        if c.unseen {
            marks.push('*');
        }
        if c.bell {
            marks.push('!');
        }
        if c.activity {
            marks.push('#');
        }
        let line = format!(
            " [{}] {}  {}  {}{}{}",
            i + 1,
            clip(&c.title, MAX_CARD_TITLE_CHARS),
            state_text(c.state),
            elapsed_text(elapsed(c)),
            if marks.is_empty() { "" } else { " " },
            marks,
        );
        if i == sel {
            b.selected = Some(b.lines.len());
        }
        b.lines.push(line);
        b.cards.push(i);
        if i == sel {
            for p in &preview {
                if b.lines.len() >= max_rows {
                    break;
                }
                b.lines.push(p.clone());
                b.cards.push(i);
            }
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_core::layout::TabId;

    fn card(p: u64, title: &str, state: TaskState) -> ViewCard {
        ViewCard {
            pane: PaneId(p),
            from_tab: TabId(1),
            parked_ms: 0,
            started_ms: 0,
            state,
            bell: false,
            activity: false,
            unseen: false,
            title: title.into(),
        }
    }

    #[test]
    fn texts() {
        assert_eq!(elapsed_text(Duration::from_secs(12)), "12s");
        assert_eq!(elapsed_text(Duration::from_secs(185)), "3m05s");
        assert_eq!(elapsed_text(Duration::from_secs(3720)), "1h02m");
        assert_eq!(state_text(TaskState::Done { exit: Some(2) }), "done (2)");
        assert_eq!(
            state_text(TaskState::Ended {
                code: None,
                signal: Some(9)
            }),
            "ended (signal 9)"
        );
    }

    #[test]
    fn collapsed_rows_with_previews_under_the_selected_card() {
        let mut c2 = card(2, "make \x1b[31mtest", TaskState::Running);
        c2.bell = true;
        c2.unseen = true;
        let cards = vec![card(1, "sleep 100", TaskState::Idle), c2];
        let mut previews = HashMap::new();
        previews.insert(
            PaneId(2),
            vec!["a".into(), "b".into(), "c".into(), "d\x07".into()],
        );
        let b = band(&cards, 1, &previews, &|_| Duration::from_secs(61), 10);
        assert_eq!(
            b.lines,
            [
                " [1] sleep 100  idle  1m01s",
                " [2] make [31mtest  running  1m01s *!",
                "     b",
                "     c",
                "     d",
            ]
        );
        assert_eq!(b.selected, Some(1));
        assert_eq!(b.cards, [0, 1, 1, 1, 1]);
    }

    #[test]
    fn the_selected_card_stays_in_view() {
        let cards: Vec<ViewCard> = (0..30)
            .map(|i| card(i, "t", TaskState::Running))
            .collect();
        let b = band(&cards, 25, &HashMap::new(), &|_| Duration::ZERO, 5);
        assert_eq!(b.lines.len(), 5);
        let sel = b.selected.unwrap();
        assert_eq!(b.cards[sel], 25);
        let empty = band(&[], 0, &HashMap::new(), &|_| Duration::ZERO, 5);
        assert_eq!(empty.lines.len(), 1);
    }
}
